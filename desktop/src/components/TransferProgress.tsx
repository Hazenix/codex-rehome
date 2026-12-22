import { useEffect, useMemo, useState } from "react";
import { Check } from "lucide-react";
import { useI18n } from "../lib/i18n";

function duration(seconds: number) {
  const parts = [Math.floor(seconds / 60) % 60, seconds % 60];
  if (seconds >= 3600) parts.unshift(Math.floor(seconds / 3600));
  return parts.map((part) => String(part).padStart(2, "0")).join(":");
}

export function size(bytes: number) {
  if (bytes < 1024) return `${bytes} B`;
  const index = Math.min(3, Math.floor(Math.log2(bytes) / 10));
  return `${(bytes / 1024 ** index).toFixed(1)} ${["B", "KB", "MB", "GB"][index]}`;
}

interface ProgressSample {
  completed: number;
  total: number;
  elapsed_ms: number;
  stage_ms: number;
}

interface TransferProgressProps {
  progress: ProgressSample | null;
  steps?: string[];
  stepsLabel?: string;
  step?: number;
  label: string;
  barLabel: string;
  count: string;
  hint: string;
  fraction: number | null;
  waiting?: boolean;
  finishing?: boolean;
  verificationEstimate?: number | null;
}

function remainingSeconds(event: ProgressSample, silentMs: number, verificationEstimate?: number | null) {
  const { completed, total, stage_ms } = event;
  if (silentMs > 8000) return null;
  if (verificationEstimate !== undefined) {
    return verificationEstimate && verificationEstimate > silentMs
      ? Math.ceil((verificationEstimate - silentMs) / 1000) : null;
  }
  if (!total || !completed || completed / total < 0.02 || stage_ms < 1500) return null;
  const remaining = total - completed;
  if (remaining <= 0) return null;
  return Math.ceil((stage_ms + silentMs) * remaining / completed / 1000);
}

export default function TransferProgress({
  progress, steps, stepsLabel, step = 0, label, barLabel, count, hint, fraction,
  waiting, finishing, verificationEstimate,
}: TransferProgressProps) {
  const { t } = useI18n();
  // Keep elapsed time live between native updates. The timer never moves the bar.
  const receivedAt = useMemo(() => performance.now(), [progress]);
  const [now, setNow] = useState(receivedAt);
  useEffect(() => {
    const timer = window.setInterval(() => setNow(performance.now()), 1000);
    return () => window.clearInterval(timer);
  }, []);
  const silentMs = Math.max(0, now - receivedAt);
  const elapsedMs = progress?.elapsed_ms ?? 0;
  const remaining = progress && remainingSeconds(progress, silentMs, verificationEstimate);
  const eta = remaining !== null
    ? t(verificationEstimate !== undefined ? "预计导出还需约 {time}" : "当前步骤还需约 {time}", { time: duration(remaining) })
    : silentMs > 8000 ? t("等待下一次进度更新") : t("正在估算时间");

  return (
    <div className="transfer-progress">
      {steps && <ol className="transfer-steps" aria-label={stepsLabel}>
        {steps.map((name, i) => (
          <li key={name} aria-current={i === step ? "step" : undefined} className={i < step ? "complete" : ""}>
            <span aria-hidden="true">{i < step ? <Check size={14} /> : i + 1}</span>
            {t(name)}
          </li>
        ))}
      </ol>}
      <div className="transfer-progress-row">
        <strong role="status">{label}</strong>
        <span>{count}{fraction !== null && fraction < 1 && <b>{Math.floor(fraction * 100)}%</b>}</span>
      </div>
      <progress aria-label={barLabel} max={100} value={fraction === null ? undefined : fraction * 100} />
      {!waiting && (
        <div className="transfer-progress-row transfer-times">
          <span>{t("已用时 {time}", { time: duration(Math.floor((elapsedMs + silentMs) / 1000)) })}</span>
          <span>{finishing
            ? t("正在收尾") : fraction === 1 ? t("正在准备下一项") : eta}</span>
        </div>
      )}
      <p>{hint}</p>
    </div>
  );
}
