"""P17-0B Windows test. Requires Python 3.12+, psutil, WinFsp and two restricted CPU IDs."""
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager
import ctypes
import json
import os
from pathlib import Path
import random
import re
import shutil
import sqlite3
import subprocess
import sys
from time import perf_counter as clock, sleep

import psutil

MIB = 1 << 20
MODES = ("zstd", "raw", "raw0", "mapped")
CASES = ("r4", "r64", "parallel", "seq")
SIZE = 48 * MIB
SMALL = 512
COPY = ctypes.WinDLL("kernel32", use_last_error=True).CopyFileExW
COPY.argtypes = [ctypes.c_wchar_p, ctypes.c_wchar_p, ctypes.c_void_p,
                 ctypes.c_void_p, ctypes.c_void_p, ctypes.c_uint32]


def background():
    return {p.pid: p.io_counters() for p in psutil.process_iter(["name"])
            if (p.info["name"] or "").lower().startswith("dedupfs")}


def read_load(before, after, seconds):
    return [round(sum(getattr(after[k], field) - getattr(before[k], field)
                      for k in before.keys() & after.keys()) / seconds, 1)
            for field in ("read_count", "read_bytes", "write_bytes")]


def wait_quiet(disk):
    if not disk:
        return
    consecutive = 0
    a, b = psutil.disk_io_counters(perdisk=True)[disk], background()
    while consecutive < 2:
        start = clock()
        cpu = psutil.cpu_percent(1)
        x, y = psutil.disk_io_counters(perdisk=True)[disk], background()
        dt = clock() - start
        physical = read_load({disk: a}, {disk: x}, dt)
        other = read_load(b, y, dt)
        quiet = (cpu < 50 and physical[0] < 1000 and physical[1] < 8*MIB
                 and physical[2] < 16*MIB and other[0] < 500 and other[1] < 2*MIB)
        consecutive = consecutive + 1 if quiet else 0
        a, b = x, y
    return dict(cpu=cpu, disk=physical, background=other)


def check(ok, info):
    if not ok:
        raise RuntimeError(info)


def run(*args):
    p = subprocess.run(args, capture_output=True, timeout=180)
    check(p.returncode == 0, (args, p.stdout[-500:], p.stderr[-500:]))
    return p.stdout.decode("utf8")


def fsck(cli, db):
    msg = run(cli, "--store", db, "fsck", "--verify-packs", "--verify-stats")
    check("statistics verified" in msg and "missing_chunks=0 corrupt_chunks=0 "
          "mismatched_refcounts=0 orphan_chunks=0 pack_accounting_diffs=0" in msg, msg)


