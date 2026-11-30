//! Tests for store-level `cp` (`fs_dedup::copy`): copying a stored file must share its chunk
//! manifest instead of moving payload bytes, and must still read back byte-for-byte.

use fs_dedup::copy::CopyOptions;
use fs_dedup::{Codec, DedupStore, DedupWorkspaceBackend, StoreConfig};
use fs_winfsp::ops::{Path as OpsPath, WorkspaceOps};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

static TEST_SEQ: AtomicU64 = AtomicU64::new(1);

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "fs-dedup-cp-{label}-{}-{seq}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn payload(len: usize, seed: u64) -> Vec<u8> {
    let mut out = vec![0u8; len];
    let mut rng = seed;
    for chunk in out.chunks_mut(8) {
        rng = rng.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        let bytes = rng.to_le_bytes();
        let n = chunk.len();
        chunk.copy_from_slice(&bytes[..n]);
    }
    out
}

/// A store with one imported workspace holding a multi-chunk file, a small file, and a nested tree.
fn fixture(label: &str) -> (TempDir, std::sync::Arc<DedupStore>, Vec<u8>) {
    let tmp = TempDir::new(label);
    let src = tmp.0.join("src");
    std::fs::create_dir_all(src.join("Assets").join("Textures")).unwrap();
    let big = payload(1_400_000, 0xDEAD_BEEF_CAFE_1234);
    std::fs::write(src.join("Assets").join("Big.bin"), &big).unwrap();
    std::fs::write(src.join("Assets").join("Hero.prefab"), b"hero-v1").unwrap();
    std::fs::write(src.join("Assets").join("Textures").join("a.png"), payload(4096, 7))
        .unwrap();
    let cfg = StoreConfig {
        codec: Codec::Zstd1,
        ..StoreConfig::default()
    };
    let store = DedupStore::init(tmp.0.join("store"), cfg).unwrap();
    let summary = store.import_dir(&src, "ws", 4, None).unwrap();
    assert_eq!(summary.errors, 0);
    (tmp, store, big)
}

#[test]
fn copying_a_deduped_file_shares_chunks_instead_of_moving_bytes() {
    let (_tmp, store, big) = fixture("share");

    // `import` already wrote the payload into a pack, so the source is `STORAGE_CHUNKS`.
    let backend = DedupWorkspaceBackend::open(store.clone(), "ws").unwrap();
    let before = backend.store().stats().unwrap();

    let summary = backend
        .copy_bytes(b"Assets/Big.bin", b"Assets/Big.copy.bin", CopyOptions::default())
        .unwrap();

    assert_eq!(summary.files, 1);
    assert_eq!(summary.bytes, big.len() as u64);
    assert_eq!(summary.chunk_files, 1, "chunk-backed source must be shared");
    assert!(summary.shared_chunks > 1, "a 1.4 MiB file spans multiple chunks");
    assert_eq!(
        summary.overlay_bytes, 0,
        "sharing a manifest must not write a single payload byte"
    );

    // No new unique bytes were stored: the copy is pure metadata plus refcounts.
    let after = backend.store().stats().unwrap();
    assert_eq!(
        after.unique_raw_bytes, before.unique_raw_bytes,
        "a manifest-sharing copy must not create new chunks"
    );
    assert_eq!(after.unique_chunks, before.unique_chunks);

    // The copy is immediately visible through the mount path and reads back byte-for-byte.
    let copied = backend
        .create_or_open(&OpsPath::new(b"/Assets/Big.copy.bin"), fs_semantics::disposition::Disposition::Open)
        .unwrap();
    assert_eq!(copied.size, big.len() as u64);
    assert_eq!(backend.read(copied.file_id, 0, big.len()).unwrap(), big);
}

