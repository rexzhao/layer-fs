import { useEffect, useState } from "react";
import {
  Check,
  ChevronDown,
  ChevronRight,
  FlaskConical,
  Plus,
  Save,
  Sparkles,
  Trash2,
  X,
} from "lucide-react";
import { api, buildMountPointOptions, errorMessage, fmtBytes, formatMountPoint, mountPointKey } from "../api";
import { modeOf } from "../mountMode";
import type {
  ActiveMountInfo,
  AppConfig,
  FilterTestResult,
  MountPrefs,
  StoreEntry,
  StoreSettingsMeta,
} from "../types";

interface Props {
  store: StoreEntry;
  activeMount: ActiveMountInfo | null;
  appConfig: AppConfig;
  resolvedDedupfsExe: string | null;
  availableDriveLetters: string[];
  onConfigUpdated: (cfg: AppConfig, resolvedExe?: string | null) => void;
  onToast: (msg: string, kind?: "ok" | "err") => void;
}

export function SettingsView({
  store,
  activeMount,
  appConfig,
  resolvedDedupfsExe,
  availableDriveLetters,
  onConfigUpdated,
  onToast,
}: Props) {
  const [meta, setMeta] = useState<StoreSettingsMeta | null>(null);

  // Store GUI preferences
  const [name, setName] = useState(store.name);
  const [mountPrefs, setMountPrefs] = useState<MountPrefs>(store.mountPrefs);
  const [activeWs, setActiveWs] = useState(store.activeWorkspace);

  // Store store.json filter config
  const [importExclude, setImportExclude] = useState<string[]>([]);
  const [noDedup, setNoDedup] = useState<string[]>([]);
  const [verifyReads, setVerifyReads] = useState(false);
  const [newExclude, setNewExclude] = useState("");
  const [newNoDedup, setNewNoDedup] = useState("");

  // Filter live tester
  const [testPath, setTestPath] = useState("evol_main/Library/ShaderCache/a.bin");
  const [testResult, setTestResult] = useState<FilterTestResult | null>(null);

  // Advanced / Compat section
  const [showAdvanced, setShowAdvanced] = useState(false);
  const [exeOverride, setExeOverride] = useState(appConfig.dedupfsExeOverride || "");

  const [savingPrefs, setSavingPrefs] = useState(false);
  const [savingRules, setSavingRules] = useState(false);
  const [startup, setStartup] = useState("");

  useEffect(() => {
    setName(store.name);
    setMountPrefs(store.mountPrefs);
    setActiveWs(store.activeWorkspace);
    setExeOverride(appConfig.dedupfsExeOverride || "");
    api
      .getStoreSettingsMeta(store.id)
      .then((res) => {
        setMeta(res);
        setImportExclude(res.config.import_exclude);
        setNoDedup(res.config.no_dedup);
        setVerifyReads(res.config.verify_reads);
      })
      .catch((e) => onToast(errorMessage(e), "err"));
  }, [store.id]);

  useEffect(() => {
    if (!testPath.trim()) {
      setTestResult(null);
      return;
    }
    let cancelled = false;
    api
      .testFilterPath(importExclude, noDedup, testPath.trim())
      .then((r) => {
        if (!cancelled) setTestResult(r);
      })
      .catch(() => {});
    return () => {
      cancelled = true;
    };
  }, [importExclude, noDedup, testPath]);

  const saveGuiPrefs = async () => {
    setSavingPrefs(true);
    try {
      const cfg = await api.updateStoreEntry({
        storeId: store.id,
        name,
        activeWorkspace: activeWs,
        mountPrefs,
      });
      onConfigUpdated(cfg);
      onToast("已保存挂载与 Store 设置");
    } catch (e) {
      onToast(errorMessage(e), "err");
    } finally {
      setSavingPrefs(false);
    }
  };

  const saveStoreJson = async () => {
    setSavingRules(true);
    try {
      const saved = await api.updateStoreConfig({
        storeId: store.id,
        importExclude,
        noDedup,
        verifyReads,
      });
      setImportExclude(saved.import_exclude);
      setNoDedup(saved.no_dedup);
      setVerifyReads(saved.verify_reads);
      onToast("已写入 store.json 过滤规则与配置");
    } catch (e) {
      onToast(errorMessage(e), "err");
    } finally {
      setSavingRules(false);
    }
  };

  const applyUnityPreset = async () => {
    const presets = await api.getUnityPresets();
    const mergeUnique = (base: string[], add: string[]) => {
      const out = [...base];
      for (const p of add) {
        if (!out.some((x) => x.toLowerCase() === p.toLowerCase())) {
          out.push(p);
        }
      }
      return out;
    };
    setImportExclude((prev) => mergeUnique(prev, presets.importExclude));
    setNoDedup((prev) => mergeUnique(prev, presets.noDedup));
    onToast("已合并 Unity 预设，点击「保存规则」后生效");
  };

  const addTag = (list: string[], setList: (v: string[]) => void, raw: string, clear: () => void) => {
    const pat = raw.trim();
    if (!pat) return;
    if (!list.some((x) => x.toLowerCase() === pat.toLowerCase())) {
      setList([...list, pat]);
    }
    clear();
  };

  const saveExeOverride = async (val: string | null) => {
    try {
      const [cfg, resolved] = await api.setDedupfsExe(val);
      setExeOverride(val || "");
      onConfigUpdated(cfg, resolved);
      onToast(resolved ? `已定位 dedupfs.exe: ${resolved}` : "已更新路径（未找到可执行文件）");
    } catch (e) {
      onToast(errorMessage(e), "err");
    }
  };

  const removeFromList = async () => {
    try {
      const cfg = await api.removeStoreFromList(store.id);
      onConfigUpdated(cfg);
      onToast("已从列表移除 Store（磁盘数据未删除）");
    } catch (e) {
      onToast(errorMessage(e), "err");
    }
  };

  const liveMountPoint = activeMount ? formatMountPoint(activeMount.mount_point) : null;
  const driveOptions = buildMountPointOptions(
    [liveMountPoint, mountPrefs.mountPoint],
    availableDriveLetters,
  );
  const hasMultipleWorkspaces = (meta?.workspaceNames.length ?? 0) > 1;

  return (
    <div className="h-full overflow-auto p-6 space-y-6 max-w-4xl">
      <div>
        <h1 className="text-base font-semibold text-slate-900">设置与规则 · {store.name}</h1>
        <p className="text-xs text-slate-500 mt-0.5">
          配置虚拟盘默认挂载参数、过滤规则（store.json）与兼容选项
        </p>
      </div>

      <LoginStartup onToast={onToast} onStatus={setStartup} />

      {/* Section 1: Basic Store & Mount Point */}
      <div className="rounded-xl border border-slate-200 bg-white p-5 space-y-4">
        <div className="flex items-center justify-between">
          <div className="font-semibold text-slate-900 text-sm">基本设置</div>
          <button
            onClick={saveGuiPrefs}
            disabled={savingPrefs}
            className="flex items-center gap-1.5 px-3 py-1.5 rounded-lg bg-blue-600 text-white text-xs font-medium hover:bg-blue-700 disabled:opacity-50"
          >
            <Save className="w-3.5 h-3.5" />
            {savingPrefs ? "保存中..." : "保存设置"}
          </button>
        </div>

        <div className="grid grid-cols-2 gap-4">
          <div className="space-y-1">
            <label className="block text-xs font-medium text-slate-700">侧边栏显示名称</label>
            <input
              value={name}
              onChange={(e) => setName(e.target.value)}
              className="w-full rounded-lg border border-slate-300 px-3 py-1.5 text-xs"
            />
          </div>
          <div className="space-y-1">
            <label htmlFor="mount-point" className="block text-xs font-medium text-slate-700">
              挂载位置 / 盘符
            </label>
            <input
              id="mount-point"
              list="settings-mount-points"
              value={mountPrefs.mountPoint}
              onChange={(e) => setMountPrefs({ ...mountPrefs, mountPoint: e.target.value })}
              onBlur={(e) =>
                setMountPrefs({
                  ...mountPrefs,
                  mountPoint: formatMountPoint(e.target.value),
                })
              }
              placeholder="例如 Z: 或尚不存在的本地目录"
              className="w-full rounded-lg border border-slate-300 px-2.5 py-1.5 text-xs font-mono bg-white"
            />
            <datalist id="settings-mount-points">
              {driveOptions.map((d) => (
                <option key={d} value={d}>
                  {liveMountPoint && mountPointKey(liveMountPoint) === mountPointKey(d)
                    ? `${d}（当前已挂载）`
                    : d}
                </option>
              ))}
            </datalist>
            <p className="text-[11px] text-slate-500">
              「增强本地磁盘」模式可填写尚不存在的本地目录；选择盘符时需为空闲盘符。
            </p>
          </div>
        </div>
        <div className="space-y-1">
          <label className="flex items-center gap-2 text-xs text-slate-700 cursor-pointer">
            <input
              type="checkbox"
              checked={mountPrefs.autoMount ?? false}
              onChange={(e) => setMountPrefs({ ...mountPrefs, autoMount: e.target.checked })}
            />
            登录时自动挂载此库
          </label>
          <p className="pl-5 text-[11px] text-slate-500">
            点击「保存设置」后生效，使用已保存的工作区、挂载位置和挂载方式。
            {mountPrefs.autoMount && startup === "off" && " 请同时开启上方的开机自启动。"}
            {mountPrefs.autoMount && modeOf(mountPrefs) === "manager" && " 增强本地磁盘仍需同账号 UAC 确认。"}
          </p>
        </div>
      </div>

      {/* Section 2: Filter Rules (store.json) */}
      <div className="rounded-xl border border-slate-200 bg-white p-5 space-y-4">
        <div className="flex items-center justify-between flex-wrap gap-2">
          <div>
            <div className="font-semibold text-slate-900 text-sm">过滤规则与存储配置（store.json）</div>
            {meta && (
              <div className="text-[11px] text-slate-500 font-mono mt-0.5">
                codec={meta.config.codec} · pack_target={fmtBytes(meta.config.pack_target_bytes)}
              </div>
            )}
          </div>
          <div className="flex items-center gap-2">
            <button
              type="button"
              onClick={applyUnityPreset}
              className="flex items-center gap-1.5 px-3 py-1.5 rounded-lg border border-slate-300 bg-white text-xs font-medium text-slate-700 hover:bg-slate-50"
            >
              <Sparkles className="w-3.5 h-3.5 text-amber-500" />
              应用 Unity 预设
            </button>
            <button
              type="button"
              onClick={saveStoreJson}
              disabled={savingRules}
              className="flex items-center gap-1.5 px-3 py-1.5 rounded-lg bg-slate-900 text-white text-xs font-medium hover:bg-slate-800 disabled:opacity-50"
            >
              <Check className="w-3.5 h-3.5" />
              {savingRules ? "写入中..." : "保存规则"}
            </button>
          </div>
        </div>

        <div className="grid grid-cols-2 gap-4">
          {/* import_exclude */}
          <div className="rounded-lg border border-slate-200 p-3 space-y-2.5">
            <div>
              <div className="text-xs font-semibold text-slate-800">导入排除（import_exclude）</div>
              <div className="text-[11px] text-slate-500">导入/增量同步时完全跳过</div>
            </div>
            <div className="flex gap-1.5">
              <input
                value={newExclude}
                onChange={(e) => setNewExclude(e.target.value)}
                onKeyDown={(e) => {
                  if (e.key === "Enter") {
                    addTag(importExclude, setImportExclude, newExclude, () => setNewExclude(""));
                  }
                }}
                placeholder="例如 Temp 或 Library/Bee"
                className="flex-1 rounded-md border border-slate-300 px-2.5 py-1 text-xs font-mono"
              />
              <button
                type="button"
                onClick={() =>
                  addTag(importExclude, setImportExclude, newExclude, () => setNewExclude(""))
                }
                className="p-1.5 rounded-md border border-slate-300 hover:bg-slate-50"
              >
                <Plus className="w-3.5 h-3.5" />
              </button>
            </div>
            <div className="flex flex-wrap gap-1.5 max-h-36 overflow-auto">
              {importExclude.length === 0 ? (
                <span className="text-[11px] text-slate-400">暂无规则</span>
              ) : (
                importExclude.map((pat) => (
                  <span
                    key={pat}
                    className="inline-flex items-center gap-1 px-2 py-0.5 rounded-md bg-slate-100 text-slate-700 text-xs font-mono"
                  >
                    {pat}
                    <button
                      type="button"
                      onClick={() => setImportExclude(importExclude.filter((x) => x !== pat))}
                      className="text-slate-400 hover:text-red-600"
                    >
                      <X className="w-3 h-3" />
                    </button>
                  </span>
                ))
              )}
            </div>
          </div>

          {/* no_dedup */}
          <div className="rounded-lg border border-slate-200 p-3 space-y-2.5">
            <div>
              <div className="text-xs font-semibold text-slate-800">跳过后台去重（no_dedup）</div>
              <div className="text-[11px] text-slate-500">常驻本地 NTFS 稀疏 Overlay，避免高频临时文件抖动</div>
            </div>
            <div className="flex gap-1.5">
              <input
                value={newNoDedup}
                onChange={(e) => setNewNoDedup(e.target.value)}
                onKeyDown={(e) => {
                  if (e.key === "Enter") {
                    addTag(noDedup, setNoDedup, newNoDedup, () => setNewNoDedup(""));
                  }
                }}
                placeholder="例如 .vs 或 *.tmp"
                className="flex-1 rounded-md border border-slate-300 px-2.5 py-1 text-xs font-mono"
              />
              <button
                type="button"
                onClick={() => addTag(noDedup, setNoDedup, newNoDedup, () => setNewNoDedup(""))}
                className="p-1.5 rounded-md border border-slate-300 hover:bg-slate-50"
              >
                <Plus className="w-3.5 h-3.5" />
              </button>
            </div>
            <div className="flex flex-wrap gap-1.5 max-h-36 overflow-auto">
              {noDedup.length === 0 ? (
                <span className="text-[11px] text-slate-400">暂无规则</span>
              ) : (
                noDedup.map((pat) => (
                  <span
                    key={pat}
                    className="inline-flex items-center gap-1 px-2 py-0.5 rounded-md bg-blue-50 text-blue-700 text-xs font-mono"
                  >
                    {pat}
                    <button
                      type="button"
                      onClick={() => setNoDedup(noDedup.filter((x) => x !== pat))}
                      className="text-blue-400 hover:text-red-600"
                    >
                      <X className="w-3 h-3" />
                    </button>
                  </span>
                ))
              )}
            </div>
          </div>
        </div>

        {/* Live Filter Tester */}
        <div className="rounded-lg bg-slate-50 border border-slate-200 p-3 space-y-2">
          <div className="flex items-center gap-1.5 text-xs font-medium text-slate-700">
            <FlaskConical className="w-3.5 h-3.5 text-blue-600" />
            规则实时匹配测试
          </div>
          <input
            value={testPath}
            onChange={(e) => setTestPath(e.target.value)}
            placeholder="输入任意相对路径测试命中情况，如 evol_main/Library/ShaderCache/a.bin"
            className="w-full rounded-md border border-slate-300 bg-white px-2.5 py-1.5 text-xs font-mono"
          />
          {testResult && (
            <div className="flex flex-wrap gap-2 text-[11px]">
              <span
                className={`px-2 py-0.5 rounded-full font-medium ${
                  testResult.excluded
                    ? "bg-rose-100 text-rose-700"
                    : "bg-slate-200/70 text-slate-600"
                }`}
              >
                {testResult.excluded
                  ? `命中排除: ${testResult.matchedExclude.join(", ")}`
                  : "未被导入排除"}
              </span>
              <span
                className={`px-2 py-0.5 rounded-full font-medium ${
                  testResult.noDedup
                    ? "bg-amber-100 text-amber-800"
                    : "bg-slate-200/70 text-slate-600"
                }`}
              >
                {testResult.noDedup
                  ? `命中跳过后台去重: ${testResult.matchedNoDedup.join(", ")}`
                  : "参与 Pack 去重"}
              </span>
              {testResult.hotDbPinned && (
                <span className="px-2 py-0.5 rounded-full font-medium bg-indigo-100 text-indigo-700">
                  命中内置热数据库锁定（SQLite / LMDB / wc.db 等）
                </span>
              )}
            </div>
          )}
        </div>

        <label className="flex items-center gap-2 text-xs text-slate-700 cursor-pointer">
          <input
            type="checkbox"
            checked={verifyReads}
            onChange={(e) => setVerifyReads(e.target.checked)}
          />
          冷读 Pack 块时逐块校验 BLAKE3 哈希（<code className="font-mono">verify_reads</code>，默认关闭，开启会增加读 CPU 开销）
        </label>
      </div>

      {/* Section 3: Advanced & Compatibility (Workspace selection tucked away here) */}
      <div className="rounded-xl border border-slate-200 bg-white overflow-hidden">
        <button
          type="button"
          onClick={() => setShowAdvanced((v) => !v)}
          className="w-full flex items-center justify-between px-5 py-3.5 text-left hover:bg-slate-50"
        >
          <div className="flex items-center gap-2 font-semibold text-slate-800 text-sm">
            {showAdvanced ? (
              <ChevronDown className="w-4 h-4 text-slate-500" />
            ) : (
              <ChevronRight className="w-4 h-4 text-slate-500" />
            )}
            高级与兼容设置
          </div>
          <span className="text-xs text-slate-400">
            挂载参数 (--fast-read / --cache) · Workspace · 守护程序 · 移除
          </span>
        </button>

        {showAdvanced && (
          <div className="px-5 pb-5 pt-3 border-t border-slate-100 space-y-5">
            {/* Advanced Mount Options */}
            <div className="space-y-3">
              <div className="flex items-center justify-between">
                <div className="text-xs font-semibold text-slate-800">高级挂载参数</div>
                <button
                  type="button"
                  onClick={saveGuiPrefs}
                  disabled={savingPrefs}
                  className="flex items-center gap-1 px-2.5 py-1 rounded-md bg-blue-600 text-white text-xs font-medium hover:bg-blue-700 disabled:opacity-50"
                >
                  <Save className="w-3 h-3" />
                  {savingPrefs ? "保存中..." : "保存挂载参数"}
                </button>
              </div>

              <div className="space-y-1">
                <label htmlFor="meta-mode" className="block text-xs font-medium text-slate-700">
                  元数据模式（下次挂载生效）
                </label>
                <select
                  id="meta-mode"
                  className="rounded-md border border-slate-300 bg-white px-2 py-1.5 text-sm"
                  value={mountPrefs.metaMode}
                  onChange={(e) => setMountPrefs({ ...mountPrefs, metaMode: e.target.value as MountPrefs["metaMode"] })}
                >
                  <option value="sqlite">SQLite 按需读取（默认）</option>
                  <option value="resident">常驻索引（实验性）</option>
                </select>
                <p className="text-xs text-slate-500">
                  常驻模式会独占整个存储库，挂载时加载索引并额外占用内存。修改过的条目会回到按需读取，重新挂载可重建索引。
                </p>
              </div>

              <div className="grid grid-cols-3 gap-3">
                <div className="space-y-1">
                  <label className="block text-xs font-medium text-slate-700">
                    读缓存 MiB（<code className="font-mono">--cache</code>，0=禁用）
                  </label>
                  <input
                    type="number"
                    min={0}
                    max={8192}
                    value={mountPrefs.cacheMb}
                    onChange={(e) => {
                      const raw = e.target.value;
                      const n = raw === "" ? 0 : Math.max(0, Number(raw) || 0);
                      setMountPrefs({ ...mountPrefs, cacheMb: n });
                    }}
                    className="w-full rounded-lg border border-slate-300 px-3 py-1.5 text-xs font-mono"
                  />
                </div>
                <div className="space-y-1">
                  <label className="block text-xs font-medium text-slate-700">
                    后台去重间隔 (秒，0=关闭)
                  </label>
                  <input
                    type="number"
                    min={0}
                    value={mountPrefs.dedupIntervalSecs}
                    onChange={(e) =>
                      setMountPrefs({
                        ...mountPrefs,
                        dedupIntervalSecs: Math.max(0, Number(e.target.value) || 0),
                      })
                    }
                    className="w-full rounded-lg border border-slate-300 px-3 py-1.5 text-xs font-mono"
                  />
                </div>
                <div className="space-y-1">
                  <label className="block text-xs font-medium text-slate-700">
                    文件空闲阈值 (秒)
                  </label>
                  <input
                    type="number"
                    min={0}
                    value={mountPrefs.dedupIdleSecs}
                    onChange={(e) =>
                      setMountPrefs({
                        ...mountPrefs,
                        dedupIdleSecs: Math.max(0, Number(e.target.value) || 0),
                      })
                    }
                    className="w-full rounded-lg border border-slate-300 px-3 py-1.5 text-xs font-mono"
                  />
                </div>
              </div>

              <div className="space-y-1 text-xs text-slate-700">
                <label className="flex items-center gap-2 cursor-pointer">
                  <input
                    type="checkbox"
                    checked={mountPrefs.autoGc ?? (mountPrefs.metaMode === "resident")}
                    onChange={(e) => setMountPrefs({ ...mountPrefs, autoGc: e.target.checked })}
                  />
                  自动回收空 Pack
                </label>
                <p className="pl-6 text-slate-500">
                  每分钟检查一次，仅删除完全废弃的包。启用后独占存储库写入，不能同时挂载其他工作区。下次挂载生效。
                </p>
              </div>

              <div className="space-y-2 text-xs text-slate-700">
                <label className="flex items-center gap-2 cursor-pointer">
                  <input
                    type="checkbox"
                    checked={mountPrefs.fastRead}
                    onChange={(e) => setMountPrefs({ ...mountPrefs, fastRead: e.target.checked })}
                  />
                  极速读取模式（<code className="font-mono">--fast-read</code>，适合重复读取）
                </label>
                {mountPrefs.fastRead && (
                  <p className="pl-6 text-slate-600">
                    使用 Windows 持久文件缓存。卸载前请保存并关闭正在使用的文件。
                  </p>
                )}
              </div>

              <div className="space-y-1">
                <label className="block text-xs font-medium text-slate-700">
                  网络磁盘的 UNC 前缀（<code className="font-mono">--unc</code>，可选，例如 <code className="font-mono">\dedupfs\myshare</code>）
                </label>
                <input
                  value={mountPrefs.uncPrefix ?? ""}
                  onChange={(e) =>
                    setMountPrefs({
                      ...mountPrefs,
                      uncPrefix: e.target.value.trim() ? e.target.value : null,
                    })
                  }
                  placeholder="留空则自动生成"
                  className="w-full rounded-lg border border-slate-300 px-3 py-1.5 text-xs font-mono"
                />
              </div>
            </div>

            {/* Compatibility Active Workspace Selector (read-only if single ws, dropdown if multi-ws) */}
            <div className="space-y-1.5 pt-3 border-t border-slate-100">
              <label className="block text-xs font-medium text-slate-700">
                生效 Workspace（兼容旧多 Workspace Store）
              </label>
              <div className="flex items-center gap-3">
                {hasMultipleWorkspaces ? (
                  <select
                    value={activeWs}
                    onChange={(e) => setActiveWs(e.target.value)}
                    className="w-60 rounded-lg border border-slate-300 bg-white px-2.5 py-1.5 text-xs font-mono"
                  >
                    {meta?.workspaceNames.map((wName) => (
                      <option key={wName} value={wName}>
                        {wName}
                      </option>
                    ))}
                  </select>
                ) : (
                  <div className="px-3 py-1.5 rounded-lg bg-slate-100 text-xs font-mono text-slate-700">
                    {activeWs}（当前 Store 仅包含单一工作区）
                  </div>
                )}
                {hasMultipleWorkspaces && activeWs !== store.activeWorkspace && (
                  <button
                    type="button"
                    onClick={saveGuiPrefs}
                    className="px-3 py-1.5 rounded-lg bg-blue-600 text-white text-xs font-medium hover:bg-blue-700"
                  >
                    应用切换
                  </button>
                )}
              </div>
              <p className="text-[11px] text-slate-500">
                GUI 仅用于单虚拟盘视角，不提供新建或删除 Workspace；若旧 Store 中有多个 Workspace，可在此选择要生效的那一个。
              </p>
            </div>

            {/* Global dedupfs.exe override */}
            <div className="space-y-1.5 pt-3 border-t border-slate-100">
              <label className="block text-xs font-medium text-slate-700">
                外部挂载守护程序路径（可选覆盖，默认使用内置单文件模式）
              </label>
              <div className="flex gap-2">
                <input
                  value={exeOverride}
                  onChange={(e) => setExeOverride(e.target.value)}
                  placeholder="留空即使用内置单文件自托管模式（推荐）"
                  className="flex-1 rounded-lg border border-slate-300 px-3 py-1.5 text-xs font-mono"
                />
                <button
                  type="button"
                  onClick={async () => {
                    const p = await api.pickExe("选择外部 dedupfs.exe");
                    if (p) await saveExeOverride(p);
                  }}
                  className="px-3 py-1.5 rounded-lg border border-slate-300 text-xs text-slate-700 hover:bg-slate-50"
                >
                  浏览...
                </button>
                <button
                  type="button"
                  onClick={() => saveExeOverride(exeOverride.trim() || null)}
                  className="px-3 py-1.5 rounded-lg bg-slate-900 text-white text-xs font-medium hover:bg-slate-800"
                >
                  保存
                </button>
              </div>
              <div className="text-[11px] text-slate-500 font-mono">
                当前实际使用：{resolvedDedupfsExe || "内置单文件"}
              </div>
            </div>

            {/* Remove store from GUI list */}
            <div className="pt-3 border-t border-slate-100 flex items-center justify-between">
              <div className="text-xs">
                <div className="font-medium text-slate-800">从侧边栏移除此 Store</div>
                <div className="text-slate-500">仅从 GUI 列表移除，不会删除磁盘上的任何数据或卸载挂载</div>
              </div>
              <button
                type="button"
                onClick={removeFromList}
                className="flex items-center gap-1.5 px-3 py-1.5 rounded-lg border border-red-200 bg-red-50 text-red-700 text-xs font-medium hover:bg-red-100"
              >
                <Trash2 className="w-3.5 h-3.5" />
                从列表移除
              </button>
            </div>
          </div>
        )}
      </div>
    </div>
  );
}

