import { useEffect, useRef, useState, type ReactNode } from "react";
import { fmtNum } from "../api";
import { formatDuration, operationSpeedometer, remainingSeconds } from "../directory";

interface Props {
  label: string;
  unit: string | null;
  meter: { done: number; total: number | null; percent: number | null } | null;
  deleting?: boolean;
  children?: ReactNode;
}

export function OperationProgress({ label, unit, meter, deleting, children }: Props) {
  const [start] = useState(() => performance.now());
  const [elapsed, setElapsed] = useState(0);
  const [rate, setRate] = useState<number | null>(null);
  const done = useRef(0);
  useEffect(() => { done.current = meter?.done ?? 0; }, [meter?.done]);

  // A new deletion phase may count different units. Only elapsed time carries over.
  useEffect(() => {
    const phaseStart = performance.now();
    const speed = operationSpeedometer();
    setRate(null);
    setElapsed((phaseStart - start) / 1000);
    const timer = window.setInterval(() => {
      const now = performance.now();
      setElapsed((now - start) / 1000);
      setRate(speed((now - phaseStart) / 1000, done.current));
    }, deleting ? 250 : 1000);
    return () => window.clearInterval(timer);
  }, [start, label, deleting]);

  const remaining = unit && meter ? remainingSeconds(meter.done, meter.total, rate ?? 0) : null;
  const percent = meter?.percent;
  return (
    <div className={`space-y-2.5 rounded-lg border px-3.5 py-3 text-xs text-slate-600 tabular-nums ${
      deleting ? "border-red-100 bg-red-50" : "border-blue-100 bg-blue-50"}`}>
      <div className="flex flex-wrap items-center justify-between gap-2">
        <span className="font-medium text-slate-800">{label}</span>
        {meter && <span>
          {fmtNum(meter.done)}{meter.total !== null && ` / ${fmtNum(meter.total)}`}
          {percent != null && <b className="ml-2 text-slate-800">{percent}%</b>}
        </span>}
      </div>
      <div role="progressbar" aria-label={label} aria-valuenow={percent ?? undefined}
        className="h-2 overflow-hidden rounded-full bg-slate-200">
        <div key={label} className={`h-full rounded-full ${deleting ? "bg-red-500" : "bg-blue-600"} ${
          percent == null ? "mx-auto animate-pulse" : "transition-all"}`}
          style={{ width: percent == null ? "30%" : `${percent}%` }} />
      </div>
      {children}
      <dl className="grid grid-cols-3 gap-2 border-t border-slate-200 pt-2">
        <div>
          <dt>处理速度</dt>
          <dd className="font-medium text-slate-800">{unit && rate !== null
            ? `${fmtNum(Math.round(rate))} ${unit}/秒` : "—"}</dd>
        </div>
        <div>
          <dt>已用时间</dt>
          <dd className="font-medium text-slate-800">{formatDuration(elapsed)}</dd>
        </div>
        <div>
          <dt>{deleting ? "本阶段预计剩余" : "预计剩余"}</dt>
          <dd className="font-medium text-slate-800">{remaining !== null ? formatDuration(remaining) : "—"}</dd>
        </div>
      </dl>
    </div>
  );
}
