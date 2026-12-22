"""Compare two Windows CLIs on new private stores and ordinary WinFsp directory mounts."""
import argparse
import ctypes
import json
import os
from pathlib import Path
import subprocess
from time import perf_counter

from bench_p11_startup import check, environment


def flush_volume(point):
    # Same root-directory FlushFileBuffers request as cached unmount.
    k = ctypes.WinDLL("kernel32", use_last_error=True)
    create = k.CreateFileW
    create.restype = ctypes.c_void_p
    handle = create(str(point), 2, 7, None, 3, 0x02000000, None)
    if handle == ctypes.c_void_p(-1).value:
        raise ctypes.WinError(ctypes.get_last_error())
    try:
        if not k.FlushFileBuffers(ctypes.c_void_p(handle)):
            raise ctypes.WinError(ctypes.get_last_error())
    finally:
        k.CloseHandle(ctypes.c_void_p(handle))


def sample(exe, work, variant, trial, mode, volume):
    work.mkdir()
    env = environment(work)
    store, point = work / "store", work / "mnt"

    def cli(*args):
        return subprocess.check_output([exe, *args], env=env, timeout=120, encoding="utf8")

    def mount():
        check(not json.loads(cli("mounts")) and not os.path.lexists(point), point)
        cli("--store", store, "mount", "main", point, "--daemon", "--meta-mode", mode,
            "--dedup-interval", "0")

    def unmount():
        rows = json.loads(cli("mounts"))
        if rows:
            row, = rows
            check(Path(row["store"]) == store and Path(row["mount_point"]) == point, row)
            start = perf_counter()
            cli("umount", point)
            elapsed = perf_counter() - start
            check(not json.loads(cli("mounts")) and not os.path.lexists(point), point)
            check((store / "overlay/1/.clean").read_bytes() == b"clean", store)
            return elapsed * 1000

    cli("init", store)
    result = dict(variant=variant, trial=trial, mode=mode, volume=volume)
    small = bytes(range(256)) * 16
    large = small * 80
    try:
        mount()
        (point / "warm").write_bytes(small)
        start = perf_counter()
        for i in range(1024):
            (point / f"s{i}").write_bytes(small)
        result["small_ms"] = (perf_counter() - start) * 1000
        with (point / "sync").open("wb", buffering=0) as out:
            start = perf_counter()
            for _ in range(48):
                check(out.write(small) == len(small), out)
                os.fsync(out.fileno())
            result["fsync_ms"] = (perf_counter() - start) * 1000
        start = perf_counter()
        for i in range(384):
            (point / f"l{i}").write_bytes(large)
        result["loose_ms"] = (perf_counter() - start) * 1000
        with (point / "stream").open("wb", buffering=0) as out:
            start = perf_counter()
            for _ in range(512):
                check(out.write(large) == len(large), out)
            result["stream_ms"] = (perf_counter() - start) * 1000
        if volume:
            start = perf_counter()
            flush_volume(point)
            result["volume_ms"] = (perf_counter() - start) * 1000
        result["umount_ms"] = unmount()
        mount()
        check((point / "sync").read_bytes() == small * 48, "fsync")
        for prefix, count, payload in [("s", 1024, small), ("l", 384, large)]:
            for i in range(count):
                path = point / f"{prefix}{i}"
                check(path.read_bytes() == payload, path)
        with (point / "stream").open("rb") as stream:
            for _ in range(512):
                check(stream.read(len(large)) == large, stream)
            check(not stream.read(1), stream)
    finally:
        unmount()
    return result


if __name__ == "__main__":
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("baseline", type=Path)
    ap.add_argument("candidate", type=Path)
    ap.add_argument("work", type=Path)
    ap.add_argument("--rounds", type=int, default=3)
    ap.add_argument("--mode", choices=["resident", "sqlite"], default="resident")
    args = ap.parse_args()
    root = args.work.resolve()
    root.mkdir()
    with (root / "rows.jsonl").open("x") as log:
        for i in range(1, args.rounds + 1):
            for volume in [True, False]:
                pair = [("base", args.baseline), ("candidate", args.candidate)]
                for name, exe in pair[::1 if (i + int(volume)) % 2 else -1]:
                    dest = root / f"{i}-{name}-{int(volume)}"
                    row = sample(exe.resolve(), dest, name, i, args.mode, volume)
                    print(json.dumps(row), file=log, flush=True)
                    print(row, flush=True)