def generate(src):
    src.mkdir()
    rng = random.Random(1701)
    mask = bytes(x & 15 for x in range(256))
    data = {}
    for case in CASES:
        data[case] = b"".join(rng.randbytes(MIB) + rng.randbytes(MIB).translate(mask)
                              for _ in range(SIZE // (2 * MIB)))
        (src / case).write_bytes(data[case])
    data["small"] = [rng.randbytes(4096) for _ in range(SMALL)]
    for i, blob in enumerate(data["small"]):
        (src / f"file{i}").write_bytes(blob)
    return data


def template(cli, lab, codec, pack_size="32M"):
    db = lab / codec
    run(cli, "init", db, "--codec", codec, "--pack-size", pack_size)
    run(cli, "--store", db, "import", lab / "source", "--threads", "1")
    run(cli, "--store", db, "gc", "--threshold", "100")
    fsck(cli, db)
    with sqlite3.connect((db / "meta.v2.sqlite").as_uri() + "?mode=ro", uri=True) as conn:
        n, sealed, size = conn.execute("select count(*),sum(sealed),sum(size_bytes) from packs").fetchone()
    conn.close()
    check(n > 1 and sealed == n, (n, sealed))
    print(codec, n, "sealed packs", size, flush=True)
    return dict(packs=n, stored=size)


def copy(src, dst):
    if str(src).endswith(".pack"):
        # COPY_FILE_NO_BUFFERING | COPY_FILE_FAIL_IF_EXISTS. Not a system cache flush.
        if not COPY(str(src), str(dst), None, None, None, 0x1001):
            raise ctypes.WinError(ctypes.get_last_error())
        return dst
    return shutil.copyfile(src, dst)


@contextmanager
def mount(cli, folder, cache):
    db, point = folder / "store", folder / "mnt"
    os.environ["P17_STORE"] = str(db)
    check(not os.path.lexists(point) and not json.loads(run(cli, "mounts")), folder)
    args = [cli, "--store", db, "mount", "main", point, "--meta-mode", "resident",
            "--cache", str(cache), "--no-auto-gc", "--info-timeout", "0", "--dedup-interval", "0"]
    log = folder / "mount.log"
    with log.open("xb") as stream:
        p = subprocess.Popen(args, stdout=stream, stderr=stream)

        def status():
            rows = json.loads(run(cli, "mounts"))
            if not rows:
                return None
            m = rows[0]
            check(len(rows) == 1 and m["pid"] == p.pid and Path(m["store"]) == db
                  and Path(m["mount_point"]) == point, rows)
            return m

        try:
            for _ in range(100):
                check(p.poll() is None, log.read_bytes()[-600:])
                m = status()
                if m and m.get("runtime"):
                    break
                sleep(.1)
            else:
                raise TimeoutError(log)
            proc = psutil.Process(p.pid)
            check(set(proc.cpu_affinity()) <= set(psutil.Process().cpu_affinity()), proc.cpu_affinity())
            yield point, proc, status
        finally:
            if p.poll() is None and status():
                for _ in range(60):
                    snap = status().get("runtime")
                    if snap and not (snap["open_files"] or snap["open_dirs"]):
                        break
                    sleep(.1)
                run(cli, "umount", point)
            check(p.wait(timeout=30) == 0 and not status() and not os.path.lexists(point), log)


def read(point, case, offsets, size):
    if case == "small":
        return [(point / f"file{i}").read_bytes() for i in offsets]
    with (point / case).open("rb", buffering=0) as f:
        if case == "seq":
            return [f.read(size) for _ in offsets]
        blocks = []
        for off in offsets:
            f.seek(off)
            blocks.append(f.read(size))
        return blocks


def plan(case, trial):
    rng = random.Random(trial + 177)
    if case == "small":
        return 4096, [rng.sample(range(SMALL), SMALL)]
    if case == "seq":
        return MIB, [range(0, SIZE, MIB)]
    size = 65536 if case == "r64" else 4096
    count = {"r4": 768, "r64": 256, "parallel": 1536}[case]
    threads = 8 if case == "parallel" else 1
    offsets = rng.sample(range(0, SIZE, size), count)
    return size, [offsets[i::threads] for i in range(threads)]


def metrics(status):
    for _ in range(30):
        r = status().get("runtime")
        if r and not r["open_files"] and not r["open_dirs"]:
            return dict(r.get("counts") or {}, **{k: r["cache"][k] for k in ("hits", "misses", "evictions")})
        sleep(.05)
    raise TimeoutError("no idle metrics")


def cpu(proc):
    t = proc.cpu_times()
    return t.user + t.system


def measure(point, proc, status, data, trial, case, pool):
    size, batches = plan(case, trial)
    count = sum(map(len, batches))
    before = metrics(status)
    for repeat in range(2):
        mem = proc.memory_info()
        c = cpu(proc)
        t = clock()
        if len(batches) == 1:
            result = [read(point, case, batches[0], size)]
        else:
            jobs = [pool.submit(read, point, case, batch, size) for batch in batches]
            result = [job.result() for job in jobs]
        elapsed = clock() - t
        used = cpu(proc) - c
        post = proc.memory_info()
        after = metrics(status)
        for batch, blobs in zip(batches, result, strict=True):
            for off, blob in zip(batch, blobs, strict=True):
                want = data[case][off] if case == "small" else data[case][off:off + size]
                check(blob == want, (case, off))
        yield dict(case=case, repeat=repeat, count=count, size=size,
                   ms=elapsed * 1000, cpu_ms=used * 1000, private=post.private, rss=post.rss,
                   faults=post.num_page_faults - mem.num_page_faults,
                   **{k: after[k] - before[k] for k in ("hits", "misses", "evictions",
                      "pack_bytes", "requested_bytes", "decoded_bytes", "mapped_bytes") if k in before})
        before = after


def main(lab, cli, mapped, trials, selective=False):
    modes = ("zstd", "raw", "select-zstd", "select-raw") if selective else MODES
    lab.mkdir()
    affinity = psutil.Process().cpu_affinity()
    check(len(affinity) <= 2, "set processor affinity first")
    psutil.Process().nice(psutil.BELOW_NORMAL_PRIORITY_CLASS)
    os.environ.update(LOCALAPPDATA=str(lab / "local"), APPDATA=str(lab / "roam"))
    disk = os.getenv("P17_QUIET_DISK")
    wait_quiet(disk)
    data = generate(lab / "source")
    info = {codec: template(cli, lab, codec) for codec in ("none", "zstd1")}
    with (lab / "results.jsonl").open("x") as out:
        for trial in range(trials + 1):
            profile = trial == trials
            os.environ["DEDUPFS_PROFILE_IO"] = str(int(profile))
            for i in (0, 1, 3, 2):
                mode = modes[(i + trial) % 4]
                codec = "zstd1" if mode.endswith("zstd") else "none"
                cache = 256 * MIB if selective or mode in ("zstd", "raw") else 0
                folder = lab / f"{trial}-{mode}"
                folder.mkdir()
                db = folder / "store"
                gate = wait_quiet(disk)
                shutil.copytree(lab / codec, db, copy_function=copy)
                while (load := psutil.cpu_percent(1)) >= 65:
                    sleep(2)
                print(trial, mode, load, flush=True)
                rows = []
                candidate = mode.startswith("select-")
                with mount(mapped if candidate or mode == "mapped" else cli, folder, cache) as active:
                    point, proc, status = active
                    if disk:
                        others = background()
                        others.pop(proc.pid, None)
                        observed = clock()
                    with ThreadPoolExecutor(8) as pool:
                        for case in (*CASES, "small"):
                            rows.extend(measure(point, proc, status, data, trial, case, pool))
                    with (point / "seq").open("rb", buffering=0) as f:
                        for offset in (123, SIZE - 7, SIZE, SIZE + 1):
                            f.seek(offset)
                            check(f.read(1234567) == data["seq"][offset:offset + 1234567], offset)
                    if disk:
                        gate["during"] = read_load(others, background(), clock() - observed)
                log = (folder / "mount.log").read_text(encoding="utf8", errors="replace")
                mapped_bytes = None if selective and not profile else 0
                if candidate and profile:
                    for row in rows:
                        if row["case"] != "seq":
                            check(row["mapped_bytes"] == 0, row)
                        elif mode == "select-raw":
                            check(row["mapped_bytes"] == SIZE - MIB, row)
                        mapped_bytes += row["mapped_bytes"]
                    print(mode, "mapped bytes", mapped_bytes, flush=True)
                if mode == "mapped":
                    match = re.search(r"P17 reads (\d+) bytes (\d+)", log)
                    check(match and f"P17 mapped {info[codec]['packs']}" in log, log[-500:])
                    mapped_bytes = int(match[2])
                    check(mapped_bytes >= sum(r["size"] * r["count"] for r in rows), mapped_bytes)
                fsck(cli, db)
                print(json.dumps(dict(trial=trial, mode=mode, profile=profile, load=load, gate=gate,
                      mapped_bytes=mapped_bytes, **info[codec], rows=rows)), file=out, flush=True)
                shutil.rmtree(db)


if __name__ == "__main__":
    check(sys.argv[5:] in ([], ["--selective"]), "expected optional --selective")
    main(*map(lambda p: Path(p).resolve(), sys.argv[1:4]), int(sys.argv[4]), bool(sys.argv[5:]))
