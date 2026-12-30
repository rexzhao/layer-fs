"""P21 Windows probes. Generated v2 stores only, no writes outside a fresh target subdirectory."""
import argparse
from collections import Counter
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager
import csv
import ctypes as c
from ctypes import wintypes as w
import json
import os
from pathlib import Path
import random
import struct
import subprocess
import tempfile
import time

from bench_p11_startup import environment
from bench_p8 import check, free_drive
import bench_p8_paths as nt


def note(kind, **fields):
    row = dict(stage=args.stage, kind=kind, **fields)
    with (work/"results.jsonl").open("a") as out:
        print(json.dumps(row), file=out)
    print(row, flush=True)


def cli(*argv):
    r = subprocess.run([stock, *argv], capture_output=True, env=env, timeout=180)
    check(not r.returncode, (argv, r.stderr[-600:]))
    return r.stdout.decode("utf8")


def verify():
    result = cli("--store", db, "fsck", "--verify-stats", "--verify-packs")
    for name in ("missing_chunks", "corrupt_chunks", "mismatched_refcounts", "orphan_chunks",
                 "pack_accounting_diffs"):
        check(name+"=0" in result, result)
    note("checked", fsck=result.strip())


def send(row, command):
    with open(row["pipe_name"], "r+b", buffering=0) as pipe:
        pipe.write((command+"\n").encode())
        reply = bytearray()
        while not reply.endswith(b"\n"):
            part = pipe.read(65536)
            check(part, reply)
            reply.extend(part)
        check(reply.startswith(b"OK "), reply)
        return reply[3:].decode().strip()


@contextmanager
def mounted(tag, mode="dir", timeout="5000", *, profile=False, control=False, cleanup=False):
    check(not json.loads(cli("mounts")), "isolated registry busy")
    letter = mode in ("disk", "net", "manager")
    point = free_drive() if letter else str(work/"mnt")
    root = Path(point+"\\") if letter else Path(point)
    if not letter:
        check(not os.path.lexists(root), root)
    auto = args.stage == "D" and args.policy == "auto" and tag == "writer"
    opts = [base/("control.exe" if control else "stock.exe"), "--store", db,
            "mount", "main", point, "--meta-mode", "resident", "--info-timeout", timeout,
            "--dedup-interval", "60" if auto else "0", "--dedup-idle", "30", "--no-auto-gc"]
    if mode in ("manager", "manager-dir"):
        opts.append("--mount-manager")
    if mode in ("net", "net-dir"):
        opts.extend(["--unc", "\\dedupfs\\"+work.name+tag])
    if cleanup:
        check(timeout == "5000", timeout)
        opts.append("--post-cleanup-modified-only")
    local = env.copy()
    if profile:
        local["DEDUPFS_PROFILE_IO"] = "1"
        if args.stage == "A":
            local["DEDUPFS_TRACE_IO"] = "1"
    log = work/(tag+".log")
    with log.open("xb") as f:
        proc = subprocess.Popen(opts, env=local, stdout=f, stderr=f)

        def status():
            rows = json.loads(cli("mounts"))
            if rows:
                row, = rows
                check(row["pid"] == proc.pid and Path(row["store"]) == db
                      and row["mount_point"] == point, row)
                return row

        try:
            deadline = time.monotonic()+150
            while True:
                check(proc.poll() is None, log.read_bytes()[-500:] if proc.returncode is not None else tag)
                row = status()
                if row and root.is_dir():
                    break
                check(time.monotonic() < deadline, tag)
                time.sleep(.1)
            check((root/"marker").read_bytes() == marker, tag)
            yield root, row
        finally:
            if proc.poll() is None and status():
                cli("umount", point)
            check(proc.wait(timeout=60) == 0, log.read_bytes()[-600:])
            check(not json.loads(cli("mounts")), "private mount remains")
            if not letter:
                check(not os.path.lexists(root), root)
    if control:
        check(b"P21 CONTROL: reparse off" in log.read_bytes(), "wrong control binary")


def measured(fn):
    before = time.perf_counter_ns()
    fn()
    return round((time.perf_counter_ns()-before)/1e6, 4)


def delta(row, fn):
    def snapshot():
        return json.loads(send(row, "metrics"))[1]["timings"]
    before = snapshot()
    ms = measured(fn)
    time.sleep(.04)
    after = snapshot()
    return dict(ms=ms, events={k: [v[0]-before[k][0], round((v[1]-before[k][1])/1e6, 4)]
                              for k, v in after.items() if v[0] > before[k][0]})


