"""Validate and compare paired P17 selective mapping runs. Negative means faster."""
import json
from pathlib import Path
from statistics import median
import sys


def compare(path):
    runs = list(map(json.loads, path.read_text().splitlines()))
    asset = "candidate" in runs[0]
    kinds = ["assets"] if asset else ["zstd", "raw"]
    pairs = {}
    for run in runs:
        trial = run["trial"]
        candidate = run["candidate"] if asset else run["mode"].startswith("select-")
        kind = "assets" if asset else run["mode"].removeprefix("select-")
        key = (kind, trial, candidate)
        assert key not in pairs and kind in kinds
        rows = run["rows"]
        if asset:
            assert len(rows) == 2
        else:
            assert len(rows) == 10 and {(r["case"], r["repeat"]) for r in rows} == {
                (c, i) for c in ("r4", "r64", "parallel", "seq", "small") for i in range(2)}
        pairs[key] = run
    n = max(run["trial"] for run in runs)
    assert n > 0 and n % 2 == 0 and len(pairs) == (n + 1) * len(kinds) * 2
    for kind in kinds:
        data = {}
        for i in range(n + 1):
            for candidate in (False, True):
                run = pairs[kind, i, candidate]
                assert run["profile"] == (i == n)
                assert run["stored"] == pairs[kind, 0, False]["stored"]
                for j, row in enumerate(run["rows"]):
                    case = ("assets", j) if asset else (row["case"], row["repeat"])
                    if i == n:
                        size = run["size"] if asset else row["size"] * row["count"]
                        assert row["requested_bytes"] == size
                        if candidate:
                            mapped = row["mapped_bytes"]
                            assert 0 <= mapped <= size
                            if not asset and case[0] != "seq":
                                assert mapped == 0
                            else:
                                print(kind, *case, "mapped", mapped, "/", size)
                    else:
                        data.setdefault(case, ([], []))[candidate].append(row["ms"])
        print(kind, "baseline ms, candidate ms, paired change %, wins /", n)
        for case, (base, cand) in data.items():
            change = [100 * (y / x - 1) for x, y in zip(base, cand, strict=True)]
            print(*case, *(round(median(v), 2) for v in (base, cand, change)),
                  sum(x < 0 for x in change))


if __name__ == "__main__":
    for arg in sys.argv[1:]:
        compare(Path(arg))
