"""P18. Private fixtures only. See docs/perf-results/p18-lmdb.md."""
import argparse
from contextlib import contextmanager
import ctypes as c
import csv
import hashlib
import mmap
import msvcrt
import os
from pathlib import Path
import random
import shutil
import sys
import tempfile
import time
import zlib

import bench_p18 as lab
from bench_p18_c import VAR, metadata, payload
from bench_p18_c6 import key, rotation
from bench_p8 import check, free_drive, run
from p18_wintrace import Trace, delta

TABLES = {"ArtifactDB": b"VersionMetaInfo", "SourceAssetDB": b"GuidToPath"}
MIB = 1 << 20
PTR = c.c_void_p
REF = c.byref
RDONLY = 0x20000
NOSUBDIR = 0x4000


class Val(c.Structure):
    _fields_ = [("size", c.c_size_t), ("data", PTR)]


@contextmanager
def unity_db(path, table, readonly):
    """Use the project's bundled LMDB, one read transaction, no custom comparators."""
    env, txn, db = PTR(), PTR(), c.c_uint()
    def call(fn, *args):
        rc = fn(*args)
        if rc:
            raise OSError(rc, dll.mdb_strerror(rc))
    call(dll.mdb_env_create, REF(env))
    try:
        call(dll.mdb_env_set_maxdbs, env, 16)
        call(dll.mdb_env_set_mapsize, env, c.c_size_t(path.stat().st_size))
        call(dll.mdb_env_open, env, str(path).encode("utf8"), NOSUBDIR | (RDONLY if readonly else 0), 0o777)
        call(dll.mdb_txn_begin, env, None, RDONLY, REF(txn))
        try:
            call(dll.mdb_dbi_open, txn, table, 0, REF(db))
            value = Val()
            def get(k):
                key = Val(len(k), c.cast(c.c_char_p(k), PTR))
                call(dll.mdb_get, txn, db, REF(key), REF(value))
                return c.string_at(value.data, value.size)
            yield get
        finally:
            dll.mdb_txn_abort(txn)
    finally:
        dll.mdb_env_close(env)


@contextmanager
def python_db(path, table, readonly):
    import lmdb
    with lmdb.open(str(path), subdir=False, readonly=readonly, max_dbs=16,
                   map_size=path.stat().st_size) as env:
        with env.begin() as tx:
            db = env.open_db(table, txn=tx, create=False) if table else None
            yield lambda k: tx.get(k, db=db)


def sample_keys(path, table):
    import lmdb
    with lmdb.open(str(path), subdir=False, readonly=True, max_dbs=16,
                   map_size=path.stat().st_size, lock=False) as env:
        with env.begin() as tx:
            db = env.open_db(table, txn=tx, create=False)
            keys = list(tx.cursor(db).iternext(values=False))
            check(len(keys) == tx.stat(db)["entries"], "key count")
            rng = random.Random(601)
            selected = rng.sample(keys, 2 * opts.count * opts.rounds)
            batches = [selected[i:i+opts.count] for i in range(0, len(selected), opts.count)]
            return [(batch, digest(lambda k: tx.get(k, db=db), batch)) for batch in batches]


def synthetic_keys():
    """Reconstruct C6 large, then stream bytes into three new, ordinary files."""
    import lmdb
    fixture.mkdir()
    with lmdb.open(str(fixture/"ArtifactDB"), subdir=False, map_size=2048*MIB) as env:
        for start in range(0, 500000, 5000):
            with env.begin(write=True) as txn:
                for i in range(start, start+5000):
                    check(txn.put(i.to_bytes(4, "big"), key(i)*600, append=True), i)
    result = []
    for trial in range(opts.rounds):
        sample = random.Random(900+trial).sample(range(500000), 2*opts.count)
        for batch in (sample[:opts.count], sample[opts.count:]):
            keys = [i.to_bytes(4, "big") for i in batch]
            result.append((keys, digest(lambda k: key(int.from_bytes(k, "big"))*600, keys)))
    return {"ArtifactDB": result}


def digest(get, keys):
    crc = 0
    for k in keys:
        crc = zlib.crc32(get(k), crc)
    return crc


def measured(phase, fn):
    daemon = proc.pid if proc else None
    before = trace.sample(os.getpid(), daemon)
    start = time.perf_counter_ns()
    result = fn()
    elapsed = (time.perf_counter_ns() - start) / 1e6
    stats = delta(before, trace.sample(os.getpid(), daemon))
    rows.append(dict(**label, phase=phase, ms=round(elapsed, 4), **stats))
    return result


