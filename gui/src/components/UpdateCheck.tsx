import { getVersion } from "@tauri-apps/api/app";
import { confirm } from "@tauri-apps/plugin-dialog";
import { ArrowUpRight, Download, Loader2 } from "lucide-react";
import { useEffect, useRef, useState } from "react";
import { api, errorMessage } from "../api";
import { checkForUpdate } from "../release";

interface Props {
  onMountsChanged?: () => Promise<void>;
}

export function UpdateCheck({ onMountsChanged }: Props) {
  const [current, setCurrent] = useState("");
  const [update, setUpdate] = useState<Awaited<ReturnType<typeof checkForUpdate>>>(null);
  const [busy, setBusy] = useState(false);
  const [installing, setInstalling] = useState(false);
  const [phase, setPhase] = useState<"" | "downloading" | "applying">("");
  const [message, setMessage] = useState("");
  const request = useRef<AbortController | null>(null);

  async function check(manual: boolean) {
    if (request.current || installing) return;
    const controller = new AbortController();
    request.current = controller;
    setBusy(true);
    setMessage("");
    const timeout = window.setTimeout(() => controller.abort(), 10000);
    try {
      const version = await getVersion();
      if (request.current !== controller) return;
      setCurrent(version);
      const next = await checkForUpdate(version, controller.signal, api.latestReleaseRedirect);
      if (request.current !== controller) return;
      setUpdate(next);
      if (manual && !next) setMessage("未发现新版本");
    } catch {
      if (manual) setMessage("检查失败，请稍后重试");
    } finally {
      window.clearTimeout(timeout);
      if (request.current === controller) {
        request.current = null;
        setBusy(false);
      }
    }
  }

  async function install() {
    if (!update || installing) return;
    setInstalling(true);
    setMessage("");
    try {
      const [mounts] = await api.refreshMounts();
      if (mounts.length > 0) {
        const points = mounts.map((m) => m.mount_point).join("、");
        const ok = await confirm(
          `更新到 v${update.version} 需要先卸载当前挂载的 ${mounts.length} 个虚拟盘：${points}。\n\n如果盘内仍有文件被打开，更新会中止并保留已下载的更新包。是否继续？`,
          {
            title: "更新 dedupfs",
            kind: "warning",
            okLabel: "卸载并更新",
            cancelLabel: "取消",
          },
        );
        if (!ok) {
          setInstalling(false);
          return;
        }
      }
      setPhase("downloading");
      const staged = await api.downloadUpdate(update.tag);
      setPhase("applying");
      await api.applyUpdate(staged);
      setMessage("正在重启以完成更新…");
      void api.quitForUpdate().catch(() => {});
    } catch (e) {
      setMessage(errorMessage(e));
      setPhase("");
      setInstalling(false);
      if (onMountsChanged) void onMountsChanged();
    }
  }

  useEffect(() => {
    void check(false);
    const timer = window.setInterval(() => void check(false), 12 * 60 * 60 * 1000);
    return () => {
      window.clearInterval(timer);
      request.current?.abort();
      request.current = null;
    };
  }, []);

  return (
    <div className="text-xs">
      {update && (
        <div className="mb-2 space-y-1">
          <button
            className="flex w-full items-center justify-center gap-1 rounded-md bg-blue-600 py-1.5 text-white hover:bg-blue-700 disabled:opacity-60"
            title="自动下载、校验并替换当前程序，完成后重启"
            disabled={installing}
            onClick={() => void install()}
          >
            {installing ? (
              <Loader2 className="h-3.5 w-3.5 animate-spin" />
            ) : (
              <Download className="h-3.5 w-3.5" />
            )}
            {phase === "downloading"
              ? "下载并校验中…"
              : phase === "applying"
                ? "正在应用更新…"
                : `发现 v${update.version} · 下载并更新`}
          </button>
          <button
            type="button"
            className="flex w-full items-center justify-center gap-0.5 text-[11px] text-slate-500 hover:text-blue-700 disabled:opacity-50"
            disabled={installing || !update.url}
            onClick={() => void api.openUrl(update.url).catch(() => setMessage("无法打开发布页"))}
          >
            查看发布页 <ArrowUpRight className="h-3 w-3" />
          </button>
        </div>
      )}
      <div className="flex items-center justify-between gap-2 px-1">
        <span className="truncate text-slate-500" title={current}>dedupfs {current && "v" + current}</span>
        <button
          type="button"
          className="flex shrink-0 items-center gap-1 text-blue-700 hover:underline disabled:text-slate-400"
          disabled={busy || installing}
          onClick={() => void check(true)}
        >
          {busy && <Loader2 className="h-3 w-3 animate-spin" />}
          {busy ? "检查中…" : "检查更新"}
        </button>
      </div>
      {message && (
        <p role="status" className="mt-1 break-words px-1 text-left leading-snug text-slate-500">
          {message}
        </p>
      )}
    </div>
  );
}
