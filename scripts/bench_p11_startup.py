"""Windows P11-A startup benchmark. Requires psutil and the Release CLI + p3_probe.

Only mounts newly created disposable copies. Never flushes the system file cache.
"""
import argparse
from concurrent.futures import ThreadPoolExecutor
import ctypes
import json
import os
from pathlib import Path
import shutil
import subprocess
import time

import psutil

DB = "meta.v2.sqlite"
SIZES = (100_000, 1_520_000, 7_600_000)


def check(value, detail):
    if not value:
        raise RuntimeError(detail)


def copy_uncached(source, target):
    # COPY_FILE_FAIL_IF_EXISTS | COPY_FILE_NO_BUFFERING. A fresh destination
    # approximates cold metadata without evicting other processes' pages.
    copy = ctypes.WinDLL("kernel32", use_last_error=True).CopyFileExW
    copy.argtypes = [ctypes.c_wchar_p, ctypes.c_wchar_p, ctypes.c_void_p,
                     ctypes.c_void_p, ctypes.c_void_p, ctypes.c_uint32]
    if not copy(str(source), str(target), None, None, None, 0x1001):
        raise ctypes.WinError(ctypes.get_last_error())


def clone(source, target):
    wal = source / (DB + "-wal")
    check(not wal.exists() or not wal.stat().st_size, "template has pending WAL")
    target.mkdir()
    shutil.copyfile(source / "store.json", target / "store.json")
    shutil.copytree(source / "packs", target / "packs", copy_function=copy_uncached)
    shutil.copytree(source / "overlay", target / "overlay")
    copy_uncached(source / DB, target / DB)


def environment(work):
    env = {k: v for k, v in os.environ.items() if not k.startswith(("DEDUPFS_", "WINFSP_"))}
    for name in ("local", "roam", "tmp"):
        (work / name).mkdir(exist_ok=True)
    env.update(LOCALAPPDATA=str(work / "local"), APPDATA=str(work / "roam"),
               TEMP=str(work / "tmp"), TMP=str(work / "tmp"), DEDUPFS_PROFILE_STARTUP="1")
    return env


