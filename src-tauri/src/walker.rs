use crate::index::{FileIndex, RootMeta};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Instant, SystemTime, UNIX_EPOCH};
use tauri::{AppHandle, Emitter};
use tokio_util::sync::CancellationToken;

#[derive(serde::Serialize, Clone)]
pub struct ScanProgress {
    pub job_id: String,
    pub files_found: u64,
    pub dirs_found: u64,
    pub elapsed_ms: u64,
    pub current_path: String,
    pub current_root: String,
    pub current_root_id: String,
    pub roots_done: usize,
    pub roots_total: usize,
}

#[derive(serde::Serialize, Clone)]
pub struct RootResult {
    pub root_id: String,
    pub path: String,
    pub canonical_path: String,
    pub item_count: u64,
    pub files: u64,
    pub dirs: u64,
    pub error: Option<String>,
    /// Set when this root was skipped because an ancestor root in the same
    /// scan already covers it. `error` stays None so the IPC layer treats it
    /// as a successful zero-item scan and prunes any stale entries that this
    /// root_id used to own — the parent now indexes that subtree.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub covered_by: Option<String>,
}

#[derive(serde::Serialize, Clone)]
pub struct ScanComplete {
    pub job_id: String,
    pub total_files: u64,
    pub total_dirs: u64,
    pub elapsed_ms: u64,
    pub roots: Vec<String>,
    pub per_root: Vec<RootResult>,
}

/// Input shape for the walker — pairs each requested root path with the
/// stable id we want reflected in events and per-root results.
#[derive(Clone, Debug)]
pub struct WalkRoot {
    pub id: String,
    pub path: String,
}

fn system_time_to_epoch(t: SystemTime) -> i64 {
    t.duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Cheap (size, mtime) for a directory entry.
///
/// On Windows, `std::fs::metadata` opens a file handle per file (via
/// `CreateFileW`), which is intercepted by Defender real-time protection —
/// catastrophically slow across hundreds of thousands of files. Instead we
/// query `GetFileAttributesExW`, which reads size + last-write time WITHOUT
/// opening the file (no handle, no AV scan). It does not follow reparse
/// points, matching jwalk's `follow_links(false)` / symlink_metadata
/// semantics. On the rare failure (e.g. paths over MAX_PATH without a
/// verbatim prefix) we fall back to jwalk's `metadata()`.
///
/// On non-Windows this is exactly the previous behavior: jwalk's
/// `metadata()` (an `lstat`), so Linux/macOS performance is unchanged.
pub(crate) fn entry_size_mtime<C: jwalk::ClientState>(entry: &jwalk::DirEntry<C>) -> (u64, i64) {
    #[cfg(windows)]
    {
        if let Some(v) = win_fast_meta(&entry.path()) {
            return v;
        }
    }
    entry
        .metadata()
        .map(|m| (m.len(), system_time_to_epoch(m.modified().unwrap_or(UNIX_EPOCH))))
        .unwrap_or((0, 0))
}

/// Windows: read (size, mtime) via `GetFileAttributesExW` — no file handle
/// opened. Returns `None` on failure so the caller can fall back.
#[cfg(windows)]
fn win_fast_meta(path: &Path) -> Option<(u64, i64)> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{
        GetFileAttributesExW, GetFileExInfoStandard, WIN32_FILE_ATTRIBUTE_DATA,
    };

    let wide: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let mut data: WIN32_FILE_ATTRIBUTE_DATA = unsafe { std::mem::zeroed() };
    let ok = unsafe {
        GetFileAttributesExW(
            wide.as_ptr(),
            GetFileExInfoStandard,
            &mut data as *mut WIN32_FILE_ATTRIBUTE_DATA as *mut core::ffi::c_void,
        )
    };
    if ok == 0 {
        return None;
    }
    let size = ((data.nFileSizeHigh as u64) << 32) | (data.nFileSizeLow as u64);
    let ft = data.ftLastWriteTime;
    let ticks = ((ft.dwHighDateTime as u64) << 32) | (ft.dwLowDateTime as u64);
    // FILETIME is 100-ns ticks since 1601-01-01; Unix epoch is 11_644_473_600s later.
    let mtime = (ticks / 10_000_000) as i64 - 11_644_473_600;
    Some((size, mtime))
}

pub(crate) fn path_size_mtime(path: &Path, meta: &std::fs::Metadata) -> (u64, i64) {
    #[cfg(windows)]
    {
        if let Some(v) = win_fast_meta(path) {
            return v;
        }
    }
    #[cfg(not(windows))]
    let _ = path;
    (
        meta.len(),
        system_time_to_epoch(meta.modified().unwrap_or(UNIX_EPOCH)),
    )
}

