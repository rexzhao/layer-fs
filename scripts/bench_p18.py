"""P18. Independent Windows Library / Artifacts round-trip test, no business inputs."""
import argparse
import ctypes
import json
import mmap
import os
from pathlib import Path
import random
import sqlite3
import subprocess
import sys
import tempfile
import time
import _winapi
from contextlib import closing, contextmanager

from bench_p8 import check, cpu_ms, free_drive, run


def note(event, **fields):
    line = json.dumps(dict(event=event, **fields))
    print(line, flush=True)
    with (work / "results.jsonl").open("a", encoding="utf8") as f:
        print(line, file=f)


def junction(link, dest):
    check(not os.path.lexists(link) and dest.is_dir(), (link, dest))
    _winapi.CreateJunction(str(dest), str(link))
    check(link.is_junction(), link)


def unlink_dir(link, dest):
    check(link.is_junction() and os.readlink(link) in (str(dest), "\\\\?\\" + str(dest), "\\??\\" + str(dest)), link)
    link.rmdir()
    check(not os.path.lexists(link) and dest.is_dir(), link)


@contextmanager
def mounted(manager=False, *, meta_mode="sqlite", crash=False):
    check(not json.loads(run(exe, "mounts")), "unexpected isolated mount")
    check(free_drive() == drive, "test letter changed")
    args = [exe, "--store", db, "mount", "main", drive, "--cache", "268435456",
            "--info-timeout", "5000", "--meta-mode", meta_mode, "--dedup-interval", "0", "--no-auto-gc"]
    if manager:
        args.append("--mount-manager")
    with (work / "mount.log").open("ab") as log:
        proc = subprocess.Popen(args, stdout=log, stderr=log)
        def live():
            rows = json.loads(run(exe, "mounts"))
            if not rows:
                return False
            check(len(rows) == 1 and rows[0]["pid"] == proc.pid and rows[0]["mount_point"] == drive
                  and Path(rows[0]["store"]) == db, rows)
            return True
        try:
            deadline = time.monotonic() + 160
            while time.monotonic() < deadline:
                check(proc.poll() is None, log.name)
                if live() and root.is_dir():
                    break
                time.sleep(.25)
            else:
                raise TimeoutError(drive)
            note("mount", drive=drive, pid=proc.pid, manager=manager)
            yield proc
        finally:
            if proc.poll() is None and live():
                for retry in range(8):
                    try:
                        run(exe, "umount", drive)
                        break
                    except RuntimeError:
                        if retry == 7 or not live():
                            raise
                        time.sleep(2)
                check(proc.wait(timeout=90) == 0, "mount exit")
            check(proc.poll() is not None and not live(), "unmount")
            if crash:
                check(proc.returncode != 0, "expected simulated crash")
                deadline = time.monotonic() + 10
                while root.exists() and time.monotonic() < deadline:
                    time.sleep(.1)
                note("crashed")
            check(not root.exists(), "drive still present")
            if not crash:
                result = run(exe, "--store", db, "fsck", "--verify-packs", "--verify-stats")
                note("unmounted", fsck=result)


def layout(project, host, artifacts):
    project.mkdir()
    host.mkdir()
    artifacts.mkdir()
    if args.outer == "symlink":
        (project / "Library").symlink_to(host, target_is_directory=True)
    else:
        junction(project / "Library", host)
    junction(host / "Artifacts", artifacts)
    external.append((host / "Artifacts", artifacts))


def observe(label, path):
    def query(fn):
        try:
            return str(fn())
        except OSError as err:
            return "error " + str(err.winerror)
    note("path", label=label, path=str(path),
         stat=query(lambda: path.stat().st_mode), listing=query(lambda: os.listdir(path)[:3]),
         contents=query(lambda: (path / "ArtifactDB").read_text()), final=query(lambda: os.path.realpath(path, strict=True)))


