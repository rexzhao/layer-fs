import { RuntimePanel } from "../components/RuntimePanel";
import { useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import { renameSelectionEnd, filterEntries, probeBranches, probePaths, rowHeight, visibleRange } from "../directory";
import {
  Check,
  ChevronDown,
  ChevronRight,
  Copy,
  Download,
  File,
  Folder,
  FolderOpen,
  GitBranch,
  HardDrive,
  Loader2,
  Pencil,
  Power,
  RefreshCw,
  Search,
  Terminal,
  Trash2,
  X,
} from "lucide-react";
import { api, errorMessage, fmtBytes, fmtNum } from "../api";
import { modeNames, modeOf, withMode, type MountMode } from "../mountMode";
import { CopyModal } from "../components/CopyModal";
import { DeleteModal } from "../components/DeleteModal";
import { ImportModal } from "../components/ImportModal";
import type {
  ActiveMountInfo,
  AppConfig,
  VcsInfo,
  StoreDirEntry,
  StoreEntry,
  SubtreeSummary,
} from "../types";

interface Props {
  store: StoreEntry;
  activeMount: ActiveMountInfo | null;
  availableDriveLetters: string[];
  winfspReady: boolean;
  dedupfsExe: string | null;
  onMountTask: (label: import("../types").MountTask | null) => void;
  onMountsChanged: () => Promise<void>;
  onConfigUpdated: (config: AppConfig) => void;
  onToast: (msg: string, kind?: "ok" | "err") => void;
}

export function DriveView({
  store,
  activeMount,
  availableDriveLetters,
  winfspReady,
  dedupfsExe,
  onMountTask,
  onMountsChanged,
  onConfigUpdated,
  onToast,
}: Props) {
  // Mount point is configured on the settings page; mounting uses the saved value.
  const mountPoint = (store.mountPrefs.mountPoint || availableDriveLetters[0] || "Z:").trim();
  const [mode, setMode] = useState<MountMode>(() => modeOf(store.mountPrefs));
  const [mounting, setMounting] = useState(false);
  const [unmounting, setUnmounting] = useState(false);
  const [forceUnmountOffer, setForceUnmountOffer] = useState<{ pid: number; message: string } | null>(null);

  const [relPath, setRelPath] = useState("");
  const [entries, setEntries] = useState<StoreDirEntry[]>([]);
  const listingId = useRef(0);
  const list = useRef<HTMLDivElement>(null);
  const [scrollTop, setScrollTop] = useState(0);
  const [height, setHeight] = useState(0);
  const [probing, setProbing] = useState(false);
  const [probeError, setProbeError] = useState("");
  const [branchVersion, setBranchVersion] = useState(0);
  const branches = useMemo(() => new Map<string, VcsInfo | null>(), [entries, activeMount?.pid]);
  const [loadingEntries, setLoadingEntries] = useState(false);
  const [listError, setListError] = useState<string | null>(null);
  const [editing, setEditing] = useState<StoreDirEntry | null>(null);
  const [renaming, setRenaming] = useState(false);
  const nameInput = useRef<HTMLInputElement>(null);
  const [search, setSearch] = useState("");

  // On-demand subtree summaries keyed by rel_path
  const [summaries, setSummaries] = useState<Record<string, SubtreeSummary>>({});
  const [loadingSummaryPath, setLoadingSummaryPath] = useState<string | null>(null);

  // Modals
  const [copySrc, setCopySrc] = useState<string | null>(null);
  const [deleteTarget, setDeleteTarget] = useState<StoreDirEntry | null>(null);
  const [importTarget, setImportTarget] = useState<{ path: string; update: boolean } | null>(null);

  useEffect(() => {
    setRelPath("");
    setSearch("");
    setSummaries({});
    setForceUnmountOffer(null);
  }, [store.id]);

  const loadEntries = async (targetRel = relPath) => {
    const id = ++listingId.current;
    setEditing(null);
    setLoadingEntries(true);
    setEntries([]);
    setSummaries({});
    setProbeError("");
    setListError(null);
    try {
      const items = await api.listStoreEntries(store.id, targetRel);
      if (id === listingId.current) setEntries(items);
    } catch (e) {
      if (id !== listingId.current) return;
      setListError(errorMessage(e));
    } finally {
      if (id === listingId.current) setLoadingEntries(false);
    }
  };

  useEffect(() => {
    void loadEntries(relPath);
    return () => { listingId.current++; };
  }, [store.id, store.activeWorkspace, relPath, activeMount?.pid]);

  useLayoutEffect(() => {
    const el = list.current!;
    const observer = new ResizeObserver(() => setHeight(el.clientHeight));
    observer.observe(el);
    setHeight(el.clientHeight);
    return () => observer.disconnect();
  }, []);

  useLayoutEffect(() => {
    list.current!.scrollTop = 0;
    setScrollTop(0);
  }, [entries, search]);

  const breadcrumbs = useMemo(() => {
    if (!relPath) return [];
    const parts = relPath.split("/").filter(Boolean);
    return parts.map((name, idx) => ({
      name,
      rel: parts.slice(0, idx + 1).join("/"),
    }));
  }, [relPath]);

  const filteredEntries = useMemo(
    () => filterEntries(entries, search, branches),
    [entries, search, branches, branchVersion],
  );
  const { start, end } = visibleRange(filteredEntries.length, scrollTop, height);
  const searching = Boolean(search.trim());
  const probeStart = searching ? 0 : start;
  const probeEnd = searching ? entries.length : end;
  const mountPid = activeMount?.responsive ? activeMount.pid : null;

  useEffect(() => {
    const paths = mountPid ? probePaths(entries, probeStart, probeEnd, branches) : [];
    setProbing(paths.length > 0);
    if (!mountPid || !paths.length) return;
    const controller = new AbortController();
    const { signal } = controller;
    // Let the names paint first and coalesce fast scrolling.
    const timer = setTimeout(() => {
      void probeBranches(paths, batch => api.detectDirectoryVcs(store.id, mountPid, batch),
        branches, signal, () => setBranchVersion(v => v + 1))
        .catch(e => { if (!signal.aborted) setProbeError(errorMessage(e)); })
        .finally(() => { if (!signal.aborted) setProbing(false); });
    }, 75);
    return () => {
      clearTimeout(timer);
      controller.abort();
    };
  }, [entries, branches, store.id, mountPid, probeStart, probeEnd]);

  const canRename = !mounting && !unmounting && !renaming && (!activeMount || activeMount.responsive);

  useLayoutEffect(() => {
    if (!editing || renaming) return;
    nameInput.current?.focus();
    nameInput.current?.setSelectionRange(0, renameSelectionEnd(editing));
  }, [editing, renaming]);

  const submitRename = async (entry: StoreDirEntry, name: string) => {
    if (!canRename) return;
    if (name === entry.name) return setEditing(null);
    const listing = listingId.current;
    const start = performance.now();
    setRenaming(true);
    try {
      await api.renameStorePath(store.id, activeMount?.workspace ?? store.activeWorkspace, mountPid, entry, name);
      onToast(`已改名为 ${name}（${Math.round(performance.now() - start)} ms）`);
      if (listing === listingId.current) void loadEntries(relPath);
    } catch (e) {
      onToast(errorMessage(e), "err");
    } finally {
      setRenaming(false);
    }
  };

  const handleMount = async () => {
    onMountTask("启动中");
    setMounting(true);
    setForceUnmountOffer(null);
    try {
      const point = mountPoint;
      if (mode !== store.mountPrefs.mountMode) {
        const mountPrefs = withMode(store.mountPrefs, mode);
        onConfigUpdated(await api.updateStoreEntry({ storeId: store.id, mountPrefs }));
      }
      const [summary] = await api.mountStore(store.id, point);
      await onMountsChanged();
      onToast(`已挂载 ${point}（${summary}）`);
    } catch (e) {
      onToast(errorMessage(e), "err");
    } finally {
      onMountTask(null);
      setMounting(false);
    }
  };

  const handleUnmount = async (force: boolean) => {
    if (!activeMount) return;
    onMountTask("卸载中");
    setUnmounting(true);
    setForceUnmountOffer(null);
    try {
      await api.unmountPoint(activeMount.mount_point, force);
      onToast(`已卸载 ${activeMount.mount_point}`);
    } catch (e) {
      const msg = errorMessage(e);
      if (!force && /^[1-9]\d* open file handle\(s\); close files or pass --force$/.test(msg)) {
        setForceUnmountOffer({ pid: activeMount.pid, message: msg });
      } else {
        onToast(msg, "err");
      }
    } finally {
      await onMountsChanged();
      onMountTask(null);
      setUnmounting(false);
    }
  };

  const loadFolderStats = async (folderRelPath: string) => {
    setLoadingSummaryPath(folderRelPath);
    try {
      const s = await api.getSubtreeSummary(store.id, folderRelPath);
      setSummaries((prev) => ({ ...prev, [folderRelPath]: s }));
    } catch (e) {
      onToast(errorMessage(e), "err");
    } finally {
      setLoadingSummaryPath(null);
    }
  };

  const mountedRootPath = activeMount
    ? activeMount.mount_point.endsWith(":")
      ? `${activeMount.mount_point}\\`
      : activeMount.mount_point
    : null;

  return (
    <div className="h-full flex flex-col overflow-hidden">
      {/* Top Mount Control Bar */}
      <div className="px-6 py-4 bg-white border-b border-slate-200 space-y-3">
        <div className="flex flex-wrap items-center justify-between gap-3">
          <div className="flex items-center gap-3 min-w-0">
            <div
              className={`w-9 h-9 rounded-lg flex items-center justify-center shrink-0 ${
                activeMount
                  ? "bg-emerald-100 text-emerald-700"
                  : "bg-slate-100 text-slate-500"
              }`}
            >
              <HardDrive className="w-5 h-5" />
            </div>
            <div className="min-w-0">
              <div className="flex items-center gap-2">
                <h1 className="text-base font-semibold text-slate-900 truncate">{store.name}</h1>
                {activeMount && !activeMount.responsive ? (
                  <button onClick={onMountsChanged} className="text-xs text-amber-700">
                    {activeMount.mount_point} 服务未响应 · 点击重试
                  </button>
                ) : activeMount ? (
                  <span className="inline-flex items-center gap-1.5 px-2.5 py-0.5 rounded-full text-xs font-medium bg-emerald-50 text-emerald-700 border border-emerald-200">
                    <span className="w-1.5 h-1.5 rounded-full bg-emerald-500" />
                    已挂载 · {activeMount.mount_point}
                    {activeMount.mount_mode && " · " + modeNames[activeMount.mount_mode]} · {activeMount.meta_mode === "resident" ? "常驻" : "SQLite"}
                  </span>
                ) : (
                  <span className="inline-flex items-center gap-1.5 px-2.5 py-0.5 rounded-full text-xs font-medium bg-slate-100 text-slate-600">
                    <span className="w-1.5 h-1.5 rounded-full bg-slate-400" />
                    未挂载 · {store.mountPrefs.metaMode === "resident" ? "常驻" : "SQLite"}
                  </span>
                )}
              </div>
              <div className="text-xs text-slate-500 font-mono truncate">{store.path}</div>
              {activeMount?.resident && (
                <div className="text-xs text-slate-500 mt-1">
                  加载 {fmtNum(activeMount.resident.inodes)} 个节点用时 {activeMount.resident.load_ms} ms
                  {" · "}索引 {fmtBytes(activeMount.resident.index_bytes)} · 名称缓存 {fmtBytes(activeMount.resident.name_bytes)}
                  <br />
                  命中 {fmtNum(activeMount.resident.hits)} · 回退 {fmtNum(activeMount.resident.fallbacks)}
                  {" · "}失效节点 {fmtNum(activeMount.resident.invalid_inodes)} · 目录 {fmtNum(activeMount.resident.invalid_dirs)} · 块 {fmtNum(activeMount.resident.invalid_chunks)}
                </div>
              )}
            </div>
          </div>

          {/* Right mount / unmount actions */}
          <div className="flex items-center gap-2 flex-wrap">
            {activeMount ? (
              <>
                <button
                  disabled={!activeMount.responsive}
                  onClick={() => mountedRootPath && api.openInExplorer(mountedRootPath)}
                  className="flex items-center gap-1.5 px-3 py-1.5 rounded-lg border border-slate-300 bg-white text-xs font-medium text-slate-700 hover:bg-slate-50"
                >
                  <FolderOpen className="w-3.5 h-3.5" />
                  打开 {activeMount.mount_point}
                </button>
                <button
                  disabled={!activeMount.responsive}
                  onClick={() => mountedRootPath && api.openInTerminal(mountedRootPath)}
                  className="flex items-center gap-1.5 px-3 py-1.5 rounded-lg border border-slate-300 bg-white text-xs font-medium text-slate-700 hover:bg-slate-50"
                >
                  <Terminal className="w-3.5 h-3.5" />
                  终端
                </button>
                <button
                  onClick={() => handleUnmount(false)}
                  disabled={unmounting || !activeMount.responsive}
                  className="flex items-center gap-1.5 px-3.5 py-1.5 rounded-lg border border-red-200 bg-red-50 text-xs font-medium text-red-700 hover:bg-red-100 disabled:opacity-50"
                >
                  {unmounting ? (
                    <Loader2 className="w-3.5 h-3.5 animate-spin" />
                  ) : (
                    <Power className="w-3.5 h-3.5" />
                  )}
                  卸载
                </button>
              </>
            ) : (
              <>
                <div className="inline-flex items-stretch rounded-lg bg-blue-600 text-white text-xs font-medium">
                  <button
                    onClick={handleMount}
                    title={`挂载到 ${mountPoint}（可在「设置与规则」中修改挂载位置）`}
                    disabled={mounting || !mountPoint || !winfspReady || !dedupfsExe}
                    className="flex items-center gap-1.5 rounded-l-lg pl-3 pr-2.5 py-1.5 hover:bg-blue-700 disabled:opacity-50"
                  >
                    {mounting ? <Loader2 className="w-3.5 h-3.5 animate-spin" /> : <Power className="w-3.5 h-3.5" />}
                    {mounting ? "挂载中…" : "挂载" + modeNames[mode]}
                  </button>
                  <div className="relative flex items-center px-2 rounded-r-lg border-l border-blue-400 hover:bg-blue-700 focus-within:ring-2 focus-within:ring-blue-300">
                    <ChevronDown className="w-3.5 h-3.5" aria-hidden="true" />
                    <select
                      aria-label="选择挂载方式"
                      title="选择挂载方式"
                      value={mode}
                      onChange={(e) => setMode(e.target.value as MountMode)}
                      disabled={mounting}
                      className="absolute inset-0 h-full w-full cursor-pointer opacity-0 text-slate-900"
                    >
                      <option value="disk">本地磁盘</option>
                      <option value="manager">增强本地磁盘（需 UAC）</option>
                      <option value="net">网络磁盘</option>
                    </select>
                  </div>
                </div>
              </>
            )}
          </div>
        </div>

        {!activeMount && mode === "manager" && (
          <p className="text-xs text-slate-600">
            支持 Git LFS 和 pnpm。当前账号须具备管理员权限并以同一账号确认 UAC。盘符全局可见。Node 项目请放在盘符子目录，或挂载到尚不存在的本地目录。
          </p>
        )}
        {activeMount?.responsive && forceUnmountOffer?.pid === activeMount.pid && (
          <div className="flex items-center justify-between gap-3 rounded-lg bg-amber-50 border border-amber-200 px-3.5 py-2 text-xs text-amber-800">
            <span className="truncate">仍有打开的文件，强制卸载可能丢失未保存的写入。{forceUnmountOffer.message}</span>
            <button
              onClick={() => handleUnmount(true)}
              className="shrink-0 px-3 py-1 rounded-md bg-red-600 text-white font-medium hover:bg-red-700"
            >
              强制卸载 (--force)
            </button>
          </div>
        )}
      </div>

      {activeMount?.runtime && <RuntimePanel key={activeMount.pid} stats={activeMount.runtime} />}

      {/* Directory Toolbar */}
      <div className="px-6 py-3 bg-slate-50 border-b border-slate-200 flex flex-wrap items-center justify-between gap-2">
        {/* Breadcrumbs */}
        <div className="flex items-center gap-1 text-xs min-w-0 flex-wrap">
          <button
            onClick={() => setRelPath("")}
            className={`px-2 py-1 rounded hover:bg-slate-200/70 font-medium ${
              relPath === "" ? "text-slate-900 bg-slate-200/60" : "text-slate-600"
            }`}
          >
            {activeMount ? activeMount.mount_point : "根目录"}
          </button>
          {breadcrumbs.map((b) => (
            <div key={b.rel} className="flex items-center gap-1">
              <ChevronRight className="w-3.5 h-3.5 text-slate-400" />
              <button
                onClick={() => setRelPath(b.rel)}
                className={`px-2 py-1 rounded hover:bg-slate-200/70 font-mono ${
                  relPath === b.rel ? "text-slate-900 font-semibold bg-slate-200/60" : "text-slate-600"
                }`}
              >
                {b.name}
              </button>
            </div>
          ))}
        </div>

        {/* Search & primary directory actions */}
        <div className="flex items-center gap-2">
          <div className="relative">
            <Search className="w-3.5 h-3.5 text-slate-400 absolute left-2.5 top-1/2 -translate-y-1/2" />
            <input
              value={search}
              onChange={(e) => setSearch(e.target.value)}
              placeholder="筛选目录或分支..."
              className="w-44 rounded-lg border border-slate-300 bg-white pl-8 pr-2.5 py-1 text-xs focus:outline-none focus:ring-2 focus:ring-blue-500/30 focus:border-blue-500"
            />
          </div>
          <button
            onClick={() => setImportTarget({ path: relPath, update: false })}
            className="flex items-center gap-1.5 px-3 py-1.5 rounded-lg border border-slate-300 bg-white text-xs font-medium text-slate-700 hover:bg-slate-100"
          >
            <Download className="w-3.5 h-3.5" />
            导入外部目录
          </button>
          <button
            onClick={() => loadEntries(relPath)}
            disabled={loadingEntries}
            className="p-1.5 rounded-lg border border-slate-300 bg-white text-slate-600 hover:bg-slate-100"
            title="刷新目录列表"
          >
            <RefreshCw className={`w-3.5 h-3.5 ${loadingEntries ? "animate-spin" : ""}`} />
          </button>
        </div>
      </div>

      {/* Directory Entries List */}
      {(probeError || (searching && probing)) && (
        <div className="px-6 py-1 text-xs text-slate-600" role="status">
          {probeError ? `部分分支信息未加载 · ${probeError}` : "正在搜索其他目录的分支…"}
        </div>
      )}
      <div ref={list} onScroll={e => setScrollTop(e.currentTarget.scrollTop)}
        className="flex-1 overflow-auto px-6 py-4" style={{ overflowAnchor: "none" }}>
        {listError ? (
          <div className="rounded-xl bg-red-50 border border-red-200 p-4 text-xs text-red-700">
            读取目录失败：{listError}
          </div>
        ) : loadingEntries && entries.length === 0 ? (
          <div className="flex items-center justify-center py-20 text-slate-400 text-sm gap-2">
            <Loader2 className="w-4 h-4 animate-spin" />
            加载目录中...
          </div>
        ) : filteredEntries.length === 0 ? (
          <div className="flex flex-col items-center justify-center py-20 text-center space-y-3">
            <div className="w-12 h-12 rounded-2xl bg-slate-100 flex items-center justify-center text-slate-400">
              <Folder className="w-6 h-6" />
            </div>
            <div className="text-sm font-medium text-slate-700">
              {entries.length === 0 ? "当前目录为空" : probing ? "正在检查分支…" : "没有匹配的条目"}
            </div>
            {entries.length === 0 && (
              <div className="text-xs text-slate-500 max-w-md">
                你可以点击右上角「导入外部目录」将现有的 Unity / Unreal 工程导入进来，或挂载后直接写入文件。
              </div>
            )}
          </div>
        ) : (
          <div className="relative" style={{ height: filteredEntries.length * rowHeight }}>
            {filteredEntries.slice(start, end).map((e, offset) => {
              const vcs = branches.get(e.rel_path);
              const osPath = e.is_dir && mountedRootPath
                ? mountedRootPath.replace(/[\\/]+$/, "") + "\\" + e.rel_path.replaceAll("/", "\\")
                : null;
              const sum = summaries[e.rel_path];
              const style = { top: (start + offset) * rowHeight, height: rowHeight - 8 };
              if (editing === e) {
                return (
                  <form key={e.rel_path} style={style}
                    className="absolute inset-x-0 flex items-center gap-2 rounded-xl border border-blue-300 bg-white px-4"
                    onSubmit={event => {
                      event.preventDefault();
                      void submitRename(e, nameInput.current!.value);
                    }}
                    onBlur={event => {
                      if (!renaming && !event.currentTarget.contains(event.relatedTarget)) setEditing(null);
                    }}
                    onKeyDown={event => {
                      if (event.key === "Escape" && !renaming && !event.nativeEvent.isComposing) setEditing(null);
                    }}
                  >
                    <input ref={nameInput} defaultValue={e.name} required maxLength={255}
                      readOnly={renaming} aria-label="新名称"
                      className="flex-1 min-w-0 rounded-lg border border-blue-400 px-2 py-1 text-sm outline-blue-500" />
                    <button type="submit" title="确认改名 (Enter)" disabled={!canRename}
                      className="rounded-lg p-2 text-blue-700 bg-blue-50 hover:bg-blue-100">
                      {renaming ? <Loader2 size={16} className="animate-spin" /> : <Check size={16} />}
                    </button>
                    <button type="button" title="取消 (Esc)" disabled={renaming}
                      onClick={() => setEditing(null)} className="rounded-lg p-2 hover:bg-slate-100">
                      <X size={16} />
                    </button>
                  </form>
                );
              }
              return (
                <div
                  key={e.rel_path}
                  tabIndex={0}
                  onClick={event => {
                    if (!(event.target as Element).closest("input,button")) event.currentTarget.focus();
                  }}
                  onKeyDown={event => {
                    if (event.key === "F2" && canRename && event.target === event.currentTarget) {
                      event.preventDefault();
                      setEditing(e);
                    }
                  }}
                  style={style}
                  className="absolute inset-x-0 group rounded-xl border border-slate-200 bg-white px-4 py-3 focus:border-blue-500 focus:outline-none hover:border-blue-300/80 hover:shadow-xs transition flex items-center justify-between gap-4"
                >
                  <div
                    className={`flex items-center gap-3 min-w-0 flex-1 ${
                      e.is_dir ? "cursor-pointer" : ""
                    }`}
                    onDoubleClick={() => {
                      if (e.is_dir) setRelPath(e.rel_path);
                    }}
                  >
                    <div
                      className={`w-9 h-9 rounded-lg flex items-center justify-center shrink-0 ${
                        e.is_dir
                          ? "bg-blue-50 text-blue-600"
                          : "bg-slate-100 text-slate-500"
                      }`}
                    >
                      {e.is_dir ? <Folder className="w-4 h-4" /> : <File className="w-4 h-4" />}
                    </div>

                    <div className="min-w-0 flex-1">
                      <div className="flex items-center gap-2">
                        <span title={e.name} className="font-medium text-slate-900 truncate">{e.name}</span>
                        {vcs && (
                          <span
                            title={vcs.branch}
                            className={`inline-flex max-w-[50%] items-center gap-1 px-2 py-0.5 rounded-full text-[11px] font-mono font-medium border ${
                              vcs.kind === "git"
                                ? "bg-orange-50 text-orange-700 border-orange-200"
                                : "bg-indigo-50 text-indigo-700 border-indigo-200"
                            }`}
                          >
                            <GitBranch className="w-3 h-3" />
                            <span className="truncate">{vcs.kind.toUpperCase()}: {vcs.branch}</span>
                          </span>
                        )}
                      </div>

                      <div className="text-xs text-slate-500 flex items-center gap-3 mt-0.5">
                        {e.is_dir ? (
                          sum ? (
                            <span className="font-mono truncate">
                              {fmtNum(sum.files)} 文件 · {fmtBytes(sum.logical_bytes)}
                              {sum.overlay_bytes > 0 && (
                                <span className="text-amber-600">
                                  {" "}
                                  (Overlay {fmtBytes(sum.overlay_bytes)})
                                </span>
                              )}
                            </span>
                          ) : (
                            <button
                              type="button"
                              onClick={() => loadFolderStats(e.rel_path)}
                              disabled={loadingSummaryPath === e.rel_path}
                              className="text-slate-400 hover:text-blue-600 transition"
                            >
                              {loadingSummaryPath === e.rel_path
                                ? "统计中..."
                                : "双击进入 · 点击查看体积统计"}
                            </button>
                          )
                        ) : (
                          <span className="font-mono">
                            {fmtBytes(e.size)} · {e.storage_mode === 1 ? "Overlay" : "Pack 共享"}
                          </span>
                        )}
                      </div>
                    </div>
                  </div>

                  {/* Row Actions */}
                  <div className="flex items-center gap-1.5 shrink-0">
                    {e.is_dir && (
                      <button
                        onClick={() => setCopySrc(e.rel_path)}
                        className="flex items-center gap-1 px-2.5 py-1.5 rounded-lg bg-blue-50 text-blue-700 hover:bg-blue-100 text-xs font-medium"
                        title="复制此目录，共享 Pack 并独立复制 Overlay"
                      >
                        <Copy className="w-3.5 h-3.5" />
                        复制目录
                      </button>
                    )}

                    {osPath && (
                      <>
                        <button
                          onClick={() => api.openInExplorer(osPath)}
                          className="p-1.5 rounded-lg border border-slate-200 bg-white text-slate-600 hover:bg-slate-50"
                          title="在资源管理器中打开"
                        >
                          <FolderOpen className="w-3.5 h-3.5" />
                        </button>
                        <button
                          onClick={() => api.openInTerminal(osPath)}
                          className="p-1.5 rounded-lg border border-slate-200 bg-white text-slate-600 hover:bg-slate-50"
                          title="在此目录打开终端"
                        >
                          <Terminal className="w-3.5 h-3.5" />
                        </button>
                      </>
                    )}

                    <button
                      onClick={() => setEditing(e)}
                      disabled={!canRename}
                      className="p-1.5 rounded-lg border border-slate-200 bg-white text-slate-500 hover:text-blue-600 hover:border-blue-200 disabled:opacity-40"
                      title="改名 (F2)"
                    >
                      <Pencil className="w-3.5 h-3.5" />
                    </button>
                    <button
                      onClick={() => setDeleteTarget(e)}
                      className="p-1.5 rounded-lg border border-slate-200 bg-white text-slate-500 hover:text-red-600 hover:border-red-200 hover:bg-red-50 transition"
                      title={`快速删除${e.is_dir ? "目录" : "文件"}`}
                    >
                      <Trash2 className="w-3.5 h-3.5" />
                    </button>
                  </div>
                </div>
              );
            })}
          </div>
        )}
      </div>

      {/* Modals */}
      {copySrc !== null && (
        <CopyModal
          storeId={store.id}
          mountPoint={activeMount?.mount_point ?? null}
          initialSrc={copySrc}
          onClose={() => setCopySrc(null)}
          onCopied={() => {
            void loadEntries(relPath);
          }}
        />
      )}

      {deleteTarget && (
        <DeleteModal
          storeId={store.id}
          mountPoint={activeMount?.mount_point ?? null}
          entry={deleteTarget}
          onClose={() => setDeleteTarget(null)}
          onDeleted={(res) => {
            onToast(
              `已快速删除 ${deleteTarget.name}（耗时 ${res.elapsedSecs.toFixed(2)}s，${res.summaryText}）`,
            );
            void loadEntries(relPath);
          }}
        />
      )}

      {importTarget && (
        <ImportModal
          storeId={store.id}
          initialTargetPath={importTarget.path}
          initialUpdate={importTarget.update}
          isMounted={Boolean(activeMount)}
          mountPoint={activeMount?.mount_point ?? null}
          onUnmountFirst={() => handleUnmount(false)}
          onClose={() => setImportTarget(null)}
          onImported={() => {
            void loadEntries(relPath);
          }}
        />
      )}
    </div>
  );
}
