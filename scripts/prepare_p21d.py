"""Instrument only the exported P21-D test CLI. Never change the mounted application's code."""
from io import BytesIO
from pathlib import Path
import subprocess
import sys
import zipfile

root = Path(__file__).resolve().parents[1]
base = Path(sys.argv[1]).resolve(strict=True)
if base.parent != root/"target" or base.drive.upper() != "F:":
    raise ValueError("expected a dedicated F: target/<experiment>")
dst = base/"probe"
dst.mkdir()
raw = subprocess.check_output(["git", "archive", "--format=zip", "fb6facb", "crates",
                               "upstream", "Cargo.toml", "Cargo.lock"], cwd=root)
zipfile.ZipFile(BytesIO(raw)).extractall(dst)
package = dst/"crates/fs-dedup"
backend = package/"src/backend.rs"
text = backend.read_text("utf8")
pos = text.index("fn materialize_overlay_unlocked(")
begin = text.index("        self.store", pos)
end = text.index("        Ok(())", begin)
if text[begin:end].count("let limit = max_bytes") != 1:
    raise ValueError("unexpected baseline")
text = (text[:begin] + "        let started = std::time::Instant::now();\n" + text[begin:end]
        + '        eprintln!("p21d {} {} {}", inode.inode_id, limit, started.elapsed().as_nanos());\n'
        + text[end:])
backend.write_text(text, encoding="utf8")
manifest = package/"Cargo.toml"
manifest.write_text(manifest.read_text("utf8").replace("[features]", "[features]\np21d-probe = []"),
                    encoding="utf8")
