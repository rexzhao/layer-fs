"""P8-E4.3. Compare two Windows CLIs on fresh and primed loose-file batches."""
import argparse
from concurrent.futures import ThreadPoolExecutor
from itertools import product
from math import ceil
import os
from pathlib import Path
import random
import tempfile
from time import perf_counter_ns as clock

from bench_p8 import check, mount, record
from bench_p8_e import disposable
from bench_p8_io import changes, snapshot


def batch(root, offset, n, workers, data):
    files = [root / f"f{i:04d}" for i in range(offset, offset + n)]

    def write(path):
        start = clock()
        with path.open("xb", buffering=0) as f:
            opened = clock()
            check(f.write(data) == len(data), path)
            written = clock()
        end = clock()
        return [(t - s) / 1000 for s, t in ((start, opened), (opened, written),
                                              (written, end), (start, end))]

    start = clock()
    if workers == 1:
        samples = list(map(write, files))
    else:
        with ThreadPoolExecutor(workers) as pool:
            samples = list(pool.map(write, files))
    wall = (clock() - start) / 1000 / n
    return wall, samples


def case(out, exe, version, run, workers, n, profile):
    tag = f"{version}-{run}-{workers}-{n}"
    data = random.Random(run).randbytes(257 * 1024)
    with disposable(out) as work:
        with mount(work, None, exe, tag, "resident", results_dir=out) as (root, status, _):
            ws, = (work / tag / "overlay").iterdir()
            shards = sum(d.is_dir() and len(d.name) == 2 for d in ws.iterdir())
            check(shards == 256, (tag, shards))
            for offset in (0, 256):
                # Start the second batch after exactly 256 creations for both sizes.
                if offset and n < offset:
                    batch(root, n, offset - n, workers, data)
                before = snapshot(status)
                wall, samples = batch(root, offset, n, workers, data)
                after = snapshot(status)
                diag = changes(before, after) if profile else {}
                if profile:
                    stages = diag["stages"]
                    check(stages["loose_create"][0] == n and "loose_mkdir" not in stages, tag)
                p95 = [sorted(col)[ceil(n * .95) - 1] for col in zip(*samples)]
                record(out, tag=tag, run=run, version=version, n=n, workers=workers,
                       offset=offset, shards=shards, us=wall, p95=p95, samples=samples, **diag)
            for i in range(256 + n):
                path = root / f"f{i:04d}"
                check(path.read_bytes() == data, path)
                path.unlink()
            final = snapshot(status)
            if profile:
                check(final["handles"]["stale_releases"] == 0, tag)
    print(tag, flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("work", type=Path)
    parser.add_argument("before", type=Path)
    parser.add_argument("after", type=Path)
    parser.add_argument("--runs", type=int, default=4)
    parser.add_argument("--profile", action="store_true")
    args = parser.parse_args()
    if args.runs < 1:
        parser.error("--runs must be positive")
    out = Path(tempfile.mkdtemp(dir=args.work.resolve(strict=True), prefix="tail-"))
    print(out, flush=True)
    os.environ["LOCALAPPDATA"] = str(out / "local")
    os.environ.pop("DEDUPFS_STORE", None)
    os.environ.pop("DEDUPFS_TRACE_IO", None)
    os.environ["DEDUPFS_PROFILE_IO"] = "1" if args.profile else "0"
    versions = [(key, path.resolve(strict=True))
                for key, path in (("before", args.before), ("after", args.after))]
    for run in range(args.runs):
        cases = list(product((1, 4, 8), (96, 256)))
        random.Random(run).shuffle(cases)
        for workers, n in cases:
            for key, exe in (versions[::-1] if run % 2 else versions):
                case(out, exe, key, run, workers, n, args.profile)


if __name__ == "__main__":
    main()
