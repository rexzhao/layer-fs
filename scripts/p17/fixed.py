"""Isolated P17 fixed-size experiment, Windows x64. See the accompanying report."""
import ctypes as ct
from contextlib import closing
import json
import os
from pathlib import Path
import random
import shutil
import sqlite3
import subprocess
import sys
import tempfile
from time import perf_counter, sleep

from bench import (CASES, MIB, SIZE, background, check, copy, fsck, generate, measure, metrics,
                   mount, psutil, read_load, run, template, ThreadPoolExecutor, wait_quiet)

BLOCK = 256 * 1024


def timed(exe, db, *args):
    # Keep the completed child handle until GetProcessTimes has sampled user+kernel CPU.
    other = background()
    start = perf_counter()
    with subprocess.Popen([exe, "--store", db, *args], stdout=subprocess.PIPE,
                          stderr=subprocess.PIPE) as proc:
        out, err = proc.communicate(timeout=240)
        sec = perf_counter() - start
        check(proc.returncode == 0, (out[-200:], err[-300:]))
        times = [ct.c_uint64() for _ in range(4)]
        check(ct.windll.kernel32.GetProcessTimes(ct.c_void_p(int(proc._handle)),
              *[ct.byref(v) for v in times]), "process time")
    return dict(ms=sec * 1000, cpu_ms=(times[2].value + times[3].value) / 10000,
                background=read_load(other, background(), sec))


def stats(db):
    with closing(sqlite3.connect((db / "meta.v2.sqlite").as_uri() + "?mode=ro", uri=True)) as c:
        chunks, raw, stored, refs, longest = c.execute(
            "select count(*),sum(raw_len),sum(stored_len),sum(refcount),max(raw_len) from chunks"
        ).fetchone()
        packs, size = c.execute("select count(*),sum(size_bytes) from packs").fetchone()
        files, logical, overlay = c.execute(
            "select count(*),sum(size),sum(storage_mode=1) from inodes where kind=1"
        ).fetchone()
        manifests = c.execute("select coalesce(sum(length(entries)),0) from inode_manifests").fetchone()[0]
    return dict(files=files, logical=logical, overlay=overlay, chunks=chunks, raw=raw,
                stored=stored, refs=refs, longest=longest, packs=packs, size=size, manifests=manifests)


def record(lab, **row):
    with (lab / "results.jsonl").open("a") as f:
        print(json.dumps(row), file=f)
    print(row["trial"], row["mode"], row.get("operation", ""), flush=True)


def sources(root):
    # Bounded sample. Never follow a junction or symbolic link.
    for kind, folder, limit, budget in (
            ("git", root.parent / ".git/objects/pack", 3, 256*MIB),
            ("svn", root.parent.parent / ".svn/pristine/00", 512, 64*MIB),
            ("assets", root / "Assets/_Res", 768, 96*MIB)):
        check(folder.resolve() == folder, "unexpected sample root")
        count, used = 0, 0
        for top, dirs, files in os.walk(folder):
            dirs[:] = sorted(d for d in dirs if not os.path.isjunction(Path(top)/d)
                             and not (Path(top)/d).is_symlink())
            for name in sorted(files):
                path = Path(top) / name
                if path.is_symlink():
                    continue
                size = path.stat().st_size
                if kind == "git" and (path.suffix != ".pack" or not 32*MIB < size < 96*MIB):
                    continue
                if size + used > budget:
                    continue
                yield kind, path
                count += 1
                used += size
                if count == limit:
                    break
            if count == limit:
                break
        check(count == limit, (kind, count))


def corpus(work, root):
    for name in ("same", "edit", "shift"):
        (work / name).mkdir()
    counts = {}
    for i, (kind, path) in enumerate(sources(root)):
        before = path.stat()
        data = path.read_bytes()
        check(before.st_mtime_ns == path.stat().st_mtime_ns and before.st_size == len(data), i)
        name = f"{kind}{i}"
        info = counts.setdefault(kind, [0, 0, 0])
        info[0] += 1
        info[1] += len(data)
        split = len(data) // 2
        edited = shifted = data
        if len(data) > BLOCK:
            info[2] += 1
            edited = data[:split] + bytes(b ^ 85 for b in data[split:split+4096]) + data[split+4096:]
            shifted = data[:split] + b"\x81" + data[split:]
        for label, blob in (("same", data), ("edit", edited), ("shift", shifted)):
            (work / label / name).write_bytes(blob)
        if i % 64 == 0:
            sleep(.05)
    return counts


def ingest(lab, base, fixed, root, trials):
    disk = os.environ["P17_QUIET_DISK"]
    wait_quiet(disk)
    with tempfile.TemporaryDirectory(dir=lab) as tmp:
        work = Path(tmp)
        counts = corpus(work, root)
        print(counts, flush=True)
        total = sum(v[0] for v in counts.values())
        for trial in range(trials):
            for index in (trial % 2, 1 - trial % 2):
                mode, exe = [("cdc", base), ("fixed", fixed)][index]
                db = work / mode
                run(base, "init", db, "--codec", "zstd1")
                gate = wait_quiet(disk)
                fresh = timed(exe, db, "import", work / "same", "original", "--threads", "1")
                before = stats(db)
                check(before["files"] == total and not before["overlay"], before)
                if index:
                    check(before["longest"] == BLOCK, before)
                fsck(base, db)
                record(lab, trial=trial, mode=mode, operation="fresh", corpus=counts, gate=gate,
                       stats=before, **fresh)
                for next_mode, writer in [(mode, exe)] + ([("mixed", fixed)] if not index else []):
                    for op in (["edit"] if trial else ["same", "edit", "shift"]):
                        clone = work / "clone"
                        shutil.copytree(db, clone)
                        gate = wait_quiet(disk)
                        cost = timed(writer, clone, "import", work / op, "branch", "--threads", "1")
                        after = stats(clone)
                        check(after["files"] == total*2 and not after["overlay"], after)
                        delta = {k: after[k] - before[k] for k in ("size", "chunks", "stored", "raw", "refs")}
                        if op == "same" and next_mode != "mixed":
                            check(delta["chunks"] == 0, delta)
                        fsck(base, clone)
                        record(lab, trial=trial, mode=next_mode, operation=op, gate=gate,
                               stats=after, delta=delta, **cost)
                        shutil.rmtree(clone)
                shutil.rmtree(db)