export function LoginStartup({ onToast, onStatus }: Pick<Props, "onToast"> & { onStatus?: (value: string) => void }) {
  const [startup, setStartup] = useState("");
  const [report, setReport] = useState("");
  const [startupBusy, setStartupBusy] = useState(false);
  const [startupError, setStartupError] = useState("");

  const loginStartup = async (mode?: "off" | "background" | "window") => {
    setStartupBusy(true);
    setStartupError("");
    try {
      const [status, log] = await api.loginStartup(mode);
      setStartup(status);
      onStatus?.(status);
      setReport(log);
      if (mode) onToast("已更新当前用户的登录启动方式");
    } catch (e) {
      setStartupError(errorMessage(e));
    } finally {
      setStartupBusy(false);
    }
  };

  useEffect(() => { void loginStartup(); }, []);

  return (
    <section className="rounded-xl border border-slate-200 bg-white p-5 space-y-2">
      <div className="flex items-center justify-between gap-3">
        <label htmlFor="login-startup" className="font-semibold text-slate-900 text-sm">
          开机自启动
          <span className="ml-2 font-normal text-xs text-slate-500">当前 Windows 用户 · 全局设置</span>
        </label>
        <select
          id="login-startup"
          disabled={startupBusy || !startup}
          value={startup.split("-").at(-1)}
          onChange={(e) => loginStartup(e.target.value as "off" | "background" | "window")}
          className="rounded-lg border border-slate-300 px-2.5 py-1.5 text-xs disabled:opacity-50"
        >
          {!startup && <option value="">{startupBusy ? "读取中…" : "状态未知"}</option>}
          {startup === "stale" && <option disabled value="stale">请重新选择</option>}
          <option value="off">关闭</option>
          <option value="background">登录后仅后台挂载</option>
          <option value="window">登录后挂载并显示主窗口</option>
        </select>
      </div>
      <p className="text-xs text-slate-500">
        选择后立即生效。登录时按各库保存的设置自动挂载，手动打开或更新程序不会触发。
        {startup.startsWith("task-") && " 已启用无延迟登录任务。"}
        {startup.startsWith("run-") && " 使用 Windows 启动项，系统可能延迟启动。"}
        {startup === "stale" && " 启动项已禁用或程序路径已改变，请重新选择。"}
      </p>
      {startupError && <p role="alert" className="text-xs break-all text-rose-600">{startupError}</p>}
      {report && (
        <details className="text-xs text-slate-600">
          <summary className="cursor-pointer">上次自动挂载结果</summary>
          <p className="mt-2 max-h-32 overflow-auto whitespace-pre-wrap break-all">{report}</p>
        </details>
      )}
    </section>
  );
}
