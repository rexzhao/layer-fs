import type { CopyProgress, StoreDirEntry, SubtreeSummary, VcsInfo } from "./types";

// The source can change after the preview. Only a successful command confirms completion.
export function copyPercent(summary: SubtreeSummary | null, progress: CopyProgress | null) {
  if (!summary || !progress) return null;
  const bytes = summary.overlay_bytes > 0 || progress.overlay_bytes > 0;
  const total = bytes ? summary.overlay_bytes : summary.files;
  const done = bytes ? progress.overlay_bytes : progress.files;
  return total > 0 && done <= total ? Math.min(99, Math.floor(100 * done / total)) : null;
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
