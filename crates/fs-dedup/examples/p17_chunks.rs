//! Read-only, per-release content census. Emits aggregate JSONL only.
use fs_dedup::chunker::{
    blake3_hash, chunk_bytes, compress_chunk, Codec, Hash32, Hash32BuildHasher,
};
use serde::Serialize;
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

// Windows returns cumulative idle, kernel (including idle) and user time.
#[cfg(windows)]
fn ticks() -> (u64, u64) {
    extern "system" {
        fn GetSystemTimes(idle: *mut u64, kernel: *mut u64, user: *mut u64) -> i32;
    }
    let (mut idle, mut k, mut u) = (0, 0, 0);
    assert_ne!(unsafe { GetSystemTimes(&mut idle, &mut k, &mut u) }, 0);
    (idle, k + u)
}

struct Pace {
    window: Instant,
    bytes: usize,
    count: usize,
    #[cfg(windows)]
    sample: (u64, u64),
}
impl Pace {
    fn new() -> Self {
        Self {
            window: Instant::now(),
            bytes: 0,
            count: 0,
            #[cfg(windows)]
            sample: ticks(),
        }
    }
    fn charge(&mut self, bytes: usize) {
        self.bytes += bytes;
        self.count += 1;
        if self.count % 32 != 0 && bytes < 1 << 20 {
            return;
        }
        let want = Duration::from_secs_f64(
            (self.bytes as f64 / (256 << 20) as f64).max(self.count as f64 / 3200.),
        );
        let delay = want.saturating_sub(self.window.elapsed());
        if !delay.is_zero() {
            std::thread::sleep(delay);
        }
        if self.window.elapsed() < Duration::from_millis(500) {
            return;
        }
        #[cfg(windows)]
        loop {
            let (i, t) = ticks();
            let (idle, total) = (
                i.saturating_sub(self.sample.0),
                t.saturating_sub(self.sample.1),
            );
            self.sample = (i, t);
            if idle * 100 >= total * 30 {
                break;
            }
            std::thread::sleep(Duration::from_secs(2));
        }
        self.window = Instant::now();
        self.bytes = 0;
        self.count = 0;
    }
}

const MODES: [&str; 5] = ["cdc", "64k", "128k", "256k", "file"];
type Seen = HashMap<Hash32, usize, Hash32BuildHasher>;

#[derive(Default, Serialize)]
struct Totals {
    files: u64,
    bytes: u64,
    small: u64,
    lfs_pointers: u64,
    refs: u64,
    manifest: u64,
    unique: u64,
    unique_bytes: u64,
    new_chunks: u64,
    new_bytes: u64,
    vs_previous_bytes: u64,
    hash_cut_ns: u64,
    zstd_ns: u64,
    stored: u64,
    raw_chunks: u64,
    raw_payload: u64,
}

fn category(path: &Path) -> &'static str {
    match path
        .extension()
        .unwrap_or_default()
        .to_string_lossy()
        .to_ascii_lowercase()
        .as_str()
    {
        "prefab" | "asset" | "unity" | "mat" | "anim" | "controller" => "unity",
        "meta" => "meta",
        "jpg" | "jpeg" | "png" | "webp" | "mp3" | "ogg" | "mp4" => "media",
        "cs" | "lua" | "txt" | "csv" | "xml" | "json" | "shader" | "md" => "text",
        "fbx" | "tga" | "psd" | "wav" | "exr" => "source_art",
        "bundle" | "zip" | "ab" | "unity3d" | "dll" | "bin" => "binary",
        _ => "other",
    }
}

fn files(path: &Path, out: &mut Vec<PathBuf>, pace: &mut Pace, skip_git: bool) -> io::Result<()> {
    pace.charge(0);
    for entry in fs::read_dir(path)? {
        let e = entry?;
        if skip_git && e.file_name().eq_ignore_ascii_case(".git") {
            continue;
        }
        let info = e.metadata()?;
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            if info.file_attributes() & 0x400 != 0 {
                return Err(io::Error::other("reparse point"));
            }
        }
        if info.is_dir() {
            files(&e.path(), out, pace, skip_git)?
        } else if info.is_file() {
            out.push(e.path())
        }
    }
    Ok(())
}

