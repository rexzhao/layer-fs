import { useEffect, useMemo, useState } from "react";
import {
  AlertTriangle,
  CheckCircle2,
  Copy,
  FolderOpen,
  Loader2,
  Terminal,
  X,
} from "lucide-react";
import { api, errorMessage, fmtBytes, fmtNum } from "../api";
import { copyMeters } from "../directory";
import type { CopyProgress, CopyResult, SubtreeSummary } from "../types";

interface Props {
  storeId: string;
  mountPoint: string | null;
  initialSrc: string;
  onClose: () => void;
  onCopied: () => void;
}

function stripMountPrefix(input: string, mountPoint: string | null): string {
  const trimmed = input.trim();
  if (!mountPoint) return trimmed.replace(/^[/\\]+/, "").replace(/\\/g, "/");
  const normMp = mountPoint.replace(/[\\/]+$/, "").toLowerCase();
  const normIn = trimmed.replace(/\//g, "\\");
  if (normIn.toLowerCase().startsWith(normMp + "\\")) {
    return normIn.slice(normMp.length + 1).replace(/\\/g, "/");
  }
  return trimmed.replace(/^[/\\]+/, "").replace(/\\/g, "/");
}

function defaultDstFor(src: string): string {
  const clean = src.replace(/^[/\\]+|[/\\]+$/g, "").replace(/\\/g, "/");
  if (!clean) return "";
  return `${clean}_copy`;
}

function CopyBar({ label, meter, format, color }: {
  label: string;
  meter: ReturnType<typeof copyMeters>["nodes"];
  format: (n: number) => string;
  color: string;
}) {
  const { done, total, percent } = meter;
  return (
    <div className="space-y-1.5">
      <div className="flex items-center justify-between gap-2">
        <span className="font-medium text-slate-800">{label}</span>
        <span className="tabular-nums text-slate-600">
          {format(done)}{total !== null && ` / ${format(total)}`}
          {percent !== null && <b className="ml-2 text-slate-800">约 {percent}%</b>}
        </span>
      </div>
      <div role="progressbar" aria-label={label} aria-valuenow={percent ?? undefined}
        className="h-2 overflow-hidden rounded-full bg-slate-200">
        <div className={`h-full rounded-full ${color} ${percent === null ? "mx-auto animate-pulse" : "transition-all"}`}
          style={{ width: percent === null ? "30%" : `${percent}%` }} />
      </div>
    </div>
  );
}

export function CopyModal({ storeId, mountPoint, initialSrc, onClose, onCopied }: Props) {
  const [src, setSrc] = useState(initialSrc);
  const [dst, setDst] = useState(() => defaultDstFor(initialSrc));
  const [into, setInto] = useState(false);
  const [keepGoing, setKeepGoing] = useState(true);
  const [showAdvanced, setShowAdvanced] = useState(false);

  const [summary, setSummary] = useState<SubtreeSummary | null>(null);
  const [loadingSummary, setLoadingSummary] = useState(false);
  const [dstExists, setDstExists] = useState<boolean | null>(null);

  const [busy, setBusy] = useState(false);
  const [progress, setProgress] = useState<CopyProgress | null>(null);
  const [deduping, setDeduping] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [result, setResult] = useState<CopyResult | null>(null);

  const normalizedSrc = useMemo(() => stripMountPrefix(src, mountPoint), [src, mountPoint]);
  const normalizedDst = useMemo(() => stripMountPrefix(dst, mountPoint), [dst, mountPoint]);

  useEffect(() => {
    setSummary(null);
    if (!normalizedSrc) {
      setLoadingSummary(false);
      return;
    }
    let cancelled = false;
    setLoadingSummary(true);
    api
      .getSubtreeSummary(storeId, normalizedSrc)
      .then((s) => {
        if (!cancelled) setSummary(s);
      })
      .catch(() => {
        if (!cancelled) setSummary(null);
      })
      .finally(() => {
        if (!cancelled) setLoadingSummary(false);
      });
    return () => {
      cancelled = true;
    };
  }, [storeId, normalizedSrc]);

  useEffect(() => {
    if (!normalizedDst) {
      setDstExists(null);
      return;
    }
    let cancelled = false;
    const t = setTimeout(() => {
      api
        .checkStorePath(storeId, normalizedDst)
        .then((exists) => {
          if (!cancelled) setDstExists(exists);
        })
        .catch(() => {
          if (!cancelled) setDstExists(null);
        });
    }, 180);
    return () => {
      cancelled = true;
      clearTimeout(t);
    };
  }, [storeId, normalizedDst]);

  const conflictError = useMemo(() => {
    if (!normalizedDst) return null;
    if (!into && dstExists !== null) {
      return "目标路径已存在（cp 不会覆盖已有路径，请换一个名称或勾选 --into）";
    }
    if (into && dstExists === false) {
      return "勾选 --into 时，目标路径必须是目录而不能是文件";
    }
    return null;
  }, [normalizedDst, into, dstExists]);

  const handlePreDedup = async () => {
    setDeduping(true);
    setError(null);
    try {
      await api.runDedup(storeId, 0);
      if (normalizedSrc) {
        const refreshed = await api.getSubtreeSummary(storeId, normalizedSrc);
        setSummary(refreshed);
      }
    } catch (e) {
      setError(errorMessage(e));
    } finally {
      setDeduping(false);
    }
  };

  const handleCopy = async () => {
    if (!normalizedSrc || !normalizedDst) {
      setError("源路径和目标路径都不能为空");
      return;
    }
    if (conflictError) {
      setError(conflictError);
      return;
    }
    setProgress(null);
    setBusy(true);
    setError(null);
    try {
      const res = await api.copyStorePath({
        storeId,
        src: normalizedSrc,
        dst: normalizedDst,
        into,
        keepGoing,
      }, setProgress);
      setResult(res);
      onCopied();
    } catch (e) {
      setError(errorMessage(e));
    } finally {
      setBusy(false);
    }
  };

  const meters = progress && copyMeters(summary, progress);
  const overlayRatio =
    summary && summary.logical_bytes > 0
      ? (summary.overlay_bytes / summary.logical_bytes) * 100
      : 0;

  return (
    <div className="fixed inset-0 z-50 flex items-center justify-center bg-slate-900/40 backdrop-blur-[1px] p-4">
      <div className="w-full max-w-xl max-h-full rounded-xl bg-white shadow-xl border border-slate-200 overflow-y-auto">
        <div className="flex items-center justify-between px-5 py-3.5 border-b border-slate-200">
          <div className="flex items-center gap-2 font-semibold text-slate-900">
            <Copy className="w-4 h-4 text-blue-600" />
            复制目录
            <span className="text-[11px] font-normal px-2 py-0.5 rounded-full bg-slate-100 text-slate-600">
              {mountPoint ? `在线管道 · ${mountPoint}` : "离线直接复制"}
            </span>
          </div>
          <button
            onClick={onClose}
            disabled={busy}
            className="p-1 rounded-md text-slate-400 hover:text-slate-700 hover:bg-slate-100"
          >
            <X className="w-4 h-4" />
          </button>
        </div>

        {!result ? (
          <>
            <fieldset disabled={busy || deduping} className="min-w-0 p-5 space-y-4">
              <div className="space-y-1.5">
                <label className="block text-xs font-medium text-slate-700">
                  源路径{" "}
                  <span className="text-slate-400 font-normal">
                    （Store 相对路径，也可直接粘贴 {mountPoint ?? "Z:"}\...）
                  </span>
                </label>
                <input
                  value={src}
                  onChange={(e) => setSrc(e.target.value)}
                  placeholder="例如 evol_main 或 Assets/Prefabs"
                  className="w-full rounded-lg border border-slate-300 px-3 py-1.5 text-sm font-mono focus:outline-none focus:ring-2 focus:ring-blue-500/30 focus:border-blue-500"
                />
              </div>

              <div className="space-y-1.5">
                <label className="block text-xs font-medium text-slate-700">目标路径</label>
                <input
                  value={dst}
                  onChange={(e) => setDst(e.target.value)}
                  placeholder="例如 evol_feat_shop"
                  autoFocus
                  className="w-full rounded-lg border border-slate-300 px-3 py-1.5 text-sm font-mono focus:outline-none focus:ring-2 focus:ring-blue-500/30 focus:border-blue-500"
                />
                {normalizedDst && (
                  <div className="flex items-center justify-between text-xs">
                    <span className="text-slate-500 truncate">
                      {mountPoint
                        ? `${mountPoint.replace(/[\\/]+$/, "")}\\${normalizedDst.replace(/\//g, "\\")}`
                        : `/${normalizedDst}`}
                    </span>
                    {conflictError ? (
                      <span className="text-red-600 font-medium shrink-0 ml-2">路径冲突</span>
                    ) : (
                      <span className="text-emerald-600 font-medium shrink-0 ml-2">✓ 路径可用</span>
                    )}
                  </div>
                )}
                {conflictError && <div className="text-xs text-red-600">{conflictError}</div>}
              </div>

              {/* Subtree / Overlay insight */}
              <div hidden={busy} className="rounded-lg border border-slate-200 bg-slate-50 px-3.5 py-2.5 text-xs space-y-1.5">
                {loadingSummary ? (
                  <div className="flex items-center gap-2 text-slate-500">
                    <Loader2 className="w-3.5 h-3.5 animate-spin" />
                    正在统计源目录块与 Overlay 分布...
                  </div>
                ) : summary ? (
                  <>
                    <div className="flex items-center justify-between text-slate-700">
                      <span>
                        共 <b>{fmtNum(summary.files)}</b> 文件、<b>{fmtNum(summary.dirs)}</b> 目录，总逻辑体积{" "}
                        <b>{fmtBytes(summary.logical_bytes)}</b>
                      </span>
                      <span className="text-emerald-700 font-medium">
                        {(100 - overlayRatio).toFixed(1)}% 零拷贝共享
                      </span>
                    </div>
                    {summary.overlay_bytes > 0 ? (
                      <div className="flex items-center justify-between gap-2 pt-1 border-t border-slate-200/80 text-amber-700">
                        <span className="flex items-center gap-1.5">
                          <AlertTriangle className="w-3.5 h-3.5 shrink-0" />
                          包含 {fmtBytes(summary.overlay_bytes)}（{fmtNum(summary.overlay_files)} 文件）未去重 Overlay，复制时会真实拷贝这部分
                        </span>
                        <button
                          type="button"
                          onClick={handlePreDedup}
                          disabled={deduping}
                          className="shrink-0 px-2 py-0.5 rounded bg-amber-100 hover:bg-amber-200 text-amber-900 font-medium disabled:opacity-50"
                        >
                          {deduping ? "去重中..." : "先去重"}
                        </button>
                      </div>
                    ) : (
                      <div className="text-emerald-700">
                        预计无需复制 Overlay 数据，仍需写入目录和文件信息。
                      </div>
                    )}
                  </>
                ) : (
                  <div className="text-slate-500">输入有效的源路径后将展示零拷贝比例与 Overlay 预估</div>
                )}
              </div>

              <div hidden={busy}>
                <button
                  type="button"
                  onClick={() => setShowAdvanced((v) => !v)}
                  className="text-xs text-slate-500 hover:text-slate-800"
                >
                  {showAdvanced ? "▾ 收起高级选项" : "▸ 高级选项 (--into / -k)"}
                </button>
                {showAdvanced && (
                  <div className="mt-2 space-y-2 pl-2 text-xs text-slate-700">
                    <label className="flex items-center gap-2 cursor-pointer">
                      <input
                        type="checkbox"
                        checked={into}
                        onChange={(e) => setInto(e.target.checked)}
                      />
                      复制到已有目标目录内部（<code className="font-mono">--into</code>）
                    </label>
                    <label className="flex items-center gap-2 cursor-pointer">
                      <input
                        type="checkbox"
                        checked={keepGoing}
                        onChange={(e) => setKeepGoing(e.target.checked)}
                      />
                      遇到被锁定或异常条目时跳过继续（<code className="font-mono">-k</code>）
                    </label>
                  </div>
                )}
              </div>

              {busy && (
                <div className="space-y-3 rounded-lg border border-blue-100 bg-blue-50 px-3.5 py-3 text-xs">
                  {progress && meters ? (
                    <>
                      <CopyBar label={progress.dirs == null ? "文件复制进度" : "节点复制进度"}
                        meter={meters.nodes} format={fmtNum} color="bg-blue-600" />
                      {meters.overlay && (
                        <CopyBar label="Overlay 写入进度" meter={meters.overlay} format={fmtBytes} color="bg-teal-600" />
                      )}
                      <div className="flex flex-wrap justify-between gap-1 text-slate-600">
                        <span>已复制 {fmtNum(progress.files)} 个文件
                          {progress.dirs != null && `、${fmtNum(progress.dirs)} 个目录`}</span>
                        {progress.finalizing && <span role="status">正在提交并刷新缓存…</span>}
                      </div>
                    </>
                  ) : (
                    <div role="status" className="text-slate-600">
                      正在准备复制…{mountPoint && " 旧版挂载服务可能只返回最终结果。"}
                    </div>
                  )}
                </div>
              )}

              {error && (
                <div className="rounded-lg bg-red-50 border border-red-200 px-3 py-2 text-xs text-red-700 whitespace-pre-wrap">
                  {error}
                </div>
              )}
            </fieldset>

            <div className="flex justify-end gap-2 px-5 py-3 bg-slate-50 border-t border-slate-200">
              <button
                type="button"
                onClick={onClose}
                disabled={busy}
                className="px-3.5 py-1.5 rounded-lg border border-slate-300 text-xs font-medium text-slate-700 hover:bg-white"
              >
                取消
              </button>
              <button
                type="button"
                onClick={handleCopy}
                disabled={busy || deduping || Boolean(conflictError) || !normalizedSrc || !normalizedDst}
                className="flex items-center gap-1.5 px-4 py-1.5 rounded-lg bg-blue-600 text-white text-xs font-medium hover:bg-blue-700 disabled:opacity-50"
              >
                {busy ? <Loader2 className="w-3.5 h-3.5 animate-spin" /> : <Copy className="w-3.5 h-3.5" />}
                {busy ? (progress?.finalizing ? "正在完成复制…" : "正在复制…") : "开始复制"}
              </button>
            </div>
          </>
        ) : (
          <>
            <div className="p-5 space-y-4">
              <div className="rounded-lg bg-emerald-50 border border-emerald-200 p-3.5 space-y-1">
                <div className="flex items-center gap-2 text-emerald-800 font-semibold text-sm">
                  <CheckCircle2 className="w-4 h-4" />
                  {result.details.length ? "复制结束，部分条目已跳过" : "复制完成"}（耗时 {result.elapsedSecs.toFixed(2)}s）
                </div>
                <div className="text-xs text-emerald-700 font-mono">{result.summaryText}</div>
                {result.dstMountedPath && (
                  <div className="text-xs text-emerald-800/80 pt-0.5">
                    目标位置：<span className="font-mono">{result.dstMountedPath}</span>
                  </div>
                )}
              </div>

              {result.details.length > 0 && (
                <div className="rounded-lg bg-amber-50 border border-amber-200 p-3 text-xs text-amber-800 max-h-28 overflow-auto">
                  <div className="font-medium mb-1">跳过条目（{result.details.length}）：</div>
                  {result.details.map((d, idx) => (
                    <div key={idx} className="font-mono">
                      • {d}
                    </div>
                  ))}
                </div>
              )}
            </div>

            <div className="flex items-center justify-between px-5 py-3 bg-slate-50 border-t border-slate-200">
              <div className="flex gap-2">
                {result.dstMountedPath && (
                  <>
                    <button
                      type="button"
                      onClick={() => api.openInExplorer(result.dstMountedPath!)}
                      className="flex items-center gap-1.5 px-3 py-1.5 rounded-lg border border-slate-300 bg-white text-xs font-medium text-slate-700 hover:bg-slate-100"
                    >
                      <FolderOpen className="w-3.5 h-3.5" />
                      打开目录
                    </button>
                    <button
                      type="button"
                      onClick={() => api.openInTerminal(result.dstMountedPath!)}
                      className="flex items-center gap-1.5 px-3 py-1.5 rounded-lg border border-slate-300 bg-white text-xs font-medium text-slate-700 hover:bg-slate-100"
                    >
                      <Terminal className="w-3.5 h-3.5" />
                      打开终端
                    </button>
                  </>
                )}
              </div>
              <button
                type="button"
                onClick={onClose}
                className="px-4 py-1.5 rounded-lg bg-blue-600 text-white text-xs font-medium hover:bg-blue-700"
              >
                完成
              </button>
            </div>
          </>
        )}
      </div>
    </div>
  );
}
