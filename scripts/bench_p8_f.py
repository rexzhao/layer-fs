"""P8-F. Run as a standard user, with an isolated release build under target/<name>/build."""
import argparse
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager
import ctypes as c
from ctypes import wintypes as wt
import hashlib
import json
import os
from pathlib import Path
import random
import shutil
from statistics import median
import subprocess
import sys
import tempfile
import time

from bench_p8 import check, free_drive, mount, record, run
from bench_p8_e import disposable
from bench_p8_node_root import PROBE
from bench_p8_paths import close, kernel, win
from bench_p8_roots import node_call


def command(folder, *args, data=None):
    r = subprocess.run(args, cwd=folder, input=data, capture_output=True, timeout=60)
    check(not r.returncode, (args[:2], r.returncode, r.stdout[-300:], r.stderr[-400:]))
    return r.stdout


def git_args(repo):
    # Trust just this generated repo, including Git's canonical UNC spelling on Net.
    args = ["git", "-c", "safe.directory=" + repo.as_posix()]
    try:
        canonical = repo.resolve()
    except OSError as e:
        if e.winerror != 1005:
            raise
    else:
        if canonical != repo:
            args += ["-c", "safe.directory=" + canonical.as_posix()]
    return args


def git(repo, *args, data=None):
    return command(repo, *git_args(repo), *args, data=data)


def final_path(path):
    get = kernel.GetFinalPathNameByHandleW
    get.argtypes = wt.HANDLE, wt.LPWSTR, wt.DWORD, wt.DWORD
    get.restype = wt.DWORD
    h = win(path, 0x80, 3, 0x02000000)
    try:
        buf = c.create_unicode_buffer(4096)
        n = get(h, buf, len(buf), 0)
        if not n:
            raise c.WinError(c.get_last_error())
        check(n < len(buf) and Path(buf.value).samefile(path), buf.value)
        return buf.value
    finally:
        close(h)


def lfs(repo):
    repo.mkdir()
    git(repo, "init")
    data = b"fixture\0" * 65536
    pointer = git(repo, "lfs", "clean", "--", "x.bin", data=data)
    check(hashlib.sha256(data).hexdigest().encode() in pointer, pointer[:100])
    check(git(repo, "lfs", "smudge", "--", "x.bin", data=pointer) == data, "smudge")
    git(repo, "lfs", "install", "--local", "--skip-repo")
    (repo / ".gitattributes").write_bytes(b"*.bin filter=lfs diff=lfs merge=lfs -text\n")
    (repo / "x.bin").write_bytes(data)
    git(repo, "add", ".gitattributes", "x.bin")
    check(git(repo, "show", ":x.bin") == pointer, "pointer not in index")
    git(repo, "-c", "user.name=P8", "-c", "user.email=test@example.invalid", "commit", "-m", "test")
    (repo / "x.bin").unlink()
    git(repo, "checkout", "--", "x.bin")
    check((repo / "x.bin").read_bytes() == data, "checkout")
    git(repo, "lfs", "fsck")
    return len(data)


def package(out, app, hoist):
    dep = app / "lib"
    dep.mkdir(parents=True)
    (dep / "package.json").write_text('{"name":"local-p8","version":"1.0.0"}')
    (dep / "index.js").write_text("module.exports=42;")
    (app / "package.json").write_text('{"name":"p8","dependencies":{"local-p8":"file:./lib"}}')
    extra = ["--node-linker=hoisted"] if hoist else []
    command(app, shutil.which("pnpm"), "install", "--offline", "--ignore-scripts",
            "--store-dir", str(out / "packages"), *extra)
    installed = app / "node_modules/local-p8"
    return os.readlink(installed) if installed.is_junction() or installed.is_symlink() else "directory"


def fixture(src):
    for folder in (src, src / "app"):
        (folder / "lib/pkg").mkdir(parents=True)
        (folder / "lib/pkg/index.js").write_text("module.exports=42;")
        (folder / "start.cjs").write_text(PROBE, encoding="ascii")
    (src / "fixture").mkdir()
    (src / "fixture/test").write_bytes(b"dir")
    (src / "fixture.bin").write_bytes(b"file")


