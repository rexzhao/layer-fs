import { useEffect, useState } from "react";
import { FileText, RefreshCw, X } from "lucide-react";
import { api, errorMessage, fmtBytes } from "../api";
import type { LogFileItem } from "../types";

interface Props {
  storeId: string;
  storeName: string;
  onClose: () => void;
}

export function LogDrawer({ storeId, storeName, onClose }: Props) {
  const [files, setFiles] = useState<LogFileItem[]>([]);
  const [selected, setSelected] = useState<string | null>(null);
  const [content, setContent] = useState("");
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState<string | null>(null);

  const loadList = async () => {
    setError(null);
    try {
      const list = await api.listStoreLogs(storeId);
      setFiles(list);
      if (list.length > 0 && (!selected || !list.some((f) => f.path === selected))) {
        const firstCurrent = list.find((f) => !f.isPrev) ?? list[0];
        setSelected(firstCurrent.path);
      }
    } catch (e) {
      setError(errorMessage(e));
    }
  };

  const loadContent = async (logPath: string) => {
    setLoading(true);
    setError(null);
    try {
      const text = await api.readLogTail(storeId, logPath, 131072);
      setContent(text || "（日志为空）");
    } catch (e) {
      setError(errorMessage(e));
    } finally {
      setLoading(false);
    }
  };

  useEffect(() => {
    void loadList();
  }, [storeId]);

  useEffect(() => {
    if (selected) {
      void loadContent(selected);
    }
  }, [selected]);

  return (
    <div className="fixed inset-0 z-50 flex justify-end bg-slate-900/35">
      <div className="w-full max-w-2xl bg-white h-full shadow-2xl border-l border-slate-200 flex flex-col">
        <div className="flex items-center justify-between px-5 py-3.5 border-b border-slate-200">
          <div className="flex items-center gap-2 font-semibold text-slate-900">
            <FileText className="w-4 h-4 text-blue-600" />
            挂载日志 · {storeName}
          </div>
          <div className="flex items-center gap-1.5">
            <button
              onClick={() => {
                void loadList();
                if (selected) void loadContent(selected);
              }}
              className="flex items-center gap-1 px-2.5 py-1 rounded-md border border-slate-300 text-xs text-slate-700 hover:bg-slate-50"
            >
              <RefreshCw className={`w-3.5 h-3.5 ${loading ? "animate-spin" : ""}`} />
              刷新
            </button>
            <button
              onClick={onClose}
              className="p-1.5 rounded-md text-slate-400 hover:text-slate-700 hover:bg-slate-100"
            >
              <X className="w-4 h-4" />
            </button>
          </div>
        </div>

        <div className="px-5 py-2.5 border-b border-slate-200 bg-slate-50 flex flex-wrap gap-1.5">
          {files.length === 0 ? (
            <span className="text-xs text-slate-500">暂无挂载日志文件（挂载一次后自动生成）</span>
          ) : (
            files.map((f) => (
              <button
                key={f.path}
                onClick={() => setSelected(f.path)}
                className={`px-2.5 py-1 rounded-md text-xs font-mono border transition ${
                  selected === f.path
                    ? "bg-blue-600 text-white border-blue-600"
                    : "bg-white text-slate-700 border-slate-300 hover:bg-slate-100"
                }`}
              >
                {f.name} ({fmtBytes(f.sizeBytes)})
              </button>
            ))
          )}
        </div>

        {error && (
          <div className="mx-5 mt-3 rounded-lg bg-red-50 border border-red-200 px-3 py-2 text-xs text-red-700">
            {error}
          </div>
        )}

        <pre className="flex-1 m-0 p-4 overflow-auto bg-slate-950 text-slate-100 text-xs font-mono leading-relaxed select-text whitespace-pre-wrap break-all">
          {selected ? content : "暂无可查看的日志内容"}
        </pre>
      </div>
    </div>
  );
}
