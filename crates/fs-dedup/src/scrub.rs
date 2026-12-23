//! Bounded, read-only Pack verification. No mount caches or writer recovery.
use crate::chunker::{Codec, Hash32, MAX_CHUNK_BYTES};
use crate::pack::{
    ChunkLoc, PackStore, DEFAULT_PACK_TARGET_BYTES, PACK_HEADER_BYTES, RECORD_HEADER_BYTES,
};
use crate::{DedupStore, Error, Result};
use rusqlite::{Connection, OptionalExtension, Row};
use serde::{Deserialize, Serialize};
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};

const BATCH_ROWS: usize = 256;
const BATCH_BYTES: u64 = 4 * 1024 * 1024;

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Progress {
    pub through: i64,
    pub end: i64,
    pub verified: u64,
    pub removed: u64,
    pub failed: u64,
    pub last_error: Option<String>,
}

impl Progress {
    pub fn complete(&self) -> bool {
        self.through == self.end
    }
}

struct Item {
    id: i64,
    hash: Hash32,
    loc: ChunkLoc,
    invalid: bool,
}

impl Item {
    fn load(row: &Row<'_>) -> rusqlite::Result<Self> {
        let codec = Codec::from_db(row.get(6)?);
        let loc = ChunkLoc {
            pack_id: row.get::<_, i64>(2)?.try_into().unwrap_or_default(),
            offset: row.get::<_, i64>(3)?.try_into().unwrap_or_default(),
            raw_len: row.get(4)?,
            stored_len: row.get(5)?,
            codec: codec.as_ref().copied().unwrap_or(Codec::None),
        };
        Ok(Self {
            id: row.get(0)?,
            hash: row.get(1)?,
            loc,
            invalid: codec.is_err()
                || row.get::<_, i64>(7)? != 0
                || loc.pack_id == 0
                || loc.offset < PACK_HEADER_BYTES
                || loc.raw_len == 0
                || loc.raw_len as usize > MAX_CHUNK_BYTES
                || loc.stored_len == 0
                || loc.stored_len > loc.raw_len,
        })
    }

    fn verify(&self, packs: &PackStore, previous_pack: Option<u64>) -> Result<()> {
        if self.invalid {
            return Err(Error::Corrupt("invalid or flagged chunk metadata".into()));
        }
        if previous_pack != Some(self.loc.pack_id) {
            packs.verify_pack_header(self.loc.pack_id)?;
        }
        packs.verify_chunk(&self.hash, self.loc)
    }
}

const SELECT: &str =
    "SELECT chunk_id, hash, pack_id, offset, raw_len, stored_len, codec, corrupt FROM chunks";

pub struct Scrub {
    root: PathBuf,
    conn: Connection,
    progress: Progress,
}

impl Scrub {
    pub fn open(root: &Path) -> Result<Self> {
        let (path, conn) = DedupStore::open_readonly_meta_for_dir(root)?;
        let end = conn.query_row("SELECT coalesce(max(chunk_id), 0) FROM chunks", [], |r| {
            r.get(0)
        })?;
        Ok(Self {
            root: path.parent().unwrap().to_owned(),
            conn,
            progress: Progress {
                end,
                ..Progress::default()
            },
        })
    }

    pub fn progress(&self) -> &Progress {
        &self.progress
    }

    fn readers(&self) -> PackStore {
        PackStore::open(self.root.join("packs"), DEFAULT_PACK_TARGET_BYTES, 1, 0)
    }

    // Finish the SQLite statement before doing any disk I/O on Pack files.
    fn batch(&self) -> Result<Vec<Item>> {
        let mut stmt = self.conn.prepare_cached(&format!(
            "{SELECT} WHERE chunk_id > ?1 AND chunk_id <= ?2 ORDER BY chunk_id LIMIT ?3"
        ))?;
        let mut batch = Vec::new();
        let mut bytes = 0;
        for item in stmt.query_map(
            [self.progress.through, self.progress.end, BATCH_ROWS as i64],
            Item::load,
        )? {
            let item = item?;
            if !item.invalid {
                bytes +=
                    u64::from(item.loc.raw_len) + RECORD_HEADER_BYTES as u64 + PACK_HEADER_BYTES;
                if bytes > BATCH_BYTES {
                    break;
                }
            }
            batch.push(item);
        }
        Ok(batch)
    }

