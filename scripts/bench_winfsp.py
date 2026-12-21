"""Compare direct NTFS, WinFsp NT passthrough, optional MemFS and a fresh dedupfs mount."""
import argparse
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager, ExitStack
import ctypes
import itertools
import os
from pathlib import Path
import random
import statistics
import subprocess
import tempfile
import time

from bench_p8 import check, free_drive, make_source, mount, record


def fs_name(path):
    fs = ctypes.create_unicode_buffer(64)
    if ctypes.windll.kernel32.GetVolumeInformationW(
            str(path), None, 0, None, None, None, fs, len(fs)):
        return fs.value
    return ""


@contextmanager
def sample_mount(exe, source, memory=False, *, network=True):
    drive = free_drive()
    root = Path(drive + "\\")
    env = os.environ.copy()
    dll_dir = Path(os.environ["ProgramFiles(x86)"]) / "WinFsp" / "bin"
    env["PATH"] = str(dll_dir) + os.pathsep + env["PATH"]
    prefix = ("\\membench\\" if memory else "\\ptbench\\") + source.parent.name
    args = [exe, "" if memory else source, drive, prefix if network else ""]
    with subprocess.Popen(args, env=env, stdin=subprocess.PIPE) as proc:
        try:
            for _ in range(300):
                check(proc.poll() is None, f"sample exited: {proc.returncode}")
                ready = fs_name(root).endswith("P8MEMFS") if memory else (root / "large").is_file()
                if ready:
                    break
                time.sleep(.05)
            else:
                raise TimeoutError((drive, fs_name(root)))
            if memory:
                make_source(root)
            yield root, proc
        finally:
            proc.stdin.close()
            check(proc.wait(timeout=60) == 0, "sample exit failure")
    check(not root.exists(), f"drive still mapped: {drive}")


