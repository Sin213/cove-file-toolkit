import { expect, test, type Locator, type Page } from "@playwright/test";

test.use({ locale: "en-US" });

type MockWindow = Window & {
  __releaseSearchPage?: () => void;
  __searchRequests: Array<{ query: string; page: number }>;
};

async function openSearch(page: Page, pagedSearchTotal: number, holdSecondPage = false) {
  await page.addInitScript(({ pagedSearchTotal, holdSecondPage }) => {
    const root = { id: "r1", path: "/mock", display_name: "mock", enabled: true };
    const stats = {
      total: pagedSearchTotal,
      files: pagedSearchTotal,
      dirs: 0,
      roots: [root.path],
      indexed_at: 1700000000,
    };
    const rootViews = [{
      ...root,
      state: "ready",
      item_count: stats.total,
      last_indexed: stats.indexed_at,
      error: null,
    }];
    const totals: Record<string, number> = {
      "item-": pagedSearchTotal,
      "item-1": 1_000,
      "item-00": 100,
      pair: 2,
    };
    const searchRequests: MockWindow["__searchRequests"] = [];

    Object.assign(window, {
      __searchRequests: searchRequests,
      __TAURI_INTERNALS__: {
        metadata: { currentWindow: { label: "main" } },
        transformCallback: () => 1,
        invoke: async (
          command: string,
          args?: { query?: string; page?: number; pageSize?: number },
        ) => {
          switch (command) {
            case "get_settings":
              return {
                default_root: root.path,
                excluded_patterns: [],
                indexed_roots: [root],
                case_sensitive: false,
                match_path: true,
                auto_load_cache: false,
                close_to_tray: false,
              };
            case "get_cache_info":
              return null;
            case "get_index_stats":
              return stats;
            case "get_index_roots":
              return rootViews;
            case "get_index_scan_state":
              return { ...stats, is_running: false, current_job_id: null, root_views: rootViews };
            case "get_disk_usage_scan_state":
              return { status: "idle" };
            case "search": {
              const { query = "", page = 0, pageSize = 250 } = args ?? {};
              const total = totals[query] ?? 0;
              searchRequests.push({ query, page });
              if (holdSecondPage && page === 1) {
                await new Promise<void>((resolve) => {
                  (window as MockWindow).__releaseSearchPage = resolve;
                });
              }
              const start = page * pageSize;
              const end = Math.min(start + pageSize, total);
              const matchOffset = query === "item-1" ? 1_000 : 0;
              const items = Array.from({ length: end - start }, (_, i) => {
                const index = matchOffset + start + i;
                const number = String(index).padStart(4, "0");
                const name = `item-${number}${index < 2 ? "-pair" : ""}.txt`;
                return {
                  name, path: `/mock/${name}`, is_dir: false, size: 10, mtime: 1,
                  root_id: root.id, root_path: root.path,
                };
              });
              return { items, total, page, page_size: pageSize };
            }
            default:
              return undefined;
          }
        },
      },
    });
  }, { pagedSearchTotal, holdSecondPage });

  await page.goto("/");
  // Keep the virtualized window small while loading the deep result set.
  await page.addStyleTag({ content: ".rt-wrap { max-height: 144px; }" });
  const query = page.locator(".search-input");
  const status = page.locator(".status-bar");
  const table = page.locator(".rt-wrap");
  await query.fill("item-");
  await expect(status).toContainText(`${pagedSearchTotal.toLocaleString("en-US")} results`);
  return { query, status, table };
}

async function scrollTable(table: Locator, position: number | "bottom") {
  await table.evaluate(async (el, top) => {
    el.scrollTop = top === "bottom" ? el.scrollHeight : top;
    // Let the scroll handler and the resulting virtual window render.
    await new Promise<void>((resolve) => {
      requestAnimationFrame(() => requestAnimationFrame(() => resolve()));
    });
  }, position);
}

function readViewport(table: Locator) {
  return table.evaluate(async (el) => {
    await new Promise<number>((resolve) => requestAnimationFrame(resolve));
    const bounds = el.getBoundingClientRect();
    const top = el.querySelector("thead")!.getBoundingClientRect().bottom;
    const bottom = bounds.top + el.clientHeight;
    const rows = Array.from(el.querySelectorAll("tbody tr.row"), (row) => ({
      path: row.querySelector("td.path")!.textContent,
      bounds: row.getBoundingClientRect(),
    }));
    return {
      scrollTop: el.scrollTop,
      maxScrollTop: el.scrollHeight - el.clientHeight,
      rowCount: rows.length,
      firstVisiblePath: rows.find((row) => row.bounds.bottom > top && row.bounds.top < bottom)?.path,
      fullyVisiblePaths: rows
        .filter((row) => row.bounds.top >= top - 1 && row.bounds.bottom <= bottom + 1)
        .map((row) => row.path),
    };
  });
}

async function openDeepSearch(page: Page) {
  const total = 6_000;
  const search = await openSearch(page, total);
  const { table } = search;
  for (let start = 250; start < total; start += 250) {
    await scrollTable(table, "bottom");
    const name = `item-${String(start).padStart(4, "0")}.txt`;
    await expect(table.getByText(`/mock/${name}`, { exact: true })).toBeAttached();
  }
  expect((await readViewport(table)).scrollTop).toBeGreaterThan(100_000);
  return search;
}

test("narrowing a deeply scrolled search immediately shows both matches", async ({ page }) => {
  const { query, table } = await openDeepSearch(page);
  await query.fill("pair");
  await expect.poll(() => readViewport(table), { timeout: 1500 }).toMatchObject({
    scrollTop: 0,
    rowCount: 2,
    fullyVisiblePaths: ["/mock/item-0000-pair.txt", "/mock/item-0001-pair.txt"],
  });
});