def clients(out, root, tag):
    def test(name, fn):
        try:
            result = fn()
            record(out, tag=tag, op=name, ok=True, value=result)
            print(tag, name, "OK", flush=True)
        except Exception as e:
            record(out, tag=tag, op=name, ok=False, error=repr(e))
            print(tag, name, repr(e)[:450], flush=True)

    def node(folder, entry):
        r = json.loads(command(folder, "node", *entry))
        check(r["ordinary"] and r["direct"] == "module.exports=42;"
              and r["relative"] == r["explicit"] == r["absolute"] == 42, r)
        return r

    test("final", lambda: final_path(root / "fixture.bin"))
    test("git-lfs", lambda: lfs(root / "repo"))
    test("realpath", lambda: command(root, "node", "-p",
         "require('fs').realpathSync.native('fixture.bin')").decode().strip())
    for loc, folder in (("root", root), ("app", root / "app")):
        test(loc + "-eval", lambda: node(folder, ["-e", PROBE]))
        test(loc + "-main", lambda: node(folder, ["start.cjs"]))
    for label, hoist in (("pnpm", False), ("hoisted", True)):
        app = root / label
        test(label, lambda: package(out, app, hoist))
        test(label + "-read", lambda: check((app / "node_modules/local-p8/index.js").read_bytes()
             == b"module.exports=42;", "package data"))
        test(label + "-require", lambda: check(command(app, "node", "-p",
             "require('local-p8')").strip() == b"42", "pnpm require"))
    if tag in ("letter", "folder"):
        test("symlinks", lambda: check_links(root))


def check_links(root):
    for name, suffix, expected in (("flink", "", b"file"), ("dlink", "test", b"dir")):
        path = root / name
        check(path.is_symlink() and (path / suffix).read_bytes() == expected, name)


@contextmanager
def elevated(out, drive):
    # All clients and data generation stay in the unelevated caller.
    helper = Path(__file__).with_name("bench_p8_f_admin.py").resolve()
    env = dict(os.environ, P8_PY=sys.executable, P8_SCRIPT=str(helper), P8_OUT=str(out), P8_DRIVE=drive)
    ps = r"""$ErrorActionPreference='Stop'
# Python 3.13 tempfile directories grant OWNER RIGHTS. Elevated children may
# be owned by Administrators. Let the original user verify the generated files.
$sid = [System.Security.Principal.WindowsIdentity]::GetCurrent().User.Value
& "$env:SystemRoot\System32\icacls.exe" $env:P8_OUT /grant "*$($sid):(OI)(CI)M"
if ($LASTEXITCODE) { exit $LASTEXITCODE }
$argsList = '-I -S -B "' + $env:P8_SCRIPT + '" "' + $env:P8_OUT + '" ' + $env:P8_DRIVE
$p = Start-Process -FilePath $env:P8_PY -ArgumentList $argsList -WindowStyle Hidden -Verb RunAs -Wait -PassThru
exit $p.ExitCode"""
    shell = Path(os.environ["SystemRoot"]) / "System32/WindowsPowerShell/v1.0/powershell.exe"
    with subprocess.Popen([shell, "-NoProfile", "-NonInteractive", "-Command", ps], env=env) as proc:
        def wait(name, timeout=120):
            end = time.monotonic() + timeout
            while not (out / name).exists():
                check(proc.poll() is None and time.monotonic() < end, ("admin", name, proc.returncode))
                time.sleep(.1)
        try:
            wait("started", 160)
            yield wait
        finally:
            (out / "abort").touch()
            check(proc.wait(timeout=100) == 0 and (out / "ended").exists(), "see admin.log")


@contextmanager
def managed(out, exe, drive, wait, tag, source=None):
    store = out / ("drive-store" if tag in ("letter", "again", "crash", "recover") else tag + "-store")
    if source:
        run(exe, "init", store)
        run(exe, "--store", store, "import", source, "--update")
    root = out / "point" if tag == "folder" else Path(drive + "\\")
    check(not os.path.lexists(root) and (tag == "folder" or free_drive() == drive), root)
    (out / (tag + ".go")).touch()
    for _ in range(400):
        if (out / (tag + ".ready")).exists() or (out / (tag + ".done")).exists():
            break
        check(not (out / "ended").exists(), "admin ended")
        time.sleep(.1)
    ready = (out / (tag + ".ready")).exists()
    try:
        if ready:
            check((root / "fixture.bin").read_bytes() == b"file", "standard user cannot read")
        else:
            print(tag, "mount failure", (out / (tag + ".log")).read_bytes()[-300:], flush=True)
        yield root if ready else None
    finally:
        if ready:
            (out / (tag + ".stop")).touch()
        wait(tag + ".done")
        code = int((out / (tag + ".done")).read_text())
        check(not os.path.lexists(root) and (tag == "folder" or free_drive() == drive), tag)
        check(not ready or (code != 0) == (tag == "crash"), code)
    result = run(exe, "--store", store, "fsck", "--verify-stats", "--verify-packs")
    record(out, tag=tag, mounted=ready, code=code, fsck=result)
    print(tag, "released, fsck OK", flush=True)


