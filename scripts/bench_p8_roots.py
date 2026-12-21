"""P8-E5.5-B. Isolate repeated root opens by caller and pathname API on Windows."""
import argparse
from collections import Counter
from contextlib import closing
import csv
import ctypes as c
from ctypes import wintypes as wt
from multiprocessing import Process
import os
from pathlib import Path
import subprocess
import tempfile
from time import perf_counter_ns

from bench_p8 import check, mount, record
from bench_p8_e import disposable, runtime
from bench_p8_paths import Attributes, UnicodeString, close, directory, kernel, nt_create, win

N = 12
MISSING = 0xc0000034  # STATUS_OBJECT_NAME_NOT_FOUND


def query(folder, api, missing):
    # A separate process keeps setup probes and mount monitoring out of this PID.
    attrs = kernel.GetFileAttributesExW
    attrs.argtypes = (wt.LPCWSTR, wt.DWORD, c.c_void_p)
    parent = directory(folder) if api in ("held", "relative") else None
    try:
        if api == "held":
            return
        for i in range(N):
            leaf = f"missing{i}" if missing else f"f{i}"
            path = folder / leaf
            if api == "attrs":
                ok = attrs(str(path), 0, c.create_string_buffer(36))
                check(ok if not missing else not ok and c.get_last_error() == 2, path)
            elif api == "win":
                try:
                    handle = win(path, 0x80, 3, 0x02000000)  # READ_ATTRIBUTES, OPEN_EXISTING
                except FileNotFoundError:
                    check(missing, path)
                else:
                    check(close(handle) and not missing, path)
            else:
                name = leaf if parent else "\\??\\" + str(path)
                size = len(name.encode("utf-16-le"))
                text = UnicodeString(size, size + 2, name)
                obj = Attributes(c.sizeof(Attributes), parent, c.pointer(text), 0x40, None, None)
                iosb = (c.c_size_t * 2)()
                handle = wt.HANDLE()
                # Same desired access, share and options for both native paths.
                status = nt_create(c.byref(handle), 0x100080, c.byref(obj), iosb, None,
                                   0x80, 7, 1, 0x20, None, 0) & 0xffffffff
                if not status:
                    check(close(handle), path)
                check(status == (MISSING if missing else 0), (path, status))
    finally:
        if parent:
            check(close(parent), api)


def native_calls(folder):
    for api in ("held", "attrs", "win", "absolute", "relative"):
        for missing in ([False] if api == "held" else [False, True]):
            with closing(Process(target=query, args=(folder, api, missing))) as child:
                child.start()
                child.join(timeout=30)
                if child.is_alive():
                    child.terminate()
                    child.join()
                check(child.exitcode == 0, (api, missing, child.exitcode))
                yield api + ("-miss" if missing else "-hit"), child.pid


def node_call(folder, case):
    expressions = {
        "startup": "0",
        "stat": "Number(fs.statSync('./f'+i).isFile())",
        "miss": "Number(fs.statSync('./missing'+i,{throwIfNoEntry:false})===undefined)",
        "repeat": "Number(fs.statSync('./missing',{throwIfNoEntry:false})===undefined)",
        "directory": "require('./lib/pkg'+i)",
        "explicit": "require('./lib/pkg'+i+'/index.js')",
    }
    code = ("const fs=require('node:fs'); let result=0; const start=process.hrtime.bigint(); "
            f"for(let i=0;i<{N};i++) result+={expressions[case]}; "
            "console.log(result, Number(process.hrtime.bigint()-start)/1e6)")
    start = perf_counter_ns()
    with subprocess.Popen(["node", "-e", code], cwd=folder, stdout=subprocess.PIPE,
                          stderr=subprocess.PIPE) as proc:
        try:
            stdout, stderr = proc.communicate(timeout=30)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.communicate()
            raise
        wall = (perf_counter_ns() - start) / 1e6
        check(proc.returncode == 0, (case, stderr[:300]))
        checksum, ms = stdout.split()
        expected = {"startup": 0, "directory": sum(range(N)), "explicit": sum(range(N))}
        check(int(checksum) == expected.get(case, N), (case, stdout))
        return proc.pid, float(ms), wall


