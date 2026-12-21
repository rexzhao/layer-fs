"""P8-E5.4. Trace Git, Node.js and ripgrep on a generated project, Windows only."""
import argparse
from collections import Counter
import csv
from itertools import product
import os
from pathlib import Path
import stat
import subprocess
import tempfile
from time import perf_counter_ns as clock

from bench_p8 import check, mount, record, run
from bench_p8_e import disposable, runtime

PACKAGES = 12


def project(source, git):
    source.mkdir()
    run(git, "init", "-q", "--template=", source)
    for i in range(PACKAGES):
        folder = source / "lib" / f"pkg{i}"
        folder.mkdir(parents=True)
        (folder / "index.js").write_text(f"module.exports = {i};\n", encoding="ascii")
    run(git, "-C", source, "add", "-f", "lib")
    (source / "extra.txt").write_text("untracked\n", encoding="ascii")


def invoke(app, command, root):
    start = clock()
    with subprocess.Popen(command, cwd=root, stdout=subprocess.PIPE, stderr=subprocess.PIPE) as proc:
        try:
            stdout, stderr = proc.communicate(timeout=60)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.communicate()
            raise
    elapsed = (clock() - start) / 1e6
    check(proc.returncode == 0, (app, stderr[-400:]))
    lines = stdout.decode().replace("\\", "/").splitlines()
    files = [f"lib/pkg{i}/index.js" for i in range(PACKAGES)]
    if app == "git":
        expected = ["A  " + f for f in files] + ["?? extra.txt"]
    elif app == "rg":
        expected = files
    else:
        expected = [str(sum(range(PACKAGES)))]
    check(sorted(lines) == sorted(expected), (app, lines, stderr[-400:]))
    return proc.pid, elapsed


def summary(events):
    opens = [e for e in events if e["op"] == "open" and e["status"] == "0"]
    dirs = [e for e in opens if e["directory"] == "1"]
    queries = [e for e in events if e["op"] == "security_by_name"]
    misses = [e for e in queries if int(e["status"]) & 0xffffffff == 0xc0000034]
    check(queries and all(int(e["path_id"]) for e in opens + queries), "missing path trace")
    result = {}
    for name, group in (("open", opens), ("directory", dirs), ("query", queries), ("miss", misses)):
        counts = Counter(e["path_id"] for e in group)
        result[name] = dict(total=len(group), distinct=len(counts),
                            repeat=len(group) - len(counts), most=max(counts.values(), default=0),
                            us=sum(int(e["ns"]) for e in group) / 1000)
    return result


def probe(out, exe, git, app, command, network, timeout, index):
    tag = f"{int(network)}-{timeout}-{app}-{index}"
    with disposable(out) as work:
        source = work / "source"
        source.mkdir()
        project(source / "app", git)
        pids = {}
        with mount(work, source, exe, tag, "resident", network=network, timeout=timeout,
                   results_dir=out) as (root, status, _):
            for turn in range(2):
                pid, ms = invoke(app, command, root / "app")
                check(pid not in pids, "reused PID")
                pids[pid] = (turn, ms)
            check(runtime(status, wait_files=True)["handles"]["stale_releases"] == 0, tag)
        # Git marks loose objects read-only. Allow disposal of the generated source on Windows.
        for obj in (source / "app/.git/objects").glob("??/*"):
            obj.chmod(stat.S_IWRITE)
        log = (work / (tag + ".log")).read_bytes().splitlines()
        trace = [line[8:] for line in log if line.startswith(b"p8trace ")]
        check(trace and trace[0] == b"skipped=0", trace[:1])
        (out / (tag + ".csv")).write_bytes(b"\n".join(trace[1:]) + b"\n")
        events = list(csv.DictReader(line.decode() for line in trace[1:]))
        for pid, (turn, ms) in pids.items():
            selected = [e for e in events if int(e["pid"]) == pid]
            record(out, tag=tag, pid=pid, app=app, turn=turn, ms=ms, **summary(selected))
    print(tag, flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("work", type=Path)
    parser.add_argument("exe", type=Path)
    parser.add_argument("--runs", type=int, default=3)
    args = parser.parse_args()
    if args.runs < 1:
        parser.error("--runs must be positive")
    out = Path(tempfile.mkdtemp(dir=args.work.resolve(strict=True), prefix="apps-"))
    print(out, flush=True)
    for key in list(os.environ):
        if key.startswith(("GIT_", "NODE_", "DEDUPFS_")):
            del os.environ[key]
    os.environ.update(LOCALAPPDATA=str(out / "local"), GIT_CONFIG_NOSYSTEM="1",
                      GIT_CONFIG_GLOBAL=os.devnull, GIT_OPTIONAL_LOCKS="0",
                      DEDUPFS_PROFILE_IO="1", DEDUPFS_TRACE_IO="1")
    # Avoid the Git for Windows launcher so that Popen.pid is the actual Git process.
    git = Path(run("git", "--exec-path")) / "git.exe"
    commands = {
        "git": [git, "status", "--porcelain=v1", "-uall"],
        "node": ["node", "-e", f"let sum=0; for(let i=0;i<{PACKAGES};i++) "
                 "sum+=require('./lib/pkg'+i); console.log(sum)"],
        "rg": ["rg", "--no-config", "--no-ignore", "-j1", "-l", "-F", "module.exports", "lib"],
    }
    for i in range(args.runs):
        for network, timeout, app in product((False, True), (5000, "infinite"), commands):
            probe(out, args.exe.resolve(strict=True), git, app, commands[app], network, timeout, i)


if __name__ == "__main__":
    main()
