"""Make a new disposable source mirror with timers. Never edits v2 or P15 in place."""
from pathlib import Path
import shutil
import subprocess
import sys

root = Path(__file__).resolve().parents[1]
dst = Path(sys.argv[1]).resolve()
dst.mkdir()
paths = subprocess.check_output(["git", "ls-files", "-z", "--", "crates", "upstream",
                                 "Cargo.toml", "Cargo.lock"], cwd=root).decode().split("\0")
for name in filter(None, paths):
    if name.startswith("crates/fs-dedup/examples/p16_live/"):
        continue
    path = dst / name
    path.parent.mkdir(exist_ok=True, parents=True)
    shutil.copyfile(root / name, path)
crate = dst / "crates/fs-dedup"
j = crate / "examples/p15_live"
new = crate / "examples/p16_live"
shutil.copytree(root / new.relative_to(dst), new)
shutil.copyfile(new / "meter.rs", crate / "src/p16_meter.rs")


def patch(path, pairs):
    text = path.read_text(encoding="utf8")
    for old, new_text in pairs:
        if old not in text:
            raise RuntimeError((path, old))
        text = text.replace(old, new_text)
    path.write_text(text, encoding="utf8")


def timer(label, expr):
    return expr, f"crate::meter::{label}.measure(|| {expr})"


with (crate / "src/lib.rs").open("a", encoding="utf8") as out:
    out.write("\npub mod p16_meter;\nuse p16_meter as meter;\n")
patch(new / "main.rs", [("mod meter;", "use fs_dedup::p16_meter as meter;")])
patch(crate / "src/backend.rs", [
    timer("OBJECT_WAIT", "self.store.lock_inode(self.ws_id, file_id)"),
    timer("DATA_WRITE", "self.store.overlay().write_at_fast(self.ws_id, file_id, offset, bytes)"),
    timer("DATA_SYNC", "self.store.overlay().sync_data(self.ws_id, file_id)"),
    timer("WAL_SYNC", "self.wal_sync.get().unwrap().sync_data()"),
    timer("META_UPDATE", "self.flush_dirty_inode(file_id)"),
    ("let conn = self.store.lock_meta();\n            let mut stmt = conn\n                .prepare_cached(\n                    \"UPDATE inodes",
     "let conn=crate::meter::META_WAIT.measure(||self.store.lock_meta());\n"
     "let before=crate::meter::frames(&conn);let mut stmt=conn.prepare_cached(\"UPDATE inodes"),
    ("        }\n        let cleaned = {\n            let mut guard = self.dirty_inodes",
     "            crate::meter::FRAMES.add(crate::meter::frames(&conn)-before);\n"
     "        }\n        let cleaned = {\n            let mut guard = self.dirty_inodes"),
])
patch(j / "live.rs", [
    timer("TREE_READ_WAIT", "self.tree.read().unwrap()"),
    timer("TREE_WRITE_WAIT", "self.tree.write().unwrap()"),
    timer("FLUSH_WAIT", "self.flushing.lock().unwrap()"),
    timer("BATCH_WAIT", "self.wait()"),
    timer("DETACH", "crate::disk::detach(t)"),
    timer("DETACH", "crate::disk::detach(&mut t)"),
    ("*slot = Some(std::thread::spawn", "crate::meter::SPAWNS.add(1);*slot = Some(std::thread::spawn"),
    ("let result = op(&mut t)?;", "let result = crate::meter::TREE_HOLD.measure(||op(&mut t))?;"),
])
patch(j / "blocks.rs", [
    timer("CACHE_WAIT", "self.cache.lock().unwrap()"),
    timer("HASH_BLOCK", "blake3::hash(&data)"),
    timer("HASH_BLOCK", "blake3::hash(&v)"),
    timer("DATA_SYNC", "file.sync_data()"),
    ("file.write_all_at(start, &buf)?;", "crate::meter::DATA_BYTES.add(buf.len() as u64);"
     "crate::meter::DATA_WRITE.measure(||file.write_all_at(start, &buf))?;"),
    ("c.misses += 1;", "crate::meter::MISSES.add(1); c.misses += 1;"),
])
patch(j / "disk.rs", [
    timer("HASH_PAGE", "blake3::hash(&blob)"),
    ("let tx = c.transaction()?;", "let before=crate::meter::frames(c);"
     "crate::meter::DIRTY_PAGES.add(t.dirty.len() as u64);"
     "let tx=c.transaction()?;let update=std::time::Instant::now();"),
    ("tx.commit()?;", "crate::meter::META_UPDATE.record(update);"
     "crate::meter::COMMIT.measure(||tx.commit())?;"
     "crate::meter::FRAMES.add(crate::meter::frames(c)-before);"),
])
