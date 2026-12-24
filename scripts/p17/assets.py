"""Sequential reads of an explicitly supplied selection of local project assets."""
from pathlib import Path
import json
import os
import shutil
import sys
from time import perf_counter, sleep
import tempfile

from bench import (MIB, background, check, copy, fsck, metrics, mount, psutil,
                   read_load, template, wait_quiet)


def main(lab, base, candidate, codec, samples, pack_size):
    check(codec in ("none", "zstd1"), "expected none or zstd1")
    lab.mkdir()
    check(len(psutil.Process().cpu_affinity()) <= 2, "set affinity")
    os.environ.update(LOCALAPPDATA=str(lab / "local"), APPDATA=str(lab / "roam"))
    disk = os.getenv("P17_QUIET_DISK")
    wait_quiet(disk)
    with tempfile.TemporaryDirectory(dir=lab, ignore_cleanup_errors=False) as tmp:
        work = Path(tmp)
        source = work / "source"
        source.mkdir()
        files = {}
        for i, path in enumerate(samples):
            check(4*MIB <= path.stat().st_size <= 96*MIB, i)
            payload = path.read_bytes()
            files[f"asset{i}"] = payload
            (source / f"asset{i}").write_bytes(payload)
        info = template(base, work, codec, pack_size)
        with (lab / "results.jsonl").open("x") as out:
            for trial in range(9):
                profile = trial == 8
                os.environ["DEDUPFS_PROFILE_IO"] = str(int(profile))
                for index in [trial % 2, 1 - trial % 2]:
                    folder = lab / f"{trial}-{index}"
                    folder.mkdir()
                    db = folder / "store"
                    gate = wait_quiet(disk)
                    shutil.copytree(work / codec, db, copy_function=copy)
                    while (load := psutil.cpu_percent(1)) >= 65:
                        sleep(2)
                    rows = []
                    with mount([base, candidate][index], folder, 256*MIB) as (point, proc, status):
                        if disk:
                            others = background()
                            others.pop(proc.pid, None)
                            observed = perf_counter()
                        before = metrics(status)
                        for repeat in range(2):
                            start = perf_counter()
                            parts = []
                            for name in files:
                                with (point / name).open("rb", buffering=0) as f:
                                    while chunk := f.read(MIB):
                                        parts.append(chunk)
                            elapsed = perf_counter() - start
                            after = metrics(status)
                            check(b"".join(parts) == b"".join(files.values()), "mismatch")
                            rows.append(dict(ms=elapsed*1000, **{k: after[k]-before[k] for k in
                                        ("pack_bytes", "requested_bytes", "mapped_bytes") if k in after}))
                            before = after
                        if disk:
                            gate["during"] = read_load(others, background(), perf_counter() - observed)
                    fsck(base, db)
                    shutil.rmtree(db)
                    print(trial, index, round(rows[0]["ms"]), flush=True)
                    print(json.dumps(dict(trial=trial, candidate=bool(index), codec=codec, pack_size=pack_size, gate=gate,
                          profile=profile, load=load,
                          files=len(files), size=sum(map(len, files.values())), **info, rows=rows)),
                          file=out, flush=True)


if __name__ == "__main__":
    default_pack = sys.argv[5] == "--128M"
    main(*[Path(p).resolve() for p in sys.argv[1:4]], sys.argv[4],
         [Path(p) for p in sys.argv[6 if default_pack else 5:]], "128M" if default_pack else "32M")
