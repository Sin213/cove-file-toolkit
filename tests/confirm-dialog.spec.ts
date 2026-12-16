import { expect, test, type Page } from "@playwright/test";

type Calls = { trash: number; permanent: number; open: number; search: number; sampleSearch: number };

async function openSearch(page: Page, failTrash = false) {
  await page.addInitScript((shouldFailTrash) => {
    const calls: Calls = { trash: 0, permanent: 0, open: 0, search: 0, sampleSearch: 0 };
    Object.assign(window, {
      __confirmCalls: calls,
      __TAURI_INTERNALS__: {
        metadata: { currentWindow: { label: "main" } },
        transformCallback: () => 1,
        invoke: async (command: string, args?: { query?: string }) => {
          if (command === "get_index_scan_state") {
            return { is_running: false, total: 1, files: 1, dirs: 0, roots: [], root_views: [], indexed_at: 1 };
          }
          if (command === "get_disk_usage_scan_state") return { status: "idle" };
          if (command === "get_index_stats") {
            return { total: 1, files: 1, dirs: 0, roots: [], indexed_at: 1 };
          }
          if (command === "get_index_roots") return [];
          if (command === "search") {
            calls.search++;
            if (args?.query === "sample") calls.sampleSearch++;
            return {
              items: [{ name: "sample.txt", path: "/mock/sample.txt", is_dir: false, size: 7, mtime: 1, root_id: "mock", root_path: "/mock" }],
              total: 1, page: 0, page_size: 250,
            };
          }
          if (command === "move_to_trash") {
            calls.trash++;
            if (shouldFailTrash) throw new Error("mock trash failure");
            return undefined;
          }
          if (command === "delete_permanently") {
            calls.permanent++;
            return undefined;
          }
          if (command === "open_path") {
            calls.open++;
            return undefined;
          }
          return undefined;
        },
      },
    });
  }, failTrash);
  await page.goto("/");
  await page.locator(".search-input").fill("sample");
  await expect(page.locator(".rt tbody tr.row")).toHaveCount(1);
}

async function calls(page: Page): Promise<Calls> {
  return page.evaluate(() => (window as any).__confirmCalls as Calls);
}

async function openTrash(page: Page, active = true) {
  if (active) await page.locator(".rt tbody tr.row").click();
  else await page.locator(".rt tbody tr.row input.cb").check();
  await page.keyboard.press("Delete");
  await expect(page.getByRole("dialog")).toContainText("Move 1 item to system trash?");
}

test("CANCEL+ENTER keeps the trash action cancelled", async ({ page }) => {
  await openSearch(page);
  await openTrash(page);
  await page.getByRole("dialog").getByRole("button", { name: "Cancel" }).focus();
  await page.keyboard.press("Enter");
  await expect(page.getByRole("dialog")).toHaveCount(0);
  expect((await calls(page)).trash).toBe(0);
});

test("SEARCH BACKGROUND LEAKAGE blocks Enter activation", async ({ page }) => {
  await openSearch(page);
  await openTrash(page);
  await page.keyboard.press("Enter");
  expect((await calls(page)).open).toBe(0);
});

test("SEARCH BACKGROUND LEAKAGE blocks Shift+Delete replacing the dialog", async ({ page }) => {
  await openSearch(page);
  await openTrash(page);
  await page.keyboard.press("Shift+Delete");
  await expect(page.getByRole("dialog")).toBeVisible();
  await expect(page.getByRole("dialog")).toContainText("Move 1 item to system trash?");
  expect((await calls(page)).trash).toBe(0);
  expect((await calls(page)).permanent).toBe(0);
});

test("tab round trips leave no stale Search Enter handlers behind the dialog", async ({ page }) => {
  await openSearch(page);
  await expect.poll(async () => (await calls(page)).sampleSearch).toBeGreaterThan(0);
  for (let trip = 0; trip < 2; trip++) {
    await page.locator(".rt tbody tr.row").click();
    await page.getByRole("button", { name: "Clear selection" }).click();
    await page.locator(".tabs .tab").filter({ hasText: "Disk Usage" }).click();
    await expect(page.locator(".search-input")).toHaveCount(0);
    await page.locator(".tabs .tab").filter({ hasText: "Search" }).click();
    const priorSampleSearches = (await calls(page)).sampleSearch;
    await page.locator(".search-input").fill("sample");
    await expect(page.locator(".rt tbody tr.row")).toHaveCount(1);
    await expect.poll(async () => (await calls(page)).sampleSearch).toBeGreaterThan(priorSampleSearches);
  }

  await openTrash(page);
  await page.getByRole("dialog").getByRole("button", { name: "Cancel" }).focus();
  await page.keyboard.press("Enter");
  await expect(page.getByRole("dialog")).toHaveCount(0);
  expect((await calls(page)).open).toBe(0);
  expect((await calls(page)).trash).toBe(0);
});

