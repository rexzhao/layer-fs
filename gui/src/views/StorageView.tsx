import { fsckStatus } from "../fsck";
import { useEffect, useState } from "react";
import {
  AlertTriangle,
  CheckCircle2,
  Database,
  Layers,
  Loader2,
  RefreshCw,
  ShieldCheck,
  Sparkles,
  Trash2,
} from "lucide-react";
import { api, errorMessage, fmtBytes, fmtNum } from "../api";
import type {
  ActiveMountInfo,
  CacheAction,
  DedupResult,
  FsckSummary,
  GcSummary,
  StoreEntry,
  StoreOverview,
} from "../types";

interface Props {
  store: StoreEntry;
  activeMount: ActiveMountInfo | null;
  onMountTask: (label: import("../types").MountTask | null) => void;
  onMountsChanged: () => Promise<void>;
  onToast: (msg: string, kind?: "ok" | "err") => void;
}

// Cache manually-refreshed stats per storeId within the current GUI session
const statsCache = new Map<string, { overview: StoreOverview; updatedAt: string }>();

export function StorageView({ store, activeMount, onMountTask, onMountsChanged, onToast }: Props) {
  const initialCached = statsCache.get(store.id);
  const [overview, setOverview] = useState<StoreOverview | null>(initialCached?.overview ?? null);
  const [updatedAt, setUpdatedAt] = useState<string | null>(initialCached?.updatedAt ?? null);
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState<string | null>(null);

  const cache = activeMount?.runtime?.cache;
  const [cacheBusy, setCacheBusy] = useState(false);
  const [cacheInput, setCacheInput] = useState("");
  const mib = Number(cacheInput);
  const validLimit = cacheInput !== "" && Number.isInteger(mib) && mib >= 0 && mib <= 8192;
  useEffect(() => setCacheInput(""), [activeMount?.pid]);

  const manageCache = async (action: CacheAction) => {
    if (!activeMount || cacheBusy) return;
    setCacheBusy(true);
    try {
      const result = await api.manageCache(store.id, activeMount.pid, action);
      if (typeof action === "object") setCacheInput("");
      onToast("操作完成，读取缓存 " + fmtBytes(result.bytes) + " / " + fmtBytes(result.limit)
        + "，Pack 读取句柄 " + result.pack_readers + " 个");
      await onMountsChanged();
    } catch (e) {
      onToast(errorMessage(e), "err");
    } finally {
      setCacheBusy(false);
    }
  };

  // Maintenance state
  const [dedupIdle, setDedupIdle] = useState(0);
  const [dedupBusy, setDedupBusy] = useState(false);
  const [dedupRes, setDedupRes] = useState<DedupResult | null>(null);

  const [gcThreshold, setGcThreshold] = useState(30);
  const [gcBusy, setGcBusy] = useState(false);
  const [gcRes, setGcRes] = useState<GcSummary | null>(null);

  const [fsckFix, setFsckFix] = useState(false);
  const [fsckVerifyPacks, setFsckVerifyPacks] = useState(false);
  const [fsckBusy, setFsckBusy] = useState(false);
  const [fsckRes, setFsckRes] = useState<(FsckSummary & {
    packs: boolean;
    recheck?: FsckSummary;
  }) | null>(null);
  const status = fsckRes && fsckStatus(fsckRes, fsckRes.recheck);

  const load = async () => {
    setLoading(true);
    setError(null);
    try {
      const ov = await api.getStoreOverview(store.id);
      const ts = new Date().toLocaleTimeString("zh-CN", { hour12: false });
      statsCache.set(store.id, { overview: ov, updatedAt: ts });
      setOverview(ov);
      setUpdatedAt(ts);
    } catch (e) {
      setError(errorMessage(e));
    } finally {
      setLoading(false);
    }
  };

  useEffect(() => {
    const cached = statsCache.get(store.id);
    setOverview(cached?.overview ?? null);
    setUpdatedAt(cached?.updatedAt ?? null);
    setError(null);
    setDedupRes(null);
    setGcRes(null);
    setFsckRes(null);
  }, [store.id]);

  const handleDedup = async () => {
    setDedupBusy(true);
    try {
      const res = await api.runDedup(store.id, dedupIdle);
      setDedupRes(res);
      onToast("去重完成（可点击「刷新统计」查看最新空间）");
    } catch (e) {
      onToast(errorMessage(e), "err");
    } finally {
      setDedupBusy(false);
    }
  };

  const handleGc = async (unmountFirst: boolean) => {
    setGcBusy(true);
    try {
      if (unmountFirst && activeMount) {
        onMountTask("卸载中");
        try {
          await api.unmountPoint(activeMount.mount_point, false);
        } finally {
          await onMountsChanged();
        }
      }
      onMountTask("正在回收空间");
      const res = await api.runGc(store.id, gcThreshold);
      setGcRes(res);
      onToast(`GC 完成，回收 ${fmtBytes(res.reclaimed_disk_bytes)}（可点击「刷新统计」查看最新空间）`);
    } catch (e) {
      onToast(errorMessage(e), "err");
    } finally {
      onMountTask(null);
      setGcBusy(false);
    }
  };

  const handleFsck = async () => {
    setFsckBusy(true);
    setFsckRes(null);
    try {
      const res = await api.runFsck(store.id, fsckFix, fsckVerifyPacks);
      const result = { ...res, packs: fsckVerifyPacks };
      setFsckRes(result);
      const recheck = res.fixed ? await api.runFsck(store.id, false, false) : undefined;
      setFsckRes({ ...result, recheck });
      const outcome = fsckStatus(res, recheck);
      onToast(`FSCK ${res.fixed ? "修复后复查" : ""}${outcome}`, outcome === "正常" ? "ok" : "err");
    } catch (e) {
      onToast(errorMessage(e), "err");
    } finally {
      setFsckBusy(false);
    }
  };

  const s = overview?.stats;
  const physical = s ? s.pack_disk_bytes + s.overlay_bytes + s.meta_db_bytes : 0;
  const savedPct =
    s && s.total_logical_bytes > 0
      ? (1 - physical / s.total_logical_bytes) * 100
      : 0;
  const packLive = s ? Math.max(0, s.pack_disk_bytes - s.pack_dead_bytes) : 0;
  const deadPct =
    s && s.pack_disk_bytes > 0 ? (s.pack_dead_bytes / s.pack_disk_bytes) * 100 : 0;

  const segTotal = Math.max(1, physical);
  const liveW = (packLive / segTotal) * 100;
  const deadW = ((s?.pack_dead_bytes ?? 0) / segTotal) * 100;
  const ovW = ((s?.overlay_bytes ?? 0) / segTotal) * 100;
  const dbW = ((s?.meta_db_bytes ?? 0) / segTotal) * 100;
  const autoGc = activeMount?.runtime?.maintenance.auto_gc;
  const enabledNext = store.mountPrefs.autoGc ?? (store.mountPrefs.metaMode === "resident");
  const autoStatus = !activeMount ? "未挂载" : !activeMount.runtime ? "状态未知"
    : !autoGc ? "未启用" : autoGc.deferred ? "本轮延后" : "已启用";

  return (
    <div className="h-full overflow-auto p-6 space-y-6">
      <div className="flex items-center justify-between">
        <div>
          <h1 className="text-base font-semibold text-slate-900">空间与维护 · {store.name}</h1>
          <p className="text-xs text-slate-500 mt-0.5">
            查看去重压缩收益，执行在线/离线去重、Pack 空间回收与完整性校验
          </p>
        </div>
        <div className="flex items-center gap-2.5">
          {updatedAt && (
            <span className="text-xs text-slate-400 font-mono">上次统计：{updatedAt}</span>
          )}
          <button
            onClick={load}
            disabled={loading}
            className="flex items-center gap-1.5 px-3 py-1.5 rounded-lg bg-blue-600 text-white text-xs font-medium hover:bg-blue-700 disabled:opacity-50"
          >
            <RefreshCw className={`w-3.5 h-3.5 ${loading ? "animate-spin" : ""}`} />
            {loading ? "统计中..." : "刷新统计"}
          </button>
        </div>
      </div>

      {error && (
        <div className="rounded-xl bg-red-50 border border-red-200 p-4 text-xs text-red-700">
          {error}
        </div>
      )}

      {!s && (
        <div className="rounded-xl border border-dashed border-slate-300 bg-white px-5 py-6 flex items-center justify-between gap-4">
          <div className="space-y-1">
            <div className="text-sm font-medium text-slate-800">空间统计按需手动刷新</div>
            <div className="text-xs text-slate-500">
              为避免大仓库切换页面时触发全表扫描，进入本页不会自动统计；点击「刷新统计」计算最新空间与去重率。
            </div>
          </div>
          <button
            onClick={load}
            disabled={loading}
            className="shrink-0 flex items-center gap-1.5 px-3.5 py-2 rounded-lg border border-slate-300 bg-slate-50 text-xs font-medium text-slate-700 hover:bg-slate-100 disabled:opacity-50"
          >
            <RefreshCw className={`w-3.5 h-3.5 ${loading ? "animate-spin" : ""}`} />
            {loading ? "统计中..." : "立即统计"}
          </button>
        </div>
      )}

      {s && (
        <>
          {/* KPI Cards */}
          <div className="grid grid-cols-4 gap-3.5">
            <div className="rounded-xl border border-slate-200 bg-white p-4">
              <div className="text-xs text-slate-500">逻辑总数据</div>
              <div className="text-xl font-bold text-slate-900 mt-1 font-mono">
                {fmtBytes(s.total_logical_bytes)}
              </div>
              <div className="text-[11px] text-slate-500 mt-1">
                共 {fmtNum(s.total_files)} 个文件
              </div>
            </div>

            <div className="rounded-xl border border-slate-200 bg-white p-4">
              <div className="text-xs text-slate-500">物理磁盘占用</div>
              <div className="text-xl font-bold text-slate-900 mt-1 font-mono">
                {fmtBytes(physical)}
              </div>
              <div className="text-[11px] text-slate-500 mt-1">
                {fmtNum(s.pack_count)} Packs · {overview?.config.codec}
              </div>
            </div>

            <div className="rounded-xl border border-emerald-200 bg-emerald-50/60 p-4">
              <div className="text-xs text-emerald-700">净节省空间</div>
              <div className="text-xl font-bold text-emerald-800 mt-1 font-mono">
                {savedPct.toFixed(1)}%
              </div>
              <div className="text-[11px] text-emerald-700/80 mt-1">
                唯一块 {fmtNum(s.unique_chunks)} ({fmtBytes(s.stored_chunk_bytes)})
              </div>
            </div>

            <div className="rounded-xl border border-slate-200 bg-white p-4">
              <div className="text-xs text-slate-500">Overlay 未去重数据</div>
              <div className="text-xl font-bold text-amber-600 mt-1 font-mono">
                {fmtBytes(s.overlay_bytes)}
              </div>
              <div className="text-[11px] text-slate-500 mt-1">
                {fmtNum(s.overlay_files)} 个活跃/热文件
              </div>
            </div>
          </div>

          {/* Physical Breakdown Bar */}
          <div className="rounded-xl border border-slate-200 bg-white p-4 space-y-3">
            <div className="flex items-center justify-between text-xs">
              <span className="font-semibold text-slate-800 flex items-center gap-1.5">
                <Layers className="w-4 h-4 text-blue-600" />
                物理空间构成
              </span>
              <span className="text-slate-500 font-mono">
                Pack 死字节占比：{deadPct.toFixed(1)}%（{fmtBytes(s.pack_dead_bytes)}）
              </span>
            </div>

            <div className="h-3.5 w-full rounded-full bg-slate-100 overflow-hidden flex">
              {liveW > 0 && (
                <div
                  style={{ width: `${liveW}%` }}
                  className="bg-blue-500 h-full"
                  title={`有效 Pack: ${fmtBytes(packLive)}`}
                />
              )}
              {deadW > 0 && (
                <div
                  style={{ width: `${deadW}%` }}
                  className="bg-rose-400 h-full"
                  title={`Pack 死字节: ${fmtBytes(s.pack_dead_bytes)}`}
                />
              )}
              {ovW > 0 && (
                <div
                  style={{ width: `${ovW}%` }}
                  className="bg-amber-400 h-full"
                  title={`Overlay: ${fmtBytes(s.overlay_bytes)}`}
                />
              )}
              {dbW > 0 && (
                <div
                  style={{ width: `${Math.max(dbW, 0.8)}%` }}
                  className="bg-slate-400 h-full"
                  title={`meta.v2.sqlite: ${fmtBytes(s.meta_db_bytes)}`}
                />
              )}
            </div>

            <div className="flex flex-wrap gap-x-5 gap-y-1 text-xs text-slate-600">
              <span className="flex items-center gap-1.5">
                <span className="w-2.5 h-2.5 rounded-xs bg-blue-500" />
                有效 Pack：{fmtBytes(packLive)}
              </span>
              <span className="flex items-center gap-1.5">
                <span className="w-2.5 h-2.5 rounded-xs bg-rose-400" />
                死字节（可 GC）：{fmtBytes(s.pack_dead_bytes)}
              </span>
              <span className="flex items-center gap-1.5">
                <span className="w-2.5 h-2.5 rounded-xs bg-amber-400" />
                Overlay：{fmtBytes(s.overlay_bytes)}
              </span>
              <span className="flex items-center gap-1.5">
                <span className="w-2.5 h-2.5 rounded-xs bg-slate-400" />
                <Database className="w-3 h-3 text-slate-400" />
                meta.v2.sqlite：{fmtBytes(s.meta_db_bytes)}
              </span>
            </div>
          </div>
        </>
      )}

      <section className="rounded-xl border border-slate-200 bg-white p-4 space-y-3 text-xs">
        <div className="flex items-center gap-2">
          <Trash2 className="w-4 h-4 text-emerald-600" />
          <h2 className="text-sm font-semibold">自动空间回收</h2>
          <span className="text-slate-600">{autoStatus}</span>
          <span className="ml-auto text-slate-500">下次挂载{enabledNext ? "开启" : "关闭"} · 可在设置与规则中修改</span>
        </div>
        <div className="grid grid-cols-3 gap-3 text-slate-600">
          <div>待回收（估算）
            <p className="mt-1 font-mono text-slate-900">
              {autoGc?.last_check
                ? `${fmtBytes(autoGc.pending_bytes)} · ${autoGc.pending_packs} 个包`
                : s ? `${fmtBytes(s.empty_pack_bytes)} · ${s.empty_packs} 个包（上次统计）` : "等待检查或刷新统计"}
            </p>
          </div>
          <div>本次挂载已回收
            <p className="mt-1 font-mono text-slate-900">{autoGc ? `${fmtBytes(autoGc.reclaimed_bytes)} · ${autoGc.deleted_packs} 个包` : "—"}</p>
          </div>
          <div>最近检查
            <p className="mt-1 font-mono text-slate-900">{autoGc?.last_check ? new Date(autoGc.last_check * 1000).toLocaleString("zh-CN", { hour12: false }) : "—"}</p>
          </div>
        </div>
        <p className="text-slate-500">每分钟检查一次。连续两次确认包已完全废弃且旧读取结束后，每轮最多回收 4 个包、合计 512 MiB。</p>
      </section>

      {activeMount && (
        <section className="rounded-xl border border-slate-200 bg-white p-4 space-y-3 text-xs">
          <h2 className="text-sm font-semibold">本次挂载的读取缓存 · {activeMount.mount_point}</h2>
          {!activeMount.responsive || !cache ? <p>暂时无法获取挂载状态。</p>
            : cache.pack_readers == null ? <p>当前挂载不支持在线调整，使用新版重新挂载后可用。</p>
            : <>
              <div className="flex flex-wrap items-center gap-3">
                <span className="font-mono">{fmtBytes(cache.bytes)} / {fmtBytes(cache.limit)}</span>
                <button disabled={cacheBusy} onClick={() => void manageCache("clear")}
                  className="rounded-lg border border-slate-200 px-3 py-1.5 hover:bg-slate-50 disabled:opacity-50">释放读取缓存</button>
                <span>Pack 读取句柄 {cache.pack_readers} 个</span>
                <button disabled={cacheBusy} onClick={() => void manageCache("trim-handles")}
                  className="rounded-lg border border-slate-200 px-3 py-1.5 hover:bg-slate-50 disabled:opacity-50">释放空闲句柄</button>
              </div>
              <div className="flex flex-wrap items-center gap-2">
                <label>上限（MiB）
                  <input type="number" min={0} max={8192} placeholder={String(cache.limit / 1048576)}
                    value={cacheInput} disabled={cacheBusy} onChange={(e) => setCacheInput(e.target.value)}
                    className="ml-1 w-24 rounded-lg border border-slate-300 px-2 py-1.5 font-mono" />
                </label>
                <button disabled={cacheBusy || !validLimit} onClick={() => void manageCache({ resize: mib * 1048576 })}
                  className="rounded-lg bg-blue-600 text-white px-3 py-1.5 hover:bg-blue-700 disabled:opacity-50">调整缓存上限</button>
                <span className="text-slate-500">0–8192，0 关闭读取缓存。下次挂载仍按设置使用 {store.mountPrefs.cacheMb} MiB。</span>
              </div>
              <p className="text-slate-500">仅释放 Pack 读取资源。正在读取的数据会保留到读取结束，常驻索引和待写入数据不受影响。</p>
            </>}
        </section>
      )}

      {s?.fragmentation && (
        <section className="rounded-xl border border-slate-200 bg-white p-4 space-y-3 text-xs">
          <h2 className="text-sm font-semibold">已封包碎片分布 · 上次统计</h2>
          <table className="w-full text-right tabular-nums text-slate-700">
            <thead><tr className="text-slate-500">
              <th className="text-left">废弃占比</th><th>包数</th><th>存活数据</th><th>废弃数据</th>
            </tr></thead>
            <tbody>{s.fragmentation.buckets.map((group, i) => (
              <tr key={i} className="border-t border-slate-100">
                <td className="py-1 text-left">{["低于 30%", "30% 至不足 50%", "50% 至不足 75%", "75% 至不足 90%", "90% 及以上"][i]}</td>
                <td>{fmtNum(group.packs)}</td><td>{fmtBytes(group.live_bytes)}</td><td>{fmtBytes(group.dead_bytes)}</td>
              </tr>
            ))}</tbody>
          </table>
          <p>废弃至少 90% 且存活不超过 16 MiB 的包共 {s.fragmentation.candidates.packs} 个，搬迁 {fmtBytes(s.fragmentation.candidates.live_bytes)} 可回收约 {fmtBytes(s.fragmentation.candidates.dead_bytes)}。
            {s.fragmentation.best.packs > 0 && <>其中单包最多可回收约 {fmtBytes(s.fragmentation.best.dead_bytes)}，需搬迁 {fmtBytes(s.fragmentation.best.live_bytes)}。</>}
          </p>
          <p className="text-slate-500">仅统计部分废弃且账目相符的已封包。按元数据估算，未校验内容。在线不会搬迁，离线 GC 按下方阈值执行。</p>
        </section>
      )}

      {/* 3 Maintenance Cards */}
      <div className="grid grid-cols-1 lg:grid-cols-3 gap-4">
        {/* Card 1: Dedup */}
        <div className="rounded-xl border border-slate-200 bg-white p-4 flex flex-col justify-between space-y-4">
          <div className="space-y-2">
            <div className="flex items-center justify-between">
              <div className="flex items-center gap-2 font-semibold text-slate-900">
                <Sparkles className="w-4 h-4 text-blue-600" />
                立即去重 (Dedup)
              </div>
              <span className="text-[11px] px-2 py-0.5 rounded-full bg-emerald-50 text-emerald-700">
                {activeMount ? "支持在线运行" : "离线运行"}
              </span>
            </div>
            <p className="text-xs text-slate-500">
              将空闲的 Overlay 写入文件分块压缩并归入共享 Pack，释放本地 Overlay 占用。
            </p>
            <div className="pt-1">
              <label className="block text-xs text-slate-600 mb-1">
                最小空闲时间（秒，<code className="font-mono">--idle</code>）
              </label>
              <input
                type="number"
                min={0}
                value={dedupIdle}
                onChange={(e) => setDedupIdle(Math.max(0, Number(e.target.value) || 0))}
                className="w-28 rounded-lg border border-slate-300 px-2.5 py-1 text-xs font-mono"
              />
            </div>
            {dedupRes && (
              <div className="rounded-lg bg-slate-50 border border-slate-200 p-2.5 text-xs font-mono text-slate-700">
                {dedupRes.message}
              </div>
            )}
          </div>
          <button
            onClick={handleDedup}
            disabled={dedupBusy || activeMount?.responsive === false}
            className="w-full flex items-center justify-center gap-1.5 py-2 rounded-lg bg-blue-600 text-white text-xs font-medium hover:bg-blue-700 disabled:opacity-50"
          >
            {dedupBusy && <Loader2 className="w-3.5 h-3.5 animate-spin" />}
            {dedupBusy ? "去重中..." : "执行去重"}
          </button>
        </div>

        {/* Card 2: GC */}
        <div className="rounded-xl border border-slate-200 bg-white p-4 flex flex-col justify-between space-y-4">
          <div className="space-y-2">
            <div className="flex items-center justify-between">
              <div className="flex items-center gap-2 font-semibold text-slate-900">
                <Trash2 className="w-4 h-4 text-rose-600" />
                深度空间整理 (GC)
              </div>
              {activeMount && (
                <span className="text-[11px] px-2 py-0.5 rounded-full bg-amber-50 text-amber-700">
                  需先卸载 {activeMount.mount_point}
                </span>
              )}
            </div>
            <p className="text-xs text-slate-500">
              离线删除空包，重写死字节占比达到阈值的包，并清理遗留的孤立包。
            </p>
            <div className="pt-1 space-y-1">
              <div className="flex justify-between text-xs text-slate-600">
                <span>死字节重写阈值</span>
                <span className="font-mono font-medium">{gcThreshold}%</span>
              </div>
              <input
                type="range"
                min={5}
                max={90}
                step={5}
                value={gcThreshold}
                onChange={(e) => setGcThreshold(Number(e.target.value))}
                className="w-full accent-blue-600"
              />
            </div>
            {gcRes && (
              <div className="rounded-lg bg-emerald-50 border border-emerald-200 p-2.5 text-xs font-mono text-emerald-800">
                删除空包 {gcRes.deleted_empty_packs} · 压缩 {gcRes.compacted_packs} · 回收{" "}
                {fmtBytes(gcRes.reclaimed_disk_bytes)}
                {gcRes.skipped_corrupt_packs > 0 && (
                  <p className="text-amber-700">跳过 {gcRes.skipped_corrupt_packs} 个损坏的包，请校验完整性。</p>
                )}
              </div>
            )}
          </div>
          {activeMount ? (
            <button
              onClick={() => handleGc(true)}
              disabled={gcBusy || activeMount?.responsive === false}
              className="w-full flex items-center justify-center gap-1.5 py-2 rounded-lg bg-amber-600 text-white text-xs font-medium hover:bg-amber-700 disabled:opacity-50"
            >
              {gcBusy && <Loader2 className="w-3.5 h-3.5 animate-spin" />}
              {gcBusy ? "处理中..." : `卸载 ${activeMount.mount_point} 并深度整理`}
            </button>
          ) : (
            <button
              onClick={() => handleGc(false)}
              disabled={gcBusy}
              className="w-full flex items-center justify-center gap-1.5 py-2 rounded-lg bg-slate-900 text-white text-xs font-medium hover:bg-slate-800 disabled:opacity-50"
            >
              {gcBusy && <Loader2 className="w-3.5 h-3.5 animate-spin" />}
              {gcBusy ? "深度整理中..." : "执行深度整理"}
            </button>
          )}
        </div>

        {/* Card 3: FSCK */}
        <div className="rounded-xl border border-slate-200 bg-white p-4 flex flex-col justify-between space-y-4">
          <div className="space-y-2">
            <div className="flex items-center justify-between">
              <div className="flex items-center gap-2 font-semibold text-slate-900">
                <ShieldCheck className="w-4 h-4 text-emerald-600" />
                完整性校验 (FSCK)
              </div>
            </div>
            <p className="text-xs text-slate-500">
              检查文件清单、块引用计数与 Pack 账目一致性；可选校验全量 Pack BLAKE3 哈希。
            </p>
            <div className="space-y-1.5 pt-1 text-xs text-slate-700">
              <label className="flex items-center gap-2 cursor-pointer">
                <input
                  type="checkbox"
                  checked={fsckVerifyPacks}
                  onChange={(e) => setFsckVerifyPacks(e.target.checked)}
                />
                校验 Pack 块内容哈希（<code className="font-mono">--verify-packs</code>）
              </label>
              <label className="flex items-center gap-2 cursor-pointer">
                <input
                  type="checkbox"
                  checked={fsckFix}
                  onChange={(e) => setFsckFix(e.target.checked)}
                />
                自动修复引用计数/账目（<code className="font-mono">--fix</code>，需卸载）
              </label>
            </div>
            {fsckRes && (
              <div
                className={`rounded-lg border p-2.5 text-xs font-mono space-y-0.5 ${
                  status === "正常" ? "bg-emerald-50 border-emerald-200 text-emerald-800"
                    : status === "数据异常" ? "bg-red-50 border-red-200 text-red-800"
                    : "bg-amber-50 border-amber-200 text-amber-800"
                }`}
              >
                <div className="flex items-center gap-1 font-semibold">
                  {status === "正常" ? (
                    <CheckCircle2 className="w-3.5 h-3.5" />
                  ) : (
                    <AlertTriangle className="w-3.5 h-3.5" />
                  )}
                  {status} · 扫描 {fmtNum(fsckRes.files_scanned)} 文件 / {fmtNum(fsckRes.total_chunks)} 块
                </div>
                <div>
                  {fsckRes.packs ? `已验证 ${fmtNum(fsckRes.verified_chunks)} 块内容` : "仅检查元数据，未验证块内容"}
                </div>
                <div>初检缺失 {fsckRes.missing_chunks} · 损坏 {fsckRes.corrupt_chunks}</div>
                <div>
                  孤立块 {fsckRes.orphan_chunks} · 引用偏差 {fsckRes.mismatched_refcounts} · Pack 偏差 {fsckRes.pack_accounting_diffs}
                </div>
                {fsckRes.fixed && <div>
                  已清理 {fsckRes.orphan_chunks} 个孤立块，修正 {fsckRes.mismatched_refcounts} 项引用和 {fsckRes.pack_accounting_fixed} 项 Pack 统计
                </div>}
                {fsckRes.recheck && <div>
                  元数据复查剩余 {fsckRes.recheck.mismatched_refcounts + fsckRes.recheck.orphan_chunks + fsckRes.recheck.pack_accounting_diffs} 项偏差，
                  缺失 {fsckRes.recheck.missing_chunks} · 损坏标记 {fsckRes.recheck.corrupt_chunks}
                </div>}
              </div>
            )}
          </div>
          <button
            onClick={handleFsck}
            disabled={fsckBusy || (fsckFix && Boolean(activeMount))}
            className="w-full flex items-center justify-center gap-1.5 py-2 rounded-lg border border-slate-300 bg-white text-slate-800 text-xs font-medium hover:bg-slate-50 disabled:opacity-50"
          >
            {fsckBusy && <Loader2 className="w-3.5 h-3.5 animate-spin" />}
            {fsckBusy ? "扫描校验中..." : "开始校验"}
          </button>
        </div>
      </div>
    </div>
  );
}
