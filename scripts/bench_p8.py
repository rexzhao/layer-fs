"""Windows-only P8 benchmark. Use standalone release CLIs and a local, disposable work directory."""
import argparse
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager, ExitStack
import ctypes
import json
import os
from pathlib import Path
import random
import subprocess
import tempfile
import time


def free_drive():
    kernel = ctypes.WinDLL("kernel32", use_last_error=True)
    mask = kernel.GetLogicalDrives()
    if mask:
        for letter in "RSTUVW":
            if mask & (1 << (ord(letter) - 65)):
                continue
            name = letter + ":"
            if not kernel.QueryDosDeviceW(name, ctypes.create_unicode_buffer(4096), 4096):
                if ctypes.get_last_error() == 2:
                    return name
    raise RuntimeError("no free benchmark drive")


def check(ok, detail):
    if not ok:
        raise RuntimeError(detail)


def run(*args):
    result = subprocess.run(args, capture_output=True, timeout=180)
    check(result.returncode == 0, (args, result.stdout[-500:], result.stderr[-500:]))
    return result.stdout.decode("utf8").strip()


@contextmanager
def mount(work, source, exe, tag, mode, *, results_dir=None, cache_bytes=268435456,
          network=True, timeout=5000, modified_only=False, test_cached_close=False):
    store = work / tag
    drive = free_drive()
    root = Path(drive + "\\")
    check(not json.loads(run(exe, "mounts")), "nonempty benchmark registry")
    run(exe, "init", store)
    if source:
        run(exe, "--store", store, "import", source, "--update")
    args = [exe, "--store", store, "mount", "main", drive, "--meta-mode", mode,
            "--cache", str(cache_bytes), "--info-timeout", str(timeout), "--dedup-interval", "0"]
    if network:
        args.extend(["--unc", "\\dedupfs\\" + work.name + tag])
    if modified_only:
        args.append("--post-cleanup-modified-only")
    with (work / (tag + ".log")).open("wb") as log:
        proc = subprocess.Popen(args, stdout=log, stderr=log)

        def status():
            rows = json.loads(run(exe, "mounts"))
            if not rows:
                return None
            m = rows[0]
            check(len(rows) == 1 and m["pid"] == proc.pid and m["mount_point"] == drive
                  and Path(m["store"]) == store, rows)
            return m

        completed = False
        try:
            for _ in range(400):
                check(proc.poll() is None, "mount exited, check " + log.name)
                if status() and root.is_dir():
                    break
                time.sleep(.05)
            else:
                raise TimeoutError(drive)
            yield root, status, proc
            completed = True
        finally:
            if proc.poll() is None and status():
                try:
                    run(exe, "umount", drive)
                except RuntimeError as err:
                    # Only the explicit cached-close experiment on its own disposable
                    # store can leave delayed Close references after application close.
                    if not (completed and test_cached_close
                            and (not source or source.resolve().parent == work.resolve())
                            and timeout == "infinite" and modified_only
                            and "open file handle(s)" in str(err) and status()):
                        raise
                    run(exe, "umount", drive, "--force")
                    record(results_dir or work, tag=tag, refused_normal_unmount=True)
                check(proc.wait(timeout=60) == 0, "mount exit failure")
            check(proc.poll() is not None and not status(), "test mount still live")
    result = run(exe, "--store", store, "fsck", "--verify-stats", "--verify-packs")
    record(results_dir or work, tag=tag, fsck=result)


def record(work, **row):
    with (work / "results.jsonl").open("a", encoding="utf8") as f:
        print(json.dumps(row), file=f)


def cpu_ms(child):
    if child is None:
        return None
    # Popen already owns the child handle. No system-wide process sampling.
    times = (ctypes.c_ulonglong * 4)()
    check(ctypes.windll.kernel32.GetProcessTimes(
        ctypes.c_void_p(int(child._handle)),
        *(ctypes.byref(times, i * 8) for i in range(4))), "GetProcessTimes")
    return (times[2] + times[3]) / 10000


