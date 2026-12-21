"""P8-E4.4-B. Time the first create batch on NTFS, NT passthrough and dedupfs."""
import argparse
from contextlib import ExitStack
from math import ceil
import os
from pathlib import Path
import random
import tempfile

from bench_p8 import check, mount, record
from bench_p8_e import disposable
from bench_p8_io import changes, snapshot
from bench_p8_tail import batch
from bench_winfsp import sample_mount


def measure(out, exe, sample, run, workers, kib, kind):
    tag = f"{kind}-{run}-{workers}-{kib}"
    data = random.Random(run).randbytes(kib * 1024)
    n = 96
    with disposable(out) as work, ExitStack() as stack:
        status = None
        if kind == "dedup":
            root, status, _ = stack.enter_context(
                mount(work, None, exe, tag, "resident", results_dir=out))
        else:
            source = work / "source"
            source.mkdir()
            (source / "large").touch()  # readiness marker for the passthrough sample
            root = source if kind == "ntfs" else stack.enter_context(sample_mount(sample, source))[0]
        before = snapshot(status) if status else None
        us, samples = batch(root, 0, n, workers, data)
        diag = {}
        if status:
            after = snapshot(status)
            if "timings" in after:
                diag = changes(before, after)
                check(diag["stages"]["create"][0] == n, tag)
                check("loose_clock_evict" not in diag["stages"], tag)
                # The mount has only handled this batch of creates. Other histograms
                # (notably Open) can also include mount readiness probes.
                diag["create_p95_bound_us"] = after["timings"]["create"][4] / 1000
        p95 = [sorted(col)[ceil(n * .95) - 1] for col in zip(*samples)]
        for i in range(n):
            path = root / f"f{i:04d}"
            check(path.read_bytes() == data, path)
            path.unlink()
        if status:
            snapshot(status)
        record(out, tag=tag, kind=kind, run=run, workers=workers, kib=kib,
               n=n, us=us, samples=samples, p95=p95, **diag)
    print(tag, flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("work", type=Path)
    parser.add_argument("exe", type=Path)
    parser.add_argument("sample", type=Path)
    parser.add_argument("--runs", type=int, default=3)
    parser.add_argument("--profile", action="store_true", help="dedupfs callback diagnostics only")
    args = parser.parse_args()
    if args.runs < 1:
        parser.error("--runs must be positive")
    out = Path(tempfile.mkdtemp(dir=args.work.resolve(strict=True), prefix="first-"))
    print(out, flush=True)
    os.environ["LOCALAPPDATA"] = str(out / "local")
    os.environ.pop("DEDUPFS_STORE", None)
    os.environ.pop("DEDUPFS_TRACE_IO", None)
    os.environ["DEDUPFS_PROFILE_IO"] = "1" if args.profile else "0"
    exe = args.exe.resolve(strict=True)
    sample = args.sample.resolve(strict=True)
    kinds = ["dedup"] if args.profile else ["ntfs", "pt", "dedup"]
    for run in range(args.runs):
        cases = [(1, 257), (8, 0), (8, 4), (8, 257)]
        random.Random(run).shuffle(cases)
        for workers, kib in cases:
            for kind in kinds:
                measure(out, exe, sample, run, workers, kib, kind)
        kinds = kinds[1:] + kinds[:1]


if __name__ == "__main__":
    main()
