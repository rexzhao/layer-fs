"""Windows P18-C. Use the disposable build recipe in docs/perf-results/p18-unity-db.md."""
import argparse
from contextlib import closing
import ctypes
import json
import mmap
import os
from pathlib import Path
import sqlite3
import stat
import subprocess
import sys
import tempfile
import time

import bench_p18 as lab
from bench_p8 import check, run

LIB = "project/Library"
VAR = "DEDUPFS_P18_LIBRARY"


def mounted():
    return lab.mounted(meta_mode=opts.meta)


def metadata(directory=LIB):
    with closing(sqlite3.connect((lab.db / "meta.v2.sqlite").as_uri() + "?mode=ro", uri=True)) as db:
        check(not db.execute("SELECT 1 FROM inode_reparse LIMIT 1").fetchone(), "persistent link")
        parent = 0
        for part in directory.split("/"):
            parent, = db.execute("SELECT child_id FROM dentries WHERE parent_id=? AND folded_name=?",
                                 (parent, part.upper().encode())).fetchone()
        return {name.decode(): (ino, size, written) for name, ino, size, written in db.execute(
            """SELECT d.folded_name, i.inode_id, i.size, i.written_ns
               FROM dentries d JOIN inodes i ON i.ws_id=d.ws_id AND i.inode_id=d.child_id
               WHERE d.parent_id=? AND i.storage_mode=1 AND i.pinned_overlay=1""", (parent,))}


def payload(ino):
    return lab.db / "overlay/1" / f"{ino & 255:02x}" / f"i{ino}.dat"


def direct(name):
    view = lib / name
    physical = payload(metadata()[name.upper()][0])
    check(view.is_symlink() and view.samefile(physical), (view, physical, view.lstat()))
    check(view.resolve(strict=True) == physical, "wrong target")
    return physical


def first():
    data = bytes(range(256)) * 4096
    with mounted():
        lib.mkdir(parents=True)
        (lib / "ArtifactDB").write_bytes(data)
        (lib / "other.db").write_bytes(data)
        (lab.root / "ArtifactDB").write_bytes(data)
        (lib / "SourceAssetDB").write_bytes(b"slab")
        (lib / "SourceAssetDB").chmod(stat.S_IREAD)
        (lib / "ArtifactDB-lock").touch()
        check(not (lib / "ArtifactDB").is_symlink(), "default mount")
    os.environ[VAR] = LIB
    with mounted():
        host = direct("ArtifactDB")
        check(not (lab.root / "ArtifactDB").is_symlink(), "wrong directory")
        check(not (lib / "other.db").is_symlink(), "wrong database")
        protected = lib / "SourceAssetDB"
        check(not protected.is_symlink() and protected.stat().st_file_attributes & stat.FILE_ATTRIBUTE_READONLY,
              "read-only database projected")
        with (lib / "ArtifactDB").open("r+b", buffering=0) as f:
            check(f.read() == data, "read")
            f.seek(0)
            f.write(b"test")
            with mmap.mmap(f.fileno(), 0) as m:
                m[65536:65540] = b"mmap"
                m.flush()
        check(host.read_bytes() == b"test" + data[4:65536] + b"mmap" + data[65540:], "mmap")
        lab.note("direct_ok", bytes=len(data))
    os.environ.pop(VAR)
    lab.exe = baseline
    with mounted():
        check(not (lib / "ArtifactDB").is_symlink(), "legacy mount")
        check((lib / "ArtifactDB").read_bytes() == host.read_bytes(), "legacy read")
        # Clearing the only attribute via chmod can send a zero mask (no change).
        db = str(lib / "SourceAssetDB")
        check(ctypes.windll.kernel32.SetFileAttributesW(db, stat.FILE_ATTRIBUTE_ARCHIVE), "restore writable")
        check(not os.stat(db).st_file_attributes & stat.FILE_ATTRIBUTE_READONLY, "still read-only")


def loose():
    os.environ[VAR] = LIB
    with mounted():
        check(direct("SourceAssetDB").read_bytes() == b"slab", "slab promotion")
        check(direct("ArtifactDB-lock").read_bytes() == b"", "empty promotion")
        path = lib / "SourceAssetDB-lock"
        check(not path.exists(), "invented missing DB lock")
        path.write_bytes(b"initial")
        path.write_bytes(b"lock")
        check(not path.is_symlink(), "mixed caches")
        check(payload(metadata()[path.name.upper()][0]).read_bytes() == b"lock", "first create")
        if opts.safety:
            denied(path.unlink)
        if opts.copy:
            refused("--store", lab.db, "cp", "project", "incomplete", reason=b"InvalidParameter")
            check(not (lab.root / "incomplete").exists(), "copied partial projection")
        (lib / "ArtifactDB-lock").write_bytes(b"small")
    with mounted():
        for name, data in (("SourceAssetDB-lock", b"lock"), ("ArtifactDB-lock", b"small"),
                           ("SourceAssetDB", b"slab")):
            check(direct(name).read_bytes() == data, name)
        lab.note("loose_ok")
    os.environ.pop(VAR)
    lab.exe = baseline
    with mounted():
        check((lib / "SourceAssetDB").read_bytes() == b"slab", "legacy slab")
        check((lib / "SourceAssetDB-lock").read_bytes() == b"lock", "legacy lock")


