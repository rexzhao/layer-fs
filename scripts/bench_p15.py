"""Run only with the matching P15 prototype. New, isolated stores and local mount points."""
import json
import os
from pathlib import Path
import random
import subprocess
import sys
import time

if not __debug__:
    raise RuntimeError("assertions required for byte checks")

exe = Path(sys.argv[1]).resolve(strict=True)
base = Path(sys.argv[2]).resolve()
base.mkdir()
long_pack = "--pack-check" in sys.argv[3:] or "--long" in sys.argv[3:]
pressure_enabled = "--stress" in sys.argv or "--soak" in sys.argv
if pressure_enabled and "--lifecycle" not in sys.argv:
    raise ValueError("--stress requires --lifecycle")
quick = "--quick" in sys.argv[3:] or "--pack-check" in sys.argv[3:]
clock = time.perf_counter


def nested(main, command):
    import threading
    target = main / "snapshots"
    target.mkdir()
    frozen = target / "snapshot"
    probe = Path("sub", "probe")
    source = main / "assets"
    (source / "sub").mkdir()
    h = source / probe
    h.write_bytes(b"A" * 8192)
    with h.open("r+b", buffering=0) as writer:
        command("clone-dir")
        assert h.stat().st_ino != (frozen / probe).stat().st_ino
        writer.seek(4094)
        writer.write(b"abcd")
        assert (frozen / probe).read_bytes() == b"A" * 8192
    with (frozen / probe).open("rb", buffering=0) as reader:
        assert command("retire-dir") == -1
        assert reader.read() == b"A" * 8192

    def retire():
        for _ in range(200):
            if command("retire-dir") >= 0:
                return
            time.sleep(.005)
        raise TimeoutError("open handles")

    retire()
    for _ in range(20):
        command("clone-dir")
        race = threading.Barrier(2, timeout=10)
        release = threading.Event()
        opened = []

        def contender():
            race.wait()
            try:
                with (frozen / probe).open("rb", buffering=0) as f:
                    release.wait(timeout=10)
                    f.seek(4094)
                    opened.append(f.read(4))
            except FileNotFoundError:
                opened.append(None)

        th = threading.Thread(target=contender)
        th.start()
        race.wait()
        try:
            latency = command("retire-dir")
        finally:
            release.set()
            th.join(timeout=15)
        assert not th.is_alive() and opened == ([b"abcd"] if latency < 0 else [None]), opened
        if latency < 0:
            retire()
    command("collect")
    assert not frozen.exists()
    h.unlink()
    (source / "sub").rmdir()


