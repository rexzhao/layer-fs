import { useEffect, useMemo, useState } from "react";
import {
  AlertCircle,
  CheckCircle2,
  ChevronDown,
  ChevronRight,
  Database,
  Download,
  ExternalLink,
  FileText,
  FolderKanban,
  HardDrive,
  Layers,
  Loader2,
  Plus,
  RefreshCw,
  Settings,
} from "lucide-react";
import { api, errorMessage, normPathKey } from "./api";
import { AddStoreModal } from "./components/AddStoreModal";
import { UpdateCheck } from "./components/UpdateCheck";
import { LogDrawer } from "./components/LogDrawer";
import type { MountTask, ActiveMountInfo, AppConfig, StoreEntry, StoreTab, UpdateNotice } from "./types";
import { DriveView } from "./views/DriveView";
import { SettingsView } from "./views/SettingsView";
import { StorageView } from "./views/StorageView";

const STORE_TABS: { key: StoreTab; label: string; icon: typeof FolderKanban }[] = [
  { key: "drive", label: "虚拟盘与目录", icon: FolderKanban },
  { key: "storage", label: "空间与维护", icon: Database },
  { key: "settings", label: "设置与规则", icon: Settings },
];

export default function App() {
  const [config, setConfig] = useState<AppConfig>({
    stores: [],
    selectedStoreId: null,
    dedupfsExeOverride: null,
  });
  const [tasks, setTasks] = useState<Record<string, { label: MountTask; start: number }>>({});
  const [activeMounts, setActiveMounts] = useState<ActiveMountInfo[]>([]);
  const [availableDriveLetters, setAvailableDriveLetters] = useState<string[]>([]);
  const [winfspReady, setWinfspReady] = useState(true);
  const [dedupfsExe, setDedupfsExe] = useState<string | null>(null);
  const [updateNotice, setUpdateNotice] = useState<UpdateNotice | null>(null);
  const [startupReport, setStartupReport] = useState("");
  const [bootstrap, setBootstrap] = useState<"pending" | "ready" | "failed">("pending");
  const bootstrapped = bootstrap !== "pending";

  const [activeTab, setActiveTab] = useState<StoreTab>("drive");
  const [expandedStores, setExpandedStores] = useState<Record<string, boolean>>({});
  const [showAddStore, setShowAddStore] = useState(false);
  const [showLogs, setShowLogs] = useState(false);
  const [installingWinfsp, setInstallingWinfsp] = useState(false);
  const [showRestartExplorer, setShowRestartExplorer] = useState(false);
  const [restartingExplorer, setRestartingExplorer] = useState(false);
  const [toast, setToast] = useState<{ msg: string; kind: "ok" | "err" } | null>(null);

  const notify = (msg: string, kind: "ok" | "err" = "ok") => {
    setToast({ msg, kind });
  };

  useEffect(() => {
    if (!toast) return;
    const t = setTimeout(() => setToast(null), 4000);
    return () => clearTimeout(t);
  }, [toast]);

  const loadBootstrap = async () => {
    try {
      const data = await api.getBootstrap();
      setConfig(data.config);
      setStartupReport(data.startupReport);
      if (data.startupError) notify(data.startupError, "err");
      setActiveMounts(data.activeMounts);
      setAvailableDriveLetters(data.availableDriveLetters);
      setWinfspReady(data.winfspReady);
      setDedupfsExe(data.dedupfsExe);
      setUpdateNotice(data.updateNotice ?? null);
      const initialExpanded: Record<string, boolean> = {};
      for (const s of data.config.stores) {
        initialExpanded[s.id] =
          s.id === data.config.selectedStoreId || data.config.stores.length <= 3;
      }
      setExpandedStores(initialExpanded);
      setBootstrap("ready");
    } catch (e) {
      setBootstrap("failed");
      notify(errorMessage(e), "err");
    }
  };

  useEffect(() => {
    if (bootstrap === "ready") {
      void api.confirmUpdate().catch((e) => notify(errorMessage(e), "err"));
    }
  }, [bootstrap]);

  const refreshMounts = async () => {
    try {
      const [[mounts, drives], ready] = await Promise.all([
        api.refreshMounts(),
        api.checkWinfsp(),
      ]);
      setActiveMounts(mounts);
      setAvailableDriveLetters(drives);
      setWinfspReady(ready);
    } catch (e) {
      notify(errorMessage(e), "err");
    }
  };

  const handleInstallWinfsp = async (localMsiPath?: string) => {
    setInstallingWinfsp(true);
    try {
      const res = await api.installWinfsp(localMsiPath);
      setWinfspReady(res.installed);
      notify(res.message, res.installed ? "ok" : "err");
      if (res.installed && res.method !== "existing") {
        setShowRestartExplorer(true);
      }
    } catch (e) {
      notify(errorMessage(e), "err");
    } finally {
      setInstallingWinfsp(false);
    }
  };

  const handleRestartExplorer = async () => {
    setRestartingExplorer(true);
    try {
      await api.restartExplorer();
      setShowRestartExplorer(false);
      notify("已重启 explorer.exe，现在可以正常挂载并看到盘符");
    } catch (e) {
      notify(errorMessage(e), "err");
    } finally {
      setRestartingExplorer(false);
    }
  };

  useEffect(() => {
    void loadBootstrap();
    const timer = setInterval(() => {
      void refreshMounts();
    }, 10000);
    return () => clearInterval(timer);
  }, []);

  const mountByStoreKey = useMemo(() => {
    const map = new Map<string, ActiveMountInfo>();
    for (const m of activeMounts) {
      map.set(normPathKey(m.store), m);
    }
    return map;
  }, [activeMounts]);

  const selectedStore: StoreEntry | null = useMemo(() => {
    if (config.stores.length === 0) return null;
    return (
      config.stores.find((s) => s.id === config.selectedStoreId) ?? config.stores[0]
    );
  }, [config]);

  const task = selectedStore && tasks[selectedStore.id];
  const onMountTask = (label: MountTask | null) => {
    if (!selectedStore) return;
    const id = selectedStore.id;
    const start = Date.now();
    setTasks((current) => {
      const next = { ...current };
      if (label) next[id] = { label, start };
      else delete next[id];
      return next;
    });
  };

  const selectedMount = selectedStore
    ? mountByStoreKey.get(normPathKey(selectedStore.path)) ?? null
    : null;

  const handleSelectNode = async (storeId: string, tab: StoreTab) => {
    setActiveTab(tab);
    setExpandedStores((prev) => ({ ...prev, [storeId]: true }));
    if (config.selectedStoreId !== storeId) {
      try {
        const next = await api.selectStore(storeId);
        setConfig(next);
      } catch {
        setConfig((prev) => ({ ...prev, selectedStoreId: storeId }));
      }
    }
  };

  const toggleExpand = (storeId: string) => {
    setExpandedStores((prev) => ({ ...prev, [storeId]: !prev[storeId] }));
  };

  return (
    <div className="h-screen w-screen flex flex-col bg-slate-50 text-slate-900 overflow-hidden">
      {/* Global Top Bar */}
      <header className="h-11 shrink-0 bg-slate-900 text-slate-100 px-4 flex items-center justify-between border-b border-slate-800">
        <div className="flex items-center gap-2.5">
          <div className="w-6 h-6 rounded-md bg-blue-600 flex items-center justify-center">
            <Layers className="w-3.5 h-3.5 text-white" />
          </div>
          <span className="font-semibold text-sm tracking-tight">dedupfs</span>
          <span className="text-xs text-slate-400 hidden sm:inline">
            多 Store 去重虚拟盘控制台
          </span>
        </div>

        <div className="flex items-center gap-3 text-xs">
          {winfspReady ? (
            <span
              className="inline-flex items-center gap-1.5 px-2 py-0.5 rounded-full bg-emerald-500/15 text-emerald-300"
              title="WinFsp 驱动已就绪"
            >
              <span className="w-1.5 h-1.5 rounded-full bg-emerald-400" />
              WinFsp: 已就绪
            </span>
          ) : (
            <button
              type="button"
              onClick={() => handleInstallWinfsp()}
              disabled={installingWinfsp}
              className="inline-flex items-center gap-1.5 px-2.5 py-0.5 rounded-full bg-red-500/25 hover:bg-red-500/40 text-red-200 transition disabled:opacity-60"
              title="点击自动安装 WinFsp 2.x 驱动"
            >
              {installingWinfsp ? (
                <Loader2 className="w-3 h-3 animate-spin" />
              ) : (
                <span className="w-1.5 h-1.5 rounded-full bg-red-400" />
              )}
              {installingWinfsp ? "正在安装 WinFsp..." : "WinFsp 未安装 · 点击安装"}
            </button>
          )}

          <span
            className="inline-flex items-center gap-1.5 px-2 py-0.5 rounded-full bg-slate-800 text-slate-300"
            title={dedupfsExe || "内置单文件自托管守护进程"}
          >
            daemon: {config.dedupfsExeOverride ? "外部覆盖" : "内置单文件"}
          </span>

          <button
            onClick={refreshMounts}
            className="p-1 rounded hover:bg-slate-800 text-slate-400 hover:text-white"
            title="刷新挂载状态"
          >
            <RefreshCw className="w-3.5 h-3.5" />
          </button>
        </div>
      </header>

      {/* Missing WinFsp Auto-Install Banner */}
      {bootstrapped && !winfspReady && (
        <div className="shrink-0 bg-amber-50 border-b border-amber-200 px-4 py-2.5 flex flex-wrap items-center justify-between gap-3 text-xs text-amber-900">
          <div className="flex items-center gap-2">
            <AlertCircle className="w-4 h-4 text-amber-600 shrink-0" />
            <span>
              <b>未检测到 WinFsp 2.x 驱动</b>，挂载虚拟盘前需要先安装（自动安装会弹出系统 UAC 授权提示）。
            </span>
          </div>
          <div className="flex items-center gap-2 flex-wrap">
            <button
              type="button"
              onClick={() => handleInstallWinfsp()}
              disabled={installingWinfsp}
              className="flex items-center gap-1.5 px-3 py-1 rounded-md bg-blue-600 text-white font-medium hover:bg-blue-700 disabled:opacity-50"
            >
              {installingWinfsp ? (
                <Loader2 className="w-3.5 h-3.5 animate-spin" />
              ) : (
                <Download className="w-3.5 h-3.5" />
              )}
              {installingWinfsp ? "安装中（请留意 UAC 弹窗）..." : "自动安装 WinFsp"}
            </button>
            <button
              type="button"
              onClick={async () => {
                const msi = await api.pickMsi("选择本地 WinFsp .msi 安装包");
                if (msi) await handleInstallWinfsp(msi);
              }}
              disabled={installingWinfsp}
              className="px-2.5 py-1 rounded-md border border-amber-300 bg-white text-amber-900 hover:bg-amber-100/60 disabled:opacity-50"
            >
              选择本地 .msi
            </button>
            <button
              type="button"
              onClick={() => api.openUrl("https://winfsp.dev/rel/")}
              className="flex items-center gap-1 px-2.5 py-1 rounded-md border border-amber-300 bg-white text-amber-900 hover:bg-amber-100/60"
            >
              官网下载
              <ExternalLink className="w-3 h-3" />
            </button>
            <button
              type="button"
              onClick={refreshMounts}
              className="px-2.5 py-1 rounded-md border border-amber-300 bg-white text-amber-900 hover:bg-amber-100/60"
            >
              重新检测
            </button>
          </div>
        </div>
      )}

      {updateNotice && (
        <div className="shrink-0 bg-emerald-50 border-b border-emerald-200 px-4 py-2.5 flex flex-wrap items-center justify-between gap-3 text-xs text-emerald-900">
          <div className="flex items-center gap-2">
            <CheckCircle2 className="w-4 h-4 text-emerald-600 shrink-0" />
            <span>
              <b>已更新到 v{updateNotice.version}</b>
              {updateNotice.mounts.length > 0
                ? `。以下挂载仍由旧版本运行：${updateNotice.mounts.join("、")}。请卸载后重新挂载以使用新版本。`
                : "，程序已重启。"}
            </span>
          </div>
          <button
            type="button"
            onClick={() => setUpdateNotice(null)}
            className="px-2.5 py-1 rounded-md border border-emerald-300 bg-white text-emerald-900 hover:bg-emerald-100/60"
          >
            知道了
          </button>
        </div>
      )}

      {/* Main Split Body */}
      <div className="flex-1 flex min-h-0">
        {/* Left Sidebar: Two-Level Store Tree */}
        <aside className="w-64 shrink-0 bg-white border-r border-slate-200 flex flex-col">
          <div className="px-3.5 py-2.5 border-b border-slate-100 flex items-center justify-between">
            <span className="text-[11px] font-semibold uppercase tracking-wider text-slate-500">
              Stores ({config.stores.length})
            </span>
            <button
              onClick={() => setShowAddStore(true)}
              className="flex items-center gap-1 px-2 py-1 rounded-md bg-blue-50 text-blue-700 hover:bg-blue-100 text-xs font-medium"
            >
              <Plus className="w-3.5 h-3.5" />
              添加
            </button>
          </div>

          <div className="flex-1 overflow-auto p-2 space-y-1">
            {config.stores.length === 0 && bootstrapped ? (
              <div className="px-3 py-8 text-center text-xs text-slate-400 space-y-2">
                <HardDrive className="w-6 h-6 mx-auto text-slate-300" />
                <div>尚未添加任何 Store</div>
                <button
                  onClick={() => setShowAddStore(true)}
                  className="px-3 py-1.5 rounded-lg bg-blue-600 text-white font-medium hover:bg-blue-700"
                >
                  添加 / 初始化 Store
                </button>
              </div>
            ) : (
              config.stores.map((s) => {
                const mount = mountByStoreKey.get(normPathKey(s.path));
                const isSelectedStore = selectedStore?.id === s.id;
                const isExpanded = expandedStores[s.id] ?? isSelectedStore;

                return (
                  <div key={s.id} className="select-none">
                    {/* Level 1: Store Node */}
                    <div
                      className={`flex items-center gap-1 px-1.5 py-1.5 rounded-lg cursor-pointer transition ${
                        isSelectedStore
                          ? "bg-slate-100 text-slate-900 font-semibold"
                          : "text-slate-700 hover:bg-slate-50"
                      }`}
                      onClick={() => {
                        if (isSelectedStore) {
                          toggleExpand(s.id);
                        } else {
                          void handleSelectNode(s.id, activeTab);
                        }
                      }}
                    >
                      <button
                        type="button"
                        onClick={(e) => {
                          e.stopPropagation();
                          toggleExpand(s.id);
                        }}
                        className="p-0.5 rounded hover:bg-slate-200/70 text-slate-400"
                      >
                        {isExpanded ? (
                          <ChevronDown className="w-3.5 h-3.5" />
                        ) : (
                          <ChevronRight className="w-3.5 h-3.5" />
                        )}
                      </button>

                      <span
                        className={`w-2 h-2 rounded-full shrink-0 ${
                          mount ? (mount.responsive ? "bg-emerald-500" : "bg-amber-500") : "bg-slate-300"
                        }`}
                      />

                      <span className="text-xs truncate flex-1">{s.name}</span>

                      {mount && (
                        <span
                          className="text-[10px] font-mono font-semibold px-1.5 py-0.5 rounded bg-emerald-100 text-emerald-800 shrink-0 max-w-[100px] truncate"
                          title={mount.mount_point}
                        >
                          {mount.mount_point}
                        </span>
                      )}
                    </div>

                    {/* Level 2: Store Sub-Views */}
                    {isExpanded && (
                      <div className="ml-4 pl-2.5 border-l border-slate-200 mt-0.5 space-y-0.5">
                        {STORE_TABS.map(({ key, label, icon: Icon }) => {
                          const active = isSelectedStore && activeTab === key;
                          return (
                            <button
                              key={key}
                              type="button"
                              onClick={() => void handleSelectNode(s.id, key)}
                              className={`w-full flex items-center gap-2 px-2.5 py-1.5 rounded-md text-xs transition ${
                                active
                                  ? "bg-blue-600 text-white font-medium shadow-xs"
                                  : "text-slate-600 hover:bg-slate-100 hover:text-slate-900"
                              }`}
                            >
                              <Icon className="w-3.5 h-3.5 shrink-0" />
                              <span className="truncate">{label}</span>
                            </button>
                          );
                        })}
                      </div>
                    )}
                  </div>
                );
              })
            )}
          </div>

          <div className="p-2.5 border-t border-slate-200 bg-slate-50/70 space-y-1.5">
            <UpdateCheck />
            {selectedStore && (
              <button
                type="button"
                onClick={() => setShowLogs(true)}
                className="w-full flex items-center justify-center gap-1.5 px-2.5 py-1.5 rounded-lg border border-slate-200 bg-white text-xs text-slate-700 hover:bg-slate-100"
              >
                <FileText className="w-3.5 h-3.5 text-slate-500" />
                查看当前 Store 挂载日志
              </button>
            )}
            <div className="text-[11px] text-slate-400 text-center">
              活跃挂载：{activeMounts.length} 个（关闭窗口不影响挂载）
            </div>
          </div>
        </aside>

        {/* Right Main Content */}
        <main className="relative flex-1 min-w-0 bg-slate-50 overflow-hidden">
          {task && <MountProgress {...task} />}
          <div className="h-full" inert={Boolean(task)}>
          {!selectedStore ? (
            <div className="h-full flex flex-col items-center justify-center p-8 text-center space-y-4">
              <div className="w-16 h-16 rounded-2xl bg-blue-50 border border-blue-100 flex items-center justify-center text-blue-600">
                <Layers className="w-8 h-8" />
              </div>
              <div className="space-y-1">
                <h2 className="text-lg font-semibold text-slate-900">欢迎使用 dedupfs</h2>
                <p className="text-xs text-slate-500 max-w-md">
                  先添加一个已有去重 Store，或初始化一个新的 Store。挂载后可在盘内秒级零拷贝复制工程目录，并直接切换 Git / SVN 分支。
                </p>
              </div>
              <button
                onClick={() => setShowAddStore(true)}
                className="flex items-center gap-1.5 px-4 py-2 rounded-lg bg-blue-600 text-white text-xs font-medium hover:bg-blue-700"
              >
                <Plus className="w-4 h-4" />
                添加 / 初始化第一个 Store
              </button>
            </div>
          ) : activeTab === "drive" ? (
            <DriveView
              onConfigUpdated={setConfig}
              key={selectedStore.id}
              store={selectedStore}
              activeMount={selectedMount}
              availableDriveLetters={availableDriveLetters}
              winfspReady={winfspReady}
              dedupfsExe={dedupfsExe}
              onMountTask={onMountTask}
              onMountsChanged={refreshMounts}
              onToast={notify}
            />
          ) : activeTab === "storage" ? (
            <StorageView
              key={selectedStore.id}
              store={selectedStore}
              activeMount={selectedMount}
              onMountTask={onMountTask}
              onMountsChanged={refreshMounts}
              onToast={notify}
            />
          ) : (
            <SettingsView
              startupReport={startupReport}
              store={selectedStore}
              activeMount={selectedMount}
              appConfig={config}
              resolvedDedupfsExe={dedupfsExe}
              availableDriveLetters={availableDriveLetters}
              onConfigUpdated={(nextCfg, nextExe) => {
                setConfig(nextCfg);
                if (nextExe !== undefined) setDedupfsExe(nextExe);
              }}
              onToast={notify}
            />
          )}
          </div>
        </main>
      </div>

      {/* Modals & Drawers */}
      {showAddStore && (
        <AddStoreModal
          availableDriveLetters={availableDriveLetters}
          usedDriveLetters={config.stores.map((s) => s.mountPrefs.mountPoint)}
          activeMounts={activeMounts}
          onClose={() => setShowAddStore(false)}
          onUpdated={(nextCfg, msg) => {
            setConfig(nextCfg);
            if (nextCfg.selectedStoreId) {
              setExpandedStores((prev) => ({ ...prev, [nextCfg.selectedStoreId!]: true }));
              setActiveTab("drive");
            }
            notify(msg);
          }}
        />
      )}

      {showLogs && selectedStore && (
        <LogDrawer
          storeId={selectedStore.id}
          storeName={selectedStore.name}
          onClose={() => setShowLogs(false)}
        />
      )}

      {/* Post-WinFsp-Install Restart Explorer Prompt */}
      {showRestartExplorer && (
        <div className="fixed inset-0 z-50 flex items-center justify-center bg-slate-900/40 backdrop-blur-[1px] p-4">
          <div className="w-full max-w-md rounded-xl bg-white shadow-xl border border-slate-200 overflow-hidden">
            <div className="px-5 py-3.5 border-b border-slate-200 flex items-center gap-2 font-semibold text-slate-900">
              <CheckCircle2 className="w-4 h-4 text-emerald-600" />
              WinFsp 驱动安装完成
            </div>
            <div className="p-5 space-y-2.5 text-xs text-slate-700 leading-relaxed">
              <p>
                首次安装 WinFsp 后，需要重启 Windows 资源管理器（<code className="font-mono">explorer.exe</code>）以加载虚拟文件系统驱动，否则挂载后可能无法在「此电脑」中看到盘符。
              </p>
              <p className="text-slate-500">
                重启仅会使桌面和任务栏短暂闪烁约 1 秒，不会关闭正在运行的其他程序。
              </p>
            </div>
            <div className="flex justify-end gap-2 px-5 py-3 bg-slate-50 border-t border-slate-200">
              <button
                type="button"
                onClick={() => setShowRestartExplorer(false)}
                disabled={restartingExplorer}
                className="px-3.5 py-1.5 rounded-lg border border-slate-300 text-xs font-medium text-slate-700 hover:bg-white disabled:opacity-50"
              >
                以后重启
              </button>
              <button
                type="button"
                onClick={handleRestartExplorer}
                disabled={restartingExplorer}
                className="flex items-center gap-1.5 px-4 py-1.5 rounded-lg bg-blue-600 text-white text-xs font-medium hover:bg-blue-700 disabled:opacity-50"
              >
                {restartingExplorer && <Loader2 className="w-3.5 h-3.5 animate-spin" />}
                {restartingExplorer ? "正在重启..." : "现在重启 explorer.exe"}
              </button>
            </div>
          </div>
        </div>
      )}

      {/* Toast Notification */}
      {toast && (
        <div
          className={`fixed bottom-4 right-4 z-50 max-w-md flex items-center gap-2 px-4 py-2.5 rounded-xl shadow-lg border text-xs font-medium ${
            toast.kind === "err"
              ? "bg-red-50 border-red-200 text-red-800"
              : "bg-slate-900 border-slate-800 text-white"
          }`}
        >
          {toast.kind === "err" ? (
            <AlertCircle className="w-4 h-4 text-red-600 shrink-0" />
          ) : (
            <CheckCircle2 className="w-4 h-4 text-emerald-400 shrink-0" />
          )}
          <span className="break-all">{toast.msg}</span>
        </div>
      )}
    </div>
  );
}

function MountProgress({ label, start }: { label: MountTask; start: number }) {
  const [now, setNow] = useState(Date.now);
  useEffect(() => {
    const timer = setInterval(() => setNow(Date.now()), 1000);
    return () => clearInterval(timer);
  }, []);
  return (
    <div role="status" className="absolute inset-0 z-30 grid place-items-center bg-white/80 text-sm text-slate-700">
      {label} · 已等待 {Math.max(0, Math.floor((now - start) / 1000))} 秒
    </div>
  );
}
