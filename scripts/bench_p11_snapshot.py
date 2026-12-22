"""P11-C1. Run only on P11-A synthetic fixtures, with the bench-snapshot p3_probe."""
import argparse
import json
from pathlib import Path
import subprocess
import time

import psutil

from bench_p11_startup import DB, SIZES, check, clone, copy_uncached, environment


def measure(probe, fixtures, output, sizes=SIZES, rounds=3):
    output.mkdir()
    env = environment(output)

    def run(folder, mode):
        with subprocess.Popen([probe, "snapshot", folder, mode], env=env,
                              stdout=subprocess.PIPE, encoding="utf8") as proc:
            child = psutil.Process(proc.pid)
            private = working = 0
            while proc.poll() is None:
                try:
                    memory = child.memory_info()
                except psutil.NoSuchProcess:
                    break
                private = max(private, memory.peak_pagefile)
                working = max(working, memory.peak_wset)
                time.sleep(.005)
            lines = proc.communicate()[0].splitlines()
            check(proc.returncode == 0, (folder, mode, lines))
        row = json.loads(lines[-1])
        if mode == "verify":
            row.update(json.loads(lines[-2]))
        row.update(peak_private=private, peak_ws=working)
        return row

    with (output / "rows.jsonl").open("x", encoding="utf8") as log:
        for files in sizes:
            source = fixtures / f"n{files}"
            for trial in range(1, rounds + 1):
                base = output / f"{files}-{trial}"
                base.mkdir()
                clone(source, base / "store")
                snapshot = base / "index.bin"
                build = run(base, "build")
                env["P11_DIGEST"] = build.pop("digest")
                check(build["chunks"] == 128 + files * 324 // 1000, build)

                def record(row, phase):
                    for key in ("inodes", "chunks", "dentries"):
                        check(row[key] == build[key], row)
                    row.update(files=files, trial=trial, phase=phase,
                               db_bytes=(source / DB).stat().st_size,
                               snapshot_bytes=snapshot.stat().st_size)
                    print(json.dumps(row), file=log, flush=True)
                    print(files, trial, row["mode"], phase, round(row["load_ms"]), flush=True)

                record(build, "generate")
                if trial == 1:
                    record(run(base, "verify"), "verify")
                modes = ["sqlite", "stream", "bulk"]
                for mode in modes[trial % 3:] + modes[:trial % 3]:
                    folder = base / mode
                    folder.mkdir()
                    if mode == "sqlite":
                        clone(source, folder / "store")
                    else:
                        copy_uncached(snapshot, folder / "index.bin")
                    for phase in ("fresh", "repeat"):
                        record(run(folder, mode), phase)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("probe", type=Path)
    parser.add_argument("fixtures", type=Path)
    parser.add_argument("output", type=Path, help="new scratch directory")
    args = parser.parse_args()
    measure(args.probe.resolve(), args.fixtures.resolve(), args.output.resolve())
