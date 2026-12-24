"""Reduce anonymous P17-0A JSONL. Deduplication never crosses an invocation."""
import csv
from collections import Counter, defaultdict
import json
from pathlib import Path
import sys

MODES = ("cdc", "64k", "128k", "256k", "file")


def reduce(path, labels):
    groups = defaultdict(Counter)
    for line in path.read_text().splitlines():
        r = json.loads(line)
        label = labels[r["branch"]]
        groups[label, r["mode"]].update(r["stats"])
    for label in labels:
        base = groups[label, "cdc"]
        for mode in MODES:
            s = groups[label, mode]
            assert 0 < s["files"] == base["files"]
            assert s["bytes"] == base["bytes"] and s["small"] == base["small"]
            assert s["new_bytes"] <= s["vs_previous_bytes"] <= s["unique_bytes"] <= s["bytes"]
            assert s["new_chunks"] <= s["unique"] <= s["refs"]
            if mode == "cdc":
                assert s["raw_payload"] <= s["stored"] <= s["new_bytes"]
            yield dict(root=label, mode=mode, **s)


def main(lab, dest):
    rows = [*reduce(lab / "stats.jsonl", ["work1", "work2"]),
            *reduce(lab / "shared.jsonl", ["git", "svn", "work3", "pointer1", "pointer2"])]
    with dest.open("w", newline="") as f:
        writer = csv.DictWriter(f, rows[0], lineterminator="\n")
        writer.writeheader()
        writer.writerows(rows)


if __name__ == "__main__":
    main(*map(Path, sys.argv[1:]))
