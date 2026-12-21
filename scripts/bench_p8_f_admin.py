"""Fixed P8-F test mounts only. Invoked via UAC by bench_p8_f.py with Python -I -S."""
import ctypes
import json
import os
from pathlib import Path
import subprocess
import sys
import time
import traceback


def require(ok, msg):
    if not ok:
        raise RuntimeError(msg)


def wait_for(path, timeout, child=None):
    deadline = time.monotonic() + timeout
    while not path.exists():
        if (path.parent / "abort").exists():
            return False
        if child is not None:
            require(child.poll() is None, "test mount exited")
        require(time.monotonic() < deadline, path)
        time.sleep(.2)
    return True


def free(letter):
    k = ctypes.WinDLL("kernel32", use_last_error=True)
    mask = k.GetLogicalDrives()
    return (mask and not (mask & (1 << (ord(letter[0]) - 65)))
            and not k.QueryDosDeviceW(letter, ctypes.create_unicode_buffer(4096), 4096)
            and ctypes.get_last_error() == 2)


def serve(out, drive, exe):
    for key in tuple(os.environ):
        if key.startswith("DEDUPFS_"):
            del os.environ[key]
    os.environ.update(LOCALAPPDATA=str(out / "admin"), TEMP=str(out), TMP=str(out))
    require(ctypes.windll.shell32.IsUserAnAdmin(), "not elevated")
    (out / "started").touch()

    def cli(*args):
        r = subprocess.run([exe, *args], capture_output=True, timeout=60)
        require(not r.returncode, (args, r.stderr[-400:]))
        return r.stdout

    # Pre-F3 builds used the WinFsp device prefix as their only opt-in.
    flags = ["--mount-manager"] if b"--mount-manager" in cli("--help") else []
    for tag in ("letter", "again", "folder", "crash", "recover", "perf0", "perf1", "perf2", "perf3"):
        if not wait_for(out / (tag + ".go"), 300):
            break
        folder = tag == "folder"
        root = out / "point" if folder else Path(drive + "\\")
        mp = ("" if flags else "\\\\.\\") + (str(root) if folder else drive)
        store = out / ("drive-store" if tag in ("letter", "again", "crash", "recover") else tag + "-store")
        require(store.resolve(strict=True) == store and not json.loads(cli("mounts")), store)
        require(not os.path.lexists(root) if folder else free(drive), root)

        with (out / (tag + ".log")).open("wb") as log:
            child = subprocess.Popen([exe, "--store", store, "mount", "main", mp, "--dedup-interval",
                                      "0", "--meta-mode", "resident", *flags], stdout=log, stderr=log)
            def owned():
                rows = json.loads(cli("mounts"))
                if not rows:
                    return False
                m = rows[0]
                require(len(rows) == 1 and m["pid"] == child.pid and m["mount_point"] == mp
                        and Path(m["store"]) == store, "mount identity mismatch")
                return m["responsive"]

            crash = False
            try:
                for _ in range(150):
                    if child.poll() is not None:
                        break
                    if owned() and root.is_dir():
                        if tag in ("letter", "folder"):
                            for link, target, is_dir in (("flink", "fixture.bin", False),
                                                         ("dlink", "fixture", True)):
                                try:
                                    os.symlink(target, root / link, target_is_directory=is_dir)
                                except OSError as e:
                                    print(tag, link, repr(e), flush=True)
                        (out / (tag + ".ready")).write_text(str(child.pid))
                        crash = wait_for(out / (tag + ".stop"), 240, child) and tag == "crash"
                        break
                    time.sleep(.1)
                else:
                    raise TimeoutError(tag)
            finally:
                if child.poll() is None and owned():
                    if crash:
                        child.kill()
                    else:
                        cli("umount", mp)
                    require(child.wait(timeout=60) == 0 or crash, tag)
                require(child.poll() is not None, tag)
                for _ in range(150):
                    if (not os.path.lexists(root) if folder else free(drive)):
                        break
                    time.sleep(.1)
                else:
                    raise RuntimeError("mount point still present: " + tag)
                require(not json.loads(cli("mounts")), tag)
                (out / (tag + ".done")).write_text(str(child.returncode))
    (out / "ended").touch()


if __name__ == "__main__":
    out = Path(sys.argv[1]).resolve(strict=True)
    drive = sys.argv[2]
    require(out.parent.parent == Path(__file__).resolve().parents[1] / "target"
            and out.name.startswith("f12-") and drive in [x + ":" for x in "RSTUVW"], "test root")
    exe = out.parent / "build/release/dedupfs.exe"
    require(exe.resolve(strict=True) == exe, exe)
    with (out / "admin.log").open("x") as sys.stdout:
        try:
            serve(out, drive, exe)
        except BaseException:
            traceback.print_exc(file=sys.stdout)
            sys.exit(1)
