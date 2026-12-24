import type { CopyProgress, StoreDirEntry, SubtreeSummary, VcsInfo } from "./types";

// The source can change after the preview. Only a successful command confirms completion.
export function copyMeters(summary: SubtreeSummary | null, progress: CopyProgress) {
  function meter(done: number, estimate?: number) {
    const total = estimate && done <= estimate ? estimate : null;
    const percent = total ? Math.min(99, Math.floor(100 * done / total)) : null;
    return { done, total, percent };
  }
  // Older services send only the file count. Never compare that to a node total.
  const nodes = progress.dirs == null
    ? meter(progress.files, summary?.files)
    : meter(progress.files + progress.dirs,
        summary ? summary.files + summary.dirs + Number(summary.root_is_dir) : undefined);
  const overlay = summary?.overlay_bytes || progress.overlay_bytes
    ? meter(progress.overlay_bytes, summary?.overlay_bytes)
    : null;
  return { nodes, overlay };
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
