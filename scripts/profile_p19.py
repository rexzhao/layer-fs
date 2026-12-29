"""Instrument the defd1e0 baseline in a new target subdirectory, never in production."""
from pathlib import Path
import io
import subprocess
import sys
import zipfile

root = Path(__file__).resolve().parents[1]
dst = Path(sys.argv[1]).resolve()
if dst.parent.parent != root/"target":
    raise ValueError("expected target/<experiment>/mirror")
dst.mkdir()
raw = subprocess.check_output(["git", "archive", "--format=zip", "defd1e0", "crates", "upstream",
                               "Cargo.toml", "Cargo.lock"], cwd=root)
zipfile.ZipFile(io.BytesIO(raw)).extractall(dst)
src = dst/"crates/fs-dedup/src"
with (src/"lib.rs").open("a", encoding="utf8") as f:
    f.write("""
mod p19 {
    use std::{cell::RefCell,collections::BTreeMap,time::Instant};
    thread_local! { static NS: RefCell<BTreeMap<&'static str,u64>> = RefCell::new(BTreeMap::new()); }
    pub fn add(label: &'static str,start: Instant) {
        let ns=start.elapsed().as_nanos() as u64;
        NS.with(|m| *m.borrow_mut().entry(label).or_default()+=ns);
    }
    pub fn report() {
        NS.with(|m| eprintln!("P19 {}",serde_json::to_string(&m.take()).unwrap()));
    }
}
""")


def span(s, start, end, name):
    i = s.index(start)
    j = s.index(end, i+len(start)) if end else len(s)
    return (s[:i] + "let stamp = std::time::Instant::now();\n" + s[i:j] +
            f'crate::p19::add("{name}",stamp);\n' + s[j:])


file = src/"copy.rs"
s = file.read_text("utf8")
i,j = s.index("fn copy_file("),s.index("/// Copies \x60src_id")
part = s[i:j]
for a,b,n in [
    ("let inode_id =", "let pinned", "alloc"),
    ("let counts =", "add_counts(", "manifest_hash"),
    ("add_counts(", "let (inline", "add_counts"),
    ("let (inline", "conn.execute(", "store_manifest"),
    ("conn.execute(", "ctx.summary.chunk_files", "pack_inode"),
    ("let written = match", "if written !=", "overlay"),
    ("if written !=", "ctx.summary.overlay_bytes", "overlay_inode"),
    ('conn.execute(\n        "INSERT INTO dentries', "ctx.summary.files", "dentry")]:
    part = span(part,a,b,n)
s = s[:i]+part+s[j:]
s = span(s, "if lookup_child(conn, dst_ws, parent_id", "let row = load_inode", "lookup")
s = span(s, "let row = load_inode(conn, src_ws", "// Links are leaves", "load")
s = span(s, "let mut stmt = conn.prepare_cached(\n        \"SELECT display_name", "Ok(out)", "list")
s = span(s, "let touch_ts =", "\n    }\n\n    Ok((ctx.summary", "touch")
file.write_text(s,encoding="utf8")
file = src/"backend.rs"
s = file.read_text("utf8")
i,j = s.index("    fn copy_dispatch("), s.index("pub enum RemovePhase")
part = s[i:j]
for a,b,n in [
    ("tx.commit()?;", "if inv.dst_ws_id", "cp_commit"),
    ("if inv.dst_ws_id", "Ok(summary)", "cp_cache"),
    ("progress(RemovePhase::Scan, 0", "let open_count", "rm_scan"),
    ("let open_count", "let dir_inodes", "rm_open"),
    ("let dir_inodes", "let mut summary = RemoveSummary", "rm_dentries"),
    ("let mut summary = RemoveSummary", "let mut deleted_chunks", "rm_collect"),
    ("let mut deleted_chunks", "{\n            let mut del_inode_stmt", "rm_refs"),
    ("{\n            let mut del_inode_stmt", "let ts = now_ns();", "rm_inode"),
    ("let ts = now_ns();", "let cleanup =", "rm_commit"),
    ("let cleanup =", "Ok(summary)", "rm_cleanup")]:
    part=span(part,a,b,n)
file.write_text(s[:i]+part.replace("Ok(summary)", "crate::p19::report(); Ok(summary)")+s[j:],encoding="utf8")
