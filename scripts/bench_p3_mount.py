"""P3 read-only WinFsp benchmark. Only explicitly marked, disposable stores."""
import concurrent.futures as futures
import contextlib
import hashlib
import json
import os
from pathlib import Path
import statistics
import subprocess
import sys
import threading
import time

import psutil

base = Path(sys.argv[1]).resolve()
probe = base / "F.exe"
kind = sys.argv[2]
reverse = "--reverse" in sys.argv[3:]
point = sys.argv[3] if len(sys.argv) > 3 and sys.argv[3] != "--reverse" else str(base / "runs" / "mnt")
root = Path(point + "/")
fixture = base / "fixtures" / {"points": "large", "zstd": "physical"}.get(kind, kind)
expected = {}


def prepare():
    """Populate a new scratch area only. Needs about 47 GiB on an NTFS volume."""
    import random

    cli = base / "build/release/dedupfs.exe"
    stores = base / "fixtures"
    env = dict(os.environ, LOCALAPPDATA=str(base / "tmp/appdata"),
               TEMP=str(base / "tmp"), TMP=str(base / "tmp"))
    for path in (stores, base / "runs", base / "input", base / "zinput"):
        path.mkdir()
    (base / "tmp").mkdir(exist_ok=True)

    def run(*args):
        subprocess.run(args, check=True, env=env)

    for name, count in [("large", 1520000), ("xl", 7600000)]:
        run(probe, "generate", stores / name, str(count))
    for width in (32, 1024, 102546, 500000):
        run(probe, "dirs", stores / f"wide{width}", str(width))

    rng = random.Random(239)
    for i in range(1024):
        folder = base / "input" / f"d{i:04}"
        folder.mkdir()
        for n in (4096, 16384, 65536, 262144, 20971520):
            (folder / str(n)).write_bytes(rng.randbytes(n))
        (folder / "compressed").write_bytes(rng.randbytes(16384) * 8)
    (base / "input/wc.db").write_bytes(b"overlay" * 1000)
    (base / "input/big").write_bytes(rng.randbytes(64 * 1024 * 1024))
    # A random prefix triggers the high-entropy bypass, so include compressible prefixes too.
    for n in range(256):
        (base / "zinput" / f"z{n}").write_bytes((b"asset material " + n.to_bytes(4, "little")) * 18000)
    store = stores / "physical"
    run(cli, "init", store, "--codec", "zstd1")
    run(cli, "--store", store, "import", base / "input", "--name", "main", "--threads", "6")
    run(cli, "--store", store, "import", base / "zinput", "--name", "main", "--to", "zs", "--threads", "3")
    run(cli, "--store", store, "fsck", "--verify-stats", "--verify-packs")
    for name in ("large", "xl", "physical", "wide500000"):
        (stores / name / ".p3-fixture").write_bytes(b"disposable-v2")


@contextlib.contextmanager
def mounted(mode, record):
    if root.exists() or (fixture / ".p3-fixture").read_bytes() != b"disposable-v2":
        raise ValueError("expected absent mount and disposable fixture")
    p = subprocess.Popen([probe, "mount", fixture, point, "--meta-mode", mode],
                         stdout=subprocess.PIPE, stdin=subprocess.PIPE,
                         creationflags=subprocess.CREATE_NO_WINDOW)
    ps = psutil.Process(p.pid)
    done = threading.Event()
    peak = [0, 0]

    def sample():
        while not done.wait(.025):
            try:
                m = ps.memory_info()
                peak[0] = max(peak[0], m.private)
                peak[1] = max(peak[1], m.peak_wset)
            except psutil.NoSuchProcess:
                break

    watcher = threading.Thread(target=sample)
    watcher.start()
    try:
        record.update(json.loads(p.stdout.readline()))
        assert record['ready'] and root.is_dir()
        yield
        cpu = ps.cpu_times()
        record.update(cpu=cpu.user + cpu.system, private=ps.memory_info().private)
    finally:
        done.set()
        watcher.join()
        out = p.communicate(b"stop\n", timeout=60)[0]
        assert p.returncode == 0 and not root.exists(), (p.returncode, out)
        record.update(json.loads(out), peak_private=peak[0], peak_ws=peak[1])


def walk(path, workers, n):
    out = json.loads(subprocess.check_output(
        [probe, "walk", path, str(workers)], timeout=360, creationflags=subprocess.CREATE_NO_WINDOW))
    ms = out.pop("ms")
    assert out["entries"] == n, out
    key = (str(path), workers)
    assert out == expected.setdefault(key, out), out
    return ms


def batch(tasks, workers, fn):
    def measured(task):
        t = time.perf_counter_ns()
        value = fn(task)
        return value, (time.perf_counter_ns() - t) / 1e6

    with futures.ThreadPoolExecutor(workers) as pool:
        t = time.perf_counter_ns()
        rows = list(pool.map(measured, tasks))
        ms = (time.perf_counter_ns() - t) / 1e6
    values, times = zip(*rows)
    pct = statistics.quantiles(times, n=100)
    return values, dict(ms=ms, p95=pct[94], p99=pct[98])


