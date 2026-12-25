"""P18-C6, Windows only. See docs/perf-results/p18-c6.md for the isolated build."""
import argparse
import ctypes
import mmap
import os
from pathlib import Path
import random
import re
import shutil
import subprocess
import sys
import tempfile
import time

import bench_p18 as lab
from bench_p18_c import metadata, payload, pipe_request, VAR
from bench_p8 import check, cpu_ms, free_drive, run

MODES = ("ntfs", "v2", "direct")
NAMES = ("ArtifactDB", "SourceAssetDB")
FILES = [name + suffix for name in NAMES for suffix in ("", "-lock")]
MIB = 1 << 20


def mount(direct=False, *, ordinary=False):
    if direct:
        os.environ[VAR] = "direct/Library"
    else:
        os.environ.pop(VAR, None)
    return lab.mounted(manager=direct and opts.manager and not ordinary, meta_mode="resident")


def check_paths():
    rows = metadata("direct/Library")
    for name in FILES:
        view = libs["direct"] / name
        check(view.is_symlink() and view.samefile(payload(rows[name.upper()][0])), view)
        check(not (libs["v2"] / name).is_symlink(), name)
    check(not (libs["direct"] / "Artifacts").is_symlink(), "unexpected link")


def rotation(i):
    order = MODES[i % 3:] + MODES[:i % 3]
    return order if i < 3 else order[::-1]


def measure(proc, mode, trial, op, n, fn, expected):
    cpu = cpu_ms(proc)
    start = time.perf_counter()
    got = fn()
    elapsed = time.perf_counter() - start
    check(got == expected, (op, got, expected))
    lab.note("io", mode=mode, trial=trial, op=op, count=n, seconds=round(elapsed, 7),
             ops=round(n / elapsed), daemon_ms=round(cpu_ms(proc) - cpu, 2))


def key(i):
    return i.to_bytes(4, "little")


