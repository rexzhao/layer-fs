import { Channel, invoke } from "@tauri-apps/api/core";
import { open } from "@tauri-apps/plugin-dialog";
import type {
  ActiveMountInfo,
  AppConfig,
  BootstrapPayload,
  CacheAction,
  RuntimeStats,
  CopyProgress,
  CopyResult,
  DedupResult,
  DeleteProgress,
  DeleteResult,
  StoreDirEntry,
  FilterTestResult,
  FsckSummary,
  GcSummary,
  ImportProgressEvent,
  ImportSummary,
  InstallWinfspResult,
  LogFileItem,
  MountPrefs,
  StoreConfig,
  StoreOverview,
  StoreSettingsMeta,
  SubtreeSummary,
  UnityPresets,
  VcsInfo,
} from "./types";

export const api = {
  getBootstrap: () => invoke<BootstrapPayload>("get_bootstrap"),
  refreshMounts: () => invoke<[ActiveMountInfo[], string[]]>("refresh_mounts"),
  previewStoreUpgrade: (path: string) => invoke<string | null>("preview_store_upgrade", { path }),
  upgradeStore: (path: string) => invoke<void>("upgrade_store", { path }),
  addExistingStore: (path: string, name?: string, mountPoint?: string) =>
    invoke<AppConfig>("add_existing_store", {
      path,
      name: name || null,
      mountPoint: mountPoint || null,
    }),
  initNewStore: (params: {
    path: string;
    name?: string;
    mountPoint?: string;
    codec: string;
    packSizeMb: number;
    unityPreset: boolean;
  }) =>
    invoke<AppConfig>("init_new_store", {
      path: params.path,
      name: params.name || null,
      mountPoint: params.mountPoint || null,
      codec: params.codec,
      packSizeMb: params.packSizeMb,
      unityPreset: params.unityPreset,
    }),
  removeStoreFromList: (storeId: string) =>
    invoke<AppConfig>("remove_store_from_list", { storeId }),
  selectStore: (storeId: string) => invoke<AppConfig>("select_store", { storeId }),
  updateStoreEntry: (params: {
    storeId: string;
    name?: string;
    activeWorkspace?: string;
    mountPrefs?: MountPrefs;
  }) =>
    invoke<AppConfig>("update_store_entry", {
      storeId: params.storeId,
      name: params.name ?? null,
      activeWorkspace: params.activeWorkspace ?? null,
      mountPrefs: params.mountPrefs ?? null,
    }),
  setDedupfsExe: (exePath: string | null) =>
    invoke<[AppConfig, string | null]>("set_dedupfs_exe", { exePath }),

  getStoreSettingsMeta: (storeId: string) =>
    invoke<StoreSettingsMeta>("get_store_settings_meta", { storeId }),
  getStoreOverview: (storeId: string) =>
    invoke<StoreOverview>("get_store_overview", { storeId }),

  mountStore: (storeId: string, mountPoint?: string, fastRead?: boolean) =>
    invoke<[string, ActiveMountInfo[]]>("mount_store", {
      storeId,
      mountPoint: mountPoint ?? null,
      fastRead: fastRead ?? null,
    }),
  unmountPoint: (mountPoint: string, force: boolean) =>
    invoke<[string, ActiveMountInfo[]]>("unmount_point", { mountPoint, force }),

  listStoreEntries: (storeId: string, relPath: string) =>
    invoke<StoreDirEntry[]>("list_store_entries", { storeId, relPath }),
  detectDirectoryVcs: (storeId: string, pid: number, paths: string[]) =>
    invoke<(VcsInfo | null)[]>("detect_directory_vcs", { storeId, pid, paths }),
  getSubtreeSummary: (storeId: string, relPath: string) =>
    invoke<SubtreeSummary>("get_subtree_summary", { storeId, relPath }),
  checkStorePath: (storeId: string, relPath: string) =>
    invoke<boolean | null>("check_store_path", { storeId, relPath }),
  copyStorePath: (params: {
    storeId: string;
    src: string;
    dst: string;
    into: boolean;
    keepGoing: boolean;
  }, onProgress: (p: CopyProgress) => void) => {
    const channel = new Channel<CopyProgress>();
    channel.onmessage = onProgress;
    return invoke<CopyResult>("copy_store_path", { ...params, onProgress: channel })
      .finally(() => { channel.onmessage = () => {}; });
  },
  renameStorePath: (storeId: string, workspace: string, pid: number | null, entry: StoreDirEntry, newName: string) =>
    invoke<void>("rename_store_path", { storeId, workspace, pid, relPath: entry.rel_path, inode: entry.inode, newName }),
  deleteStorePath: (storeId: string, relPath: string, onProgress: (p: DeleteProgress) => void) => {
    const channel = new Channel<DeleteProgress>();
    channel.onmessage = onProgress;
    return invoke<DeleteResult>("delete_store_path", { storeId, relPath, onProgress: channel })
      .finally(() => { channel.onmessage = () => {}; });
  },

  listVcsBranches: (osPath: string, kind: string) =>
    invoke<string[]>("list_vcs_branches", { osPath, kind }),
  switchVcsBranch: (osPath: string, kind: string, target: string, createNew: boolean) =>
    invoke<[string, VcsInfo | null]>("switch_vcs_branch", {
      osPath,
      kind,
      target,
      createNew,
    }),

  manageCache: (storeId: string, pid: number, action: CacheAction) =>
    invoke<RuntimeStats["cache"]>("manage_cache", { storeId, pid, action }),
  runDedup: (storeId: string, idleSecs: number) =>
    invoke<DedupResult>("run_dedup", { storeId, idleSecs }),
  runGc: (storeId: string, threshold: number) =>
    invoke<GcSummary>("run_gc", { storeId, threshold }),
  runFsck: (storeId: string, fix: boolean, verifyPacks: boolean) =>
    invoke<FsckSummary>("run_fsck", { storeId, fix, verifyPacks }),
  cancelImport: (storeId: string, jobId: string) =>
    invoke<boolean>("cancel_import", { storeId, jobId }),
  runImport: (
    params: {
      storeId: string;
      sourceDir: string;
      jobId: string;
      streamPinned: boolean;
      targetPath?: string;
      update: boolean;
      extraExcludes: string[];
      threads?: number;
    },
    onProgress: (ev: ImportProgressEvent) => void,
  ) => {
    const channel = new Channel<ImportProgressEvent>();
    channel.onmessage = onProgress;
    return invoke<ImportSummary>("run_import", {
      storeId: params.storeId,
      sourceDir: params.sourceDir,
      jobId: params.jobId,
      streamPinned: params.streamPinned,
      targetPath: params.targetPath || null,
      update: params.update,
      extraExcludes: params.extraExcludes,
      threads: params.threads ?? null,
      onProgress: channel,
    });
  },

  updateStoreConfig: (params: {
    storeId: string;
    importExclude: string[];
    noDedup: string[];
    verifyReads: boolean;
  }) => invoke<StoreConfig>("update_store_config", params),
  getUnityPresets: () => invoke<UnityPresets>("get_unity_presets"),
  testFilterPath: (importExclude: string[], noDedup: string[], samplePath: string) =>
    invoke<FilterTestResult>("test_filter_path", {
      importExclude,
      noDedup,
      samplePath,
    }),

  listStoreLogs: (storeId: string) => invoke<LogFileItem[]>("list_store_logs", { storeId }),
  readLogTail: (storeId: string, logPath: string, maxBytes?: number) =>
    invoke<string>("read_log_tail", { storeId, logPath, maxBytes: maxBytes ?? null }),

  openInExplorer: (path: string) => invoke<void>("open_in_explorer", { path }),
  openInTerminal: (path: string) => invoke<void>("open_in_terminal", { path }),
  checkWinfsp: () => invoke<boolean>("check_winfsp"),
  installWinfsp: (localMsiPath?: string) =>
    invoke<InstallWinfspResult>("install_winfsp", { localMsiPath: localMsiPath || null }),
  latestReleaseRedirect: () => invoke<string>("latest_release_redirect"),
  downloadUpdate: (tag: string) => invoke<void>("download_update", { tag }),
  applyUpdate: (version: string) => invoke<void>("apply_update", { version }),
  confirmUpdate: () => invoke<void>("confirm_update"),
  openUrl: (url: string) => invoke<void>("open_url", { url }),
  restartExplorer: () => invoke<void>("restart_explorer"),

  pickFolder: async (title: string): Promise<string | null> => {
    const res = await open({ directory: true, multiple: false, title });
    return typeof res === "string" ? res : null;
  },
  pickExe: async (title: string): Promise<string | null> => {
    const res = await open({
      directory: false,
      multiple: false,
      title,
      filters: [{ name: "Executable", extensions: ["exe"] }],
    });
    return typeof res === "string" ? res : null;
  },
  pickMsi: async (title: string): Promise<string | null> => {
    const res = await open({
      directory: false,
      multiple: false,
      title,
      filters: [{ name: "Windows Installer", extensions: ["msi"] }],
    });
    return typeof res === "string" ? res : null;
  },
};

