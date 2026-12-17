import { useEffect, useMemo, useState } from "react";
import { ChevronDown, ChevronRight, FolderOpen, FolderPlus, X } from "lucide-react";
import {
  api,
  buildMountPointOptions,
  errorMessage,
  formatMountPoint,
  mountPointKey,
  normPathKey,
} from "../api";
import type { ActiveMountInfo, AppConfig } from "../types";

interface Props {
  availableDriveLetters: string[];
  usedDriveLetters: string[];
  activeMounts: ActiveMountInfo[];
  onClose: () => void;
  onUpdated: (cfg: AppConfig, toast: string) => void;
}

export function AddStoreModal({
  availableDriveLetters,
  usedDriveLetters,
  activeMounts,
  onClose,
  onUpdated,
}: Props) {
  const defaultFreeDrive = useMemo(() => {
    const usedSet = new Set(usedDriveLetters.map((d) => d.toUpperCase()));
    return (
      availableDriveLetters.find((d) => !usedSet.has(d.toUpperCase())) ??
      availableDriveLetters[0] ??
      "Z:"
    );
  }, [availableDriveLetters, usedDriveLetters]);

  const [mode, setMode] = useState<"existing" | "init">("init");
  const [path, setPath] = useState("");
  const [name, setName] = useState("");
  const [mountPoint, setMountPoint] = useState(defaultFreeDrive);
  const [mountPointTouched, setMountPointTouched] = useState(false);

  // Advanced init options (collapsed by default)
  const [showAdvanced, setShowAdvanced] = useState(false);
  const [codec, setCodec] = useState("zstd1");
  const [packSizeMb, setPackSizeMb] = useState(128);
  const [unityPreset, setUnityPreset] = useState(true);

  const [preview, setPreview] = useState<{ path: string; report: string } | null>(null);
  const upgrade = mode === "existing" && preview?.path === path.trim() ? preview : null;
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);

  // If the user picks an existing store that is already actively mounted, reflect its live drive letter!
  const matchedActiveMount = useMemo(() => {
    const trimmed = path.trim();
    if (!trimmed) return null;
    const key = normPathKey(trimmed);
    return activeMounts.find((m) => normPathKey(m.store) === key) ?? null;
  }, [path, activeMounts]);

  useEffect(() => {
    if (mode === "existing" && matchedActiveMount && !mountPointTouched) {
      setMountPoint(formatMountPoint(matchedActiveMount.mount_point));
    } else if (!matchedActiveMount && !mountPointTouched) {
      setMountPoint(defaultFreeDrive);
    }
  }, [mode, matchedActiveMount, mountPointTouched, defaultFreeDrive]);

  const driveOptions = useMemo(
    () =>
      buildMountPointOptions(
        [matchedActiveMount?.mount_point, mountPoint],
        availableDriveLetters,
      ),
    [availableDriveLetters, matchedActiveMount, mountPoint],
  );

  const pickDir = async () => {
    const selected = await api.pickFolder(
      mode === "existing" ? "选择已有 Store 目录" : "选择新建 Store 目录",
    );
    if (selected) {
      setPath(selected);
      if (!name.trim()) {
        const parts = selected.replace(/[\\/]+$/, "").split(/[\\/]/);
        setName(parts[parts.length - 1] || "");
      }
      setError(null);
    }
  };

  const submit = async () => {
    if (!path.trim()) {
      setError("请选择或输入 Store 目录路径");
      return;
    }
    setBusy(true);
    setError(null);
    try {
      if (mode === "existing") {
        if (upgrade) {
          await api.upgradeStore(upgrade.path);
          setPreview(null);
        } else {
          const report = await api.previewStoreUpgrade(path.trim());
          if (report) {
            setPreview({ path: path.trim(), report });
            return;
          }
        }
        const cfg = await api.addExistingStore(
          path.trim(),
          name.trim() || undefined,
          mountPoint || undefined,
        );
        onUpdated(cfg, "已添加 Store");
      } else {
        const cfg = await api.initNewStore({
          path: path.trim(),
          name: name.trim() || undefined,
          mountPoint: mountPoint || undefined,
          codec,
          packSizeMb,
          unityPreset,
        });
        onUpdated(cfg, "已初始化并添加新 Store");
      }
      onClose();
    } catch (e) {
      setError(errorMessage(e));
    } finally {
      setBusy(false);
    }
  };

  return (
    <div className="fixed inset-0 z-50 flex items-center justify-center bg-slate-900/40 backdrop-blur-[1px] p-4">
      <div className="w-full max-w-lg rounded-xl bg-white shadow-xl border border-slate-200 overflow-hidden">
        <div className="flex items-center justify-between px-5 py-3.5 border-b border-slate-200">
          <div className="font-semibold text-slate-900">添加 / 初始化 Store</div>
          <button
            onClick={onClose}
            disabled={busy}
            className="p-1 rounded-md text-slate-400 hover:text-slate-700 hover:bg-slate-100"
          >
            <X className="w-4 h-4" />
          </button>
        </div>

        <div className="p-5 space-y-4">
          <div className="grid grid-cols-2 gap-2 p-1 rounded-lg bg-slate-100">
            <button
              type="button"
              onClick={() => {
                setMode("init");
                setError(null);
              }}
              className={`flex items-center justify-center gap-1.5 py-1.5 rounded-md text-xs font-medium transition ${
                mode === "init"
                  ? "bg-white text-slate-900 shadow-xs"
                  : "text-slate-600 hover:text-slate-900"
              }`}
            >
              <FolderPlus className="w-3.5 h-3.5" />
              初始化新 Store
            </button>
            <button
              type="button"
              onClick={() => {
                setMode("existing");
                setError(null);
              }}
              className={`flex items-center justify-center gap-1.5 py-1.5 rounded-md text-xs font-medium transition ${
                mode === "existing"
                  ? "bg-white text-slate-900 shadow-xs"
                  : "text-slate-600 hover:text-slate-900"
              }`}
            >
              <FolderOpen className="w-3.5 h-3.5" />
              添加已有 Store
            </button>
          </div>

          <div className="space-y-1.5">
            <label className="block text-xs font-medium text-slate-700">Store 目录路径</label>
            <div className="flex gap-2">
              <input
                value={path}
                onChange={(e) => setPath(e.target.value)}
                placeholder={
                  mode === "existing"
                    ? "例如 F:\\my-store（需包含 store.json）"
                    : "例如 F:\\new-game-store"
                }
                className="flex-1 rounded-lg border border-slate-300 px-3 py-1.5 text-sm focus:outline-none focus:ring-2 focus:ring-blue-500/30 focus:border-blue-500"
              />
              <button
                type="button"
                onClick={pickDir}
                className="px-3 py-1.5 rounded-lg border border-slate-300 text-xs font-medium text-slate-700 hover:bg-slate-50"
              >
                浏览...
              </button>
            </div>
          </div>

          <div className="grid grid-cols-3 gap-3">
            <div className="col-span-2 space-y-1.5">
              <label className="block text-xs font-medium text-slate-700">
                显示名称 <span className="text-slate-400 font-normal">（可选）</span>
              </label>
              <input
                value={name}
                onChange={(e) => setName(e.target.value)}
                placeholder="默认取目录名"
                className="w-full rounded-lg border border-slate-300 px-3 py-1.5 text-sm focus:outline-none focus:ring-2 focus:ring-blue-500/30 focus:border-blue-500"
              />
            </div>

            <div className="space-y-1.5">
              <label className="block text-xs font-medium text-slate-700">默认挂载盘符</label>
              <select
                value={mountPoint}
                onChange={(e) => {
                  setMountPoint(e.target.value);
                  setMountPointTouched(true);
                }}
                className="w-full rounded-lg border border-slate-300 bg-white px-2.5 py-1.5 text-sm font-mono focus:outline-none focus:ring-2 focus:ring-blue-500/30 focus:border-blue-500"
              >
                {driveOptions.map((d) => {
                  const isLive =
                    matchedActiveMount &&
                    mountPointKey(matchedActiveMount.mount_point) === mountPointKey(d);
                  return (
                    <option key={d} value={d}>
                      {isLive ? `${d} (当前已挂载)` : d}
                    </option>
                  );
                })}
              </select>
            </div>
          </div>

          {mode === "init" && (
            <div className="rounded-lg border border-slate-200 overflow-hidden">
              <button
                type="button"
                onClick={() => setShowAdvanced((v) => !v)}
                className="w-full flex items-center justify-between px-3.5 py-2 bg-slate-50 hover:bg-slate-100/80 text-xs text-slate-700"
              >
                <span className="flex items-center gap-1.5 font-medium">
                  {showAdvanced ? (
                    <ChevronDown className="w-3.5 h-3.5 text-slate-500" />
                  ) : (
                    <ChevronRight className="w-3.5 h-3.5 text-slate-500" />
                  )}
                  高级选项
                </span>
                <span className="text-[11px] text-slate-500 font-mono">
                  {codec} · {packSizeMb} MiB{unityPreset ? " · Unity 预设" : ""}
                </span>
              </button>

              {showAdvanced && (
                <div className="p-3.5 space-y-3 bg-white border-t border-slate-200">
                  <div className="grid grid-cols-2 gap-3">
                    <div className="space-y-1">
                      <label className="block text-xs font-medium text-slate-700">压缩算法</label>
                      <select
                        value={codec}
                        onChange={(e) => setCodec(e.target.value)}
                        className="w-full rounded-lg border border-slate-300 px-2.5 py-1.5 text-xs bg-white focus:outline-none focus:ring-2 focus:ring-blue-500/30 focus:border-blue-500"
                      >
                        <option value="zstd1">zstd1（推荐，压缩率与速度均衡）</option>
                        <option value="lz4">lz4（极速读写，压缩率略低）</option>
                        <option value="none">none（不压缩，仅去重）</option>
                      </select>
                    </div>
                    <div className="space-y-1">
                      <label className="block text-xs font-medium text-slate-700">
                        Pack 目标大小 (MiB)
                      </label>
                      <input
                        type="number"
                        min={16}
                        max={2048}
                        value={packSizeMb}
                        onChange={(e) => setPackSizeMb(Number(e.target.value) || 128)}
                        className="w-full rounded-lg border border-slate-300 px-3 py-1.5 text-xs focus:outline-none focus:ring-2 focus:ring-blue-500/30 focus:border-blue-500"
                      />
                    </div>
                  </div>

                  <label className="flex items-start gap-2.5 p-2.5 rounded-lg bg-slate-50 border border-slate-200 cursor-pointer">
                    <input
                      type="checkbox"
                      checked={unityPreset}
                      onChange={(e) => setUnityPreset(e.target.checked)}
                      className="mt-0.5 rounded border-slate-300 text-blue-600"
                    />
                    <div className="text-xs">
                      <div className="font-medium text-slate-800">
                        应用 Unity 过滤预设（--unity-preset）
                      </div>
                      <div className="text-slate-500">
                        自动排除 Temp、Logs、Library/ShaderCache、Library/Bee 等临时缓存目录
                      </div>
                    </div>
                  </label>
                </div>
              )}
            </div>
          )}

          {upgrade && (
            <div className="rounded-lg border border-amber-300 bg-amber-50 p-3 text-xs text-amber-900 space-y-2">
              <p>检测到 v1 库，试转换通过。请保持卸载状态，确认后将校验数据并原地升级至 v2。</p>
              <p className="break-all">{upgrade.path}</p>
              <p>{upgrade.report}</p>
              <p>保留旧元数据。首次可写打开（包括挂载）前可用 migrate --rollback 回滚。需要独立副本请取消并用 migrate --to。</p>
            </div>
          )}

          {error && (
            <div className="rounded-lg bg-red-50 border border-red-200 px-3 py-2 text-xs text-red-700 whitespace-pre-wrap">
              {error}
            </div>
          )}
        </div>

        <div className="flex justify-end gap-2 px-5 py-3 bg-slate-50 border-t border-slate-200">
          <button
            type="button"
            onClick={onClose}
            disabled={busy}
            className="px-3.5 py-1.5 rounded-lg border border-slate-300 text-xs font-medium text-slate-700 hover:bg-white disabled:opacity-50"
          >
            取消
          </button>
          <button
            type="button"
            onClick={submit}
            disabled={busy}
            className="px-4 py-1.5 rounded-lg bg-blue-600 text-white text-xs font-medium hover:bg-blue-700 disabled:opacity-50"
          >
            {busy ? "处理中..." : upgrade ? "确认原地升级并添加" : mode === "existing" ? "添加到列表" : "初始化并添加"}
          </button>
        </div>
      </div>
    </div>
  );
}