def snapshot(path):
    st = path.stat()
    return st.st_size, st.st_mtime_ns


def check_view(host):
    view = lib / "ArtifactDB"
    expected = snapshot(host)
    check(snapshot(view) == expected, "followed metadata")
    for _ in range(2):
        with os.scandir(lib) as listing:
            ent = next(e for e in listing if e.name == view.name)
            st = ent.stat(follow_symlinks=False)
            got = st.st_size, st.st_mtime_ns
            check(ent.is_symlink() and got == expected, ("enumeration", got, expected))
    deadline = time.monotonic() + 8
    while metadata()["ARTIFACTDB"][1:] != expected:
        check(time.monotonic() < deadline, ("SQL", expected, metadata()))
        time.sleep(.1)
    lab.note("synced", size=expected[0], mtime=expected[1])


def sync():
    os.environ[VAR] = LIB
    view = lib / "ArtifactDB"
    with mounted():
        host = direct(view.name)
        check_view(host)
        for size in (4 * 1024 * 1024, 4096, 0, 16):
            with view.open("r+b", buffering=0) as f:
                f.truncate(size)
                if size:
                    f.seek(size-1)
                    f.write(b"!")
            check_view(host)
        os.utime(host, ns=(time.time_ns(), 1700000000123456700))
        check_view(host)
        view.write_bytes(b"flush on stop")
    check(metadata()["ARTIFACTDB"][1:] == snapshot(host), "finish")
    # Simulate pre-existing drift even with a clean shutdown marker.
    host.write_bytes(b"new bytes before startup")
    with mounted():
        check(metadata()["ARTIFACTDB"][1:] == snapshot(host), "startup repair")
        check_view(host)
    os.environ.pop(VAR)
    lab.exe = baseline
    with mounted():
        check(view.read_bytes() == b"new bytes before startup" and not view.is_symlink(), "fallback")


def lmdb_probe():
    import lmdb
    os.environ[VAR] = LIB
    control = metadata()["OTHER.DB"]
    with mounted():
        for name in ("ArtifactDB", "SourceAssetDB"):
            for suffix in ("", "-lock"):
                direct(name + suffix)
                (lib / (name + suffix)).write_bytes(b"")
            env = lmdb.open(str(lib / name), subdir=False, map_size=8 << 20)
            with env.begin(write=True) as txn:
                txn.put(b"data", b"1" * 1024)
            env.set_mapsize(32 << 20)
            with env.begin(write=True) as txn:
                txn.put(b"data", b"2" * (9 << 20))
            env.close()
            check(direct(name).stat().st_size > 9 << 20, "map growth")
            check(direct(name + "-lock").stat().st_size > 0, "lock path")
            env = lmdb.open(str(lib / name), subdir=False, readonly=True, map_size=32 << 20)
            with env.begin() as txn:
                check(txn.get(b"data") == b"2" * (9 << 20), "LMDB content")
            env.close()
            lab.note("lmdb_ok", name=name, version=lmdb.__version__)
    rows = metadata()
    check(rows.pop("OTHER.DB") == control, "non-target metadata changed")
    check(set(rows) == {"ARTIFACTDB", "SOURCEASSETDB", "ARTIFACTDB-LOCK", "SOURCEASSETDB-LOCK"}, rows)
    for name, (ino, size, written) in rows.items():
        check(snapshot(payload(ino)) == (size, written), name)
    os.environ.pop(VAR)


def refused(*args, reason):
    result = subprocess.run([lab.exe, *args], capture_output=True, timeout=15)
    check(result.returncode != 0 and reason in result.stderr, (args, result))


def denied(operation):
    try:
        operation()
    except OSError as e:
        check(e.winerror in (5, 32), e)
    else:
        raise AssertionError(f"unexpected success: {operation}")


def mapped_writer(view, check_busy):
    # Release both Win32 handles, leaving only a writable section view.
    import msvcrt
    api = ctypes.WinDLL("kernel32", use_last_error=True)
    ptr = ctypes.c_void_p
    api.CreateFileMappingW.restype = api.MapViewOfFile.restype = ptr
    with view.open("r+b") as f:
        section = ptr(api.CreateFileMappingW(ptr(msvcrt.get_osfhandle(f.fileno())), None, 4, 0, 0, None))
        check(section, ctypes.get_last_error())
        try:
            address = ptr(api.MapViewOfFile(section, 2, 0, 0, 4096))
            check(address, ctypes.get_last_error())
        finally:
            api.CloseHandle(section)
    try:
        check_busy()
    finally:
        api.UnmapViewOfFile(address)


