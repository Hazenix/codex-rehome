import { act, render, screen } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { beforeEach, expect, it, vi } from "vitest";
import App from "./App";
import { inventory } from "./test/fixtures";

const api = vi.hoisted(() => ({
  discoverCodex: vi.fn(), createPackage: vi.fn(), rememberExportPackage: vi.fn(),
  listTransactions: vi.fn(),
}));
vi.mock("./lib/api", () => api);
vi.mock("./lib/updater", () => ({
  checkForUpdates: vi.fn().mockResolvedValue({ status: "current", currentVersion: "0.1.40" }),
  installCheckedUpdate: vi.fn(),
}));

const [first, second, unassigned] = inventory.conversations;
const archived = { ...second, archive_path: "codex/archived_sessions/second.jsonl" };
const history = (...ids: string[]) => ({ ids, error: null });
const scanned = {
  ...inventory,
  conversations: [first, archived, unassigned],
  export_history: history(first.task_id),
};
const result = {
  package_path: "/synthetic/handoff.rehome", counts: inventory.counts, bytes_written: 100,
  archive_hash: "example", reveal_id: "example",
};
const button = (name: string | RegExp) => screen.getByRole("button", { name });

async function startExport() {
  const user = userEvent.setup();
  render(<App />);
  await user.click(await screen.findByRole("button", { name: "前往导出" }));
  const mode = screen.getByRole("checkbox", { name: /只迁移会话/ });
  if (!(mode as HTMLInputElement).checked) await user.click(mode);
  return user;
}

beforeEach(() => {
  vi.resetAllMocks();
  localStorage.clear();
  api.discoverCodex.mockResolvedValue(scanned);
  api.listTransactions.mockResolvedValue({ transactions: [], warnings: [] });
  api.createPackage.mockResolvedValue(null);
});

it("saves only the remaining readable chats in one click, then rescans for a new batch", async () => {
  api.discoverCodex.mockResolvedValueOnce({
    ...scanned,
    conversations: [...scanned.conversations, { ...first, task_id: "broken", archive_path: "codex/sessions/broken.jsonl.zst" }],
    unsupported_conversation_paths: ["/synthetic/sessions/broken.jsonl.zst"],
  });
  const all = history(first.task_id, archived.task_id, unassigned.task_id);
  api.createPackage.mockResolvedValueOnce({ ...result, export_history: all });
  const user = await startExport();
  await user.click(screen.getByRole("checkbox", { name: "选择项目 rehome-app" }));
  await user.type(screen.getByRole("searchbox"), "Desktop");
  await user.click(button("一键补导未导出对话（2）"));
  expect(api.createPackage).toHaveBeenCalledExactlyOnceWith({
    include_project_files: false, project_ids: [], conversation_ids: [archived.task_id, unassigned.task_id],
    skill_ids: [], plugin_ids: [], generated_image_ids: [],
  }, expect.any(Function));
  expect(screen.getByText(/本次扫描还有 0 个/)).toBeVisible();
  api.discoverCodex.mockResolvedValue({ ...scanned, export_history: all });
  await user.click(button("继续导出"));
  expect(screen.getByText("当前可导出的对话都已导出")).toBeVisible();
  expect(screen.queryByRole("button", { name: /一键补导/ })).toBeNull();
  api.discoverCodex.mockResolvedValue({
    ...scanned, export_history: all,
    conversations: [{ ...first, title: "Renamed", content_hash: "changed" }, { ...first, task_id: "new" }],
  });
  await user.click(button("重新扫描"));
  await user.click(button("一键补导未导出对话（1）"));
  expect(api.createPackage.mock.lastCall?.[0].conversation_ids).toEqual(["new"]);
});

