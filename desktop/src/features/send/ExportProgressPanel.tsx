import TransferProgress, { size } from "../../components/TransferProgress";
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

export default function ExportProgressPanel({ progress }: { progress: ExportProgress | null }) {
  const { t } = useI18n();
  const [step, label] = progress ? stages[progress.stage] : [0, "正在准备导出"];
  const waiting = !progress || progress.stage === "choosing";
  const { completed = 0, total = 0, stage } = progress ?? {};
  const verifying = stage === "checking" || stage === "verifying";
  const ratio = total ? Math.min(1, completed / total) : null;
  const fraction = ratio === null ? null : verifying
    ? ((stage === "verifying" ? 1 : 0) + ratio) / 2 : ratio;
  let count = "";
  if (stage === "project_files") count = t("已复制 {count} 个文件", { count: completed });
  else if (stage === "writing") count = `${size(completed)} / ${size(total)}`;
  else if (verifying) count = t("校验 {pass} / 2", { pass: stage === "checking" ? 1 : 2 });
  else if (total) count = t(stage === "attachments" ? "{done} / {total} 条附件引用" : "{done} / {total} 个对话", { done: completed, total });

  return (
    <TransferProgress
      progress={progress}
      steps={steps}
      stepsLabel={t("导出步骤")}
      step={step}
      label={t(label)}
      barLabel={t("当前步骤进度")}
      count={count}
      fraction={fraction}
      waiting={waiting}
      finishing={stage === "finishing" || (verifying && fraction === 1)}
      verificationEstimate={verifying ? progress?.verification_remaining_ms ?? null : undefined}
      hint={t("请保持 ReHome 打开，直到显示「迁移包已创建」。")}
    />
  );
}