def exercise():
    for label in ["one", "two"]:
        project = root / label
        host = work / label
        artifacts = root / ("objects-" + label)
        layout(project, host, artifacts)
        lib = project / "Library"
        via = lib / "Artifacts"
        for view, backing in [(lib, host), (via, artifacts)]:
            tmp = view / "new"
            tmp.write_text("temp")
            dest = view / "ArtifactDB"
            dest.write_text("old")
            tmp.replace(dest)
            check((backing / dest.name).read_text() == "temp", "replace")
            dest.unlink()
            dest.write_text(label)
            check((backing / dest.name).read_text() == label, "recreate")
            observe(label, view)
        observe("direct", artifacts)
        observe("back", host / "Artifacts")
        (artifacts / "child").mkdir()
        (artifacts / "child/ArtifactDB").write_text(label)
        observe("two hop child", via / "child")
        note("paths", label=label, file=os.path.realpath(lib / "ArtifactDB"))
        if args.outer == "symlink":
            check(sorted(os.listdir(via)) == ["ArtifactDB", "child"], "missing artifacts")
            check(os.listdir(via / "child") == ["ArtifactDB"], "missing child")
    check((root / "one/Library/Artifacts/ArtifactDB").read_text() == "one", "branch alias")
    unlink_dir(work / "two/Artifacts", root / "objects-two")
    check((root / "objects-two/ArtifactDB").read_text() == "two", "object lost")
    remove_library(root / "two/Library", work / "two")
    check((work / "two/ArtifactDB").read_text() == "two", "host lost")
    note("replace_recreate_branch_isolation_unlink_ok")


def remove_library(link, host):
    if link.is_symlink():
        check(link.samefile(host), link)
        link.unlink()
    else:
        unlink_dir(link, host)


def remount():
    check((work / "one/ArtifactDB").read_text() == "one", "detached NTFS")
    check(not (work / "one/Artifacts/ArtifactDB").exists(), "dangling target reachable")
    with mounted(args.manager):
        lib = root / "one/Library"
        check((lib / "ArtifactDB").read_text() == (lib / "Artifacts/ArtifactDB").read_text() == "one",
              "remount")
        if args.outer == "symlink":
            check("child" in os.listdir(lib / "Artifacts"), lib)
        unlink_dir(work / "one/Artifacts", root / "objects-one")
        check("ArtifactDB" in os.listdir(lib), lib)
        remove_library(lib, work / "one")
        note("remount_ok")
        matrix()
        if args.editor:
            unity(args.editor)


def lock_test(view, native):
    import lmdb
    for name in ("ArtifactDB", "SourceAssetDB"):
        path = view / name
        env = lmdb.open(str(path), subdir=False, map_size=64 << 20)
        try:
            with env.begin(write=True) as txn:
                txn.put(b"k", b"before")
            with env.begin() as snapshot:
                with env.begin(write=True) as writer:
                    writer.put(b"k", b"after")
                    child = subprocess.Popen([sys.executable, "-B", "-c", """
import lmdb, sys
env = lmdb.open(sys.argv[1], subdir=False, map_size=64 << 20)
with env.begin() as r:
    assert r.get(b'k') == b'before'
print('ready', flush=True)
with env.begin(write=True) as w:
    assert w.get(b'k') == b'after'
    w.put(b'k', b'child')
env.close()
""", str(native / name)], stdout=subprocess.PIPE, text=True)
                    try:
                        check(child.stdout.readline().strip() == "ready", "reader")
                        time.sleep(.25)
                        check(child.poll() is None, "concurrent writer")
                    except BaseException:
                        if child.poll() is None:
                            child.kill()
                        child.wait()
                        raise
                check(child.wait(timeout=30) == 0, "writer")
                check(snapshot.get(b"k") == b"before", "snapshot")
            with env.begin() as txn:
                check(txn.get(b"k") == b"child", "commit")
            env.sync()
        finally:
            env.close()
        check((native / (name + "-lock")).exists(), "lock location")
        for p in [path, view / (name + "-lock")]:
            p.unlink()
        env = lmdb.open(str(path), subdir=False, map_size=64 << 20)
        with env.begin() as txn:
            check(txn.get(b"k") is None, "new database")
        env.close()
        note("lmdb_ok", name=name, version=lmdb.__version__)


def attempt_link(view, native):
    try:
        view.symlink_to(native)
    except OSError as err:
        note("file_symlink_unavailable", winerror=err.winerror)
        return False
    return True


