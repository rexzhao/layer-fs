//! Sample the pipeline out of band. Paths and file contents never leave the importer.
use super::store::ImportProgress;
use std::io::{self, Read, Write};
use std::sync::{
    atomic::{AtomicU64, Ordering::Relaxed},
    mpsc, Mutex,
};
use std::time::{Duration, Instant};

#[derive(Clone, Default)]
pub struct ImportControl {
    pub(crate) stream: bool,
}

impl ImportControl {
    /// Opt into bounded, observable copies of the main data stream of pinned files.
    pub fn stream_pinned(mut self, enabled: bool) -> Self {
        self.stream = enabled;
        self
    }
}

#[derive(Clone, Copy, Debug, Default, serde::Serialize, PartialEq)]
pub struct Pipeline {
    pub stage: &'static str,
    pub scanned: u64,
    pub chunk_bytes: u64,
    pub copied_bytes: u64,
    pub packed_bytes: u64,
    pub committed: u64,
    pub synced: u64,
    pub active: u64,
    pub copying: u64,
    pub oldest_secs: u64,
    pub oldest_inode: u64,
    pub idle_secs: u64,
}

impl Pipeline {
    fn advanced(mut now: Self, mut last: Self) -> bool {
        // A growing file age alone is not evidence of forward progress.
        now.oldest_secs = 0;
        last.oldest_secs = 0;
        now.oldest_inode = 0;
        last.oldest_inode = 0;
        now != last
    }
}

#[derive(Default)]
pub(crate) struct Monitor {
    pub stage: Mutex<&'static str>,
    pub scanned: AtomicU64,
    pub chunk_bytes: AtomicU64,
    pub copied_bytes: AtomicU64,
    pub packed_bytes: AtomicU64,
    pub committed: AtomicU64,
    pub synced: AtomicU64,
    pub workers: Vec<Mutex<Option<(Instant, u64, bool)>>>,
}

impl Monitor {
    pub fn new(threads: usize) -> Self {
        Self {
            stage: Mutex::new("prepare"),
            workers: (0..threads).map(|_| Mutex::new(None)).collect(),
            ..Self::default()
        }
    }

    fn sample(&self) -> Pipeline {
        let mut p = Pipeline {
            stage: *self.stage.lock().unwrap(),
            scanned: self.scanned.load(Relaxed),
            chunk_bytes: self.chunk_bytes.load(Relaxed),
            copied_bytes: self.copied_bytes.load(Relaxed),
            packed_bytes: self.packed_bytes.load(Relaxed),
            committed: self.committed.load(Relaxed),
            synced: self.synced.load(Relaxed),
            ..Pipeline::default()
        };
        for slot in &self.workers {
            if let Some((start, inode, pinned)) = *slot.lock().unwrap() {
                p.active += 1;
                p.copying += u64::from(pinned);
                let age = start.elapsed().as_secs();
                if age >= 5 && age > p.oldest_secs {
                    p.oldest_secs = age;
                    p.oldest_inode = inode;
                }
            }
        }
        p
    }

    pub fn copy_stream(
        &self,
        mut src: impl Read,
        mut dst: impl Write,
        buf: &mut Vec<u8>,
    ) -> io::Result<u64> {
        buf.resize(1024 * 1024, 0);
        let mut len = 0;
        loop {
            let n = match src.read(buf) {
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                r => r?,
            };
            if n == 0 {
                return Ok(len);
            }
            dst.write_all(&buf[..n])?;
            len += n as u64;
            self.copied_bytes.fetch_add(n as u64, Relaxed);
        }
    }
}

pub(crate) struct Reporter(mpsc::Sender<()>, Option<std::thread::JoinHandle<()>>);

impl Reporter {
    pub fn start(
        monitor: std::sync::Arc<Monitor>,
        report: impl Fn(ImportProgress) + Send + 'static,
        counters: impl Fn() -> ImportProgress + Send + 'static,
    ) -> Self {
        let (tx, rx) = mpsc::channel();
        let join = std::thread::spawn(move || {
            let mut last = monitor.sample();
            let mut changed = Instant::now();
            while let Err(mpsc::RecvTimeoutError::Timeout) = rx.recv_timeout(Duration::from_secs(1))
            {
                let mut p = monitor.sample();
                if Pipeline::advanced(p, last) {
                    changed = Instant::now();
                }
                last = p;
                p.idle_secs = changed.elapsed().as_secs();
                report(ImportProgress {
                    pipeline: p,
                    ..counters()
                });
            }
        });
        Self(tx, Some(join))
    }
}

impl Drop for Reporter {
    fn drop(&mut self) {
        let _ = self.0.send(());
        let _ = self.1.take().unwrap().join();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slow_file_age_is_not_progress() {
        let m = Monitor::new(1);
        *m.workers[0].lock().unwrap() = Some((Instant::now() - Duration::from_secs(7), 42, true));
        let p = m.sample();
        assert_eq!((p.active, p.copying, p.oldest_inode), (1, 1, 42));
        assert!(!Pipeline::advanced(
            Pipeline {
                oldest_secs: 20,
                ..p
            },
            p
        ));
        m.synced.fetch_add(1, Relaxed);
        assert!(Pipeline::advanced(m.sample(), p));
    }

    #[test]
    fn stream_counts_only_successful_writes() {
        let m = Monitor::new(0);
        let mut buf = Vec::new();
        let data = vec![7; 1024 * 1024 + 3];
        let mut out = Vec::new();
        assert_eq!(
            m.copy_stream(&data[..], &mut out, &mut buf).unwrap(),
            data.len() as u64
        );
        assert_eq!(data, out);
        assert!(m
            .copy_stream(&data[..], &mut [0u8; 1][..], &mut buf)
            .is_err());
        assert_eq!(m.sample().copied_bytes, data.len() as u64);
    }
}