/// True iff `name` matches Cove's exact private staging wrapper format:
/// `.__cove_copy_<uuid>` or `.__cove_rename_<uuid>`. Checking UUID syntax
/// avoids accidentally hiding unrelated user files that merely share a prefix.
pub(crate) fn is_cove_staging_name(name: &str) -> bool {
    if let Some(rest) = name.strip_prefix(".__cove_copy_") {
        return uuid::Uuid::parse_str(rest).is_ok();
    }
    if let Some(rest) = name.strip_prefix(".__cove_rename_") {
        return uuid::Uuid::parse_str(rest).is_ok();
    }
    false
}

/// True iff any path component is a Cove private staging wrapper directory.
pub(crate) fn is_in_cove_staging(path: &Path) -> bool {
    path.components().any(|component| match component {
        std::path::Component::Normal(name) => name.to_str().is_some_and(is_cove_staging_name),
        _ => false,
    })
}

pub(crate) fn is_excluded(path: &Path, excluded: &[String]) -> bool {
    if excluded.is_empty() {
        return false;
    }
    for component in path.components() {
        if let std::path::Component::Normal(name) = component {
            let name_str = name.to_string_lossy();
            if excluded.iter().any(|ex| name_str.as_ref() == ex.as_str()) {
                return true;
            }
        }
    }
    false
}

pub(crate) fn is_excluded_or_staging(path: &Path, excluded: &[String]) -> bool {
    is_in_cove_staging(path) || is_excluded(path, excluded)
}

#[derive(Clone, Debug)]
pub(crate) struct WalkedEntry {
    pub parent: String,
    pub name: String,
    pub size: u64,
    pub mtime: i64,
    pub is_dir: bool,
}

#[derive(Default, Debug)]
pub(crate) struct SubtreeWalk {
    pub entries: Vec<WalkedEntry>,
    /// Directories whose `read_dir` failed (so existing strict descendants
    /// beneath them must be preserved rather than assumed absent).
    pub failed_dirs: Vec<String>,
    /// Paths whose `symlink_metadata` failed with a non-`NotFound` error (so
    /// the path itself and any existing descendants beneath it must be
    /// preserved).
    pub failed_subtrees: Vec<String>,
}

fn make_walked_entry(path: &Path, size: u64, mtime: i64, is_dir: bool) -> WalkedEntry {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let parent = path
        .parent()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    WalkedEntry {
        parent,
        name,
        size,
        mtime,
        is_dir,
    }
}

/// Incrementally walk a single affected directory (or file/symlink) using the
/// exact exclusion, Cove staging-wrapper, non-dereferencing symlink, and
/// metadata semantics of `walk_directories`, while tracking unreadable
/// directories/entries so partial read failures never erase preserved rows.
pub(crate) fn walk_subtree_entries(root_path: &Path, excluded: &[String]) -> SubtreeWalk {
    let mut out = SubtreeWalk::default();
    if is_excluded_or_staging(root_path, excluded) {
        return out;
    }

    let root_meta = match std::fs::symlink_metadata(root_path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return out,
        Err(_) => {
            out.failed_subtrees
                .push(crate::index::normalize_index_path(&root_path.to_string_lossy()));
            return out;
        }
    };

    let root_is_dir = root_meta.file_type().is_dir();
    let (size, mtime) = path_size_mtime(root_path, &root_meta);
    out.entries
        .push(make_walked_entry(root_path, size, mtime, root_is_dir));
    if !root_is_dir {
        return out;
    }

    let mut stack: Vec<PathBuf> = vec![root_path.to_path_buf()];
    while let Some(cur_dir) = stack.pop() {
        let iter = match std::fs::read_dir(&cur_dir) {
            Ok(i) => i,
            Err(_) => {
                out.failed_dirs
                    .push(crate::index::normalize_index_path(&cur_dir.to_string_lossy()));
                continue;
            }
        };
        let mut dir_err = false;
        for entry_res in iter {
            let entry = match entry_res {
                Ok(e) => e,
                Err(_) => {
                    dir_err = true;
                    continue;
                }
            };
            let child_path = entry.path();
            if is_excluded_or_staging(&child_path, excluded) {
                continue;
            }
            let meta = match std::fs::symlink_metadata(&child_path) {
                Ok(m) => m,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(_) => {
                    out.failed_subtrees.push(crate::index::normalize_index_path(
                        &child_path.to_string_lossy(),
                    ));
                    continue;
                }
            };
            let is_dir = meta.file_type().is_dir();
            let (sz, mt) = path_size_mtime(&child_path, &meta);
            out.entries
                .push(make_walked_entry(&child_path, sz, mt, is_dir));
            if is_dir {
                stack.push(child_path);
            }
        }
        if dir_err {
            out.failed_dirs
                .push(crate::index::normalize_index_path(&cur_dir.to_string_lossy()));
        }
    }

    out
}

