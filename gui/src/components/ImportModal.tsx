import { useState } from "react";
import { CheckCircle2, Download, Loader2, X } from "lucide-react";
import { api, errorMessage, fmtBytes, fmtNum } from "../api";
import type { ImportProgressEvent, ImportSummary } from "../types";

interface Props {
  storeId: string;
  initialTargetPath: string;
  initialUpdate: boolean;
  isMounted: boolean;
  mountPoint: string | null;
  onUnmountFirst: () => Promise<void>;
  onClose: () => void;
  onImported: () => void;
}

export function ImportModal({
  storeId,
  initialTargetPath,
  initialUpdate,
  isMounted,
  mountPoint,
  onUnmountFirst,
  onClose,
  onImported,
}: Props) {
  const [sourceDir, setSourceDir] = useState("");
  const [targetPath, setTargetPath] = useState(initialTargetPath);
  const [update, setUpdate] = useState(initialUpdate);
  const [extraExcludesRaw, setExtraExcludesRaw] = useState("");
  const [threads, setThreads] = useState(8);

  const [jobId, setJobId] = useState("");
  const [cancelling, setCancelling] = useState(false);
  const [streamPinned, setStreamPinned] = useState(false);
  const busy = !!jobId;
  const cancel = async () => {
    try {
      setCancelling(true);
      if (!await api.cancelImport(storeId, jobId)) setCancelling(false);
    } catch (e) {
      setCancelling(false);
      setError(errorMessage(e));
    }
  };
  const [progress, setProgress] = useState<ImportProgressEvent | null>(null);
  const meter = progress?.progress.pipeline;
  const [summary, setSummary] = useState<ImportSummary | null>(null);
  const [error, setError] = useState<string | null>(null);

  const pickSource = async () => {
    const selected = await api.pickFolder("选择要导入的本地目录");
    if (selected) {
      setSourceDir(selected);
      if (!targetPath.trim()) {
        const parts = selected.replace(/[\\/]+$/, "").split(/[\\/]/);
        setTargetPath(parts[parts.length - 1] || "");
      }
      setError(null);
    }
  };

  const handleImport = async () => {
    if (!sourceDir.trim()) {
      setError("请选择要导入的本地源目录");
      return;
    }
    const id = crypto.randomUUID();
    setJobId(id);
    setCancelling(false);
    setError(null);
    setProgress(null);
    try {
      const extraExcludes = extraExcludesRaw
        .split(/[,\n]/)
        .map((s) => s.trim())
        .filter(Boolean);
      const res = await api.runImport(
        {
          storeId,
          sourceDir: sourceDir.trim(),
          jobId: id,
          streamPinned,
          targetPath: targetPath.trim() || undefined,
          update,
          extraExcludes,
          threads,
        },
        (ev) => setProgress(ev),
      );
      setSummary(res);
      onImported();
    } catch (e) {
      setError(errorMessage(e));
    } finally {
      setJobId("");
    }
  };

  return (
    <div className="fixed inset-0 z-50 flex items-center justify-center bg-slate-900/40 backdrop-blur-[1px] p-4">
      <div className="w-full max-w-xl rounded-xl bg-white shadow-xl border border-slate-200 overflow-hidden">
        <div className="flex items-center justify-between px-5 py-3.5 border-b border-slate-200">
          <div className="flex items-center gap-2 font-semibold text-slate-900">
            <Download className="w-4 h-4 text-blue-600" />
            {update ? "增量同步外部目录 (--update)" : "导入外部目录到虚拟盘"}
          </div>
          <button
            onClick={onClose}
            disabled={busy}
            className="p-1 rounded-md text-slate-400 hover:text-slate-700 hover:bg-slate-100 disabled:opacity-40"
          >
            <X className="w-4 h-4" />
          </button>
        </div>

        <div className="p-5 space-y-4">
          {isMounted && !summary && (
            <div className="flex items-center justify-between gap-3 rounded-lg bg-amber-50 border border-amber-200 px-3.5 py-2.5 text-xs text-amber-800">
              <span>Store 当前挂载于 <b>{mountPoint}</b>，导入写入前需要先卸载。</span>
              <button
                type="button"
                onClick={onUnmountFirst}
                className="shrink-0 px-2.5 py-1 rounded-md bg-amber-600 text-white font-medium hover:bg-amber-700"
              >
                立即卸载 {mountPoint}
              </button>
            </div>
          )}

          {!summary ? (
            <>
              <div className="space-y-1.5">
                <label className="block text-xs font-medium text-slate-700">本地源目录</label>
                <div className="flex gap-2">
                  <input
                    value={sourceDir}
                    onChange={(e) => setSourceDir(e.target.value)}
                    disabled={busy}
                    placeholder="例如 D:\Projects\MyUnityGame"
                    className="flex-1 rounded-lg border border-slate-300 px-3 py-1.5 text-sm font-mono focus:outline-none focus:ring-2 focus:ring-blue-500/30 focus:border-blue-500 disabled:bg-slate-50"
                  />
                  <button
                    type="button"
                    onClick={pickSource}
                    disabled={busy}
                    className="px-3 py-1.5 rounded-lg border border-slate-300 text-xs font-medium text-slate-700 hover:bg-slate-50 disabled:opacity-50"
                  >
                    浏览...
                  </button>
                </div>
              </div>

              <div className="grid grid-cols-3 gap-3">
                <div className="col-span-2 space-y-1.5">
                  <label className="block text-xs font-medium text-slate-700">
                    盘内目标子目录 <span className="text-slate-400 font-normal">（留空则导入到根目录）</span>
                  </label>
                  <input
                    value={targetPath}
                    onChange={(e) => setTargetPath(e.target.value)}
                    disabled={busy}
                    placeholder="例如 evol_main"
                    className="w-full rounded-lg border border-slate-300 px-3 py-1.5 text-sm font-mono focus:outline-none focus:ring-2 focus:ring-blue-500/30 focus:border-blue-500 disabled:bg-slate-50"
                  />
                </div>
                <div className="space-y-1.5">
                  <label className="block text-xs font-medium text-slate-700">并发线程</label>
                  <input
                    type="number"
                    min={1}
                    max={64}
                    value={threads}
                    disabled={busy}
                    onChange={(e) => setThreads(Math.max(1, Number(e.target.value) || 8))}
                    className="w-full rounded-lg border border-slate-300 px-3 py-1.5 text-sm focus:outline-none focus:ring-2 focus:ring-blue-500/30 focus:border-blue-500 disabled:bg-slate-50"
                  />
                </div>
              </div>

              <div className="flex items-center gap-4 text-xs text-slate-700">
                <label className="flex items-center gap-2 cursor-pointer">
                  <input
                    type="checkbox"
                    checked={update}
                    disabled={busy}
                    onChange={(e) => setUpdate(e.target.checked)}
                  />
                  增量更新模式（<code className="font-mono">--update</code>，跳过未变更文件并清理已删除条目）
                </label>
              </div>

              <div className="space-y-1">
                <label className="block text-xs font-medium text-slate-700">
                  本次额外排除规则 <span className="text-slate-400 font-normal">（逗号分隔，叠加在 Store 规则之上）</span>
                </label>
                <input
                  value={extraExcludesRaw}
                  onChange={(e) => setExtraExcludesRaw(e.target.value)}
                  disabled={busy}
                  placeholder="例如 Builds, *.log"
                  className="w-full rounded-lg border border-slate-300 px-3 py-1.5 text-xs font-mono focus:outline-none focus:ring-2 focus:ring-blue-500/30 focus:border-blue-500 disabled:bg-slate-50"
                />
              </div>

              <label className="flex items-center gap-2 text-xs text-slate-700">
                <input type="checkbox" checked={streamPinned} disabled={busy}
                  onChange={(e) => setStreamPinned(e.target.checked)} />
                流式复制独立文件（只复制主数据流，支持分段取消）
              </label>
              {busy && (
                <div className="rounded-lg border border-blue-200 bg-blue-50/70 p-3.5 space-y-2">
                  <div className="flex items-center justify-between text-xs font-medium text-blue-900">
                    <span className="flex items-center gap-2">
                      <Loader2 className="w-3.5 h-3.5 animate-spin text-blue-600" />
                      {meter ? ({
                        prepare: "准备导入", scan: "扫描目录并导入", drain: "等待剩余文件写入",
                        sync_pack: "同步 Pack", sync_overlay: "同步独立文件", finalize: "提交元数据",
                      })[meter.stage] : "正在准备导入…"}
                    </span>
                    {progress && (
                      <span className="font-mono">
                        {progress.elapsedSecs.toFixed(1)}s · {progress.mbPerSec.toFixed(0)} MB/s
                      </span>
                    )}
                  </div>
                  <div className="text-xs">
                    {cancelling ? "已请求取消，等待当前 I/O 和已完成的批次写入结束…" : "取消后，更新和子目录导入可能保留已提交的内容。"}
                  </div>
                  {progress && (
                    <div className="grid grid-cols-3 gap-2 text-[11px] text-blue-800 font-mono">
                      <div>文件: {fmtNum(progress.progress.files)}</div>
                      <div>逻辑: {fmtBytes(progress.progress.logical_bytes)}</div>
                      <div>实际存储: {fmtBytes(progress.progress.stored_bytes)}</div>
                      {meter && <>
                        <div>扫描项 {fmtNum(meter.scanned)}</div>
                        <div>处理中 {meter.active} · 复制中 {meter.copying}</div>
                        <div>已提交 {fmtNum(meter.committed)}</div>
                        <div>分块 {fmtBytes(meter.chunk_bytes)}</div>
                        <div>复制 {fmtBytes(meter.copied_bytes)}</div>
                        <div>已同步 {fmtNum(meter.synced)}</div>
                        {meter.oldest_secs >= 5 && <div className="col-span-3">文件 #{meter.oldest_inode} 已处理 {meter.oldest_secs} 秒</div>}
                        {meter.idle_secs >= 15 && <div className="col-span-3 text-amber-800" role="status">
                          {meter.idle_secs} 秒未观察到进展。{meter.idle_secs >= 180 ? "请检查磁盘和源文件占用情况。" : meter.idle_secs >= 60 ? "系统 I/O 可能仍在等待。" : "正在等待 I/O 或任务完成。"}
                        </div>}
                      </>}
                      {update && (
                        <>
                          <div>未变: {fmtNum(progress.progress.unchanged_files)}</div>
                          <div>更新: {fmtNum(progress.progress.updated_files)}</div>
                          <div>移除: {fmtNum(progress.progress.removed_entries)}</div>
                        </>
                      )}
                    </div>
                  )}
                </div>
              )}
            </>
          ) : (
            <div className="rounded-lg bg-emerald-50 border border-emerald-200 p-4 space-y-2">
              <div className="flex items-center gap-2 text-emerald-800 font-semibold text-sm">
                <CheckCircle2 className="w-4 h-4" />
                导入完成（耗时 {summary.elapsed_secs.toFixed(1)}s）
              </div>
              <div className="grid grid-cols-2 gap-x-4 gap-y-1 text-xs text-emerald-900 font-mono">
                <div>处理文件：{fmtNum(summary.files)}（排除 {fmtNum(summary.excluded_entries)}）</div>
                <div>目录数量：{fmtNum(summary.dirs)}</div>
                <div>逻辑体积：{fmtBytes(summary.logical_bytes)}</div>
                <div>新增唯一：{fmtBytes(summary.new_unique_bytes)}</div>
                <div>实际落盘：{fmtBytes(summary.stored_bytes)}</div>
                <div>错误数量：{summary.errors}</div>
              </div>
            </div>
          )}

          {error && (
            <div className="rounded-lg bg-red-50 border border-red-200 px-3 py-2 text-xs text-red-700 whitespace-pre-wrap">
              {error}
            </div>
          )}
        </div>

        <div className="flex justify-end gap-2 px-5 py-3 bg-slate-50 border-t border-slate-200">
          {!summary ? (
            <>
              <button
                type="button"
                onClick={busy ? cancel : onClose}
                disabled={busy && (cancelling || meter?.stage === "finalize")}
                className="px-3.5 py-1.5 rounded-lg border border-slate-300 text-xs font-medium text-slate-700 hover:bg-white disabled:opacity-50"
              >
                {busy ? (cancelling ? "取消中…" : "取消导入") : "取消"}
              </button>
              <button
                type="button"
                onClick={handleImport}
                disabled={busy || isMounted || !sourceDir.trim()}
                className="px-4 py-1.5 rounded-lg bg-blue-600 text-white text-xs font-medium hover:bg-blue-700 disabled:opacity-50"
              >
                {busy ? "导入中..." : "开始导入"}
              </button>
            </>
          ) : (
            <button
              type="button"
              onClick={onClose}
              className="px-4 py-1.5 rounded-lg bg-blue-600 text-white text-xs font-medium hover:bg-blue-700"
            >
              完成
            </button>
          )}
        </div>
      </div>
    </div>
  );
}