test("FOCUS CONFINEMENT wraps Tab and Shift+Tab inside dialog", async ({ page }) => {
  await openSearch(page);
  await openTrash(page);
  const buttons = page.getByRole("dialog").getByRole("button");
  await expect(buttons.nth(0)).toBeFocused();
  for (const expected of [1, 0, 1, 0]) {
    await page.keyboard.press("Tab");
    await expect(buttons.nth(expected)).toBeFocused();
  }
  for (const expected of [1, 0, 1, 0]) {
    await page.keyboard.press("Shift+Tab");
    await expect(buttons.nth(expected)).toBeFocused();
  }
});

test("WebKitGTK Tab key shapes stay confined through repeated cycles", async ({ page }) => {
  await openSearch(page);
  await openTrash(page);
  const buttons = page.getByRole("dialog").getByRole("button");

  for (const { key, shiftKey } of [
    { key: "Unidentified", shiftKey: true },
    { key: "Tab", shiftKey: false },
  ]) {
    await buttons.nth(0).focus();
    await expect(buttons.nth(0)).toBeFocused();
    for (const expected of [1, 0, 1, 0]) {
      const result = await page.evaluate(({ key, shiftKey }) => {
        const event = new KeyboardEvent("keydown", {
          key, code: "Tab", shiftKey, bubbles: true, cancelable: true,
        });
        document.activeElement!.dispatchEvent(event);
        return {
          defaultPrevented: event.defaultPrevented,
          focusedIndex: Array.from(document.querySelectorAll(".dialog .d-actions button"))
            .findIndex((button) => button === document.activeElement),
        };
      }, { key, shiftKey });
      expect(result).toEqual({ defaultPrevented: true, focusedIndex: expected });
    }
  }
});

test("FOCUS RETURN restores the previously focused control", async ({ page }) => {
  await openSearch(page);
  await page.locator(".rt tbody tr.row input.cb").check();
  const prior = page.getByRole("button", { name: "Clear selection" });
  await prior.focus();
  await page.keyboard.press("Delete");
  await expect(page.getByRole("dialog")).toBeVisible();
  await page.getByRole("dialog").getByRole("button", { name: "Cancel" }).click();
  await expect(page.getByRole("dialog")).toHaveCount(0);
  await expect(prior).toBeFocused();
  expect((await calls(page)).trash).toBe(0);
});

test("Escape cancels the danger dialog", async ({ page }) => {
  await openSearch(page);
  await openTrash(page);
  await page.keyboard.press("Escape");
  await expect(page.getByRole("dialog")).toHaveCount(0);
  expect((await calls(page)).trash).toBe(0);
});

test("backdrop click cancels without invoking trash", async ({ page }) => {
  await openSearch(page);
  await openTrash(page);
  await page.locator(".overlay").click({ position: { x: 2, y: 2 } });
  await expect(page.getByRole("dialog")).toHaveCount(0);
  expect((await calls(page)).trash).toBe(0);
});

test("dialog content click does not dismiss", async ({ page }) => {
  await openSearch(page);
  await openTrash(page);
  await page.getByRole("dialog").locator(".d-message").click();
  await expect(page.getByRole("dialog")).toBeVisible();
  expect((await calls(page)).trash).toBe(0);
});

test("initial focus lands on Cancel for danger", async ({ page }) => {
  await openSearch(page);
  await openTrash(page);
  await expect(page.getByRole("dialog").getByRole("button", { name: "Cancel" })).toBeFocused();
});

test("initial focus lands on OK for non-danger errors", async ({ page }) => {
  await openSearch(page, true);
  await openTrash(page);
  await page.getByRole("dialog").getByRole("button", { name: "Move to Trash" }).click();
  await expect(page.getByRole("dialog")).toContainText("Error");
  await expect(page.getByRole("dialog").getByRole("button", { name: "OK" })).toBeFocused();
});