def compatibility(out, exe, drive, wait):
    with disposable(out) as work:
        src = work / "source"
        fixture(src)
        for tag in ("letter", "again", "folder", "crash", "recover"):
            initial = tag in ("letter", "folder")
            with managed(out, exe, drive, wait, tag, src if initial else None) as root:
                if not root:
                    check(tag == "folder", tag)
                    continue
                if initial:
                    clients(out, root, tag)
                elif tag == "again":
                    check((root / "repo/x.bin").read_bytes() == b"fixture\0" * 65536, "LFS remount")
                    git(root / "repo", "lfs", "fsck")
                    check_links(root)
                elif tag == "crash":
                    with (root / "synced").open("xb") as f:
                        f.write(b"crash" * 65536)
                        f.flush()
                        os.fsync(f.fileno())
                elif tag == "recover":
                    check((root / "synced").read_bytes() == b"crash" * 65536, "recovery")
                    check((root / "repo/x.bin").read_bytes() == b"fixture\0" * 65536, "LFS recovery")


def dataset(src, seed):
    rng = random.Random(seed)
    src.mkdir()
    (src / "fixture.bin").write_bytes(b"file")
    small = [rng.randbytes(4096) for _ in range(256)]
    large = rng.randbytes(8 << 20)
    for i, data in enumerate(small):
        folder = src / "tree" / str(i // 16)
        folder.mkdir(parents=True, exist_ok=True)
        (folder / str(i)).write_bytes(data)
    (src / "large").write_bytes(large)
    for i in range(12):
        d = src / "app/lib" / f"pkg{i}"
        d.mkdir(parents=True)
        (d / "index.js").write_text(f"module.exports={i};")
    return small, large, [rng.randrange(len(large) - 4095) for _ in range(256)]


def measure(out, root, tag, data):
    small, large, offsets = data
    tree = root / "tree"
    paths = [tree / str(i // 16) / str(i) for i in range(len(small))]
    times = {}

    def timed(name, fn, count=1):
        start = time.perf_counter_ns()
        result = fn()
        times[name] = (time.perf_counter_ns() - start) / 1e6 / count
        return result

    def scan():
        return {p.name for d in tree.iterdir() for p in d.iterdir()}

    def random_reads():
        with (root / "large").open("rb", buffering=0) as f:
            result = []
            for offset in offsets:
                f.seek(offset)
                result.append(f.read(4096))
            return result

    check(timed("read4k", lambda: [p.read_bytes() for p in paths], len(paths)) == small, tag)
    check(timed("random4k", random_reads, len(offsets)) == [large[i:i + 4096] for i in offsets], tag)
    check(timed("seq8m", (root / "large").read_bytes) == large, tag)
    for i in range(3):
        check(timed(f"enum{i}", scan) == {str(j) for j in range(256)}, tag)
    for i in range(3):
        _, ms, wall = node_call(root / "app", "directory")
        times[f"node{i}"] = ms
        times[f"wall{i}"] = wall
    git(tree, "init")
    git(tree, "add", ".")
    git(tree, "-c", "user.name=P8", "-c", "user.email=test@example.invalid", "commit", "-m", "data")
    args = git_args(tree) + ["status", "--porcelain"]
    for i in range(3):
        check(not timed(f"git{i}", lambda: command(tree, *args)), "dirty git fixture")
    if tag.startswith("ntfs"):
        # Git's local loose objects are read-only on Windows. Allow fixture teardown.
        for obj in (tree / ".git/objects").glob("??/*"):
            obj.chmod(0o600)
    dest = root / "write"
    dest.mkdir()
    before = [dest / f"a{i}" for i in range(48)]
    after = [dest / f"b{i}" for i in range(48)]
    timed("create", lambda: [p.write_bytes(small[i]) for i, p in enumerate(before)], len(before))
    timed("rename", lambda: [a.rename(b) for a, b in zip(before, after)], len(before))
    check([p.read_bytes() for p in after] == small[:len(after)], tag)
    timed("delete", lambda: [p.unlink() for p in after], len(after))
    check(not list(dest.iterdir()), tag)
    files = [dest / str(i) for i in range(128)]
    blocks = [small[i] * 64 + small[i][:1024] for i in range(len(files))]

    def write_pool():
        with ThreadPoolExecutor(8) as pool:
            list(pool.map(Path.write_bytes, files, blocks))

    timed("parallel", write_pool, len(files))
    for path, block in zip(files, blocks):
        check(path.read_bytes() == block, path)
        path.unlink()
    dest.rmdir()
    record(out, tag=tag, ms=times)
    print(tag, {k: round(v, 3) for k, v in times.items()}, flush=True)


def performance(out, exe, drive, wait):
    order = ["ntfs", "disk", "net", "manager"]
    for i in range(4):
        for name in order:
            tag = name + str(i)
            with disposable(out) as work:
                src = work / "data"
                data = dataset(src, i)
                if name == "ntfs":
                    measure(out, src, tag, data)
                elif name == "manager":
                    with managed(out, exe, drive, wait, "perf" + str(i), src) as root:
                        check(root, tag)
                        measure(out, root, tag, data)
                else:
                    with mount(work, src, exe, tag, "resident", network=name == "net",
                               results_dir=out) as (root, _, _):
                        measure(out, root, tag, data)
        order = order[1:] + order[:1]


def summarize(out):
    rows = [json.loads(line) for line in (out / "results.jsonl").read_text().splitlines()]
    failed = [(r["tag"], r["op"]) for r in rows if r.get("ok") is False]
    print("Compatibility probes that failed:", failed)
    results = {r["tag"]: r["ms"] for r in rows if "ms" in r}
    if not results:
        return  # --controls intentionally probes unsupported operations
    modes = ("ntfs", "disk", "manager", "net")
    print("Median ms", *modes, "manager faster than net")
    for key in ("read4k", "random4k", "seq8m", "enum", "node", "wall", "git",
                "create", "rename", "delete", "parallel"):
        def sample(row):
            return row[key] if key in row else median(row[key + str(i)] for i in range(3))

        groups = [[sample(results[mode + str(i)]) for i in range(4)] for mode in modes]
        wins = sum(a < b for a, b in zip(groups[2], groups[3]))
        print(key, *(f"{median(g):.4f}" for g in groups), f"{wins}/4")
    check(sum("fsck" in r for r in rows) == 17 and all(r.get("mounted", True) for r in rows),
          "missing mount or fsck")
    check(set(failed) <= {("letter", "root-eval"), ("letter", "root-main")}, failed)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("work", type=Path, help="dedicated target subdirectory with build/release/dedupfs.exe")
    parser.add_argument("--controls", action="store_true", help="only ordinary Disk and Net, no UAC")
    args = parser.parse_args()
    work = args.work.resolve(strict=True)
    check(not c.windll.shell32.IsUserAnAdmin(), "start as a standard user")
    check(work.parent == Path(__file__).resolve().parents[1] / "target", work)
    exe = (work / "build/release/dedupfs.exe").resolve(strict=True)
    out = Path(tempfile.mkdtemp(dir=work, prefix="f12-"))
    print(out, flush=True)
    for key in list(os.environ):
        if key.startswith(("GIT_", "DEDUPFS_", "NODE_")):
            del os.environ[key]
    os.environ.update(LOCALAPPDATA=str(out / "local"), TEMP=str(out), TMP=str(out), HOME=str(out),
                      GIT_CONFIG_GLOBAL="NUL", GIT_CONFIG_NOSYSTEM="1", GIT_TERMINAL_PROMPT="0",
                      GIT_ALLOW_PROTOCOL="file", CI="true", NO_UPDATE_NOTIFIER="1", npm_config_offline="true")
    if args.controls:
        for tag in ("disk", "net"):
            with disposable(out) as temp:
                src = temp / "source"
                fixture(src)
                with mount(temp, src, exe, tag, "resident", network=tag == "net", results_dir=out) as (root, _, _):
                    clients(out, root, tag)
    else:
        drive = free_drive()
        with elevated(out, drive) as wait:
            compatibility(out, exe, drive, wait)
            performance(out, exe, drive, wait)
    check(not json.loads(run(exe, "mounts")), "ordinary test registry")
    summarize(out)
    print("finished", out, flush=True)


if __name__ == "__main__":
    main()
