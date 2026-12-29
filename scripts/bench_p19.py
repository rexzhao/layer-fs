"""P19/P20: new synthetic stores and private WinFsp directory mounts only."""
import argparse
from contextlib import closing, contextmanager
import ctypes as c
import json
import os
from pathlib import Path
import random
import sqlite3
import subprocess
import tempfile
import time

from bench_p11_startup import check, environment


def cli(*args):
    return subprocess.check_output([exe, *args], env=env, timeout=240, encoding="utf8")


@contextmanager
def mount():
    check(not json.loads(cli("mounts")) and not os.path.lexists(point), point)
    cli("--store", db, "mount", "main", point, "--daemon", "--meta-mode", "resident",
        "--info-timeout", "0", "--dedup-interval", "0", "--no-auto-gc")
    row, = json.loads(cli("mounts"))
    check(Path(row["store"]) == db and Path(row["mount_point"]) == point, row)
    try:
        def send(request):
            with open(row["pipe_name"], "r+b", buffering=0) as pipe:
                pipe.write((request+"\n").encode())
                data = bytearray()
                end = b"end\n" if request.startswith("cp\t") else b"\n"
                removing = request.startswith("rm-progress\t")
                while not data.endswith(end) or (removing and data.splitlines()[-1].startswith(b"remove ")):
                    part = pipe.read(4096)
                    check(part, data)
                    data.extend(part)
                lines = data.decode().splitlines()
                if request.startswith("cp\t"):
                    nodes = [json.loads(line[6:]) for line in lines if line.startswith("nodes ")]
                    check(nodes[-1]["finalizing"] and nodes[-1]["files"] == opts.files, nodes[-1])
                    lines = lines[-2:-1]
                if removing:
                    samples = [json.loads(line[7:]) for line in lines if line.startswith("remove ")]
                    check(samples and samples[-1]["phase"] == "cleanup"
                          and samples[-1]["done"] == samples[-1]["total"], lines[-2:])
                    lines = lines[-1:]
                check(lines[0].startswith("OK "), data)
                return lines[0][3:]
        yield send
    finally:
        current, = json.loads(cli("mounts"))
        check(current["pid"] == row["pid"] and Path(current["store"]) == db, current)
        cli("umount", point)
        check(not json.loads(cli("mounts")) and not os.path.lexists(point), point)


def note(**fields):
    line = json.dumps(fields)
    print(line, flush=True)
    with (work/"results.jsonl").open("a") as f:
        print(line, file=f)


def walk(folder, phase, trial):
    before = json.loads(send("meta"))
    info = json.loads(subprocess.check_output([probe, "walk", point/folder, "1"], env=env))
    after = json.loads(send("meta"))
    note(phase=phase, trial=trial, folder=folder, ms=info["ms"], hits=after["hits"]-before["hits"],
         fallbacks=after["fallbacks"]-before["fallbacks"], invalid=after["invalid_inodes"],
         dirs=after["invalid_dirs"], entries=info["entries"])
    return info["digest"], info["bytes"]


def timed(command, trial):
    if opts.progress:
        command = command.replace("rm\t", "rm-progress\t")
    wal = db/"meta.v2.sqlite-wal"
    before = wal.stat().st_size if wal.exists() else 0
    start = time.perf_counter()
    result = send(command)
    duration = time.perf_counter()-start
    check(result.startswith(f"files={opts.files} "), result)
    if command.startswith("cp"):
        check("errors=0" in result, result)
    note(phase=command.split()[0], trial=trial, ms=duration*1000, result=result,
         target=command.split()[-1],
         wal_before=before, wal_after=wal.stat().st_size if wal.exists() else 0)


def modify():
    files = [Path(d)/name for d, _, names in os.walk(point/"project") for name in names]
    check(len(files) == opts.files, len(files))
    random.Random(190).shuffle(files)
    previous = 0
    for pct in ((0, 10, 30, 50) if opts.paired else (10, 30, 50)):
        limit = len(files)*pct//100
        for path in files[previous:limit]:
            os.utime(path, ns=(1700000000000000000,)*2)
        previous = limit
        folders = ("project", "clone") if opts.paired else ("project",)
        for i in range(opts.scans):
            for folder in folders[::(-1 if i % 2 else 1)]:
                check(walk(folder, f"change{pct}", i) == expected, pct)


