"""Check P17-0B trial coverage and print paired medians. Input is anonymous JSONL."""
from collections import defaultdict
import json
from pathlib import Path
from statistics import median
import sys


def summarize(source):
    runs = [json.loads(line) for line in source.read_text().splitlines()]
    modes = ("zstd", "raw", "raw0", "mapped")
    groups = defaultdict(dict)
    trials = {run["trial"] for run in runs if not run["profile"]}
    assert trials and len(trials) % 4 == 0
    assert {(r["trial"], r["mode"]) for r in runs} == {
        (t, mode) for t in range(len(trials) + 1) for mode in modes
    }
    assert len(runs) == 4 * (len(trials) + 1)
    for run in runs:
        mode = run["mode"]
        rows = run["rows"]
        assert {(r["case"], r["repeat"]) for r in rows} == {
            (c, rep) for c in ("r4", "r64", "parallel", "seq", "small") for rep in range(2)
        }
        assert len(rows) == 10
        if mode == "mapped":
            assert run["mapped_bytes"] == 1234567 + 7 + sum(r["count"] * r["size"] for r in rows)
        if run["profile"]:
            assert run["trial"] == len(trials)
            assert all(r["requested_bytes"] == r["count"] * r["size"] for r in rows)
            continue
        for r in rows:
            groups[r["case"], r["repeat"]][mode, run["trial"]] = r

    print("ms: zstd raw raw0 mapped | paired mapped vs zstd/raw/raw0 in % (wins)")
    for key, g in groups.items():
        def times(mode):
            return [g[mode, t]["ms"] for t in sorted(trials)]

        def diff(mode):
            ds = [m / b - 1 for m, b in zip(times("mapped"), times(mode))]
            return f"{median(ds)*100:+.1f}% ({sum(d<0 for d in ds)})"
        print(*key, *(round(median(times(m)), 2) for m in modes), "|", *(diff(m) for m in modes[:-1]))

    print("median sampled peak private MiB, RSS MiB, total daemon CPU ms, faults")
    for m in modes:
        per_run = [r["rows"] for r in runs if r["mode"] == m and not r["profile"]]
        print(m, *(round(median(max(x[k] for x in rows) for rows in per_run) / 2**20, 1)
                    for k in ("private", "rss")),
              *(round(median(sum(x[k] for x in rows) for rows in per_run), 1)
                for k in ("cpu_ms", "faults")))


if __name__ == "__main__":
    summarize(Path(sys.argv[1]))