def batch(name, count, fn, threads=1):
    def timed(i):
        t = time.perf_counter_ns()
        fn(i)
        return time.perf_counter_ns() - t

    before = status() if profile else None
    cpu_start = cpu_ms(proc)
    start = time.perf_counter_ns()
    if threads == 1:
        samples = list(map(timed, range(count)))
    else:
        with ThreadPoolExecutor(threads) as pool:
            samples = list(pool.map(timed, range(count)))
    ms = (time.perf_counter_ns() - start) / 1e6
    cpu = cpu_ms(proc) - cpu_start if proc else None
    after = status() if profile else None
    samples.sort()
    record(work, tag=tag, op=name, count=count, threads=threads, ms=ms, cpu_ms=cpu,
           us=[samples[int(q * (count - 1))] / 1000 for q in (.5, .95, .99)],
           before=before, after=after)


def writes(root, extended):
    cases = [(n, 4096, 1) for n in (100, 255, 256, 257, 1000)]
    if extended:
        cases += [(256, 0, 1), (512, 4096, 8), (100, 16384, 4),
                  (16, 262144, 1), (16, 262145, 1), (8, 1048576, 1)]
    for j, (n, size, threads) in enumerate(cases):
        dest = root / ("write" + str(j))
        dest.mkdir()
        paths = [dest / str(i) for i in range(n)]
        block = random.Random(j).randbytes(size)

        def create(i):
            with paths[i].open("xb", buffering=0) as f:
                if block:
                    check(f.write(block) == size, i)

        batch(f"create{size}", n, create, threads)
        for path in paths:
            check(path.read_bytes() == block, path)
        if extended and j == 0:
            batch("overwrite", n, lambda i: paths[i].write_bytes(b"1234"))
            def append(i):
                with paths[i].open("ab", buffering=0) as f:
                    f.write(b"56")
                    os.fsync(f.fileno())
            batch("append_sync", n, append)
            for path in paths:
                check(path.read_bytes() == b"123456", path)
        batch(f"delete{size}", n, lambda i: paths[i].unlink(), threads)
        dest.rmdir()


def make_source(source):
    rng = random.Random(20261221)
    data = {}
    for name, count in [("flat", 1200), ("深/路径/" + "dir/" * 10 + "assets", 512)]:
        d = source / name
        d.mkdir(parents=True)
        data[name] = [rng.randbytes([1024, 4096, 16384][i % 3]) for i in range(count)]
        for i, block in enumerate(data[name]):
            (d / f"asset{i}.bin").write_bytes(block)
    large = rng.randbytes(16 << 20) + b"abcd" * (4 << 20)
    (source / "large").write_bytes(large)
    return data, large


def reads(root, dataset, extended):
    data, large = dataset
    for name, expected in data.items():
        d = root / name
        paths = [d / f"asset{i}.bin" for i in range(len(expected))]
        label = "flat" if name == "flat" else "deep"

        def enum(_):
            with os.scandir(d) as it:
                check(sum(1 for _ in it) == len(paths), name)

        def opened(i):
            with paths[i].open("rb", buffering=0):
                pass

        def read(i):
            check(paths[i].read_bytes() == expected[i], i)

        batch(label + "_enum", 8, enum)
        for threads in (1, 8):
            batch(label + "_stat", len(paths), lambda i: paths[i].stat(), threads)
            batch(label + "_open", len(paths), opened, threads)
            batch(label + "_read", len(paths), read, threads)
    if extended:
        def small(_):
            with os.scandir(root / "深") as it:
                check([e.name for e in it] == ["路径"], "short directory")

        batch("single_page", 8, small)
        p = root / "large"
        for phase in ("first", "repeat"):
            batch(phase, 1, lambda _: check(p.read_bytes() == large, phase))
        rng = random.Random(8)
        offsets = [rng.randrange(len(large) - 4096) for _ in range(1024)]
        with p.open("rb", buffering=0) as f:
            def random_read(i):
                offset = offsets[i]
                f.seek(offset)
                check(f.read(4096) == large[offset:offset + 4096], offset)
            batch("random4k", len(offsets), random_read)