#[test]
fn copying_the_same_file_twice_then_deleting_one_keeps_the_other_readable() {
    let (_tmp, store, big) = fixture("refcount");

    let backend = DedupWorkspaceBackend::open(store.clone(), "ws").unwrap();
    let first = backend
        .copy_bytes(b"Assets/Big.bin", b"Assets/Copy1.bin", CopyOptions::default())
        .unwrap();
    assert_eq!(first.chunk_files, 1);

    // A second copy of the *copy* exercises refcount +1 on an already-shared manifest.
    let second = backend
        .copy_bytes(b"Assets/Copy1.bin", b"Assets/Copy2.bin", CopyOptions::default())
        .unwrap();
    assert_eq!(second.chunk_files, 1);

    // Delete one copy: the surviving two must still read back identically.
    let original = backend
        .create_or_open(&OpsPath::new(b"/Assets/Big.bin"), fs_semantics::disposition::Disposition::Open)
        .unwrap();
    backend
        .remove_at(original.binding.0, &original.binding.1, original.file_id)
        .unwrap_or_else(|e| panic!("remove failed: {e:?}"));
    backend.flush().unwrap();
    // Replay the queued chunk releases the way `gc` would: if the copy's `refcount += 1` had not
    // been recorded, this would delete the chunk rows and the survivors would stop reading.
    store.gc(0).unwrap();

    let surface = &big[..];
    for path in ["/Assets/Copy1.bin", "/Assets/Copy2.bin"] {
        let node = backend
            .create_or_open(&OpsPath::new(path.as_bytes()), fs_semantics::disposition::Disposition::Open)
            .unwrap();
        assert_eq!(
            backend.read(node.file_id, 0, node.size as usize).unwrap(),
            surface,
            "{path} must survive the original being removed"
        );
    }
}

#[test]
fn copying_a_directory_copies_the_tree() {
    let (_tmp, store, big) = fixture("tree");
    let backend = DedupWorkspaceBackend::open(store.clone(), "ws").unwrap();

    let summary = backend
        .copy_bytes(b"Assets", b"AssetsCopy", CopyOptions::default())
        .unwrap();
    assert_eq!(
        summary.dirs, 2,
        "the copied top directory plus its nested `Textures` directory"
    );
    assert!(summary.files >= 3, "Big.bin + Hero.prefab + Textures/a.png");
    assert!(summary.chunk_files >= 1);

    let node = backend
        .create_or_open(
            &OpsPath::new(b"/AssetsCopy/Big.bin"),
            fs_semantics::disposition::Disposition::Open,
        )
        .unwrap();
    assert_eq!(backend.read(node.file_id, 0, big.len()).unwrap(), big);

    let nested = backend
        .create_or_open(
            &OpsPath::new(b"/AssetsCopy/Textures/a.png"),
            fs_semantics::disposition::Disposition::Open,
        )
        .unwrap();
    assert_eq!(nested.size, 4096);
}

#[test]
fn copying_into_an_existing_directory_keeps_the_source_name() {
    let (_tmp, store, big) = fixture("into");
    let backend = DedupWorkspaceBackend::open(store.clone(), "ws").unwrap();

    // `Assets/Textures` already exists, so `cp Assets/Big.bin Assets/Textures` lands at
    // `Assets/Textures/Big.bin` — the shell's behaviour, not a replaced directory.
    let summary = backend
        .copy_bytes(b"Assets/Big.bin", b"Assets/Textures", CopyOptions::default())
        .unwrap();
    assert_eq!(summary.files, 1);
    assert_eq!(summary.dirs, 0);

    let node = backend
        .create_or_open(
            &OpsPath::new(b"/Assets/Textures/Big.bin"),
            fs_semantics::disposition::Disposition::Open,
        )
        .unwrap();
    assert_eq!(backend.read(node.file_id, 0, big.len()).unwrap(), big);
    // The destination directory itself is still a directory, not a replaced file.
    backend.open_dir(&OpsPath::new(b"/Assets/Textures")).unwrap();
}

#[test]
fn an_existing_destination_is_refused_and_left_alone() {
    let (_tmp, store, _big) = fixture("exists");
    let backend = DedupWorkspaceBackend::open(store.clone(), "ws").unwrap();

    // `cp` never replaces: an existing destination is an error, not a silent skip.
    let err = backend
        .copy_bytes(b"Assets/Big.bin", b"Assets/Hero.prefab", CopyOptions::default())
        .unwrap_err();
    assert!(
        matches!(err, fs_dedup::Error::AlreadyExists(_)),
        "expected AlreadyExists, got {err:?}"
    );

    let hero = backend
        .create_or_open(
            &OpsPath::new(b"/Assets/Hero.prefab"),
            fs_semantics::disposition::Disposition::Open,
        )
        .unwrap();
    assert_eq!(
        backend.read(hero.file_id, 0, hero.size as usize).unwrap(),
        b"hero-v1",
        "the refused destination must keep its own bytes"
    );
}