def native(parent, name):
    size = len(name.encode("utf-16-le"))
    text = nt.UnicodeString(size, size+2, name)
    attr = nt.Attributes(c.sizeof(nt.Attributes), parent, c.pointer(text), 0x40, None, None)
    iosb = (c.c_size_t*2)()
    h = w.HANDLE()
    rc = nt.nt_create(c.byref(h), 0x120089, c.byref(attr), iosb, None, 0x80, 7, 1, 0x60, None, 0)
    check(rc == 0, hex(rc & 0xffffffff))
    return h.value


read = nt.kernel.ReadFile
read.argtypes = (w.HANDLE, c.c_void_p, w.DWORD, c.POINTER(w.DWORD), c.c_void_p)
attr = nt.kernel.GetFileAttributesExW
attr.argtypes = (w.LPCWSTR, c.c_int, c.c_void_p)


def files(root, names, api):
    buf, got, info = c.create_string_buffer(4096), w.DWORD(), c.create_string_buffer(36)
    parents = {}
    try:
        for name in names:
            p = root/name
            if api in ("stat", "miss"):
                ok = attr(str(p)+(".absent" if api == "miss" else ""), 0, info)
                if api == "stat":
                    check(ok and int.from_bytes(info.raw[32:36], "little") == 4096, p)
                else:
                    check(not ok and c.get_last_error() == 2, p)
                continue
            if api in ("relative", "root"):
                parent = root if api == "root" else p.parent
                if parent not in parents:
                    parents[parent] = nt.directory(parent)
                h = native(parents[parent], str(p.relative_to(parent)) if api == "root" else p.name)
            elif api == "native":
                h = native(None, "\\??\\"+str(p))
            elif api in ("attributes", "data"):
                h = nt.win(p, 0x80 if api == "attributes" else 1, 3, 0x80)
            else:
                # This diagnostic flag changes link semantics. Only use on known regular files.
                h = nt.win(p, 0x80000000, 3, 0x200000 if api == "no_follow" else 0x80)
            try:
                if api not in ("open", "attributes"):
                    check(read(h, buf, 4096, c.byref(got), None) and got.value == 4096
                          and buf.raw == payload[name], p)
            finally:
                check(nt.close(h), p)
    finally:
        for h in parents.values():
            check(nt.close(h), "parent")


def trace(tag, mode, control):
    with mounted(tag, mode, profile=True, control=control) as (root, row):
        for api in ("open", "read", "native", "relative", "no_follow", "stat", "miss",
                    "attributes", "data", "root"):
            note("probe", mode=mode, control=control, api=api,
                 **delta(row, lambda: files(root, names[:32], api)))
    lines = [s[8:] for s in (work/(tag+".log")).read_text("utf8", errors="replace").splitlines()
             if s.startswith("p8trace ")]
    check(lines and lines[0] == "skipped=0", lines[:1])
    events = [e for e in csv.DictReader(lines[1:]) if int(e["pid"]) == os.getpid() and e["op"] == "open"]
    regular = [e for e in events if e["directory"] == "0"]
    note("trace", mode=mode, control=control, skipped=0, paths=len({e["path_id"] for e in regular}),
         opens=Counter(e["access"]+"/"+e["options"] for e in regular),
         dirs=len(events)-len(regular))


def relative_reads():
    # Include opening and closing all directory handles in every timed batch.
    apis = ["read", "native", "relative", "root"]
    with mounted("timed", args.mode) as (root, _):
        for api in apis:
            files(root, names, api)
        for i in range(args.rounds):
            k = i % len(apis)
            for api in apis[k:]+apis[:k]:
                note("batch", mode=args.mode, api=api, trial=i,
                     ms=measured(lambda: files(root, names, api)))


directory_info = nt.kernel.GetFileInformationByHandleEx
directory_info.argtypes = (w.HANDLE, w.DWORD, c.c_void_p, w.DWORD)


def directory_handle(path):
    return nt.win(path, 1, 3, 0x02000000)  # FILE_LIST_DIRECTORY, BACKUP_SEMANTICS


def list_handle(handle, buf):
    # FILE_FULL_DIR_INFO (Win32), restart each pass, advance until ERROR_NO_MORE_FILES.
    query, rows = 15, []
    while directory_info(handle, query, buf, len(buf)):
        query = 14
        offset = 0
        while True:
            step, size, n = struct.unpack_from("<I36xQ12xI", buf, offset)
            start = offset+68
            check(n % 2 == 0 and start+n <= len(buf), n)
            name = buf[start:start+n].decode("utf-16le")
            if name not in (".", ".."):
                rows.append((name, size))
            if not step:
                break
            check(step >= 68+n and offset+step < len(buf), step)
            offset += step
    check(c.get_last_error() == 18, c.get_last_error())
    return rows


