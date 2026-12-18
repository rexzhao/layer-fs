import { getVersion } from "@tauri-apps/api/app";
import { ArrowUpRight, Loader2 } from "lucide-react";
import { useEffect, useRef, useState } from "react";
import { api } from "../api";
import { checkForUpdate } from "../release";

export function UpdateCheck() {
  const [current, setCurrent] = useState("");
  const [update, setUpdate] = useState<Awaited<ReturnType<typeof checkForUpdate>>>(null);
  const [busy, setBusy] = useState(false);
  const [message, setMessage] = useState("");
  const request = useRef<AbortController | null>(null);

  async function check(manual: boolean) {
    if (request.current) return;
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
        <button
          className="mb-2 flex w-full items-center justify-center gap-1 rounded-md bg-blue-600 py-1.5 text-white hover:bg-blue-700"
          title="在浏览器中查看 GitHub Release 和 Windows 下载"
          onClick={() => void api.openUrl(update.url).catch(() => setMessage("无法打开发布页"))}
        >
          发现 v{update.version} · 查看下载 <ArrowUpRight className="h-3.5 w-3.5" />
        </button>
      )}
      <div className="flex items-center justify-between gap-2 px-1">
        <span className="truncate text-slate-500" title={current}>dedupfs {current && "v" + current}</span>
        <button
          type="button"
          className="flex shrink-0 items-center gap-1 text-blue-700 hover:underline disabled:text-slate-400"
          disabled={busy}
          onClick={() => void check(true)}
        >
          {busy && <Loader2 className="h-3 w-3 animate-spin" />}
          {busy ? "检查中…" : "检查更新"}
        </button>
      </div>
      {message && <p role="status" className="mt-1 text-center text-slate-500">{message}</p>}
    </div>
  );
}
