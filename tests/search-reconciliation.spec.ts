import { expect, test, type Page } from "@playwright/test";

test.use({ locale: "en-US" });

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
  pagedSearchRequests: number[];
  page1Calls: number;
  statsCalls: number;
  rootsCalls: number;
  scanStarts: number;
  resolveHeldSearch: (() => void) | null;
  resolveHeldLoadMore: (() => void) | null;
  resolveHeldPostMutationReset: (() => void) | null;
  resolveHeldStats: (() => void) | null;
}

async function setupSearchApp(
  page: Page,
  config: {
    initialItems: MockItem[];
    pagedSearchTotal?: number;
    partialFailPath?: string;
    holdSearchQuery?: string;
    holdLoadMorePage?: number;
    holdPostMutationReset?: boolean;
    holdFirstStats?: boolean;
    diskRootInfo?: {
      path: string;
      name: string;
      children: Array<{ name: string; path: string; is_dir: boolean; size: number }>;
    };
  },
) {
  await page.addInitScript((cfg) => {
    let items: MockItem[] = cfg.initialItems.map((x) => ({ ...x }));
    let renameHistory: Array<{ original: string; renamed: string }> | null = null;
    let heldSearchDone = false;
    let heldLoadMoreDone = false;
    let mutated = false;
    let heldPostMutationDone = false;
    let heldStatsDone = false;

    const ctrl: MockControl = {
      searchCalls: 0,
      pagedSearchRequests: [],
      page1Calls: 0,
      statsCalls: 0,
      rootsCalls: 0,
      scanStarts: 0,
      resolveHeldSearch: null,
      resolveHeldLoadMore: null,
      resolveHeldPostMutationReset: null,
      resolveHeldStats: null,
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
      const total = cfg.pagedSearchTotal ?? items.length;
      const files = total - dirs;
      return {
        total,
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
          if (command === "get_disk_usage_scan_state") {
            if (cfg.diskRootInfo) {
              return {
                scan_id: "du-1",
                root_path: cfg.diskRootInfo.path,
                status: "completed",
                phase: "done",
                engine: "mock",
                current_path: cfg.diskRootInfo.path,
                elapsed_ms: 1,
                files_scanned: items.filter((i) => !i.is_dir).length,
                dirs_scanned: items.filter((i) => i.is_dir).length,
                bytes_scanned: items.reduce((n, i) => n + i.size, 0),
                errors_count: 0,
                skipped_count: 0,
                message: "Scan complete",
                final_summary: {
                  job_id: "du-1",
                  root: cfg.diskRootInfo.path,
                  total_size: items.reduce((n, i) => n + i.size, 0),
                  total_files: items.filter((i) => !i.is_dir).length,
                  total_dirs: items.filter((i) => i.is_dir).length,
                  errors: 0,
                  skipped: 0,
                  elapsed_ms: 1,
                  engine: "mock",
                },
              };
            }
            return { status: "idle" };
          }
          if (command === "get_disk_usage" || command === "rescan_disk_dir") {
            const reqPath = String(args?.path ?? cfg.diskRootInfo?.path ?? "/mock");
            const prefix = reqPath.endsWith("/") ? reqPath : `${reqPath}/`;
            const directChildren = items
              .filter((i) => i.path.startsWith(prefix) && !i.path.slice(prefix.length).includes("/"))
              .map((i) => ({
                name: i.name,
                path: i.path,
                size: i.size,
                file_count: i.is_dir ? 0 : 1,
                dir_count: i.is_dir ? 1 : 0,
                child_count: 0,
                item_count: 1,
                mtime: i.mtime,
                percentage: 50,
                is_dir: i.is_dir,
              }));
            return {
              path: reqPath,
              name: reqPath.split("/").pop() || reqPath,
              total_size: directChildren.reduce((n, c) => n + c.size, 0),
              total_file_count: directChildren.filter((c) => !c.is_dir).length,
              own_size: 0,
              own_file_count: 0,
              children: directChildren,
              extensions: [],
              largest_files: [],
            };
          }
          if (command === "get_index_stats") {
            ctrl.statsCalls++;
            const snap = statsSnapshot();
            if (cfg.holdFirstStats && !heldStatsDone) {
              heldStatsDone = true;
              await new Promise<void>((resolve) => {
                ctrl.resolveHeldStats = resolve;
              });
            }
            return snap;
          }
          if (command === "get_index_roots") {
            ctrl.rootsCalls++;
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
            if (cfg.pagedSearchTotal !== undefined && q === "item-") {
              ctrl.pagedSearchRequests.push(pageNum);
              const cap = 50_000;
              const page = Math.min(pageNum, Math.floor((cap - 1) / pageSize));
              const start = page * pageSize;
              const end = Math.min(start + pageSize, cfg.pagedSearchTotal, cap);
              return {
                items: Array.from({ length: end - start }, (_, i) => {
                  const name = `item-${start + i}.txt`;
                  return {
                    name, path: `/mock/${name}`, is_dir: false, size: 10, mtime: 1,
                    root_id: "r1", root_path: "/mock",
                  };
                }),
                total: cfg.pagedSearchTotal,
                page,
                page_size: pageSize,
              };
            }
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
          if (command === "preview_rename") {
            const paths: string[] = args?.paths ?? [];
            const rules: any[] = args?.rules ?? [];
            return paths.map((p) => {
              const slash = p.lastIndexOf("/");
              const dir = slash >= 0 ? p.slice(0, slash) : "";
              const orig = slash >= 0 ? p.slice(slash + 1) : p;
              let next = orig;
              for (const r of rules) {
                if (r.type === "prefix") next = `${r.text}${next}`;
              }
              const newPath = dir ? `${dir}/${next}` : next;
              return {
                original_path: p,
                original_name: orig,
                new_name: next,
                new_path: newPath,
                status: next === orig ? "unchanged" : "ok",
                message: null,
              };
            });
          }
          if (command === "apply_rename") {
            mutated = true;
            const paths: string[] = args?.paths ?? [];
            const rules: any[] = args?.rules ?? [];
            const records: Array<{ original: string; renamed: string }> = [];
            for (const p of paths) {
              const idx = items.findIndex((i) => i.path === p);
              if (idx < 0) continue;
              const slash = p.lastIndexOf("/");
              const dir = slash >= 0 ? p.slice(0, slash) : "";
              let next = items[idx].name;
              for (const r of rules) {
                if (r.type === "prefix") next = `${r.text}${next}`;
              }
              const newPath = dir ? `${dir}/${next}` : next;
              records.push({ original: p, renamed: newPath });
              items[idx] = { ...items[idx], name: next, path: newPath };
            }
            renameHistory = records;
            return records.length;
          }
          if (command === "undo_rename") {
            mutated = true;
            const recs = renameHistory ?? [];
            renameHistory = null;
            for (const rec of [...recs].reverse()) {
              const idx = items.findIndex((i) => i.path === rec.renamed);
              if (idx < 0) continue;
              const name = rec.original.slice(rec.original.lastIndexOf("/") + 1);
              items[idx] = { ...items[idx], name, path: rec.original };
            }
            return recs.length;
          }
          if (command === "rename_path") {
            mutated = true;
            const from = String(args?.from ?? "");
            const to = String(args?.to ?? "");
            const idx = items.findIndex((i) => i.path === from);
            if (idx >= 0) {
              const name = to.slice(to.lastIndexOf("/") + 1);
              items[idx] = { ...items[idx], name, path: to };
            }
            return undefined;
          }
          if (command === "copy_paths") {
            mutated = true;
            const srcs: string[] = args?.srcs ?? [];
            const destDir = String(args?.destDir ?? "");
            for (const s of srcs) {
              if (cfg.partialFailPath && s === cfg.partialFailPath) {
                throw new Error(`Copy failed for '${s}': Permission denied`);
              }
              const orig = items.find((i) => i.path === s);
              if (!orig) continue;
              let destName = orig.name;
              let destPath = `${destDir}/${destName}`;
              if (items.some((i) => i.path === destPath)) {
                const dot = destName.lastIndexOf(".");
                destName =
                  dot > 0
                    ? `${destName.slice(0, dot)} (copy)${destName.slice(dot)}`
                    : `${destName} (copy)`;
                destPath = `${destDir}/${destName}`;
              }
              items.push({ ...orig, name: destName, path: destPath });
            }
            return undefined;
          }
          if (command === "move_paths") {
            mutated = true;
            const srcs: string[] = args?.srcs ?? [];
            const destDir = String(args?.destDir ?? "");
            for (const s of srcs) {
              if (cfg.partialFailPath && s === cfg.partialFailPath) {
                throw new Error(`Move failed for '${s}': Permission denied`);
              }
              const idx = items.findIndex((i) => i.path === s);
              if (idx >= 0) {
                const destPath = `${destDir}/${items[idx].name}`;
                items[idx] = { ...items[idx], path: destPath };
              }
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

test("bulk rename and undo reconcile Search results and totals across tabs without Force Rebuild", async ({
  page,
}) => {
  await setupSearchApp(page, {
    initialItems: [
      { name: "alpha.txt", path: "/mock/alpha.txt", is_dir: false, size: 10, mtime: 1, root_id: "r1", root_path: "/mock" },
      { name: "beta.txt", path: "/mock/beta.txt", is_dir: false, size: 20, mtime: 1, root_id: "r1", root_path: "/mock" },
    ],
  });

  await expect(page.locator(".rt tbody tr.row")).toHaveCount(2);

  // Select both rows and send to Rename tab.
  await page.locator(".rt tbody tr.row").nth(0).locator("input.cb").check();
  await page.locator(".rt tbody tr.row").nth(1).locator("input.cb").check();
  await page.getByRole("button", { name: "Send to Rename" }).click();

  // Apply a prefix rule in Rename tab.
  await page.locator('input[placeholder="Prefix"]').fill("new_");
  const applyBtn = page.getByRole("button", { name: "Apply 2" });
  await expect(applyBtn).toBeEnabled();
  const statsBeforeApply = await page.evaluate(() => (window as any).__reconcileCtrl.statsCalls);
  await applyBtn.click();
  await expect(page.locator(".status-msg")).toContainText("Renamed 2 files.");
  await expect
    .poll(async () => page.evaluate(() => (window as any).__reconcileCtrl.statsCalls))
    .toBeGreaterThan(statsBeforeApply);

  // Switch back to Search tab: new names must appear immediately, old names gone.
  await page.locator("nav.tabs button.tab").filter({ hasText: "Search" }).click();
  await expect(page.locator(".rt tbody tr.row")).toHaveCount(2);
  await expect(page.locator(".rt tbody")).toContainText("new_alpha.txt");
  await expect(page.locator(".rt tbody")).toContainText("new_beta.txt");
  await expect(page.locator(".rt tbody")).not.toContainText("/mock/alpha.txt");
  await expect(page.locator(".status-bar")).toContainText("2 results");
  await expect(page.locator(".status-bar")).toContainText("2 indexed");

  // Also test Undo directly after Apply in Rename tab, then verify Search reflects restored names.
  await page.locator(".rt tbody tr.row").nth(0).locator("input.cb").check();
  await page.getByRole("button", { name: "Send to Rename" }).click();
  await page.locator('input[placeholder="Prefix"]').fill("tmp_");
  await expect(page.getByRole("button", { name: "Apply 1" })).toBeEnabled();
  await page.getByRole("button", { name: "Apply 1" }).click();
  await expect(page.locator(".status-msg")).toContainText("Renamed 1 file.");
  const statsBeforeUndo = await page.evaluate(() => (window as any).__reconcileCtrl.statsCalls);
  await page.getByRole("button", { name: "Undo last rename" }).click();
  await expect(page.locator(".status-msg")).toContainText("Undid 1 rename.");
  await expect
    .poll(async () => page.evaluate(() => (window as any).__reconcileCtrl.statsCalls))
    .toBeGreaterThan(statsBeforeUndo);

  await page.locator("nav.tabs button.tab").filter({ hasText: "Search" }).click();
  await expect(page.locator(".rt tbody")).toContainText("new_alpha.txt");
  await expect(page.locator(".rt tbody")).not.toContainText("tmp_new_alpha.txt");
  expect(await page.evaluate(() => (window as any).__reconcileCtrl.scanStarts)).toBe(0);
});

test("Disk Usage copy collision, partial move failure, and rename refresh stats and Search", async ({
  page,
}) => {
  await setupSearchApp(page, {
    initialItems: [
      { name: "doc.txt", path: "/mock/doc.txt", is_dir: false, size: 12, mtime: 1, root_id: "r1", root_path: "/mock" },
      { name: "locked.txt", path: "/mock/locked.txt", is_dir: false, size: 15, mtime: 1, root_id: "r1", root_path: "/mock" },
      { name: "sub", path: "/mock/sub", is_dir: true, size: 0, mtime: 1, root_id: "r1", root_path: "/mock" },
    ],
    partialFailPath: "/mock/locked.txt",
    diskRootInfo: {
      path: "/mock",
      name: "mock",
      children: [],
    },
  });

  await expect(page.locator(".rt tbody tr.row")).toHaveCount(3);
  await page.locator("nav.tabs button.tab").filter({ hasText: "Disk Usage" }).click();
  await expect(page.locator("table.du tbody tr.row")).toHaveCount(3);

  // 1. Copy doc.txt and paste into /mock -> collision creates doc (copy).txt, stats refresh!
  const statsBeforeCopy = await page.evaluate(() => (window as any).__reconcileCtrl.statsCalls);
  await page.locator("table.du tbody tr.row").filter({ hasText: "doc.txt" }).click({ button: "right" });
  await page.locator(".ctx-menu button").filter({ hasText: /^Copy$/ }).click();
  await page.locator("table.du tbody tr.row").filter({ hasText: "doc.txt" }).click({ button: "right" });
  await page.locator(".ctx-menu button").filter({ hasText: /^Paste$/ }).click();
  await expect
    .poll(async () => page.evaluate(() => (window as any).__reconcileCtrl.statsCalls))
    .toBeGreaterThan(statsBeforeCopy);

  // 2. Rename doc.txt -> renamed.txt in Disk Usage.
  const statsBeforeRename = await page.evaluate(() => (window as any).__reconcileCtrl.statsCalls);
  await page.locator("table.du tbody tr.row .name-text", { hasText: /^doc\.txt$/ }).click({ button: "right" });
  await page.locator(".ctx-menu button").filter({ hasText: "Rename…" }).click();
  await page.locator(".rename-dialog input.rd-input").fill("renamed.txt");
  await page.locator(".rename-dialog button").filter({ hasText: /^Rename$/ }).click();
  await expect
    .poll(async () => page.evaluate(() => (window as any).__reconcileCtrl.statsCalls))
    .toBeGreaterThan(statsBeforeRename);

  // 3. Cut renamed.txt + locked.txt and paste into sub -> partial move error dialog still shown,
  // stats STILL refreshed!
  const statsBeforeMove = await page.evaluate(() => (window as any).__reconcileCtrl.statsCalls);
  await page.locator("table.du tbody tr.row").filter({ hasText: "renamed.txt" }).locator("input.cb").check();
  await page.locator("table.du tbody tr.row").filter({ hasText: "locked.txt" }).locator("input.cb").check();
  await page.locator("table.du tbody tr.row .name-text", { hasText: /^renamed\.txt$/ }).click({ button: "right" });
  await page.locator(".ctx-menu button").filter({ hasText: "Cut 2 items" }).click();
  await page.locator("table.du tbody tr.row .name-text", { hasText: /^sub$/ }).click({ button: "right" });
  await page.locator(".ctx-menu button").filter({ hasText: /^Paste$/ }).click();

  await expect(page.getByRole("dialog")).toContainText("Permission denied");
  await page.getByRole("dialog").getByRole("button", { name: "OK" }).click();
  await expect
    .poll(async () => page.evaluate(() => (window as any).__reconcileCtrl.statsCalls))
    .toBeGreaterThan(statsBeforeMove);

  // Switch back to Search: doc (copy).txt, /mock/sub/renamed.txt, /mock/locked.txt, /mock/sub (4 items)!
  await page.locator("nav.tabs button.tab").filter({ hasText: "Search" }).click();
  await expect(page.locator(".status-bar")).toContainText("4 results");
  await expect(page.locator(".status-bar")).toContainText("4 indexed");
  await expect(page.locator(".rt tbody")).toContainText("doc (copy).txt");
  await expect(page.locator(".rt tbody")).toContainText("/mock/sub/renamed.txt");
  await expect(page.locator(".rt tbody")).toContainText("locked.txt");
  expect(await page.evaluate(() => (window as any).__reconcileCtrl.scanStarts)).toBe(0);
});

test("stale out-of-order get_index_stats response cannot regress post-mutation totals", async ({
  page,
}) => {
  await setupSearchApp(page, {
    initialItems: [
      { name: "first.txt", path: "/mock/first.txt", is_dir: false, size: 10, mtime: 1, root_id: "r1", root_path: "/mock" },
      { name: "second.txt", path: "/mock/second.txt", is_dir: false, size: 20, mtime: 1, root_id: "r1", root_path: "/mock" },
    ],
    holdFirstStats: true,
  });

  await expect(page.locator(".rt tbody tr.row")).toHaveCount(2);
  await expect(page.locator(".status-bar")).toContainText("2 indexed");

  // Trigger a slow get_index_stats (capturing total=2) while we mutate immediately after.
  // Clicking Locations triggers refreshIndexStats via delete below; first wait for boot stats hold.
  await expect
    .poll(async () => page.evaluate(() => Boolean((window as any).__reconcileCtrl.resolveHeldStats)))
    .toBe(true);

  // Delete first.txt: post-mutation refreshIndexStats resolves immediately with total=1.
  await page.locator(".rt tbody tr.row").filter({ hasText: "first.txt" }).click();
  await page.keyboard.press("Delete");
  await page.getByRole("dialog").getByRole("button", { name: "Move to Trash" }).click();

  await expect(page.locator(".status-bar")).toContainText("1 results");
  await expect(page.locator(".status-bar")).toContainText("1 indexed");

  // Now release the earlier held get_index_stats response (total=2); status bar MUST stay at 1 indexed!
  await page.evaluate(() => (window as any).__reconcileCtrl.resolveHeldStats?.());
  await page.waitForTimeout(150);

  await expect(page.locator(".status-bar")).toContainText("1 results");
  await expect(page.locator(".status-bar")).toContainText("1 indexed");
});

for (const total of [260, 120_000]) {
  test(`search pagination stops at the retrievable total for ${total} matches`, async ({ page }) => {
    test.setTimeout(60_000);
    await setupSearchApp(page, { initialItems: [], pagedSearchTotal: total });
    const notice = page.getByTestId("search-limit-notice");
    await expect(notice).toHaveAttribute("role", "status");
    await expect(notice).toBeEmpty();

    // Keep the virtualized window small during the full pagination run.
    await page.addStyleTag({ content: ".rt-wrap { max-height: 144px; }" });
    await page.locator(".search-input").fill("item-");
    await expect(page.locator(".status-bar")).toContainText(`${total.toLocaleString("en-US")} results`);

    if (total > 50_000) {
      await expect(notice).toBeVisible();
      await expect(notice).toHaveText(
        "Showing the first 50,000 of 120,000 matches. Narrow your search (more specific text or a filter) to see the rest.",
      );
    } else {
      await expect(notice).toBeEmpty();
      await expect(notice).toBeHidden();
    }

    const table = page.locator(".rt-wrap");
    const expectedRows = Math.min(total, 50_000);
    const expectedPages = Math.ceil(expectedRows / 250);
    await table.evaluate(async (el, maxScrolls) => {
      const ctrl: MockControl = (window as any).__reconcileCtrl;
      let idleScrolls = 0;
      for (let i = 0; i < maxScrolls && idleScrolls < 3; i++) {
        const before = ctrl.searchCalls;
        el.scrollTop = el.scrollHeight;
        el.dispatchEvent(new Event("scroll"));
        await new Promise<void>((resolve) => requestIdleCallback(() => resolve(), { timeout: 100 }));
        idleScrolls = ctrl.searchCalls === before ? idleScrolls + 1 : 0;
      }
    }, expectedPages + 3);

    const lastRow = table.locator("tbody tr.row").last();
    await expect(lastRow.locator("td.path")).toHaveText(`/mock/item-${expectedRows - 1}.txt`);

    // The partial-selection tooltip counts rows, and Select All counts unique paths.
    const header = table.locator("thead th.check");
    await lastRow.locator("input.cb").check();
    await expect(header).toHaveAttribute("title", `1 of ${expectedRows} selected`);
    await header.locator("input.cb").check();
    await expect(page.locator(".sel-count")).toHaveText(`${expectedRows} selected`);

    const requests = await page.evaluate(() => (window as any).__reconcileCtrl.pagedSearchRequests);
    expect(requests).toEqual(Array.from({ length: expectedPages }, (_, i) => i));
  });
}
