import { expect, test, type Page } from "@playwright/test";

interface MockItem {
  name: string;
  path: string;
  is_dir: boolean;
  size: number;
  mtime: number;
  root_id: string;
  root_path: string;
}

interface MockControl {
  searchCalls: number;
  page1Calls: number;
  statsCalls: number;
  scanStarts: number;
  resolveHeldSearch: (() => void) | null;
  resolveHeldLoadMore: (() => void) | null;
  resolveHeldPostMutationReset: (() => void) | null;
}

async function setupSearchApp(
  page: Page,
  config: {
    initialItems: MockItem[];
    partialFailPath?: string;
    holdSearchQuery?: string;
    holdLoadMorePage?: number;
    holdPostMutationReset?: boolean;
  },
) {
  await page.addInitScript((cfg) => {
    let items: MockItem[] = cfg.initialItems.map((x) => ({ ...x }));
    let heldSearchDone = false;
    let heldLoadMoreDone = false;
    let mutated = false;
    let heldPostMutationDone = false;

    const ctrl: MockControl = {
      searchCalls: 0,
      page1Calls: 0,
      statsCalls: 0,
      scanStarts: 0,
      resolveHeldSearch: null,
      resolveHeldLoadMore: null,
      resolveHeldPostMutationReset: null,
    };

    const removePath = (target: string) => {
      const targetItem = items.find((i) => i.path === target);
      const isDir = targetItem?.is_dir ?? false;
      const prefix = target.endsWith("/") ? target : `${target}/`;
      items = items.filter((i) => {
        if (i.path === target) return false;
        if (isDir && i.path.startsWith(prefix)) return false;
        return true;
      });
    };

    const statsSnapshot = () => {
      const dirs = items.filter((i) => i.is_dir).length;
      const files = items.length - dirs;
      return {
        total: items.length,
        files,
        dirs,
        roots: ["/mock"],
        indexed_at: 1700000000,
      };
    };

    Object.assign(window, {
      __reconcileCtrl: ctrl,
      __TAURI_INTERNALS__: {
        metadata: { currentWindow: { label: "main" } },
        transformCallback: () => 1,
        invoke: async (command: string, args?: any) => {
          if (command === "get_settings") {
            return {
              default_root: "/mock",
              excluded_patterns: [],
              indexed_roots: [{ id: "r1", path: "/mock", display_name: "mock", enabled: true }],
              case_sensitive: false,
              match_path: true,
              auto_load_cache: false,
              close_to_tray: false,
            };
          }
          if (command === "get_cache_info") return null;
          if (command === "get_index_scan_state") {
            const st = statsSnapshot();
            return {
              is_running: false,
              current_job_id: null,
              ...st,
              root_views: [
                {
                  id: "r1",
                  path: "/mock",
                  display_name: "mock",
                  enabled: true,
                  state: "ready",
                  item_count: st.total,
                  last_indexed: st.indexed_at,
                  error: null,
                },
              ],
            };
          }
          if (command === "get_disk_usage_scan_state") return { status: "idle" };
          if (command === "get_index_stats") {
            ctrl.statsCalls++;
            return statsSnapshot();
          }
          if (command === "get_index_roots") {
            const st = statsSnapshot();
            return [
              {
                id: "r1",
                path: "/mock",
                display_name: "mock",
                enabled: true,
                state: "ready",
                item_count: st.total,
                last_indexed: st.indexed_at,
                error: null,
              },
            ];
          }
          if (
            command === "scan_index" ||
            command === "scan_index_multi" ||
            command === "start_index_all" ||
            command === "rescan_index_root"
          ) {
            ctrl.scanStarts++;
            return "unexpected-scan";
          }
          if (command === "search") {
            ctrl.searchCalls++;
            const q = String(args?.query ?? "").toLowerCase();
            const pageNum = Number(args?.page ?? 0);
            if (pageNum === 1) ctrl.page1Calls++;
            const pageSize = Number(args?.pageSize ?? 250);
            const snapshot = items
              .filter(
                (i) =>
                  !q ||
                  i.name.toLowerCase().includes(q) ||
                  i.path.toLowerCase().includes(q),
              )
              .map((x) => ({ ...x }));
            const response = {
              items: snapshot.slice(pageNum * pageSize, (pageNum + 1) * pageSize),
              total: snapshot.length,
              page: pageNum,
              page_size: pageSize,
            };
            if (cfg.holdSearchQuery && q === cfg.holdSearchQuery && !heldSearchDone) {
              heldSearchDone = true;
              await new Promise<void>((resolve) => {
                ctrl.resolveHeldSearch = resolve;
              });
            }
            if (
              cfg.holdLoadMorePage !== undefined &&
              pageNum === cfg.holdLoadMorePage &&
              !heldLoadMoreDone
            ) {
              heldLoadMoreDone = true;
              await new Promise<void>((resolve) => {
                ctrl.resolveHeldLoadMore = resolve;
              });
            }
            if (
              cfg.holdPostMutationReset &&
              mutated &&
              pageNum === 0 &&
              !heldPostMutationDone
            ) {
              heldPostMutationDone = true;
              await new Promise<void>((resolve) => {
                ctrl.resolveHeldPostMutationReset = resolve;
              });
            }
            return response;
          }
          if (command === "move_to_trash" || command === "delete_permanently") {
            mutated = true;
            const paths: string[] = args?.paths ?? [];
            for (const p of paths) {
              if (cfg.partialFailPath && p === cfg.partialFailPath) {
                throw new Error(`Delete failed for '${p}': Permission denied`);
              }
              removePath(p);
            }
            return undefined;
          }
          return undefined;
        },
      },
    });
  }, config);

  await page.goto("/");
}