def paired_reads(binaries, mode):
    """Alternate short batches on two simultaneous mounts to reduce clock/load drift."""
    global tag, proc
    with ExitStack() as stack:
        mounts = []
        for i, exe in enumerate(binaries):
            tag = f"{i}-{exe.stem}"
            # Restore each private registry before that mount's status/umount.
            stack.callback(os.environ.__setitem__, "LOCALAPPDATA", os.environ["LOCALAPPDATA"])
            os.environ["LOCALAPPDATA"] = str(work / ("local-" + str(i)))
            root, _, proc = stack.enter_context(mount(work, source, exe.resolve(strict=True), tag, mode))
            mounts.append((tag, proc, root))
        for name, expected in dataset[0].items():
            label = "flat" if name == "flat" else "deep"
            for op in ("open", "read"):
                for j in range(16):
                    n = len(expected) // 4
                    start = (j % 4) * n
                    for tag, proc, root in (mounts if j % 2 == 0 else reversed(mounts)):
                        paths = [root / name / f"asset{i}.bin" for i in range(start, start + n)]

                        def probe(i):
                            if op == "open":
                                with paths[i].open("rb", buffering=0):
                                    pass
                            else:
                                check(paths[i].read_bytes() == expected[start + i], i)

                        batch(label + "_" + op, n, probe)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("work", type=Path)
    parser.add_argument("suite", choices=["writes", "reads", "profile", "full", "paired"])
    parser.add_argument("binaries", nargs="+", type=Path, help="one CLI per fresh mount in order")
    parser.add_argument("--ntfs", action="store_true", help="also measure an unmounted local directory")
    parser.add_argument("--mode", choices=["resident", "sqlite"], default="resident")
    args = parser.parse_args()
    if args.suite == "paired" and (len(args.binaries) != 2 or args.ntfs):
        parser.error("paired requires exactly two binaries and no --ntfs")
    work = Path(tempfile.mkdtemp(prefix="p8-", dir=args.work.resolve()))
    os.environ["LOCALAPPDATA"] = str(work / "local")
    os.environ.pop("DEDUPFS_STORE", None)
    os.environ.pop("DEDUPFS_PROFILE_IO", None)
    profile = args.suite == "profile"
    if profile:
        os.environ["DEDUPFS_PROFILE_IO"] = "1"
    print(work, flush=True)
    source = None if args.suite == "writes" else work / "source"
    dataset = make_source(source) if source else None
    if args.suite == "paired":
        paired_reads(args.binaries, args.mode)
        raise SystemExit(0)
    if args.ntfs:
        check(not profile, "NTFS has no callback profiling")
        tag, proc = "0-ntfs", None
        if dataset:
            reads(source, dataset, args.suite != "reads")
        if args.suite != "reads":
            writes(work, args.suite != "writes")
    for i, exe in enumerate(args.binaries):
        tag = f"{i}-{exe.stem}"
        print(tag, flush=True)
        with mount(work, source, exe.resolve(strict=True), tag, args.mode) as (root, status, proc):
            if profile:
                check(status()["runtime"]["timings"], "profile not available")
            elif status().get("runtime"):
                check("timings" not in status()["runtime"], "profile unexpectedly enabled")
            if dataset:
                reads(root, dataset, args.suite != "reads")
            if args.suite != "reads":
                writes(root, args.suite != "writes")
            if profile:
                for _ in range(40):
                    final = status()
                    rt = final["runtime"]
                    h = rt["handles"]
                    if not (rt["open_files"] or rt["open_dirs"] or h["live_refs"]):
                        break
                    time.sleep(.05)
                check(not h["live_refs"] and h["refs_acquired"] == h["refs_released"], h)
                check(not h["stale_releases"], h)
                check(not rt["open_files"] and not rt["open_dirs"], h)
                for key in ("write", "overwrite", "create_commit", "path_decode", "chunk_lookup"):
                    check(rt["timings"][key][0], key)
                for key in ("dir_records", "dir_single", "dir_snapshot", "pack_bytes", "decoded_bytes"):
                    check(rt["counts"][key], key)
                record(work, tag=tag, final=final)
        print("verified", tag, flush=True)