def bench(proc):
    host = work / "external"
    project = root / "bench"
    objects = root / "bench-objects"
    layout(project, host, objects)
    lib = project / "Library"
    size = 2048
    files = {"native": host / "ArtifactDB", "overlay": root / "ArtifactDB",
             "directory": lib / "ArtifactDB"}
    note("benchmark", outer=args.outer, size_mib=size)
    for name in ["native", "overlay"]:
        with files[name].open("xb", buffering=0) as f:
            for i in range(size):
                data = (i.to_bytes(4, "little") * 1024) * 256
                check(f.write(data) == len(data), i)
            os.fsync(f.fileno())
    symlink = root / "file-link"
    if attempt_link(symlink, files["native"]):
        files["symlink"] = symlink
    check(os.path.samefile(files["native"], files["directory"]), "not NTFS")
    count = 4096
    names = list(files)
    for trial in range(6):
        sample = random.Random(77 + trial).sample(range(size * 256), count)
        offsets = [x * 4096 for x in sample]
        expected = sum(x >> 8 for x in sample)
        names = names[1:] + names[:1]
        for name in names:
            with files[name].open("rb", buffering=0) as f:
                m = mmap.mmap(f.fileno(), 0, access=mmap.ACCESS_READ)
                def read(off):
                    f.seek(off)
                    return int.from_bytes(f.read(4096)[:4], "little")
                def touch(off):
                    return int.from_bytes(m[off:off+4], "little")
                try:
                    order = [("map_first", touch), ("map_repeat", touch), ("read", read)]
                    if trial % 2:
                        order = order[2:] + order[:2]
                    for op, fn in order:
                        cpu = cpu_ms(proc)
                        start = time.perf_counter()
                        got = sum(fn(off) for off in offsets)
                        dt = time.perf_counter() - start
                        check(got == expected, (got, expected))
                        note("read", trial=trial, mode=name, op=op, ops=round(count/dt),
                             cpu_ms=round(cpu_ms(proc)-cpu, 2))
                finally:
                    m.close()
    if "symlink" in files:
        check(symlink.is_symlink(), "lost symlink")
        symlink.unlink()
    files["directory"].unlink()
    files["overlay"].unlink()
    unlink_dir(host / "Artifacts", objects)
    remove_library(lib, host)


def matrix():
    for style in ("jj", "sj", "js", "ss"):
        lib = root / ("test-" + style)
        native = work / style
        art = root / ("art-" + style)
        art.mkdir()
        native.mkdir()
        (art / "ArtifactDB").write_text(style)
        links = [(lib, native), (native / "Artifacts", art)]
        created = []
        try:
            for (link, dest), kind in zip(links, style):
                if kind == "j":
                    junction(link, dest)
                else:
                    link.symlink_to(dest, target_is_directory=True)
                created.append((link, dest))
            via = lib / "Artifacts"
            observe(style, via)
            check((via / "ArtifactDB").read_text() == style, style)
            (via / "dir").mkdir()
            (via / "dir/file").write_bytes(b"test")
            note("matrix", style=style, listing=sorted(os.listdir(via)), sub=os.listdir(via / "dir"))
        except OSError as err:
            note("matrix_error", style=style, winerror=err.winerror, path=str(err.filename))
        finally:
            for link, dest in reversed(created):
                if link.is_symlink():
                    link.unlink()
                else:
                    unlink_dir(link, dest)


def unity(editor):
    check(editor and editor.is_file(), editor)
    valid = True
    for label in (("planB", "direct") if args.reverse else ("direct", "planB")):
        project = root / ("Unity-" + label)
        host = work / ("cache-" + label)
        art = root / ("data-" + label)
        if label == "planB":
            layout(project, host, art)
        else:
            project.mkdir()
            host = project / "Library"
            art = host / "Artifacts"
        try:
            for folder in ("Assets", "ProjectSettings", "Packages"):
                (project / folder).mkdir()
            (project / "ProjectSettings/ProjectVersion.txt").write_text("m_EditorVersion: " + args.version + "\n")
            (project / "Packages/manifest.json").write_text('{"dependencies":{}}')
            for i in range(64):
                (project / f"Assets/test{i}.txt").write_text(f"file {i}" * 500)
            for phase in ("import", "refresh"):
                if phase == "refresh":
                    (project / "Assets/test0.txt").write_text("changed")
                    (project / "Assets/extra.txt").write_text("new")
                log = work / f"unity-{label}-{phase}.log"
                start = time.monotonic()
                rc = subprocess.run([editor, "-batchmode", "-nographics", "-quit", "-noUpm",
                                     "-job-worker-count", "1", "-projectPath", project, "-logFile", log],
                                    env=dict(os.environ, APPDATA=env0["APPDATA"], LOCALAPPDATA=env0["LOCALAPPDATA"]),
                                    cwd=work, timeout=300, creationflags=subprocess.CREATE_NO_WINDOW,
                                    stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL).returncode
                duration = time.monotonic()-start
                marker = "test1.txt.meta" if phase == "import" else "extra.txt.meta"
                meta = (project / "Assets" / marker).is_file()
                sizes = {k: (host / k).stat().st_size for k in ("ArtifactDB", "SourceAssetDB")
                         if (host / k).is_file()}
                artifacts = sum(len(files) for _, _, files in os.walk(art)) if art.exists() else 0
                lib = project / "Library"
                intact = label == "direct" or ((lib.is_junction() or lib.is_symlink()) and (host / "Artifacts").is_junction())
                note("unity", variant=label, phase=phase, code=rc, seconds=round(duration, 2),
                     meta=meta, sizes=sizes, artifacts=artifacts, intact=intact)
                if rc or not meta or len(sizes) != 2 or not artifacts or not intact:
                    valid = False
                    break
        finally:
            if label == "planB" and (host / "Artifacts").is_junction():
                unlink_dir(host / "Artifacts", art)
    check(valid, "Unity failed, see run logs")