    /// Advance one batch. On transient failure the caller can retry from the same cursor.
    pub fn step(&mut self) -> Result<&Progress> {
        if self.progress.complete() {
            return Ok(&self.progress);
        }
        let batch = self.batch()?;
        let mut next = self.progress.clone();
        let readers = self.readers();
        if batch.is_empty() {
            next.through = next.end;
        }
        let mut previous_pack = None;
        for item in batch {
            if item.verify(&readers, previous_pack).is_ok() {
                previous_pack = Some(item.loc.pack_id);
                next.verified += 1;
                next.through = item.id;
            } else {
                self.recheck(&item, &mut next)?;
                next.through = item.id;
                // Limit retries and time spent under the pack lock to one suspect per step.
                break;
            }
        }
        self.progress = next;
        Ok(&self.progress)
    }

    fn recheck(&self, item: &Item, next: &mut Progress) -> Result<()> {
        let mut options = std::fs::File::options();
        options.read(true);
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            options.share_mode(0);
        }
        // Never wait for GC, or retry against a pooled handle to a superseded pack.
        let _lock = options.open(self.root.join("pack.lock"))?;
        let fresh = self
            .conn
            .query_row(
                &format!("{SELECT} WHERE chunk_id=?1"),
                [item.id],
                Item::load,
            )
            .optional()?;
        let Some(fresh) = fresh else {
            next.removed += 1;
            return Ok(());
        };
        if fresh.hash != item.hash {
            return Err(Error::Corrupt(format!(
                "chunk {} changed identity",
                item.id
            )));
        }
        match fresh.verify(&self.readers(), None) {
            Ok(()) => next.verified += 1,
            Err(e) => {
                if !matches!(&e, Error::Corrupt(_))
                    && !matches!(&e, Error::Io(io) if io.kind() == std::io::ErrorKind::NotFound)
                {
                    return Err(e);
                }
                next.failed += 1;
                next.last_error = Some(format!(
                    "chunk {} pack {} offset {}: {e}",
                    item.id, fresh.loc.pack_id, fresh.loc.offset
                ));
            }
        }
        Ok(())
    }
}

const CHECKPOINT: &str = "scrub-progress.json";

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Checkpoint {
    schema: u32,
    database: [u64; 2],
    progress: Progress,
    checksum: String,
}

fn checksum(database: [u64; 2], progress: &Progress) -> Result<String> {
    let bytes = serde_json::to_vec(&(database, progress)).map_err(std::io::Error::other)?;
    Ok(blake3::hash(&bytes).to_hex().to_string())
}

impl Scrub {
    fn database(&self) -> Result<[u64; 2]> {
        let id = layerfs_win32_host::path_identity(&self.root.join(crate::meta::META_FILE))?;
        if !id.is_regular_file {
            return Err(Error::InvalidInput(
                "scrub requires a regular database file".into(),
            ));
        }
        Ok([id.device, id.inode])
    }

    fn load(&self, database: [u64; 2]) -> Result<Option<Progress>> {
        let file = match File::open(self.root.join(CHECKPOINT)) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        let invalid =
            || Error::InvalidInput("stale or damaged scrub checkpoint, run scrub --restart".into());
        let mut bytes = Vec::new();
        file.take(8193).read_to_end(&mut bytes)?;
        if bytes.len() > 8192 {
            return Err(invalid());
        }
        let saved: Checkpoint = serde_json::from_slice(&bytes).map_err(|_| invalid())?;
        let p = saved.progress;
        if saved.schema != 1
            || saved.database != database
            || !(0..=p.end).contains(&p.through)
            || saved.checksum != checksum(database, &p)?
        {
            return Err(invalid());
        }
        Ok(Some(p))
    }

    fn save(&self, database: [u64; 2]) -> Result<()> {
        let saved = Checkpoint {
            schema: 1,
            database,
            progress: self.progress.clone(),
            checksum: checksum(database, &self.progress)?,
        };
        let tmp = self.root.join("scrub-progress.json.tmp");
        // Only the exclusive checkpoint writer can retire a previous interrupted write.
        if let Err(e) = std::fs::remove_file(&tmp) {
            if e.kind() != std::io::ErrorKind::NotFound {
                return Err(e.into());
            }
        }
        let mut file = File::create_new(&tmp)?;
        serde_json::to_writer(&mut file, &saved).map_err(std::io::Error::other)?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(tmp, self.root.join(CHECKPOINT))?;
        Ok(())
    }