/// True if `child` is the same as `parent` or sits under it. Uses path
/// component comparison, so `/foo/barbaz` is NOT considered under `/foo/bar`.
fn is_under(child: &Path, parent: &Path) -> bool {
    if child == parent {
        return true;
    }
    child.starts_with(parent)
}

pub fn walk_directories(
    roots: &[WalkRoot],
    token: CancellationToken,
    job_id: String,
    app: AppHandle,
    excluded: &[String],
) -> Result<(FileIndex, ScanComplete), String> {
    if roots.is_empty() {
        return Err("No indexed roots configured".to_string());
    }

    let parallelism = num_cpus::get();
    let mut index = FileIndex::default();
    let file_count = Arc::new(AtomicU64::new(0));
    let dir_count = Arc::new(AtomicU64::new(0));
    let mut last_emit = Instant::now();
    let start = Instant::now();
    let roots_total = roots.len();
    let mut per_root: Vec<RootResult> = Vec::with_capacity(roots_total);

    // ----- Phase 1: pre-canonicalize and partition -----
    // Roots that canonicalize successfully are sorted parents-first so the
    // ancestor wins overlap dedup (covers strictly more, never silently
    // losing files outside a child's subtree). Roots that fail to
    // canonicalize are kept aside and reported as errors after the walk so
    // the IPC merge step preserves any prior cached entries they owned
    // (missing removable drives, etc.).
    struct CanonRoot<'a> {
        walk_root: &'a WalkRoot,
        canonical: PathBuf,
        canonical_str: String,
    }
    let mut canon: Vec<CanonRoot> = Vec::with_capacity(roots_total);
    let mut failed: Vec<RootResult> = Vec::new();

    for walk_root in roots {
        match dunce::canonicalize(&walk_root.path) {
            Ok(p) => {
                let s = p.to_string_lossy().to_string();
                canon.push(CanonRoot {
                    walk_root,
                    canonical: p,
                    canonical_str: s,
                });
            }
            Err(e) => {
                failed.push(RootResult {
                    root_id: walk_root.id.clone(),
                    path: walk_root.path.clone(),
                    canonical_path: walk_root.path.clone(),
                    item_count: 0,
                    files: 0,
                    dirs: 0,
                    error: Some(format!("Cannot resolve path: {e}")),
                    covered_by: None,
                });
            }
        }
    }

    // Shallow paths first, then lexicographic for determinism. This makes
    // ancestor roots win over descendants regardless of input order.
    canon.sort_by(|a, b| {
        let da = a.canonical.components().count();
        let db = b.canonical.components().count();
        da.cmp(&db).then_with(|| a.canonical.cmp(&b.canonical))
    });

    let mut walked_canonical: Vec<PathBuf> = Vec::new();
    let mut roots_done: usize = 0;

    for cr in &canon {
        if token.is_cancelled() {
            return Err("Scan cancelled".to_string());
        }

        // Because we processed parents first, any prior walked path that is
        // an ancestor of (or equal to) this one means this root is already
        // covered. Mark it covered (success-with-zero) so the IPC layer
        // treats it as a successful rescan and prunes any stale entries
        // this root_id used to own — the parent now indexes that subtree.
        let mut covered_by: Option<String> = None;
        for prior in &walked_canonical {
            if &cr.canonical == prior || is_under(&cr.canonical, prior) {
                covered_by = Some(prior.to_string_lossy().to_string());
                break;
            }
        }
        if let Some(parent) = covered_by {
            per_root.push(RootResult {
                root_id: cr.walk_root.id.clone(),
                path: cr.walk_root.path.clone(),
                canonical_path: cr.canonical_str.clone(),
                item_count: 0,
                files: 0,
                dirs: 0,
                error: None,
                covered_by: Some(parent),
            });
            continue;
        }

        if !cr.canonical.exists() {
            per_root.push(RootResult {
                root_id: cr.walk_root.id.clone(),
                path: cr.walk_root.path.clone(),
                canonical_path: cr.canonical_str.clone(),
                item_count: 0,
                files: 0,
                dirs: 0,
                error: Some("Path not accessible".to_string()),
                covered_by: None,
            });
            continue;
        }
        if !cr.canonical.is_dir() {
            per_root.push(RootResult {
                root_id: cr.walk_root.id.clone(),
                path: cr.walk_root.path.clone(),
                canonical_path: cr.canonical_str.clone(),
                item_count: 0,
                files: 0,
                dirs: 0,
                error: Some("Not a directory".to_string()),
                covered_by: None,
            });
            continue;
        }

        // Register root metadata so SearchHits / cache writes can resolve
        // the configured root_path from the entry's root_id.
        index.upsert_root(RootMeta {
            id: cr.walk_root.id.clone(),
            path: cr.walk_root.path.clone(),
            canonical_path: cr.canonical_str.clone(),
        });

        // Gather (size, mtime) into each entry's client_state during jwalk's
        // PARALLEL read phase. The per-file metadata cost (a
        // `GetFileAttributesExW` on Windows) then runs spread across worker
        // threads instead of serially in the consumer loop below — that serial
        // cost was the bulk of Windows scan time.
        let walker = jwalk::WalkDirGeneric::<((), (u64, i64))>::new(&cr.canonical)
            .parallelism(jwalk::Parallelism::RayonNewPool(parallelism))
            .skip_hidden(false)
            .follow_links(false)
            .process_read_dir(|_depth, _path, _state, children| {
                children.retain(|child| match child {
                    Ok(entry) => entry
                        .file_name
                        .to_str()
                        .is_none_or(|name| !is_cove_staging_name(name)),
                    Err(_) => true,
                });
                for child in children.iter_mut() {
                    if let Ok(entry) = child {
                        entry.client_state = entry_size_mtime(entry);
                    }
                }
            });

        let root_files_start = file_count.load(Ordering::Relaxed);
        let root_dirs_start = dir_count.load(Ordering::Relaxed);
        let mut root_cancelled = false;

        for entry_result in walker {
            if token.is_cancelled() {
                root_cancelled = true;
                break;
            }

            let entry = match entry_result {
                Ok(e) => e,
                Err(_) => continue, // skip permission errors etc.
            };

            let path = entry.path();

            if is_excluded_or_staging(&path, excluded) {
                continue;
            }

            let is_dir = entry.file_type().is_dir();
            let (size, mtime) = entry.client_state;

            let name = path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            let parent = path
                .parent()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default();

            index.push(&parent, &name, size, mtime, is_dir, &cr.walk_root.id);

            if is_dir {
                dir_count.fetch_add(1, Ordering::Relaxed);
            } else {
                file_count.fetch_add(1, Ordering::Relaxed);
            }

            if last_emit.elapsed().as_millis() >= 100 {
                let _ = app.emit(
                    "index:progress",
                    ScanProgress {
                        job_id: job_id.clone(),
                        files_found: file_count.load(Ordering::Relaxed),
                        dirs_found: dir_count.load(Ordering::Relaxed),
                        elapsed_ms: start.elapsed().as_millis() as u64,
                        current_path: parent.clone(),
                        current_root: cr.canonical_str.clone(),
                        current_root_id: cr.walk_root.id.clone(),
                        roots_done,
                        roots_total,
                    },
                );
                last_emit = Instant::now();
            }
        }

        let root_files = file_count.load(Ordering::Relaxed) - root_files_start;
        let root_dirs = dir_count.load(Ordering::Relaxed) - root_dirs_start;

        per_root.push(RootResult {
            root_id: cr.walk_root.id.clone(),
            path: cr.walk_root.path.clone(),
            canonical_path: cr.canonical_str.clone(),
            item_count: root_files + root_dirs,
            files: root_files,
            dirs: root_dirs,
            error: None,
            covered_by: None,
        });

        walked_canonical.push(cr.canonical.clone());
        roots_done += 1;

        if root_cancelled {
            return Err("Scan cancelled".to_string());
        }
    }

    // Surface the canonicalize-failure roots last so they're visible in
    // per_root but don't perturb overlap ordering.
    per_root.extend(failed);

    let total_files = file_count.load(Ordering::Relaxed);
    let total_dirs = dir_count.load(Ordering::Relaxed);

    // Only roots that actually walked successfully (not failed, not covered)
    // contribute to the active root set.
    let canonical_roots: Vec<String> = per_root
        .iter()
        .filter(|r| r.error.is_none() && r.covered_by.is_none())
        .map(|r| r.canonical_path.clone())
        .collect();

    let summary = ScanComplete {
        job_id: job_id.clone(),
        total_files,
        total_dirs,
        elapsed_ms: start.elapsed().as_millis() as u64,
        roots: canonical_roots,
        per_root,
    };

    Ok((index, summary))
}
