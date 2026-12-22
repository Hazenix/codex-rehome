import type { RefObject } from "react";
import TransferProgress, { size } from "../../components/TransferProgress";
import { useI18n } from "../../lib/i18n";
import type { ImportProgress } from "../../lib/types";

const steps = ["检查与备份", "写入内容", "合并索引", "复核结果"];
const headings: Record<ImportProgress["step"], string> = {
  opening: "正在检查迁移包",
  mapping: "正在匹配项目目录",
  preview: "正在准备导入预览",
  comparing: "正在生成导入预览",
  preparing: "正在恢复你的工作",
  writing: "正在恢复你的工作",
  merging: "正在恢复你的工作",
  verifying: "正在恢复你的工作",
};
const labels: Record<ImportProgress["stage"], string> = {
  reading: "正在读取迁移包",
  digest: "正在校验迁移包",
  entries: "正在检查包内文件",
  checking_chats: "正在检查对话内容",
  final_digest: "正在确认迁移包未发生变化",
  scanning: "正在扫描本机数据",
  choosing_folder: "请选择本机目录",
  comparing_chats: "正在比对本机对话",
  checking_target: "正在检查导入环境",
  backup: "正在检查并备份目标文件",
  files: "正在写入文件",
  sessions: "正在处理对话",
  index: "正在合并会话索引",
  threads: "正在更新对话和项目归属",
  reading_history: "正在读取对话历史",
  history_positions: "正在核对历史记录位置",
  history_rows: "正在写入分页历史",
  verifying_files: "正在复核已写入的文件",
  verifying_chats: "正在复核已导入的对话",
  verifying_metadata: "正在核对索引和项目归属",
  finishing: "正在收尾",
  rolling_back: "导入未完成，正在自动回滚",
};

interface Props {
  headingRef: RefObject<HTMLHeadingElement | null>;
  progress: ImportProgress | null;
  phase: "inspecting" | "selecting" | "planning" | "restoring";
}

export default function ImportProgressPanel({ headingRef, progress, phase }: Props) {
  const { t } = useI18n();
  const restoring = phase === "restoring";
  const step = progress?.step ?? (restoring ? "preparing" : "preview");
  const { stage, completed: done = 0, total = 0 } = progress ?? {};
  const choosing = stage === "choosing_folder";
  const rollingBack = stage === "rolling_back";
  const fraction = total ? Math.min(1, done / total) : null;
  let count = "";
  if (total) {
    if (stage === "reading" || stage === "digest" || stage === "final_digest") {
      count = `${size(done)} / ${size(total)}`;
    } else if (stage === "backup" || stage === "files" || stage === "entries" || stage === "verifying_files" || stage === "scanning") {
      count = t("{done} / {total} 个文件", { done, total });
    } else if (stage === "history_rows") {
      count = t("{done} / {total} 条记录", { done, total });
    } else {
      count = t("{done} / {total} 个对话", { done, total });
    }
  }

  return (
    <div className="page processing-page transfer-processing" aria-busy="true">
      <h1 ref={headingRef} tabIndex={-1}>
        {t(rollingBack ? "正在恢复导入前的状态" : headings[step])}
      </h1>
      <TransferProgress
        progress={progress}
        steps={restoring && !rollingBack ? steps : undefined}
        stepsLabel={t("导入步骤")}
        step={["preparing", "writing", "merging", "verifying"].indexOf(step)}
        label={t(stage ? labels[stage] : "正在检查导入环境")}
        barLabel={t("导入进度")}
        count={count}
        fraction={fraction}
        waiting={choosing}
        finishing={stage === "finishing"}
        hint={t(restoring
          ? "请保持 ReHome 打开，完成后再重启 Codex。"
          : choosing ? "请在系统对话框中选择目录。" : "正在本机检查，尚未写入任何对话。")}
      />
    </div>
  );
}