def measure(op, root, label, iteration, data, pool):
    small, large = data
    name = next(reversed(small)) if op.startswith("deep") else "flat"
    expected = small[name]
    folder = root / name
    paths = [folder / f"asset{i}.bin" for i in range(192)]

    def timed(count, fn):
        start = time.perf_counter_ns()
        for i in range(count):
            fn(i)
        return (time.perf_counter_ns() - start) / 1000 / count

    def opened(i):
        with paths[i].open("rb", buffering=0):
            pass

    def read(i):
        with paths[i].open("rb", buffering=0) as f:
            return f.read(len(expected[i]))

    if op.endswith("open"):
        return timed(len(paths), opened)
    if op == "stat":
        return timed(len(paths), lambda i: paths[i].stat())
    if op in ("read", "deep_read", "read8"):
        start = time.perf_counter_ns()
        blocks = list(pool.map(read, range(len(paths))) if op == "read8"
                      else map(read, range(len(paths))))
        us = (time.perf_counter_ns() - start) / 1000 / len(paths)
        check(blocks == expected[:len(paths)], op)
        return us
    if op == "enum":
        def listing(_):
            with os.scandir(folder) as it:
                check(sum(1 for entry in it) == len(expected), op)
        return timed(8, listing)
    if op == "seq32m":
        with (root / "large").open("rb", buffering=0) as f:
            start = time.perf_counter_ns()
            block = f.read(len(large))
            us = (time.perf_counter_ns() - start) / 1000
            check(block == large, op)
            return us
    if op == "random4k":
        rng = random.Random(10 + iteration)
        offsets = [rng.randrange(len(large) // 4096) * 4096 for _ in range(1024)]
        with (root / "large").open("rb", buffering=0) as f:
            def one(i):
                off = offsets[i]
                f.seek(off)
                check(f.read(4096) == large[off:off + 4096], op)
            return timed(len(offsets), one)
    if op == "create4k":
        d = root / f"write-{label}-{iteration}"
        d.mkdir()
        files = [d / str(i) for i in range(64)]
        content = [expected[3 * i + 1] for i in range(len(files))]

        def create(i):
            with files[i].open("xb", buffering=0) as f:
                check(f.write(content[i]) == 4096, op)

        us = timed(len(files), create)
        for i, path in enumerate(files):
            check(path.read_bytes() == content[i], op)
            path.unlink()
        d.rmdir()
        return us
    raise ValueError(op)


def compare(work, roots, processes, data, args):
    if len(roots) == 4:
        # Balance both position and immediate predecessor in four batches.
        labels = list(roots)
        orders = [[labels[(i + j) % 4] for j in (0, 1, 3, 2)] for i in range(4)]
    else:
        orders = list(itertools.permutations(roots))
    orders *= args.cycles
    ops = ["stat", "open", "read", "deep_open", "deep_read", "read8", "enum", "seq32m", "random4k"]
    if args.writes:
        ops.append("create4k")
    print("us/op (median), paired median ratios to NTFS", flush=True)
    with ThreadPoolExecutor(8) as pool:
        for op in ops:
            samples = []
            for i, order in enumerate([tuple(roots)] + orders):
                row = {}
                for label in order:
                    check(all(p.poll() is None for p in processes), "test mount stopped")
                    row[label] = measure(op, roots[label], label, i, data, pool)
                if i:  # Exclude the warm-up batch on each path.
                    record(work, op=op, batch=i, us=row)
                    samples.append(row)
            med = {k: round(statistics.median(r[k] for r in samples), 2) for k in roots}
            ratios = {k: round(statistics.median(r[k] / r["ntfs"] for r in samples), 3)
                      for k in roots if k != "ntfs"}
            summary = dict(op=op, median_us=med, ratios=ratios)
            if "resident" in roots and "memfs" in roots:
                # Fraction of resident elapsed time saved if it matched the memory sample.
                gaps = [100 * (1 - r["memfs"] / r["resident"]) for r in samples]
                q1, mid, q3 = statistics.quantiles(gaps, method="inclusive")
                summary["gap_pct_to_memfs"] = [round(x, 2) for x in (q1, mid, q3)]
            print(summary, flush=True)
            record(work, **summary)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("work", type=Path, help="existing local NTFS work directory")
    parser.add_argument("passthrough", type=Path, help="bench_ntptfs.exe")
    parser.add_argument("--dedupfs", type=Path, help="also compare this release CLI")
    parser.add_argument("--writes", action="store_true", help="include temporary 4 KiB file creation")
    parser.add_argument("--memfs", action="store_true", help="include the WinFsp memory sample")
    parser.add_argument("--cycles", type=int, default=2, help="repetitions of the balanced orders")
    args = parser.parse_args()
    check(args.cycles > 0, "cycles must be positive")
    base = args.work.resolve(strict=True)
    kernel = ctypes.windll.kernel32
    check(kernel.GetDriveTypeW(base.anchor) == 3 and fs_name(base.anchor) == "NTFS", base)
    work = Path(tempfile.mkdtemp(prefix="pt-", dir=base))
    print(work, flush=True)
    os.environ["LOCALAPPDATA"] = str(work / "local")
    os.environ.pop("DEDUPFS_STORE", None)
    os.environ.pop("DEDUPFS_PROFILE_IO", None)
    with tempfile.TemporaryDirectory(dir=work) as tmp, ExitStack() as stack:
        source = Path(tmp) / "source"
        data = make_source(source)
        sample = args.passthrough.resolve(strict=True)
        pt, proc = stack.enter_context(sample_mount(sample, source))
        roots = {"ntfs": source, "pt": pt}
        procs = [proc]
        if args.memfs:
            mem, child = stack.enter_context(sample_mount(sample, source, memory=True))
            roots["memfs"] = mem
            procs.append(child)
        if args.dedupfs:
            exe = args.dedupfs.resolve(strict=True)
            root, _, child = stack.enter_context(
                mount(Path(tmp), source, exe, "resident", "resident", results_dir=work))
            roots["resident"] = root
            procs.append(child)
        record(work, drives={k: v.drive for k, v in roots.items()}, cycles=args.cycles,
               writes=args.writes)
        compare(work, roots, procs, data, args)
    print("verified and unmounted", flush=True)


if __name__ == "__main__":
    main()
