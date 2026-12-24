import type { CopyProgress, DeleteProgress, StoreDirEntry, SubtreeSummary, VcsInfo } from "./types";

export function copyMeters(summary: SubtreeSummary | null, progress: CopyProgress) {
  // Older services send only the file count. Never compare that to a node total.
  const done = progress.files + (progress.dirs ?? 0);
  const estimate = progress.dirs == null ? summary?.files
    : summary && summary.files + summary.dirs + Number(summary.root_is_dir);
  const total = estimate && done <= estimate ? estimate : null;
  // Only the command result confirms completion.
  const percent = total ? Math.min(99, Math.floor(100 * done / total)) : null;
  const bytes = progress.overlay_bytes;
  const expected = summary?.overlay_bytes;
  const overlay = expected || bytes
    ? { done: bytes, total: expected && bytes <= expected ? expected : null }
    : null;
  return { nodes: { done, total, percent }, overlay };
}

const deleteStages = {
  scan: ["1/7 扫描节点并检查占用", "节点"],
  directories: ["2/7 清理目录项", "批"],
  references: ["3/7 统计数据块引用", "节点"],
  chunks: ["4/7 更新数据块引用", "块"],
  inodes: ["5/7 删除节点记录", "节点"],
  commit: ["6/7 提交删除事务", null],
  cleanup: ["7/7 清理缓存和 Overlay", "项"],
  legacy: ["正在删除，旧版挂载服务不提供实时进度", null],
} as const;

export function deleteMeter(summary: SubtreeSummary | null, progress: DeleteProgress | null) {
  if (!progress) return { label: "正在准备删除…", unit: null, meter: null };
  const { phase, done } = progress;
  const [label, unit] = deleteStages[phase];
  const estimate = progress.total || (phase === "scan" && summary
    ? summary.files + summary.dirs + Number(summary.root_is_dir) : 0);
  const total = estimate && done <= estimate ? estimate : null;
  const percent = total ? Math.floor(100 * done / total) : null;
  return { label, unit, meter: unit ? { done, total, percent } : null };
}

export function remainingSeconds(done: number, total: number | null, rate: number) {
  return total && done < total && rate > 0 ? Math.ceil((total - done) / rate) : null;
}

// Keep sampling through idle intervals so a stalled operation drops to zero.
export function operationSpeedometer() {
  const samples = [{ elapsed: 0, done: 0 }];
  return (elapsed: number, done: number) => {
    samples.push({ elapsed, done });
    while (samples[1].elapsed <= elapsed - 5) samples.shift();
    const first = samples[0];
    return elapsed > first.elapsed ? (done - first.done) / (elapsed - first.elapsed) : 0;
  };
}

export function formatDuration(seconds: number) {
  const whole = Math.floor(seconds);
  return [Math.floor(whole / 3600), Math.floor(whole / 60) % 60, whole % 60]
    .map(n => String(n).padStart(2, "0")).join(":");
}

export function renameSelectionEnd(entry: Pick<StoreDirEntry, "name" | "is_dir">) {
  const dot = entry.name.lastIndexOf(".");
  return !entry.is_dir && dot > 0 ? dot : entry.name.length;
}

export const rowHeight = 76;
const overscan = 5;

export function visibleRange(count: number, scrollTop: number, height: number) {
  const top = Math.max(0, Math.min(scrollTop, count * rowHeight - height));
  const start = Math.max(0, Math.floor(top / rowHeight) - overscan);
  const end = Math.min(count, Math.ceil((top + height) / rowHeight) + overscan);
  return { start, end };
}

export function filterEntries(entries: StoreDirEntry[], query: string, vcs: Map<string, VcsInfo | null>) {
  const q = query.trim().toLowerCase();
  if (!q) return entries;
  return entries.filter(e => e.name.toLowerCase().includes(q) ||
    (e.vcs_candidate && vcs.get(e.rel_path)?.branch.toLowerCase().includes(q)));
}

// Include off-screen repositories when searching, even if no filename matches.
export function probePaths(entries: StoreDirEntry[], start: number, end: number,
  known: Map<string, VcsInfo | null>) {
  const paths: string[] = [];
  for (let i = start; i < end; i++) {
    const e = entries[i];
    if (e.vcs_candidate && !known.has(e.rel_path)) paths.push(e.rel_path);
  }
  return paths;
}

export async function probeBranches(paths: string[], detect: (paths: string[]) => Promise<(VcsInfo | null)[]>,
  known: Map<string, VcsInfo | null>, signal: AbortSignal, changed: () => void) {
  for (let i = 0; i < paths.length && !signal.aborted; i += 32) {
    const batch = paths.slice(i, i + 32);
    const results = await detect(batch);
    if (signal.aborted) return;
    batch.forEach((path, j) => known.set(path, results[j]));
    if (results.some(Boolean)) changed();
  }
}