def tree(record):
    wide = root / "Dir_00000001"
    n = {"large": 1549532, "xl": 7756198, "wide500000": 1010418}[kind]
    width = 500000 if kind == "wide500000" else 102546
    record["wide"] = [walk(wide, 1, width) for _ in range(3)]
    paths = [wide / (f"资源_{i:010}_MixedCase.asset" if i % 19 == 0 else
                     f"GameObject_{i:010}.prefab.meta") for i in range(0, 100000, 50)]
    sizes, record["stat"] = batch(paths, 8, lambda p: p.stat().st_size)
    assert sizes == tuple(128 + (0 if i % 16 else (5+i//16 % 2)*65536)
                          for i in range(0, 100000, 50))
    for workers in ([1, 8] if kind == "large" else [8]):
        record[f"walk{workers}"] = walk(root, workers, n)


def points(record):
    def file(i):
        name = (f"资源_{i:010}_MixedCase.asset" if i % 19 == 0
                else f"GameObject_{i:010}.prefab.meta")
        path = Path(name)
        n = 2 + (i - 102546) // 48
        while n:
            path = Path(f"Dir_{n:08}") / path
            n = 0 if n <= 65 else 2 + (n - 66) // 64
        return root / path

    def opened(p):
        with p.open("rb", buffering=0):
            return True

    for j, workers in enumerate((1, 8)):
        for op in ("stat", "open"):
            start = (2 * j + int(op == "open")) * 2000
            ids = [102546 + i * 7151 % 1417454 for i in range(start, start + 2000)]
            paths = [file(i) for i in ids]
            fn = opened if op == "open" else lambda p: p.stat().st_size
            for phase in ("first", "again"):
                values, record[f"{op}{workers}_{phase}"] = batch(paths, workers, fn)
                if op == "stat":
                    assert values == tuple(128 + (0 if i % 16 else (5+i//16 % 2)*65536)
                                           for i in ids)
                else:
                    assert all(values)


def physical(record):
    """Data and marker checks are outside the timed sections."""
    original = base / "input"
    pinned = root / "wc.db"
    assert pinned.read_bytes() == (original / "wc.db").read_bytes()
    for action in (lambda: (root / "forbidden").write_bytes(b"TEST"),
                   lambda: pinned.open("r+b", buffering=0).write(b"TEST"),
                   lambda: pinned.rename(root / "forbidden"),
                   lambda: (root / "forbidden").mkdir(), pinned.unlink):
        try:
            action()
        except OSError as e:
            if e.winerror not in (5, 19) and e.errno not in (13, 30):
                raise
        else:
            raise AssertionError("write accepted")
    assert pinned.read_bytes() == (original / "wc.db").read_bytes()

    def read(task, source=root):
        path, offset, size = task
        if source == original and path.startswith("zs/"):
            path = path[3:]
            source = base / "zinput"
        with (source / path).open("rb", buffering=0) as f:
            f.seek(offset)
            return f.read(size)

    def check_batch(key, tasks, workers):
        data, record[key] = batch(tasks, workers, read)
        for task, actual in zip(tasks, data):
            assert len(actual) == task[2] and actual == read(task, original), task

    if kind == "zstd":
        tasks = [(f"zs/z{i}", 98765, 65536) for i in range(256)]
        check_batch("first", tasks, 8)
        for n in range(3):
            check_batch(f"warm{n}", tasks, 8)
        return

    for j, workers in enumerate((1, 4, 8, 16)):
        ids = [(k * 313 + 37) % 1024 for k in range(j * 256, j * 256 + 256)]
        check_batch(f"small{workers}", [(f"d{i:04}/{n}", 0, n)
                                        for i in ids for n in (4096, 16384, 65536)], workers)
        check_batch(f"random{workers}", [(f"d{i:04}/20971520", i * 79043 % 20000000, 65536)
                                         for i in ids], workers)
    check_batch("zstd", [(f"zs/z{i}", 98765, 65536) for i in range(256)], 8)
    t = time.perf_counter_ns()
    content = (root / "big").read_bytes()
    record["seq_ms"] = (time.perf_counter_ns() - t) / 1e6
    assert content == (original / "big").read_bytes()
    record["blake2"] = hashlib.blake2b(content).hexdigest()


if __name__ == "__main__":
    if kind == "prepare":
        prepare()
        sys.exit(0)
    if kind not in {"large", "xl", "points", "physical", "zstd", "wide500000"}:
        raise SystemExit("use prepare, large, xl, points, physical, zstd or wide500000")
    for i in range(5):
        for mode in (["sqlite", "resident"] if i % 2 == int(reverse) else ["resident", "sqlite"]):
            row = dict(kind=kind, mode=mode, round=i + 5 * int(reverse), net=point.endswith(":"))
            with mounted(mode, row):
                {"physical": physical, "zstd": physical, "points": points}.get(kind, tree)(row)
            print(json.dumps(row), flush=True)