def probe(path, table, batches, case):
    reader = python_db if case.startswith("python") else unity_db
    with reader(path, table, case in ("ro", "python_ro")) as get:
        for phase, (batch, expected) in zip(("first", "repeat", "next"), (batches[0], *batches)):
            check(measured(phase, lambda: digest(get, batch)) == expected, "transaction read mismatch")


def sparse(path, enable):
    # FSCTL_SET_SPARSE on a disposable, fully written fixture only. No zero ranges.
    check(path.is_relative_to(lab.work) and path.stat().st_nlink == 1, path)
    with path.open("r+b") as f:
        size, value = c.c_uint(), c.c_ubyte(enable)
        check(c.windll.kernel32.DeviceIoControl(PTR(msvcrt.get_osfhandle(f.fileno())),
              0x900c4, REF(value), 1, None, 0, REF(size), None), path)
    check(bool(path.stat().st_file_attributes & 512) == enable, path)


def raw_control(path):
    # Same offsets and data throughout, no LMDB calls.
    offsets = [i << 18 for i in range(1200)]
    def scan(mapping):
        return sum(mapping[i] for i in offsets)
    def remap():
        with path.open("rb") as f, mmap.mmap(f.fileno(), 0, access=mmap.ACCESS_READ) as m:
            return scan(m)
    def preload():
        with path.open("rb") as f:
            while f.read(MIB):
                pass
    expected = remap()
    for step in ("regular", "marked", "cleared", "rewritten"):
        if step == "rewritten":
            # A new file, not an NTFS copy that can inherit the sparse property.
            with path.open("rb") as f, path.with_suffix(".new").open("xb") as out:
                shutil.copyfileobj(f, out, MIB)
                out.flush()
                os.fsync(out.fileno())
            path = path.with_suffix(".new")
        elif step in ("marked", "cleared"):
            sparse(path, step == "marked")
        with path.open("rb") as f, (fixture/"SourceAssetDB").open("rb") as source:
            check(hashlib.file_digest(f, "sha256").digest() ==
                  hashlib.file_digest(source, "sha256").digest(), step)
        for trial in range(opts.rounds):
            label.update(trial=trial, db="SourceAssetDB", engine="raw", mode="ntfs", count=len(offsets),
                         state=step, sparse=int(bool(path.stat().st_file_attributes & 512)))
            measured("idle", lambda: time.sleep(.1))
            check(measured("remap", remap) == expected, step)
            with path.open("rb") as f:
                check(measured("handle_only", remap) == expected, step)
                with mmap.mmap(f.fileno(), 0, access=mmap.ACCESS_READ) as held:
                    measured("prime", lambda: scan(held))
                    check(measured("held_mapping", remap) == expected, step)
            check(measured("released", remap) == expected, step)
            if trial == 0:
                measured("preload_closed", preload)
                check(measured("after_preload_closed", remap) == expected, step)
                with path.open("rb") as f, mmap.mmap(f.fileno(), 0, access=mmap.ACCESS_READ) as held:
                    measured("preload_mapped", preload)
                    check(measured("after_preload_mapped", lambda: scan(held)) == expected, step)
            measured("idle_after", lambda: time.sleep(.1))
        print("raw control", step, flush=True)
        save()
    # Probe environment opens on the ordinary rewrite, outside the raw A/B.
    for engine, reader, ro in [("unity", unity_db, False), ("python_ro", python_db, True),
                               ("python", python_db, False)]:
        before = bool(path.stat().st_file_attributes & 512)
        with reader(path, TABLES["SourceAssetDB"], ro):
            pass
        after = bool(path.stat().st_file_attributes & 512)
        lab.note("environment_open", engine=engine, before=before, after=after)
        label.update(engine=engine, trial=0, state="open", sparse=int(after))
        check(measured("remap", remap) == expected, engine)
    save()


def backing(mode, name):
    if mode == "ntfs":
        return libs[mode] / name
    return payload(metadata(mode + "/Library")[name.upper()][0])


def prepare():
    run(lab.exe, "init", lab.db)
    with lab.mounted(meta_mode="resident"):
        for lib in libs.values():
            lib.mkdir(parents=True)
            for name in TABLES:
                with (fixture/name).open("rb") as src, (lib/name).open("xb") as out:
                    shutil.copyfileobj(src, out, MIB)
                    out.flush()
                    os.fsync(out.fileno())
                (lib/(name+"-lock")).touch()
    lab.note("prepared")