def daily(trial, variant):
    cli("init", db)
    small = bytes(range(256))*16
    paths = [point/"src"/str(i) for i in range(opts.files-1)]
    large = point/"src"/"stream"
    data = bytearray(small*2048)
    offsets = list(range(0, len(data), 4096))
    random.Random(19).shuffle(offsets)
    other = small[::-1]
    row = {}
    with mount() as command:
        large.parent.mkdir()
        (point/"warm").write_bytes(small)
        start = time.perf_counter()
        for path in paths:
            path.write_bytes(small)
        row["create"] = (time.perf_counter()-start)*1000
        start = time.perf_counter()
        for path in paths:
            check(path.read_bytes() == small, path)
        row["open_read"] = (time.perf_counter()-start)*1000
        large.write_bytes(data)
        with large.open("r+b", buffering=0) as f:
            start = time.perf_counter()
            for pos in offsets:
                f.seek(pos)
                check(f.read(4096) == small, pos)
            row["read4k"] = (time.perf_counter()-start)*1000
            start = time.perf_counter()
            for pos in offsets[::2]:
                f.seek(pos)
                check(f.write(other) == 4096, pos)
                data[pos:pos+4096] = other
            os.fsync(f.fileno())
            row["write4k"] = (time.perf_counter()-start)*1000
        check(large.read_bytes() == data, "readback")
        start = time.perf_counter()
        result = command("cp\tpn\tsrc\tcopy")
        row["overlay_cp"] = (time.perf_counter()-start)*1000
        check("errors=0" in result and "shared_files=0 " in result, result)
        check((point/"copy"/"stream").read_bytes() == data, "loose")
        for path in paths:
            check((point/"copy"/path.name).read_bytes() == small, "slab")
        result = command("rm\tcopy")
        check(result.startswith(f"files={opts.files} "), result)
    with mount():
        check(large.read_bytes() == data and not (point/"copy").exists(), "remount")
    cli("--store", db, "fsck", "--verify-stats", "--verify-packs")
    note(phase="daily", trial=trial, variant=variant, **row)


if __name__ == "__main__":
    ap = argparse.ArgumentParser()
    ap.add_argument("base", type=Path)
    ap.add_argument("exe", type=Path)
    ap.add_argument("--files", type=int, default=100000)
    ap.add_argument("--rounds", type=int, default=3)
    ap.add_argument("--changes", action="store_true")
    ap.add_argument("--paired", action="store_true", help="compare time changes to an intact resident clone")
    ap.add_argument("--scans", type=int, default=2)
    ap.add_argument("--progress", action="store_true", help="use GUI removal progress protocol")
    ap.add_argument("--last-refs", action="store_true", help="also remove synthetic originals after fsck")
    ap.add_argument("--daily", type=Path, help="compare EXE to this candidate in alternating order")
    opts = ap.parse_args()
    base = opts.base.resolve(strict=True)
    check(base.parent == Path(__file__).resolve().parents[1]/"target", base)
    mask, system = c.c_size_t(), c.c_size_t()
    check(c.windll.kernel32.GetProcessAffinityMask(c.c_void_p(-1), c.byref(mask), c.byref(system))
          and mask.value.bit_count() <= 2, "restrict affinity to two logical processors")
    exe, probe = opts.exe.resolve(strict=True), base/"base/p3_probe.exe"
    work = Path(tempfile.mkdtemp(prefix="walk-", dir=base))
    print(work, flush=True)
    env = environment(work)
    point, db = work/"mnt", work/"db"
    if opts.daily:
        opts.files = 513
        pair = [("base", exe), ("candidate", opts.daily.resolve(strict=True))]
        for i in range(opts.rounds):
            for variant, exe in pair[::(-1 if i % 2 else 1)]:
                db = work/f"{i}-{variant}"
                daily(i, variant)
        raise SystemExit
    check(4096 <= opts.files <= 1_000_000 and min(opts.rounds, opts.scans) > 0, opts.files)
    # p3_probe puts the first min(total/2, 102546) files in Dir_00000001.
    total = opts.files + min(opts.files, 102546)
    subprocess.check_output([probe, "generate", db, str(total)], env=env, timeout=180)
    with mount() as send:
        (point/"project").mkdir()
    # Assemble a synthetic tree offline. A Windows directory move may itself
    # enumerate descendants, which is outside the operations under test.
    with closing(sqlite3.connect(db/"meta.v2.sqlite")) as conn, conn:
        project, = conn.execute("SELECT child_id FROM dentries WHERE parent_id=0 AND folded_name=?",
                                (b"PROJECT",)).fetchone()
        moved = conn.execute("UPDATE dentries SET parent_id=? WHERE parent_id=0 AND kind=2 "
                             "AND child_id<>? AND folded_name<>?", (project, project, b"DIR_00000001"))
        check(moved.rowcount == 64, moved.rowcount)
    with mount() as send:
        expected = walk("project", "original", 0)
        for i in range(1, opts.scans):
            check(walk("project", "original", i) == expected, "repeat")
        for trial in range(opts.rounds):
            timed("cp\tpn\tproject\tclone", trial)
            for phase in ("created", "repeat"):
                check(walk("clone", phase, trial) == expected, "copy")
            if trial+1 < opts.rounds:
                timed("rm\tclone", trial)
        if opts.changes and not opts.paired:
            modify()
    if opts.paired:
        # Reload both trees into the same snapshot before changing only the source.
        with mount() as send:
            modify()
    with mount() as send:
        for trial in range(opts.scans):
            for folder in ("clone", "project"):
                check(walk(folder, "remount", trial) == expected, "reopen")
        timed("rm\tclone", opts.rounds-1)
        check(not (point/"clone").exists(), "not removed")
        check(walk("project", "source", 0) == expected, "original")
    note(phase="checked", fsck=cli("--store", db, "fsck", "--verify-stats", "--verify-packs"))
    if opts.last_refs:
        with mount() as send:
            check(send("rm\tDir_00000001").startswith(f"files={min(opts.files, 102546)} "), "wide")
            timed("rm\tproject", 0)
            check(not (point/"project").exists(), "project")
        note(phase="empty", fsck=cli("--store", db, "fsck", "--verify-stats", "--verify-packs"))
