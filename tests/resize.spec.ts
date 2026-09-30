import { expect, test, type Page } from "@playwright/test";

type ResizeState = { calls: string[]; maximized: boolean; maxChecks: number };

const directions = [
  { name: "North", target: "rz-n", point: (w: number, _h: number) => [w / 2, 1] },
  { name: "South", target: "rz-s", point: (w: number, h: number) => [w / 2, h - 1] },
  { name: "East", target: "rz-e", point: (w: number, h: number) => [w - 1, h / 2] },
  { name: "West", target: "rz-w", point: (_w: number, h: number) => [1, h / 2] },
  { name: "NorthEast", target: "rz-ne", point: (w: number, _h: number) => [w - 1, 1] },
  { name: "NorthWest", target: "rz-nw", point: (_w: number, _h: number) => [1, 1] },
  { name: "SouthEast", target: "rz-se", point: (w: number, h: number) => [w - 1, h - 1] },
  { name: "SouthWest", target: "rz-sw", point: (_w: number, h: number) => [1, h - 1] },
] as const;

async function openApp(page: Page, maximized = false) {
  await page.addInitScript((initialMaximized) => {
    const state: ResizeState = { calls: [], maximized: initialMaximized, maxChecks: 0 };
    Object.assign(window, {
      __resizeTest: state,
      __TAURI_INTERNALS__: {
        metadata: { currentWindow: { label: "main" } },
        transformCallback: () => 1,
        invoke: async (command: string, args?: { value?: string }) => {
          if (command === "plugin:window|start_resize_dragging") {
            state.calls.push(args?.value ?? "");
          } else if (command === "plugin:window|is_maximized") {
            state.maxChecks++;
            return state.maximized;
          } else if (command === "get_index_scan_state") {
            return { is_running: false, total: 0, files: 0, dirs: 0, roots: [], root_views: [] };
          } else if (command === "get_disk_usage_scan_state") {
            return { status: "idle" };
          }
          // Startup IPC unrelated to resizing has no backend in Chromium.
          return undefined;
        },
      },
    });
  }, maximized);
  await page.goto("/");
  await expect.poll(() => page.evaluate(() => (window as any).__resizeTest.maxChecks)).toBeGreaterThan(0);
  if (!maximized) await expect(page.locator(".rz-se")).toBeVisible();
}

async function probe(page: Page, x: number, y: number, button: "left" | "middle" | "right" = "left") {
  const owner = await page.evaluate(({ x, y }) => {
    const el = document.elementFromPoint(x, y);
    return el?.className ?? "";
  }, { x, y });
  await page.mouse.move(x, y);
  await page.mouse.down({ button });
  await page.mouse.up({ button });
  const calls = await page.evaluate(() => (window as any).__resizeTest.calls as string[]);
  return { owner, calls };
}

test("only the eight Svelte resize targets exist", async ({ page }) => {
  await openApp(page);
  await expect(page.locator(".edge-handle")).toHaveCount(0);
  await expect(page.locator(".resize-grip")).toHaveCount(0);
  await expect(page.locator(".resize-edges .rz")).toHaveCount(8);
});

for (const { name, target, point } of directions) {
  test(`${name} edge hit-testing invokes exactly one resize drag`, async ({ page }) => {
    await openApp(page);
    await expect(page.locator(`.${target}`)).toBeVisible();
    const { width, height } = page.viewportSize()!;
    const [x, y] = point(width, height);
    const result = await probe(page, Math.floor(x), Math.floor(y));
    expect(result.owner.split(" "), `hit target at (${x}, ${y})`).toContain(target);
    expect(result.calls).toEqual([name]);
  });
}

for (const button of ["middle", "right"] as const) {
  test(`${button} mouse button cannot start a resize drag`, async ({ page }) => {
    await openApp(page);
    const { width, height } = page.viewportSize()!;
    for (const { target, point } of directions) {
      const [x, y] = point(width, height);
      const result = await probe(page, Math.floor(x), Math.floor(y), button);
      expect(result.owner.split(" "), `${button} hit target at (${x}, ${y})`).toContain(target);
      expect(result.calls).toEqual([]);
    }
  });
}

test("maximized window has no resize targets", async ({ page }) => {
  await openApp(page, true);
  await expect(page.locator(".resize-edges")).toHaveCount(0);
  await expect(page.locator(".rz")).toHaveCount(0);
  await expect(page.locator(".edge-handle, .resize-grip")).toHaveCount(0);
});

test("southeast target provides the only diagonal resize cue", async ({ page }) => {
  await openApp(page);
  const backgrounds = await page.locator(".resize-edges .rz").evaluateAll((elements) =>
    elements.map((el) => ({
      classes: el.className,
      image: getComputedStyle(el).backgroundImage,
    })),
  );
  expect(backgrounds).toHaveLength(8);
  expect(backgrounds.filter((item) => item.image.includes("linear-gradient("))).toEqual([
    expect.objectContaining({ classes: expect.stringContaining("rz-se"), image: expect.stringContaining("0.18") }),
  ]);
});
