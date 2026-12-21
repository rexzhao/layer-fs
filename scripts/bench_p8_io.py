"""Isolated P8 write phases and decoded-cache read probes. Windows only."""
import argparse
from concurrent.futures import ThreadPoolExecutor
from contextlib import ExitStack
import os
from pathlib import Path
import random
import tempfile
from time import perf_counter_ns as clock, sleep
from zlib import crc32

from bench_p8 import check, make_source, mount, record
from bench_winfsp import fs_name, sample_mount

MIB = 1024 * 1024


def snapshot(status):
    # Cleanup and Close may complete after the application closes its handle.
    for _ in range(60):
        # A live mount can briefly report no metrics while its pipe is busy.
        r = (status() or {}).get("runtime")
        if r and not (r["open_files"] or r["open_dirs"] or r.get("handles", {}).get("live_refs")):
            return r
        sleep(.05)
    raise RuntimeError("no idle runtime snapshot from test mount")


def changes(before, after):
    stages = {}
    for name, values in after.get("timings", {}).items():
        calls, ns = [v - u for v, u in zip(values[:2], before["timings"][name])]
        if calls:
            stages[name] = [calls, ns / 1000]
    return dict(stages=stages,
                counts={k: v - before["counts"][k] for k, v in after.get("counts", {}).items()},
                cache={k: after["cache"][k] - before["cache"][k]
                       for k in ("hits", "misses", "evictions")},
                dirty=[before["dirty_inodes"], after["dirty_inodes"]])


def writes(out, tag, roots, status, index):
    labels = list(roots)
    cases = [("create", 512, 4096), ("empty", 128, 0), ("overwrite", 128, 4096),
             ("sync", 96, 4096), ("parallel8", 256, 4096),
             ("256k", 24, 262144), ("256k+1", 24, 262145)]
    for case, n, size in cases:
        data = [random.Random(i).randbytes(size) for i in range(n)]
        offset = index % len(labels)
        for label in labels[offset:] + labels[:offset]:
            folder = roots[label] / (case + label)
            folder.mkdir()
            files = [folder / f"{i:04d}" for i in range(n)]
            flags = os.O_WRONLY | os.O_BINARY
            if case == "overwrite":
                for path in files:
                    path.write_bytes(b"0" * size)
                flags |= os.O_TRUNC
            else:
                flags |= os.O_CREAT | os.O_EXCL

            def one(i):
                t0 = clock()
                fd = os.open(files[i], flags)
                t1 = clock()
                try:
                    if size:
                        check(os.write(fd, data[i]) == size, files[i])
                    t2 = clock()
                    if case == "sync":
                        os.fsync(fd)
                    t3 = clock()
                finally:
                    os.close(fd)
                t4 = clock()
                return [t1 - t0, t2 - t1 if size else 0, t3 - t2 if case == "sync" else 0,
                        t4 - t3, t4 - t0]

            before = snapshot(status) if label == "resident" else None
            start = clock()
            if case == "parallel8":
                with ThreadPoolExecutor(8) as pool:
                    times = list(pool.map(one, range(n)))
            else:
                times = list(map(one, range(n)))
            us = (clock() - start) / 1000 / n
            diag = changes(before, snapshot(status)) if before else {}
            # Per-file rows preserve the positions of any threshold-related spikes.
            record(out, tag=tag, op=case, label=label, n=n, us=us, ns=times, **diag)
            for i, path in enumerate(files):
                check(path.read_bytes() == data[i], path)
                path.unlink()
            folder.rmdir()
        index += 1


def cold_source(source):
    source.mkdir()
    rng = random.Random(508)
    small = [rng.randbytes(4096) for _ in range(512)]
    for i, data in enumerate(small):
        (source / f"small{i}").write_bytes(data)
    expected = {"small": small}
    # Independent contents so a previous case cannot warm the next one's chunks.
    for name in ("random", "compressed", "sequential", "scan"):
        blocks = []
        with (source / name).open("xb") as f:
            for _ in range(320 if name == "scan" else 64):
                block = rng.randbytes(MIB)
                if name == "compressed":
                    block = block.translate(bytes(i & 15 for i in range(256)))
                f.write(block)
                blocks.append(block if name in ("random", "compressed") else crc32(block))
        expected[name] = blocks
    return expected


