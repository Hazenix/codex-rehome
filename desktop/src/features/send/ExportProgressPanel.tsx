import { useEffect, useMemo, useState } from "react";
import { Check } from "lucide-react";
import { useI18n } from "../../lib/i18n";
import type { ExportProgress } from "../../lib/types";

const steps = ["准备", "整理内容", "写入文件", "校验并保存"];
const stages: Record<ExportProgress["stage"], [number, string]> = {
  choosing: [0, "请选择迁移包的保存位置"],
  scanning: [0, "正在扫描本机数据"],
  project_files: [1, "正在复制项目文件"],
  index: [1, "正在核对会话索引"],
  conversations: [1, "正在复制对话"],
  merging: [1, "正在整理分段历史"],
  attachment_scan: [1, "正在查找对话附件"],
  attachments: [1, "正在整理附件"],
  dependencies: [1, "正在核对分叉关系"],
  history_scan: [1, "正在读取对话历史"],
  history: [1, "正在写入分页历史"],
  extras: [1, "正在整理迁移包内容"],
  writing: [2, "正在写入迁移包"],
  checking: [3, "正在校验临时文件"],
  verifying: [3, "正在复核已保存的迁移包"],
  finishing: [3, "正在保存导出记录"],
};

function duration(seconds: number) {
  const parts = [Math.floor(seconds / 60) % 60, seconds % 60];
  if (seconds >= 3600) parts.unshift(Math.floor(seconds / 3600));
  return parts.map((part) => String(part).padStart(2, "0")).join(":");
}

function size(bytes: number) {
  if (bytes < 1024) return `${bytes} B`;
  const index = Math.min(3, Math.floor(Math.log2(bytes) / 10));
  return `${(bytes / 1024 ** index).toFixed(1)} ${["B", "KB", "MB", "GB"][index]}`;
}

function remainingSeconds(event: ExportProgress, silentMs: number) {
  const { stage, completed, total, stage_ms } = event;
  if (silentMs > 8000) return null;
  // The backend separately times sequential reads and per-chat file syncs.
  if (stage === "checking" || stage === "verifying") {
    const estimate = event.verification_remaining_ms;
    return estimate && estimate > silentMs ? Math.ceil((estimate - silentMs) / 1000) : null;
  }
  if (!total || !completed || completed / total < 0.02 || stage_ms < 1500) return null;
  const remaining = total - completed;
  if (remaining <= 0) return null;
  return Math.ceil((stage_ms + silentMs) * remaining / completed / 1000);
}

export default function ExportProgressPanel({ progress }: { progress: ExportProgress | null }) {
  const { t } = useI18n();
  // Keep elapsed time live between native updates. The timer never moves the bar.
  const receivedAt = useMemo(() => performance.now(), [progress]);
  const [now, setNow] = useState(receivedAt);
  useEffect(() => {
    const timer = window.setInterval(() => setNow(performance.now()), 1000);
    return () => window.clearInterval(timer);
  }, []);
  const silentMs = Math.max(0, now - receivedAt);
  const [step, label] = progress ? stages[progress.stage] : [0, "正在准备导出"];
  const waiting = !progress || progress.stage === "choosing";
  const { completed = 0, total = 0, stage } = progress ?? {};
  const verifying = stage === "checking" || stage === "verifying";
  const ratio = total ? Math.min(1, completed / total) : null;
  const fraction = ratio === null ? null : verifying
    ? ((stage === "verifying" ? 1 : 0) + ratio) / 2 : ratio;
  const remaining = progress && remainingSeconds(progress, silentMs);
  let count = "";
  if (stage === "project_files") count = t("已复制 {count} 个文件", { count: completed });
  else if (stage === "writing") count = `${size(completed)} / ${size(total)}`;
  else if (verifying) count = t("校验 {pass} / 2", { pass: stage === "checking" ? 1 : 2 });
  else if (total) count = t(stage === "attachments" ? "{done} / {total} 条附件引用" : "{done} / {total} 个对话", { done: completed, total });

  const eta = remaining !== null
    ? t(verifying ? "预计导出还需约 {time}" : "当前步骤还需约 {time}", { time: duration(remaining) })
    : silentMs > 8000 ? t("等待下一次进度更新") : t("正在估算时间");

  return (
    <div className="export-progress">
      <ol className="export-steps" aria-label={t("导出步骤")}>
        {steps.map((name, i) => (
          <li key={name} aria-current={i === step ? "step" : undefined} className={i < step ? "complete" : ""}>
            <span aria-hidden="true">{i < step ? <Check size={14} /> : i + 1}</span>
            {t(name)}
          </li>
        ))}
      </ol>
      <div className="export-progress-row">
        <strong role="status">{t(label)}</strong>
        <span>{count}{fraction !== null && fraction < 1 && <b>{Math.floor(fraction * 100)}%</b>}</span>
      </div>
      <progress aria-label={t("当前步骤进度")} max={100} value={fraction === null ? undefined : fraction * 100} />
      {!waiting && (
        <div className="export-progress-row export-times">
          <span>{t("已用时 {time}", { time: duration(Math.floor((progress.elapsed_ms + silentMs) / 1000)) })}</span>
          <span>{stage === "finishing" || (verifying && fraction === 1)
            ? t("正在收尾") : fraction === 1 ? t("正在准备下一项") : eta}</span>
        </div>
      )}
      <p>{t("请保持 ReHome 打开，直到显示「迁移包已创建」。")}</p>
    </div>
  );
}
