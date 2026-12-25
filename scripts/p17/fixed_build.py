"""Patch only a disposable archive of the P17 baseline. Do not touch the checkout."""
from pathlib import Path
import sys

FIXED = '''
    #[test]
    fn fixed_256k_stream_and_slice_boundaries() {
        struct Short(Cursor<Vec<u8>>);
        impl Read for Short {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                self.0.read(&mut buf[..7777])
            }
        }
        for n in [0, 1, 65536, 262143, 262144, 262145, 524288, 3_000_001] {
            let data: Vec<_> = (0..n).map(|i| (i % 251) as u8).collect();
            let mut chunks = Vec::new();
            chunk_bytes(&data, |p| chunks.push(p.to_vec()));
            assert_eq!(chunks, data.chunks(262144).collect::<Vec<_>>());
            let mut streamed = Vec::new();
            let total = chunk_reader(&mut Short(Cursor::new(data)), |p| {
                streamed.push(p.to_vec());
                Ok(())
            }).unwrap();
            assert_eq!(total, n as u64);
            assert_eq!(chunks, streamed);
        }
    }
'''


def patch(lab):
    mirror = (lab / "src").resolve()
    if (mirror / ".git").exists() or mirror == Path(__file__).resolve().parents[2]:
        raise RuntimeError("use a disposable git archive")
    path = mirror / "crates/fs-dedup/src/chunker.rs"
    source = path.read_text(encoding="utf8")
    signature = "pub fn next_cut(data: &[u8]) -> usize {"
    tests = "    use std::io::Cursor;"
    if source.count(signature) != 1 or source.count(tests) != 1 or "original_cut" in source:
        raise RuntimeError("unexpected baseline")
    source = source.replace(signature, signature + """
    data.len().min(256 * 1024)
}

#[allow(dead_code)]
fn original_cut(data: &[u8]) -> usize {""")
    path.write_text(source.replace(tests, tests + FIXED), encoding="utf8")
    # The old six zero-filled tails collapse into a single 256 KiB chunk.
    # Produce 18 distinct fixed blocks to force a second 4 MiB scrub batch.
    scrub = path.with_name("scrub.rs")
    content = scrub.read_text(encoding="utf8")
    old = "let large = Fixture::new(6, MAX_CHUNK_BYTES);"
    if content.count(old) != 1:
        raise RuntimeError("unexpected scrub fixture")
    scrub.write_text(content.replace(old, "let large = Fixture::new(18, 256 * 1024);")
                     .replace("let rows = scan.batch().unwrap();",
                              "let rows = scan.batch().unwrap();\n        assert_eq!(rows.len(), 15);"),
                     encoding="utf8")


if __name__ == "__main__":
    patch(Path(sys.argv[1]))
