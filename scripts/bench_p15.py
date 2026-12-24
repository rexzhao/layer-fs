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
quick = "--quick" in sys.argv[3:] or "--pack-check" in sys.argv[3:]
clock = time.perf_counter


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
