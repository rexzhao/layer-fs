"""Stress the bounded mapping pool on an isolated RAW fixture, then reopen with v2."""
from concurrent.futures import ThreadPoolExecutor
import json
import os
from pathlib import Path
import shutil
import sys

from bench import CASES, MIB, SIZE, check, fsck, generate, metrics, mount, psutil, run, template


def main(lab, base, candidate):
    lab.mkdir()
    check(len(psutil.Process().cpu_affinity()) <= 2, "set affinity")
    os.environ.update(LOCALAPPDATA=str(lab / "local"), APPDATA=str(lab / "roam"),
                      DEDUPFS_PROFILE_IO="1")
    data = generate(lab / "source")
    info = template(base, lab, "none", "16M")
    check(info["packs"] > 8, info)
    db = lab / "store"
    (lab / "none").rename(db)
    with mount(candidate, lab, 16 * MIB) as (point, proc, status):
        def control(*args):
            run(candidate, "--store", db, "cache", "--pid", str(proc.pid), *args)

        def verify(case):
            with (point / case).open("rb", buffering=0) as f:
                for off in range(0, SIZE, MIB):
                    check(f.read(MIB) == data[case][off:off + MIB], (case, off))
                check(not f.read(1), "EOF")

        start = metrics(status)
        with ThreadPoolExecutor(4) as pool:
            for action in ("trim-handles", "clear", "trim-handles"):
                jobs = [pool.submit(verify, c) for c in CASES]
                control(action)
                for job in jobs:
                    job.result()
        after = metrics(status)
        mapped = after["mapped_bytes"] - start["mapped_bytes"]
        check(mapped > 0, after)
        control("trim-handles")
        check(status()["runtime"]["cache"]["pack_readers"] == 0, "readers retained")
        control("resize", "0")
        verify("seq")
        check(metrics(status)["mapped_bytes"] == after["mapped_bytes"], "zero cache mapped")
        control("resize", "16M")
        verify("seq")
        check(metrics(status)["mapped_bytes"] > after["mapped_bytes"], "mapping not resumed")
        off = 3 * MIB - 1
        with (point / "seq").open("r+b", buffering=0) as f:
            f.seek(off)
            check(f.write(b"edit") == 4, "short write")
            os.fsync(f.fileno())
        data["seq"] = data["seq"][:off] + b"edit" + data["seq"][off+4:]
        verify("seq")
    fsck(base, db)
    reopen = lab / "reopen"
    reopen.mkdir()
    db.rename(reopen / "store")
    with mount(base, reopen, 16 * MIB) as (point, _, _):
        for case in CASES:
            verify(case)
    fsck(base, reopen / "store")
    shutil.rmtree(reopen / "store")
    print(json.dumps(dict(**info, concurrent_bytes=3 * SIZE * len(CASES), mapped_bytes=mapped,
                          trim=True, resize=True, overwrite=True, reopen=True, fsck=True)))


if __name__ == "__main__":
    main(*[Path(p).resolve() for p in sys.argv[1:]])