#[test]
fn copying_a_directory_into_itself_is_refused_unless_allowed() {
    let (_tmp, store, _big) = fixture("self");
    let backend = DedupWorkspaceBackend::open(store.clone(), "ws").unwrap();

    let refused = backend.copy_bytes(b"Assets", b"Assets/Nested", CopyOptions::default());
    assert!(refused.is_err(), "a copy into its own subtree must be refused");

    let refused_self = backend.copy_bytes(b"Assets", b"Assets", CopyOptions::default());
    assert!(refused_self.is_err(), "copying an entry onto itself must be refused");
}

#[test]
fn copying_an_absent_source_reports_not_found() {
    let (_tmp, store, _big) = fixture("missing");
    let backend = DedupWorkspaceBackend::open(store.clone(), "ws").unwrap();
    let err = backend
        .copy_bytes(b"Assets/Nope.bin", b"Assets/Nope2.bin", CopyOptions::default())
        .unwrap_err();
    assert!(
        matches!(err, fs_dedup::Error::NotFound(_)),
        "expected NotFound, got {err:?}"
    );
}

#[test]
fn copying_an_overlay_file_copies_its_bytes_and_leaves_the_source_untouched() {
    let (_tmp, store, _big) = fixture("overlay");
    let backend = DedupWorkspaceBackend::open(store.clone(), "ws").unwrap();

    // Create a file through the mount so it lives in the overlay (never deduped).
    let created = backend
        .create_or_open(
            &OpsPath::new(b"/Assets/Fresh.txt"),
            fs_semantics::disposition::Disposition::Create,
        )
        .unwrap();
    backend.write(created.file_id, 0, b"fresh-bytes").unwrap();
    backend.flush_file(created.file_id).unwrap();

    let summary = backend
        .copy_bytes(b"Assets/Fresh.txt", b"Assets/Fresh.copy.txt", CopyOptions::default())
        .unwrap();
    assert_eq!(summary.files, 1);
    assert_eq!(summary.chunk_files, 0, "an overlay source is not manifest-shared");
    assert_eq!(summary.overlay_bytes, 11);

    // Writing to the copy must not affect the source (overlay files are never shared).
    let copy = backend
        .create_or_open(
            &OpsPath::new(b"/Assets/Fresh.copy.txt"),
            fs_semantics::disposition::Disposition::Open,
        )
        .unwrap();
    backend.write(copy.file_id, 0, b"FRESH").unwrap();
    let source = backend
        .create_or_open(
            &OpsPath::new(b"/Assets/Fresh.txt"),
            fs_semantics::disposition::Disposition::Open,
        )
        .unwrap();
    assert_eq!(
        backend.read(source.file_id, 0, source.size as usize).unwrap(),
        b"fresh-bytes"
    );
}

#[test]
fn repeated_copies_do_not_grow_the_store() {
    let (_tmp, store, _big) = fixture("nogrow");
    let backend = DedupWorkspaceBackend::open(store.clone(), "ws").unwrap();
    let before = backend.store().stats().unwrap();

    for i in 0..5 {
        let dst = format!("Assets/Copy{i}.bin");
        let summary = backend
            .copy_bytes(b"Assets/Big.bin", dst.as_bytes(), CopyOptions::default())
            .unwrap();
        assert_eq!(summary.overlay_bytes, 0);
    }

    let after = backend.store().stats().unwrap();
    assert_eq!(
        after.unique_chunks, before.unique_chunks,
        "five copies must not add a single chunk"
    );
    assert_eq!(after.unique_raw_bytes, before.unique_raw_bytes);
    assert_eq!(
        after.pack_disk_bytes, before.pack_disk_bytes,
        "five manifest-sharing copies must not grow the packs"
    );
}