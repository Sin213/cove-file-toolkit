# Cove Toolkit

Dense desktop file utility built with Tauri 2.x, Svelte 5, and Rust. An
all-in-one tool for filename search, disk-usage analysis, and bulk renaming —
inspired by Everything, WizTree, and Bulk Rename Utility, in Cove style.

## Features

### Search (Everything-style)
Multi-root indexed file search with persistent cache, wildcards (`*` `?`),
case-insensitive name+path matching, dense results table, double-click open,
right-click context menu, force rebuild, status bar with live counters.

![Search view](docs/screenshots/01-search.png)

### Disk Usage (WizTree-style)
Tree-style folder/file table with %-of-parent bars, sortable columns,
expand/collapse, breadcrumbs, side panels for file types and largest files,
summary metrics, and a treemap with drill-in.

![Disk Usage view](docs/screenshots/02-disk-usage.png)

### Bulk Rename (BRU-style)
8-cell rule grid (RegEx, Replace, Remove, Add, Case, Numbering, Extension,
Filters), live preview with old → new comparison, conflict/error detection,
apply locked when invalid, undo preserved.

![Rename view](docs/screenshots/03-rename.png)

### Settings
Indexed-roots manager, excluded folders, search behavior (case-sensitive,
match path, auto-load cache), cache info and clear.

## Prerequisites

- [Rust](https://rustup.rs/) (stable)
- [Node.js](https://nodejs.org/) >= 18
- Tauri system dependencies:
  - **Linux**: `sudo apt install libwebkit2gtk-4.1-dev build-essential curl wget file libxdo-dev libssl-dev libayatana-appindicator3-dev librsvg2-dev`
  - **Windows**: WebView2 (bundled with Windows 10/11)

## Development

```bash
npm install
npm run tauri dev
```

## Build

```bash
npm run tauri build
```

Build artifacts are placed in `src-tauri/target/release/bundle/`.

### Release artifacts

Each release ships four binaries plus matching `.sha256` sidecars:

| Platform | Artifact | Built by |
|----------|----------|----------|
| Linux | `Cove-File-Toolkit-<ver>-x86_64.AppImage` | Local Linux build (`npm run tauri build`) |
| Linux | `Cove-File-Toolkit-<ver>-amd64.deb` | Local Linux build (`npm run tauri build`) |
| Windows | `Cove-File-Toolkit-<ver>-Setup.exe` | GitHub Actions (`.github/workflows/release.yml` on tag push) |
| Windows | `Cove-File-Toolkit-<ver>-Portable.exe` | Linux cross-build via `cargo-xwin` |

> **Windows notes:** Both Windows artifacts require WebView2 Runtime on the
> target machine (preinstalled on Windows 10/11). Neither is code-signed —
> SmartScreen will prompt on first run.

### Checksums

Every release binary ships with a `.sha256` sidecar generated via
`sha256sum <artifact> > <artifact>.sha256`. Verify after download:

```bash
sha256sum -c Cove-File-Toolkit-<ver>-<artifact>.sha256
```

## Runtime dependencies

- **Linux**: WebKitGTK 4.1 (`libwebkit2gtk-4.1`), GTK 3
- **Windows**: WebView2 (bundled with Windows 10/11)

## Known limitations

- Undo Rename never overwrites. If an original name is occupied, Undo stops
  with an error and nothing is overwritten or lost. This can happen if a file
  was created at the original name after the rename. An overlapping batch
  (a swap, a cycle, or a shifted chain such as adding `x_` to both `a.txt`
  and `x_a.txt`) can also make Undo stop, depending on the selection order.
  Renames already undone stay undone, and the error reports how many. The
  remaining renames stay as they are. After an Undo error, the Undo button is
  hidden because the attempt consumes the undo history. Revert the remaining
  renames manually or with another Rename.
  Plain batches with non-overlapping names undo normally. This behaviour was
  verified natively on Linux with disposable files. Windows uses the same
  no-replace primitive as forward Rename (`MoveFileExW`) and remains untested
  natively. Undo of case-only renames on case-insensitive filesystems may be
  refused (not tested natively); nothing is lost, revert with Rename.
- Windows cross-drive Move copies to the destination but retains the source
  and reports an error (automatic source deletion is disabled on Windows).
  Because a Move stops at the first error, a multi-item cross-drive Move
  copies only the first item: move items one at a time, or use Copy, and
  verify the copy before deleting any source. Same-drive Move is unaffected.
  See [`remove_copied_sources`](src-tauri/src/fileops.rs).
- Windows copies preserve modification time, attributes and NTFS alternate data streams as in 1.2.8 (NTFS destinations; other filesystems have not been verified). Linux copies still get a new modification time (unchanged from 1.2.8). Windows cross-drive Move still copies the data, retains the source and reports an error.
- Rename, Undo Rename, Copy and Move are refused on filesystems that do not support no-replace rename (there is no overwriting fallback).
- No code signing — Windows SmartScreen / macOS Gatekeeper will warn
- Auto-update: only AppImage installs can self-update; other builds just link to the release page.
- Index cache stores absolute paths — not portable across machines

## Architecture

- **Backend (Rust)**: SoA file index with string-interner, parallel jwalk scanning, paged search with globset, DiskUsage tree with bottom-up accumulation, rename engine with rollback, JSON cache persistence
- **Frontend (Svelte 5)**: Runes-based reactivity, virtual scrolling table, Tauri event listeners for scan progress, debounced search and rename preview