export function fmtBytes(bytes: number): string {
  if (!Number.isFinite(bytes) || bytes <= 0) return "0 B";
  const units = ["B", "KiB", "MiB", "GiB", "TiB"];
  let idx = 0;
  let val = bytes;
  while (val >= 1024 && idx < units.length - 1) {
    val /= 1024;
    idx += 1;
  }
  return idx === 0 ? `${Math.round(val)} B` : `${val.toFixed(val >= 100 ? 0 : val >= 10 ? 1 : 2)} ${units[idx]}`;
}

export function fmtNum(n: number): string {
  return n.toLocaleString("zh-CN");
}

export function normPathKey(p: string): string {
  return p
    .replace(/^\\\\\?\\/, "")
    .replace(/\//g, "\\")
    .replace(/\\+$/, "")
    .toLowerCase();
}

/** Uppercases bare drive letters (`z:` -> `Z:`) while preserving exact casing for directory / UNC mount paths. */
export function formatMountPoint(mp: string): string {
  const trimmed = mp.trim();
  if (/^[a-zA-Z]:$/.test(trimmed)) {
    return trimmed.toUpperCase();
  }
  return trimmed;
}

/** Case-insensitive comparison key for mount points. */
export function mountPointKey(mp: string): string {
  return mp.trim().replace(/\//g, "\\").replace(/\\+$/, "").toLowerCase();
}

/** Deduplicates mount point options case-insensitively while preserving the first occurrence's exact casing. */
export function buildMountPointOptions(
  priority: (string | null | undefined)[],
  freeDrives: string[],
): string[] {
  const seen = new Set<string>();
  const customPaths: string[] = [];
  const driveLetters: string[] = [];

  const push = (raw: string | null | undefined) => {
    if (!raw) return;
    const formatted = formatMountPoint(raw);
    if (!formatted) return;
    const key = mountPointKey(formatted);
    if (seen.has(key)) return;
    seen.add(key);
    if (/^[A-Z]:$/.test(formatted)) {
      driveLetters.push(formatted);
    } else {
      customPaths.push(formatted);
    }
  };

  for (const item of priority) push(item);
  for (const d of freeDrives) push(d);

  driveLetters.sort().reverse();
  return [...customPaths, ...driveLetters];
}

export function errorMessage(err: unknown): string {
  if (typeof err === "string") return err;
  if (err && typeof err === "object" && "message" in err) {
    return String((err as { message: unknown }).message);
  }
  return String(err);
}
