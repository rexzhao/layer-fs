"""P8-E4.5-A. Keep writes at eight workers and vary synchronous CLOCK release concurrency."""
import argparse
from itertools import product
from math import ceil
import os
from pathlib import Path
import random
import tempfile
from time import sleep

from bench_p8 import check, mount, record
from bench_p8_e import disposable
from bench_p8_io import changes, snapshot
from bench_p8_tail import batch


def case(out, exe, limit, run, cases, profile):
    tag = f"{limit}-{run}"
    os.environ["DEDUPFS_BENCH_CLOSE"] = limit
    with disposable(out) as work:
        with mount(work, None, exe, tag, "resident", results_dir=out) as (root, status, _):
            before = snapshot(status)
            if profile:
                check(("loose_release_wait" in before["timings"]) == (limit != "stock"),
                      "expected a regular CLI and a separate --features bench-close CLI")
            data = [random.Random(run * 10 + i).randbytes(257 * 1024) for i in range(len(cases) + 1)]
            results = []
            offset = 0
            for i, (n, gap) in enumerate([(256, 0)] + cases):
                if gap:
                    sleep(gap / 1000)
                us, samples = batch(root, offset, n, 8, data[i])
                offset += n
                results.append(dict(n=n, gap=gap, us=us, samples=samples))
            after = snapshot(status)
            if profile:
                diag = changes(before, after)
                stages = diag["stages"]
                releases = offset - 256
                check(stages["loose_create"][0] == offset and "loose_mkdir" not in stages, tag)
                check(stages["loose_clock_evict"][0] == stages["loose_release"][0] == releases, tag)
                check(not after["handles"]["stale_releases"], tag)
                if limit != "stock":
                    peak = after["counts"]["loose_release_peak"]
                    check(0 < peak <= (8 if limit == "free" else int(limit)), (tag, peak))
                    check(stages["loose_release_wait"][0] == releases, tag)
                record(out, tag=tag, limit=limit, run=run, **diag)
            offset = 0
            for i, result in enumerate(results):
                n = result["n"]
                for j in range(offset, offset + n):
                    path = root / f"f{j:04d}"
                    check(path.read_bytes() == data[i], path)
                    path.unlink()
                offset += n
                p95 = [sorted(col)[ceil(.95 * n) - 1] for col in zip(*result["samples"])]
                record(out, tag=tag, limit=limit, run=run, index=i, p95=p95, **result)
            snapshot(status)
    print(tag, flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("work", type=Path)
    parser.add_argument("stock", type=Path)
    parser.add_argument("experimental", type=Path)
    parser.add_argument("--runs", type=int, default=4)
    parser.add_argument("--profile", action="store_true")
    args = parser.parse_args()
    if args.runs < 1:
        parser.error("--runs must be positive")
    stock = args.stock.resolve(strict=True)
    experimental = args.experimental.resolve(strict=True)
    check(not stock.samefile(experimental), "use separate regular and experimental binaries")
    out = Path(tempfile.mkdtemp(dir=args.work.resolve(strict=True), prefix="close-"))
    print(out, flush=True)
    os.environ["LOCALAPPDATA"] = str(out / "local")
    os.environ.pop("DEDUPFS_STORE", None)
    os.environ.pop("DEDUPFS_TRACE_IO", None)
    os.environ["DEDUPFS_PROFILE_IO"] = "1" if args.profile else "0"
    limits = ["stock", "free", "2", "1"]
    cases = list(product((96, 256), (0, 50)))
    for run in range(args.runs):
        for limit in limits:
            case(out, stock if limit == "stock" else experimental, limit, run, cases, args.profile)
        limits = limits[1:] + limits[:1]
        cases = cases[-1:] + cases[:-1]


if __name__ == "__main__":
    main()
