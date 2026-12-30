"""Export a benchmark-only copy of the P21 baseline with reparse support disabled."""
from io import BytesIO
from pathlib import Path
import subprocess
import sys
import zipfile

root = Path(__file__).resolve().parents[1]
base = Path(sys.argv[1]).resolve(strict=True)
if base.parent != root/"target" or base.drive.upper() != "F:":
    raise ValueError("expected an independent F: target/<experiment>")
dst = base/"control"
dst.mkdir()
raw = subprocess.check_output(["git", "archive", "--format=zip", "f503dea", "crates",
                               "upstream", "Cargo.toml", "Cargo.lock"], cwd=root)
zipfile.ZipFile(BytesIO(raw)).extractall(dst)
package = dst/"crates/fs-dedup"
backend = package/"src/backend.rs"
text = backend.read_text("utf8")
original = "fn supports_reparse(&self) -> bool {\n        true"
if text.count(original) != 1:
    raise ValueError("baseline changed")
modified = original.removesuffix("true")+'eprintln!("P21 CONTROL: reparse off"); false'
backend.write_text(text.replace(original, modified), encoding="utf8")
# Distinct Cargo fingerprint even if the baseline and control share a target directory.
manifest = package/"Cargo.toml"
manifest.write_text(manifest.read_text("utf8").replace("[features]", "[features]\np21-control = []"),
                    encoding="utf8")
