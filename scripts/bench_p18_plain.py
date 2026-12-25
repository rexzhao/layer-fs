"""Disposable P18 NTFS conversion experiments. Never accepts an existing store."""
import argparse
from contextlib import ExitStack
import ctypes as c
import hashlib
import multiprocessing
import msvcrt
import os
from pathlib import Path
import shutil
import struct
import sys
import tempfile
import time

import bench_p18 as lab
import bench_p18_c6 as c6
import bench_p18_lmdb as lm
from bench_p18_c import VAR, metadata, payload
from bench_p18_c6 import FILES, NAMES, MIB
from bench_p8 import check, free_drive, run
from p18_wintrace import kernel

LIB = "direct/Library"
SPARSE = 0x200


def physical():
    rows = metadata(LIB)
    return {name: payload(rows[name.upper()][0]) for name in NAMES}


def digest(path):
    with path.open("rb") as f:
        return hashlib.file_digest(f, "sha256").digest()


def guard(path, share=0, *, rename=False):
    # Deny concurrent data access. FILE_SHARE_DELETE lets us replace a guarded name.
    access = 0x80000000 | (0x10000 if rename else 0)
    h = kernel.CreateFileW(str(path), access, share, None, 3, 0x00200000, None)
    if h == c.c_void_p(-1).value:
        raise c.WinError(c.get_last_error())
    return os.fdopen(msvcrt.open_osfhandle(h, os.O_RDONLY | os.O_BINARY), "rb")


def publish(staged, path):
    # FileRenameInfoEx on x64. Keep our own guard on the original until publication.
    name = str(path).encode("utf-16-le")
    info = struct.pack("<I4xQI", 3, 0, len(name)) + name + b"\0\0"
    handle = c.c_void_p(msvcrt.get_osfhandle(staged.fileno()))
    if not kernel.SetFileInformationByHandle(handle, 22, info, len(info)):
        raise c.WinError(c.get_last_error())


def rewrite(work, staging, fault=None):
    # Only called on the fresh, private db created by this process. No online use.
    lab.work, lab.db = work, work/"db"
    check(work.parent.parent == Path(__file__).resolve().parents[1]/"target"
          and work.name.startswith("plain-") and lab.db.resolve(strict=True) == lab.db
          and staging.parent == work and staging.resolve(strict=True) == staging, work)
    start = time.perf_counter()
    with ExitStack() as hold:
        check(not any((lab.db/"mounts").glob("mount-*.lock")), "mounted")
        hold.enter_context(guard(lab.db/"writers.guard"))
        hold.enter_context(guard(lab.db/"pack.lock"))
        check((lab.db/"overlay/1/.clean").read_bytes() == b"clean", "dirty")
        rows = metadata(LIB)
        hold.enter_context(guard(lab.db/"meta.v2.sqlite"))
        sources = []
        for name in FILES:
            ino, size, _ = rows[name.upper()]
            path = payload(ino)
            if name not in NAMES and not path.exists():  # lock still in slab
                continue
            st = path.lstat()
            check(path.resolve(strict=True) == path and path.is_file() and st.st_nlink == 1
                  and not st.st_file_attributes & (0x400 | 1) and st.st_size == size, name)
            src = hold.enter_context(guard(path, 4 if name in NAMES else 0))
            check(os.path.samestat(st, os.fstat(src.fileno())), "file changed")
            if name in NAMES and st.st_file_attributes & SPARSE:
                sources.append((name, path, src, st))
        total = sum(st.st_size for _, _, _, st in sources)
        free = 0 if fault == "space" else shutil.disk_usage(work).free
        check(free >= total + 64*MIB, "space")
        ready = []
        for name, path, src, st in sources:
            tmp = staging/name
            sha = hashlib.sha256()
            with tmp.open("xb") as out:
                while block := src.read(MIB):
                    sha.update(block)
                    out.write(block)
                    if fault == "copy":
                        os._exit(71)
                out.flush()
                os.utime(tmp, ns=(st.st_atime_ns, st.st_mtime_ns))
                os.fsync(out.fileno())
            if fault == "corrupt" and name == NAMES[1]:
                with tmp.open("r+b") as f:
                    f.write(b"x")
            staged = hold.enter_context(guard(tmp, rename=True))
            check(hashlib.file_digest(staged, "sha256").digest() == sha.digest(), "checksum")
            fresh = os.fstat(staged.fileno())
            check(fresh.st_size == st.st_size and fresh.st_mtime_ns == st.st_mtime_ns
                  and not fresh.st_file_attributes & SPARSE and fresh.st_dev == st.st_dev, name)
            ready.append((staged, path))
        for staged, path in ready:
            publish(staged, path)
            if fault == "publish":
                os._exit(72)
    lab.note("rewrite", files=len(ready), bytes=total, seconds=round(time.perf_counter()-start, 4))
    return len(ready)