def summarize(events):
    ordered = sorted(events, key=lambda e: int(e["start_ns"]))
    opens = [e for e in ordered if e["op"] == "open" and e["status"] == "0"]
    roots = [e for e in opens if e["directory"] == "1" and e["inode"] == "0"]
    queries = [e for e in ordered if e["op"] == "security_by_name"]
    misses = [e for e in queries if int(e["status"]) & 0xffffffff == MISSING]
    signatures = Counter((e["access"], e["share"], e["options"]) for e in roots)
    # Adjacency is per caller, never join by the reusable request hint.
    paired = sum(a["op"] == "open" and a["directory"] == "1" and a["inode"] == "0"
                 and (a["access"], a["share"], a["options"]) == ("1048576", "3", "33")
                 and b["op"] == "security_by_name" and b["access"] == "128"
                 and b["options"] == "2097152" for a, b in zip(ordered, ordered[1:]))
    return dict(opens=len(opens), roots=len(roots), queries=len(queries),
                misses=len(misses), distinct_misses=len({e["path_id"] for e in misses}),
                root_signatures=[[*k, v] for k, v in signatures.items()], paired=paired,
                root_us=sum(int(e["ns"]) for e in roots) / 1000)


def probe(out, exe, case, network, run):
    tag = f"{'net' if network else 'disk'}-{case}-{run}"
    with disposable(out) as work:
        source = work / "source"
        folder = source / "app"
        for i in range(N):
            package = folder / "lib" / f"pkg{i}"
            package.mkdir(parents=True)
            (package / "index.js").write_text(f"module.exports={i};", encoding="ascii")
            (folder / f"f{i}").write_bytes(b"ok")
        with mount(work, source, exe, tag, "resident", network=network,
                   results_dir=out) as (root, status, _):
            app = root / "app"
            if case == "timing":
                order = ["directory", "explicit"] if run % 2 else ["explicit", "directory"]
                for name in order + order[::-1]:
                    pid, ms, wall = node_call(app, name)
                    record(out, tag=tag, network=network, run=run, case=name, pid=pid, ms=ms, wall=wall)
                runtime(status, wait_files=True)
                return
            calls = list(native_calls(app)) if case == "native" else [(case, node_call(app, case)[0])]
            check(len({pid for _, pid in calls}) == len(calls), "reused PID")
            check(runtime(status, wait_files=True)["handles"]["stale_releases"] == 0, tag)
        lines = (work / (tag + ".log")).read_bytes().splitlines()
        trace = [line[8:] for line in lines if line.startswith(b"p8trace ")]
        check(trace and trace[0] == b"skipped=0", trace[:1])
        (out / (tag + ".csv")).write_bytes(b"\n".join(trace[1:]) + b"\n")
        events = list(csv.DictReader(line.decode() for line in trace[1:]))
        for name, pid in calls:
            selected = [e for e in events if int(e["pid"]) == pid]
            check(selected, (tag, name, pid))
            record(out, tag=tag, network=network, run=run, case=name, pid=pid, **summarize(selected))
    print(tag, flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("work", type=Path)
    parser.add_argument("exe", type=Path)
    parser.add_argument("--runs", type=int, default=3)
    parser.add_argument("--timing", action="store_true", help="alternate module loads without tracing")
    args = parser.parse_args()
    if args.runs < 1:
        parser.error("--runs must be positive")
    out = Path(tempfile.mkdtemp(dir=args.work.resolve(strict=True), prefix="roots-"))
    print(out, flush=True)
    for key in list(os.environ):
        if key.startswith(("DEDUPFS_", "NODE_")):
            del os.environ[key]
    os.environ["LOCALAPPDATA"] = str(out / "local")
    cases = ("timing",)
    if not args.timing:
        os.environ.update(DEDUPFS_TRACE_IO="1", DEDUPFS_PROFILE_IO="1")
        cases = ("native", "startup", "stat", "miss", "repeat", "directory", "explicit")
    for run in range(args.runs):
        for case in cases:
            for network in ((True, False) if run % 2 else (False, True)):
                probe(out, args.exe.resolve(strict=True), case, network, run)


if __name__ == "__main__":
    main()
