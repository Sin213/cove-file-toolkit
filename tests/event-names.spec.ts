import { readFileSync, readdirSync } from "node:fs";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import { expect, test } from "@playwright/test";

function sourceFiles(directory: string): string[] {
  return readdirSync(directory, { withFileTypes: true }).flatMap((entry) => {
    const path = join(directory, entry.name);
    return entry.isDirectory() ? sourceFiles(path) : [path];
  });
}

function eventNames(sourceDir: string, extension: RegExp, calls: RegExp) {
  const root = fileURLToPath(new URL(sourceDir, import.meta.url));
  return sourceFiles(root)
    .filter((path) => extension.test(path))
    .flatMap((path) =>
      Array.from(readFileSync(path, "utf8").matchAll(calls), (match) => match.groups!.name),
    );
}

test("Tauri emitters and listeners use valid, matching event names", () => {
  const emitted = eventNames(
    "../src-tauri/src/",
    /\.rs$/,
    /\bemit\s*\(\s*"(?<name>[^"]*)"\s*,/g,
  );
  const listened = eventNames(
    "../src/",
    /\.(?:svelte|[jt]sx?)$/,
    /\blisten(?:\s*<[^>]*>)?\s*\(\s*(["'\x60])(?<name>.*?)\1\s*,/gs,
  );

  expect(emitted.length).toBeGreaterThan(0);
  for (const name of [...emitted, ...listened]) {
    expect(name).toMatch(/^[A-Za-z0-9_:/-]+$/);
  }
  expect([...new Set(listened)].sort()).toEqual([...new Set(emitted)].sort());
});