test("partial batch failure reconciles removed rows, totals, and selection without Force Rebuild", async ({
  page,
}) => {
  await setupSearchApp(page, {
    initialItems: [
      { name: "alpha.txt", path: "/mock/alpha.txt", is_dir: false, size: 10, mtime: 1, root_id: "r1", root_path: "/mock" },
      { name: "locked.txt", path: "/mock/locked.txt", is_dir: false, size: 20, mtime: 1, root_id: "r1", root_path: "/mock" },
      { name: "keep.txt", path: "/mock/keep.txt", is_dir: false, size: 30, mtime: 1, root_id: "r1", root_path: "/mock" },
    ],
    partialFailPath: "/mock/locked.txt",
  });

  await expect(page.locator(".rt tbody tr.row")).toHaveCount(3);
  await expect(page.locator(".status-bar")).toContainText("3 results");
  await expect(page.locator(".status-bar")).toContainText("3 indexed");

  // Select alpha.txt and locked.txt, then permanently delete both.
  await page.locator(".rt tbody tr.row").nth(0).locator("input.cb").check();
  await page.locator(".rt tbody tr.row").nth(1).locator("input.cb").check();
  await expect(page.locator(".selection-bar")).toContainText("2 selected");

  await page.keyboard.press("Shift+Delete");
  await expect(page.getByRole("dialog")).toContainText("Permanently delete 2 items?");
  await page.getByRole("dialog").getByRole("button", { name: "Delete Permanently" }).click();

  // Error dialog is still surfaced for locked.txt.
  await expect(page.getByRole("dialog")).toContainText("Permission denied");
  await page.getByRole("dialog").getByRole("button", { name: "OK" }).click();
  await expect(page.getByRole("dialog")).toHaveCount(0);

  // alpha.txt must already be gone; locked.txt and keep.txt remain; totals and selection reconciled.
  await expect(page.locator(".rt tbody tr.row")).toHaveCount(2);
  await expect(page.locator(".rt tbody")).not.toContainText("alpha.txt");
  await expect(page.locator(".rt tbody")).toContainText("locked.txt");
  await expect(page.locator(".rt tbody")).toContainText("keep.txt");
  await expect(page.locator(".status-bar")).toContainText("2 results");
  await expect(page.locator(".status-bar")).toContainText("2 indexed");
  await expect(page.locator(".status-bar")).toContainText("2 files / 0 folders");
  await expect(page.locator(".selection-bar")).toHaveCount(0);
  await expect(page.locator(".status-bar .path-hint")).toHaveCount(0);

  const scanStarts = await page.evaluate(() => (window as any).__reconcileCtrl.scanStarts);
  expect(scanStarts).toBe(0);
});

