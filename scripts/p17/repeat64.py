"""Repeat the warm 64 KiB RAW case in batches to reduce single-pass noise."""
from pathlib import Path
import os
import json
import shutil
from statistics import median
import sys
from time import perf_counter, sleep

from bench import MIB, check, copy, fsck, generate, metrics, mount, plan, psutil, read, template


def main(lab, base, candidate):
    lab.mkdir()
    check(len(psutil.Process().cpu_affinity()) <= 2, "set affinity")
    os.environ.update(LOCALAPPDATA=str(lab / "local"), APPDATA=str(lab / "roam"))
    data = generate(lab / "source")["r64"]
    template(base, lab, "none")
    changes = []
    for trial in range(9):
        profile = trial == 8
        os.environ["DEDUPFS_PROFILE_IO"] = str(int(profile))
        size, (batch,) = plan("r64", trial)
        expected = [data[x:x+size] for x in batch]
        times = [[], []]
        for index in (trial % 2, 1 - trial % 2):
            folder = lab / f"{trial}-{index}"
            folder.mkdir()
            db = folder / "store"
            shutil.copytree(lab / "none", db, copy_function=copy)
            while psutil.cpu_percent(1) >= 65:
                sleep(2)
            with mount([base, candidate][index], folder, 256*MIB) as (point, _, status):
                check(read(point, "r64", batch, size) == expected, "first read")
                before = metrics(status)
                for _ in range(12):
                    start = perf_counter()
                    blocks = read(point, "r64", batch, size)
                    times[index].append((perf_counter() - start) * 1000)
                    check(blocks == expected, "repeat")
                after = metrics(status)
                check(after["misses"] == before["misses"], "unexpected cache miss")
                if profile:
                    check(after.get("mapped_bytes", 0) == 0 and after["pack_bytes"] == before["pack_bytes"]
                          and after["requested_bytes"] - before["requested_bytes"] == 12*len(batch)*size,
                          "unexpected I/O")
            fsck(base, db)
            shutil.rmtree(db)
        delta = 100 * (median(times[1]) / median(times[0]) - 1)
        if not profile:
            changes.append(delta)
        with (lab / "results.jsonl").open("a") as out:
            print(json.dumps(dict(trial=trial, profile=profile, baseline=times[0],
                                  candidate=times[1], delta=delta)), file=out)
        print(trial, round(delta, 2), flush=True)
    print("paired median %", median(changes))


if __name__ == "__main__":
    main(*[Path(p).resolve() for p in sys.argv[1:]])
