"""P8-E5.5-A. Compare relative CommonJS loads at a WinFsp drive root and below it."""
import argparse
import ctypes as c
from ctypes import wintypes as wt
import json
import os
from pathlib import Path
import subprocess
import tempfile

from bench_p8 import check, mount, record
from bench_p8_e import disposable
from bench_p8_paths import close, win
from bench_winfsp import sample_mount

PROBE = r"""
const fs = require('fs'), path = require('path');
const dir = __dirname === '.' ? process.cwd() : __dirname;
const ns = path.toNamespacedPath(dir);
function attempt(fn) {
    try { return fn(); } catch (e) { return e.code; }
}
const result = {
    node: process.version,
    normalizedTwice: path.toNamespacedPath(ns),
    ordinary: attempt(() => fs.statSync(dir).isDirectory()),
    namespaced: attempt(() => fs.statSync(ns).isDirectory()),
    direct: fs.readFileSync('./lib/pkg/index.js', 'utf8'),
    relative: attempt(() => require('./lib/pkg')),
    explicit: attempt(() => require('./lib/pkg/index.js')),
    absolute: attempt(() => require(path.resolve('lib/pkg/index.js')))
};
console.log(JSON.stringify(result));
"""


def file_info(root):
    # Query attributes only on the disposable mount, never read volume data.
    query = c.WinDLL("ntdll").NtQueryInformationFile
    query.argtypes = (wt.HANDLE, c.c_void_p, c.c_void_p, wt.ULONG, wt.ULONG)
    query.restype = wt.LONG
    result = {}
    name = "\\\\?\\" + str(root)
    for key, path in (("root", name), ("volume", name[:-1])):
        handle = win(path, 0x80, 3, 0x02000000)  # FILE_READ_ATTRIBUTES, BACKUP_SEMANTICS
        try:
            iosb = (c.c_size_t * 2)()
            data = c.create_string_buffer(2048)
            status = query(handle, iosb, data, len(data), 18)  # FileAllInformation
            result[key] = hex(status & 0xffffffff)
        finally:
            close(handle)
    return result


def probe(out, tag, root):
    native = file_info(root) if root == Path(root.anchor) else None
    for folder in (root, root / "app"):
        for entry in (["-e", PROBE], ["start.cjs"]):
            output = subprocess.run(["node", *entry], cwd=folder, capture_output=True,
                                    timeout=30, check=True)
            result = json.loads(output.stdout)
            check(result["direct"] == "module.exports=42;" and result["ordinary"] is True
                  and result["absolute"] == 42, result)
            loaded = (result["relative"], result["explicit"])
            # Preserve a known failure as a separate diagnostic, and accept a future fix.
            if tag.endswith("-disk") and folder == root and loaded != (42, 42):
                check(loaded == ("MODULE_NOT_FOUND",) * 2 and result["namespaced"] == "EISDIR",
                      result)
            else:
                check(loaded == (42, 42), result)
            record(out, tag=tag, entry=entry[0], at_root=folder == root, native=native, **result)
            print(tag, folder.name or "root", entry[0], loaded, flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("work", type=Path)
    parser.add_argument("exe", type=Path)
    parser.add_argument("sample", type=Path)
    args = parser.parse_args()
    out = Path(tempfile.mkdtemp(dir=args.work.resolve(strict=True), prefix="node-root-"))
    print(out, flush=True)
    os.environ["LOCALAPPDATA"] = str(out / "local")
    for key in ("DEDUPFS_STORE", "DEDUPFS_TRACE_IO", "DEDUPFS_PROFILE_IO", "NODE_OPTIONS", "NODE_PATH"):
        os.environ.pop(key, None)
    with disposable(out) as work:
        src = work / "source"
        for folder in (src, src / "app"):
            (folder / "lib/pkg").mkdir(parents=True)
            (folder / "lib/pkg/index.js").write_text("module.exports=42;", encoding="ascii")
            (folder / "start.cjs").write_text(PROBE, encoding="ascii")
        (src / "large").touch()
        probe(out, "ntfs", src)
        for net in (False, True):
            mode = "net" if net else "disk"
            with sample_mount(args.sample.resolve(strict=True), src, network=net) as (root, _):
                probe(out, "pt-" + mode, root)
            tag = "dedup-" + mode
            with mount(work, src, args.exe.resolve(strict=True), tag, "resident",
                       network=net, results_dir=out) as (root, _, _):
                probe(out, tag, root)


if __name__ == "__main__":
    main()