def scan(folder):
    with os.scandir(folder) as it:
        return [(entry.name, entry.stat().st_size) for entry in it]


def visibility(root):
    d = root/layout[16][0]
    a, b = d/"new", d/"moved"
    handle = directory_handle(d)
    buf = c.create_string_buffer(65536)
    try:
        expected = dict(scan(d))
        def check_current():
            got = list_handle(handle, buf)
            check(len(got) == len(expected) and dict(got) == expected, got)
        check_current()
        a.write_bytes(b"xx")
        expected[a.name] = 2
        check_current()
        a.rename(b)
        del expected[a.name]
        expected[b.name] = 2
        check_current()
        b.unlink()
        del expected[b.name]
        check_current()
    finally:
        check(nt.close(handle), "close")


def measure_dirs(root, row, mode):
    def run(series, fn):
        if row:
            note("dir-profile", width=width, op=series, **delta(row, fn))
        else:
            elapsed = measured(fn)
            note("dir", mode=mode, width=width, op=series, trial=i, ms=elapsed)
    for width, rel in layout.items():
        dirs = [root/d for d in rel]
        expected = {f"asset_{k:05}.meta": 4096 for k in range(width)}
        def validate(rows):
            check(len(rows) == width and dict(rows) == expected, width)
        buf = c.create_string_buffer(65536)
        def single():
            for d in dirs:
                validate(scan(d))
        def parallel():
            for rows in pool.map(scan, dirs):
                validate(rows)
        def reopen():
            for d in dirs:
                h = directory_handle(d)
                try:
                    validate(list_handle(h, buf))
                finally:
                    check(nt.close(h), "close")
        def reuse():
            for h in handles:
                validate(list_handle(h, buf))
        with ThreadPoolExecutor(2) as pool:
            single()
            parallel()
            for i in range(1 if row else args.rounds):
                jobs = [("scan", single), ("two", parallel), ("reopen", reopen)]
                for name, fn in jobs[i%3:]+jobs[:i%3]:
                    run(name, fn)
            handles = []
            try:
                i = 0
                run("acquire", lambda: handles.extend(directory_handle(d) for d in dirs))
                run("scan_held", single)
                run("first", reuse)
                for i in range(1 if row else args.rounds):
                    run("repeat", reuse)
            finally:
                run("release", lambda: [check(nt.close(h), "close") for h in handles])
            for i in range(1 if row else args.rounds):
                run("after_close", single)


def folders():
    measure_dirs(src, None, "ntfs")
    for tag in ("timed", "profile"):
        with mounted(tag, args.mode, profile=tag == "profile") as (root, row):
            measure_dirs(root, row if tag == "profile" else None, args.mode)
            visibility(root)
            note("visible", mode=args.mode, tag=tag)


def workloads(root, pool, row=None):
    ds = [root/d for d in layout[16]]
    paths = names[:192]

    def walk(parallel):
        batches = pool.map(scan, ds) if parallel else map(scan, ds)
        check(all(len(b) == 16 and sum(s for _, s in b) == 65536 for b in batches), "scan")

    def concurrent_read():
        list(pool.map(lambda part: files(root, part, "read"), (paths[::2], paths[1::2])))

    def create():
        for i in range(64):
            (root/f"new_{i}").write_bytes(payload[paths[i]])

    result = {}
    jobs = {"scan": lambda: walk(False), "scan2": lambda: walk(True),
            "stat": lambda: files(root, paths, "stat"), "miss": lambda: files(root, paths, "miss"),
            "read": lambda: files(root, paths, "read"), "repeat": lambda: files(root, paths, "read"),
            "read2": concurrent_read, "create": create}
    for key, fn in jobs.items():
        result[key] = delta(row, fn) if row else measured(fn)
    for i in range(64):
        p = root/f"new_{i}"
        check(p.read_bytes() == payload[paths[i]], p)
        p.unlink()
    return result