def safety():
    import lmdb
    os.environ[VAR] = LIB
    view = lib / "ArtifactDB"
    with mounted():
        host = direct(view.name)
        alias = Path(str(host) + "-lock")
        check(alias.exists(), "unguarded physical alias")
        for path in (view, lib / "ArtifactDB-lock", host, direct("ArtifactDB-lock")):
            denied(path.unlink)
            denied(lambda: path.rename(path.with_name("renamed")))
            check(path.exists(), path)
        for directory in (lib, lib.parent, host.parent):
            denied(lambda: directory.rename(directory.with_name("moved")))
        replacement = lib / "temp"
        replacement.write_bytes(b"replacement")
        denied(lambda: replacement.replace(view))
        replacement.unlink()
        check(host.samefile(view), "target changed")
        mapped_writer(view, lambda: refused("umount", lab.drive, reason=b"Unity DB busy"))
        for path in (view, lib / "SourceAssetDB-lock"):
            with path.open("rb") as reader, path.open("r+b") as writer:
                check(reader.read(16) == writer.read(16), "concurrent reads")
                refused("umount", lab.drive, reason=b"Unity DB busy")
                refused("umount", lab.drive, "--force", reason=b"Unity DB busy")
            with path.open("rb"):
                refused("umount", lab.drive, reason=b"Unity DB busy")
        with (lib / "other.db").open("rb"):
            refused("umount", lab.drive, reason=b"open file handle")
            check(view.read_bytes() == host.read_bytes(), "failed stop left fence")
        with lmdb.open(str(view), subdir=False, map_size=32 << 20) as env:
            refused("umount", lab.drive, reason=b"Unity DB busy")
            with env.begin() as txn:
                check(txn.get(b"data") == b"2" * (9 << 20), "live DB")
        try:
            wrong = lmdb.open(str(host), subdir=False, map_size=32 << 20)
        except lmdb.Error:
            pass
        else:
            wrong.close()
            raise AssertionError("physical alias acquired independent LMDB lock")
        lab.note("guards_ok")
    check(not alias.exists() and not Path(str(host) + ":dedupfs-p18").exists(), "leaked guard")
    # Kill only the child verified by lab.mounted, keeping its NTFS handle open.
    survivor = None
    try:
        with lab.mounted(meta_mode=opts.meta, crash=True) as proc:
            survivor = view.open("r+b", buffering=0)
            proc.kill()
            proc.wait(timeout=10)
        check(not alias.exists(), "crash leaked alias")
        check(lab.free_drive() == lab.drive, "test drive reused")
        refused("--store", lab.db, "mount", "main", lab.drive, "--meta-mode", opts.meta,
                reason=b"Unity DB busy")
        check((lab.db / "overlay/1/.clean").read_bytes() == b"dirty", "failed remount marked clean")
        survivor.seek(0, 2)
        survivor.write(b"after crash")
    finally:
        if survivor:
            survivor.close()
    with mounted():
        check(direct(view.name).read_bytes().endswith(b"after crash"), "lost survivor write")
        check(metadata()["ARTIFACTDB"][1:] == snapshot(host), "crash recovery")
        with view.open("r+b") as stream:
            stream.truncate(snapshot(host)[0] - len(b"after crash"))
    lab.note("recovery_ok")
    os.environ.pop(VAR)


def pipe_request(proc, command):
    row, = json.loads(run(lab.exe, "mounts"))
    check(row["pid"] == proc.pid and Path(row["store"]) == lab.db and row["mount_point"] == lab.drive, row)
    with open(row["pipe_name"], "r+b", buffering=0) as pipe:
        pipe.write((command + "\n").encode())
        data = bytearray()
        end = b"end\n" if command.startswith("cp\t") else b"\n"
        while not data.endswith(end):
            block = pipe.read(4096)
            check(block, "short control reply")
            data.extend(block)
        return data.decode()


def database(path, value=None):
    import lmdb
    with lmdb.open(str(path), subdir=False, map_size=32 << 20) as env:
        with env.begin(write=value is not None) as txn:
            if value is not None:
                txn.put(b"branch", value)
            check(txn.get(b"data") == b"2" * (9 << 20), path)
            return txn.get(b"branch")


