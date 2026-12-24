import { useEffect, useState } from "react";
import { AlertTriangle, Loader2, Trash2, X } from "lucide-react";
import { api, errorMessage, fmtBytes, fmtNum } from "../api";
import { deleteMeter } from "../directory";
import type { DeleteProgress, DeleteResult, StoreDirEntry, SubtreeSummary } from "../types";
import { OperationProgress } from "./OperationProgress";

interface Props {
  storeId: string;
  mountPoint: string | null;
  entry: StoreDirEntry;
  onClose: () => void;
  onDeleted: (res: DeleteResult) => void;
}

export function DeleteModal({ storeId, mountPoint, entry, onClose, onDeleted }: Props) {
  const [summary, setSummary] = useState<SubtreeSummary | null>(null);
  const [loadingSummary, setLoadingSummary] = useState(entry.is_dir);
  const [busy, setBusy] = useState(false);
  const [progress, setProgress] = useState<DeleteProgress | null>(null);
  const [error, setError] = useState<string | null>(null);

  useEffect(() => {
    if (!entry.is_dir) return;
    let cancelled = false;
    setLoadingSummary(true);
    api
      .getSubtreeSummary(storeId, entry.rel_path)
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
  }, [storeId, entry.rel_path, entry.is_dir]);

  const handleConfirm = async () => {
    setProgress(null);
    setBusy(true);
    setError(null);
    try {
      const res = await api.deleteStorePath(storeId, entry.rel_path, setProgress);
      onDeleted(res);
      onClose();
    } catch (e) {
      setError(errorMessage(e));
    } finally {
      setBusy(false);
    }
  };

  const fullPath = mountPoint
    ? `${mountPoint.replace(/[\\/]+$/, "")}\\${entry.rel_path.replace(/\//g, "\\")}`
    : `/${entry.rel_path}`;

  return (
    <div className="fixed inset-0 z-50 flex items-center justify-center bg-slate-900/40 backdrop-blur-[1px] p-4">
      <div className="w-full max-w-md max-h-full rounded-xl bg-white shadow-xl border border-slate-200 overflow-y-auto">
        <div className="flex items-center justify-between px-5 py-3.5 border-b border-slate-200">
          <div className="flex items-center gap-2 font-semibold text-slate-900">
            <Trash2 className="w-4 h-4 text-red-600" />
            快速删除{entry.is_dir ? "目录" : "文件"}
            <span className="text-[11px] font-normal px-2 py-0.5 rounded-full bg-slate-100 text-slate-600">
              {mountPoint ? "在线极速删除" : "离线极速删除"}
            </span>
          </div>
          <button
            onClick={onClose}
            disabled={busy}
            className="p-1 rounded-md text-slate-400 hover:text-slate-700 hover:bg-slate-100 disabled:opacity-40"
          >
            <X className="w-4 h-4" />
          </button>
        </div>

        <div className="p-5 space-y-3.5">
          <div className="rounded-lg bg-red-50 border border-red-200 p-3 flex items-start gap-2.5 text-xs text-red-800">
            <AlertTriangle className="w-4 h-4 text-red-600 shrink-0 mt-0.5" />
            <div>
              <div className="font-semibold">此操作将永久删除且不经过回收站，无法撤销。</div>
              <div className="mt-0.5 text-red-700/90">
                Store 内直接单事务删除（若目录内有文件被其他程序打开占用，会自动中止保护）。
              </div>
            </div>
          </div>

          <div className="rounded-lg border border-slate-200 bg-slate-50 px-3.5 py-2.5 space-y-1.5 text-xs">
            <div className="font-mono text-slate-900 font-semibold break-all">{fullPath}</div>
            {entry.is_dir ? (
              loadingSummary ? (
                <div className="flex items-center gap-1.5 text-slate-500">
                  <Loader2 className="w-3.5 h-3.5 animate-spin" />
                  正在统计目录包含的文件数量...
                </div>
              ) : summary ? (
                <div className="text-slate-600 font-mono">
                  包含 <b>{fmtNum(summary.files)}</b> 个文件、<b>{fmtNum(summary.dirs)}</b> 个子目录 ·{" "}
                  <b>{fmtBytes(summary.logical_bytes)}</b>
                  {summary.overlay_bytes > 0 && (
                    <span className="text-amber-700">（Overlay {fmtBytes(summary.overlay_bytes)}）</span>
                  )}
                </div>
              ) : null
            ) : (
              <div className="text-slate-600 font-mono">文件大小：{fmtBytes(entry.size)}</div>
            )}
          </div>

          {busy && <OperationProgress deleting {...deleteMeter(summary, progress)} />}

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
            onClick={handleConfirm}
            disabled={busy}
            className="flex items-center gap-1.5 px-4 py-1.5 rounded-lg bg-red-600 text-white text-xs font-medium hover:bg-red-700 disabled:opacity-50"
          >
            {busy ? <Loader2 className="w-3.5 h-3.5 animate-spin" /> : <Trash2 className="w-3.5 h-3.5" />}
            {busy ? "正在删除..." : "确认永久删除"}
          </button>
        </div>
      </div>
    </div>
  );
}
