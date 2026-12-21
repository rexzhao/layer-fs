"""Windows only. Isolated write promotion and WinFsp request probes."""
import argparse
import csv
from itertools import product
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager
import shutil
import os
from pathlib import Path
import random
import tempfile
from time import perf_counter_ns as clock, sleep

from bench_p8 import check, make_source, mount, record
from bench_p8_io import changes, snapshot
from bench_winfsp import fs_name, sample_mount


@contextmanager
def disposable(out):
    # Never remove storage on an exception while a test dispatcher may still be live.
    work = Path(tempfile.mkdtemp(dir=out))
    yield work
    check(work.resolve().parent == out.resolve(), work)
    shutil.rmtree(work)


def runtime(status, *, wait_files=False):
    # Windows can keep the drive root open independently of the test files.
    for _ in range(60):
        r = (status() or {}).get("runtime")
        if r and (not wait_files or not r["open_files"]):
            return r
        sleep(.05)
    raise RuntimeError(("test file handles still open or no metrics", r))


def measure(out, tag, op, files, action, status, threads=1, *, idle=True):
    def sample():
        if idle:
            return snapshot(status)
        # Infinite timeout permits cached handles between operations. Wait for
        # idle only after deletion, keeping any deferred callbacks observable.
        return runtime(status)

    before = sample() if status else None
    start = clock()
    if threads == 1:
        for path in files:
            action(path)
    else:
        with ThreadPoolExecutor(threads) as pool:
            list(pool.map(action, files))
    us = (clock() - start) / 1000 / len(files)
    diag = {}
    if before:
        after = sample()
        diag = changes(before, after)
        diag["live_refs"] = after["handles"]["live_refs"]
    record(out, tag=tag, op=op, n=len(files), us=us, **diag)
    return diag.get("stages", {})


def promotion(out, tag, root, status):
    block = random.Random(41).randbytes(4096 * 1024)
    for op, n, kib in [("first", 256, 257), ("warm", 64, 257), ("slab", 64, 256),
                       ("plus1", 64, 256), ("grow", 64, 256),
                       ("1m", 32, 1024), ("4m", 12, 4096),
                       ("overwrite", 64, 1024), ("parallel8", 128, 257)]:
        folder = root / op
        folder.mkdir()
        files = [folder / str(i) for i in range(n)]
        data = expected = block[:kib * 1024]
        mode = "xb"
        if op == "plus1":
            data = expected = data + b"!"
        if op == "grow":
            for path in files:
                path.write_bytes(data)
            expected, data, mode = data + b"!", b"!", "ab"
        if op == "overwrite":
            files = [files[0]] * n
            files[0].write_bytes(bytes(len(data)))
            mode = "r+b"

        def write(path):
            with path.open(mode, buffering=0) as f:
                check(f.write(data) == len(data), path)

        stages = measure(out, tag, op, files, write, status, 8 if op == "parallel8" else 1)
        check("slab_lookup" in stages, stages)
        if op in ("slab", "overwrite"):
            check("loose_create" not in stages, (op, stages))
        else:
            check(stages["loose_create"][0] >= n and stages["slab_remove"][0] == n, stages)
        if op == "slab":
            check("slab_append" in stages, stages)
        if op == "overwrite":
            check(stages["loose_handle"][0] >= n, stages)
        if op == "grow":
            check(stages["loose_migrate"][0] == n, stages)
        for path in set(files):
            check(path.read_bytes() == expected, path)
            path.unlink()
        folder.rmdir()


def requests(out, tag, root, status, count, *, cached=False):
    files = [root / f"p8-{i:04d}" for i in range(count)]
    data = random.Random(51).randbytes(4096)

    def create(path):
        with path.open("xb", buffering=0) as f:
            check(f.write(data) == len(data), path)

    def read(path):
        with path.open("rb", buffering=0) as f:
            check(f.read(len(data) + 1) == data, path)

    def stat(path):
        check(path.stat().st_size == len(data), path)

    for name, action in [("create", create), ("read", read), ("stat", stat),
                         ("delete", Path.unlink)]:
        measure(out, tag, name, files, action, status, idle=False)
    check(not any(path.exists() for path in files), tag)
    if status:
        final = runtime(status, wait_files=not cached)
        h = final["handles"]
        check(h["refs_acquired"] - h["refs_released"] == h["live_refs"]
              and not h["stale_releases"], h)
        record(out, tag=tag, handles=h, open_files=final["open_files"],
               open_dirs=final["open_dirs"], pid=os.getpid())


def extract_trace(work, out, tag):
    lines = (work / (tag + ".log")).read_bytes().splitlines()
    trace = [row.removeprefix(b"p8trace ") for row in lines if row.startswith(b"p8trace ")]
    check(trace and trace[0] == b"skipped=0", trace[:1])
    (out / (tag + ".csv")).write_bytes(b"\n".join(trace[1:]) + b"\n")
    events = list(csv.DictReader(line.decode() for line in trace[1:]))
    created = [e for e in events if e["op"] == "create" and int(e["pid"]) == os.getpid()]
    check(len(created) == 32 and all(int(e["inode"]) and int(e["context"])
                                    and int(e["access"]) and e["status"] == "0"
                                    for e in created), created[:1])
    check(any(e["op"] == "security_by_name" and int(e["status"]) < 0 for e in events), tag)
    for op in ("write", "cleanup", "close"):
        contexts = {e["context"] for e in events if e["op"] == op}
        check(all(e["context"] in contexts for e in created), (op, tag))