fn main() {
    let mut seen: [Seen; 5] = Default::default();
    for (branch, root) in std::env::args_os().skip(1).enumerate() {
        let start = Instant::now();
        let mut paths = Vec::new();
        let root = fs::canonicalize(root).unwrap();
        if root.is_file() {
            paths.push(root)
        } else {
            files(
                &root,
                &mut paths,
                &mut Pace::new(),
                std::env::var_os("P17_WORKTREE_ONLY").is_some(),
            )
            .unwrap();
        }
        eprintln!(
            "branch {branch} files {} scan {:.1}s",
            paths.len(),
            start.elapsed().as_secs_f64()
        );
        let mut groups = BTreeMap::<&str, [Totals; 5]>::new();
        let mut pace = Pace::new();
        let mut buf = Vec::new();
        let mut pieces = Vec::new();
        let mut fresh = Vec::new();
        for (i, path) in paths.iter().enumerate() {
            if i > 0 && i % 50000 == 0 {
                eprintln!(
                    "branch {branch} file {i} {:.1}s",
                    start.elapsed().as_secs_f64()
                );
            }
            let mut file = fs::File::open(path).unwrap();
            let before = file.metadata().unwrap();
            let big = before.len() > 32 << 20;
            buf.clear();
            if before.len() > 8 << 20 {
                buf.resize(before.len() as usize, 0);
                for part in buf.chunks_mut(8 << 20) {
                    file.read_exact(part).unwrap();
                    pace.charge(part.len());
                }
            } else {
                file.read_to_end(&mut buf).unwrap();
                pace.charge(buf.len());
            }
            let after = file.metadata().unwrap();
            assert_eq!(before.len(), buf.len() as u64);
            assert_eq!(before.len(), after.len());
            assert_eq!(before.modified().unwrap(), after.modified().unwrap());
            drop(file);
            let stats = groups.entry(category(path)).or_default();
            // Rotate hashing order. Record elapsed worker time, not wall throughput.
            for j in 0..5 {
                let m = (i + j) % 5;
                let s = &mut stats[m];
                s.files += 1;
                s.bytes += buf.len() as u64;
                s.small += u64::from(buf.len() <= 65536);
                s.lfs_pointers += u64::from(
                    buf.len() < 1024
                        && buf.starts_with(b"version https://git-lfs.github.com/spec/v1"),
                );
                pieces.clear();
                let mut pos = 0;
                let mut add = |p: &[u8]| {
                    pieces.push((blake3_hash(p), pos, p.len()));
                    pos += p.len();
                };
                let timer = Instant::now();
                if m == 0 {
                    chunk_bytes(&buf, &mut add)
                } else if m == 4 {
                    if !buf.is_empty() {
                        add(&buf)
                    }
                } else {
                    buf.chunks(65536 << (m - 1)).for_each(add)
                }
                s.hash_cut_ns += timer.elapsed().as_nanos() as u64;
                assert_eq!(pos, buf.len());
                s.refs += pieces.len() as u64;
                if pieces.len() > 1 {
                    s.manifest += 12 * pieces.len() as u64;
                }
                fresh.clear();
                {
                    let table = &mut seen[m];
                    for &(h, offset, n) in &pieces {
                        let last = table.insert(h, branch);
                        if last == Some(branch) {
                            continue;
                        }
                        s.unique += 1;
                        s.unique_bytes += n as u64;
                        if last.is_none_or(|prev| prev + 1 != branch) {
                            s.vs_previous_bytes += n as u64
                        }
                        if last.is_none() {
                            s.new_chunks += 1;
                            s.new_bytes += n as u64;
                            if m == 0 {
                                fresh.push((offset, n));
                            }
                        }
                    }
                }
                if !fresh.is_empty() {
                    let timer = Instant::now();
                    for &(offset, n) in &fresh {
                        let (codec, p) =
                            compress_chunk(Codec::Zstd1, &buf[offset..offset + n]).unwrap();
                        s.stored += p.len() as u64;
                        if codec == Codec::None {
                            s.raw_chunks += 1;
                            s.raw_payload += p.len() as u64;
                        }
                    }
                    s.zstd_ns += timer.elapsed().as_nanos() as u64;
                }
            }
            if big {
                buf = Vec::new();
            }
        }
        for (category, row) in groups {
            for (mode, stats) in MODES.iter().zip(row) {
                println!(
                    "{}",
                    serde_json::json!({"branch":branch,"category":category,"mode":mode,"stats":stats})
                );
            }
        }
        eprintln!(
            "branch {branch} finished {:.2}s",
            start.elapsed().as_secs_f64()
        );
    }
}