    /// Read the last published batch, even while another process scans.
    pub fn status(root: &Path) -> Result<Option<Progress>> {
        let scan = Self::open(root)?;
        scan.load(scan.database()?)
    }

    /// Resume the saved pass. Only this explicit entry point writes the sidecar.
    pub fn run(root: &Path, restart: bool, batches: u32) -> Result<Progress> {
        if batches == 0 {
            return Err(Error::InvalidInput("--batches must be positive".into()));
        }
        let mut scan = Self::open(root)?;
        let mut options = File::options();
        options.write(true).create(true).truncate(false);
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            options.share_mode(0);
        }
        let _writer = options.open(scan.root.join("scrub.lock"))?;
        let database = scan.database()?;
        let saved = if restart { None } else { scan.load(database)? };
        if let Some(progress) = saved {
            scan.progress = progress;
        } else {
            scan.save(database)?;
        }
        for _ in 0..batches {
            if scan.progress.complete() {
                break;
            }
            scan.step()?;
            scan.save(database)?;
        }
        Ok(scan.progress)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pack::pack_path;
    use std::fs;

    struct Fixture(PathBuf);
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    impl Fixture {
        fn new(count: u32, len: usize) -> Self {
            let path = std::env::temp_dir().join(format!(
                "scrub-{}-{}",
                std::process::id(),
                crate::meta::now_ns()
            ));
            fs::create_dir(&path).unwrap();
            let source = path.join("source");
            fs::create_dir(&source).unwrap();
            for i in 0..count {
                let mut bytes = vec![0; len];
                bytes[..4].copy_from_slice(&i.to_le_bytes());
                fs::write(source.join(i.to_string()), bytes).unwrap();
            }
            let store = DedupStore::init(&path, Default::default()).unwrap();
            store.import_dir(&source, "ws", 1, None).unwrap();
            Self(path)
        }
    }

    #[test]
    fn limits_rows_and_decoded_bytes_and_stops_at_initial_end() {
        let f = Fixture::new(270, 1024);
        let mut scan = Scrub::open(&f.0).unwrap();
        assert_eq!(scan.step().unwrap().verified, 256);
        let store = DedupStore::open(&f.0).unwrap();
        fs::write(f.0.join("source/new"), b"later").unwrap();
        store
            .import_dir(f.0.join("source"), "more", 1, None)
            .unwrap();
        drop(store);
        let end = scan.step().unwrap().clone();
        assert!(end.complete());
        assert_eq!(end.verified, 270);
        assert_eq!(scan.step().unwrap(), &end);
        assert!(Scrub::open(&f.0).unwrap().progress.end > end.end);

        let large = Fixture::new(6, MAX_CHUNK_BYTES);
        let scan = Scrub::open(&large.0).unwrap();
        let rows = scan.batch().unwrap();
        assert!(!rows.is_empty());
        assert!(
            rows.iter()
                .map(|r| u64::from(r.loc.raw_len) + RECORD_HEADER_BYTES as u64)
                .sum::<u64>()
                <= BATCH_BYTES
        );
        assert!(rows.last().unwrap().id < scan.progress.end);
    }

    #[test]
    fn stale_location_is_rechecked_and_deleted_row_is_skipped() {
        let f = Fixture::new(1, 1024);
        let scan = Scrub::open(&f.0).unwrap();
        let mut stale = scan.batch().unwrap().pop().unwrap();
        stale.loc.pack_id += 100;
        assert!(stale.verify(&scan.readers(), None).is_err());
        let mut next = scan.progress.clone();
        scan.recheck(&stale, &mut next).unwrap();
        assert_eq!(next.verified, 1);
        stale.id += 1;
        scan.recheck(&stale, &mut next).unwrap();
        assert_eq!((next.removed, next.failed), (1, 0));
    }