def pressure(main, mode, command, result):
    """Four random streams, unbuffered Python I/O, byte oracle and repeated flushes."""
    from concurrent.futures import ThreadPoolExecutor
    from threading import Barrier
    import statistics

    folder = main / "assets"
    paths = [folder / f"stream{i}" for i in range(4)]
    blocks = 4096
    barrier = Barrier(4, timeout=90)
    phase = []

    def stream(i):
        rng = random.Random(867 + i)
        model = [rng.randbytes(4096) for _ in range(blocks)]
        with paths[i].open("xb", buffering=0) as f:
            for value in model:
                assert f.write(value) == len(value)
            os.fsync(f.fileno())
        barrier.wait()
        with paths[i].open("r+b", buffering=0) as f:
            if i == 0:
                phase.append(clock())
            barrier.wait()
            for n in range(blocks):
                j = (n * 811 + i) % blocks
                f.seek(j * 4096)
                assert f.read(4096) == model[j]
            barrier.wait()
            if i == 0:
                phase.append(clock())
            barrier.wait()
            flush = []
            for n in range(262144 if "--soak" in sys.argv else 16384):
                j = rng.randrange(blocks)
                f.seek(j * 4096)
                if n % 2:
                    assert f.read(4096) == model[j]
                else:
                    model[j] = rng.randbytes(4096)
                    assert f.write(model[j]) == 4096
                if n % 512 == 511:
                    start = clock()
                    os.fsync(f.fileno())
                    flush.append((clock() - start) * 1000)
            barrier.wait()
            if i == 0:
                phase.append(clock())
            barrier.wait()
        with paths[i].open("rb", buffering=0) as f:
            for value in model:
                assert f.read(4096) == value
        return flush

    with ThreadPoolExecutor(max_workers=4) as pool:
        flush = sorted(v for times in pool.map(stream, range(4)) for v in times)
    result.update(sweep_ms=round((phase[1]-phase[0])*1000, 3),
                  mixed_ms=round((phase[2]-phase[1])*1000, 3),
                  fsync_p50=round(statistics.median(flush), 3),
                  fsync_p99=round(flush[(len(flush)*99 - 1)//100], 3))
    if mode != "v2":
        command("clone-dir")
        for path in paths:
            copy = main / "snapshots/snapshot" / path.name
            assert copy.read_bytes() == path.read_bytes()
        assert command("retire-dir") >= 0
    for path in paths:
        path.unlink()
    command("flush")
    if mode != "v2":
        command("collect")


def trial(mode, index):
    run = base / f"{index}-{mode}"
    mount = run / "mnt"
    if os.path.lexists(run):
        raise RuntimeError("expected new scratch directory")
    p = subprocess.Popen([exe, "mount", run, mode], stdout=subprocess.PIPE,
                         stdin=subprocess.PIPE, text=True, creationflags=subprocess.CREATE_NO_WINDOW)

    def command(cmd):
        p.stdin.write(cmd + "\n")
        p.stdin.flush()
        return float(p.stdout.readline())

    def elapsed(start):
        return round((clock() - start) * 1000, 3)

    result = dict(mode=mode, round=index)
    try:
        fixture = json.loads(p.stdout.readline())
        assert fixture["total_files"] == 4096
        line = p.stdout.readline().strip()
        assert line == "ready", line
        assert mount.is_dir(), (mount, os.listdir(mount))
        main = mount / "main"
        # One open Windows handle is kept across the fork, including a partial overlay block.
        keep = main / "Asset.bin"
        with keep.open("w+b", buffering=0) as f:
            f.write(b"base" * 4096)
            if mode != "v2":
                result["open_fork_ms"] = command("fork")
                other = mount / "copy" / "Asset.bin"
                assert other.read_bytes() == b"base" * 4096
                ident = os.fstat(f.fileno()).st_ino
                assert other.stat().st_ino != ident
                if "--lifecycle" in sys.argv:
                    assert command("retire") == -1
                f.seek(4094)
                f.write(b"abcdef")
                assert os.fstat(f.fileno()).st_ino == ident
                with other.open("r+b", buffering=0) as g:
                    g.seek(4094)
                    g.write(b"012345")
                f.seek(4094)
                assert f.read(6) == b"abcdef"
                assert other.read_bytes()[4094:4100] == b"012345"
        packed = (main / "packed.asset" if mode != "v2" else
                  mount / "Dir_00000001" / "资源_0000000000_MixedCase.asset")
        original = packed.read_bytes()
        assert len(original) == 5 * 65536 + 128
        with packed.open("rb", buffering=0) as src:
            start = clock()
            for i in range(30000 if long_pack else (100 if quick else 3000)):
                off = (i * 7123) % (len(original) - 4096)
                src.seek(off)
                assert src.read(4096) == original[off:off + 4096]
            result["pack_read"] = elapsed(start)
        if mode != "v2":
            with packed.open("r+b", buffering=0) as src:
                src.seek(65534)
                src.write(b"PRIV")
                src.truncate(65540)
                src.truncate(len(original))
            assert packed.read_bytes() == original[:65534] + b"PRIV" + original[65538:65540] + bytes(len(original)-65540)
            assert (mount / "copy/packed.asset").read_bytes() == original
        keep.rename(main / "Renamed.bin")
        if mode != "v2":
            assert (main / "Renamed.bin").stat().st_ino == ident
        (main / "Renamed.bin").unlink()
        work = main / "assets"
        work.mkdir()
        big = main / "random.bin"
        data = bytes(range(256)) * 16
        rng = random.Random(159)
        blocks = 128 if quick else 2048
        offsets = [rng.randrange(blocks) * 4096 for _ in range(100 if quick else 5000)]
        with big.open("w+b", buffering=0) as f:
            for _ in range(blocks):
                assert f.write(data) == 4096
            os.fsync(f.fileno())
            start = clock()
            for pos in offsets:
                f.seek(pos)
                assert f.read(4096) == data
            result["read"] = elapsed(start)
            expected = {}
            writes = [rng.randbytes(4096) for _ in offsets]
            start = clock()
            for pos, block in zip(offsets, writes):
                f.seek(pos)
                assert f.write(block) == 4096
                expected[pos] = block
            os.fsync(f.fileno())
            result["write_sync"] = elapsed(start)
            for pos in range(0, 4096*blocks, 4096):
                f.seek(pos)
                assert f.read(4096) == expected.get(pos, data)
        names = [work / f"资源_{i:05d}.prefab.meta" for i in range(32 if quick else 1500)]
        start = clock()
        for name in names:
            with name.open("xb", buffering=0) as f:
                assert f.write(data[:1024]) == 1024
        command("flush")
        result["small_sync"] = elapsed(start)
        start = clock()
        for _ in range(2 if quick else 20):
            with os.scandir(work) as it:
                assert sum(e.stat().st_size for e in it) == len(names)*1024
        result["enumerate"] = elapsed(start)
        start = clock()
        for name in names:
            assert name.read_bytes() == data[:1024]
        result["open_read"] = elapsed(start)
        start = clock()
        for name in names:
            name.unlink()
        command("flush")
        result["delete_sync"] = elapsed(start)
        assert not os.listdir(work)
        if mode != "v2" and "--lifecycle" in sys.argv:
            nested(main, command)
            old = (mount / "copy/packed.asset").stat().st_ino
            for attempt in range(100):
                latency = command("retire")
                if latency >= 0:
                    break
                time.sleep(.01)
            assert latency >= 0 and not (mount / "copy").exists()
            result["retire_ms"] = latency
            command("fork")
            command("collect")
            new = mount / "copy/packed.asset"
            assert new.stat().st_ino != old and new.read_bytes() == packed.read_bytes()
        if pressure_enabled:
            pressure(main, mode, command, result)
    finally:
        out, _ = p.communicate("quit\n", timeout=60)
        if p.returncode or "verified" not in out or os.path.lexists(mount):
            raise RuntimeError((out, p.returncode, mount))
    print(json.dumps(result), flush=True)


orders = [["8", "v2", "4"], ["4", "8", "v2"], ["v2", "4", "8"]]
for i, order in enumerate(orders + [list(reversed(a)) for a in orders]):
    for kind in order:
        trial(kind, i)
    if quick and not long_pack:
        break