it("tracks real bytes during a supplemental export and resets on cancellation and retry", async () => {
  const user = await startExport();
  let cancel!: (value: null) => void;
  api.createPackage.mockImplementation(() => new Promise((resolve) => { cancel = resolve; }));
  await user.click(button("一键补导未导出对话（2）"));
  const progress = () => screen.getByRole("progressbar", { name: "当前步骤进度" });
  const update = api.createPackage.mock.calls[0][1];
  act(() => update({ stage: "writing", completed: 1048576, total: 4194304, elapsed_ms: 8100, stage_ms: 100 }));
  expect(screen.getByText("1.0 MB / 4.0 MB")).toBeVisible();
  expect(progress()).toHaveAttribute("value", "25");
  expect(screen.getByText("正在估算时间")).toBeVisible();
  await act(async () => cancel(null));
  expect(screen.queryByRole("progressbar")).toBeNull();
  await user.click(button("选择保存位置并创建"));
  expect(progress()).not.toHaveAttribute("value");
  expect(screen.queryByText("1.0 MB / 4.0 MB")).toBeNull();
  await act(async () => cancel(null));
});

it("uses only a verified previous package and keeps the batch after cancellation or failure", async () => {
  api.discoverCodex.mockResolvedValue({ ...scanned, export_history: history() });
  api.rememberExportPackage.mockResolvedValueOnce(null)
    .mockRejectedValueOnce({ code: "package_invalid", message: "Invalid checksum" })
    .mockResolvedValueOnce(history(first.task_id));
  const user = await startExport();
  await user.click(button("用旧迁移包补录"));
  expect(screen.getByText("首次导出后可一键补导")).toBeVisible();
  await user.click(button("用旧迁移包补录"));
  expect(screen.getByRole("alert")).toHaveTextContent("Invalid checksum");
  await user.click(button("用旧迁移包补录"));
  expect(screen.getByText("已补录 1 条新记录。")).toBeVisible();
  expect(api.createPackage).not.toHaveBeenCalled();
  await user.click(button("一键补导未导出对话（2）"));
  await user.click(button("修改选择"));
  api.createPackage.mockRejectedValueOnce({ code: "codex_running", message: "busy" });
  await user.click(button("一键补导未导出对话（2）"));
  await user.click(button("重新检查并导出"));
  expect(api.createPackage).toHaveBeenCalledTimes(3);
  for (const [selection] of api.createPackage.mock.calls) {
    expect(selection.conversation_ids).toEqual([archived.task_id, unassigned.task_id]);
  }
});

it("requires explicit consent before repeating an exported fork source", async () => {
  const child = { ...archived, classification: { ...second.classification, required_source_id: first.task_id } };
  api.discoverCodex.mockResolvedValue({ ...scanned, conversations: [first, child] });
  const user = await startExport();
  await user.click(button("一键补导未导出对话（1）"));
  expect(api.createPackage).not.toHaveBeenCalled();
  expect(button("选择保存位置并创建")).toBeDisabled();
  expect(screen.getByText(first.title)).toBeVisible();
  await user.click(button("勾选这些原对话"));
  await user.click(button("选择保存位置并创建"));
  expect(api.createPackage.mock.lastCall?.[0].conversation_ids).toEqual([child.task_id, first.task_id]);
});

it("updates the next batch on returning home and keeps a successful package visible on record errors", async () => {
  api.discoverCodex.mockResolvedValue({ ...scanned, export_history: history() });
  api.createPackage.mockResolvedValueOnce({ ...result, export_history: history(first.task_id) })
    .mockResolvedValueOnce({ ...result, export_history: { ids: [], error: "disk full" } });
  const user = await startExport();
  await user.click(screen.getByRole("checkbox", { name: "选择项目 rehome-app" }));
  await user.click(button("继续"));
  await user.click(button("选择保存位置并创建"));
  await user.click(button("回首页"));
  await user.click(button("前往导出"));
  await user.click(button("一键补导未导出对话（2）"));
  expect(screen.getByRole("alert")).toHaveTextContent("disk full");
  expect(screen.getByText("handoff.rehome")).toBeVisible();
  await user.click(button("返回"));
  await user.click(button("修改选择"));
  expect(screen.queryByRole("button", { name: /一键补导/ })).toBeNull();
  expect(button("继续")).toBeEnabled();
});