def copies():
    import lmdb
    os.environ[VAR] = LIB
    clone = lab.root / "clone/Library"
    cp = ("--store", lab.db, "cp", "project")
    names = ("ArtifactDB", "SourceAssetDB")
    with mounted() as proc:
        def busy():
            refused(*cp, "blocked", reason=b"Unity DB busy")
            check(not (lab.root / "blocked").exists(), "published rejected copy")
        mapped_writer(lib / names[0], busy)
        with lmdb.open(str(lib / names[0]), subdir=False, map_size=32 << 20):
            busy()
        with (lib / "SourceAssetDB-lock").open("r+b"):
            busy()
        for rel in ("project", LIB, LIB + "/ArtifactDB", LIB + "/SourceAssetDB-lock"):
            check(pipe_request(proc, "rm\t" + rel).startswith("ERR "), rel)
        for name in names:
            database(lib / name, b"source")
        check("through mount" in run(lab.exe, *cp, "clone"), "offline copy")
        src, dst = metadata(), metadata("clone/Library")
        check(set(src) == set(dst) and len(src) == 5, "incomplete copy")
        for name in src:
            a, b = lib / name, clone / name
            check(src[name][0] != dst[name][0] and src[name][1:] == dst[name][1:], name)
            check(not b.is_symlink() and not a.samefile(b) and a.read_bytes() == b.read_bytes(), name)
        for name in names:
            database(lib / name, b"changed")
        result = pipe_request(proc, "cp\tpn\tproject\tdiscard")
        check("OK " in result and "nodes " in result, result)
        check(pipe_request(proc, "rm\tdiscard").startswith("OK "), "remove spare copy")
        check(not (lab.root / "discard").exists(), "discard left behind")
        lab.note("copy_ok")
    os.environ[VAR] = "clone/Library"
    with mounted() as proc:
        check(metadata("clone/Library") == dst, "clone metadata changed on projection")
        for name in names:
            check((clone / name).samefile(payload(dst[name.upper()][0])), "clone target")
            check(database(clone / name) == b"source", "source writes leaked")
            database(clone / name, b"fork")
        check(pipe_request(proc, "rm\tclone").startswith("ERR "), "removed selected clone")
    os.environ[VAR] = LIB
    with mounted():
        for name in names:
            check(database(lib / name) == b"changed", "clone writes leaked")
    os.environ[VAR] = "clone/Library"
    with mounted() as proc:
        check(pipe_request(proc, "rm\tproject").startswith("OK "), "remove old source")
        check(not lib.exists(), "source remained")
        for name in names:
            check(not payload(src[name.upper()][0]).exists(), "source file remained")
            check(database(clone / name) == b"fork", "source removal damaged clone")
    os.environ.pop(VAR)
    lab.exe = baseline
    with mounted():
        for name in names:
            view = clone / name
            check(not view.is_symlink() and view.read_bytes() == payload(dst[name.upper()][0]).read_bytes(),
                  "legacy view of clone")
    lab.note("isolation_ok")


if __name__ == "__main__":
    ap = argparse.ArgumentParser()
    ap.add_argument("base", type=Path)
    ap.add_argument("--lmdb", action="store_true")
    ap.add_argument("--safety", action="store_true")
    ap.add_argument("--copy", action="store_true")
    ap.add_argument("--meta", choices=("sqlite", "resident"), default="sqlite")
    opts = ap.parse_args()
    base = opts.base.resolve(strict=True)
    check(base.parent == Path(__file__).resolve().parents[1] / "target", base)
    mask, system = ctypes.c_size_t(), ctypes.c_size_t()
    check(ctypes.windll.kernel32.GetProcessAffinityMask(ctypes.c_void_p(-1), ctypes.byref(mask), ctypes.byref(system))
          and mask.value.bit_count() <= 2, "restrict shell to <=2 CPUs")
    baseline = base / "baseline.exe"
    lab.exe = base / "build/release/dedupfs.exe"
    lab.work = Path(tempfile.mkdtemp(prefix="probe-", dir=base))
    lab.db = lab.work / "db"
    lab.drive = lab.free_drive()
    lab.root = Path(lab.drive + "\\")
    lib = lab.root / LIB
    print(lab.work)
    for key in ("LOCALAPPDATA", "APPDATA", "TEMP", "TMP"):
        (lab.work / key).mkdir()
        os.environ[key] = str(lab.work / key)
    os.environ.pop(VAR, None)
    run(baseline, "init", lab.db)
    first()
    lab.exe = base / "build/release/dedupfs.exe"
    loose()
    lab.exe = base / "build/release/dedupfs.exe"
    sync()
    if opts.lmdb or opts.safety or opts.copy:
        lab.exe = base / "build/release/dedupfs.exe"
        sys.path.insert(0, str(base / "deps"))
        lmdb_probe()
        if opts.safety:
            safety()
        if opts.copy:
            copies()
    lab.note("pass")
