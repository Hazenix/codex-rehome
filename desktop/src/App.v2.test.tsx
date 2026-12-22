import { act, render, screen, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { beforeEach, describe, expect, it, vi } from "vitest";

import App from "./App";
import { version as appVersion } from "../package.json";

const api = vi.hoisted(() => ({
  applyRestore: vi.fn(),
  buildRestorePlan: vi.fn(),
  createPackage: vi.fn(),
  discoverCodex: vi.fn(),
  inspectPackage: vi.fn(),
  listTransactions: vi.fn(),
  openPath: vi.fn(),
  openRestoredThread: vi.fn(),
  rollbackTransaction: vi.fn(),
  selectRestoreDestinations: vi.fn(),
  prepareSupport: vi.fn(),
  copySupportText: vi.fn(),
  openSupportIssue: vi.fn(),
}));

const updater = vi.hoisted(() => ({
  checkForUpdates: vi.fn(),
  installCheckedUpdate: vi.fn(),
}));

vi.mock("./lib/api", () => api);
vi.mock("./lib/updater", () => updater);

import {
  inventory,
  preview,
  basePlan,
  committedTransaction,
} from "./test/fixtures";

beforeEach(() => {
  vi.resetAllMocks();
  window.localStorage.clear();
  api.discoverCodex.mockResolvedValue(inventory);
  api.listTransactions.mockResolvedValue({ transactions: [], warnings: [] });
  api.inspectPackage.mockResolvedValue(preview);
  api.selectRestoreDestinations.mockResolvedValue({
    selection_id: "13131313-1313-4131-8131-131313131313",
    target_codex_home: inventory.codex_home,
    projects_root: "C:\\Restored Projects",
    backup_root: "C:\\ReHome Backups",
  });
  api.buildRestorePlan.mockResolvedValue(basePlan);
  api.openPath.mockResolvedValue(undefined);
  api.prepareSupport.mockResolvedValue({
    support_id: "incident",
    codex_text: "Synthetic local diagnostic",
    github_text: "Synthetic public summary",
    saved: true,
    reveal_id: null,
    can_recheck: false,
  });
  api.openRestoredThread.mockResolvedValue("registered");
  api.rollbackTransaction.mockResolvedValue({
    transaction_id: committedTransaction.transaction_id,
    completed_at: "2026-07-23T09:10:00Z",
    restored_files: 8,
    success: true,
  });
  api.applyRestore.mockResolvedValue({
    transaction_id: committedTransaction.transaction_id,
    package_id: preview.manifest.package_id,
    completed_at: "2026-07-23T09:05:00Z",
    restored_files: 8,
    restored_bytes: 4096,
    registrations: [],
    verification: {
      package_checksum_valid: true,
      files_valid: true,
      sessions_valid: true,
      session_index_valid: true,
      sqlite_threads_valid: true,
      path_mapping_valid: true,
      forbidden_files_absent: true,
      project_files_valid: true,
      app_registration_valid: true,
      app_visible_ready: true,
    },
  });
  updater.checkForUpdates.mockResolvedValue({
    status: "current",
    currentVersion: "0.1.4",
  });
  updater.installCheckedUpdate.mockResolvedValue(undefined);
});

async function menu(user: ReturnType<typeof userEvent.setup>, name: string) {
  await user.click(screen.getByRole("button", { name: "更多选项" }));
  await user.click(screen.getByRole("menuitem", { name }));
}
async function plannedImport(user: ReturnType<typeof userEvent.setup>) {
  await user.click(screen.getByRole("button", { name: "前往导入" }));
  await user.click(screen.getByRole("button", { name: "选择迁移包" }));
  await user.click(await screen.findByRole("button", { name: "继续" }));
  await user.click(screen.getByRole("button", { name: "选择项目保存位置" }));
  await user.click(screen.getByRole("button", { name: "预览导入内容" }));
}
it("shows the settings and deferred conversations while allowing the rest to be imported", async () => {
  const user = userEvent.setup();
  api.buildRestorePlan.mockResolvedValue({
    ...basePlan,
    configuration_differences: [{ setting: "model_provider", source: "custom-provider", target: "openai" }],
    deferred_conversations: [{ task_id: "deferred-id", title: "Conflicting sample", required_source_id: null }],
  });
  render(<App />);
  await plannedImport(user);

  expect(await screen.findByText("配置差异")).toBeVisible();
  expect(screen.getByText("custom-provider")).toBeVisible();
  expect(screen.getByText("openai")).toBeVisible();
  expect(screen.getByText("Conflicting sample")).toBeVisible();
  const importButton = screen.getByRole("button", { name: "导入到 Codex" });
  expect(importButton).toBeDisabled();
  await user.click(screen.getByRole("checkbox", { name: "确认已保存当前 Codex 工作" }));
  expect(importButton).toBeEnabled();
  await user.click(importButton);
  expect(api.applyRestore).toHaveBeenCalledOnce();
  expect(await screen.findByText("暂缓导入 1 条会话")).toBeVisible();
});

it("can plan copies after importing the unaffected conversations", async () => {
  const user = userEvent.setup();
  api.inspectPackage.mockResolvedValue({
    ...preview,
    manifest: { ...preview.manifest, mode: "sessions_only", projects: [], counts: { ...preview.manifest.counts, projects: 0 } },
  });
  const deferred = {
    ...basePlan,
    deferred_conversations: [{ task_id: "deferred-id", title: "Updated chat", required_source_id: null }],
  };
  api.buildRestorePlan.mockResolvedValueOnce(deferred).mockResolvedValueOnce({
    ...basePlan,
    plan_id: "copy-plan",
    deferred_conversations: [],
    sessions: [{ target_task_id: "copy-id", title: "Updated chat · ReHome", action: "import_as_branch" }],
  });
  render(<App />);
  await user.click(screen.getByRole("button", { name: "前往导入" }));
  await user.click(screen.getByRole("button", { name: "选择迁移包" }));
  await user.click(await screen.findByRole("button", { name: "继续" }));
  await user.click(screen.getByRole("button", { name: "预览导入内容" }));

  const confirm = () => user.click(screen.getByRole("checkbox", { name: "确认已保存当前 Codex 工作" }));
  await confirm();
  await user.click(screen.getByRole("button", { name: "导入到 Codex" }));
  await user.click(await screen.findByRole("button", { name: "预览将暂缓会话导入为副本" }));

  expect(await screen.findByText("Updated chat · ReHome")).toBeVisible();
  expect(api.buildRestorePlan).toHaveBeenLastCalledWith(preview.selection_id, "13131313-1313-4131-8131-131313131313", undefined, true, expect.any(Function));
  expect(api.applyRestore).toHaveBeenCalledTimes(1);
  expect(screen.getByRole("button", { name: "导入到 Codex" })).toBeDisabled();
  await confirm();
  await user.click(screen.getByRole("button", { name: "导入到 Codex" }));
  expect(api.applyRestore).toHaveBeenLastCalledWith("copy-plan", expect.anything(), expect.any(Function));
  expect(await screen.findByText("已核对 1 个对话")).toBeVisible();
});

describe("V2 utility safeguards", () => {
  it.each([true, false])(
    "invalidates a preserved import result after undo settles with success=%s",
    async (success) => {
      const user = userEvent.setup();
      api.listTransactions.mockResolvedValue({
        transactions: [committedTransaction],
        warnings: [],
      });
      api.rollbackTransaction.mockImplementation(async () => {
        if (success)
          api.listTransactions.mockResolvedValue({
            transactions: [{ ...committedTransaction, status: "rolled_back" }],
            warnings: [],
          });
        return {
          transaction_id: committedTransaction.transaction_id,
          success,
          restored_files: 8,
          completed_at: "now",
        };
      });
      render(<App />);
      await screen.findByText(inventory.codex_home);
      await plannedImport(user);
      await user.click(
        screen.getByRole("checkbox", { name: "确认已保存当前 Codex 工作" }),
      );
      await user.click(screen.getByRole("button", { name: "导入到 Codex" }));
      await user.click(
        await screen.findByRole("button", { name: "确认旧对话能用" }),
      );
      const useDialog = screen.getByRole("dialog");
      for (const check of within(useDialog).getAllByRole("checkbox"))
        await user.click(check);
      await user.click(
        within(useDialog).getByRole("button", { name: "确认能用" }),
      );
      expect(screen.getByText("已由你确认能用")).toBeVisible();
      await user.click(screen.getByRole("button", { name: "查看迁移记录" }));
      await user.click(
        await screen.findByRole("button", { name: "回滚此事务" }),
      );
      await user.click(
        within(screen.getByRole("dialog")).getByRole("button", {
          name: "确认撤销",
        }),
      );
      await screen.findByText(
        success ? "已回滚" : "撤销未完成，请保留备份并查看诊断。",
      );
      await user.click(screen.getByRole("button", { name: "返回" }));
      expect(
        await screen.findByRole("button", { name: "预览导入内容" }),
      ).toBeVisible();
      expect(
        screen.queryByRole("button", { name: "确认旧对话能用" }),
      ).toBeNull();
      expect(screen.queryByText("已由你确认能用")).toBeNull();
      expect(
        localStorage.getItem(
          "rehome-use-confirmed:" + committedTransaction.transaction_id,
        ),
      ).toBeNull();
      expect(api.applyRestore).toHaveBeenCalledOnce();
    },
  );

  it("keeps the codex_running reason in view and retries the same selection without opening support", async () => {
    const user = userEvent.setup();
    api.discoverCodex.mockResolvedValue({ ...inventory, source_os: "macos" });
    api.createPackage.mockRejectedValueOnce({
      code: "codex_running",
      message: "当前数据目录仍在使用。请完全退出使用该目录的 Codex、ChatGPT 或相关扩展，再重试。\nChatGPT (PID 42)",
      support_id: "incident",
    }).mockResolvedValueOnce(null);
    render(<App />);
    await user.click(await screen.findByRole("button", { name: "前往导出" }));
    await user.click(screen.getByRole("checkbox", { name: /只迁移会话/ }));
    await user.click(screen.getByRole("checkbox", { name: "全选迁移内容" }));
    await user.click(screen.getByRole("button", { name: "继续" }));
    await user.click(screen.getByRole("button", { name: "选择保存位置并创建" }));
    expect(await screen.findByRole("alert")).toHaveTextContent("当前数据目录仍在使用");
    expect(api.prepareSupport).not.toHaveBeenCalled();
    expect(screen.queryByRole("button", { name: "复制给 Codex" })).toBeNull();
    expect(screen.getByRole("alert")).toHaveTextContent("⌘Q");
    expect(screen.getByRole("alert")).toHaveTextContent("ChatGPT (PID 42)");
    await user.click(screen.getByRole("button", { name: "重新检查并导出" }));
    expect(api.createPackage).toHaveBeenCalledTimes(2);
    expect(api.createPackage.mock.calls[1][0]).toEqual(api.createPackage.mock.calls[0][0]);
    expect(screen.queryByRole("alert")).toBeNull();
  });

  it("identifies a missing rollout and keeps the same export selection for retry", async () => {
    const user = userEvent.setup();
    api.createPackage.mockRejectedValueOnce({
      code: "package_invalid", message: "Codex rollout unavailable for conversation demo-id (no readable replacement): No such file or directory (os error 2)",
      support_id: "incident",
    }).mockResolvedValueOnce(null);
    render(<App />);
    await user.click(await screen.findByRole("button", { name: "前往导出" }));
    await user.click(screen.getByRole("checkbox", { name: /只迁移会话/ }));
    await user.click(screen.getByRole("checkbox", { name: "全选迁移内容" }));
    await user.click(screen.getByRole("button", { name: "继续" }));
    await user.click(screen.getByRole("button", { name: "选择保存位置并创建" }));
    const alert = await screen.findByRole("alert");
    expect(alert).toHaveTextContent("会话文件发生变化");
    expect(alert).toHaveTextContent("demo-id");
    expect(alert).toHaveTextContent("os error 2");
    expect(api.prepareSupport).not.toHaveBeenCalled();
    await user.click(screen.getByRole("button", { name: "重新检查并导出" }));
    expect(api.createPackage.mock.calls[1][0]).toEqual(api.createPackage.mock.calls[0][0]);
    expect(screen.queryByRole("alert")).toBeNull();
  });

  it("distinguishes a failed codex_running check from a confirmed busy profile", async () => {
    const user = userEvent.setup();
    api.createPackage.mockRejectedValueOnce({
      code: "codex_running", message: "无法确认 Codex 数据目录是否空闲。lsof failed",
      support_id: "incident",
    });
    render(<App />);
    await user.click(await screen.findByRole("button", { name: "前往导出" }));
    await user.click(screen.getByRole("checkbox", { name: /只迁移会话/ }));
    await user.click(screen.getByRole("checkbox", { name: "全选迁移内容" }));
    await user.click(screen.getByRole("button", { name: "继续" }));
    await user.click(screen.getByRole("button", { name: "选择保存位置并创建" }));
    const alert = await screen.findByRole("alert");
    expect(alert).toHaveTextContent("lsof failed");
    expect(alert).not.toHaveTextContent("当前数据目录仍在使用");
    await user.click(screen.getByRole("button", { name: "修改选择" }));
    expect(screen.getByRole("checkbox", { name: "全选迁移内容" })).toBeChecked();
    expect(screen.queryByRole("alert")).toBeNull();
  });

  it.each(["export", "restore"])(
    "keeps the automatic %s failure solution in view instead of focusing the old heading",
    async (kind) => {
      const user = userEvent.setup();
      const failure = { message: "synthetic failure", support_id: "incident" };
      render(<App />);
      await screen.findByText(inventory.codex_home);
      if (kind === "export") {
        api.createPackage.mockRejectedValue(failure);
        await user.click(screen.getByRole("button", { name: "前往导出" }));
        await user.click(
          screen.getByRole("checkbox", { name: "选择项目 rehome-app" }),
        );
        await user.click(screen.getByRole("button", { name: "继续" }));
        await user.click(
          screen.getByRole("button", { name: "选择保存位置并创建" }),
        );
      } else {
        api.applyRestore.mockRejectedValue(failure);
        await plannedImport(user);
        await user.click(
          screen.getByRole("checkbox", { name: "确认已保存当前 Codex 工作" }),
        );
        await user.click(screen.getByRole("button", { name: "导入到 Codex" }));
      }
      const copy = await screen.findByRole("button", { name: "复制给 Codex" });
      expect(screen.getByRole("heading", { level: 1 })).not.toHaveFocus();
      const previewText = screen.getByRole("textbox", { name: "求助内容预览" });
      expect(
        copy.compareDocumentPosition(previewText) &
          Node.DOCUMENT_POSITION_FOLLOWING,
      ).toBeTruthy();
      expect(api.copySupportText).not.toHaveBeenCalled();
      expect(api.openSupportIssue).not.toHaveBeenCalled();
    },
  );
  it("keeps the interface usable when preference storage is unavailable and updates the document language", async () => {
    const read = vi
      .spyOn(Storage.prototype, "getItem")
      .mockImplementation(() => {
        throw new Error("storage disabled");
      });
    const write = vi
      .spyOn(Storage.prototype, "setItem")
      .mockImplementation(() => {
        throw new Error("storage disabled");
      });
    try {
      const user = userEvent.setup();
      render(<App />);
      expect(document.documentElement.lang).toBe("zh-CN");
      await menu(user, "English");
      expect(
        screen.getByRole("heading", { name: "Bring your work with you." }),
      ).toBeVisible();
      expect(document.documentElement.lang).toBe("en");
    } finally {
      read.mockRestore();
      write.mockRestore();
    }
  });
  it("replaces the sidebar with a menu and preserves language, history and help access", async () => {
    const user = userEvent.setup();
    render(<App />);
    await screen.findByText(inventory.codex_home);
    expect(document.querySelector("aside.sidebar")).toBeNull();
    expect(
      screen.getByRole("heading", { name: "把工作带到新电脑。" }),
    ).toBeVisible();
    await menu(user, "帮助");
    expect(
      screen.getByRole("heading", { name: "需要一点帮助？" }),
    ).toBeVisible();
    await menu(user, "设置与关于");
    expect(screen.getByRole("heading", { name: "设置与关于" })).toBeVisible();
    await user.click(screen.getByRole("button", { name: "Switch to English" }));
    expect(
      screen.getByRole("heading", { name: "Settings & about" }),
    ).toBeVisible();
  });
  it("reviews export selection before opening the native save picker", async () => {
    const user = userEvent.setup();
    api.createPackage.mockResolvedValue(null);
    render(<App />);
    await screen.findByText(inventory.codex_home);
    await user.click(screen.getByRole("button", { name: "前往导出" }));
    await user.click(
      screen.getByRole("checkbox", { name: "选择项目 rehome-app" }),
    );
    await user.click(screen.getByRole("button", { name: "继续" }));
    expect(api.createPackage).not.toHaveBeenCalled();
    expect(
      screen.getByRole("heading", { name: "确认要带走的内容" }),
    ).toBeVisible();
    const batchHelp = screen.getByText("如何分批迁移？");
    await user.click(batchHelp);
    expect(screen.getByText(/每次只选一部分对话，分别保存成不同的迁移包/)).toBeVisible();
    expect(api.createPackage).not.toHaveBeenCalled();
    await user.click(
      screen.getByRole("button", { name: "选择保存位置并创建" }),
    );
    expect(api.createPackage).toHaveBeenCalledOnce();
    expect(
      screen.getByRole("heading", { name: "确认要带走的内容" }),
    ).toBeVisible();
  });
  it("filters projects without discarding hidden selections and uses mixed select-all", async () => {
    const user = userEvent.setup();
    render(<App />);
    await screen.findByText(inventory.codex_home);
    await user.click(screen.getByRole("button", { name: "前往导出" }));
    await user.click(
      screen.getByRole("checkbox", { name: "选择项目 rehome-app" }),
    );
    expect(
      screen.getByRole("checkbox", { name: "全选迁移内容" }),
    ).toBePartiallyChecked();
    await user.type(
      screen.getByRole("searchbox", { name: "搜索项目或对话" }),
      "notes",
    );
    expect(
      screen.queryByRole("checkbox", { name: "选择项目 rehome-app" }),
    ).toBeNull();
    await user.clear(screen.getByRole("searchbox", { name: "搜索项目或对话" }));
    expect(
      screen.getByRole("checkbox", { name: "选择项目 rehome-app" }),
    ).toBeChecked();
    await menu(user, "设置与关于");
    await user.click(screen.getByRole("button", { name: "返回" }));
    expect(
      screen.getByRole("checkbox", { name: "选择项目 rehome-app" }),
    ).toBeChecked();
  });
  it("marks a project as partially selected when its files are selected but a chat is omitted", async () => {
    const user = userEvent.setup();
    render(<App />);
    await screen.findByText(inventory.codex_home);
    await user.click(screen.getByRole("button", { name: "前往导出" }));
    await user.click(
      screen.getByRole("checkbox", { name: "选择项目 rehome-app" }),
    );
    await user.click(
      screen.getByRole("checkbox", { name: "选择对话 Desktop workflow" }),
    );
    expect(
      screen.getByRole("checkbox", { name: "选择项目 rehome-app" }),
    ).toBePartiallyChecked();
    await user.click(screen.getByRole("button", { name: "继续" }));
    expect(api.createPackage).not.toHaveBeenCalled();
    expect(screen.getByText("0 个对话 · 包含项目文件")).toBeVisible();
  });
  it("does not claim actual chat use from system verification and requires all three checks", async () => {
    const user = userEvent.setup();
    render(<App />);
    await screen.findByText(inventory.codex_home);
    await plannedImport(user);
    await user.click(
      screen.getByRole("checkbox", { name: "确认已保存当前 Codex 工作" }),
    );
    await user.click(screen.getByRole("button", { name: "导入到 Codex" }));
    expect(await screen.findByText("实际使用待确认")).toBeVisible();
    await user.click(screen.getByRole("button", { name: "确认旧对话能用" }));
    const dialog = screen.getByRole("dialog", { name: "旧对话能正常使用吗？" });
    const confirm = within(dialog).getByRole("button", { name: "确认能用" });
    expect(confirm).toBeDisabled();
    const checks = within(dialog).getAllByRole("checkbox");
    for (const check of checks) expect(check).not.toBeChecked();
    await user.click(checks[0]);
    await user.click(checks[1]);
    expect(confirm).toBeDisabled();
    await user.click(checks[2]);
    await user.click(confirm);
    expect(screen.getByText("已由你确认能用")).toBeVisible();
    expect(api.applyRestore).toHaveBeenCalledOnce();
  });
  it("cancels rollback safely and calls the backend only after explicit confirmation", async () => {
    const user = userEvent.setup();
    api.listTransactions.mockResolvedValue({
      transactions: [committedTransaction],
      warnings: [],
    });
    render(<App />);
    await screen.findByText(inventory.codex_home);
    await menu(user, "迁移记录");
    await user.click(await screen.findByRole("button", { name: "回滚此事务" }));
    expect(api.rollbackTransaction).not.toHaveBeenCalled();
    let dialog = screen.getByRole("dialog", { name: "撤销这次导入？" });
    expect(within(dialog).getByRole("button", { name: "取消" })).toHaveFocus();
    await user.click(within(dialog).getByRole("button", { name: "取消" }));
    expect(api.rollbackTransaction).not.toHaveBeenCalled();
    await user.click(screen.getByRole("button", { name: "回滚此事务" }));
    dialog = screen.getByRole("dialog", { name: "撤销这次导入？" });
    await user.click(within(dialog).getByRole("button", { name: "确认撤销" }));
    expect(api.rollbackTransaction).toHaveBeenCalledWith(
      committedTransaction.transaction_id,
      "rollback",
    );
  });
  it("traps confirmation focus and restores it when Escape cancels", async () => {
    const user = userEvent.setup();
    api.listTransactions.mockResolvedValue({
      transactions: [committedTransaction],
      warnings: [],
    });
    const root = document.createElement("div");
    root.id = "root";
    document.body.appendChild(root);
    const view = render(<App />, { container: root });
    try {
      await screen.findByText(inventory.codex_home);
      await menu(user, "迁移记录");
      const undo = await screen.findByRole("button", { name: "回滚此事务" });
      await user.click(undo);
      expect(root).toHaveAttribute("inert");
      const dialog = screen.getByRole("dialog");
      const cancel = within(dialog).getByRole("button", { name: "取消" });
      const confirm = within(dialog).getByRole("button", { name: "确认撤销" });
      await user.tab({ shift: true });
      expect(confirm).toHaveFocus();
      await user.tab();
      expect(cancel).toHaveFocus();
      await user.keyboard("{Escape}");
      expect(screen.queryByRole("dialog")).toBeNull();
      expect(root).not.toHaveAttribute("inert");
      expect(undo).toHaveFocus();
      expect(api.rollbackTransaction).not.toHaveBeenCalled();
    } finally {
      view.unmount();
      root.remove();
    }
  });
  it("does not advance an integrity-invalid package or call preview or restore", async () => {
    const user = userEvent.setup();
    api.inspectPackage.mockResolvedValue({ ...preview, checksum_valid: false });
    render(<App />);
    await screen.findByText(inventory.codex_home);
    await user.click(screen.getByRole("button", { name: "前往导入" }));
    await user.click(screen.getByRole("button", { name: "选择迁移包" }));
    expect(await screen.findByRole("button", { name: "继续" })).toBeDisabled();
    expect(api.buildRestorePlan).not.toHaveBeenCalled();
    expect(api.applyRestore).not.toHaveBeenCalled();
  });
  it("confirms an update before any install and cancels without mutation", async () => {
    const user = userEvent.setup();
    updater.checkForUpdates.mockResolvedValue({
      status: "available",
      currentVersion: "0.1.28",
      version: "0.1.29",
      notes: "Updated interface",
    });
    render(<App />);
    await menu(user, "设置与关于");
    await user.click(
      await screen.findByRole("button", { name: "更新到 0.1.29" }),
    );
    expect(updater.installCheckedUpdate).not.toHaveBeenCalled();
    const dialog = screen.getByRole("dialog", { name: "现在更新 ReHome？" });
    await user.click(within(dialog).getByRole("button", { name: "稍后" }));
    expect(updater.installCheckedUpdate).not.toHaveBeenCalled();
  });
  it("checks from the persistent version shortcut and shares the result with Settings", async () => {
    const user = userEvent.setup();
    updater.checkForUpdates
      .mockResolvedValueOnce({ status: "current", currentVersion: appVersion })
      .mockResolvedValueOnce({
        status: "available",
        currentVersion: appVersion,
        version: "0.1.30",
        notes: "Update details",
      });
    render(<App />);
    const footer = screen.getByRole("contentinfo", { name: "版本与更新" });
    const shortcut = await within(footer).findByRole("button", {
      name: `版本 ${appVersion}，检查更新`,
    });
    expect(shortcut).toHaveTextContent(`v${appVersion}`);
    expect(updater.checkForUpdates).toHaveBeenCalledTimes(1);
    shortcut.focus();
    await user.keyboard("{Enter}");
    const available = await within(footer).findByRole("button", {
      name: `版本 ${appVersion}，发现更新`,
    });
    expect(available).toHaveTextContent("发现更新");
    await user.click(available);
    const dialog = screen.getByRole("dialog", { name: "现在更新 ReHome？" });
    expect(within(dialog).getByText("Update details")).toBeVisible();
    await user.click(within(dialog).getByRole("button", { name: "稍后" }));
    expect(updater.installCheckedUpdate).not.toHaveBeenCalled();
    expect(available).toHaveFocus();
    await menu(user, "设置与关于");
    expect(screen.getByRole("button", { name: "更新到 0.1.30" })).toBeEnabled();
    expect(updater.checkForUpdates).toHaveBeenCalledTimes(2);
    await user.click(screen.getByRole("button", { name: "ReHome 首页" }));
    await user.click(screen.getByRole("button", { name: "前往导出" }));
    expect(available).toBeVisible();
    expect(updater.checkForUpdates).toHaveBeenCalledTimes(2);
  });
  it("keeps the installed version visible offline and lets the footer retry in English", async () => {
    const user = userEvent.setup();
    updater.checkForUpdates
      .mockRejectedValueOnce(new Error("offline"))
      .mockResolvedValueOnce({ status: "current", currentVersion: appVersion });
    render(<App />);
    const footer = screen.getByRole("contentinfo", { name: "版本与更新" });
    await within(footer).findByText("检查失败，点击重试");
    expect(within(footer).getByText(`v${appVersion}`)).toBeVisible();
    await menu(user, "English");
    const retry = within(footer).getByRole("button", {
      name: `Version ${appVersion}, check for updates`,
    });
    expect(retry).toHaveTextContent("Check failed · Retry");
    await user.click(retry);
    expect(await within(footer).findByText("Up to date")).toBeVisible();
    expect(updater.checkForUpdates).toHaveBeenCalledTimes(2);
  });
  it("locks the workspace during an update started from the footer and unlocks after failure", async () => {
    const user = userEvent.setup();
    let reject!: (reason: unknown) => void;
    updater.checkForUpdates.mockResolvedValue({
      status: "available",
      currentVersion: appVersion,
      version: "0.1.30",
      notes: null,
    });
    updater.installCheckedUpdate.mockReturnValue(
      new Promise((_, fail) => {
        reject = fail;
      }),
    );
    render(<App />);
    const footer = screen.getByRole("contentinfo", { name: "版本与更新" });
    await user.click(
      await within(footer).findByRole("button", {
        name: `版本 ${appVersion}，发现更新`,
      }),
    );
    await user.click(screen.getByRole("button", { name: "安装并重启" }));
    expect(document.querySelector("main.workspace")).toHaveAttribute("inert");
    expect(within(footer).getByRole("button")).toBeDisabled();
    expect(within(footer).getByRole("progressbar")).not.toHaveAttribute(
      "value",
    );
    expect(updater.installCheckedUpdate).toHaveBeenCalledOnce();
    await act(async () => reject(new Error("download failed")));
    expect(document.querySelector("main.workspace")).not.toHaveAttribute(
      "inert",
    );
    expect(within(footer).getByRole("button")).toBeEnabled();
    expect(within(footer).getByText("更新未完成，点击重试")).toBeVisible();
  });
  it("reports the initial package check, folder lookup and preview, clearing progress after cancellation", async () => {
    const user = userEvent.setup();
    let cancel!: (value: null) => void;
    api.inspectPackage.mockReturnValueOnce(new Promise(resolve => { cancel = resolve; }));
    render(<App />);
    await screen.findByText(inventory.codex_home);
    await user.click(screen.getByRole("button", { name: "前往导入" }));
    await user.click(screen.getByRole("button", { name: "选择迁移包" }));
    const inspect = api.inspectPackage.mock.calls[0][0];
    act(() => inspect({ step: "opening", stage: "reading", completed: 1024, total: 2048, elapsed_ms: 100, stage_ms: 100 }));
    expect(screen.getByText("1.0 KB / 2.0 KB")).toBeVisible();
    expect(screen.getByText("正在估算时间")).toBeVisible();
    act(() => inspect({ step: "opening", stage: "checking_chats", completed: 25, total: 100, elapsed_ms: 7000, stage_ms: 4000 }));
    expect(screen.getByText("正在检查对话内容")).toBeVisible();
    expect(screen.getByText("当前步骤还需约 00:12")).toBeVisible();
    await act(async () => cancel(null));
    expect(screen.queryByRole("progressbar")).toBeNull();
    await user.click(screen.getByRole("button", { name: "选择迁移包" }));
    await user.click(await screen.findByRole("button", { name: "继续" }));
    let choose!: (value: unknown) => void;
    api.selectRestoreDestinations.mockReturnValueOnce(new Promise(resolve => { choose = resolve; }));
    await user.click(screen.getByRole("button", { name: "选择项目保存位置" }));
    const mapping = api.selectRestoreDestinations.mock.calls[0][2];
    act(() => mapping({ step: "mapping", stage: "choosing_folder", completed: 0, total: 0, elapsed_ms: 800, stage_ms: 0 }));
    expect(screen.getByText("请选择本机目录")).toBeVisible();
    expect(screen.queryByText(/还需约/)).toBeNull();
    await act(async () => choose({ selection_id: "selected", projects_root: "test", backup_root: "backup" }));
    let planned!: (value: typeof basePlan) => void;
    api.buildRestorePlan.mockReturnValueOnce(new Promise(resolve => { planned = resolve; }));
    await user.click(screen.getByRole("button", { name: "预览导入内容" }));
    const previewProgress = api.buildRestorePlan.mock.calls[0][4];
    act(() => previewProgress({ step: "comparing", stage: "comparing_chats", completed: 3, total: 4, elapsed_ms: 500, stage_ms: 100 }));
    act(() => inspect({ step: "opening", stage: "entries", completed: 1, total: 10, elapsed_ms: 1000, stage_ms: 100 }));
    expect(screen.getByText("正在比对本机对话")).toBeVisible();
    expect(screen.getByRole("progressbar")).toHaveAttribute("value", "75");
    await act(async () => planned(basePlan));
    expect(screen.queryByRole("progressbar")).toBeNull();
  });

  it("locks navigation during an actual restore and shows no fabricated progress stages", async () => {
    const user = userEvent.setup();
    let reject!: (reason: unknown) => void;
    api.applyRestore.mockReturnValue(
      new Promise((_r, j) => {
        reject = j;
      }),
    );
    render(<App />);
    await screen.findByText(inventory.codex_home);
    await plannedImport(user);
    await user.click(
      screen.getByRole("checkbox", { name: "确认已保存当前 Codex 工作" }),
    );
    await user.click(screen.getByRole("button", { name: "导入到 Codex" }));
    expect(screen.getByRole("button", { name: "ReHome 首页" })).toBeDisabled();
    expect(screen.getByRole("button", { name: "更多选项" })).toBeDisabled();
    expect(
      within(screen.getByRole("contentinfo", { name: "版本与更新" })).getByRole(
        "button",
      ),
    ).toBeDisabled();
    const bar = screen.getByRole("progressbar", { name: "导入进度" });
    expect(bar).not.toHaveAttribute("value");
    const notify = api.applyRestore.mock.calls[0][2];
    act(() => notify({ step: "writing", stage: "sessions", completed: 938, total: 3752, elapsed_ms: 23000, stage_ms: 5000 }));
    expect(screen.getByText("938 / 3752 个对话")).toBeVisible();
    expect(bar).toHaveAttribute("value", "25");
    expect(screen.getByText("当前步骤还需约 00:15")).toBeVisible();
    expect(screen.getByText("已用时 00:23")).toBeVisible();
    act(() => notify({ step: "merging", stage: "history_rows", completed: 2, total: 4, elapsed_ms: 25000, stage_ms: 100 }));
    expect(bar).toHaveAttribute("value", "50");
    expect(screen.getByText("2 / 4 条记录")).toBeVisible();
    expect(screen.queryByText("当前步骤还需约 00:15")).toBeNull();
    act(() => notify({ step: "verifying", stage: "rolling_back", completed: 0, total: 0, elapsed_ms: 29000, stage_ms: 0 }));
    expect(screen.getByText("导入未完成，正在自动回滚")).toBeVisible();
    expect(bar).not.toHaveAttribute("value");
    await act(async () => reject(new Error("test stop")));
    expect(
      within(screen.getByRole("contentinfo", { name: "版本与更新" })).getByRole(
        "button",
      ),
    ).toBeEnabled();
  });
});
