export type StoreTab = "drive" | "storage" | "settings";

export interface MountPrefs {
  autoMount?: boolean;
  mountPoint: string;
  net: boolean;
  mountMode?: import("./mountMode").MountMode | null;
  uncPrefix: string | null;
  cacheMb: number;
  dedupIntervalSecs: number;
  dedupIdleSecs: number;
  fastRead: boolean;
  autoGc?: boolean | null;
  metaMode: "sqlite" | "resident";
}

export interface StoreEntry {
  id: string;
  name: string;
  path: string;
  activeWorkspace: string;
  mountPrefs: MountPrefs;
}

export interface AppConfig {
  stores: StoreEntry[];
  selectedStoreId: string | null;
  dedupfsExeOverride: string | null;
}

export type MountTask = "启动中" | "卸载中" | "正在回收空间";
export type CacheAction = "clear" | "trim-handles" | { resize: number };

export interface RuntimeStats {
  uptime_secs: number;
  open_files: number;
  open_dirs: number;
  handles?: {
    refs_acquired: number;
    refs_released: number;
    live_refs: number;
    cleanups: number;
    stale_releases: number;
    pack_readers: number;
  };
  cache: { pack_readers?: number; bytes: number; limit: number; hits: number; misses: number; evictions: number };
  dirty_inodes: number;
  dirty_logical_bytes: number | null;
  overlay: [number, number] | null;
  wal_bytes: number | null;
  checkpoint_pending: boolean;
  dedup_running: boolean;
  maintenance: {
    auto_gc?: {
      last_check: number | null;
      pending_packs: number;
      pending_bytes: number;
      deleted_packs: number;
      reclaimed_bytes: number;
      deferred: boolean;
    } | null;
    flush: [number, boolean] | null;
    checkpoint: [number, boolean] | null;
    dedup: [number, number, DedupSummary | null] | null;
    errors: number;
    last_error: [number, string] | null;
  };
}

export interface ActiveMountInfo {
  mount_mode?: import("./mountMode").MountMode | null;
  runtime: RuntimeStats | null;
  responsive: boolean;
  meta_mode: MountPrefs["metaMode"];
  resident: {
    inodes: number;
    index_bytes: number;
    name_bytes: number;
    invalid_inodes: number;
    invalid_dirs: number;
    invalid_chunks: number;
    hits: number;
    fallbacks: number;
    load_ms: number;
  } | null;
  pid: number;
  store: string;
  workspace: string;
  mount_point: string;
  pipe_name: string;
  log_path: string;
  prev_log_path: string;
}

export interface UpdateNotice {
  version: string;
  mounts: string[];
}

export interface BootstrapPayload {
  startupError: string | null;
  startupReport: string;
  config: AppConfig;
  activeMounts: ActiveMountInfo[];
  winfspReady: boolean;
  dedupfsExe: string | null;
  availableDriveLetters: string[];
  updateNotice: UpdateNotice | null;
}

export interface StoreConfig {
  version: number;
  codec: "zstd1" | "lz4" | "none" | string;
  pack_target_bytes: number;
  volume_size_bytes: number;
  import_exclude: string[];
  no_dedup: string[];
  verify_reads: boolean;
}

interface PackGroup {
  packs: number;
  live_bytes: number;
  dead_bytes: number;
}

export interface StoreStats {
  fragmentation: { buckets: PackGroup[]; candidates: PackGroup; best: PackGroup };
  workspaces: number;
  total_files: number;
  total_logical_bytes: number;
  overlay_files: number;
  overlay_bytes: number;
  unique_chunks: number;
  unique_raw_bytes: number;
  stored_chunk_bytes: number;
  pack_count: number;
  pack_disk_bytes: number;
  pack_dead_bytes: number;
  empty_packs: number;
  empty_pack_bytes: number;
  meta_db_bytes: number;
}

export interface WorkspaceInfo {
  ws_id: number;
  name: string;
  root_inode: number;
  created_ns: number;
  files: number;
  dirs: number;
  logical_bytes: number;
  overlay_files: number;
  overlay_bytes: number;
}

export interface StoreOverview {
  stats: StoreStats;
  config: StoreConfig;
  workspaces: WorkspaceInfo[];
  activeMount: ActiveMountInfo | null;
}

