import type { FsckSummary } from "./types";

export function fsckStatus(initial: FsckSummary, recheck?: FsckSummary) {
  const current = recheck ?? initial;
  // The recheck validates metadata only. Never erase a failed payload check.
  if (initial.missing_chunks || initial.corrupt_chunks || current.missing_chunks || current.corrupt_chunks) {
    return "数据异常";
  }
  if (initial.fixed && !recheck) return "修复后尚未完成复查";
  if (current.mismatched_refcounts || current.orphan_chunks || current.pack_accounting_diffs) {
    return "需要维护";
  }
  return "正常";
}