def save():
    with (lab.work/"trace.csv").open("w", newline="") as f:
        writer = csv.DictWriter(f, fieldnames=rows[0].keys())
        writer.writeheader()
        writer.writerows(rows)


if __name__ == "__main__":
    ap = argparse.ArgumentParser()
    ap.add_argument("base", type=Path)
    ap.add_argument("--count", type=int, default=4096)
    ap.add_argument("--rounds", type=int, choices=(1, 3, 6), default=3)
    group = ap.add_mutually_exclusive_group()
    group.add_argument("--control", action="store_true")
    group.add_argument("--synthetic", action="store_true")
    opts = ap.parse_args()
    base = opts.base.resolve(strict=True)
    check(base.parent == Path(__file__).resolve().parents[1]/"target", base)
    check(opts.count > 0, "positive count required")
    mask, system = c.c_size_t(), c.c_size_t()
    check(c.windll.kernel32.GetProcessAffinityMask(PTR(-1), REF(mask), REF(system))
          and mask.value.bit_count() <= 2, "limit CPU affinity")
    sys.path.insert(0, str(base/"deps"))
    dll = c.CDLL(str(base/"engine/unity_lmdb.dll"))
    dll.mdb_strerror.restype = dll.mdb_version.restype = c.c_char_p
    lab.exe = base/"build/release/dedupfs.exe"
    lab.work = Path(tempfile.mkdtemp(prefix="trace-", dir=base))
    fixture = lab.work/"synthetic" if opts.synthetic else base/"fixture/Library"
    if not opts.synthetic:
        check(fixture.resolve(strict=True) == fixture, "fixture must be local")
    lab.db = lab.work/"db"
    lab.drive = free_drive()
    lab.root = Path(lab.drive+"\\")
    libs = {"ntfs": lab.work/"native", "v2": lab.root/"v2/Library", "direct": lab.root/"direct/Library"}
    os.environ.pop(VAR, None)
    for var in ("LOCALAPPDATA", "APPDATA", "TEMP", "TMP"):
        (lab.work/var).mkdir()
        os.environ[var] = str(lab.work/var)
    print(lab.work, flush=True)
    lab.note("version", lmdb=dll.mdb_version(None, None, None).decode())
    trace = Trace(base.drive)
    rows, label, proc = [], {}, None
    if opts.control:
        p = lab.work/"SourceAssetDB"
        with (fixture/p.name).open("rb") as src, p.open("xb") as out:
            shutil.copyfileobj(src, out, MIB)
        raw_control(p)
        trace.close()
        lab.note("verified")
        sys.exit()
    if opts.synthetic:
        TABLES = {"ArtifactDB": None}
        keys = synthetic_keys()
        stages = [("initial", ["python_ro"]), ("rw", ["python"])]
    else:
        keys = {n: sample_keys(fixture/n, db) for n, db in TABLES.items()}
        stages = [("initial", ["unity", "python_ro"]), ("sparse", ["unity", "python"])]
    prepare()
    os.environ[VAR] = "direct/Library"
    for state, cases in stages:
        if state == "sparse":
            for mode in libs:
                for name in TABLES:
                    sparse(backing(mode, name), True)
        with lab.mounted(meta_mode="resident") as proc:
            for n in TABLES:
                view = libs["direct"]/n
                check(view.is_symlink() and view.samefile(backing("direct", n)), n)
            for trial in range(opts.rounds):
                for name, table in TABLES.items():
                    batches = keys[name][trial*2:trial*2+2]
                    for case in cases:
                        for mode in rotation(trial):
                            disk = backing(mode, name)
                            label = dict(trial=trial, db=name, engine=case, mode=mode, count=opts.count,
                                         state=state, sparse=int(bool(disk.stat().st_file_attributes & 512)))
                            measured("idle", lambda: time.sleep(.1))
                            probe(libs[mode]/name, table, batches, case)
                            measured("idle_after", lambda: time.sleep(.1))
                            after = int(bool(disk.stat().st_file_attributes & 512))
                            if label["sparse"] != after:
                                lab.note("sparse_changed", **label)
                            for row in rows[-5:]:
                                row["sparse_after"] = after
                            save()
                        print(name, state, trial, case, flush=True)
    trace.close()
    # No raw database bytes or keys in the aggregate trace.
    for mode in libs:
        for name in TABLES:
            p = backing(mode, name)
            with p.open("rb") as f, (fixture/name).open("rb") as source:
                check(hashlib.file_digest(f, "sha256").digest() ==
                      hashlib.file_digest(source, "sha256").digest(), "changed DB")
    lab.note("verified")