def access(point, files):
    # Validate the deterministic P3 fixture, including one real Pack read.
    i = min(102546, files // 2) + 1
    target = point / "Dir_00000002" / f"GameObject_{i:010}.prefab.meta"
    start = time.perf_counter_ns()
    names = os.listdir(point)
    listed = time.perf_counter_ns()
    content = target.read_bytes()
    end = time.perf_counter_ns()
    check(len(names) == 65 and "Dir_00000002" in names, names[:3])
    chunk_id = 129 + i % (files * 324 // 1000)
    check(content == chunk_id.to_bytes(8, "little") + bytes(120), target)
    return (listed - start) / 1e6, (end - listed) / 1e6


def batch(cli, stores, files, mode, parallel, phase, trial):
    def launch(store):
        point = store.parent / "mnt"
        env = environment(store.parent)
        check(not os.path.lexists(point), point)
        check(not list((store.parent / "local/dedupfs/mounts").glob("*.json")), store)
        start = time.perf_counter_ns()
        subprocess.run([cli, "--store", store, "mount", "main", point, "--daemon",
                        "--meta-mode", mode, "--dedup-interval", "0"],
                       env=env, check=True, stdout=subprocess.PIPE)
        mounted = time.perf_counter_ns()
        first_dir, first_read = access(point, files)
        accessed = time.perf_counter_ns()
        return dict(launch_ms=(mounted - start) / 1e6, first_dir_ms=first_dir,
                    first_read_ms=first_read, usable_ms=(accessed - origin) / 1e6)

    def command(store, *args):
        return subprocess.check_output([cli, *args], env=environment(store.parent),
                                       timeout=75, encoding="utf8")

    case = "single" if len(stores) == 1 else ("parallel" if parallel else "serial")
    rows = []
    try:
        with ThreadPoolExecutor(max_workers=len(stores) if parallel else 1) as pool:
            origin = time.perf_counter_ns()
            rows = list(pool.map(launch, stores))
        for store, row in zip(stores, rows):
            mount, = json.loads(command(store, "mounts"))
            check(mount["responsive"] and mount["meta_mode"] == mode, mount)
            check(Path(mount["store"]) == store and Path(mount["mount_point"]) == store.parent / "mnt", mount)
            log = Path(mount["log_path"]).read_text(encoding="utf8", errors="replace")
            profile, = [json.loads(line[10:]) for line in log.splitlines() if line.startswith("[startup] ")]
            check(abs(sum(profile[k] for k in ("open_ms", "register_ms", "backend_ms",
                  "prepare_ms", "winfsp_ms", "workers_ms")) - profile["ready_ms"]) < .001, profile)
            backend = profile.pop("backend")
            check(backend["reconciled"] == (phase == "initial"), backend)
            index = mount["resident"]
            load = sum(backend[k] for k in ("chunk_ms", "inode_ms", "directory_ms"))
            if mode == "resident":
                check(abs(load - index["load_ms"]) <= .501, index)
                check(index["chunks"] == 128 + files * 324 // 1000, index)
                check(index["inodes"] == 2 + files + (files - min(files // 2, 102546) + 47) // 48, index)
            else:
                check(index is None and load == 0, profile)
            proc = psutil.Process(mount["pid"])
            memory = proc.memory_info()
            cpu = proc.cpu_times()
            row.update(profile, **backend, files=files, mode=mode, phase=phase, trial=trial,
                       case=case, index_ms=load, index_bytes=index["index_bytes"] if index else 0,
                       page_faults=memory.num_page_faults, read_bytes=proc.io_counters().read_bytes,
                       private=memory.private, peak_private=memory.peak_pagefile,
                       peak_ws=memory.peak_wset, cpu_ms=(cpu.user + cpu.system) * 1000,
                       db_bytes=(store / DB).stat().st_size)
        elapsed = max(r["usable_ms"] for r in rows)
        print(files, mode, case, phase, trial, round(elapsed, 1), flush=True)
        return rows
    finally:
        for store in stores:
            point = store.parent / "mnt"
            for mount in json.loads(command(store, "mounts")):
                check(Path(mount["store"]) == store and Path(mount["mount_point"]) == point, mount)
                command(store, "umount", point)
            check(not os.path.lexists(point) and not json.loads(command(store, "mounts")), point)


def measure(cli, fixtures, output, sizes=SIZES, rounds=3):
    output.mkdir()
    with (output / "samples.jsonl").open("x", encoding="utf8") as stream:
        def run(stores, files, mode, parallel, phase, trial):
            for row in batch(cli, stores, files, mode, parallel, phase, trial):
                print(json.dumps(row), file=stream, flush=True)

        for n in sizes:
            template = output / f"template-{n}" / "store"
            template.parent.mkdir()
            clone(fixtures / f"n{n}", template)
            run([template], n, "resident", False, "initial", 0)
            for trial in range(1, rounds + 1):
                plans = [("sqlite", 1, False), ("resident", 1, False)]
                if n == 1_520_000:
                    plans += [("resident", 3, False), ("resident", 3, True)]
                for mode, count, parallel in plans[::1 if trial % 2 else -1]:
                    stores = []
                    for i in range(count):
                        folder = output / f"{n}-{mode}-{count}-{int(parallel)}-{trial}-{i}"
                        folder.mkdir()
                        clone(template, folder / "store")
                        stores.append(folder / "store")
                    for phase in ("fresh", "repeat"):
                        run(stores, n, mode, parallel, phase, trial)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("release", type=Path, help="directory containing dedupfs.exe and examples/")
    parser.add_argument("work", type=Path, help="new, empty scratch path on local NTFS")
    args = parser.parse_args()
    base = args.work.resolve()
    base.mkdir()
    env = environment(base)
    fixtures = base / "fixtures"
    fixtures.mkdir()
    for n in SIZES:
        subprocess.run([args.release / "examples/p3_probe.exe", "generate", fixtures / f"n{n}",
                        str(n)], env=env, check=True)
    measure(args.release / "dedupfs.exe", fixtures, base / "runs")
