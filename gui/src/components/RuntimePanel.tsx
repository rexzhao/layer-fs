import { fmtBytes, fmtNum } from "../api";
import type { RuntimeStats } from "../types";

function time(seconds: number) {
  return new Date(seconds * 1000).toLocaleString("zh-CN", { hour12: false });
}

function lastRun(run: [number, boolean] | null, pending = false) {
  if (!run) return "尚未执行";
  return `${time(run[0])} · ${!run[1] ? "失败" : pending ? "未完成" : "成功"}`;
}

export function RuntimePanel({ stats }: { stats: RuntimeStats }) {
  const { cache, maintenance, overlay, uptime_secs: up } = stats;
  const { dedup, last_error: error } = maintenance;
  const sweep = dedup?.[2];
  const probes = cache.hits + cache.misses;
  const hitRate = probes ? `${(100 * cache.hits / probes).toFixed(1)}%` : "暂无读取";
  return (
    <details className="shrink-0 max-h-[35%] overflow-auto border-b border-slate-200 bg-white text-xs text-slate-600">
      <summary className="cursor-pointer px-6 py-2 hover:bg-slate-50">
        <strong className="text-slate-800">运行状态</strong>
        {" · "}{Math.floor(up / 3600)} 时 {Math.floor(up / 60) % 60} 分 {up % 60} 秒
        {" · "}文件句柄 {fmtNum(stats.open_files)} · 目录句柄 {fmtNum(stats.open_dirs)}
        {" · "}待刷盘节点 {fmtNum(stats.dirty_inodes)}
        {stats.dedup_running && <span className="text-blue-700"> · 正在去重</span>}
        {error && <span className="text-amber-700"> · 累计维护错误 {maintenance.errors}</span>}
      </summary>
      <div className="grid gap-x-6 gap-y-2 px-6 pb-3 lg:grid-cols-2 tabular-nums">
        <div>块缓存 {cache.limit ? `${fmtBytes(cache.bytes)} / ${fmtBytes(cache.limit)} · 命中 ${hitRate} · 淘汰 ${fmtNum(cache.evictions)} 块` : "已关闭"}</div>
        <div>待更新大小的文件逻辑总量 {stats.dirty_logical_bytes === null ? "暂不可用" : fmtBytes(stats.dirty_logical_bytes)}</div>
        {stats.handles && <div className="col-span-full">
          WinFsp 引用 {fmtNum(stats.handles.live_refs)}（累计获取 {fmtNum(stats.handles.refs_acquired)}
          {" · "}释放 {fmtNum(stats.handles.refs_released)}）
          {" · "}Cleanup {fmtNum(stats.handles.cleanups)}
          {" · "}无效释放 {fmtNum(stats.handles.stale_releases)}
          {" · "}Pack 读取器 {fmtNum(stats.handles.pack_readers)}
        </div>}
        <div>元数据刷盘 {lastRun(maintenance.flush)}</div>
        <div>WAL {stats.wal_bytes === null ? "—" : fmtBytes(stats.wal_bytes)} · 检查点 {lastRun(maintenance.checkpoint, stats.checkpoint_pending)}</div>
        <div title="包含仍在使用、被排除和尚未达到空闲时间的文件">
          Overlay {overlay ? `${fmtNum(overlay[0])} 个文件 · ${fmtBytes(overlay[1])}` : "暂不可用"}
        </div>
        <div>最近去重 {dedup ? `${time(dedup[0])} · ${dedup[1]} ms${sweep ? "" : " · 失败"}` : "尚未执行"}</div>
        {sweep && dedup && <div className="col-span-full">
          扫描 {fmtNum(sweep.scanned)} · 已去重 {fmtNum(sweep.deduped_files)}
          {" · "}占用 {sweep.skipped_busy} · 已变更 {sweep.skipped_changed} · 过滤 {sweep.skipped_filtered}
          {" · "}候选扫描 {(sweep.candidate_scan_us / 1000).toFixed(2)} ms
          {" · "}提交等锁 {(sweep.commit_wait_us / 1000).toFixed(2)} ms
          {" · "}回收 {fmtBytes(sweep.reclaimed_overlay_bytes)}
          {dedup[1] > 0 && ` · ${fmtBytes(1000 * sweep.raw_bytes / dedup[1])}/s`}
        </div>}
        {error && <div className="col-span-full break-all text-amber-700">最近维护错误 {time(error[0])} · {error[1]}</div>}
      </div>
    </details>
  );
}
