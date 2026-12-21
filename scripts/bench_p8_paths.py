"""Windows-only P8 host creation controls and WinFsp pathname probes."""
import argparse
from collections import Counter
import csv
import ctypes as c
from ctypes import wintypes as wt
from itertools import product
import os
from pathlib import Path
import random
import statistics
import tempfile
from time import perf_counter_ns as clock

from bench_p8 import check, mount, record
from bench_p8_e import disposable, measure, runtime

kernel = c.WinDLL("kernel32", use_last_error=True)
create = kernel.CreateFileW
create.restype = wt.HANDLE
create.argtypes = (wt.LPCWSTR, wt.DWORD, wt.DWORD, c.c_void_p, wt.DWORD, wt.DWORD, wt.HANDLE)
close = kernel.CloseHandle
close.argtypes = (wt.HANDLE,)
INVALID = wt.HANDLE(-1).value
OVERLAPPED = 0x40000000
RW = 0xc0000000


class UnicodeString(c.Structure):
    _fields_ = [("size", wt.USHORT), ("capacity", wt.USHORT), ("name", wt.LPWSTR)]


class Attributes(c.Structure):
    _fields_ = [("size", wt.ULONG), ("root", wt.HANDLE), ("name", c.POINTER(UnicodeString)),
                ("flags", wt.ULONG), ("security", c.c_void_p), ("qos", c.c_void_p)]


nt_create = c.WinDLL("ntdll").NtCreateFile
nt_create.restype = wt.LONG
nt_create.argtypes = (c.POINTER(wt.HANDLE), wt.ULONG, c.POINTER(Attributes), c.c_void_p,
                      c.c_void_p, wt.ULONG, wt.ULONG, wt.ULONG, wt.ULONG, c.c_void_p, wt.ULONG)


def win(path, access, disposition, flags):
    h = create(str(path), access, 7, None, disposition, flags, None)
    if h == INVALID:
        raise c.WinError(c.get_last_error())
    return h


def directory(path):
    return win(path, 0x20, 3, 0x02000000)  # FILE_TRAVERSE, OPEN_EXISTING, BACKUP_SEMANTICS


def native(parent, name, access, disposition):
    # NT length excludes the terminating NUL.
    size = len(name.encode("utf-16-le"))
    text = UnicodeString(size, size + 2, name)
    attr = Attributes(c.sizeof(Attributes), parent, c.pointer(text), 0x40, None, None)
    iosb = (c.c_size_t * 2)()
    handle = wt.HANDLE()
    status = nt_create(c.byref(handle), access, c.byref(attr), iosb, None, 0x80, 7,
                       disposition, 0x40, None, 0)  # FILE_NON_DIRECTORY_FILE
    check(status == 0, (name, hex(status & 0xffffffff)))
    return handle.value


def host(out, runs):
    with disposable(out) as work:
        folder = work / "overlay" / "1"
        shards = [folder / f"{i:02x}" for i in range(256)]
        for shard in shards:
            shard.mkdir(parents=True)
        root = directory(folder)
        try:
            for run in range(runs):
                disp = {"always": 2, "new": 1, "open_always": 4, "existing": 3}
                kinds = list(disp) + ["native", "relative", "relative_overwrite"]
                jobs = [(kind, d / f"i{j+256*(1+i+len(kinds)*run)}.dat")
                        for i, kind in enumerate(kinds) for j, d in enumerate(shards)]
                for kind, path in jobs:
                    if kind == "existing":
                        path.touch()
                random.Random(run).shuffle(jobs)
                times = {kind: [] for kind in kinds}
                for kind, path in jobs:
                    parent = root if kind.startswith("relative") else None
                    name = str(path.relative_to(folder)) if parent else "\\??\\" + str(path)
                    start = clock()
                    if kind in disp:
                        h = win(path, RW, disp[kind], OVERLAPPED)
                    else:
                        h = native(parent, name, RW, 5 if kind == "relative_overwrite" else 2)
                    times[kind].append((clock() - start) / 1000)
                    check(close(h), path)
                for _, path in jobs:
                    path.unlink()
                for kind, samples in times.items():
                    record(out, tag=kind, run=run, us=statistics.mean(samples),
                           median=statistics.median(samples), p95=sorted(samples)[243])
        finally:
            close(root)


def paths(out, exe, runs):
    os.environ["DEDUPFS_PROFILE_IO"] = "1"
    os.environ["DEDUPFS_TRACE_IO"] = "1"
    for i in range(runs):
        for network, deep, api in product((False, True), (False, True),
                                         ("win", "native", "relative")):
            tag = f"{int(network)}-{int(deep)}-{api}-{i}"
            with disposable(out) as work:
                source = work / "source"
                sub = Path("one/two/three/four") if deep else Path()
                (source / sub).mkdir(parents=True)
                (source / sub / "marker").write_bytes(b"ok")
                with mount(work, source, exe, tag, "resident", network=network,
                           results_dir=out) as (root, status, _):
                    folder = root / sub
                    files = [folder / f"f{n}" for n in range(24)]
                    parent = directory(folder) if api == "relative" else None
                    try:
                        for op in ("create", "open"):
                            def one(path):
                                if api == "win":
                                    h = win(path, RW, 1 if op == "create" else 3, OVERLAPPED)
                                else:
                                    name = path.name if parent else "\\??\\" + str(path)
                                    h = native(parent, name, RW, 2 if op == "create" else 1)
                                check(close(h), path)
                            measure(out, tag, op, files, one, status, idle=False)
                    finally:
                        if parent:
                            close(parent)
                    for path in files:
                        check(path.stat().st_size == 0, path)
                        path.unlink()
                    check(runtime(status, wait_files=True)["handles"]["stale_releases"] == 0, tag)
                lines = (work / (tag + ".log")).read_bytes().splitlines()
                trace = [s[8:] for s in lines if s.startswith(b"p8trace ")]
                check(trace and trace[0] == b"skipped=0", trace[:1])
                (out / (tag + ".csv")).write_bytes(b"\n".join(trace[1:]) + b"\n")
                events = sorted((e for e in csv.DictReader(s.decode() for s in trace[1:])
                                 if int(e["pid"]) == os.getpid()), key=lambda e: int(e["start_ns"]))
                creates = [j for j, e in enumerate(events) if e["op"] == "create"]
                check(len(creates) == len(files), tag)
                # Adjacent creates exclude setup, parent-handle open, and verification.
                sample = events[creates[0]:creates[-1]]
                opens = Counter((e["inode"], e["access"], e["options"]) for e in sample
                                if e["op"] == "open")
                record(out, tag=tag, pid=os.getpid(), gaps=len(creates)-1,
                       opens=[[*k, v] for k, v in opens.items()],
                       security=sum(e["op"] == "security_by_name" for e in sample))
            print(tag, flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("work", type=Path)
    parser.add_argument("--runs", type=int, default=4)
    parser.add_argument("--exe", type=Path, help="run WinFsp path traces instead of host controls")
    args = parser.parse_args()
    if args.runs < 1:
        parser.error("--runs must be positive")
    out = Path(tempfile.mkdtemp(dir=args.work.resolve(strict=True), prefix="paths-"))
    print(out, flush=True)
    os.environ["LOCALAPPDATA"] = str(out / "local")
    os.environ.pop("DEDUPFS_STORE", None)
    if args.exe:
        paths(out, args.exe.resolve(strict=True), args.runs)
    else:
        host(out, args.runs)


if __name__ == "__main__":
    main()