def seed_io():
    import lmdb
    native = libs["ntfs"]
    native.mkdir(parents=True)
    with (native / "ArtifactDB").open("xb", buffering=0) as f:
        for i in range(1 if opts.stage == "lmdb" else 2048):
            check(f.write(key(i) * (MIB // 4)) == MIB, i)
        os.fsync(f.fileno())
    (native / "ArtifactDB-lock").touch()
    with lmdb.open(str(native / "SourceAssetDB"), subdir=False, map_size=128 * MIB) as env:
        with env.begin(write=True) as w:
            for i in range(32768):
                w.put(key(i), key(i) * 256)
    for mode in ("direct", "v2"):
        libs[mode].mkdir(parents=True)
        for name in FILES:
            with (native / name).open("rb") as src, (libs[mode] / name).open("xb") as dst:
                shutil.copyfileobj(src, dst, MIB)
                dst.flush()
                os.fsync(dst.fileno())


def bench_io(proc):
    import lmdb
    check_paths()
    for trial in range(6):
        rng = random.Random(77 + trial)
        # Keep the read and mapped samples disjoint across the entire run.
        width = 2048 * 256 // 12
        start = 2 * trial * width
        pages = rng.sample(range(start, start + width), 4096)
        reads = rng.sample(range(start + width, start + width * 2), 4096)
        keys = rng.sample(range(32768), 4096)
        for mode in rotation(trial):
            def timed(op, n, fn, expected):
                measure(proc, mode, trial, op, n, fn, expected)
            with (libs[mode] / "ArtifactDB").open("rb", buffering=0) as f:
                check(os.fstat(f.fileno()).st_size == 2048 * MIB, mode)
                with mmap.mmap(f.fileno(), 0, access=mmap.ACCESS_READ) as m:
                    def touch():
                        return sum(int.from_bytes(m[p*4096:p*4096+4], "little") for p in pages)
                    for op in ("first_map", "repeat_map"):
                        timed(op, len(pages), touch, sum(p >> 8 for p in pages))

                def random_read():
                    total = 0
                    for p in reads:
                        f.seek(p * 4096)
                        data = f.read(4096)
                        check(len(data) == 4096, p)
                        total += int.from_bytes(data[:4], "little")
                    return total
                timed("read4k", len(reads), random_read, sum(p >> 8 for p in reads))

            path = str(libs[mode] / "SourceAssetDB")
            with lmdb.open(path, subdir=False, map_size=128 * MIB) as env:
                with env.begin() as r:
                    fetch = lambda: sum(int.from_bytes(r.get(key(i))[:4], "little") for i in keys)
                    timed("lmdb_first", len(keys), fetch, sum(keys))
                    timed("lmdb_repeat", len(keys), fetch, sum(keys))

                def write():
                    for i in range(24):
                        with env.begin(write=True) as w:
                            w.put(key(32768 + i), key(trial) * 256)
                timed("commit", 24, write, None)
            with lmdb.open(path, subdir=False, readonly=True, map_size=128 * MIB) as env:
                with env.begin() as r:
                    check(all(r.get(key(32768+i)) == key(trial)*256 for i in range(24)), mode)


def lmdb_controls(proc):
    """Fresh LMDB environments, without commits. Vary open mode and page residency."""
    import lmdb
    check_paths()
    for trial in range(6):
        keys = random.Random(320 + trial).sample(range(32768), 4096)
        cases = ["rw", "ro", "pretouch"]
        for case in cases[trial % 3:] + cases[:trial % 3]:
            for mode in rotation(trial):
                path = libs[mode] / "SourceAssetDB"
                with lmdb.open(str(path), subdir=False, readonly=case == "ro", map_size=128*MIB) as env:
                    with env.begin() as r:
                        if case == "pretouch":
                            # Exclude the cost of reading the entire file. Diagnostic only.
                            with path.open("rb") as file:
                                while file.read(MIB):
                                    pass
                        def get():
                            return sum(int.from_bytes(r.get(key(i))[:4], "little") for i in keys)
                        measure(proc, mode, trial, case, len(keys), get, sum(keys))
                        measure(proc, mode, trial, case + "_repeat", len(keys), get, sum(keys))


def large_test():
    """Scale the mapping to 2 GiB without opening a live Unity database."""
    import lmdb
    size = 2048 * MIB
    count = 500000
    native = libs["ntfs"]
    native.mkdir(parents=True)
    with lmdb.open(str(native / "ArtifactDB"), subdir=False, map_size=size) as env:
        for begin in range(0, count, 5000):
            with env.begin(write=True) as w:
                for i in range(begin, begin + 5000):
                    check(w.put(i.to_bytes(4, "big"), key(i) * 600, append=True), i)
        lab.note("large", pages=env.info()["last_pgno"] + 1, **env.stat())
    with mount():
        for mode in ("direct", "v2"):
            lib = libs[mode]
            lib.mkdir(parents=True)
            with (native / "ArtifactDB").open("rb") as src, (lib / "ArtifactDB").open("xb") as dst:
                shutil.copyfileobj(src, dst, MIB)
                dst.flush()
                os.fsync(dst.fileno())
            for name in FILES[1:]:
                (lib / name).touch()
    with mount(True) as proc:
        check_paths()
        for trial in range(6):
            sample = random.Random(900 + trial).sample(range(count), 8192)
            for mode in rotation(trial):
                path = libs[mode] / "ArtifactDB"
                check(path.stat().st_size == size, path)
                with lmdb.open(str(path), subdir=False, map_size=size) as env:
                    with env.begin() as r:
                        check(r.stat()["entries"] == count, mode)
                        for op, ids in (("first", sample[:4096]), ("repeat", sample[:4096]),
                                        ("next", sample[4096:])):
                            def get():
                                return sum(int.from_bytes(r.get(i.to_bytes(4, "big"))[:4], "little") for i in ids)
                            measure(proc, mode, trial, op, len(ids), get, sum(ids))
    with mount():
        for mode in MODES:
            path = libs[mode] / "ArtifactDB"
            check(not path.is_symlink() and path.stat().st_size == size, path)
            path.unlink()


def io_test():
    import lmdb
    with mount():
        seed_io()
    lab.note("seeded", lmdb=lmdb.__version__)
    with mount(True) as proc:
        if opts.stage == "lmdb":
            lmdb_controls(proc)
            return
        bench_io(proc)
    with mount():
        for mode in MODES:
            with lmdb.open(str(libs[mode] / "SourceAssetDB"), subdir=False, readonly=True,
                           map_size=128 * MIB) as env:
                with env.begin() as r:
                    check(r.get(key(32768)) == key(5)*256, mode)
            # Release the large synthetic file after the fallback readback.
            large = libs[mode] / "ArtifactDB"
            check(not large.is_symlink() and large.stat().st_size == 2048 * MIB, large)
            large.unlink()
    lab.note("fallback_ok")


def make_project(project):
    for folder in ("Assets", "ProjectSettings", "Packages"):
        (project / folder).mkdir(parents=True)
    (project / "ProjectSettings/ProjectVersion.txt").write_text(f"m_EditorVersion: {opts.version}\n")
    (project / "Packages/manifest.json").write_text('{"dependencies":{}}')
    for i in range(1024):
        (project / f"Assets/item{i}.txt").write_text(f"sample {i}\n" * 256)


def unity(proc, mode, phase, trial):
    project = libs[mode].parent
    assets = project / "Assets"
    if phase == "refresh":
        for i in range(16):
            (assets / f"item{i}.txt").write_text(f"trial {trial} changed {i}\n" * 256)
        for i in range(8):
            (assets / f"new{trial}-{i}.txt").write_text(f"new {trial} {i}")
    log = lab.work / f"{mode}-{phase}-{trial}.log"
    cpu = cpu_ms(proc)
    start = time.perf_counter()
    adb = ["-adb2"] if opts.version.startswith("2019.") else []
    result = subprocess.run([opts.editor, "-batchmode", "-nographics", "-quit", "-noUpm", *adb,
                             "-job-worker-count", "1", "-projectPath", project, "-logFile", log],
                            env=editor_env, cwd=lab.work, timeout=300,
                            creationflags=subprocess.CREATE_NO_WINDOW, stdin=subprocess.DEVNULL,
                            stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    elapsed = time.perf_counter() - start
    delta = cpu_ms(proc) - cpu
    text = log.read_text("utf8", errors="replace")
    refresh = re.findall(r"Asset Pipeline Refresh .*?Total: ([\d.]+) seconds", text)
    if opts.version.startswith("2019."):
        refresh = re.findall(r"Refresh completed in ([\d.]+) seconds", text)
    imports = re.findall(r"Start importing Assets/((?:item|new)[\d-]+\.txt) ", text)
    names = [name for name in FILES if (libs[mode] / name).is_file()]
    expected = 1024 if phase == "import" else 1048 if phase == "rebuild" else 24 if phase == "refresh" else 0
    lab.note("unity", mode=mode, phase=phase, trial=trial, code=result.returncode,
             seconds=round(elapsed, 4), pipeline=round(sum(map(float, refresh)), 5),
             daemon_ms=round(delta, 2), imports=len(set(imports)), files=names,
             sizes=[(libs[mode] / name).stat().st_size for name in names],
             curl=text.count("Curl error"), success="Exiting batchmode successfully" in text)
    check(result.returncode == 0 and "Exiting batchmode successfully" in text and refresh, log)
    check(all(name in names for name in NAMES) and (libs[mode] / "Artifacts").is_dir(), log)
    check((assets / "item1023.txt.meta").is_file(), log)
    if phase == "refresh":
        check((assets / f"new{trial}-7.txt.meta").is_file(), log)
    check(len(set(imports)) == expected, (log, expected, len(set(imports))))


def cleanup_test():
    # Only fixture paths, never accept a caller-supplied project or mount.
    with mount(True, ordinary=True) as proc:
        check_paths()
        check(pipe_request(proc, "rm\tdirect/Library").startswith("ERR "), "active Library deleted")
        for name in ("v2/oldCache", "direct/oldCache", "v2/Library"):
            check(pipe_request(proc, "rm\t" + name).startswith("OK "), name)
            check(not (lab.root / name).exists(), name)
        check_paths()
        unity(proc, "direct", "after-cleanup", 0)
    with mount() as proc:
        check(not (libs["direct"] / "ArtifactDB").is_symlink(), "projection still enabled")
        check(pipe_request(proc, "rm\tdirect/Library").startswith("OK "), "fallback remove")
        for mode in ("direct", "v2"):
            check(not libs[mode].exists() and (libs[mode].parent / "Assets/item0.txt").is_file(), mode)
    lab.note("cleanup_ok")


def unity_test():
    check(opts.editor and opts.editor.is_file(), opts.editor)
    with mount() as proc:
        for mode in MODES:
            make_project(libs[mode].parent)
            unity(proc, mode, "import", 0)
        lab.note("prepared")
    with mount(True) as proc:
        check_paths()
        for trial in range(3):
            for j, phase in enumerate(("open", "refresh")):
                for mode in rotation(2 * trial + j):
                    unity(proc, mode, phase, trial)
                    check_paths()
        try:
            libs["direct"].rename(libs["direct"].with_name("oldCache"))
        except PermissionError:
            lab.note("protected")
        else:
            raise AssertionError("projected Library unexpectedly moved")
    # Rebuild only the disposable fixtures, with projection explicitly disabled.
    with mount() as proc:
        for mode in MODES:
            lib = libs[mode]
            check(not lib.is_symlink() and not (lib / "ArtifactDB").is_symlink(), lib)
            old = lib.with_name("oldCache")
            lib.rename(old)
            unity(proc, mode, "rebuild", 0)
            check(not (old / "ArtifactDB").samefile(lib / "ArtifactDB"), "failed rebuild")
    with mount(True, ordinary=True) as proc:
        check_paths()
        unity(proc, "direct", "reopen", 0)
    lab.note("dedup", result=run(lab.exe, "--store", lab.db, "dedup", "main", "--idle", "0"))
    lab.note("post_dedup", fsck=run(lab.exe, "--store", lab.db, "fsck", "--verify-packs", "--verify-stats"))
    cleanup_test()


if __name__ == "__main__":
    ap = argparse.ArgumentParser()
    ap.add_argument("base", type=Path)
    ap.add_argument("stage", choices=("io", "unity", "lmdb", "large"))
    ap.add_argument("--manager", action="store_true")
    ap.add_argument("--editor", type=Path)
    ap.add_argument("--version", choices=("2019.4.25f1", "2022.3.62f1"), default="2019.4.25f1")
    opts = ap.parse_args()
    base = opts.base.resolve(strict=True)
    check(base.parent == Path(__file__).resolve().parents[1] / "target", base)
    mask, system = ctypes.c_size_t(), ctypes.c_size_t()
    check(ctypes.windll.kernel32.GetProcessAffinityMask(ctypes.c_void_p(-1), ctypes.byref(mask), ctypes.byref(system))
          and mask.value.bit_count() <= 2, "restrict shell to <=2 CPUs")
    lab.exe = base / "build/release/dedupfs.exe"
    lab.work = Path(tempfile.mkdtemp(prefix=opts.stage + "-", dir=base))
    lab.db = lab.work / "db"
    lab.drive = free_drive()
    lab.root = Path(lab.drive + "\\")
    libs = {"ntfs": lab.work / "native/Library", "v2": lab.root / "v2/Library",
            "direct": lab.root / "direct/Library"}
    os.environ.pop(VAR, None)
    editor_env = os.environ.copy()
    for k in ("LOCALAPPDATA", "APPDATA", "TEMP", "TMP"):
        (lab.work / k).mkdir()
        os.environ[k] = str(lab.work / k)
    for k in ("TEMP", "TMP"):
        editor_env[k] = os.environ[k]
    sys.path.insert(0, str(base / "deps"))
    print(lab.work, flush=True)
    lab.note("start", stage=opts.stage, manager=opts.manager, drive=lab.drive, cpus=mask.value.bit_count(),
             version=opts.version if opts.stage == "unity" else None)
    run(lab.exe, "init", lab.db)
    if opts.stage == "large":
        large_test()
    elif opts.stage != "unity":
        io_test()
    else:
        unity_test()
    lab.note("pass")
