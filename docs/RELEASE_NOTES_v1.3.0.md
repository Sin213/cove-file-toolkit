# Cove Toolkit v1.3.0

## Improvements

- Removed duplicate window resize handles; browser tests check that each edge and corner starts a resize.
- Made confirmation dialogs safer by focusing Cancel by default for destructive actions and keeping keyboard focus inside the dialog.
- Renames publish atomically and will not replace an existing destination. Undo is excluded; see Known limitations.
- Copy and cross-drive Move stage data and publish it atomically to protect existing destinations.
- Search reconciles its index immediately after trash or delete and also updates it after rename, move, copy, or undo.
- Search shows a notice at the result limit and stops loading pages at the cap.
- Fixed blank Search results when narrowing a deeply scrolled list.
- Search keeps its scroll position when more pages load.
- Restored live indexing progress by using valid Tauri event names.

## Known limitations

- **Undo Rename is not overwrite-safe and can destroy files while reporting success.** It does not refuse an occupied destination: a file created at an original name after the rename is silently overwritten, and undoing a batch rename whose names overlap (a swap, a cycle, or a shifted chain such as 1.txt→2.txt, 2.txt→3.txt) loses files (in tests, undoing a two-file swap left one file). Do not use Undo after such a batch or if you have created files at the original names. Undo is only safe when no new name in the batch matches any original name in that batch (for example adding the prefix x_ to both a.txt and x_a.txt is affected) and nothing has since been created at the original names.
- Windows cross-drive Move copies to the destination but retains the source and reports an error (automatic source deletion is disabled on Windows). Because a Move stops at the first error, a multi-item cross-drive Move copies only the first item: move items one at a time, or use Copy, and verify the copy before deleting any source. Same-drive Move is unaffected.
- Copy and cross-drive Move do not preserve modification times (copies get a new time; Linux behaviour is unchanged from 1.2.8). On Windows, 1.2.8 copies kept timestamps and alternate data streams; the new staged copy does not (from code review, not tested on Windows).
- Rename, Copy and Move are refused on filesystems that do not support no-replace rename (there is no overwriting fallback).
- Binaries are unsigned (SmartScreen may warn).
- Auto-update: only AppImage installs can self-update; other builds just link to the release page.

## Artifacts

| Binary | SHA-256 sidecar |
| --- | --- |
| `Cove-File-Toolkit-1.3.0-x86_64.AppImage` | `Cove-File-Toolkit-1.3.0-x86_64.AppImage.sha256` |
| `Cove-File-Toolkit-1.3.0-amd64.deb` | `Cove-File-Toolkit-1.3.0-amd64.deb.sha256` |
| `Cove-File-Toolkit-1.3.0-Setup.exe` | `Cove-File-Toolkit-1.3.0-Setup.exe.sha256` |
| `Cove-File-Toolkit-1.3.0-Portable.exe` | `Cove-File-Toolkit-1.3.0-Portable.exe.sha256` |