def reads(out, tag, root, status, expected, label):
    offsets = random.Random(27).sample(range(64 * MIB // 4096), 256)
    for op in ("small", "random", "compressed", "sequential", "scan", "revisit"):
        name = "small" if op == "revisit" else op
        blocks = expected[name]
        paths = [root / f"small{i}" for i in range(len(blocks))] if name == "small" else []
        for phase in (["after_scan"] if op == "revisit" else ["first", "repeat"]):
            before = snapshot(status) if status else None
            if paths:
                start = clock()
                actual = [p.read_bytes() for p in paths]
                ns = clock() - start
                size = len(paths) * 4096
                check(actual == blocks, op)
            elif name in ("random", "compressed"):
                with (root / name).open("rb", buffering=0) as f:
                    actual = []
                    start = clock()
                    for page in offsets:
                        f.seek(page * 4096)
                        actual.append(f.read(4096))
                    ns = clock() - start
                size = len(offsets) * 4096
                for page, data in zip(offsets, actual):
                    index, off = divmod(page * 4096, MIB)
                    check(data == blocks[index][off:off + 4096], page)
            else:
                with (root / name).open("rb", buffering=0) as f:
                    ns = 0
                    for checksum in blocks:
                        start = clock()
                        data = f.read(MIB)
                        ns += clock() - start
                        check(len(data) == MIB and crc32(data) == checksum, op)
                size = len(blocks) * MIB
            diag = changes(before, snapshot(status)) if before else {}
            record(out, tag=tag, op=op, phase=phase, label=label, size=size, ms=ns / 1e6, **diag)


def run(args, out, tmp, index, cache):
    profile = index >= args.plain
    if profile:
        os.environ["DEDUPFS_PROFILE_IO"] = "1"
    else:
        os.environ.pop("DEDUPFS_PROFILE_IO", None)
    tag = f"{'profile' if profile else 'plain'}-{index}"
    cold = args.suite == "cold"
    if cold:
        tag += f"-{cache}M"
    print(tag, flush=True)
    source = tmp / "source"
    if cold:
        expected = cold_source(source)
    else:
        make_source(source)
    with ExitStack() as stack:
        roots = {"ntfs": source}
        if not cold and not profile:
            for label in ("pt", "memfs"):
                roots[label], _ = stack.enter_context(sample_mount(args.sample, source, label == "memfs"))
        root, status, _ = stack.enter_context(
            mount(tmp, source, args.cli, tag, "resident", results_dir=out, cache_bytes=cache * MIB))
        roots["resident"] = root
        first = snapshot(status)
        check(("timings" in first) == profile, "unexpected profiling state")
        if cold:
            check(first["cache"]["limit"] == cache * MIB and first["cache"]["bytes"] == 0,
                  first["cache"])
            reads(out, tag, root, status, expected, "resident")
            if not profile:
                reads(out, tag, source, None, expected, "ntfs")
        else:
            writes(out, tag, roots, status, index)
        final = snapshot(status)
        if profile:
            h = final["handles"]
            check(h["refs_acquired"] == h["refs_released"] and not h["stale_releases"], h)
            record(out, tag=tag, handles=h)
    print("verified", tag, flush=True)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("work", type=Path)
    parser.add_argument("cli", type=Path)
    parser.add_argument("suite", choices=["writes", "cold"])
    parser.add_argument("--sample", type=Path)
    parser.add_argument("--plain", type=int, default=4)
    parser.add_argument("--profile", type=int, default=3)
    args = parser.parse_args()
    if min(args.plain, args.profile) < 0 or not args.plain + args.profile:
        parser.error("use nonnegative run counts and at least one mount")
    args.cli = args.cli.resolve(strict=True)
    if args.suite == "writes" and not args.sample:
        parser.error("writes requires --sample with the path to bench_ntptfs.exe")
    if args.sample:
        args.sample = args.sample.resolve(strict=True)
    base = args.work.resolve(strict=True)
    check(fs_name(base.anchor) == "NTFS", base)
    out = Path(tempfile.mkdtemp(prefix="io-", dir=base))
    print(out, flush=True)
    os.environ["LOCALAPPDATA"] = str(out / "local")
    os.environ.pop("DEDUPFS_STORE", None)
    for i in range(args.plain + args.profile):
        caches = [256, 16, 0] if args.suite == "cold" else [256]
        for cache in caches[i % len(caches):] + caches[:i % len(caches)]:
            with tempfile.TemporaryDirectory(dir=out) as tmp:
                run(args, out, Path(tmp), i, cache)
