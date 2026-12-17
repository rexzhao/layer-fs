//! Windows client process. The fixture has 65 independent subtrees under its root.
use super::{elapsed, Result};
use serde_json::json;
use std::{
    fs, io,
    path::{Path, PathBuf},
    time::Instant,
};

fn visit(dir: &Path, queue: &mut Vec<PathBuf>) -> io::Result<(usize, u64, blake3::Hash)> {
    let mut hash = blake3::Hasher::new();
    let mut count = 0;
    let mut total = 0;
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let meta = entry.metadata()?;
        let name = entry.file_name();
        let bytes = name.as_encoded_bytes();
        hash.update(&(bytes.len() as u64).to_le_bytes());
        hash.update(bytes);
        hash.update(&[u8::from(meta.is_dir())]);
        hash.update(&meta.len().to_le_bytes());
        if meta.is_dir() {
            queue.push(entry.path())
        }
        count += 1;
        total += meta.len();
    }
    Ok((count, total, hash.finalize()))
}

pub fn run(root: &Path, threads: usize) -> Result<()> {
    if !(1..=16).contains(&threads) {
        return Err("workers must be 1..16".into());
    }
    let t = Instant::now();
    let mut dirs = Vec::new();
    let (mut entries, mut bytes, first) = visit(root, &mut dirs)?;
    let mut digest = blake3::Hasher::new();
    digest.update(first.as_bytes());
    let workers = (0..threads)
        .map(|k| {
            let mut queue: Vec<_> = dirs.iter().skip(k).step_by(threads).cloned().collect();
            std::thread::spawn(move || -> io::Result<_> {
                let mut hash = blake3::Hasher::new();
                let (mut n, mut size) = (0, 0);
                while let Some(path) = queue.pop() {
                    let (count, bytes, part) = visit(&path, &mut queue)?;
                    n += count;
                    size += bytes;
                    hash.update(part.as_bytes());
                }
                Ok((n, size, hash.finalize()))
            })
        })
        .collect::<Vec<_>>();
    for worker in workers {
        let (n, size, hash) = worker.join().unwrap()?;
        entries += n;
        bytes += size;
        digest.update(hash.as_bytes());
    }
    println!(
        "{}",
        json!({"ms":elapsed(t),"entries":entries,"bytes":bytes,"digest":digest.finalize().to_hex().to_string()})
    );
    Ok(())
}