def matrix():
    elevated = args.mode in ("manager", "manager-dir")
    configs = [("normal", "5000", False)]
    if not elevated:
        configs += [("zero", "0", False), ("cached", "infinite", False), ("cleanup", "5000", True)]
    if args.paired:
        check(not elevated, "paired mode requires non-elevated mounts")
        configs = [configs[0], configs[-1]]
    with ThreadPoolExecutor(2) as pool:
        for trial in range(1 if elevated else args.rounds):
            # Rotate positions. The elevated case uses one registration and multiple warm runs.
            k = trial % len(configs)
            for label, timeout, cleanup in configs[k:]+configs[:k]:
                with mounted(f"{label}{trial}", args.mode, timeout, cleanup=cleanup,
                             profile=elevated) as (root, row):
                    for run in range(args.rounds if elevated else 1):
                        times = workloads(root, pool)
                        note("timed", mode=args.mode, config=label, trial=run if elevated else trial, **times)
                    if elevated:
                        note("counts", mode=args.mode, config=label, samples=workloads(root, pool, row))
                    visibility(root)
                    state = json.loads(send(row, "metrics"))[1]
                    check(state["open_files"] == 0, state["open_files"])
                    with (root/"marker").open("rb") as held:
                        check(held.read(1) == marker[:1], "open")
                        check(json.loads(send(row, "metrics"))[1]["open_files"] > 0, "busy marker")
                    note("liveness", mode=args.mode, config=label, trial=trial)
        if not elevated:
            for label, timeout, cleanup in configs:
                with mounted(label+"-profile", args.mode, timeout, cleanup=cleanup, profile=True) as (root, row):
                    note("counts", mode=args.mode, config=label, samples=workloads(root, pool, row))
        if args.mode == "dir":
            for trial in range(args.rounds):
                note("timed", mode="ntfs", config="native", trial=trial, **workloads(src, pool))


def prepare_writes():
    for name, size in [("patch.bin", 16), ("append.bin", 8), ("rewrite.bin", 8)]:
        payload[name] = rng.randbytes(size << 20)
        (src/name).write_bytes(payload[name])


def state():
    # Short read-only snapshots of the generated DB. Never pin a WAL snapshot across a sweep.
    from contextlib import closing
    import sqlite3
    with closing(sqlite3.connect((db/"meta.v2.sqlite").as_uri()+"?mode=ro", uri=True)) as conn:
        return {bytes(name).decode().lower(): [inode, storage, pinned, size]
                for name, inode, storage, pinned, size in conn.execute(
                    "SELECT d.folded_name,i.inode_id,i.storage_mode,i.pinned_overlay,i.size "
                    "FROM dentries d JOIN inodes i ON i.ws_id=d.ws_id AND i.inode_id=d.child_id "
                    "WHERE i.kind=1 AND (d.parent_id=0 OR d.folded_name=?)", (b"INDEX",))}


def writes():
    import sqlite3
    from contextlib import closing
    local = dict(env, GIT_CONFIG_NOSYSTEM="1", GIT_CONFIG_GLOBAL="NUL", HOME=str(work))
    def git(*argv):
        cmd = ["git", "-c", "core.autocrlf=false", "-c", "index.threads=1",
               "-c", "safe.directory="+root.as_posix(), *argv]
        return subprocess.check_output(cmd, cwd=root, env=local, timeout=30)

    def update_sqlite(name, trial):
        with closing(sqlite3.connect(root/name)) as sql:
            sql.execute("PRAGMA synchronous=FULL")
            sql.execute("UPDATE objects SET n=? WHERE rowid=1", (trial,))
            sql.commit()

    def check_data():
        for name, value in payload.items():
            check((root/name).read_bytes() == value, name)
        for name in ("local.db", "local.cache"):
            with closing(sqlite3.connect((root/name).as_uri()+"?mode=ro", uri=True)) as sql:
                check(sql.execute("PRAGMA integrity_check").fetchone() == ("ok",), name)
                check(sql.execute("SELECT n FROM objects WHERE rowid=1").fetchone() == (args.rounds,), name)
        check(git("show", ":sample.txt") == (root/"sample.txt").read_bytes(), "git index")

    def sweep(idle):
        start = time.perf_counter_ns()
        answer = send(row, f"dedup {idle}")
        note("sweep", policy=args.policy, trial=trial, idle=idle, result=answer,
             ms=round((time.perf_counter_ns()-start)/1e6, 4), after=state())

    with mounted("writer", profile=True) as (root, row):
        git("init", "-q", "--template=")
        for name in ("local.db", "local.cache"):
            with closing(sqlite3.connect(root/name)) as sql:
                sql.execute("CREATE TABLE objects(n INTEGER, data BLOB)")
                if args.pages:
                    sql.executemany("INSERT INTO objects VALUES (0,?)",
                                    ((rng.randbytes(3900),) for _ in range(1024)))
                else:
                    sql.execute("INSERT INTO objects VALUES (0,?)", (rng.randbytes(4 << 20),))
                sql.commit()
        trial = 0
        sweep(0)
        for trial in range(1, args.rounds+1):
            before = state()
            for name in payload:
                p = root/name
                old = payload[name]
                off = len(old)//2
                block = bytes([trial])*4096
                if name == "patch.bin":
                    new = old[:off]+block+old[off+4096:]
                elif name == "append.bin":
                    new = old+block
                else:
                    new = block+old[4096:]

                def change():
                    with p.open("wb" if name == "rewrite.bin" else "r+b", buffering=0) as f:
                        if name != "rewrite.bin":
                            f.seek(off if name == "patch.bin" else len(old))
                        piece = new if name == "rewrite.bin" else block
                        check(f.write(piece) == len(piece), p)
                        os.fsync(f.fileno())
                sample = delta(row, change)
                payload[name] = new
                note("write", policy=args.policy, trial=trial, file=name, before=before[name], **sample)
            for name in ("local.db", "local.cache"):
                sample = delta(row, lambda: update_sqlite(name, trial))
                note("write", policy=args.policy, trial=trial, file=name, before=before[name], **sample)
            (root/"sample.txt").write_bytes(block)
            sample = delta(row, lambda: git("add", "--", "sample.txt"))
            note("write", policy=args.policy, trial=trial, file="index", before=before.get("index"),
                 current=state()["index"], **sample)
            if args.policy == "auto":
                if trial == 1:
                    # Wait for an actual GUI-default sweep without changing mtimes or dirty bits.
                    deadline = time.monotonic()+90
                    while state()["patch.bin"][1] != 0:
                        check(time.monotonic() < deadline, "automatic dedup timed out")
                        time.sleep(1)
                    note("automatic", after=state())
            elif args.policy == "idle":
                sweep(30)
                if trial < args.rounds:
                    time.sleep(31)
                    sweep(30)
            elif args.policy == "eager" or trial == args.rounds:
                sweep(0)
            else:
                sweep(300)
        check_data()
    with mounted("reopen") as (root, _):
        check_data()
    note("verified", policy=args.policy)