test("stale in-flight search response cannot resurrect a deleted row", async ({ page }) => {
  await setupSearchApp(page, {
    initialItems: [
      { name: "ghost.txt", path: "/mock/ghost.txt", is_dir: false, size: 10, mtime: 1, root_id: "r1", root_path: "/mock" },
      { name: "ghost-keep.txt", path: "/mock/ghost-keep.txt", is_dir: false, size: 15, mtime: 1, root_id: "r1", root_path: "/mock" },
    ],
    holdSearchQuery: "ghost",
  });

  await expect(page.locator(".rt tbody tr.row")).toHaveCount(2);

  // Trigger a slow search for "ghost" that captures both rows before deletion.
  await page.locator(".search-input").fill("ghost");
  await expect
    .poll(async () => page.evaluate(() => Boolean((window as any).__reconcileCtrl.resolveHeldSearch)))
    .toBe(true);

  // While the pre-delete search is still in flight, click and trash ghost.txt.
  await page.locator(".rt tbody tr.row").filter({ hasText: "ghost.txt" }).click();
  await page.keyboard.press("Delete");
  await page.getByRole("dialog").getByRole("button", { name: "Move to Trash" }).click();

  await expect(page.locator(".rt tbody tr.row")).toHaveCount(1);
  await expect(page.locator(".rt tbody")).not.toContainText("ghost.txt");
  await expect(page.locator(".rt tbody")).toContainText("ghost-keep.txt");
  await expect(page.locator(".status-bar")).toContainText("1 results");
  await expect(page.locator(".status-bar")).toContainText("1 indexed");

  // Now release the stale pre-delete search response; it MUST NOT resurrect ghost.txt.
  await page.evaluate(() => (window as any).__reconcileCtrl.resolveHeldSearch?.());
  await page.waitForTimeout(150);

  await expect(page.locator(".rt tbody tr.row")).toHaveCount(1);
  await expect(page.locator(".rt tbody")).not.toContainText("ghost.txt");
  await expect(page.locator(".rt tbody")).toContainText("ghost-keep.txt");
  await expect(page.locator(".status-bar")).toContainText("1 results");
});

test("stale in-flight pagination load-more response cannot resurrect deleted rows", async ({
  page,
}) => {
  const initialItems: MockItem[] = Array.from({ length: 260 }, (_, idx) => ({
    name: `item-${String(idx).padStart(3, "0")}.txt`,
    path: `/mock/item-${String(idx).padStart(3, "0")}.txt`,
    is_dir: false,
    size: 10,
    mtime: 1,
    root_id: "r1",
    root_path: "/mock",
  }));

  await setupSearchApp(page, {
    initialItems,
    holdLoadMorePage: 1,
  });

  await expect(page.locator(".status-bar")).toContainText("260 results");

  // Scroll to bottom to trigger load-more (page 1), which is held in flight.
  await page.locator(".rt-wrap").evaluate((el) => {
    el.scrollTop = el.scrollHeight;
    el.dispatchEvent(new Event("scroll"));
  });
  await expect
    .poll(async () => page.evaluate(() => Boolean((window as any).__reconcileCtrl.resolveHeldLoadMore)))
    .toBe(true);

  // Scroll back to top and delete item-000.txt while page-1 response is still pending.
  await page.locator(".rt-wrap").evaluate((el) => {
    el.scrollTop = 0;
    el.dispatchEvent(new Event("scroll"));
  });
  await page.locator(".rt tbody tr.row").filter({ hasText: "item-000.txt" }).click();
  await page.keyboard.press("Delete");
  await page.getByRole("dialog").getByRole("button", { name: "Move to Trash" }).click();

  await expect(page.locator(".status-bar")).toContainText("259 results");
  await expect(page.locator(".status-bar")).toContainText("259 indexed");

  // Release stale page-1 response (which had total: 260); it must be ignored.
  await page.evaluate(() => (window as any).__reconcileCtrl.resolveHeldLoadMore?.());
  await page.waitForTimeout(150);

  await expect(page.locator(".status-bar")).toContainText("259 results");
  await expect(page.locator(".rt tbody")).not.toContainText("item-000.txt");
});