def convert(fault=None):
    with tempfile.TemporaryDirectory(dir=lab.work) as tmp:
        if fault in ("copy", "publish"):
            child = multiprocessing.Process(target=rewrite, args=(lab.work, Path(tmp), fault))
            child.start()
            child.join()
            check(child.exitcode == (71 if fault == "copy" else 72), child.exitcode)
            lab.note("interrupted", at=fault)
        else:
            return rewrite(lab.work, Path(tmp), fault)


def refused(fault, expected):
    try:
        convert(fault)
    except (OSError, RuntimeError) as e:
        check(getattr(e, "winerror", None) == expected or str(e) == expected, str(e))
        lab.note("refused", reason=expected)
    else:
        raise AssertionError(expected)


def mount(direct=False):
    if direct:
        os.environ[VAR] = LIB
    else:
        os.environ.pop(VAR, None)
    return lab.mounted(meta_mode="resident")


def flags():
    return [int(bool(p.stat().st_file_attributes & SPARSE)) for p in physical().values()]


def safety():
    with mount():
        lib.mkdir(parents=True)
        for name in FILES:
            with (lib/name).open("xb") as out:
                out.write(name.encode())
                if name in NAMES:
                    out.seek(8*MIB)
                    out.write(b"end")
                    out.truncate(16*MIB)
        refused(None, "mounted")
    before = metadata(LIB)
    paths = physical()
    original = {n: digest(p) for n, p in paths.items()}
    for name, p in paths.items():
        st = p.stat()
        lm.sparse(p, True)
        with p.open("r+b") as out:
            out.truncate(len(name))
            out.seek(8*MIB)
            out.write(b"end")
            out.truncate(st.st_size)
        os.utime(p, ns=(st.st_atime_ns, st.st_mtime_ns))
        check(digest(p) == original[name], "hole contents")
    check(flags() == [1, 1], "need sparse files")

    def intact():
        check(metadata(LIB) == before and all(digest(p) == original[n] for n, p in paths.items()), "data")

    with paths[NAMES[1]].open("rb"):
        refused(None, 32)
    with (lab.db/"writers.guard").open("rb"):
        refused(None, 32)
    marker = lab.db/"overlay/1/.clean"
    check(marker.read_bytes() == b"clean", "expected clean shutdown")
    marker.write_bytes(b"dirty")
    refused(None, "dirty")
    marker.write_bytes(b"clean")
    with (lab.db/"meta.v2.sqlite").open("rb"):
        refused(None, 32)
    alias = lab.work/"extra-link"
    os.link(paths[NAMES[0]], alias)
    refused(None, NAMES[0])
    alias.unlink()
    refused("space", "space")
    refused("corrupt", "checksum")
    intact()
    check(flags() == [1, 1], "published before verification")
    convert("copy")
    intact()
    check(flags() == [1, 1], "premature publish")
    convert("publish")
    intact()
    check(flags() == [0, 1], "partial publish")
    check(convert() == 1 and flags() == [0, 0] and convert() == 0, "restart")
    intact()
    for direct in (True, False):
        with mount(direct):
            for n in NAMES:
                check((lib/n).is_symlink() == direct and digest(lib/n) == original[n], n)
            for n in FILES:
                if n not in NAMES:
                    check((lib/n).read_bytes() == n.encode(), "lock bytes")


def real():
    sample = opts.samples.resolve(strict=True)
    check(sample.parent == base.parent, sample)
    fixture = sample/"fixture/Library"
    check(fixture.resolve(strict=True) == fixture, fixture)
    sys.path.insert(0, str(sample/"deps"))
    lm.dll = c.CDLL(str(sample/"engine/unity_lmdb.dll"))
    lm.dll.mdb_strerror.restype = lm.dll.mdb_version.restype = c.c_char_p
    lm.opts = argparse.Namespace(count=4096, rounds=6)
    keys = {n: lm.sample_keys(fixture/n, table) for n, table in lm.TABLES.items()}
    expected = {n: digest(fixture/n) for n in NAMES}
    with mount():
        lib.mkdir(parents=True)
        for n in NAMES:
            with (fixture/n).open("rb") as src, (lib/n).open("xb") as out:
                shutil.copyfileobj(src, out, MIB)
                out.flush()
                os.fsync(out.fileno())
            (lib/(n+"-lock")).touch()
    paths = physical()
    lab.note("seed", sparse=flags(), lmdb=lm.dll.mdb_version(None, None, None).decode())
    lm.trace = lm.Trace(base.drive)
    lm.rows = []
    for phase, direct in (("v2", False), ("sparse", True), ("plain", True),
                          ("remount", True), ("fallback", False)):
        if phase == "plain":
            before = metadata(LIB)
            check(convert() == 2 and flags() == [0, 0], "conversion")
            check(before == metadata(LIB) and convert() == 0, "repeat")
        with mount(direct) as proc:
            lm.proc = proc
            for n in NAMES:
                check((lib/n).is_symlink() == direct, n)
                if direct:
                    check((lib/n).samefile(paths[n]), n)
            for trial in range(lm.opts.rounds):
                for n, table in lm.TABLES.items():
                    lm.label = dict(state=phase, trial=trial, db=n, count=lm.opts.count,
                                    sparse=int(bool(paths[n].stat().st_file_attributes & SPARSE)))
                    lm.measured("idle", lambda: time.sleep(.1))
                    lm.probe(lib/n, table, keys[n][2*trial:2*trial+2], "unity")
                    lm.measured("idle_after", lambda: time.sleep(.1))
                lm.save()
        status = flags()
        lab.note("phase", phase=phase, sparse=status)
        if phase in ("v2", "sparse"):
            check(status == [1, 1], "expected actual v2 sparse files")
        if phase in ("plain", "remount"):
            check(status == [0, 0], "became sparse")
        for n, path in paths.items():
            check(digest(path) == expected[n], (n, phase))
    lm.trace.close()