def cached_reads(args, out):
    data = [random.Random(i).randbytes(4096) for i in range(128)]
    for network, modified, timeout in product((False, True), (False, True), (5000, "infinite")):
        tag = f"read-{int(network)}-{int(modified)}-{timeout}"
        with disposable(out) as work:
            source = work / "source"
            source.mkdir()
            for i, block in enumerate(data):
                (source / str(i)).write_bytes(block)
            with mount(work, source, args.exe, tag, "resident", results_dir=out,
                       network=network, modified_only=modified, timeout=timeout,
                       test_cached_close=True) as (root, status, _):
                for turn in range(args.runs):
                    for i, block in enumerate(data):
                        check((root / str(i)).read_bytes() == block, (tag, i))
                    sleep(.25)
                    r = runtime(status, wait_files=timeout != "infinite")
                    h = r["handles"]
                    check(not h["stale_releases"], h)
                    record(out, tag=tag, turn=turn, open_files=r["open_files"],
                           open_dirs=r["open_dirs"], handles=h, reads=r["timings"]["read"][0])


def matrix(args, out):
    cases = list(product(("disk", "net"), ("all", "modified"), (0, 5000, "infinite")))
    for i in range(args.runs + 1):
        # A separate instrumented pass. Rotate the plain runs, including the controls.
        order = cases.copy()
        if i:
            os.environ.pop("DEDUPFS_PROFILE_IO", None)
            order.extend(["ntfs", "memfs", "ntptfs"])
            random.Random(52 + i).shuffle(order)
        for case in order:
            with disposable(out) as work:
                if isinstance(case, str):
                    tag = f"{case}-{i}"
                    if case == "ntfs":
                        requests(out, tag, work, None, 128)
                    else:
                        source = work / "source"
                        if case == "ntptfs":
                            make_source(source)
                        with sample_mount(args.sample, source, memory=case == "memfs") as (root, _):
                            requests(out, tag, root, None, 128)
                else:
                    kind, cleanup, timeout = case
                    tag = f"{kind}-{cleanup}-{timeout}-{i}"
                    with mount(work, None, args.exe.resolve(), tag, "resident", results_dir=out,
                               network=kind == "net", timeout=timeout,
                               modified_only=cleanup == "modified",
                               test_cached_close=True) as (root, status, _):
                        requests(out, tag, root, None if i else status, 128,
                                 cached=timeout == "infinite")
                        if i:
                            final = runtime(status, wait_files=timeout != "infinite")
                            check("timings" not in final, tag)
                            record(out, tag=tag, open_files=final["open_files"],
                                   open_dirs=final["open_dirs"])
                    log = (work / (tag + ".log")).read_bytes()
                    check(b"p8trace " not in log and b"Hard-link store" not in log, tag)
                print("verified", tag, flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("exe", type=Path)
    parser.add_argument("work", type=Path)
    parser.add_argument("--runs", type=int, default=3)
    parser.add_argument("--suite", choices=["promotion", "trace", "matrix", "cached"],
                        default="promotion")
    parser.add_argument("--sample", type=Path, help="bench_ntptfs.exe for matrix")
    args = parser.parse_args()
    args.exe = args.exe.resolve(strict=True)
    if args.runs < 1:
        parser.error("--runs must be positive")
    out = Path(tempfile.mkdtemp(prefix=args.suite + "-", dir=args.work.resolve(strict=True)))
    print(out, flush=True)
    os.environ["LOCALAPPDATA"] = str(out / "local")
    os.environ.pop("DEDUPFS_STORE", None)
    os.environ.pop("DEDUPFS_TRACE_IO", None)
    os.environ["DEDUPFS_PROFILE_IO"] = "1"
    check(fs_name(out.anchor) == "NTFS", out)
    if args.suite == "cached":
        return cached_reads(args, out)
    if args.suite == "matrix":
        if not args.sample:
            parser.error("matrix requires --sample")
        args.sample = args.sample.resolve(strict=True)
        return matrix(args, out)
    for i in range(args.runs):
        if args.suite == "trace":
            os.environ["DEDUPFS_TRACE_IO"] = "1"
        tag = f"{args.suite}{i}"
        with disposable(out) as tmp:
            with mount(tmp, None, args.exe, tag, "resident",
                       results_dir=out) as (root, status, _):
                if args.suite == "promotion":
                    promotion(out, tag, root, status)
                else:
                    requests(out, tag, root, status, 32)
            if args.suite == "trace":
                extract_trace(tmp, out, tag)


if __name__ == "__main__":
    main()