test("deleting the last indexed file clears results, selection, active row, and totals", async ({
  page,
}) => {
  await setupSearchApp(page, {
    initialItems: [
      { name: "only.txt", path: "/mock/only.txt", is_dir: false, size: 42, mtime: 1, root_id: "r1", root_path: "/mock" },
    ],
  });

  await expect(page.locator(".rt tbody tr.row")).toHaveCount(1);
  await page.locator(".rt tbody tr.row").click();
  await expect(page.locator(".status-bar .path-hint")).toContainText("/mock/only.txt");

  await page.keyboard.press("Delete");
  await page.getByRole("dialog").getByRole("button", { name: "Move to Trash" }).click();

  await expect(page.locator(".rt tbody tr.row")).toHaveCount(0);
  await expect(page.locator(".status-bar")).toContainText("0 results");
  await expect(page.locator(".status-bar")).toContainText("0 indexed");
  await expect(page.locator(".status-bar")).toContainText("0 files / 0 folders");
  await expect(page.locator(".selection-bar")).toHaveCount(0);
  await expect(page.locator(".status-bar .path-hint")).toHaveCount(0);
});

test("load-more during in-flight post-mutation reset cannot supersede page 0 or retain deleted rows", async ({
  page,
}) => {
  const initialItems: MockItem[] = Array.from({ length: 260 }, (_, idx) => ({
    name: `item-${String(idx).padStart(3, "0")}.txt`,
    path: `/mock/item-${String(idx).padStart(3, "0")}.txt`,
    is_dir: false,
    size: 10,
    mtime: 1,
    root_id: "r1",
    root_path: "/mock",
  }));

  await setupSearchApp(page, {
    initialItems,
    holdPostMutationReset: true,
  });

  await expect(page.locator(".status-bar")).toContainText("260 results");
  await page.locator(".rt tbody tr.row").filter({ hasText: "item-000.txt" }).click();
  await page.keyboard.press("Delete");
  await page.getByRole("dialog").getByRole("button", { name: "Move to Trash" }).click();

  // Wait until post-mutation page-0 reset is in flight.
  await expect
    .poll(async () =>
      page.evaluate(() => Boolean((window as any).__reconcileCtrl.resolveHeldPostMutationReset)),
    )
    .toBe(true);

  // Trigger scroll to bottom while post-mutation page-0 reset is still pending.
  await page.locator(".rt-wrap").evaluate((el) => {
    el.scrollTop = el.scrollHeight;
    el.dispatchEvent(new Event("scroll"));
  });
  await page.waitForTimeout(100);

  // Pagination must NOT have launched page 1 while page-0 reset is outstanding.
  expect(await page.evaluate(() => (window as any).__reconcileCtrl.page1Calls)).toBe(0);

  // Release the post-mutation page-0 response.
  await page.evaluate(() => (window as any).__reconcileCtrl.resolveHeldPostMutationReset?.());
  await expect(page.locator(".status-bar")).toContainText("259 results");
  await expect(page.locator(".status-bar")).toContainText("259 indexed");

  // Scroll to top: item-000.txt must be gone and item-001.txt is first.
  await page.locator(".rt-wrap").evaluate((el) => {
    el.scrollTop = 0;
    el.dispatchEvent(new Event("scroll"));
  });
  await expect(page.locator(".rt tbody")).not.toContainText("item-000.txt");
  await expect(page.locator(".rt tbody")).toContainText("item-001.txt");

  // Now scroll to bottom after page 0 settled: contiguous page 1 loads item-250..item-259.
  await page.locator(".rt-wrap").evaluate((el) => {
    el.scrollTop = el.scrollHeight;
    el.dispatchEvent(new Event("scroll"));
  });
  await expect
    .poll(async () => page.evaluate(() => (window as any).__reconcileCtrl.page1Calls))
    .toBe(1);
  await page.locator(".rt-wrap").evaluate((el) => {
    el.scrollTop = el.scrollHeight;
    el.dispatchEvent(new Event("scroll"));
  });
  await expect(page.locator(".rt tbody")).toContainText("item-259.txt");
});
