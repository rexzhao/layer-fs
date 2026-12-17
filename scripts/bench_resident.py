"""Sample Release p3_probe on generated v2 fixtures. Requires Python 3.11+ and psutil (Windows)."""
import hashlib
import json
from pathlib import Path
import subprocess
import sys
import time

import psutil


def run(exe, *args):
    peak_private = peak_rss = 0
    with subprocess.Popen([exe, *args], stdout=subprocess.PIPE, text=True) as child:
        process = psutil.Process(child.pid)
        while child.poll() is None:
            try:
                stats = process.memory_info()
            except psutil.NoSuchProcess:
                break
            peak_private = max(peak_private, stats.private)
            peak_rss = max(peak_rss, stats.peak_wset)
            time.sleep(0.01)
        output, _ = child.communicate()
        if child.returncode:
            raise RuntimeError(f"failed {args} ({child.returncode})")
    return [json.loads(line) for line in output.splitlines()], peak_private, peak_rss


def checksum(path):
    with (path / "meta.v2.sqlite").open("rb") as f:
        return hashlib.file_digest(f, "sha256").hexdigest()


def measure(exe, root, files):
    path = root / f"n{files}"
    original = checksum(path)
    report, *_ = run(exe, "verify", path, "main")
    counts = report[-1]
    if counts["verified_inodes"] != 2 + (files - min(files // 2, 102546) + 47) // 48 + files:
        raise ValueError("incorrect fixture size")
    results = []
    for i in range(5):
        actions = [("sql", path), ("index", path, "main")]
        data = {}
        for args in actions[::1 if i % 2 == 0 else -1]:
            records, private, rss = run(exe, *args)
            if args[0] == "index":
                data.update(records.pop(0), max_private=private, peak_working_set=rss)
            data[args[0] + "_rounds"] = records
        for sql, mem in zip(data["sql_rounds"], data["index_rounds"], strict=True):
            for key in ("hits", "sum", "entries", "digest"):
                if sql[key] != mem[key]:
                    raise ValueError(f"mismatch on {key}")
        results.append(data)
    if original != checksum(path):
        raise ValueError("metadata changed")
    print(json.dumps({"files": files, "sha256": original, **counts, "results": results}), flush=True)


if __name__ == "__main__":
    if len(sys.argv) < 4:
        sys.exit("bench_resident.py PROBE_EXE FIXTURE_DIR FILE_COUNT ...")
    for size in sys.argv[3:]:
        measure(Path(sys.argv[1]), Path(sys.argv[2]), int(size))