def changes(point, data):
    # The first write materializes packed data. Subsequent edits stay in Overlay.
    buf = bytearray(data["seq"])
    rng = random.Random(17256)
    blocks = [(offset, rng.randbytes(4096)) for offset in
              [3*MIB - 1, *rng.sample(range(0, SIZE - 4096, 4096), 128)]]
    for off, block in blocks:
        buf[off:off+4096] = block
    with (point / "seq").open("r+b", buffering=0) as f:
        start = perf_counter()
        for i, (off, block) in enumerate(blocks):
            f.seek(off)
            check(f.write(block) == len(block), "short write")
            if i == 0:
                first = perf_counter()
        os.fsync(f.fileno())
        end = perf_counter()
    small = [rng.randbytes(4096) for _ in range(64)]
    start_small = perf_counter()
    for i, blob in enumerate(small):
        (point / f"extra{i}").write_bytes(blob)
    stop = perf_counter()
    check((point / "seq").read_bytes() == buf, "overlay")
    return dict(first_ms=(first-start)*1000, writes_ms=(end-first)*1000,
                create_ms=(stop-start_small)*1000), buf, small


def verify(point, data, buf, small):
    for case in CASES:
        check((point / case).read_bytes() == (buf if case == "seq" else data[case]), case)
    for prefix, values in [("extra", small), ("file", data["small"])]:
        for i, blob in enumerate(values):
            check((point / f"{prefix}{i}").read_bytes() == blob, i)


def mounted(lab, base, fixed, trials):
    disk = os.environ["P17_QUIET_DISK"]
    wait_quiet(disk)
    data = generate(lab / "source")
    data["seq"] = random.Random(173).randbytes(SIZE)
    (lab / "source/seq").write_bytes(data["seq"])
    for name, exe in (("cdc", base), ("fixed", fixed)):
        template(exe, lab, "zstd1")
        (lab / "zstd1").rename(lab / name)
    for trial in range(trials + 1):
        profile = trial == trials
        os.environ["DEDUPFS_PROFILE_IO"] = str(int(profile))
        for index in ([trial % 2, 1 - trial % 2] + ([2] if profile or trial == 0 else [])):
            mode = ["cdc", "fixed", "mixed"][index]
            exe = base if not index else fixed
            folder = lab / f"{trial}-{mode}"
            folder.mkdir()
            db = folder / "store"
            gate = wait_quiet(disk)
            shutil.copytree(lab / ("fixed" if index == 1 else "cdc"), db, copy_function=copy)
            initial = stats(db)
            rows = []
            with mount(exe, folder, 256*MIB) as (point, proc, status):
                other = background()
                other.pop(proc.pid, None)
                start = perf_counter()
                with ThreadPoolExecutor(8) as pool:
                    for case in (*CASES, "small"):
                        rows.extend(measure(point, proc, status, data, trial, case, pool))
                if profile:
                    for row in rows:
                        expected = SIZE - MIB if row["case"] == "seq" else 0
                        check(row["mapped_bytes"] == expected, row)
                        check(row["requested_bytes"] == row["size"] * row["count"], row)
                writes, buf, small = changes(point, data)
                metrics(status)
                gate["during"] = read_load(other, background(), perf_counter() - start)
            before = stats(db)
            check(before["overlay"] == 65, before)
            cost = timed(exe, db, "dedup", "main", "--idle", "0")
            after = stats(db)
            check(not after["overlay"], after)
            if mode == "fixed":
                check(after["longest"] == BLOCK, after)
            fsck(base, db)
            if profile or trial == 0:
                run(base, "--store", db, "gc", "--threshold", "0")
                fsck(base, db)
                old = folder / "reopen"
                old.mkdir()
                db.rename(old / "store")
                db = old / "store"
                with mount(base, old, 256*MIB) as (point, _, _):
                    verify(point, data, buf, small)
                fsck(base, db)
            record(lab, trial=trial, profile=profile, mode=mode, gate=gate, rows=rows, writes=writes,
                   initial=initial, after=after, dedup=cost, appended=after["size"] - before["size"])
            shutil.rmtree(db)


if __name__ == "__main__":
    stage = sys.argv[1]
    lab, base, fixed = [Path(s).resolve() for s in sys.argv[2:5]]
    trials = int(sys.argv[5])
    check(len(psutil.Process().cpu_affinity()) <= 2, "restrict CPU affinity first")
    check(trials >= 0 and stage in ("ingest", "mounted"), "invalid run")
    lab.mkdir()
    os.environ.update(LOCALAPPDATA=str(lab / "local"), APPDATA=str(lab / "roam"),
                      DEDUPFS_PROFILE_IO="0")
    if stage == "ingest":
        ingest(lab, base, fixed, Path(sys.argv[6]), trials)
    else:
        mounted(lab, base, fixed, trials)