if __name__ == "__main__":
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("base", type=Path)
    ap.add_argument("stage", choices=list("ABCD"))
    ap.add_argument("--mode", choices=["dir", "disk", "net", "net-dir", "manager", "manager-dir"], default="dir")
    ap.add_argument("--rounds", type=int, default=4)
    ap.add_argument("--policy", choices=["eager", "defer", "idle", "auto"], default="eager")
    ap.add_argument("--pages", action="store_true", help="SQLite with 1024 small records")
    ap.add_argument("--paired", action="store_true", help="C: alternate default and modified-only Cleanup")
    args = ap.parse_args()
    check(not args.paired or args.stage == "C", "--paired is for stage C")
    check(args.mode not in ("manager", "manager-dir") or args.stage == "C",
          "use stage C for one elevated registration")
    base = args.base.resolve(strict=True)
    stock = base/"stock.exe"
    check(base.parent == Path(__file__).resolve().parents[1]/"target" and base.drive.upper() == "F:"
          and stock.is_file() and args.rounds > 0, base)
    mask, system = c.c_size_t(), c.c_size_t()
    check(nt.kernel.GetProcessAffinityMask(c.c_void_p(-1), c.byref(mask), c.byref(system))
          and mask.value.bit_count() <= 2, "limit parent to two logical processors")
    work = Path(tempfile.mkdtemp(prefix=f"{args.stage}-{args.mode}-", dir=base))
    print(work, flush=True)
    env = environment(work)
    db, src = work/"store", work/"src"
    src.mkdir()
    rng = random.Random(210)
    marker = rng.randbytes(32)
    (src/"marker").write_bytes(marker)
    payload, layout = {}, {}
    widths = {"A": [16], "B": [16, 128, 1024], "C": [16], "D": []}
    for width in widths[args.stage]:
        count = 256 if args.stage == "A" else 2048
        layout[width] = [f"d{width}_{d:03}" for d in range(count//width)]
        for d in layout[width]:
            (src/d).mkdir()
            for i in range(width):
                name = f"{d}/asset_{i:05}.meta"
                payload[name] = rng.randbytes(4096)
                (src/name).write_bytes(payload[name])
    names = list(payload)
    rng.shuffle(names)
    if args.stage == "A":
        # Same four parents and exact file names on both builds.
        names = [f"d16_{i%4:03}/asset_{i//4:05}.meta" for i in range(32)]
    if args.stage == "D":
        check(2 <= args.rounds <= 255 and args.mode == "dir", "D runs on a private local directory")
        note("workload", policy=args.policy, pages=args.pages)
        prepare_writes()
    cli("init", db)
    cli("--store", db, "import", src, "--update", "--threads", "1")
    if args.stage == "A":
        trace("stock", args.mode, False)
        trace("control", args.mode, True)
        relative_reads()
    elif args.stage == "B":
        folders()
    elif args.stage == "C":
        matrix()
    else:
        writes()
    verify()
