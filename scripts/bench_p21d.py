"""Run local applications in a generated P21-D store and attribute Pack to Overlay copies."""
import argparse
from contextlib import closing
import ctypes as c
import os
from pathlib import Path
import re
import sqlite3
import subprocess
import tempfile
import time

import bench_p21 as lab
from bench_p8 import check


def state():
    with closing(sqlite3.connect((lab.db/"meta.v2.sqlite").as_uri()+"?mode=ro", uri=True)) as db:
        items = db.execute(
            "SELECT i.inode_id,d.folded_name,i.size,i.storage_mode,i.pinned_overlay "
            "FROM dentries d JOIN inodes i ON i.ws_id=d.ws_id AND i.inode_id=d.child_id WHERE i.kind=1")
        return {n: [bytes(name).decode().lower(), size, storage, pinned]
                for n, name, size, storage, pinned in items}


def sweep(row, trial):
    before = state()
    start = time.perf_counter()
    response = lab.send(row, "dedup 0")
    ms = (time.perf_counter()-start)*1000
    after = state()
    moved = {i: f for i, f in before.items() if f[2] == 1 and after.get(i, f)[2] == 0}
    check(len(moved) == int(re.search(r"deduped_files=(\d+)", response)[1]), response)
    check(all(not f[3] for f in moved.values()), "pinned file migrated")
    recent.update(dict.fromkeys(moved, time.monotonic()))
    # Resident writes may not have flushed their final length to SQLite until the sweep.
    lab.note("sweep", trial=trial, files=len(moved), logical=sum(after[i][1] for i in moved),
             ms=round(ms, 3))


def sample(name, fn):
    before = state()
    start = time.perf_counter()
    details = fn()
    ms = (time.perf_counter()-start)*1000
    after = state()
    copies = []
    with (lab.work/"writer.log").open("rb") as f:
        f.seek(sample.offset)
        for line in f:
            if line.startswith(b"p21d "):
                i, size, ns = map(int, line.split()[1:])
                check(i in before and before[i][2:] == [0, 0] and size <= before[i][1], (name, i))
                copies.append([i, before[i][0], size, ns, time.monotonic()-recent.get(i, -1e9) <= 300])
        sample.offset = f.tell()
    pinned = {f[0]: f[1] for f in after.values() if f[0] in ("artifactdb", "sourceassetdb", "wc.db")}
    check(all(f[2:] == [1, 1] for f in after.values() if f[0] in pinned), pinned)
    lab.note("client", name=name, ms=round(ms, 3), copies=copies, pinned=pinned,
             removed=len(before.keys()-after.keys()), new=len(after.keys()-before.keys()),
             flips=sum(f[2] == 0 and after[i][2] == 1 for i, f in before.items() if i in after),
             details=details)
    return copies


def run(cwd, *cmd):
    return subprocess.check_output(cmd, cwd=cwd, env=lab.env, timeout=90, stdin=subprocess.DEVNULL)


def edit(folder, version, count):
    for i in range(count):
        (folder/f"item{i}.txt").write_bytes(f"revision {version} item {i}\n".encode()*200)


def vcs(root, row):
    repo, author, wc = lab.work/"repo", lab.work/"author", root/"working"
    run(lab.work, "svnadmin", "create", repo)
    def svn(*argv):
        return run(lab.work, "svn", "--non-interactive", "--config-dir", lab.work/"svnconfig", *argv)
    svn("checkout", "-q", repo.as_uri(), author)
    edit(author, 0, 256)
    svn("add", "-q", "--force", author)
    svn("commit", "-q", "-m", "initial", author)
    svn("checkout", "-q", repo.as_uri(), wc)
    tree = root/"git"
    tree.mkdir()
    def git(*args):
        return run(tree, "git", "-c", "core.autocrlf=false", "-c", "index.threads=1",
                   "-c", "gc.auto=0", "-c", "safe.directory="+tree.as_posix(),
                   "-c", "user.name=lab", "-c", "user.email=lab@example.invalid", *args)
    git("init", "-q", "--template=")
    edit(tree, 0, 256)
    git("add", ".")
    git("commit", "-qm", "base")
    edit(tree, 1, 16)
    git("commit", "-qam", "change")
    revisions = [git("rev-parse", ref).strip().decode() for ref in ("HEAD", "HEAD~1")]
    sweep(row, 0)
    for i in range(1, args.rounds+1):
        edit(author, i, 16)
        svn("commit", "-q", "-m", f"change {i}", author)
        def update():
            svn("update", "-q", wc)
            check(not svn("status", "-q", wc), "svn status")
        def switch():
            git("checkout", "-q", "--detach", revisions[i%2])
            check(not git("status", "--porcelain"), "git status")
        sample("svn", update)
        sample("git", switch)
        check((wc/"item1.txt").read_bytes() == (author/"item1.txt").read_bytes(), "svn contents")
        check((tree/"item1.txt").read_bytes() == git("show", "HEAD:item1.txt"), "git contents")
        if args.policy == "eager" or i == args.rounds:
            sweep(row, i)
    git("fsck", "--no-dangling")
    svn("status", wc)