export interface StoreSettingsMeta {
  config: StoreConfig;
  workspaceNames: string[];
}

export interface StoreDirEntry {
  inode: string;
  vcs_candidate: boolean;
  name: string;
  rel_path: string;
  is_dir: boolean;
  size: number;
  storage_mode: number;
  modified_ns: number;
}

export interface VcsInfo {
  kind: "git" | "svn" | string;
  branch: string;
  repoRootUrl: string | null;
  currentUrl: string | null;
}

export interface SubtreeSummary {
  root_is_dir: boolean;
  files: number;
  dirs: number;
  logical_bytes: number;
  overlay_files: number;
  overlay_bytes: number;
}

export interface CopyProgress {
  files: number;
  dirs: number | null;
  overlay_bytes: number;
  finalizing: boolean;
}

export interface CopyResult {
  mode: "live" | "offline" | string;
  elapsedSecs: number;
  summaryText: string;
  details: string[];
  dstMountedPath: string | null;
  vcs: VcsInfo | null;
}

export interface DeleteProgress {
  phase: "scan" | "directories" | "references" | "chunks" | "inodes" | "commit" | "cleanup" | "legacy";
  done: number;
  total: number;
}

export interface DeleteResult {
  mode: "live" | "offline" | string;
  elapsedSecs: number;
  summaryText: string;
}

export interface DedupSummary {
  scanned: number;
  candidate_scan_us: number;
  commit_wait_us: number;
  deduped_files: number;
  skipped_busy: number;
  skipped_changed: number;
  skipped_filtered: number;
  raw_bytes: number;
  new_unique_bytes: number;
  stored_bytes: number;
  reclaimed_overlay_bytes: number;
}

export interface DedupResult {
  mode: "live" | "offline" | string;
  message: string;
  summary: DedupSummary | null;
}

export interface GcSummary {
  deleted_empty_packs: number;
  compacted_packs: number;
  moved_chunks: number;
  reclaimed_disk_bytes: number;
  skipped_corrupt_packs: number;
}

export interface FsckSummary {
  files_scanned: number;
  chunk_refs_counted: number;
  total_chunks: number;
  missing_chunks: number;
  mismatched_refcounts: number;
  orphan_chunks: number;
  pack_accounting_diffs: number;
  pack_accounting_fixed: number;
  verified_chunks: number;
  corrupt_chunks: number;
  fixed: boolean;
}

export interface ImportProgress {
  pipeline: {
    stage: "prepare" | "scan" | "drain" | "sync_pack" | "sync_overlay" | "finalize";
    scanned: number;
    active: number;
    copying: number;
    chunk_bytes: number;
    copied_bytes: number;
    packed_bytes: number;
    committed: number;
    synced: number;
    oldest_secs: number;
    oldest_inode: number;
    idle_secs: number;
  };
  files: number;
  unchanged_files: number;
  updated_files: number;
  removed_entries: number;
  excluded_entries: number;
  dirs: number;
  logical_bytes: number;
  new_unique_bytes: number;
  stored_bytes: number;
  overlay_pinned_files: number;
  errors: number;
}

export interface ImportProgressEvent {
  elapsedSecs: number;
  mbPerSec: number;
  progress: ImportProgress;
}

export interface ImportSummary {
  workspace: string;
  ws_id: number;
  files: number;
  unchanged_files: number;
  updated_files: number;
  removed_entries: number;
  excluded_entries: number;
  dirs: number;
  logical_bytes: number;
  new_unique_chunks: number;
  new_unique_bytes: number;
  stored_bytes: number;
  overlay_pinned_files: number;
  errors: number;
  elapsed_secs: number;
}

export interface UnityPresets {
  importExclude: string[];
  noDedup: string[];
}

export interface FilterTestResult {
  excluded: boolean;
  matchedExclude: string[];
  noDedup: boolean;
  matchedNoDedup: string[];
  hotDbPinned: boolean;
}

export interface LogFileItem {
  name: string;
  path: string;
  sizeBytes: number;
  isPrev: boolean;
}

export interface InstallWinfspResult {
  installed: boolean;
  method: string;
  message: string;
}