def unity():
    check(opts.editor and opts.editor.is_file(), "Unity 2019 editor required")
    opts.version = "2019.4.25f1"
    c6.opts, c6.libs = opts, {"direct": lib}
    with mount() as proc:
        c6.make_project(lib.parent)
        c6.unity(proc, "direct", "import", 0)
    initial = metadata(LIB)
    check(flags() == [1, 1], "editor did not create two sparse files")
    contents = {n: digest(p) for n, p in physical().items()}
    check(convert() == 2 and initial == metadata(LIB), "logical metadata changed")
    check(all(digest(p) == contents[n] for n, p in physical().items()), "changed bytes")
    for trial, direct in enumerate((True, True, False, True)):
        if trial == 3:
            check(convert() == sum(old_flags), "reconvert")
        with mount(direct) as proc:
            for name in FILES:
                p = lib/name
                check(p.is_symlink() == direct, name)
                if direct and name in NAMES:
                    check(p.samefile(physical()[name]), "database identity")
            c6.unity(proc, "direct", "open", trial)
            if trial == 0:
                for i in range(1536):
                    (lib.parent/f"Assets/scale{i}.txt").write_text(f"scale {i}\n")
                c6.unity(proc, "direct", "refresh", trial)
                log = (lab.work/"direct-refresh-0.log").read_text("utf8", errors="replace")
                check(log.count("Start importing Assets/scale") == 1536, "growth import")
            if trial == 2:
                c6.unity(proc, "direct", "refresh", trial)
            if trial:
                check((lib.parent/"Assets/scale1535.txt.meta").is_file(), "missing asset")
        old_flags = flags()
        rows = metadata(LIB)
        sizes = [rows[n.upper()][1] for n in NAMES]
        lab.note("editor_state", trial=trial, direct=direct, sparse=old_flags, sizes=sizes)
        check(all(p.stat().st_size == rows[n.upper()][1] for n,p in physical().items()), "size")
        check(all(rows[n.upper()][0] == initial[n.upper()][0] for n in NAMES), "inode")
        if direct:
            check(old_flags == [0, 0], "projection became sparse")
    lab.note("dedup", result=run(lab.exe, "--store", lab.db, "dedup", "main", "--idle", "0"))
    lab.note("final", result=run(lab.exe, "--store", lab.db, "fsck", "--verify-packs", "--verify-stats"))


if __name__ == "__main__":
    ap = argparse.ArgumentParser()
    ap.add_argument("base", type=Path)
    ap.add_argument("stage", choices=("safety", "real", "unity"))
    ap.add_argument("--samples", type=Path)
    ap.add_argument("--editor", type=Path)
    opts = ap.parse_args()
    base = opts.base.resolve(strict=True)
    check(base.parent == Path(__file__).resolve().parents[1]/"target", base)
    mask, system = c.c_size_t(), c.c_size_t()
    check(kernel.GetProcessAffinityMask(c.c_void_p(-1), c.byref(mask), c.byref(system))
          and mask.value.bit_count() <= 2, "limit CPU affinity")
    lab.exe = base/"build/release/dedupfs.exe"
    lab.work = Path(tempfile.mkdtemp(prefix="plain-"+opts.stage+"-", dir=base))
    print(lab.work, flush=True)
    lab.db = lab.work/"db"
    lab.drive = free_drive()
    lab.root = Path(lab.drive+"\\")
    lib = lab.root/LIB
    os.environ.pop(VAR, None)
    c6.editor_env = os.environ.copy()
    for var in ("LOCALAPPDATA", "APPDATA", "TEMP", "TMP"):
        (lab.work/var).mkdir()
        os.environ[var] = str(lab.work/var)
    for var in ("TEMP", "TMP"):
        c6.editor_env[var] = os.environ[var]
    run(lab.exe, "init", lab.db)
    if opts.stage == "safety":
        safety()
    elif opts.stage == "real":
        real()
    else:
        unity()
    lab.note("pass")