def unity(root, row):
    project = root/"project"
    assets = project/"Assets"
    for folder in (assets, project/"Packages", project/"ProjectSettings"):
        folder.mkdir(parents=True)
    (project/"Packages/manifest.json").write_text('{"dependencies":{}}')
    (project/"ProjectSettings/ProjectVersion.txt").write_text("m_EditorVersion: 2019.4.25f1\n")
    edit(assets, 0, 256)
    def editor():
        log = lab.work/f"editor{i}.log"
        subprocess.run([args.editor, "-batchmode", "-nographics", "-quit", "-noUpm", "-adb2",
                        "-job-worker-count", "1", "-projectPath", project, "-logFile", log],
                       env=lab.env, cwd=lab.work, timeout=240, check=True, stdin=subprocess.DEVNULL,
                       stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
                       creationflags=subprocess.CREATE_NO_WINDOW)
        text = log.read_text("utf8", errors="replace")
        imports = set(re.findall(r"Start importing Assets/(item\d+\.txt) ", text))
        refresh = re.findall(r"Refresh completed in ([\d.]+) seconds", text)
        check("Exiting batchmode successfully" in text and refresh and "Assertion failed" not in text, log)
        check(len(imports) == (256 if i == 0 else 16), (log, len(imports)))
        for name in ("ArtifactDB", "SourceAssetDB"):
            check((project/"Library"/name).stat().st_size > 0, name)
        return {"refresh_ms": round(sum(map(float, refresh))*1000, 3), "imports": len(imports)}
    for i in range(args.rounds+1):
        if i:
            edit(assets, i, 16)
        sample("import" if not i else "refresh", editor)
        if not i or args.policy == "eager" or i == args.rounds:
            sweep(row, i)


def test():
    lab.cli("init", lab.db, *([] if args.plain else ["--unity-preset"]))
    src = lab.work/"src"
    src.mkdir()
    (src/"marker").write_bytes(lab.marker)
    lab.cli("--store", lab.db, "import", src, "--update", "--threads", "1")
    with lab.mounted("writer") as (root, row):
        def control():
            with (root/"control.bin").open("r+b") as f:
                f.seek(128)
                f.write(b"test")
        (root/"control.bin").write_bytes(b"z"*1048576)
        sample.offset = 0
        sweep(row, -1)
        event, = sample("control", control)
        check(event[1:3] == ["control.bin", 1048576] and event[-1], event)
        check(not sample("already_private", control), "duplicate copy")
        (root/"control.bin").unlink()
        (unity if args.editor else vcs)(root, row)
        expect = {n: (root/n).read_bytes() for n in
                  (["project/Assets/item1.txt"] if args.editor else ["working/item1.txt", "git/item1.txt"])}
    with lab.mounted("reopen") as (root, _):
        for n, data in expect.items():
            check((root/n).read_bytes() == data, n)
        if not args.editor:
            uri = (root/"working/.svn/wc.db").as_uri()+"?mode=ro"
            with closing(sqlite3.connect(uri, uri=True)) as sql:
                check(sql.execute("PRAGMA integrity_check").fetchone() == ("ok",), "svn wc.db")
    lab.verify()


if __name__ == "__main__":
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("base", type=Path)
    ap.add_argument("--editor", type=Path)
    ap.add_argument("--plain", action="store_true", help="use only the built-in pinned names")
    ap.add_argument("--rounds", type=int, default=4)
    ap.add_argument("--policy", choices=["eager", "defer"], default="eager")
    args = ap.parse_args()
    lab.base = args.base.resolve(strict=True)
    lab.stock = lab.base/"stock.exe"
    check(lab.base.parent == Path(__file__).resolve().parents[1]/"target" and
          lab.base.drive.upper() == "F:" and lab.stock.is_file() and args.rounds > 0, lab.base)
    mask, system = c.c_size_t(), c.c_size_t()
    check(lab.nt.kernel.GetProcessAffinityMask(c.c_void_p(-1), c.byref(mask), c.byref(system))
          and mask.value.bit_count() <= 2, "limit to two logical processors")
    lab.args = args
    args.stage = "unity" if args.editor else "vcs"
    preset = "plain" if args.plain else "preset"
    lab.work = Path(tempfile.mkdtemp(prefix=f"{args.stage}-{preset}-{args.policy}-", dir=lab.base))
    print(lab.work, flush=True)
    lab.db = lab.work/"store"
    lab.env = lab.environment(lab.work)
    lab.env.update(GIT_CONFIG_GLOBAL="NUL", GIT_CONFIG_NOSYSTEM="1", HOME=str(lab.work))
    lab.marker = os.urandom(32)
    recent = {}
    test()
