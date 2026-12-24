"""Build inputs for the isolated Windows raw-pack mapping experiment."""
from pathlib import Path
import shutil
import subprocess
import sys
import tarfile


def edit(path, changes):
    text = path.read_text(encoding="utf8")
    for key, value in changes:
        if text.count(key) != 1:
            raise RuntimeError(f"expected one match in {path}: {key}")
        text = text.replace(key, value)
    path.write_text(text, encoding="utf8")


def prepare(work):
    work.mkdir()
    mirror = work / "src"
    archive = work / "src.tar"
    subprocess.run(["git", "archive", "-o", archive, "da878b9", "Cargo.toml",
                    "Cargo.lock", "crates", "upstream", "scripts/p17/mapped.c"], check=True)
    with tarfile.open(archive) as tar:
        tar.extractall(mirror, filter="data")
    archive.unlink()
    crate = mirror / "crates/fs-dedup"
    src = crate / "src"
    (src / "pack").mkdir(exist_ok=True)
    shutil.copyfile(Path(__file__).with_name("mapped.rs"), src / "pack/mapped.rs")
    shutil.copyfile(mirror / "scripts/p17/mapped.c", crate / "mapped.c")
    with (crate / "Cargo.toml").open("a") as f:
        f.write('\n[build-dependencies]\ncc = "1"\n')
    (crate / "build.rs").write_text('fn main(){cc::Build::new().file("mapped.c").compile("p17");}\n')
    unlink = "pub(crate) fn unlink_pack(&self, pack_id: u64) -> std::io::Result<()> {"
    edit(src / "pack.rs", [
        ("pub const PACK_MAGIC", "mod mapped;\npub const PACK_MAGIC"),
        ("pub struct PackStore {", "pub struct PackStore {\n    pub(crate) mapped: mapped::Mapped,"),
        ("verify_reads: true,", "verify_reads: true,\n            mapped: Default::default(),"),
        ("let scan = mode == ReadMode::Scan;", """if !self.verify_reads && loc.codec == Codec::None
            && self.mapped.read(hash, loc, slice_start, dst)? {
            return Ok(());
        }
        let scan = mode == ReadMode::Scan;"""),
        (unlink, unlink + "\n        self.mapped.evict(pack_id);"),
    ])
    edit(src / "store.rs", [
        ("let config = Self::read_config(&root)?;\n        let meta_path", """if mounting {
            let lab = std::env::var_os("P17_STORE").ok_or_else(|| Error::Other("lab only".into()))?;
            if !resident || fs::canonicalize(lab)? != fs::canonicalize(&root)? {
                return Err(Error::Other("wrong lab store".into()));
            }
        }
        let config = Self::read_config(&root)?;
        let meta_path"""),
        (".with_verify_reads(config.verify_reads);", """.with_verify_reads(config.verify_reads);
        if mounting { packs.mapped.attach(packs.packs_dir(), &conn)?; }"""),
    ])


if __name__ == "__main__":
    prepare(Path(sys.argv[1]).resolve())
