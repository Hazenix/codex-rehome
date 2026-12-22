import { act, render, screen } from "@testing-library/react";
import { expect, it, vi } from "vitest";
import { I18nProvider } from "../lib/i18n";
import ImportProgressPanel from "../features/receive/ImportProgressPanel";

it("keeps time during a slow write without inventing new progress or keeping a stale ETA", () => {
  vi.useFakeTimers({ toFake: ["setInterval", "clearInterval", "performance"] });
  try {
    const panel = (completed: number) => (
      <I18nProvider>
        <ImportProgressPanel
          phase="restoring"
          headingRef={{ current: null }}
          progress={{
            step: "writing", stage: "sessions", completed, total: 100,
            elapsed_ms: 3600000 + completed * 1000, stage_ms: completed * 1000,
          }}
        />
      </I18nProvider>
    );
    const { rerender, unmount } = render(panel(50));
    const bar = screen.getByRole("progressbar", { name: "导入进度" });
    expect(screen.getByText("当前步骤还需约 00:50")).toBeVisible();
    act(() => vi.advanceTimersByTime(9000));
    expect(bar).toHaveAttribute("value", "50");
    expect(screen.getByText("已用时 01:00:59")).toBeVisible();
    expect(screen.getByText("等待下一次进度更新")).toBeVisible();
    expect(screen.queryByText(/还需约/)).toBeNull();
    rerender(panel(60));
    expect(bar).toHaveAttribute("value", "60");
    expect(screen.getByText("当前步骤还需约 00:40")).toBeVisible();
    unmount();
    expect(vi.getTimerCount()).toBe(0);
  } finally {
    vi.useRealTimers();
  }
});