def copy_probe():
    sample = random.Random(18).randbytes(128 * 1024)
    with mounted():
        for name in ("a", "b"):
            layout(root / name, work / name, root / ("objects-" + name))
            lib = root / name / "Library"
            (lib / "ArtifactDB").write_text(name)
            (lib / "Artifacts/payload").write_bytes(sample)
    note("dedup", result=run(exe, "--store", db, "dedup", "main", "--idle", "0"))
    with closing(sqlite3.connect((db / "meta.v2.sqlite").as_uri() + "?mode=ro", uri=True)) as conn:
        rows = conn.execute("SELECT raw_len,refcount FROM chunks").fetchall()
        check(rows and sum(r[0] for r in rows) == len(sample) and all(r[1] == 2 for r in rows), rows)
    run(exe, "--store", db, "cp", "a", "clone")
    with mounted():
        for name in ("a", "b"):
            check((root / name / "Library/Artifacts/payload").read_bytes() == sample, name)
        clone = root / "clone/Library"
        alias = clone.samefile(work / "a")
        note("copied_library", same_directory=alias, chunks=rows)
        check((clone / "ArtifactDB").read_text() == "a", "copied link")
        remove_library(clone, work / "a")
        check((root / "a/Library/ArtifactDB").read_text() == "a", "original")
        check((root / "b/Library/ArtifactDB").read_text() == "b", "independent")


def execute():
    if args.stage == "copy":
        check(not args.manager, "copy uses two ordinary mounts")
        copy_probe()
        return
    with mounted(args.manager) as proc:
        if args.stage == "paths":
            exercise()
        if args.stage in ("lmdb", "integration"):
            layout(root / "project", work / "native", root / "objects")
            lock_test(root / "project/Library", work / "native")
        if args.stage in ("io", "integration"):
            bench(proc)
        if args.stage in ("unity", "integration"):
            unity(args.editor)
    if args.stage == "paths":
        remount()
    if args.stage in ("unity", "integration"):
        note("dedup", result=run(exe, "--store", db, "dedup", "main", "--idle", "0"))
        note("post_dedup", fsck=run(exe, "--store", db, "fsck", "--verify-packs", "--verify-stats"))


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("base", type=Path)
    parser.add_argument("stage", choices=("paths", "lmdb", "io", "unity", "copy", "integration"))
    parser.add_argument("--reverse", action="store_true")
    parser.add_argument("--manager", action="store_true")
    parser.add_argument("--editor", type=Path)
    parser.add_argument("--version", default="2022.3.62f1")
    parser.add_argument("--outer", choices=("junction", "symlink"), default="symlink")
    parser.add_argument("--published", action="store_true")
    args = parser.parse_args()
    kernel = ctypes.WinDLL("kernel32", use_last_error=True)
    me = ctypes.c_void_p(-1)
    allowed = ctypes.c_size_t()
    system = ctypes.c_size_t()
    check(kernel.GetProcessAffinityMask(me, ctypes.byref(allowed), ctypes.byref(system)), "CPU mask")
    check(allowed.value.bit_count() <= 2, "restrict this shell to one or two CPUs first")
    base = args.base.resolve(strict=True)
    check(base.parent == Path(__file__).resolve().parents[1] / "target", base)
    exe = base / ("published/dedupfs.exe" if args.published else "build/release/dedupfs.exe")
    check(exe.is_file(), exe)
    work = Path(tempfile.mkdtemp(prefix=args.stage + "-", dir=base))
    print(work, flush=True)
    db = work / "db"
    drive = free_drive()
    root = Path(drive + "\\")
    env0 = os.environ.copy()
    for k in ["LOCALAPPDATA", "APPDATA", "TEMP", "TMP"]:
        (work / k).mkdir(exist_ok=True)
        os.environ[k] = str(work / k)
    os.environ["PYTHONPATH"] = str(base / "deps")
    sys.path.insert(0, os.environ["PYTHONPATH"])
    run(exe, "init", db)
    external = []
    try:
        execute()
    finally:
        # A dangling return link must not follow the next user of the drive letter.
        for link, target in external:
            if link.is_junction() and os.readlink(link).endswith(str(target)):
                link.rmdir()
    note("pass", stage=args.stage)
