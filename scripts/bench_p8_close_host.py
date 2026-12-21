"""NTFS control for E4.5-A. Time creates while other workers close written files."""
import argparse
from concurrent.futures import ThreadPoolExecutor
import ctypes as c
from ctypes import wintypes as wt
from math import ceil
from pathlib import Path
import random
import tempfile
from threading import Barrier
from time import perf_counter_ns as clock

from bench_p8 import check, record
from bench_p8_e import disposable
from bench_p8_paths import close, kernel, OVERLAPPED, RW, win

write = kernel.WriteFile
write.argtypes = (wt.HANDLE, c.c_void_p, wt.DWORD, c.c_void_p, c.c_void_p)
wait = kernel.GetOverlappedResult
wait.argtypes = (wt.HANDLE, c.c_void_p, c.POINTER(wt.DWORD), wt.BOOL)


class Overlapped(c.Structure):
    _fields_ = [("internal", c.c_size_t), ("high", c.c_size_t),
                ("offset", wt.DWORD * 2), ("event", wt.HANDLE)]


def prepare(handle, data):
    # One outstanding write per handle, zero offset and no separate event.
    ov = Overlapped()
    done = wt.DWORD()
    if not write(handle, data, len(data), None, c.byref(ov)) and c.get_last_error() != 997:
        raise c.WinError(c.get_last_error())
    if not wait(handle, c.byref(ov), c.byref(done), True):
        raise c.WinError(c.get_last_error())
    check(done.value == len(data), done.value)


def case(out, run, workers):
    data = random.Random(run).randbytes(257 * 1024)
    with disposable(out) as work:
        shards = [work / f"{i:02x}" for i in range(256)]
        for d in shards:
            d.mkdir()
        old = []
        new = []
        barrier = Barrier(4 + workers, timeout=30)

        def create(index):
            samples = []
            barrier.wait()
            for d in shards[index:96:4]:
                path = d / "new.dat"
                start = clock()
                h = win(path, RW, 2, OVERLAPPED)
                samples.append((start, clock()))
                new.append(h)
            return samples

        def release(index):
            samples = []
            barrier.wait()
            for i in range(index, len(old), workers):
                start = clock()
                check(close(old[i]), i)
                samples.append((start, clock()))
                old[i] = None
            return samples

        try:
            for d in shards:
                old.append(win(d / "old.dat", RW, 2, OVERLAPPED))
                prepare(old[-1], data)
            with ThreadPoolExecutor(4 + workers) as pool:
                creates = [pool.submit(create, i) for i in range(4)]
                closes = [pool.submit(release, i) for i in range(workers)]
                opened = [x for job in creates for x in job.result()]
                closed = [x for job in closes for x in job.result()]
        finally:
            for h in old + new:
                if h is not None:
                    check(close(h), h)
        check(len(opened) == 96 and len(closed) == (256 if workers else 0), workers)
        for d in shards:
            check((d / "old.dat").read_bytes() == data, d)
        duration = sorted((b - a) / 1000 for a, b in opened)
        overlap = sum(any(a < end and b > start for start, end in closed) for a, b in opened)
        wall = (max(b for _, b in opened) - min(a for a, _ in opened)) / 1000 / len(opened)
        record(out, run=run, workers=workers, overlap=overlap, us=wall,
               p95=duration[ceil(.95 * len(duration)) - 1], samples=duration)
    print(run, workers, overlap, flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("work", type=Path)
    parser.add_argument("--runs", type=int, default=4)
    args = parser.parse_args()
    if args.runs < 1:
        parser.error("--runs must be positive")
    out = Path(tempfile.mkdtemp(dir=args.work.resolve(strict=True), prefix="host-"))
    print(out, flush=True)
    order = [0, 1, 2, 4]
    for i in range(args.runs):
        for workers in order:
            case(out, i, workers)
        order = order[1:] + order[:1]


if __name__ == "__main__":
    main()