    #[test]
    fn missing_or_misidentified_pack_is_not_clean() {
        let f = Fixture::new(1, 1024);
        let mut scan = Scrub::open(&f.0).unwrap();
        let id = scan.batch().unwrap()[0].loc.pack_id;
        let path = pack_path(&f.0.join("packs"), id);
        let mut bytes = fs::read(&path).unwrap();
        bytes[8] ^= 1;
        fs::write(&path, bytes).unwrap();
        assert_eq!(scan.step().unwrap().failed, 1);
        fs::remove_file(&path).unwrap();
        assert_eq!(Scrub::open(&f.0).unwrap().step().unwrap().failed, 1);
    }

    #[test]
    fn corrupt_payload_reported_without_changing_pack_or_database() {
        let f = Fixture::new(1, 1024);
        let mut scan = Scrub::open(&f.0).unwrap();
        let loc = scan.batch().unwrap()[0].loc;
        let path = pack_path(&f.0.join("packs"), loc.pack_id);
        let mut bytes = fs::read(&path).unwrap();
        bytes[loc.offset as usize + RECORD_HEADER_BYTES] ^= 1;
        fs::write(&path, &bytes).unwrap();
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            let _busy = fs::File::options()
                .read(true)
                .share_mode(0)
                .open(f.0.join("pack.lock"))
                .unwrap();
            assert!(scan.step().is_err());
            assert_eq!(scan.progress.through, 0);
        }
        let result = scan.step().unwrap();
        assert_eq!((result.failed, result.verified), (1, 0));
        assert!(result.complete());
        assert_eq!(fs::read(&path).unwrap(), bytes);
        assert_eq!(
            scan.conn
                .query_row("SELECT sum(corrupt) FROM chunks", [], |r| r
                    .get::<_, i64>(0))
                .unwrap(),
            0
        );
    }

    #[test]
    #[cfg(windows)]
    fn pause_resume_restart_and_reject_damaged_or_stale_state() {
        use std::os::windows::fs::OpenOptionsExt;
        let f = Fixture::new(270, 1024);
        let root = &f.0;
        assert!(Scrub::status(root).unwrap().is_none());
        assert!(Scrub::run(root, false, 0).is_err());
        let first = Scrub::run(root, false, 1).unwrap();
        assert_eq!(first.verified, 256);
        assert!(!first.complete());
        let checkpoint = root.join(CHECKPOINT);
        let bytes = fs::read(&checkpoint).unwrap();
        let lock = File::options()
            .read(true)
            .share_mode(0)
            .open(root.join("scrub.lock"))
            .unwrap();
        assert!(Scrub::run(root, true, 1).is_err());
        assert_eq!(Scrub::status(root).unwrap().unwrap(), first);
        drop(lock);
        fs::write(root.join("scrub-progress.json.tmp"), b"partial").unwrap();
        let end = Scrub::run(root, false, 1).unwrap();
        assert!(end.complete());
        assert_eq!(end.verified, 270);
        assert_eq!(Scrub::run(root, false, 2).unwrap(), end);
        fs::write(&checkpoint, b"broken").unwrap();
        assert!(Scrub::run(root, false, 1).is_err());
        let mut invalid: Checkpoint = serde_json::from_slice(&bytes).unwrap();
        invalid.progress.through += 1;
        fs::write(&checkpoint, serde_json::to_vec(&invalid).unwrap()).unwrap();
        assert!(Scrub::run(root, false, 1).is_err());
        assert_eq!(Scrub::run(root, true, 1).unwrap(), first);
        let other = Fixture::new(1, 1024);
        fs::write(other.0.join(CHECKPOINT), bytes).unwrap();
        assert!(Scrub::run(&other.0, false, 1).is_err());
        assert_eq!(Scrub::run(&other.0, true, 1).unwrap().verified, 1);
    }

    #[test]
    #[cfg(windows)]
    fn failed_checkpoint_write_preserves_last_batch() {
        let f = Fixture::new(270, 512);
        let first = Scrub::run(&f.0, false, 1).unwrap();
        let tmp = f.0.join("scrub-progress.json.tmp");
        fs::create_dir(&tmp).unwrap();
        assert!(Scrub::run(&f.0, false, 1).is_err());
        assert_eq!(Scrub::status(&f.0).unwrap(), Some(first));
        fs::remove_dir(tmp).unwrap();
        assert_eq!(Scrub::run(&f.0, false, 1).unwrap().verified, 270);
    }
}
