"""Check P17 fixed-size result sets and summarize paired observations."""
import json
from pathlib import Path
from statistics import median
import sys


def compare(groups, getter):
    a, b = [[getter(r) for r in g] for g in groups]
    delta = [100*(y/x-1) for x, y in zip(a, b, strict=True) if x]
    print(*(round(x, 2) for x in (median(a), median(b), median(delta))),
          sum(d < 0 for d in delta), "/", len(delta))


def summarize(path):
    rows = list(map(json.loads, path.read_text().splitlines()))
    imports = "operation" in rows[0]
    cases = ("fresh", "edit") if imports else ("mounted",)
    for case in cases:
        groups = [[r for r in rows if r["mode"] == m and r.get("operation", "mounted") == case
                   and not r.get("profile")] for m in ("cdc", "fixed")]
        n = len(groups[0])
        assert n > 0 and all([r["trial"] for r in g] == list(range(n)) for g in groups)
        print(case, "CDC fixed paired% wins")
        if imports:
            for k in ("ms", "cpu_ms"):
                print(k, end=" ")
                compare(groups, lambda r: r[k])
            for mode in ("cdc", "fixed", "mixed"):
                for r in rows:
                    if r["mode"] == mode and r["trial"] == 0 and (r["operation"] == "fresh") == (case == "fresh"):
                        print(mode, r["operation"], r.get("delta", r["stats"]))
        else:
            for i, row in enumerate(groups[0][0]["rows"]):
                print(row["case"], row["repeat"], end=" ")
                compare(groups, lambda r: r["rows"][i]["ms"])
            for k in ("first_ms", "writes_ms", "create_ms"):
                print(k, end=" ")
                compare(groups, lambda r: r["writes"][k])
            for k in ("ms", "cpu_ms"):
                print("dedup", k, end=" ")
                compare(groups, lambda r: r["dedup"][k])
            for r in rows:
                if r["profile"]:
                    print(r["mode"], "initial", r["initial"]["size"], "appended", r["appended"],
                          "mapped", sum(x["mapped_bytes"] for x in r["rows"]))
    print("max other dedupfs bytes/s", max((r.get("background") or r["gate"]["during"])[1] for r in rows))


if __name__ == "__main__":
    for p in sys.argv[1:]:
        summarize(Path(p))
