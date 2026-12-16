# Cove Toolkit v1.3.0

## Improvements

- Removed duplicate window resize handles; browser tests check that each edge and corner starts a resize.
- Made confirmation dialogs safer by focusing Cancel by default for destructive actions and keeping keyboard focus inside the dialog.
- Renames publish atomically. Rename and Undo Rename never replace an existing file. Undo refuses an occupied original name, as described under Known limitations.
- Copy and cross-drive Move stage data and publish it atomically to protect existing destinations.
- Search reconciles its index immediately after trash or delete and also updates it after rename, move, copy, or undo.
- Search shows a notice at the result limit and stops loading pages at the cap.
- Fixed blank Search results when narrowing a deeply scrolled list.
- Search keeps its scroll position when more pages load.
- Restored live indexing progress by using valid Tauri event names.
- Linux builds now disable WebKit's DMABUF renderer by default to avoid a blank window on some GPU/driver combinations. Set `WEBKIT_DISABLE_DMABUF_RENDERER` yourself (for example, to `0`) to override the default.

## Known limitations

- **Undo Rename never overwrites.** If an original name is occupied, Undo stops with an error and nothing is overwritten or lost. This can happen if a file was created at the original name after the rename. An overlapping batch (a swap, a cycle, or a shifted chain such as adding `x_` to both `a.txt` and `x_a.txt`) can also make Undo stop, depending on the selection order. Renames already undone stay undone, and the error reports how many. The remaining renames stay as they are. After an Undo error, the Undo button is hidden because the attempt consumes the undo history. Revert the remaining renames manually or with another Rename. Plain batches with non-overlapping names undo normally. This behaviour was verified natively on Linux with disposable files. Windows uses the same no-replace primitive as forward Rename (`MoveFileExW`) and remains untested natively. Undo of case-only renames on case-insensitive filesystems may be refused (not tested natively); nothing is lost, revert with Rename.
- Windows cross-drive Move copies to the destination but retains the source and reports an error (automatic source deletion is disabled on Windows). Because a Move stops at the first error, a multi-item cross-drive Move copies only the first item: move items one at a time, or use Copy, and verify the copy before deleting any source. Same-drive Move is unaffected.
- Windows copies preserve modification time, attributes and NTFS alternate data streams as in 1.2.8 (NTFS destinations; other filesystems have not been verified). Linux copies still get a new modification time (unchanged from 1.2.8). Windows cross-drive Move still copies the data, retains the source and reports an error.
- Rename, Undo Rename, Copy and Move are refused on filesystems that do not support no-replace rename (there is no overwriting fallback).
- Binaries are unsigned (SmartScreen may warn).
- Auto-update: only AppImage installs can self-update; other builds just link to the release page.

## Artifacts

| Binary | SHA-256 sidecar |
| --- | --- |
| `Cove-File-Toolkit-1.3.0-x86_64.AppImage` | `Cove-File-Toolkit-1.3.0-x86_64.AppImage.sha256` |
| `Cove-File-Toolkit-1.3.0-amd64.deb` | `Cove-File-Toolkit-1.3.0-amd64.deb.sha256` |
| `Cove-File-Toolkit-1.3.0-Setup.exe` | `Cove-File-Toolkit-1.3.0-Setup.exe.sha256` |
| `Cove-File-Toolkit-1.3.0-Portable.exe` | `Cove-File-Toolkit-1.3.0-Portable.exe.sha256` |
