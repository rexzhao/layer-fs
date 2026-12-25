"""Keep a second name alive via v2 cp, then re-deduplicate one 4 KiB edit."""
import os
from pathlib import Path
import random
import shutil
import sys

from fixed import MIB, SIZE, check, copy, fsck, mount, psutil, record, run, stats, wait_quiet


def main(lab, fixtures, base, fixed):
    check(len(psutil.Process().cpu_affinity()) <= 2, "restrict CPU affinity")
    lab.mkdir()
    os.environ.update(LOCALAPPDATA=str(lab / "local"), APPDATA=str(lab / "roam"))
    original = random.Random(173).randbytes(SIZE)
    start = 19 * MIB + 8192
    block = bytes(b ^ 85 for b in original[start:start+4096])
    expected = original[:start] + block + original[start+4096:]
    for trial, mode in enumerate(("cdc", "fixed", "mixed")):
        gate = wait_quiet(os.environ["P17_QUIET_DISK"])
        exe = base if mode == "cdc" else fixed
        folder = lab / mode
        folder.mkdir()
        db = folder / "store"
        shutil.copytree(fixtures / ("fixed" if mode == "fixed" else "cdc"), db, copy_function=copy)
        before = stats(db)
        run(base, "--store", db, "cp", "seq", "saved")
        check(stats(db)["size"] == before["size"], "copy added data")
        with mount(exe, folder, 256*MIB) as (point, _, _):
            with (point / "seq").open("r+b", buffering=0) as f:
                f.seek(start)
                check(f.write(block) == len(block), "short write")
                os.fsync(f.fileno())
            check((point / "saved").read_bytes() == original, "copy isolation")
        run(exe, "--store", db, "dedup", "main", "--idle", "0")
        after = stats(db)
        check(not after["overlay"], after)
        fsck(base, db)
        old = folder / "reopen"
        old.mkdir()
        db.rename(old / "store")
        with mount(base, old, 256*MIB) as (point, _, _):
            check((point / "seq").read_bytes() == expected, "edited file")
            check((point / "saved").read_bytes() == original, "original file")
        fsck(base, old / "store")
        record(lab, trial=trial, mode=mode, gate=gate,
               delta={k: after[k]-before[k] for k in ("size", "chunks", "raw", "stored")})
        shutil.rmtree(old / "store")


if __name__ == "__main__":
    main(*map(lambda p: Path(p).resolve(), sys.argv[1:]))