test("narrowing to multiple pages shows the first results before loading more", async ({ page }) => {
  const { query, table } = await openDeepSearch(page);
  const narrowedQuery = "item-1";
  const requestedPages = () => page.evaluate(
    (query) => (window as MockWindow).__searchRequests
      .filter((request) => request.query === query)
      .map((request) => request.page),
    narrowedQuery,
  );

  await query.fill(narrowedQuery);
  await expect.poll(() => readViewport(table), { timeout: 1500 }).toMatchObject({
    scrollTop: 0,
    firstVisiblePath: "/mock/item-1000.txt",
    fullyVisiblePaths: expect.arrayContaining(["/mock/item-1000.txt", "/mock/item-1001.txt"]),
  });

  // Give any pagination triggered by the resync time to reach the mock.
  await new Promise<void>((resolve) => setTimeout(resolve, 600));
  expect(await requestedPages()).toEqual([0]);

  await scrollTable(table, "bottom");
  await expect(table.getByText("/mock/item-1250.txt", { exact: true })).toBeAttached();
  expect(await requestedPages()).toEqual([0, 1]);
});

test("the last row stays visible at the bottom of an exhausted search", async ({ page }) => {
  const { table } = await openSearch(page, 260);
  await scrollTable(table, "bottom");
  await expect(table.getByText("/mock/item-0250.txt", { exact: true })).toBeAttached();

  const lastPath = "/mock/item-0259.txt";
  await scrollTable(table, "bottom");
  await expect(table.getByText(lastPath, { exact: true })).toBeAttached();
  // The rendered window can change the scroll height when it moves to the end.
  await scrollTable(table, "bottom");
  const rowHeight = 26;
  await expect.poll(async () => {
    const first = await readViewport(table);
    await new Promise<void>((resolve) => setTimeout(resolve, 300));
    const second = await readViewport(table);
    return {
      stable: Math.abs(first.scrollTop - second.scrollTop) <= 30,
      nearBottom: Math.abs(second.scrollTop - second.maxScrollTop) <= 2 * rowHeight,
      lastRowVisible: second.fullyVisiblePaths.includes(lastPath),
    };
  }).toEqual({ stable: true, nearBottom: true, lastRowVisible: true });
});

test("appending the next search page preserves the visible position", async ({ page }) => {
  const { table } = await openSearch(page, 500, true);
  await scrollTable(table, "bottom");
  await page.waitForFunction(() => Boolean((window as MockWindow).__releaseSearchPage));
  const before = await readViewport(table);
  expect(before.scrollTop).toBeGreaterThan(0);
  expect(before.firstVisiblePath).toBeTruthy();

  await page.evaluate(() => (window as MockWindow).__releaseSearchPage?.());
  await expect(table.getByText("/mock/item-0250.txt", { exact: true })).toBeAttached();
  await expect.poll(async () => {
    const after = await readViewport(table);
    return {
      firstVisiblePath: after.firstVisiblePath,
      withinScrollTolerance: Math.abs(after.scrollTop - before.scrollTop) <= 30,
    };
  }).toEqual({
    firstVisiblePath: before.firstVisiblePath,
    withinScrollTolerance: true,
  });
});

test("appending search results keeps the viewport away from the active row", async ({ page }) => {
  const { query, table } = await openSearch(page, 500, true);
  const selectedPath = "/mock/item-0003.txt";
  await table.getByText(selectedPath, { exact: true }).click();
  await expect(table.locator("tr.active.selected td.path")).toHaveText(selectedPath);

  await scrollTable(table, "bottom");
  await page.waitForFunction(() => Boolean((window as MockWindow).__releaseSearchPage));
  const before = await readViewport(table);
  expect(before.scrollTop).toBeGreaterThan(5_000);

  await page.evaluate(() => (window as MockWindow).__releaseSearchPage?.());
  await expect.poll(async () => (await readViewport(table)).maxScrollTop)
    .toBeGreaterThan(before.maxScrollTop + 5_000);
  const after = await readViewport(table);
  expect(Math.abs(after.scrollTop - before.scrollTop)).toBeLessThanOrEqual(30);
  await expect(table.getByText("/mock/item-0250.txt", { exact: true })).toBeAttached();

  const activePath = table.locator("tr.active td.path");
  const nextPath = "/mock/item-0004.txt";
  await query.press("ArrowDown");
  await expect(activePath).toHaveText(nextPath);
  await expect.poll(async () => (await readViewport(table)).fullyVisiblePaths).toContain(nextPath);

  await scrollTable(table, "bottom");
  expect((await readViewport(table)).fullyVisiblePaths).not.toContain(selectedPath);
  await query.press("ArrowUp");
  await expect(activePath).toHaveText(selectedPath);
  await expect.poll(async () => (await readViewport(table)).fullyVisiblePaths).toContain(selectedPath);
});

test("a smaller search keeps its scroll position when the window is still valid", async ({ page }) => {
  const { query, status, table } = await openSearch(page, 260);
  await scrollTable(table, 384);
  const before = await readViewport(table);
  expect(before.scrollTop).toBe(384);
  expect(before.firstVisiblePath).toBeTruthy();

  await query.fill("item-00");
  await expect(status).toContainText("100 results");
  await expect.poll(() => readViewport(table)).toMatchObject({
    scrollTop: before.scrollTop,
    firstVisiblePath: before.firstVisiblePath,
  });
});
