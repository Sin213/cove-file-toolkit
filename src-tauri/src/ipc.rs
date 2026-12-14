use crate::cache::{self, CacheInfo};
use crate::diskusage::{self, DiskScanPhase, DiskScanStatus, DiskUsageInfo, DiskUsageScanState};
use crate::index::{FileIndex, IndexRemoval};
use crate::rename::{self, RenamePreviewItem, RenameRule};
use crate::roots::{
    self, IndexRootRuntime, IndexRootView, RootState,
};
use crate::search::{SearchFilters, SearchPage, SearchSort};
use crate::settings::{stable_root_id, IndexRoot, Settings};
use crate::state::{AppState, PendingScanRemoval};
use crate::walker::{self, ScanComplete, WalkRoot};
use serde::Serialize;
use std::path::{Component, Path, PathBuf};
use tauri::{command, AppHandle, Emitter, State};

#[derive(Serialize)]
pub struct IndexStats {
    pub total: usize,
    pub files: usize,
    pub dirs: usize,
    pub roots: Vec<String>,
    pub indexed_at: i64,
}

/// Authoritative index/search scan state, used by the frontend to recover
/// from missed completion events (e.g. tab switch race, fast scan, dropped
/// event). Mirrors `DiskUsageScanState` but for the file index.
#[derive(Serialize)]
pub struct IndexScanStateView {
    pub is_running: bool,
    pub current_job_id: Option<String>,
    pub total: usize,
    pub files: usize,
    pub dirs: usize,
    pub roots: Vec<String>,
    pub indexed_at: i64,
    pub root_views: Vec<IndexRootView>,
}

#[command]
pub async fn scan_index(
    root: String,
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<String, String> {
    scan_index_multi(vec![root], app, state).await
}

/// Index a list of raw paths. Used by older callers and the first-boot
/// fallback (when no enabled roots are configured). Each path is registered
/// as an enabled IndexRoot in settings (with a stable id derived from the
/// path) before scanning so the resulting cache entries pass the
/// enabled-root filter at search time. Without that registration the search
/// pipeline treats the entries as orphaned and returns zero results.
#[command]
pub async fn scan_index_multi(
    roots: Vec<String>,
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<String, String> {
    let walk_roots: Vec<WalkRoot> = roots
        .iter()
        .map(|p| WalkRoot {
            id: stable_root_id(p),
            path: p.clone(),
        })
        .collect();

    // Register any not-yet-configured paths so search's enabled-root filter
    // recognizes them. Existing entries are left alone (their enabled flag
    // is preserved); only missing ones are added with enabled=true.
    let snapshot = {
        let mut s = state.settings.write().await;
        let mut changed = false;
        for p in &roots {
            let id = stable_root_id(p);
            if !s.indexed_roots.iter().any(|r| r.id == id) {
                s.indexed_roots.push(IndexRoot::from_path(p.clone()));
                changed = true;
            }
        }
        if changed {
            Some(s.clone())
        } else {
            None
        }
    };
    if let Some(snap) = snapshot {
        crate::settings::save_settings(&snap)?;
    }

    start_scan(walk_roots, None, app, state).await
}

/// Index every enabled root in settings. Primary entry point for the UI.
#[command]
pub async fn start_index_all(
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<String, String> {
    let walk_roots: Vec<WalkRoot> = {
        let s = state.settings.read().await;
        s.indexed_roots
            .iter()
            .filter(|r| r.enabled)
            .map(|r| WalkRoot {
                id: r.id.clone(),
                path: r.path.clone(),
            })
            .collect()
    };
    if walk_roots.is_empty() {
        return Err("No enabled indexed roots configured".to_string());
    }
    start_scan(walk_roots, None, app, state).await
}

/// Index a single root by id (replaces it in the index). Other roots are
/// rebuilt from settings to keep the index complete — partial index updates
/// would require a different on-disk model than we have today.
#[command]
pub async fn rescan_index_root(
    root_id: String,
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<String, String> {
    let walk_roots: Vec<WalkRoot> = {
        let s = state.settings.read().await;
        let target = s.indexed_roots.iter().find(|r| r.id == root_id).cloned();
        match target {
            Some(r) if r.enabled => {
                // Include all enabled roots so the resulting index covers
                // everything the user expects. The single-root rescan UX
                // is mostly about acknowledging that one root needs a
                // refresh; the walker will handle the rest.
                s.indexed_roots
                    .iter()
                    .filter(|x| x.enabled)
                    .map(|x| WalkRoot {
                        id: x.id.clone(),
                        path: x.path.clone(),
                    })
                    .collect()
            }
            Some(_) => return Err("Root is disabled".to_string()),
            None => return Err("Root not found".to_string()),
        }
    };
    start_scan(walk_roots, Some(root_id), app, state).await
}

async fn start_scan(
    walk_roots: Vec<WalkRoot>,
    _focus_root_id: Option<String>,
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<String, String> {
    if walk_roots.is_empty() {
        return Err("No roots to index".to_string());
    }

    // Atomic publish: prepare the new job's id/token first, then acquire the
    // `current_index_job` write lock exactly once and swap old → new in a
    // single operation. This eliminates the previous transient `None` window
    // (take → release → reacquire → set) where `load_cached_index` could
    // squeeze in, observe `None`, and commit the cached index right as a
    // scan was being started. After the swap we cancel the prior token —
    // the walker checks the token cooperatively, so cancellation can run
    // outside the guard without re-introducing a race.
    let (job_id, token) = state.jobs.create();
    let prior = {
        let mut g = state.current_index_job.write().await;
        g.replace(job_id.clone())
    };
    clear_pending_scan_removals_if_not(&state.pending_scan_removals, Some(job_id.as_str()));
    if let Some(prev) = prior {
        state.jobs.cancel(&prev);
    }

    // Mark each root as Pending up front so the UI can show pending dots.
    {
        let mut rt = state.root_runtime.write().await;
        for r in &walk_roots {
            let entry = rt.entry(r.id.clone()).or_default();
            entry.state = RootState::Pending;
            entry.error = None;
        }
    }

    let state_arc: AppState = state.inner().clone();
    let jid = job_id.clone();
    let jobs = state.jobs.clone();
    let excluded = state.settings.read().await.excluded_patterns.clone();
    let current_job_arc = state.current_index_job.clone();
    let runtime_arc = state.root_runtime.clone();
    let pending_removals_arc = state.pending_scan_removals.clone();

    tokio::task::spawn_blocking(move || {
        let walk_roots_clone = walk_roots.clone();
        match walker::walk_directories(&walk_roots_clone, token, jid.clone(), app.clone(), &excluded) {
            Ok((new_index, mut summary)) => {
                let rt = tokio::runtime::Handle::current();
                let still_active = rt.block_on(async {
                    let cur = current_job_arc.read().await;
                    matches!(cur.as_deref(), Some(active) if active == jid.as_str())
                });
                if still_active {
                    let published = rt.block_on(publish_scan_result(
                        &state_arc,
                        &jid,
                        new_index,
                        &mut summary,
                        None,
                    ));
                    if published {
                        let _ = app.emit("index:complete", summary);
                    } else {
                        eprintln!(
                            "[index] dropped completion for replaced/cancelled job_id={}",
                            jid
                        );
                    }
                } else {
                    eprintln!(
                        "[index] dropped completion for replaced/cancelled job_id={}",
                        jid
                    );
                }
            }
            Err(e) => {
                let rt = tokio::runtime::Handle::current();
                rt.block_on(async {
                    let mut cur = current_job_arc.write().await;
                    if cur.as_deref() == Some(jid.as_str()) {
                        *cur = None;
                        clear_pending_scan_removals_for(&pending_removals_arc, &jid);
                    }
                    // If the job was cancelled, mark pending roots as idle/ready
                    // so the UI doesn't get stuck on "indexing" badges.
                    let mut runtime = runtime_arc.write().await;
                    for r in &walk_roots_clone {
                        if let Some(entry) = runtime.get_mut(&r.id) {
                            if entry.state == RootState::Pending
                                || entry.state == RootState::Indexing
                            {
                                entry.state = if entry.item_count > 0 {
                                    RootState::Ready
                                } else {
                                    RootState::Idle
                                };
                            }
                        }
                    }
                });
                let _ = app.emit(
                    "index:error",
                    serde_json::json!({ "job_id": jid, "error": e }),
                );
            }
        }
        jobs.remove(&jid);
    });

    Ok(job_id)
}

fn clear_pending_scan_removals_if_not(
    pending: &std::sync::Mutex<Option<(String, Vec<PendingScanRemoval>)>>,
    keep_job_id: Option<&str>,
) {
    if let Ok(mut guard) = pending.lock() {
        let should_clear = match (guard.as_ref(), keep_job_id) {
            (Some((id, _)), Some(keep)) => id.as_str() != keep,
            (Some(_), None) => true,
            (None, _) => false,
        };
        if should_clear {
            *guard = None;
        }
    }
}

fn clear_pending_scan_removals_for(
    pending: &std::sync::Mutex<Option<(String, Vec<PendingScanRemoval>)>>,
    job_id: &str,
) {
    if let Ok(mut guard) = pending.lock() {
        if guard.as_ref().is_some_and(|(id, _)| id == job_id) {
            *guard = None;
        }
    }
}

fn drain_pending_scan_removals_for(
    pending: &std::sync::Mutex<Option<(String, Vec<PendingScanRemoval>)>>,
    job_id: &str,
) -> Vec<PendingScanRemoval> {
    if let Ok(mut guard) = pending.lock() {
        if guard.as_ref().is_some_and(|(id, _)| id == job_id) {
            return guard.take().map(|(_, list)| list).unwrap_or_default();
        }
    }
    Vec::new()
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SubtreeProbeKind {
    RealDir,
    NonDir,
    NotFound,
    OtherError,
}

fn probe_path_cached(
    cache: &mut std::collections::HashMap<String, SubtreeProbeKind>,
    path: &str,
) -> SubtreeProbeKind {
    if let Some(&kind) = cache.get(path) {
        return kind;
    }
    let kind = match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_dir() => SubtreeProbeKind::RealDir,
        Ok(_) => SubtreeProbeKind::NonDir,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => SubtreeProbeKind::NotFound,
        Err(_) => SubtreeProbeKind::OtherError,
    };
    cache.insert(path.to_string(), kind);
    kind
}

/// Proper ancestors strictly between normalized `root` and normalized `path`,
/// ordered shallowest-first so ancestor symlinks/files are detected before
/// probing any deeper path beneath them.
fn proper_ancestors_between(root: &str, path: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = Path::new(path).parent();
    while let Some(parent) = cur {
        let norm = crate::index::normalize_index_path(&parent.to_string_lossy());
        if norm.is_empty() || norm == root || !crate::index::is_same_or_under_path(&norm, root) {
            break;
        }
        out.push(norm);
        cur = parent.parent();
    }
    out.reverse();
    out
}

/// Ancestor-aware filesystem reconciliation for indexed entries under
/// `dir_paths`. Walks from each matching directory root down through proper
/// ancestors before probing a leaf:
/// - If a proper ancestor (or the root for a strict descendant) is now a
///   non-directory (symlink or regular file), the descendant is removed without
///   probing through the symlink or hitting `ENOTDIR`, while the recreated
///   leaf itself is preserved.
/// - If a proper ancestor or the entry itself returns `NotFound`, the entry is
///   removed.
/// - On `PermissionDenied` or any other metadata error, probing stops and the
///   entry is conservatively preserved.
fn probe_subtree_entries_ancestor_aware(
    dir_paths: &[String],
    candidate_paths: Vec<String>,
) -> Vec<IndexRemoval> {
    let norm_roots: Vec<String> = dir_paths
        .iter()
        .map(|p| crate::index::normalize_index_path(p))
        .filter(|p| !p.is_empty())
        .collect();
    if norm_roots.is_empty() || candidate_paths.is_empty() {
        return Vec::new();
    }

    let mut cache: std::collections::HashMap<String, SubtreeProbeKind> =
        std::collections::HashMap::new();
    let mut removals = Vec::new();

    for raw_path in candidate_paths {
        let norm_p = crate::index::normalize_index_path(&raw_path);
        let Some(matching_root) = norm_roots
            .iter()
            .filter(|r| crate::index::is_same_or_under_path(&norm_p, r))
            .max_by_key(|r| r.len())
        else {
            continue;
        };

        let should_remove = if norm_p == *matching_root {
            probe_path_cached(&mut cache, &norm_p) == SubtreeProbeKind::NotFound
        } else {
            match probe_path_cached(&mut cache, matching_root) {
                SubtreeProbeKind::NotFound | SubtreeProbeKind::NonDir => true,
                SubtreeProbeKind::OtherError => false,
                SubtreeProbeKind::RealDir => {
                    let mut decided: Option<bool> = None;
                    for anc in proper_ancestors_between(matching_root, &norm_p) {
                        match probe_path_cached(&mut cache, &anc) {
                            SubtreeProbeKind::RealDir => {}
                            SubtreeProbeKind::NonDir | SubtreeProbeKind::NotFound => {
                                decided = Some(true);
                                break;
                            }
                            SubtreeProbeKind::OtherError => {
                                decided = Some(false);
                                break;
                            }
                        }
                    }
                    decided.unwrap_or_else(|| {
                        probe_path_cached(&mut cache, &norm_p) == SubtreeProbeKind::NotFound
                    })
                }
            }
        };

        if should_remove {
            removals.push(IndexRemoval {
                paths: vec![raw_path],
                is_dir: false,
            });
        }
    }

    removals
}

/// Filter pending removals captured while a scan was running against the newly
/// walked index so publication strips entries that vanished mid-scan without
/// dropping recreated or still-present paths.
fn resolve_pending_scan_removals(
    walked: &FileIndex,
    pending: &[PendingScanRemoval],
) -> Vec<IndexRemoval> {
    let mut replay = Vec::new();
    for item in pending {
        match item {
            PendingScanRemoval::Removed {
                probe_path,
                removal,
            } => match std::fs::symlink_metadata(probe_path) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    replay.push(removal.clone());
                }
                Ok(_) if removal.is_dir => {
                    // The deleted directory path now exists again (as a real
                    // directory, symlink, or regular file). Preserve the
                    // recreated leaf itself and reconcile all strict
                    // descendants with ancestor-type awareness so nested
                    // recreated symlinks/files never keep stale descendants.
                    let strict_descendants =
                        walked.collect_subtree_paths(&removal.paths, false, None);
                    replay.extend(probe_subtree_entries_ancestor_aware(
                        &removal.paths,
                        strict_descendants,
                    ));
                }
                _ => {}
            },
            PendingScanRemoval::PartialDirFailure { dir_paths, .. } => {
                // Every entry in `walked` was observed on disk by this scan;
                // reconcile entries under the partially failed directory with
                // ancestor-type awareness (preserving existing/denied entries).
                let subtree = walked.collect_subtree_paths(dir_paths, true, None);
                replay.extend(probe_subtree_entries_ancestor_aware(dir_paths, subtree));
            }
            PendingScanRemoval::RefreshRegion { .. } => {}
        }
    }
    replay
}

async fn publish_scan_result(
    state: &AppState,
    jid: &str,
    mut new_index: FileIndex,
    summary: &mut ScanComplete,
    cache_dir_override: Option<&Path>,
) -> bool {
    // Serialize against `clear_cache`, `load_cached_index`, and incremental
    // mutation reconciliation.
    // Strict lock order: publish_guard -> settings.read() (drop) ->
    // current_index_job -> index -> last_index -> root_runtime.
    let _publish_lock = state.publish_guard.lock().await;

    let (excluded, enabled_ids) = snapshot_index_policy(state).await;

    {
        let cur = state.current_index_job.read().await;
        if !matches!(cur.as_deref(), Some(active) if active == jid) {
            return false;
        }
    }

    let replaced_roots: std::collections::HashSet<String> = summary
        .per_root
        .iter()
        .filter(|r| r.error.is_none())
        .map(|r| r.root_id.clone())
        .collect();

    // Replay Cove removals, partial-dir intents, and dirty-region refreshes
    // confirmed while this scan was walking onto `new_index` before merging,
    // using the merged root table for ownership decisions so retained/unplugged
    // roots in `state.index` are neither falsely probed nor duplicated.
    let pending = drain_pending_scan_removals_for(&state.pending_scan_removals, jid);
    if !pending.is_empty() {
        let mut new_index_changed = false;

        let replay = resolve_pending_scan_removals(&new_index, &pending);
        if !replay.is_empty() {
            let report = new_index.remove_paths(&replay);
            if report.removed_total > 0 {
                new_index_changed = true;
            }
        }

        let refresh_inputs = extract_refresh_regions(&pending);
        if !refresh_inputs.is_empty() {
            let merged_roots = {
                let old_idx = state.index.read().await;
                let mut roots = std::collections::HashMap::new();
                for (id, meta) in &old_idx.roots {
                    if !replaced_roots.contains(id) {
                        roots.insert(id.clone(), meta.clone());
                    }
                }
                for (id, meta) in &new_index.roots {
                    roots.insert(id.clone(), meta.clone());
                }
                roots
            };
            let new_root_ids: std::collections::HashSet<String> =
                new_index.roots.keys().cloned().collect();
            let obs = tokio::task::spawn_blocking(move || {
                observe_refresh_regions(
                    refresh_inputs,
                    &merged_roots,
                    Some(&new_root_ids),
                    &enabled_ids,
                    &excluded,
                )
            })
            .await
            .unwrap_or_default();

            let (cur_excluded, cur_enabled) = snapshot_index_policy(state).await;
            let (removed, inserted) =
                apply_observed_refreshes(&mut new_index, &obs, &cur_enabled, &cur_excluded);
            if removed > 0 || inserted > 0 {
                new_index_changed = true;
            }
        }

        if new_index_changed {
            let tallies = new_index.root_tallies();
            let mut total_files = 0u64;
            let mut total_dirs = 0u64;
            for r in &mut summary.per_root {
                if r.error.is_none() {
                    let (files, dirs) = tallies.get(&r.root_id).copied().unwrap_or((0, 0));
                    r.files = files;
                    r.dirs = dirs;
                    r.item_count = files + dirs;
                    total_files += files;
                    total_dirs += dirs;
                }
            }
            summary.total_files = total_files;
            summary.total_dirs = total_dirs;
        }
    }

    let merged = {
        let idx = state.index.read().await;
        FileIndex::merge_replacing(&idx, new_index, &replaced_roots)
    };

    // Re-check before saving cache in case a replacement scan started while we
    // were merging/probing.
    {
        let cur = state.current_index_job.read().await;
        if !matches!(cur.as_deref(), Some(active) if active == jid) {
            return false;
        }
    }

    // Save the *merged* (and reconciled) index to cache so failed-root entries
    // persist across restarts without resurrecting entries removed mid-scan.
    let save_res = match cache_dir_override {
        Some(dir) => cache::save_cache_in_dir(dir, &merged, cache::CacheTimestamp::Now),
        None => cache::save_cache(&merged),
    };
    if let Err(e) = save_res {
        eprintln!("[cache] failed to save cache on scan publish: {e}");
    }

    // Atomic commit under current_index_job write lock (strict lock order).
    let mut cur = state.current_index_job.write().await;
    if !matches!(cur.as_deref(), Some(active) if active == jid) {
        return false;
    }

    let canonical_roots: Vec<String> = merged
        .roots
        .values()
        .map(|m| m.canonical_path.clone())
        .collect();
    {
        let mut idx = state.index.write().await;
        *idx = merged;
        if let Ok(mut gens) = state.root_scan_gen.lock() {
            for rid in &replaced_roots {
                *gens.entry(rid.clone()).or_insert(0) += 1;
            }
        }
    }

    let now_ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    {
        let mut last = state.last_index.write().await;
        *last = Some(IndexedSummary {
            roots: canonical_roots,
            timestamp: now_ts,
        });
    }
    {
        let mut runtime = state.root_runtime.write().await;
        for r in &summary.per_root {
            let entry = runtime.entry(r.root_id.clone()).or_default();
            entry.last_indexed = now_ts;
            if let Some(err) = &r.error {
                entry.state = RootState::Error;
                entry.error = Some(err.clone());
            } else {
                entry.item_count = r.item_count;
                entry.state = RootState::Ready;
                entry.error = None;
            }
        }
    }
    *cur = None;
    true
}

#[derive(Clone)]
pub struct IndexedSummary {
    pub roots: Vec<String>,
    pub timestamp: i64,
}

#[command]
pub async fn search(
    query: String,
    filters: SearchFilters,
    sort: SearchSort,
    page: Option<usize>,
    page_size: Option<usize>,
    state: State<'_, AppState>,
) -> Result<SearchPage, String> {
    let index = state.index.read().await;
    let p = page.unwrap_or(0);
    let ps = page_size.unwrap_or(200);
    let s = state.settings.read().await;
    let case_sensitive = s.case_sensitive;
    let match_path = s.match_path;
    let enabled_ids: std::collections::HashSet<String> = s
        .indexed_roots
        .iter()
        .filter(|r| r.enabled)
        .map(|r| r.id.clone())
        .collect();
    drop(s);
    Ok(crate::search::search(
        &index,
        &query,
        &filters,
        &sort,
        p,
        ps,
        case_sensitive,
        match_path,
        Some(&enabled_ids),
    ))
}

#[command]
pub async fn cancel_job(id: String, state: State<'_, AppState>) -> Result<bool, String> {
    Ok(state.jobs.cancel(&id))
}

#[command]
pub async fn get_index_stats(state: State<'_, AppState>) -> Result<IndexStats, String> {
    let index = state.index.read().await;
    let total = index.len();
    let mut files = 0usize;
    let mut dirs = 0usize;
    for i in 0..total {
        if index.is_dir(i) {
            dirs += 1;
        } else {
            files += 1;
        }
    }
    let last = state.last_index.read().await.clone();
    let (roots, indexed_at) = match last {
        Some(s) => (s.roots, s.timestamp),
        None => (Vec::new(), 0),
    };
    Ok(IndexStats {
        total,
        files,
        dirs,
        roots,
        indexed_at,
    })
}

#[command]
pub async fn get_index_scan_state(
    state: State<'_, AppState>,
) -> Result<IndexScanStateView, String> {
    let current_job_id = state.current_index_job.read().await.clone();
    let is_running = current_job_id.is_some();
    let index = state.index.read().await;
    let total = index.len();
    let mut files = 0usize;
    let mut dirs = 0usize;
    for i in 0..total {
        if index.is_dir(i) {
            dirs += 1;
        } else {
            files += 1;
        }
    }
    drop(index);
    let last = state.last_index.read().await.clone();
    let (roots, indexed_at) = match last {
        Some(s) => (s.roots, s.timestamp),
        None => (Vec::new(), 0),
    };
    let root_views = build_root_views(&state).await;
    Ok(IndexScanStateView {
        is_running,
        current_job_id,
        total,
        files,
        dirs,
        roots,
        indexed_at,
        root_views,
    })
}

async fn build_root_views(state: &State<'_, AppState>) -> Vec<IndexRootView> {
    let s = state.settings.read().await;
    let runtime = state.root_runtime.read().await;
    s.indexed_roots
        .iter()
        .map(|r| roots::make_view(r, &runtime))
        .collect()
}

// ---------- Root management commands ----------

#[command]
pub async fn get_index_roots(
    state: State<'_, AppState>,
) -> Result<Vec<IndexRootView>, String> {
    Ok(build_root_views(&state).await)
}

#[command]
pub async fn add_index_root(
    path: String,
    display_name: Option<String>,
    state: State<'_, AppState>,
) -> Result<IndexRootView, String> {
    let canonical = roots::validate_root_path(&path)?;
    let mut s = state.settings.write().await;
    if s.indexed_roots.iter().any(|r| r.path == canonical) {
        return Err(format!("Root already added: {canonical}"));
    }
    // Resolve every existing configured root to a canonical path when
    // possible so overlap detection works against real filesystem layout
    // rather than the user-typed string. A root that no longer canonicalizes
    // (unplugged drive) falls back to its stored path.
    let existing_canonical: Vec<String> = s
        .indexed_roots
        .iter()
        .map(|r| {
            dunce::canonicalize(&r.path)
                .map(|p| p.to_string_lossy().to_string())
                .unwrap_or_else(|_| r.path.clone())
        })
        .collect();
    if let Some(parent) = roots::nested_under(&canonical, &existing_canonical) {
        return Err(format!(
            "This location is already covered by indexed root: {parent}"
        ));
    }
    if let Some(child) = roots::nested_contains(&canonical, &existing_canonical) {
        return Err(format!(
            "This location contains an already indexed root: {child}"
        ));
    }
    let mut new_root = IndexRoot::from_path(canonical.clone());
    if let Some(name) = display_name {
        let trimmed = name.trim();
        if !trimmed.is_empty() {
            new_root.display_name = trimmed.to_string();
        }
    }
    s.indexed_roots.push(new_root.clone());
    let snapshot = s.clone();
    drop(s);
    crate::settings::save_settings(&snapshot)?;
    let runtime = state.root_runtime.read().await;
    Ok(roots::make_view(&new_root, &runtime))
}

#[command]
pub async fn remove_index_root(
    root_id: String,
    state: State<'_, AppState>,
) -> Result<(), String> {
    let mut s = state.settings.write().await;
    let before = s.indexed_roots.len();
    s.indexed_roots.retain(|r| r.id != root_id);
    if s.indexed_roots.len() == before {
        return Err("Root not found".to_string());
    }
    let snapshot = s.clone();
    drop(s);
    crate::settings::save_settings(&snapshot)?;
    // Drop in-memory + cached entries owned by the removed root so they
    // don't reappear in search until a rebuild. Other roots are untouched.
    let removed: std::collections::HashSet<String> =
        std::iter::once(root_id.clone()).collect();
    {
        let mut idx = state.index.write().await;
        let pruned = crate::index::FileIndex::merge_replacing(
            &idx,
            crate::index::FileIndex::default(),
            &removed,
        );
        let _ = cache::save_cache(&pruned);
        *idx = pruned;
    }
    let mut rt = state.root_runtime.write().await;
    rt.remove(&root_id);
    Ok(())
}

#[command]
pub async fn update_index_root_enabled(
    root_id: String,
    enabled: bool,
    state: State<'_, AppState>,
) -> Result<(), String> {
    let mut s = state.settings.write().await;
    let target = s.indexed_roots.iter_mut().find(|r| r.id == root_id);
    match target {
        Some(r) => r.enabled = enabled,
        None => return Err("Root not found".to_string()),
    }
    let snapshot = s.clone();
    drop(s);
    crate::settings::save_settings(&snapshot)?;
    Ok(())
}

#[command]
pub async fn detect_index_roots() -> Result<Vec<roots::DetectedRoot>, String> {
    Ok(roots::detect_drives())
}

/// OS-appropriate default root (the user's home directory). Used by the
/// frontend as a race-proof fallback so it never hardcodes a Linux path
/// like "/home" on Windows/macOS.
#[command]
pub async fn default_root() -> String {
    dirs::home_dir()
        .map(|h| h.to_string_lossy().to_string())
        .unwrap_or_else(|| if cfg!(windows) { "C:\\".to_string() } else { "/".to_string() })
}

// ---------- Disk usage ----------

#[command]
pub async fn scan_disk_usage(
    root: String,
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<String, String> {
    eprintln!("[diskusage] start command received: root={}", root);

    // Cancel any prior scan so a new scan replaces it cleanly.
    let prior = {
        let mut g = state.disk_usage_job.write().await;
        g.take()
    };
    if let Some(prev) = prior {
        state.jobs.cancel(&prev);
    }

    let (job_id, token) = state.jobs.create();
    {
        let mut g = state.disk_usage_job.write().await;
        *g = Some(job_id.clone());
    }
    let du_arc = state.disk_usage.clone();
    let scan_state = state.disk_usage_state.clone();
    let active_job = state.disk_usage_job.clone();
    let jid = job_id.clone();
    let jobs = state.jobs.clone();
    let excluded = state.settings.read().await.excluded_patterns.clone();

    // Reset the authoritative scan state up front so a frontend that polls
    // immediately after invoking sees a meaningful "starting" snapshot.
    if let Ok(mut s) = scan_state.lock() {
        s.scan_id = Some(jid.clone());
        s.status = DiskScanStatus::Scanning;
        s.phase = DiskScanPhase::Starting;
        s.engine = diskusage::engine_name().to_string();
        s.root_path = root.clone();
        s.current_path = root.clone();
        s.elapsed_ms = 0;
        s.files_scanned = 0;
        s.dirs_scanned = 0;
        s.bytes_scanned = 0;
        s.errors_count = 0;
        s.skipped_count = 0;
        s.message = "Starting scan…".to_string();
        s.final_summary = None;
    }

    std::thread::spawn(move || {
        let scan_app = app.clone();
        let scan_jid = jid.clone();
        let scan_state_clone = scan_state.clone();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            diskusage::scan_disk_usage(
                &root,
                token,
                scan_jid.clone(),
                scan_app.clone(),
                &excluded,
                scan_state_clone,
            )
        }));
        match result {
            Ok(Ok((tree, summary))) => {
                let still_active = {
                    let g = active_job.blocking_read();
                    matches!(g.as_deref(), Some(active) if active == jid.as_str())
                };
                if still_active {
                    eprintln!("[diskusage] scan completed job_id={}", jid);
                    {
                        let mut du = du_arc.blocking_write();
                        *du = Some(tree);
                    }
                    if let Ok(mut s) = scan_state.lock() {
                        if s.scan_id.as_deref() == Some(jid.as_str()) {
                            s.status = DiskScanStatus::Completed;
                            s.phase = DiskScanPhase::Done;
                            s.message = "Scan complete".to_string();
                            s.final_summary = Some(summary.clone());
                        }
                    }
                    let _ = app.emit("diskusage:complete", summary);
                } else {
                    eprintln!(
                        "[diskusage] dropped completion for replaced/cancelled job_id={}",
                        jid
                    );
                }
            }
            Ok(Err(e)) => {
                eprintln!("[diskusage] scan error job_id={} err={}", jid, e);
                if let Ok(mut s) = scan_state.lock() {
                    if matches!(s.status, DiskScanStatus::Scanning) {
                        s.status = if e == "Scan cancelled" {
                            DiskScanStatus::Cancelled
                        } else {
                            DiskScanStatus::Error
                        };
                        s.phase = DiskScanPhase::Done;
                        s.message = e.clone();
                    }
                }
                let _ = app.emit(
                    "diskusage:error",
                    serde_json::json!({ "job_id": jid, "error": e }),
                );
            }
            Err(panic) => {
                let msg = match panic.downcast_ref::<&str>() {
                    Some(s) => s.to_string(),
                    None => match panic.downcast_ref::<String>() {
                        Some(s) => s.clone(),
                        None => "scan panicked".to_string(),
                    },
                };
                eprintln!("[diskusage] panic: {msg}");
                if let Ok(mut s) = scan_state.lock() {
                    s.status = DiskScanStatus::Error;
                    s.phase = DiskScanPhase::Done;
                    s.message = format!("Scan crashed: {msg}");
                }
                let _ = app.emit(
                    "diskusage:error",
                    serde_json::json!({ "job_id": jid, "error": format!("Scan crashed: {msg}") }),
                );
            }
        }
        jobs.remove(&jid);
    });

    Ok(job_id)
}

#[command]
pub async fn cancel_disk_usage_scan(state: State<'_, AppState>) -> Result<bool, String> {
    let prior = {
        let mut g = state.disk_usage_job.write().await;
        g.take()
    };
    if let Some(id) = prior {
        eprintln!("[diskusage] cancel command received job_id={}", id);
        Ok(state.jobs.cancel(&id))
    } else {
        Ok(false)
    }
}

#[command]
pub async fn get_disk_usage_scan_state(
    state: State<'_, AppState>,
) -> Result<DiskUsageScanState, String> {
    let s = state
        .disk_usage_state
        .lock()
        .map_err(|e| format!("state lock poisoned: {e}"))?;
    Ok(s.clone())
}

#[command]
pub async fn get_disk_usage(
    path: String,
    state: State<'_, AppState>,
) -> Result<DiskUsageInfo, String> {
    let du = state.disk_usage.read().await;
    let tree = du.as_ref().ok_or("No disk usage data")?;
    tree.get_info(&path)
        .ok_or_else(|| format!("Path not found: {path}"))
}

#[command]
pub async fn preview_rename(
    paths: Vec<String>,
    rules: Vec<RenameRule>,
) -> Result<Vec<RenamePreviewItem>, String> {
    Ok(rename::preview_rename(&paths, &rules))
}

#[command]
pub async fn apply_rename(
    paths: Vec<String>,
    rules: Vec<RenameRule>,
    state: State<'_, AppState>,
) -> Result<usize, String> {
    apply_rename_in_state(paths, rules, state.inner(), None).await
}

async fn apply_rename_in_state(
    paths: Vec<String>,
    rules: Vec<RenameRule>,
    state: &AppState,
    cache_dir_override: Option<&Path>,
) -> Result<usize, String> {
    apply_rename_in_state_with(
        paths,
        rules,
        state,
        cache_dir_override,
        rename::apply_rename_outcome,
    )
    .await
}

async fn apply_rename_in_state_with<F>(
    paths: Vec<String>,
    rules: Vec<RenameRule>,
    state: &AppState,
    cache_dir_override: Option<&Path>,
    executor: F,
) -> Result<usize, String>
where
    F: FnOnce(&[RenamePreviewItem]) -> rename::ApplyRenameOutcome + Send + 'static,
{
    let (outcome, mutations) = tokio::task::spawn_blocking(move || {
        let previews = rename::preview_rename(&paths, &rules);
        let has_issues = previews
            .iter()
            .any(|p| p.status == "error" || p.status == "conflict");
        if has_issues {
            return (
                rename::ApplyRenameOutcome {
                    records: None,
                    affected_public_paths: Vec::new(),
                    error: Some("Cannot apply: there are errors or conflicts".to_string()),
                },
                Vec::new(),
            );
        }

        let mut orig_caps: std::collections::HashMap<String, LightCapturedPath> =
            std::collections::HashMap::new();
        for p in &previews {
            if p.status == "ok" && p.original_path != p.new_path {
                orig_caps
                    .entry(p.original_path.clone())
                    .or_insert_with(|| capture_lightweight_path_identity(&p.original_path));
            }
        }

        let outcome = executor(&previews);
        let mutations = build_refresh_mutations_from_paths(&outcome.affected_public_paths, &orig_caps);
        (outcome, mutations)
    })
    .await
    .map_err(|e| format!("Bulk rename task failed: {e}"))?;

    if let Some(records) = outcome.records {
        let count = records.len();
        {
            let mut history = state.rename_history.write().await;
            *history = Some(records);
        }
        if !mutations.is_empty() {
            reconcile_index_removals(state, &mutations, cache_dir_override).await;
        }
        return Ok(count);
    }

    if !mutations.is_empty() {
        reconcile_index_removals(state, &mutations, cache_dir_override).await;
    }
    Err(outcome
        .error
        .unwrap_or_else(|| "Bulk rename failed".to_string()))
}

#[command]
pub async fn undo_rename(state: State<'_, AppState>) -> Result<usize, String> {
    undo_rename_in_state(state.inner(), None).await
}

async fn undo_rename_in_state(
    state: &AppState,
    cache_dir_override: Option<&Path>,
) -> Result<usize, String> {
    let history_arc = state.rename_history.clone();
    let (count, mutations, op_err) = tokio::task::spawn_blocking(move || {
        // Hold `rename_history` across the filesystem undo steps (matching prior
        // serialization against concurrent apply/undo) and release it BEFORE index
        // reconciliation under `publish_guard`.
        let mut history = history_arc.blocking_write();
        let records = match history.take() {
            Some(r) => r,
            None => return Err("No rename to undo".to_string()),
        };
        let count = records.len();
        let mut step_caps: std::collections::HashMap<String, LightCapturedPath> =
            std::collections::HashMap::new();
        let outcome = rename::undo_rename_outcome_with(&records, |rec| {
            step_caps.insert(
                rec.renamed.clone(),
                capture_lightweight_path_identity(&rec.renamed),
            );
        });
        drop(history);

        let mut affected = Vec::with_capacity(outcome.applied.len() * 2);
        for rec in &outcome.applied {
            affected.push(rec.renamed.clone());
            affected.push(rec.original.clone());
        }
        let mutations = build_refresh_mutations_from_paths(&affected, &step_caps);
        Ok((count, mutations, outcome.error))
    })
    .await
    .map_err(|e| format!("Undo rename task failed: {e}"))??;

    if !mutations.is_empty() {
        reconcile_index_removals(state, &mutations, cache_dir_override).await;
    }

    match op_err {
        Some(err) => Err(err),
        None => Ok(count),
    }
}

#[command]
pub async fn get_settings(state: State<'_, AppState>) -> Result<Settings, String> {
    Ok(state.settings.read().await.clone())
}

#[command]
pub async fn save_settings(
    settings: Settings,
    state: State<'_, AppState>,
) -> Result<(), String> {
    crate::settings::save_settings(&settings)?;
    state
        .close_to_tray
        .store(settings.close_to_tray, std::sync::atomic::Ordering::Relaxed);
    let mut current = state.settings.write().await;
    *current = settings;
    Ok(())
}

#[command]
pub async fn get_cache_info() -> Result<Option<CacheInfo>, String> {
    Ok(cache::get_cache_info())
}

/// Outcome of a `load_cached_index` call. The frontend uses the discriminator
/// to decide whether Search is now ready, should remain idle, or should keep
/// showing the existing indexing state. A skipped load never replaces
/// `state.index`, so an active scan's eventual merge cannot be clobbered.
#[derive(Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum LoadCachedIndexResponse {
    Loaded { info: CacheInfo },
    SkippedIndexing,
    SkippedEmpty,
}

#[command]
pub async fn load_cached_index(
    state: State<'_, AppState>,
) -> Result<LoadCachedIndexResponse, String> {
    // Fast-path: refuse to overwrite `state.index` while a scan is in
    // flight. The frontend has its own gate, but on reload/HMR the
    // frontend can be idle while the backend is still indexing — only the
    // backend can answer reliably. Authoritative re-check happens under
    // `publish_guard` below.
    {
        let cur = state.current_index_job.read().await;
        if cur.is_some() {
            return Ok(LoadCachedIndexResponse::SkippedIndexing);
        }
    }

    // Restrict the loaded index to entries owned by currently-configured,
    // currently-enabled roots. A root that was removed (intentional delete)
    // or disabled (excluded from active search) doesn't get its old cached
    // entries surfaced after restart.
    let enabled_ids: std::collections::HashSet<String> = {
        let s = state.settings.read().await;
        s.indexed_roots
            .iter()
            .filter(|r| r.enabled)
            .map(|r| r.id.clone())
            .collect()
    };

    // Serialize against `clear_cache` (and the worker's publish path) for
    // the entire cache-read + in-memory commit window. Without this,
    // `clear_cache` could fire between our cache read and our state
    // mutation, deleting the file and wiping memory — and we would then
    // resurrect the just-cleared cache-derived state into memory, undoing
    // the user's clear.
    //
    // Lock order: publish_guard -> current_index_job -> index -> last_index
    // -> root_runtime. `clear_cache` and the worker publish path acquire
    // these in the same order, so there is no acquisition cycle.
    // `start_scan` does not take `publish_guard` (only an atomic swap of
    // `current_index_job`), so holding it here cannot stall scan
    // publication.
    let _publish_lock = state.publish_guard.lock().await;

    let (info, index) = cache::load_cache(Some(&enabled_ids))?;

    // Root filter wiped every root and entry (cache exists but no enabled root
    // matches any cached root_id). Don't flip state.index to an empty index —
    // leave the in-memory index untouched and tell the caller it was a no-op.
    // A previously indexed enabled root whose entries were all removed retains
    // its `RootMeta` so later incremental insertions remain eligible.
    if index.len() == 0 && index.roots.is_empty() {
        return Ok(LoadCachedIndexResponse::SkippedEmpty);
    }

    // Precompute per-root runtime hydration BEFORE acquiring the
    // `current_index_job` commit guard. `Path::exists` is a filesystem
    // probe that can stall for seconds on removable/network FS; keeping
    // it outside the commit guard preserves the original "don't block
    // start_scan publication on a slow probe" behavior. We're still under
    // `publish_guard`, which only blocks `clear_cache` and the worker —
    // `start_scan` is unaffected.
    let now = info.timestamp;
    let cached_by_id: std::collections::HashMap<String, u64> = info
        .root_meta
        .iter()
        .map(|m| (m.id.clone(), m.item_count))
        .collect();
    struct RootHydration {
        id: String,
        item_count: u64,
        reachable: bool,
    }
    let hydrations: Vec<RootHydration> = {
        let s = state.settings.read().await;
        s.indexed_roots
            .iter()
            .filter(|r| r.enabled)
            .filter_map(|r| {
                let count = *cached_by_id.get(&r.id)?;
                // Filesystem probe — kept OUTSIDE the commit guard.
                let reachable = Path::new(&r.path).exists();
                Some(RootHydration {
                    id: r.id.clone(),
                    item_count: count,
                    reachable,
                })
            })
            .collect()
    };

    // Atomic commit: hold `current_index_job` write across the re-check
    // and every state mutation below so a concurrent `start_scan` cannot
    // record a new job between our check and `*idx = index`. The guarded
    // section is strictly fast in-memory work — every disk/IO probe has
    // already happened above, so this hold is short.
    let cur_guard = state.current_index_job.write().await;
    if cur_guard.is_some() {
        return Ok(LoadCachedIndexResponse::SkippedIndexing);
    }
    {
        let mut idx = state.index.write().await;
        *idx = index;
    }
    {
        let mut last = state.last_index.write().await;
        *last = Some(IndexedSummary {
            roots: info.roots.clone(),
            timestamp: info.timestamp,
        });
    }
    {
        let mut runtime = state.root_runtime.write().await;
        for h in &hydrations {
            let entry = runtime.entry(h.id.clone()).or_default();
            entry.last_indexed = now;
            entry.item_count = h.item_count;
            if h.reachable {
                entry.state = RootState::Ready;
                entry.error = None;
            } else {
                entry.state = RootState::Missing;
                entry.error = Some("Path not accessible".to_string());
            }
        }
    }
    drop(cur_guard);
    drop(_publish_lock);
    Ok(LoadCachedIndexResponse::Loaded { info })
}

#[command]
pub async fn clear_cache(state: State<'_, AppState>) -> Result<(), String> {
    // Serialize against the worker's publish/save critical section. Without
    // this, a worker that already passed its `still_active` re-check could
    // call `cache::save_cache` AFTER we delete the cache file below, leaving
    // stale data on disk that startup hydration would resurrect on the next
    // launch. Holding `publish_guard` for the whole wipe (cancel job +
    // delete file + clear in-memory) makes the two paths mutually exclusive.
    let _publish_lock = state.publish_guard.lock().await;

    // Cancel any in-flight indexing FIRST. Without this, a scan that's
    // about to finish would later see itself as the active job, save a
    // freshly merged index back to disk, and overwrite the runtime
    // FileIndex — silently resurrecting the data the user just cleared.
    // Take the active slot to None so the worker's `still_active` check
    // (re-validated under `index.write` below) fails, and cancel the
    // CancellationToken so anything still walking exits early.
    //
    // Lock order: publish_guard -> current_index_job -> index -> last_index
    // -> root_runtime. The worker takes publish_guard before any of the
    // other locks too, so there is no acquisition cycle.
    let cancelled = {
        let mut g = state.current_index_job.write().await;
        g.take()
    };
    clear_pending_scan_removals_if_not(&state.pending_scan_removals, None);
    if let Some(prev) = &cancelled {
        state.jobs.cancel(prev);
    }
    cache::clear_cache()?;
    // Drop the in-memory index too. Without this, Search/Disk Usage keep
    // serving the previously-loaded entries until restart even though the
    // on-disk cache is gone — the persistence is wiped but the runtime
    // copy lives on, and the two views disagree.
    {
        let mut idx = state.index.write().await;
        *idx = crate::index::FileIndex::default();
    }
    {
        let mut last = state.last_index.write().await;
        *last = None;
    }
    let mut runtime = state.root_runtime.write().await;
    for entry in runtime.values_mut() {
        entry.state = RootState::Idle;
        entry.item_count = 0;
        entry.last_indexed = 0;
        entry.error = None;
    }
    Ok(())
}

/// Sink for the webview's own diagnostics.
///
/// The devtools console is unreachable in a packaged build started from a
/// desktop launcher, so the UI forwards its log lines here and they land in the
/// same file as the backend's — which is the only way to tell "the handler never
/// fired" apart from "the command never arrived".
#[command]
pub async fn log_frontend(source: String, message: String) -> Result<(), String> {
    crate::logging::log_line(&format!("ui:{source}"), &message);
    Ok(())
}

#[command]
pub async fn open_path(path: String) -> Result<(), String> {
    eprintln!("[open_path] requested {path:?}");
    let p = Path::new(&path);
    if !p.exists() {
        eprintln!("[open_path] does not exist on disk: {path}");
        return Err(format!(
            "File not found on disk: {path}\nThe index may be stale or the drive may be disconnected."
        ));
    }
    // Open the EXACT selected path. Canonicalization would silently swap a
    // symlinked search result for its target, which violates "open the path
    // the user actually picked". Canonical form is computed only as a
    // diagnostic breadcrumb in logs.
    match dunce::canonicalize(p) {
        Ok(c) => eprintln!(
            "[open_path] opening exact={path:?} (canonical={:?})",
            c.to_string_lossy()
        ),
        Err(_) => eprintln!("[open_path] opening exact={path:?}"),
    }
    let open_target = path.clone();
    let r = tokio::task::spawn_blocking(move || spawn_open(&open_target))
        .await
        .map_err(|e| format!("desktop opener task failed: {e}"))?;
    match &r {
        Ok(()) => eprintln!("[open_path] spawn ok for {path:?}"),
        Err(e) => eprintln!("[open_path] spawn err for {path:?}: {e}"),
    }
    r
}

#[command]
pub async fn reveal_in_folder(path: String) -> Result<(), String> {
    eprintln!("[reveal_in_folder] requested {path:?}");
    let p = Path::new(&path);
    if !p.exists() {
        eprintln!("[reveal_in_folder] does not exist on disk: {path}");
        return Err(format!(
            "Path not found on disk: {path}\nThe index may be stale or the drive may be disconnected."
        ));
    }
    let target_path = if p.is_file() {
        p.parent().map(|x| x.to_path_buf()).unwrap_or_else(|| p.to_path_buf())
    } else {
        p.to_path_buf()
    };
    let target = target_path.to_string_lossy().to_string();
    let canonical = dunce::canonicalize(&target_path)
        .map(|c| c.to_string_lossy().to_string())
        .unwrap_or_else(|_| target.clone());
    eprintln!("[reveal_in_folder] opening canonical={canonical:?} (input={path:?})");
    let r = tokio::task::spawn_blocking(move || spawn_open(&canonical))
        .await
        .map_err(|e| format!("desktop opener task failed: {e}"))?;
    if let Err(e) = &r {
        eprintln!("[reveal_in_folder] spawn err: {e}");
    }
    r
}

/// Hand a path off to the OS shell to "open" it.
///
/// On Linux/macOS the path is forwarded as a single argv element to
/// `xdg-open` / `open` — never shell-concatenated, so spaces, parentheses,
/// dashes, Unicode, and shell metacharacters all round-trip verbatim. On
/// Linux the helper is moved into a fresh process group with stdio
/// redirected to /dev/null; without that, the grandchild (mpv, dolphin,
/// etc.) inherits Tauri's pipes and process group, which is the failure
/// mode that shows as "the app flashes open then closes immediately".
///
/// On Windows the path goes straight through `ShellExecuteW` (Win32) so
/// `cmd.exe` never sees it — that closes the metacharacter-injection hole
/// that `cmd /C start "" <path>` left open.
#[cfg(target_os = "linux")]
fn spawn_open(target: &str) -> Result<(), String> {
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};
    let mut cmd = Command::new("xdg-open");
    cmd.arg(target)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0);
    clean_appimage_env(&mut cmd);

    let child = cmd
        .spawn()
        .map_err(|e| format!("xdg-open failed for {target:?}: {e}"))?;
    wait_for_linux_launcher(child, target)
}

#[cfg(target_os = "linux")]
fn clean_appimage_env(cmd: &mut std::process::Command) {
    if std::env::var_os("APPIMAGE").is_none() {
        return;
    }

    for key in [
        "LD_LIBRARY_PATH",
        "LD_PRELOAD",
        "PYTHONPATH",
        "GTK_DATA_PREFIX",
        "GTK_THEME",
        "GDK_BACKEND",
        "GSETTINGS_SCHEMA_DIR",
        "GTK_EXE_PREFIX",
        "GTK_IM_MODULE_FILE",
        "GDK_PIXBUF_MODULE_FILE",
        "GDK_PIXBUF_MODULEDIR",
        "GIO_EXTRA_MODULES",
    ] {
        restore_or_remove_env(cmd, key);
    }

    let appdir = std::env::var_os("APPDIR").map(std::path::PathBuf::from);
    for key in ["XDG_DATA_DIRS", "GTK_PATH"] {
        let original_key = format!("APPIMAGE_ORIGINAL_{key}");
        if let Some(original) = std::env::var_os(original_key) {
            cmd.env(key, original);
        } else if let (Some(value), Some(appdir)) = (std::env::var_os(key), appdir.as_deref()) {
            match without_appdir_paths(&value, appdir) {
                Some(clean) if !clean.is_empty() => {
                    cmd.env(key, clean);
                }
                _ => {
                    cmd.env_remove(key);
                }
            }
        } else {
            cmd.env_remove(key);
        }
    }

    for key in ["APPIMAGE", "APPDIR", "APPIMAGE_GTK_THEME"] {
        cmd.env_remove(key);
    }
}

#[cfg(target_os = "linux")]
fn restore_or_remove_env(cmd: &mut std::process::Command, key: &str) {
    if let Some(original) = std::env::var_os(format!("APPIMAGE_ORIGINAL_{key}")) {
        cmd.env(key, original);
    } else {
        cmd.env_remove(key);
    }
}

#[cfg(target_os = "linux")]
fn without_appdir_paths(
    value: &std::ffi::OsStr,
    appdir: &std::path::Path,
) -> Option<std::ffi::OsString> {
    std::env::join_paths(std::env::split_paths(value).filter(|entry| !entry.starts_with(appdir)))
        .ok()
}

#[cfg(target_os = "linux")]
fn wait_for_linux_launcher(mut child: std::process::Child, target: &str) -> Result<(), String> {
    use std::time::{Duration, Instant};

    let deadline = Instant::now() + Duration::from_millis(750);
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => return Ok(()),
            Ok(Some(status)) => {
                return Err(format!("xdg-open failed for {target:?} with {status}"));
            }
            Err(e) => return Err(format!("could not monitor xdg-open for {target:?}: {e}")),
            Ok(None) if Instant::now() >= deadline => {
                std::thread::spawn(move || {
                    let _ = child.wait();
                });
                return Ok(());
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(25)),
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
mod linux_open_tests {
    use super::{wait_for_linux_launcher, without_appdir_paths};
    use std::ffi::OsStr;
    use std::path::Path;
    use std::process::Command;

    #[test]
    fn removes_only_appimage_entries_from_search_paths() {
        let clean = without_appdir_paths(
            OsStr::new("/tmp/.mount_Cove/usr/share:/usr/share:/home/user/.local/share"),
            Path::new("/tmp/.mount_Cove"),
        )
        .unwrap();

        assert_eq!(clean, OsStr::new("/usr/share:/home/user/.local/share"));
    }

    #[test]
    fn reports_an_immediate_launcher_failure() {
        let child = Command::new("sh").args(["-c", "exit 17"]).spawn().unwrap();

        let error = wait_for_linux_launcher(child, "/tmp/example").unwrap_err();
        assert!(error.contains("exit status: 17"), "{error}");
    }

    #[test]
    fn accepts_a_successful_launcher_handoff() {
        let child = Command::new("sh").args(["-c", "exit 0"]).spawn().unwrap();

        assert!(wait_for_linux_launcher(child, "/tmp/example").is_ok());
    }
}

#[cfg(target_os = "macos")]
fn spawn_open(target: &str) -> Result<(), String> {
    use std::process::{Command, Stdio};
    Command::new("open")
        .arg(target)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("open failed for {target:?}: {e}"))
}

#[cfg(target_os = "windows")]
fn spawn_open(target: &str) -> Result<(), String> {
    // Avoid cmd.exe / `start`: cmd parses shell metacharacters (`&`, `|`,
    // `^`, etc.) in the command line even when args are passed as separate
    // argv elements, so a crafted filename could chain commands. Use the
    // Win32 shell API directly — it takes a single wide-string path and
    // never invokes a shell parser.
    use std::ffi::OsStr;
    use std::iter::once;
    use std::os::windows::ffi::OsStrExt;
    use std::ptr;
    use windows_sys::Win32::UI::Shell::ShellExecuteW;
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

    let wide_path: Vec<u16> = OsStr::new(target).encode_wide().chain(once(0)).collect();
    let verb: Vec<u16> = OsStr::new("open").encode_wide().chain(once(0)).collect();

    // SAFETY: pointers reference NUL-terminated wide strings owned by
    // local Vecs that outlive the call. ShellExecuteW does not retain them.
    let hinstance = unsafe {
        ShellExecuteW(
            ptr::null_mut(),
            verb.as_ptr(),
            wide_path.as_ptr(),
            ptr::null(),
            ptr::null(),
            SW_SHOWNORMAL,
        )
    };

    // Per Win32 docs, ShellExecuteW returns > 32 on success; <= 32 encodes
    // an error code (e.g. SE_ERR_FNF, SE_ERR_NOASSOC).
    let code = hinstance as isize;
    if code > 32 {
        Ok(())
    } else {
        Err(format!("ShellExecuteW failed for {target:?}: code {code}"))
    }
}

/// Re-walk a single directory subtree from the live filesystem and return the
/// same DiskUsageInfo shape as the initial scan — recursive sizes, extensions,
/// and largest_files included. Used after mutations (copy/move/trash/rename)
/// so the table, treemap, and side panels can refresh without a full rescan.
#[command]
pub async fn rescan_disk_dir(
    path: String,
    state: State<'_, AppState>,
) -> Result<DiskUsageInfo, String> {
    use tokio_util::sync::CancellationToken;
    let dir = Path::new(&path);
    if !dir.is_dir() {
        return Err(format!("Not a directory: {}", path));
    }
    let excluded = state.settings.read().await.excluded_patterns.clone();
    let path_owned = path.clone();
    let tree = tokio::task::spawn_blocking(move || {
        let token = CancellationToken::new();
        diskusage::scan_disk_usage_inner(&path_owned, token, &excluded, |_| {})
            .map(|(tree, _, _)| tree)
    })
    .await
    .map_err(|e| format!("Rescan task failed: {e}"))??;
    tree.get_info(&path)
        .ok_or_else(|| format!("Path not found after rescan: {path}"))
}

// ---------- File operations (Search & Disk Usage context menus) ----------

#[derive(Clone, Debug)]
struct LightCapturedPath {
    probe_path: String,
    candidates: Vec<String>,
    pre_existed: bool,
    pre_is_dir: bool,
}

impl LightCapturedPath {
    fn into_refresh_region(self) -> PendingScanRemoval {
        PendingScanRemoval::RefreshRegion {
            probe_path: self.probe_path,
            candidates: self.candidates,
            is_dir: self.pre_is_dir,
        }
    }
}

#[derive(Clone, Debug)]
struct CapturedPath {
    probe_path: String,
    candidates: Vec<String>,
    pre_existed: bool,
    pre_is_dir: bool,
    /// For real directories, indexed strict descendants whose pre-operation
    /// `symlink_metadata` returned `Ok(_)`. Used on partial directory failure
    /// so entries already absent or inaccessible before the operation are not
    /// mistakenly removed.
    pre_existing_subtree: Vec<String>,
    /// Per-root scan publication generations observed atomically alongside
    /// `pre_existing_subtree`, so reconciliation detects any scan that
    /// published between capture and reconciliation.
    pre_root_gens: std::collections::HashMap<String, u64>,
}

/// Resolve normalized raw, absolute, and parent-canonicalized path candidates
/// without dereferencing a leaf symlink or lexically collapsing `..`.
/// Returns `(abs_probe_path, parent_canonical_or_abs_path, candidates)`.
fn resolve_path_candidates(raw: &str) -> (String, String, Vec<String>) {
    let norm_raw = crate::index::normalize_index_path(raw);
    let last_is_normal = matches!(
        Path::new(&norm_raw).components().next_back(),
        Some(Component::Normal(_))
    );

    if !last_is_normal {
        let candidates = if norm_raw.is_empty() {
            Vec::new()
        } else {
            vec![norm_raw.clone()]
        };
        let canon = if norm_raw.is_empty() {
            raw.to_string()
        } else {
            norm_raw
        };
        return (raw.to_string(), canon, candidates);
    }

    let abs_path = if Path::new(&norm_raw).is_absolute() {
        PathBuf::from(&norm_raw)
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(&norm_raw))
            .unwrap_or_else(|_| PathBuf::from(&norm_raw))
    };
    let abs_probe = abs_path.to_string_lossy().into_owned();
    let norm_abs = crate::index::normalize_index_path(&abs_probe);

    let mut candidates = Vec::new();
    if !norm_raw.is_empty() {
        candidates.push(norm_raw);
    }
    if !norm_abs.is_empty() && !candidates.iter().any(|c| c == &norm_abs) {
        candidates.push(norm_abs.clone());
    }

    let mut preferred_canon = if norm_abs.is_empty() {
        abs_probe.clone()
    } else {
        norm_abs
    };
    if let (Some(parent), Some(leaf)) = (abs_path.parent(), abs_path.file_name()) {
        if !parent.as_os_str().is_empty() {
            if let Ok(canon_parent) = dunce::canonicalize(parent) {
                let canon_str = crate::index::normalize_index_path(
                    &canon_parent.join(leaf).to_string_lossy(),
                );
                if !canon_str.is_empty() {
                    if !candidates.iter().any(|c| c == &canon_str) {
                        candidates.push(canon_str.clone());
                    }
                    preferred_canon = canon_str;
                }
            }
        }
    }

    (abs_probe, preferred_canon, candidates)
}

fn capture_lightweight_path_identity(raw: &str) -> LightCapturedPath {
    let (probe_path, _, candidates) = resolve_path_candidates(raw);
    let meta = std::fs::symlink_metadata(&probe_path);
    let pre_existed = meta.is_ok();
    let pre_is_dir = meta.as_ref().map(|m| m.file_type().is_dir()).unwrap_or(false);
    LightCapturedPath {
        probe_path,
        candidates,
        pre_existed,
        pre_is_dir,
    }
}

fn make_refresh_region_for_path(raw: &str, is_dir: bool) -> PendingScanRemoval {
    let (_, preferred_canon, candidates) = resolve_path_candidates(raw);
    PendingScanRemoval::RefreshRegion {
        probe_path: preferred_canon,
        candidates,
        is_dir,
    }
}

fn build_refresh_mutations_from_paths(
    paths: &[String],
    pre_caps: &std::collections::HashMap<String, LightCapturedPath>,
) -> Vec<PendingScanRemoval> {
    let mut out = Vec::with_capacity(paths.len());
    for path in paths {
        if let Some(cap) = pre_caps.get(path) {
            out.push(cap.clone().into_refresh_region());
        } else {
            out.push(make_refresh_region_for_path(path, true));
        }
    }
    out
}

/// Capture a path's pre-operation identity without dereferencing a leaf
/// symlink or lexically collapsing `..`. Used to distinguish real directories
/// from symlinks and to match canonicalized `FileIndex` roots when a caller
/// passes a relative or ancestor-symlinked path.
fn capture_path_identity(
    raw: &str,
    index: &tokio::sync::RwLock<FileIndex>,
    root_scan_gen: &std::sync::Mutex<std::collections::HashMap<String, u64>>,
) -> CapturedPath {
    let light = capture_lightweight_path_identity(raw);

    let (pre_root_gens, indexed) =
        if light.pre_existed && light.pre_is_dir && !light.candidates.is_empty() {
            let idx = index.blocking_read();
            let gens = root_scan_gen
                .lock()
                .map(|g| g.clone())
                .unwrap_or_default();
            let indexed = idx.collect_subtree_paths(&light.candidates, false, None);
            (gens, indexed)
        } else {
            (std::collections::HashMap::new(), Vec::new())
        };
    let pre_existing_subtree = indexed
        .into_iter()
        .filter(|p| std::fs::symlink_metadata(p).is_ok())
        .collect();

    CapturedPath {
        probe_path: light.probe_path,
        candidates: light.candidates,
        pre_existed: light.pre_existed,
        pre_is_dir: light.pre_is_dir,
        pre_existing_subtree,
        pre_root_gens,
    }
}

#[derive(Clone, Debug)]
struct RefreshRegionInput {
    probe_path: String,
    candidates: Vec<String>,
    is_dir: bool,
}

#[derive(Clone, Debug)]
struct TaggedRemoval {
    removal: IndexRemoval,
    /// When `Some(owner_id)`, this removal is a pre-upsert replacement for an
    /// entry about to be inserted under `owner_id`, and should be skipped if
    /// `owner_id` was concurrently removed or disabled before applying.
    only_if_owner_valid: Option<String>,
}

#[derive(Clone, Debug)]
struct ScopedWalkRemoval {
    removal: TaggedRemoval,
    preserve_descendants_of: Vec<String>,
    preserve_subtrees: Vec<String>,
}

#[derive(Default, Debug)]
struct ObservedRefreshes {
    /// Broad directory-replacement removals produced before inserting a walked
    /// directory subtree. Each carries only its own walk's preservation masks
    /// so an incomplete walk on one directory never suppresses an unrelated or
    /// independently confirmed removal.
    walk_removals: Vec<ScopedWalkRemoval>,
    /// Independently confirmed removals (direct `NotFound` probe, direct
    /// excluded/staging probe, retained-root dedup strip, or directly probed
    /// non-directory replacement). Never suppressed by walk-preservation masks.
    confirmed_removals: Vec<TaggedRemoval>,
    insertions: Vec<(String, walker::WalkedEntry)>,
}

async fn snapshot_index_policy(
    state: &AppState,
) -> (Vec<String>, std::collections::HashSet<String>) {
    let s = state.settings.read().await;
    let excluded = s.excluded_patterns.clone();
    let enabled_ids = s
        .indexed_roots
        .iter()
        .filter(|r| r.enabled)
        .map(|r| r.id.clone())
        .collect();
    (excluded, enabled_ids)
}

fn extract_refresh_regions(items: &[PendingScanRemoval]) -> Vec<RefreshRegionInput> {
    items
        .iter()
        .filter_map(|item| match item {
            PendingScanRemoval::RefreshRegion {
                probe_path,
                candidates,
                is_dir,
            } => Some(RefreshRegionInput {
                probe_path: probe_path.clone(),
                candidates: candidates.clone(),
                is_dir: *is_dir,
            }),
            _ => None,
        })
        .collect()
}

/// Resolve the single winning eligible root for `canon_path`, matching
/// `walker::walk_directories` overlap rules:
/// 1. Filter to roots present in `roots` (`FileIndex::roots`) AND enabled.
/// 2. Match along strict path-component boundaries against `canonical_path`.
/// 3. Pick the shallowest canonical root (fewest components, then lexicographic
///    canonical path, then root id).
fn resolve_eligible_owner(
    canon_path: &str,
    roots: &std::collections::HashMap<String, crate::index::RootMeta>,
    enabled_ids: &std::collections::HashSet<String>,
) -> Option<String> {
    let norm_path = crate::index::normalize_index_path(canon_path);
    if norm_path.is_empty() {
        return None;
    }
    roots
        .values()
        .filter(|meta| enabled_ids.contains(&meta.id))
        .filter_map(|meta| {
            let norm_root = crate::index::normalize_index_path(&meta.canonical_path);
            if norm_root.is_empty() || !crate::index::is_same_or_under_path(&norm_path, &norm_root)
            {
                return None;
            }
            let depth = Path::new(&norm_root).components().count();
            Some((depth, norm_root, meta.id.as_str()))
        })
        .min_by(|a, b| {
            a.0.cmp(&b.0)
                .then_with(|| a.1.cmp(&b.1))
                .then_with(|| a.2.cmp(b.2))
        })
        .map(|(_, _, id)| id.to_string())
}

/// Observe current public filesystem state for a deduplicated, coalesced set
/// of dirty `RefreshRegionInput`s. Runs in `spawn_blocking` while holding
/// `publish_guard` (and WITHOUT holding `index`/`settings` locks).
///
/// - `NotFound` -> removes stale entries (respecting `is_dir`).
/// - Non-`NotFound` metadata error -> conservative no-op (never erases valid rows).
/// - Excluded or Cove staging wrapper -> strips stale rows without inserting.
/// - Eligible file/symlink -> replaces stale row/former-dir subtree across roots
///   and inserts a single fresh entry under the winning eligible owner.
/// - Eligible real directory -> walks with `walker::walk_subtree_entries`,
///   replaces stale subtree across roots while preserving existing entries under
///   unreadable directories/entries, and inserts deduplicated fresh entries.
fn observe_refresh_regions(
    inputs: Vec<RefreshRegionInput>,
    roots: &std::collections::HashMap<String, crate::index::RootMeta>,
    allowed_insert_roots: Option<&std::collections::HashSet<String>>,
    enabled_ids: &std::collections::HashSet<String>,
    excluded: &[String],
) -> ObservedRefreshes {
    if inputs.is_empty() {
        return ObservedRefreshes::default();
    }

    struct DedupRegion {
        probe_path: String,
        candidates: Vec<String>,
        is_dir: bool,
    }

    let mut dedup: std::collections::HashMap<String, DedupRegion> =
        std::collections::HashMap::new();
    let mut order: Vec<String> = Vec::new();
    for input in inputs {
        let (_, obs_canon, obs_cands) = resolve_path_candidates(&input.probe_path);
        let key = crate::index::normalize_index_path(&obs_canon);
        if key.is_empty() {
            continue;
        }
        if let Some(existing) = dedup.get_mut(&key) {
            existing.is_dir |= input.is_dir;
            for c in input.candidates.into_iter().chain(obs_cands) {
                if !c.is_empty() && !existing.candidates.iter().any(|e| e == &c) {
                    existing.candidates.push(c);
                }
            }
        } else {
            let mut candidates = Vec::new();
            for c in input.candidates.into_iter().chain(obs_cands) {
                if !c.is_empty() && !candidates.iter().any(|e| e == &c) {
                    candidates.push(c);
                }
            }
            if !candidates.iter().any(|e| e == &key) {
                candidates.push(key.clone());
            }
            dedup.insert(
                key.clone(),
                DedupRegion {
                    probe_path: key.clone(),
                    candidates,
                    is_dir: input.is_dir,
                },
            );
            order.push(key);
        }
    }

    struct InsertCandidate {
        probe_path: String,
        candidates: Vec<String>,
        owner_id: String,
        is_dir: bool,
        meta: std::fs::Metadata,
    }

    let mut out = ObservedRefreshes::default();
    let mut insert_candidates: Vec<InsertCandidate> = Vec::new();

    for key in order {
        let Some(region) = dedup.remove(&key) else {
            continue;
        };
        match std::fs::symlink_metadata(&region.probe_path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                out.confirmed_removals.push(TaggedRemoval {
                    removal: IndexRemoval {
                        paths: region.candidates,
                        is_dir: region.is_dir,
                    },
                    only_if_owner_valid: None,
                });
            }
            Err(_) => {
                // PermissionDenied or other metadata error: never assume absence.
            }
            Ok(meta) => {
                let path = Path::new(&region.probe_path);
                if walker::is_excluded_or_staging(path, excluded) {
                    out.confirmed_removals.push(TaggedRemoval {
                        removal: IndexRemoval {
                            paths: region.candidates,
                            is_dir: true,
                        },
                        only_if_owner_valid: None,
                    });
                    continue;
                }
                let Some(owner_id) = resolve_eligible_owner(&region.probe_path, roots, enabled_ids)
                else {
                    // Outside all enabled indexed roots (or inside a disabled root):
                    // do not expand scope and do not destructively alter disabled rows.
                    continue;
                };
                if allowed_insert_roots.is_some_and(|allowed| !allowed.contains(&owner_id)) {
                    // During scan publication replay, this region is owned by a
                    // retained root already reconciled live in `state.index`;
                    // strip any duplicate row walked by a replaced root in
                    // `new_index` without inserting a duplicate.
                    out.confirmed_removals.push(TaggedRemoval {
                        removal: IndexRemoval {
                            paths: region.candidates,
                            is_dir: true,
                        },
                        only_if_owner_valid: None,
                    });
                    continue;
                }
                insert_candidates.push(InsertCandidate {
                    probe_path: region.probe_path,
                    candidates: region.candidates,
                    owner_id,
                    is_dir: meta.file_type().is_dir(),
                    meta,
                });
            }
        }
    }

    // Coalesce overlapping destinations shallowest-first so a parent directory
    // walk and a child refresh never produce duplicate entries.
    insert_candidates.sort_by(|a, b| {
        let da = Path::new(&a.probe_path).components().count();
        let db = Path::new(&b.probe_path).components().count();
        da.cmp(&db).then_with(|| a.probe_path.cmp(&b.probe_path))
    });

    struct WalkedDirCoverage {
        dir_norm: String,
        owner_id: String,
        failed_dirs: Vec<String>,
        failed_subtrees: Vec<String>,
    }

    let mut walked_dirs: Vec<WalkedDirCoverage> = Vec::new();
    let mut raw_insertions: Vec<(String, walker::WalkedEntry)> = Vec::new();

    for cand in insert_candidates {
        if let Some(cov) = walked_dirs.iter().find(|cov| {
            cov.owner_id == cand.owner_id
                && crate::index::is_same_or_under_path(&cand.probe_path, &cov.dir_norm)
                && !cov
                    .failed_dirs
                    .iter()
                    .any(|fd| crate::index::is_same_or_under_path(&cand.probe_path, fd))
                && !cov
                    .failed_subtrees
                    .iter()
                    .any(|fs| crate::index::is_same_or_under_path(&cand.probe_path, fs))
        }) {
            // Still ensure any alias candidates for this child are cleaned up,
            // scoped to the covering walk's preservation masks so unreadable
            // descendants beneath `cand` remain protected.
            out.walk_removals.push(ScopedWalkRemoval {
                removal: TaggedRemoval {
                    removal: IndexRemoval {
                        paths: cand.candidates,
                        is_dir: true,
                    },
                    only_if_owner_valid: Some(cand.owner_id),
                },
                preserve_descendants_of: cov.failed_dirs.clone(),
                preserve_subtrees: cov.failed_subtrees.clone(),
            });
            continue;
        }

        if !cand.is_dir {
            let p = Path::new(&cand.probe_path);
            let (size, mtime) = walker::path_size_mtime(p, &cand.meta);
            let name = p
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            let parent = p
                .parent()
                .map(|par| par.to_string_lossy().into_owned())
                .unwrap_or_default();
            out.confirmed_removals.push(TaggedRemoval {
                removal: IndexRemoval {
                    paths: cand.candidates,
                    is_dir: true,
                },
                only_if_owner_valid: Some(cand.owner_id.clone()),
            });
            raw_insertions.push((
                cand.owner_id,
                walker::WalkedEntry {
                    parent,
                    name,
                    size,
                    mtime,
                    is_dir: false,
                },
            ));
        } else {
            let walk = walker::walk_subtree_entries(Path::new(&cand.probe_path), excluded);
            if walk
                .failed_subtrees
                .iter()
                .any(|f| f == &cand.probe_path)
            {
                // Root metadata errored between probe and walk: preserve existing rows.
                continue;
            }
            out.walk_removals.push(ScopedWalkRemoval {
                removal: TaggedRemoval {
                    removal: IndexRemoval {
                        paths: cand.candidates,
                        is_dir: true,
                    },
                    only_if_owner_valid: Some(cand.owner_id.clone()),
                },
                preserve_descendants_of: walk.failed_dirs.clone(),
                preserve_subtrees: walk.failed_subtrees.clone(),
            });
            for entry in walk.entries {
                raw_insertions.push((cand.owner_id.clone(), entry));
            }
            walked_dirs.push(WalkedDirCoverage {
                dir_norm: cand.probe_path,
                owner_id: cand.owner_id,
                failed_dirs: walk.failed_dirs,
                failed_subtrees: walk.failed_subtrees,
            });
        }
    }

    // Final deduplication by normalized full path guarantees no single
    // reconciliation pass can ever insert duplicate entries.
    let mut seen_full: std::collections::HashSet<String> = std::collections::HashSet::new();
    for (owner_id, entry) in raw_insertions {
        let full = crate::index::normalize_index_path(&crate::index::join_path(
            &entry.parent,
            &entry.name,
        ));
        if !full.is_empty() && seen_full.insert(full) {
            out.insertions.push((owner_id, entry));
        }
    }

    out
}

/// Apply observed dirty-region removals and insertions to `index`, revalidating
/// root presence, enabled status, and exclusion policy so concurrent settings
/// changes cannot insert into disabled/removed roots or newly excluded paths.
///
/// Broad directory-replacement removals (`obs.walk_removals`) respect only
/// their own walk's preservation masks (`preserve_descendants_of` /
/// `preserve_subtrees`), while independently confirmed removals
/// (`obs.confirmed_removals`: `NotFound`, excluded/staging, retained-root
/// dedup, and directly probed non-directory replacements) are never suppressed
/// by unrelated walk-preservation masks. Any existing row matching a freshly
/// observed entry under a preserved directory/subtree is explicitly replaced
/// before pushing so observed entries are never duplicated while unobserved
/// entries stay preserved.
fn apply_observed_refreshes(
    index: &mut FileIndex,
    obs: &ObservedRefreshes,
    enabled_ids: &std::collections::HashSet<String>,
    excluded: &[String],
) -> (usize, usize) {
    let owner_active = |only_if_owner_valid: &Option<String>| -> bool {
        match only_if_owner_valid {
            None => true,
            Some(owner) => index.roots.contains_key(owner) && enabled_ids.contains(owner),
        }
    };

    let mut unpreserved_removals: Vec<IndexRemoval> = Vec::new();
    let mut preserved_walk_removals: Vec<(&IndexRemoval, &[String], &[String])> = Vec::new();

    for sw in &obs.walk_removals {
        if !owner_active(&sw.removal.only_if_owner_valid) {
            continue;
        }
        if sw.preserve_descendants_of.is_empty() && sw.preserve_subtrees.is_empty() {
            unpreserved_removals.push(sw.removal.removal.clone());
        } else {
            preserved_walk_removals.push((
                &sw.removal.removal,
                &sw.preserve_descendants_of,
                &sw.preserve_subtrees,
            ));
        }
    }

    for tr in &obs.confirmed_removals {
        if owner_active(&tr.only_if_owner_valid) {
            unpreserved_removals.push(tr.removal.clone());
        }
    }

    let mut removed_total = 0usize;
    for (removal, preserve_desc, preserve_sub) in &preserved_walk_removals {
        removed_total += index
            .remove_paths_with_exclusions(
                std::slice::from_ref(*removal),
                None,
                preserve_desc,
                preserve_sub,
            )
            .removed_total;
    }
    if !unpreserved_removals.is_empty() {
        removed_total += index.remove_paths(&unpreserved_removals).removed_total;
    }

    let valid_insertions: Vec<(&str, &walker::WalkedEntry, String)> = obs
        .insertions
        .iter()
        .filter_map(|(owner_id, entry)| {
            if !index.roots.contains_key(owner_id) || !enabled_ids.contains(owner_id) {
                return None;
            }
            let full = crate::index::join_path(&entry.parent, &entry.name);
            if walker::is_excluded_or_staging(Path::new(&full), excluded) {
                return None;
            }
            Some((owner_id.as_str(), entry, full))
        })
        .collect();

    if !preserved_walk_removals.is_empty() && !valid_insertions.is_empty() {
        let mut norm_preserve_desc: Vec<String> = Vec::new();
        let mut norm_preserve_subtrees: Vec<String> = Vec::new();
        for (_, preserve_desc, preserve_sub) in &preserved_walk_removals {
            for p in *preserve_desc {
                let norm = crate::index::normalize_index_path(p);
                if !norm.is_empty() && !norm_preserve_desc.iter().any(|x| x == &norm) {
                    norm_preserve_desc.push(norm);
                }
            }
            for p in *preserve_sub {
                let norm = crate::index::normalize_index_path(p);
                if !norm.is_empty() && !norm_preserve_subtrees.iter().any(|x| x == &norm) {
                    norm_preserve_subtrees.push(norm);
                }
            }
        }

        let mut observed_override_removals: Vec<IndexRemoval> = Vec::new();
        for (_, entry, full) in &valid_insertions {
            let norm_parent = crate::index::normalize_index_path(&entry.parent);
            let norm_full = crate::index::normalize_index_path(full);
            let was_preserved = (!norm_preserve_desc.is_empty()
                && norm_preserve_desc
                    .iter()
                    .any(|d| crate::index::is_same_or_under_path(&norm_parent, d)))
                || (!norm_preserve_subtrees.is_empty()
                    && norm_preserve_subtrees
                        .iter()
                        .any(|s| crate::index::is_same_or_under_path(&norm_full, s)));
            if was_preserved {
                // Replace the old row for this freshly observed entry without
                // disturbing preserved unobserved children of observed dirs.
                // A freshly observed non-dir clears any stale former-dir subtree.
                observed_override_removals.push(IndexRemoval {
                    paths: vec![norm_full],
                    is_dir: !entry.is_dir,
                });
            }
        }
        if !observed_override_removals.is_empty() {
            removed_total += index
                .remove_paths(&observed_override_removals)
                .removed_total;
        }
    }

    let mut inserted_total = 0usize;
    for (owner_id, entry, _) in valid_insertions {
        index.push(
            &entry.parent,
            &entry.name,
            entry.size,
            entry.mtime,
            entry.is_dir,
            owner_id,
        );
        inserted_total += 1;
    }

    (removed_total, inserted_total)
}

impl CapturedPath {
    fn into_confirmed_removal(self) -> PendingScanRemoval {
        PendingScanRemoval::Removed {
            probe_path: self.probe_path,
            removal: IndexRemoval {
                paths: self.candidates,
                is_dir: self.pre_is_dir,
            },
        }
    }
}

/// After a failed filesystem operation on a previously present entry, collect
/// ONLY removals confirmed absent via `ErrorKind::NotFound` on entries that
/// existed before the operation (never removing on `PermissionDenied`, other
/// metadata errors, or entries already absent before the operation). For a
/// partial directory removal failure, also records a `PartialDirFailure`
/// intent carrying pre-capture root scan generations so both active scans and
/// scans that published between capture and reconciliation strip vanished
/// newly walked descendants.
async fn collect_failed_path_removals(cap: &CapturedPath) -> Vec<PendingScanRemoval> {
    if !cap.pre_existed {
        return Vec::new();
    }

    let probe = cap.probe_path.clone();
    let probe_meta = tokio::task::spawn_blocking(move || std::fs::symlink_metadata(&probe))
        .await
        .ok();

    match probe_meta {
        Some(Err(e)) if e.kind() == std::io::ErrorKind::NotFound => {
            vec![cap.clone().into_confirmed_removal()]
        }
        Some(Ok(meta)) if cap.pre_is_dir && meta.file_type().is_dir() => {
            let pre_existing = cap.pre_existing_subtree.clone();
            let mut removals = if pre_existing.is_empty() {
                Vec::new()
            } else {
                tokio::task::spawn_blocking(move || {
                    let mut vanished = Vec::new();
                    for path in pre_existing {
                        if matches!(
                            std::fs::symlink_metadata(&path),
                            Err(e) if e.kind() == std::io::ErrorKind::NotFound
                        ) {
                            vanished.push(PendingScanRemoval::Removed {
                                probe_path: path.clone(),
                                removal: IndexRemoval {
                                    paths: vec![path],
                                    is_dir: false,
                                },
                            });
                        }
                    }
                    vanished
                })
                .await
                .unwrap_or_default()
            };
            if !cap.candidates.is_empty() {
                removals.push(PendingScanRemoval::PartialDirFailure {
                    dir_paths: cap.candidates.clone(),
                    pre_root_gens: cap.pre_root_gens.clone(),
                });
            }
            removals
        }
        _ => Vec::new(),
    }
}

/// Apply confirmed filesystem removals and dirty-region refreshes to the live
/// in-memory index, per-root runtime counts, active scan pending queue, and
/// existing persisted cache under the established `publish_guard ->
/// settings.read() (drop) -> current_index_job -> index -> last_index ->
/// root_runtime` lock ordering.
async fn reconcile_index_removals(
    state: &AppState,
    removals: &[PendingScanRemoval],
    cache_dir_override: Option<&Path>,
) {
    if removals.is_empty() {
        return;
    }

    let _publish_lock = state.publish_guard.lock().await;

    let (excluded, enabled_ids) = snapshot_index_policy(state).await;

    let active_job = state.current_index_job.read().await.clone();
    if let Some(job_id) = active_job {
        if let Ok(mut guard) = state.pending_scan_removals.lock() {
            match guard.as_mut() {
                Some((existing_id, list)) if existing_id == &job_id => {
                    list.extend(removals.iter().cloned());
                }
                _ => {
                    *guard = Some((job_id, removals.to_vec()));
                }
            }
        }
    }

    let index_removals: Vec<IndexRemoval> = removals
        .iter()
        .filter_map(|r| match r {
            PendingScanRemoval::Removed { removal, .. } => Some(removal.clone()),
            PendingScanRemoval::PartialDirFailure { .. }
            | PendingScanRemoval::RefreshRegion { .. } => None,
        })
        .collect();

    // If a scan published and replaced a root between pre-operation capture and
    // this reconciliation critical section, probe ONLY the newly published
    // entries under `PartialDirFailure` for those replaced roots AND apply the
    // resulting removals strictly scoped to those replaced roots (preserving
    // same-path entries owned by un-replaced roots).
    let current_gens = state
        .root_scan_gen
        .lock()
        .map(|g| g.clone())
        .unwrap_or_default();
    let mut scoped_removals: Vec<(std::collections::HashSet<String>, Vec<IndexRemoval>)> =
        Vec::new();
    for item in removals {
        if let PendingScanRemoval::PartialDirFailure {
            dir_paths,
            pre_root_gens,
        } = item
        {
            let replaced_since_capture: std::collections::HashSet<String> = current_gens
                .iter()
                .filter(|(rid, &cur_gen)| {
                    cur_gen > pre_root_gens.get(*rid).copied().unwrap_or(0)
                })
                .map(|(rid, _)| rid.clone())
                .collect();
            if replaced_since_capture.is_empty() {
                continue;
            }
            let candidates = {
                let idx = state.index.read().await;
                idx.collect_subtree_paths(dir_paths, true, Some(&replaced_since_capture))
            };
            if candidates.is_empty() {
                continue;
            }
            let dirs_owned = dir_paths.clone();
            let extra = tokio::task::spawn_blocking(move || {
                probe_subtree_entries_ancestor_aware(&dirs_owned, candidates)
            })
            .await
            .unwrap_or_default();
            if !extra.is_empty() {
                scoped_removals.push((replaced_since_capture, extra));
            }
        }
    }

    let refresh_inputs = extract_refresh_regions(removals);
    let observed_refreshes = if refresh_inputs.is_empty() {
        None
    } else {
        let (live_len, live_roots) = {
            let idx = state.index.read().await;
            (idx.len(), idx.roots.clone())
        };
        if live_len == 0 && live_roots.is_empty() {
            None
        } else {
            let obs = tokio::task::spawn_blocking(move || {
                observe_refresh_regions(refresh_inputs, &live_roots, None, &enabled_ids, &excluded)
            })
            .await
            .unwrap_or_default();
            if obs.walk_removals.is_empty()
                && obs.confirmed_removals.is_empty()
                && obs.insertions.is_empty()
            {
                None
            } else {
                Some(obs)
            }
        }
    };

    if index_removals.is_empty() && scoped_removals.is_empty() && observed_refreshes.is_none() {
        return;
    }

    let (cur_excluded, cur_enabled) = if observed_refreshes.is_some() {
        snapshot_index_policy(state).await
    } else {
        (Vec::new(), std::collections::HashSet::new())
    };

    let (mutated, tallies, root_ids) = {
        let mut idx = state.index.write().await;
        let mut removed_total = 0usize;
        let mut inserted_total = 0usize;
        if !index_removals.is_empty() {
            removed_total += idx.remove_paths(&index_removals).removed_total;
        }
        for (roots, extra) in &scoped_removals {
            removed_total += idx.remove_paths_for_roots(extra, Some(roots)).removed_total;
        }
        if let Some(obs) = &observed_refreshes {
            let (rem, ins) = apply_observed_refreshes(&mut idx, obs, &cur_enabled, &cur_excluded);
            removed_total += rem;
            inserted_total += ins;
        }
        if removed_total == 0 && inserted_total == 0 {
            (false, std::collections::HashMap::new(), Vec::new())
        } else {
            let tallies = idx.root_tallies();
            let root_ids: Vec<String> = idx.roots.keys().cloned().collect();
            (true, tallies, root_ids)
        }
    };

    if !mutated {
        return;
    }

    let preserve_ts = state
        .last_index
        .read()
        .await
        .as_ref()
        .map(|s| s.timestamp);

    if !root_ids.is_empty() {
        let mut runtime = state.root_runtime.write().await;
        for root_id in &root_ids {
            if let Some(entry) = runtime.get_mut(root_id) {
                let (files, dirs) = tallies.get(root_id).copied().unwrap_or((0, 0));
                entry.item_count = files + dirs;
            }
        }
    }

    let should_persist = match cache_dir_override {
        Some(dir) => cache::cache_exists_in_dir(dir),
        None => cache::cache_exists(),
    };
    if should_persist {
        let index_arc = state.index.clone();
        let dir_owned = cache_dir_override.map(|p| p.to_path_buf());
        let save_res = tokio::task::spawn_blocking(move || {
            let idx = index_arc.blocking_read();
            match dir_owned.as_deref() {
                Some(dir) => cache::save_cache_in_dir(
                    dir,
                    &idx,
                    cache::CacheTimestamp::Preserve(preserve_ts),
                ),
                None => cache::save_cache_preserving_timestamp(&idx, preserve_ts),
            }
        })
        .await;
        match save_res {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                eprintln!("[cache] failed to update persisted cache after reconciliation: {e}");
            }
            Err(e) => {
                eprintln!("[cache] cache update task failed after reconciliation: {e}");
            }
        }
    }
}

// Linux: the `trash` crate had mount-point detection issues, so use a custom
// freedesktop trash implementation. This path is unchanged from prior releases.
#[cfg(target_os = "linux")]
#[command]
pub async fn move_to_trash(
    paths: Vec<String>,
    state: State<'_, AppState>,
) -> Result<(), String> {
    move_to_trash_in_state(paths, state.inner(), None, None).await
}

#[cfg(target_os = "linux")]
async fn move_to_trash_in_state(
    paths: Vec<String>,
    state: &AppState,
    trash_dir_override: Option<&Path>,
    cache_dir_override: Option<&Path>,
) -> Result<(), String> {
    let trash_dir_owned = trash_dir_override.map(|p| p.to_path_buf());
    let index_arc = state.index.clone();
    let root_gen_arc = state.root_scan_gen.clone();
    let (mut confirmed, failed_cap, op_err) = tokio::task::spawn_blocking(move || {
        let mut confirmed = Vec::new();
        let mut failed_cap = None;
        let mut op_err = None;
        for p in &paths {
            let cap = capture_path_identity(p, &index_arc, &root_gen_arc);
            let res = match trash_dir_owned.as_deref() {
                Some(dir) => freedesktop_trash_to(Path::new(p), dir),
                None => freedesktop_trash_fallback(Path::new(p)),
            };
            match res {
                Ok(()) => confirmed.push(cap.into_confirmed_removal()),
                Err(e) => {
                    op_err = Some(format!("Trash failed for '{}': {}", p, e));
                    failed_cap = Some(cap);
                    break;
                }
            }
        }
        (confirmed, failed_cap, op_err)
    })
    .await
    .map_err(|e| format!("Trash task failed: {e}"))?;

    if let Some(cap) = failed_cap {
        confirmed.extend(collect_failed_path_removals(&cap).await);
    }
    if !confirmed.is_empty() {
        reconcile_index_removals(state, &confirmed, cache_dir_override).await;
    }

    match op_err {
        Some(err) => Err(err),
        None => Ok(()),
    }
}

// Windows/macOS: the `trash` crate calls the native Shell API (Windows Recycle
// Bin / macOS Trash) and works without the mount-point issues seen on Linux.
#[cfg(not(target_os = "linux"))]
#[command]
pub async fn move_to_trash(
    paths: Vec<String>,
    state: State<'_, AppState>,
) -> Result<(), String> {
    move_to_trash_in_state(paths, state.inner(), None).await
}

#[cfg(not(target_os = "linux"))]
async fn move_to_trash_in_state(
    paths: Vec<String>,
    state: &AppState,
    cache_dir_override: Option<&Path>,
) -> Result<(), String> {
    let index_arc = state.index.clone();
    let root_gen_arc = state.root_scan_gen.clone();
    let (caps, trash_res) = tokio::task::spawn_blocking(move || {
        let caps: Vec<CapturedPath> = paths
            .iter()
            .map(|p| capture_path_identity(p, &index_arc, &root_gen_arc))
            .collect();
        let res = trash::delete_all(&paths).map_err(|e| format!("Trash failed: {}", e));
        (caps, res)
    })
    .await
    .map_err(|e| format!("Trash task failed: {e}"))?;

    match trash_res {
        Ok(()) => {
            let confirmed: Vec<PendingScanRemoval> = caps
                .into_iter()
                .map(CapturedPath::into_confirmed_removal)
                .collect();
            reconcile_index_removals(state, &confirmed, cache_dir_override).await;
            Ok(())
        }
        Err(err) => {
            let mut confirmed = Vec::new();
            for cap in &caps {
                confirmed.extend(collect_failed_path_removals(cap).await);
            }
            if !confirmed.is_empty() {
                reconcile_index_removals(state, &confirmed, cache_dir_override).await;
            }
            Err(err)
        }
    }
}

#[cfg(target_os = "linux")]
fn freedesktop_trash_fallback(path: &Path) -> Result<(), String> {
    let trash_dir = dirs::data_dir()
        .ok_or("Cannot determine XDG data directory")?
        .join("Trash");
    freedesktop_trash_to(path, &trash_dir)
}

#[cfg(target_os = "linux")]
fn freedesktop_trash_to(path: &Path, trash_dir: &Path) -> Result<(), String> {
    let files_dir = trash_dir.join("files");
    let info_dir = trash_dir.join("info");
    std::fs::create_dir_all(&files_dir).map_err(|e| e.to_string())?;
    std::fs::create_dir_all(&info_dir).map_err(|e| e.to_string())?;

    let name = path
        .file_name()
        .ok_or("No filename")?
        .to_string_lossy()
        .to_string();
    let abs = std::fs::canonicalize(path).map_err(|e| e.to_string())?;

    let mut dest_name = name.clone();
    let mut counter = 1u32;
    while files_dir.join(&dest_name).exists() {
        let stem = Path::new(&name)
            .file_stem()
            .unwrap_or_default()
            .to_string_lossy();
        let ext = Path::new(&name).extension().map(|e| e.to_string_lossy().to_string());
        dest_name = match ext {
            Some(e) => format!("{}.{}.{}", stem, counter, e),
            None => format!("{}.{}", stem, counter),
        };
        counter += 1;
    }

    let deletion_date = format_trash_date();
    let info_content = format!(
        "[Trash Info]\nPath={}\nDeletionDate={}\n",
        abs.display(),
        deletion_date
    );
    std::fs::write(
        info_dir.join(format!("{}.trashinfo", dest_name)),
        info_content,
    )
    .map_err(|e| e.to_string())?;

    let dest = files_dir.join(&dest_name);
    if let Err(e) = std::fs::rename(path, &dest) {
        if e.raw_os_error() == Some(18) {
            // EXDEV: cross-device link - copy then remove
            if path.is_dir() {
                copy_dir_recursive(path, &dest)?;
                std::fs::remove_dir_all(path).map_err(|e| e.to_string())?;
            } else {
                std::fs::copy(path, &dest).map_err(|e| e.to_string())?;
                std::fs::remove_file(path).map_err(|e| e.to_string())?;
            }
        } else {
            return Err(e.to_string());
        }
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn format_trash_date() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let days = (secs / 86400) as i64;
    let day_secs = (secs % 86400) as i64;
    let h = day_secs / 3600;
    let m = (day_secs % 3600) / 60;
    let s = day_secs % 60;
    // Civil date from unix days (algorithm from Howard Hinnant)
    let z = days + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = (z - era * 146097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let mo = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if mo <= 2 { y + 1 } else { y };
    format!("{y:04}-{mo:02}-{d:02}T{h:02}:{m:02}:{s:02}")
}

#[command]
pub async fn delete_permanently(
    paths: Vec<String>,
    state: State<'_, AppState>,
) -> Result<(), String> {
    delete_permanently_in_state(paths, state.inner(), None).await
}

async fn delete_permanently_in_state(
    paths: Vec<String>,
    state: &AppState,
    cache_dir_override: Option<&Path>,
) -> Result<(), String> {
    delete_permanently_in_state_with_hook(paths, state, cache_dir_override, || {}).await
}

async fn delete_permanently_in_state_with_hook<F>(
    paths: Vec<String>,
    state: &AppState,
    cache_dir_override: Option<&Path>,
    before_reconcile: F,
) -> Result<(), String>
where
    F: FnOnce() + Send + 'static,
{
    let index_arc = state.index.clone();
    let root_gen_arc = state.root_scan_gen.clone();
    let (mut confirmed, failed_cap, op_err) = tokio::task::spawn_blocking(move || {
        let mut confirmed = Vec::new();
        let mut failed_cap = None;
        let mut op_err = None;
        for p in &paths {
            let cap = capture_path_identity(p, &index_arc, &root_gen_arc);
            let path = Path::new(p);
            let res = if cap.pre_is_dir {
                std::fs::remove_dir_all(path)
            } else {
                std::fs::remove_file(path)
            };
            match res {
                Ok(()) => confirmed.push(cap.into_confirmed_removal()),
                Err(e) => {
                    op_err = Some(format!("Delete failed for '{}': {}", p, e));
                    failed_cap = Some(cap);
                    break;
                }
            }
        }
        (confirmed, failed_cap, op_err)
    })
    .await
    .map_err(|e| format!("Delete task failed: {e}"))?;

    if let Some(cap) = failed_cap {
        confirmed.extend(collect_failed_path_removals(&cap).await);
    }
    before_reconcile();
    if !confirmed.is_empty() {
        reconcile_index_removals(state, &confirmed, cache_dir_override).await;
    }

    match op_err {
        Some(err) => Err(err),
        None => Ok(()),
    }
}

#[command]
pub async fn rename_path(
    from: String,
    to: String,
    state: State<'_, AppState>,
) -> Result<(), String> {
    rename_path_in_state(from, to, state.inner(), None).await
}

async fn rename_path_in_state(
    from: String,
    to: String,
    state: &AppState,
    cache_dir_override: Option<&Path>,
) -> Result<(), String> {
    rename_path_in_state_with_hook(from, to, state, cache_dir_override, || {}).await
}

async fn rename_path_in_state_with_hook<F>(
    from: String,
    to: String,
    state: &AppState,
    cache_dir_override: Option<&Path>,
    before_reconcile: F,
) -> Result<(), String>
where
    F: FnOnce() + Send + 'static,
{
    let mutations = tokio::task::spawn_blocking(move || {
        let from_cap = capture_lightweight_path_identity(&from);
        rename_path_inner(&from, &to, || {})?;
        Ok::<Vec<PendingScanRemoval>, String>(vec![
            from_cap.into_refresh_region(),
            make_refresh_region_for_path(&to, true),
        ])
    })
    .await
    .map_err(|e| format!("Rename task failed: {e}"))??;

    before_reconcile();
    reconcile_index_removals(state, &mutations, cache_dir_override).await;
    Ok(())
}

fn rename_path_inner(from: &str, to: &str, before_publish: impl FnOnce()) -> Result<(), String> {
    rename_path_with(
        from,
        to,
        before_publish,
        crate::fileops::atomic_rename_no_replace,
    )
}

fn rename_path_with(
    from: &str,
    to: &str,
    before_publish: impl FnOnce(),
    publish: impl FnOnce(&Path, &Path) -> Result<(), crate::fileops::AtomicRenameError>,
) -> Result<(), String> {
    before_publish();
    publish(Path::new(from), Path::new(to)).map_err(|e| match e {
        crate::fileops::AtomicRenameError::DestinationExists => {
            format!("Destination already exists: {}", to)
        }
        other => format!("Rename failed: {}", other),
    })
}

#[cfg(test)]
mod rename_path_tests {
    use super::rename_path_inner;
    use std::{
        fs,
        path::{Path, PathBuf},
    };

    struct Fixture(PathBuf);

    impl Fixture {
        fn new() -> Self {
            let dir =
                std::env::temp_dir().join(format!("cove_single_rename_{}", uuid::Uuid::new_v4()));
            fs::create_dir(&dir).unwrap();
            fs::write(dir.join("src"), b"S").unwrap();
            Self(dir)
        }

        fn rename(&self, before_publish: impl FnOnce()) -> Result<(), String> {
            rename_path_inner(
                self.0.join("src").to_str().unwrap(),
                self.0.join("dst").to_str().unwrap(),
                before_publish,
            )
        }

        fn assert_refused(&self, result: Result<(), String>) {
            assert_eq!(
                result,
                Err(format!(
                    "Destination already exists: {}",
                    self.0.join("dst").display()
                ))
            );
            assert_eq!(fs::read(self.0.join("src")).unwrap(), b"S");
            assert_eq!(fs::read_dir(&self.0).unwrap().count(), 2);
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[cfg(unix)]
    #[test]
    fn tk03a_c1_single_preserves_dangling_destination() {
        let f = Fixture::new();
        let dst = f.0.join("dst");
        std::os::unix::fs::symlink("missing-target", &dst).unwrap();
        let result = f.rename(|| {});
        eprintln!("C1 initial source=S; initial destination link=missing-target; result={result:?}; source={:?}; destination bytes={:?}; destination link={:?}", fs::read(f.0.join("src")), fs::read(&dst), fs::read_link(&dst));
        f.assert_refused(result);
        assert_eq!(fs::read_link(&dst).unwrap(), Path::new("missing-target"));
    }

    #[test]
    fn tk03a_c2_single_preserves_late_file_destination() {
        let f = Fixture::new();
        let dst = f.0.join("dst");
        let result = f.rename(|| fs::write(&dst, b"D").unwrap());
        eprintln!("C2 initial source=S; hook destination=D; result={result:?}; source={:?}; destination={:?}", fs::read(f.0.join("src")), fs::read(&dst));
        f.assert_refused(result);
        assert_eq!(fs::read(&dst).unwrap(), b"D");
    }

    fn assert_publication_refusal(error: crate::fileops::AtomicRenameError) {
        let f = Fixture::new();
        let expected = format!("Rename failed: {}", error);
        let mut attempted = false;
        let result = super::rename_path_with(
            f.0.join("src").to_str().unwrap(),
            f.0.join("dst").to_str().unwrap(),
            || {},
            |src, dst| {
                attempted = true;
                assert_eq!(fs::read(src).unwrap(), b"S");
                assert!(!crate::fileops::entry_occupied(dst).unwrap());
                Err(error)
            },
        );
        assert!(attempted);
        assert_eq!(result, Err(expected));
        assert_eq!(fs::read(f.0.join("src")).unwrap(), b"S");
        assert!(!crate::fileops::entry_occupied(&f.0.join("dst")).unwrap());
        assert_eq!(fs::read_dir(&f.0).unwrap().count(), 1);
    }

    #[test]
    fn tk03a_single_unsupported_has_no_fallback() {
        assert_publication_refusal(crate::fileops::AtomicRenameError::Unsupported);
    }

    #[test]
    fn tk03a_single_cross_device_has_no_fallback() {
        assert_publication_refusal(crate::fileops::AtomicRenameError::CrossDevice);
    }
}

#[command]
pub async fn copy_paths(
    srcs: Vec<String>,
    dest_dir: String,
    state: State<'_, AppState>,
) -> Result<(), String> {
    copy_paths_in_state(srcs, dest_dir, state.inner(), None).await
}

async fn copy_paths_in_state(
    srcs: Vec<String>,
    dest_dir: String,
    state: &AppState,
    cache_dir_override: Option<&Path>,
) -> Result<(), String> {
    copy_paths_in_state_with(
        srcs,
        dest_dir,
        state,
        cache_dir_override,
        crate::fileops::copy_into_outcome,
    )
    .await
}

async fn copy_paths_in_state_with<F>(
    srcs: Vec<String>,
    dest_dir: String,
    state: &AppState,
    cache_dir_override: Option<&Path>,
    mut copy_one: F,
) -> Result<(), String>
where
    F: FnMut(&Path, &Path) -> crate::fileops::CopyOutcome + Send + 'static,
{
    let (mutations, op_err) = tokio::task::spawn_blocking(move || {
        let dest = Path::new(&dest_dir);
        if !dest.is_dir() {
            return (
                Vec::new(),
                Some(format!("Destination is not a directory: {}", dest_dir)),
            );
        }
        let mut mutations = Vec::new();
        let mut op_err = None;
        for src in &srcs {
            let outcome = copy_one(Path::new(src), dest);
            if let Some(published) = outcome.published {
                mutations.push(make_refresh_region_for_path(
                    &published.to_string_lossy(),
                    true,
                ));
            }
            if let Some(e) = outcome.error {
                op_err = Some(format!("Copy failed for '{}': {}", src, e));
                break;
            }
        }
        (mutations, op_err)
    })
    .await
    .map_err(|e| format!("Copy task failed: {e}"))?;

    if !mutations.is_empty() {
        reconcile_index_removals(state, &mutations, cache_dir_override).await;
    }

    match op_err {
        Some(err) => Err(err),
        None => Ok(()),
    }
}

#[command]
pub async fn move_paths(
    srcs: Vec<String>,
    dest_dir: String,
    state: State<'_, AppState>,
) -> Result<(), String> {
    move_paths_in_state(srcs, dest_dir, state.inner(), None).await
}

async fn move_paths_in_state(
    srcs: Vec<String>,
    dest_dir: String,
    state: &AppState,
    cache_dir_override: Option<&Path>,
) -> Result<(), String> {
    move_paths_in_state_with(
        srcs,
        dest_dir,
        state,
        cache_dir_override,
        crate::fileops::move_into_outcome,
    )
    .await
}

async fn move_paths_in_state_with<F>(
    srcs: Vec<String>,
    dest_dir: String,
    state: &AppState,
    cache_dir_override: Option<&Path>,
    mut move_one: F,
) -> Result<(), String>
where
    F: FnMut(&Path, &Path) -> crate::fileops::MoveOutcome + Send + 'static,
{
    let (mutations, op_err) = tokio::task::spawn_blocking(move || {
        let dest = Path::new(&dest_dir);
        if !dest.is_dir() {
            return (
                Vec::new(),
                Some(format!("Destination is not a directory: {}", dest_dir)),
            );
        }
        let mut mutations = Vec::new();
        let mut op_err = None;
        for src in &srcs {
            let src_cap = capture_lightweight_path_identity(src);
            let outcome = move_one(Path::new(src), dest);
            match outcome.source_outcome {
                crate::fileops::MoveSourceOutcome::Unchanged => {}
                crate::fileops::MoveSourceOutcome::RemovedAll => {
                    mutations.push(src_cap.into_refresh_region());
                }
                crate::fileops::MoveSourceOutcome::PartiallyRemoved(entries) => {
                    for (rem_path, is_dir) in entries {
                        mutations.push(make_refresh_region_for_path(
                            &rem_path.to_string_lossy(),
                            is_dir,
                        ));
                    }
                }
            }
            if let Some(published) = outcome.published {
                mutations.push(make_refresh_region_for_path(
                    &published.to_string_lossy(),
                    true,
                ));
            }
            if let Some(e) = outcome.error {
                op_err = Some(format!("Move failed for '{}': {}", src, e));
                break;
            }
        }
        (mutations, op_err)
    })
    .await
    .map_err(|e| format!("Move task failed: {e}"))?;

    if !mutations.is_empty() {
        reconcile_index_removals(state, &mutations, cache_dir_override).await;
    }

    match op_err {
        Some(err) => Err(err),
        None => Ok(()),
    }
}

#[cfg(target_os = "linux")]
fn check_not_descendant(src: &Path, dst: &Path) -> Result<(), String> {
    let src_canon = dunce::canonicalize(src)
        .unwrap_or_else(|_| src.to_path_buf());
    let dst_canon = dunce::canonicalize(dst.parent().unwrap_or(dst))
        .unwrap_or_else(|_| dst.to_path_buf());
    if dst_canon.starts_with(&src_canon) {
        return Err(format!(
            "Cannot copy '{}' into itself or a subdirectory of itself",
            src.display()
        ));
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn copy_dir_recursive(src: &Path, dst: &Path) -> Result<(), String> {
    check_not_descendant(src, dst)?;
    std::fs::create_dir_all(dst)
        .map_err(|e| format!("Cannot create dir '{}': {}", dst.display(), e))?;
    for entry in std::fs::read_dir(src)
        .map_err(|e| format!("Cannot read dir '{}': {}", src.display(), e))?
    {
        let entry = entry.map_err(|e| format!("Dir entry error: {}", e))?;
        let target = dst.join(entry.file_name());
        if entry.file_type().map_err(|e| e.to_string())?.is_dir() {
            copy_dir_recursive(&entry.path(), &target)?;
        } else {
            std::fs::copy(entry.path(), &target)
                .map_err(|e| format!("Copy failed: {}", e))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod transfer_tests {
    use super::*;
    use std::{fs, path::PathBuf};

    struct Fixture(PathBuf);
    impl Fixture {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!("cove_transfer_{}", uuid::Uuid::new_v4()));
            fs::create_dir(&path).unwrap();
            Self(path)
        }
        fn run_copy(&self) -> Result<(), String> {
            let state = crate::state::new_test_app_state(
                FileIndex::default(),
                Settings::default(),
                None,
                std::collections::HashMap::new(),
            );
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(1)
                .enable_all()
                .build()
                .unwrap()
                .block_on(copy_paths_in_state(
                    vec![self.0.join("src/item.txt").to_str().unwrap().into()],
                    self.0.join("dst").to_str().unwrap().into(),
                    &state,
                    None,
                ))
        }
        fn setup(&self) {
            fs::create_dir(self.0.join("src")).unwrap();
            fs::create_dir(self.0.join("dst")).unwrap();
            fs::write(self.0.join("src/item.txt"), b"SOURCE").unwrap();
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[cfg(unix)]
    #[test]
    fn tk03b_copy_preserves_dangling_destination() {
        let f = Fixture::new();
        f.setup();
        let target = f.0.join("dst/item.txt");
        std::os::unix::fs::symlink("missing", &target).unwrap();
        f.run_copy().unwrap();
        assert!(
            !f.0.join("dst/missing").exists(),
            "must not write through a dangling destination link"
        );
        assert_eq!(fs::read_link(&target).unwrap(), Path::new("missing"));
        assert_eq!(
            fs::read(f.0.join("dst/item (copy).txt")).unwrap(),
            b"SOURCE"
        );
        assert_eq!(fs::read(f.0.join("src/item.txt")).unwrap(), b"SOURCE");
        assert_eq!(fs::read_dir(f.0.join("dst")).unwrap().count(), 2);
    }

    #[test]
    fn tk03b_copy_exhaustion_preserves_unreserved_dup() {
        let f = Fixture::new();
        f.setup();
        let dst = f.0.join("dst");
        fs::write(dst.join("item.txt"), b"KEEP").unwrap();
        fs::write(dst.join("item (copy).txt"), b"KEEP").unwrap();
        for i in 2..=999 {
            fs::write(dst.join(format!("item (copy {i}).txt")), b"KEEP").unwrap();
        }
        fs::write(dst.join("item_dup.txt"), b"UNRELATED").unwrap();
        let result = f.run_copy();
        assert_eq!(fs::read(dst.join("item_dup.txt")).unwrap(), b"UNRELATED");
        assert!(result.unwrap_err().contains("exhausted"));
        assert_eq!(fs::read_dir(&dst).unwrap().count(), 1001);
        assert_eq!(fs::read(f.0.join("src/item.txt")).unwrap(), b"SOURCE");
    }

    #[test]
    fn tk03b_mixed_batch_copy_and_move_preserve_earlier_items_and_error_format() {
        let f = Fixture::new();
        f.setup();
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let state = crate::state::new_test_app_state(
            FileIndex::default(),
            Settings::default(),
            None,
            std::collections::HashMap::new(),
        );
        let src_ok = f.0.join("src/item.txt");
        let src_missing = f.0.join("src/missing.txt");
        let dst = f.0.join("dst");
        fs::write(dst.join("item.txt"), b"EXISTING").unwrap();

        let copy_err = rt
            .block_on(copy_paths_in_state(
                vec![
                    src_ok.to_str().unwrap().into(),
                    src_missing.to_str().unwrap().into(),
                ],
                dst.to_str().unwrap().into(),
                &state,
                None,
            ))
            .unwrap_err();
        assert!(copy_err.starts_with(&format!("Copy failed for '{}': ", src_missing.display())));
        assert_eq!(fs::read(dst.join("item.txt")).unwrap(), b"EXISTING");
        assert_eq!(fs::read(dst.join("item (copy).txt")).unwrap(), b"SOURCE");

        let move_ok = f.0.join("src/mover.txt");
        fs::write(&move_ok, b"MOVED").unwrap();
        let move_err = rt
            .block_on(move_paths_in_state(
                vec![
                    move_ok.to_str().unwrap().into(),
                    src_missing.to_str().unwrap().into(),
                ],
                dst.to_str().unwrap().into(),
                &state,
                None,
            ))
            .unwrap_err();
        let prefix = format!("Move failed for '{}': ", src_missing.display());
        assert!(move_err.starts_with(&prefix), "got: {move_err}");
        assert!(
            !move_err[prefix.len()..].contains("Move failed for"),
            "duplicate prefix in: {move_err}"
        );
        assert!(!move_ok.exists());
        assert_eq!(fs::read(dst.join("mover.txt")).unwrap(), b"MOVED");
    }
}

// keep IndexRootRuntime referenced so the public type is exported.
#[allow(dead_code)]
fn _phantom(_x: IndexRootRuntime) {}

#[cfg(test)]
mod index01_reconciliation_tests {
    use super::*;
    use crate::index::{FileIndex, IndexRemoval, RootMeta};
    use crate::roots::{IndexRootRuntime, RootState};
    use crate::search::{search as run_search, SearchFilters, SearchSort};
    use crate::settings::{IndexRoot, Settings};
    use crate::state::new_test_app_state;
    use crate::walker::{RootResult, ScanComplete};
    use std::collections::{HashMap, HashSet};
    use std::fs;
    use std::path::{Path, PathBuf};

    struct TestEnv {
        base: PathBuf,
        root_dir: PathBuf,
        trash_dir: PathBuf,
        cache_dir: PathBuf,
        chmod_restore: Vec<PathBuf>,
    }

    impl TestEnv {
        fn new(tag: &str) -> Self {
            let base = std::env::temp_dir()
                .join(format!("cove_index01_{tag}_{}", uuid::Uuid::new_v4()));
            let root_dir = base.join("root");
            let trash_dir = base.join("trash");
            let cache_dir = base.join("cache");
            fs::create_dir_all(&root_dir).unwrap();
            fs::create_dir_all(&trash_dir).unwrap();
            fs::create_dir_all(&cache_dir).unwrap();
            // Canonicalize root_dir to match walker.rs's canonical root storage.
            let root_dir = dunce::canonicalize(&root_dir).unwrap_or(root_dir);
            Self {
                base,
                root_dir,
                trash_dir,
                cache_dir,
                chmod_restore: Vec::new(),
            }
        }

        fn root_str(&self) -> String {
            self.root_dir.to_string_lossy().to_string()
        }

        #[cfg(unix)]
        fn set_mode(&mut self, p: &Path, mode: u32) {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(p, fs::Permissions::from_mode(mode)).unwrap();
            self.chmod_restore.push(p.to_path_buf());
        }

        fn build_index_from_disk(&self, root_id: &str) -> FileIndex {
            let mut idx = FileIndex::default();
            let root_str = self.root_str();
            idx.upsert_root(RootMeta {
                id: root_id.to_string(),
                path: root_str.clone(),
                canonical_path: root_str.clone(),
            });
            for entry in jwalk::WalkDir::new(&self.root_dir)
                .skip_hidden(false)
                .follow_links(false)
            {
                let entry = match entry {
                    Ok(e) => e,
                    Err(_) => continue,
                };
                let path = entry.path();
                let is_dir = entry.file_type().is_dir();
                let name = path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let parent = path
                    .parent()
                    .map(|p| p.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let size = entry.metadata().map(|m| m.len()).unwrap_or(0);
                idx.push(&parent, &name, size, 1_700_000_000, is_dir, root_id);
            }
            idx
        }

        fn make_state(&self, root_id: &str, idx: FileIndex) -> AppState {
            let root_str = self.root_str();
            let count = idx.len() as u64;
            let settings = Settings {
                indexed_roots: vec![IndexRoot {
                    id: root_id.to_string(),
                    path: root_str.clone(),
                    display_name: "test".to_string(),
                    enabled: true,
                }],
                ..Default::default()
            };
            let mut runtime = HashMap::new();
            runtime.insert(
                root_id.to_string(),
                IndexRootRuntime {
                    state: RootState::Ready,
                    item_count: count,
                    last_indexed: 1_700_000_123,
                    error: None,
                },
            );
            let last = Some(IndexedSummary {
                roots: vec![root_str],
                timestamp: 1_700_000_123,
            });
            new_test_app_state(idx, settings, last, runtime)
        }
    }

    impl Drop for TestEnv {
        fn drop(&mut self) {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                for p in self.chmod_restore.iter().rev() {
                    let _ = fs::set_permissions(p, fs::Permissions::from_mode(0o700));
                }
            }
            let _ = fs::remove_dir_all(&self.base);
        }
    }

    fn rt() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap()
    }

    fn search_paths(state: &AppState, query: &str) -> (usize, Vec<String>) {
        let idx = state.index.blocking_read();
        let settings = state.settings.blocking_read();
        let enabled: HashSet<String> = settings
            .indexed_roots
            .iter()
            .filter(|r| r.enabled)
            .map(|r| r.id.clone())
            .collect();
        let page = run_search(
            &idx,
            query,
            &SearchFilters::default(),
            &SearchSort::default(),
            0,
            500,
            false,
            true,
            Some(&enabled),
        );
        (page.total, page.items.into_iter().map(|h| h.path).collect())
    }

    #[test]
    fn index01_delete_permanently_removes_file_and_keeps_unrelated_entries() {
        let env = TestEnv::new("del_file");
        let target = env.root_dir.join("obsolete.txt");
        let keep = env.root_dir.join("keep.txt");
        fs::write(&target, b"bye").unwrap();
        fs::write(&keep, b"stay").unwrap();

        let idx = env.build_index_from_disk("r1");
        let initial_len = idx.len();
        let state = env.make_state("r1", idx);

        let (before_total, before_paths) = search_paths(&state, "obsolete");
        assert_eq!(before_total, 1);
        assert!(before_paths.contains(&target.to_string_lossy().to_string()));

        rt().block_on(delete_permanently_in_state(
            vec![target.to_string_lossy().to_string()],
            &state,
            Some(&env.cache_dir),
        ))
        .unwrap();

        assert!(!target.exists());
        assert!(keep.exists());
        let (after_obsolete, _) = search_paths(&state, "obsolete");
        assert_eq!(after_obsolete, 0, "deleted file must vanish from Search");
        let (after_keep, keep_paths) = search_paths(&state, "keep");
        assert_eq!(after_keep, 1);
        assert_eq!(keep_paths, vec![keep.to_string_lossy().to_string()]);
        assert_eq!(state.index.blocking_read().len(), initial_len - 1);
        assert_eq!(
            state.root_runtime.blocking_read()["r1"].item_count,
            (initial_len - 1) as u64
        );
        // No cache existed before delete -> must not spuriously create cache files.
        assert!(!cache::cache_exists_in_dir(&env.cache_dir));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn index01_move_to_trash_removes_file_and_dir_descendants_without_rebuild() {
        let env = TestEnv::new("trash");
        let file = env.root_dir.join("trash-me.txt");
        let project = env.root_dir.join("project");
        let nested = project.join("sub/deep.txt");
        let sibling = env.root_dir.join("project-backup/safe.txt");
        fs::create_dir_all(nested.parent().unwrap()).unwrap();
        fs::create_dir_all(sibling.parent().unwrap()).unwrap();
        fs::write(&file, b"t").unwrap();
        fs::write(&nested, b"n").unwrap();
        fs::write(&sibling, b"s").unwrap();

        let idx = env.build_index_from_disk("r1");
        let initial_len = idx.len();
        let state = env.make_state("r1", idx);

        rt().block_on(move_to_trash_in_state(
            vec![
                file.to_string_lossy().to_string(),
                project.to_string_lossy().to_string(),
            ],
            &state,
            Some(&env.trash_dir),
            Some(&env.cache_dir),
        ))
        .unwrap();

        assert!(!file.exists());
        assert!(!project.exists());
        assert!(sibling.exists());
        assert!(env.trash_dir.join("files/trash-me.txt").exists());
        assert!(env.trash_dir.join("files/project/sub/deep.txt").exists());

        let (_, all_paths) = search_paths(&state, "");
        assert!(!all_paths.iter().any(|p| p.ends_with("trash-me.txt")));
        assert!(!all_paths.iter().any(|p| p.replace(std::path::MAIN_SEPARATOR, "/").ends_with("/project")));
        assert!(!all_paths.iter().any(|p| p.replace(std::path::MAIN_SEPARATOR, "/").contains("/project/")));
        assert!(all_paths.contains(&sibling.to_string_lossy().to_string()));
        assert!(all_paths.contains(&env.root_dir.join("project-backup").to_string_lossy().to_string()));
        // Removed: trash-me.txt, project, project/sub, project/sub/deep.txt (4 items)
        assert_eq!(state.index.blocking_read().len(), initial_len - 4);
        assert_eq!(
            state.root_runtime.blocking_read()["r1"].item_count,
            (initial_len - 4) as u64
        );
    }

    #[test]
    fn index01_delete_directory_respects_path_component_boundary_and_trailing_slash() {
        let env = TestEnv::new("dir_boundary");
        let proj = env.root_dir.join("project");
        let child = proj.join("a/b.txt");
        let backup = env.root_dir.join("project-backup");
        let backup_child = backup.join("keep.txt");
        fs::create_dir_all(child.parent().unwrap()).unwrap();
        fs::create_dir_all(&backup).unwrap();
        fs::write(&child, b"1").unwrap();
        fs::write(&backup_child, b"2").unwrap();

        let idx = env.build_index_from_disk("r1");
        let state = env.make_state("r1", idx);

        // Pass with trailing slash to prove normalization + boundary safety.
        let with_slash = format!("{}/", proj.display());
        rt().block_on(delete_permanently_in_state(
            vec![with_slash],
            &state,
            Some(&env.cache_dir),
        ))
        .unwrap();

        let (_, paths) = search_paths(&state, "project");
        assert!(
            paths.iter().all(|p| p.contains("project-backup")),
            "only project-backup entries may remain, got: {paths:?}"
        );
        assert_eq!(paths.len(), 2);
        assert!(paths.contains(&backup.to_string_lossy().to_string()));
        assert!(paths.contains(&backup_child.to_string_lossy().to_string()));
    }

    #[cfg(unix)]
    #[test]
    fn index01_failed_delete_and_partial_batch_reconcile_only_actual_removals() {
        let mut env = TestEnv::new("partial_batch");
        let good = env.root_dir.join("good.txt");
        let locked_dir = env.root_dir.join("locked");
        let protected = locked_dir.join("protected.txt");
        let after_fail = env.root_dir.join("later.txt");
        fs::create_dir_all(&locked_dir).unwrap();
        fs::write(&good, b"g").unwrap();
        fs::write(&protected, b"p").unwrap();
        fs::write(&after_fail, b"l").unwrap();

        let idx = env.build_index_from_disk("r1");
        let initial_len = idx.len();
        let state = env.make_state("r1", idx);

        // Make locked_dir read+execute only so unlinking protected.txt fails with EACCES.
        env.set_mode(&locked_dir, 0o555);

        // 1. Complete failure on single missing (e.g. unplugged) path must NOT drop indexed entry.
        let ghost_path = env.root_dir.join("unplugged_only.txt");
        {
            let mut idx_w = state.index.blocking_write();
            idx_w.push(&env.root_str(), "unplugged_only.txt", 1, 1, false, "r1");
        }
        let err_missing = rt()
            .block_on(delete_permanently_in_state(
                vec![ghost_path.to_string_lossy().to_string()],
                &state,
                Some(&env.cache_dir),
            ))
            .unwrap_err();
        assert!(err_missing.starts_with(&format!("Delete failed for '{}': ", ghost_path.display())));
        assert_eq!(
            search_paths(&state, "unplugged_only.txt").0,
            1,
            "missing/unplugged entry must not be blindly removed on failed op"
        );

        // 2. Partial batch failure: good.txt succeeds, protected.txt fails, later.txt not reached.
        let err = rt()
            .block_on(delete_permanently_in_state(
                vec![
                    good.to_string_lossy().to_string(),
                    protected.to_string_lossy().to_string(),
                    after_fail.to_string_lossy().to_string(),
                ],
                &state,
                Some(&env.cache_dir),
            ))
            .unwrap_err();
        assert!(err.starts_with(&format!("Delete failed for '{}': ", protected.display())));
        assert!(!good.exists());
        assert!(protected.exists());
        assert!(after_fail.exists());

        assert_eq!(search_paths(&state, "good.txt").0, 0);
        assert_eq!(search_paths(&state, "protected.txt").0, 1);
        assert_eq!(search_paths(&state, "later.txt").0, 1);
        // Only good.txt removed (initial_len + 1 unplugged - 1 good = initial_len)
        assert_eq!(state.index.blocking_read().len(), initial_len);
    }

    #[cfg(unix)]
    #[test]
    fn index01_partial_dir_delete_reconciles_vanished_children_and_preserves_denied_entries() {
        let mut env = TestEnv::new("partial_dir");
        let dir = env.root_dir.join("mixed_dir");
        let removable = dir.join("removable.txt");
        let locked_sub = dir.join("locked_sub");
        let locked_file = locked_sub.join("locked.txt");
        let opaque_sub = dir.join("opaque_sub");
        let opaque_file = opaque_sub.join("secret.txt");
        fs::create_dir_all(&locked_sub).unwrap();
        fs::create_dir_all(&opaque_sub).unwrap();
        fs::write(&removable, b"r").unwrap();
        fs::write(&locked_file, b"k").unwrap();
        fs::write(&opaque_file, b"s").unwrap();

        let mut idx = env.build_index_from_disk("r1");
        // R3: add an initially absent indexed descendant inside mixed_dir;
        // partial directory failure must NOT remove entries that were already
        // absent before the operation.
        idx.push(&dir.to_string_lossy(), "pre_absent.txt", 9, 1, false, "r1");
        let state = env.make_state("r1", idx);

        // Lock locked_sub (0o555: cannot unlink children) and opaque_sub (0o000: EACCES on lstat).
        env.set_mode(&locked_sub, 0o555);
        env.set_mode(&opaque_sub, 0o000);

        let err = rt()
            .block_on(delete_permanently_in_state(
                vec![dir.to_string_lossy().to_string()],
                &state,
                Some(&env.cache_dir),
            ))
            .unwrap_err();
        assert!(err.starts_with(&format!("Delete failed for '{}': ", dir.display())));
        assert!(dir.exists(), "parent dir must still exist after partial failure");
        assert!(!removable.exists(), "removable child was deleted before failure");

        // removable.txt must be reconciled out; surviving, EACCES-protected,
        // and initially-absent entries must remain.
        assert_eq!(search_paths(&state, "removable.txt").0, 0);
        assert_eq!(search_paths(&state, "mixed_dir").0, 6);
        assert_eq!(search_paths(&state, "locked.txt").0, 1);
        assert_eq!(
            search_paths(&state, "pre_absent.txt").0,
            1,
            "initially absent descendant must be preserved on partial dir failure"
        );
        assert_eq!(
            search_paths(&state, "secret.txt").0,
            1,
            "EACCES metadata error must never be treated as proof of absence"
        );
    }

    #[cfg(unix)]
    #[test]
    fn index01_symlink_removal_preserves_target_contents_and_handles_trailing_slash() {
        use std::os::unix::fs::symlink;

        let env = TestEnv::new("symlinks");
        let real_dir = env.root_dir.join("real_target");
        let target_file = real_dir.join("inside.txt");
        fs::create_dir_all(&real_dir).unwrap();
        fs::write(&target_file, b"important").unwrap();

        let link_to_dir = env.root_dir.join("link_to_dir");
        symlink(&real_dir, &link_to_dir).unwrap();

        let link_for_trash = env.root_dir.join("link_for_trash");
        symlink(&real_dir, &link_for_trash).unwrap();

        let link_trailing = env.root_dir.join("link_trailing");
        symlink(&real_dir, &link_trailing).unwrap();

        let dangling = env.root_dir.join("dangling_link");
        symlink(env.root_dir.join("does_not_exist"), &dangling).unwrap();

        let idx = env.build_index_from_disk("r1");
        let state = env.make_state("r1", idx);

        // 1. Delete symlink-to-dir -> removes ONLY symlink; real_target & inside.txt intact.
        rt().block_on(delete_permanently_in_state(
            vec![link_to_dir.to_string_lossy().to_string()],
            &state,
            Some(&env.cache_dir),
        ))
        .unwrap();
        assert!(fs::symlink_metadata(&link_to_dir).is_err());
        assert!(target_file.exists());
        assert_eq!(search_paths(&state, "link_to_dir").0, 0);
        assert_eq!(search_paths(&state, "real_target").0, 2); // real_target + inside.txt
        assert_eq!(search_paths(&state, "inside.txt").0, 1);

        // 2. Trash symlink-to-dir -> removes ONLY symlink; real_target & inside.txt intact.
        #[cfg(target_os = "linux")]
        {
            rt().block_on(move_to_trash_in_state(
                vec![link_for_trash.to_string_lossy().to_string()],
                &state,
                Some(&env.trash_dir),
                Some(&env.cache_dir),
            ))
            .unwrap();
            assert!(fs::symlink_metadata(&link_for_trash).is_err());
            assert!(target_file.exists());
            assert_eq!(search_paths(&state, "link_for_trash").0, 0);
            assert_eq!(search_paths(&state, "inside.txt").0, 1);
        }

        // 3. Delete dangling symlink -> removes ONLY dangling link.
        rt().block_on(delete_permanently_in_state(
            vec![dangling.to_string_lossy().to_string()],
            &state,
            Some(&env.cache_dir),
        ))
        .unwrap();
        assert!(fs::symlink_metadata(&dangling).is_err());
        assert_eq!(search_paths(&state, "dangling_link").0, 0);

        // 4. Delete symlink-to-dir WITH trailing slash -> fails safely without wiping target!
        let trailing = format!("{}/", link_trailing.display());
        let err = rt()
            .block_on(delete_permanently_in_state(
                vec![trailing],
                &state,
                Some(&env.cache_dir),
            ))
            .unwrap_err();
        assert!(err.starts_with(&format!("Delete failed for '{}/': ", link_trailing.display())));
        assert!(fs::symlink_metadata(&link_trailing).is_ok());
        assert!(target_file.exists(), "target contents must NOT be destroyed via trailing-slash symlink");
        assert_eq!(search_paths(&state, "link_trailing").0, 1);
        assert_eq!(search_paths(&state, "inside.txt").0, 1);
    }

    #[cfg(unix)]
    #[test]
    fn index01_ancestor_symlink_delete_reconciles_canonical_index_entry() {
        use std::os::unix::fs::symlink;

        let env = TestEnv::new("ancestor_sym");
        let sub = env.root_dir.join("sub");
        fs::create_dir_all(&sub).unwrap();
        let real_file = sub.join("via-alias.txt");
        fs::write(&real_file, b"alias").unwrap();

        let alias_root = env.base.join("alias_root");
        symlink(&env.root_dir, &alias_root).unwrap();

        let idx = env.build_index_from_disk("r1");
        let state = env.make_state("r1", idx);
        assert_eq!(search_paths(&state, "via-alias.txt").0, 1);

        // Delete through the symlinked ancestor path while FileIndex stores canonical path.
        let alias_file = alias_root.join("sub/via-alias.txt");
        rt().block_on(delete_permanently_in_state(
            vec![alias_file.to_string_lossy().to_string()],
            &state,
            Some(&env.cache_dir),
        ))
        .unwrap();

        assert!(!real_file.exists());
        assert_eq!(search_paths(&state, "via-alias.txt").0, 0);
    }

    #[test]
    fn index01_duplicate_roots_and_overlapping_batch_keep_counts_exact() {
        let env = TestEnv::new("dup_roots");
        let dir = env.root_dir.join("shared");
        let child = dir.join("doc.txt");
        fs::create_dir_all(&dir).unwrap();
        fs::write(&child, b"d").unwrap();

        let mut idx = FileIndex::default();
        let root_str = env.root_str();
        for rid in ["r1", "r2"] {
            idx.upsert_root(RootMeta {
                id: rid.to_string(),
                path: root_str.clone(),
                canonical_path: root_str.clone(),
            });
            idx.push(&root_str, "shared", 0, 1, true, rid);
            idx.push(&dir.to_string_lossy(), "doc.txt", 1, 1, false, rid);
            idx.push(&root_str, "stay.txt", 1, 1, false, rid);
        }

        let settings = Settings {
            indexed_roots: vec![
                IndexRoot {
                    id: "r1".into(),
                    path: root_str.clone(),
                    display_name: "r1".into(),
                    enabled: true,
                },
                IndexRoot {
                    id: "r2".into(),
                    path: root_str.clone(),
                    display_name: "r2".into(),
                    enabled: true,
                },
            ],
            ..Default::default()
        };
        let mut runtime = HashMap::new();
        for rid in ["r1", "r2"] {
            runtime.insert(
                rid.to_string(),
                IndexRootRuntime {
                    state: RootState::Ready,
                    item_count: 3,
                    last_indexed: 100,
                    error: None,
                },
            );
        }
        let state = new_test_app_state(idx, settings, None, runtime);

        // Overlapping removal: both `shared` and `shared/doc.txt`.
        let removals = vec![
            PendingScanRemoval::Removed {
                probe_path: dir.to_string_lossy().to_string(),
                removal: IndexRemoval {
                    paths: vec![dir.to_string_lossy().to_string()],
                    is_dir: true,
                },
            },
            PendingScanRemoval::Removed {
                probe_path: child.to_string_lossy().to_string(),
                removal: IndexRemoval {
                    paths: vec![child.to_string_lossy().to_string()],
                    is_dir: false,
                },
            },
        ];
        rt().block_on(reconcile_index_removals(&state, &removals, Some(&env.cache_dir)));

        assert_eq!(search_paths(&state, "shared").0, 0);
        assert_eq!(search_paths(&state, "doc.txt").0, 0);
        assert_eq!(search_paths(&state, "stay.txt").0, 2);
        let rt_map = state.root_runtime.blocking_read();
        assert_eq!(rt_map["r1"].item_count, 1);
        assert_eq!(rt_map["r2"].item_count, 1);
    }

    #[test]
    fn index01_active_scan_does_not_resurrect_deleted_file_and_preserves_recreated_file() {
        let env = TestEnv::new("active_scan");
        let deleted_mid_scan = env.root_dir.join("deleted_mid_scan.txt");
        let recreated_mid_scan = env.root_dir.join("recreated_mid_scan.txt");
        let untouched = env.root_dir.join("untouched.txt");
        fs::write(&deleted_mid_scan, b"v1").unwrap();
        fs::write(&recreated_mid_scan, b"v1").unwrap();
        fs::write(&untouched, b"keep").unwrap();

        let initial_idx = env.build_index_from_disk("r1");
        let state = env.make_state("r1", initial_idx);

        // Simulate an active scan that ALREADY walked all 3 files before the user deletes 2 of them.
        let scan_job_id = "job-active-1".to_string();
        *state.current_index_job.blocking_write() = Some(scan_job_id.clone());
        let walked_index = env.build_index_from_disk("r1");
        let walked_len = walked_index.len() as u64;
        let mut summary = ScanComplete {
            job_id: scan_job_id.clone(),
            total_files: 3,
            total_dirs: walked_len - 3,
            elapsed_ms: 10,
            roots: vec![env.root_str()],
            per_root: vec![RootResult {
                root_id: "r1".to_string(),
                path: env.root_str(),
                canonical_path: env.root_str(),
                item_count: walked_len,
                files: 3,
                dirs: walked_len - 3,
                error: None,
                covered_by: None,
            }],
        };

        // Mid-scan: user deletes both files via Cove.
        rt().block_on(delete_permanently_in_state(
            vec![
                deleted_mid_scan.to_string_lossy().to_string(),
                recreated_mid_scan.to_string_lossy().to_string(),
            ],
            &state,
            Some(&env.cache_dir),
        ))
        .unwrap();
        assert_eq!(search_paths(&state, "deleted_mid_scan.txt").0, 0);
        assert_eq!(search_paths(&state, "recreated_mid_scan.txt").0, 0);

        // External process recreates `recreated_mid_scan.txt` before the active scan finishes!
        fs::write(&recreated_mid_scan, b"v2-recreated").unwrap();

        // Active scan now finishes and publishes.
        let published = rt().block_on(publish_scan_result(
            &state,
            &scan_job_id,
            walked_index,
            &mut summary,
            Some(&env.cache_dir),
        ));
        assert!(published);

        // deleted_mid_scan.txt MUST NOT be resurrected; recreated_mid_scan.txt & untouched.txt MUST be searchable.
        assert_eq!(
            search_paths(&state, "deleted_mid_scan.txt").0,
            0,
            "active scan must not resurrect file deleted mid-scan"
        );
        assert_eq!(
            search_paths(&state, "recreated_mid_scan.txt").0,
            1,
            "file recreated before scan publish must not be dropped by replay"
        );
        assert_eq!(search_paths(&state, "untouched.txt").0, 1);
        assert_eq!(summary.total_files, 2);
        assert_eq!(state.root_runtime.blocking_read()["r1"].item_count, walked_len - 1);

        // Persisted cache written by scan publish must also not contain deleted_mid_scan.txt.
        let (_, loaded) = cache::load_cache_in_dir(&env.cache_dir, None).unwrap();
        let enabled: HashSet<String> = std::iter::once("r1".to_string()).collect();
        let hit = run_search(
            &loaded,
            "deleted_mid_scan.txt",
            &SearchFilters::default(),
            &SearchSort::default(),
            0,
            50,
            false,
            true,
            Some(&enabled),
        );
        assert_eq!(hit.total, 0);
    }

    #[test]
    fn index01_active_scan_recreated_dir_and_unindexed_mid_scan_deletion() {
        let env = TestEnv::new("active_scan_dir");
        let dir = env.root_dir.join("reborn");
        let old_child = dir.join("old.txt");
        let fresh_file = env.root_dir.join("brand_new.txt");
        fs::create_dir_all(&dir).unwrap();
        fs::write(&old_child, b"old").unwrap();

        // Prior index has `reborn/old.txt`, NOT `brand_new.txt`.
        let initial_idx = env.build_index_from_disk("r1");
        let state = env.make_state("r1", initial_idx);

        // `brand_new.txt` appears and gets walked by active scan `job-2`.
        fs::write(&fresh_file, b"new").unwrap();
        let scan_job_id = "job-active-2".to_string();
        *state.current_index_job.blocking_write() = Some(scan_job_id.clone());
        let walked_index = env.build_index_from_disk("r1");
        let walked_len = walked_index.len() as u64;
        let mut summary = ScanComplete {
            job_id: scan_job_id.clone(),
            total_files: 2,
            total_dirs: walked_len - 2,
            elapsed_ms: 5,
            roots: vec![env.root_str()],
            per_root: vec![RootResult {
                root_id: "r1".to_string(),
                path: env.root_str(),
                canonical_path: env.root_str(),
                item_count: walked_len,
                files: 2,
                dirs: walked_len - 2,
                error: None,
                covered_by: None,
            }],
        };

        // Mid-scan: delete BOTH `reborn/` and `brand_new.txt` (even though `brand_new.txt`
        // wasn't in the prior index!).
        rt().block_on(delete_permanently_in_state(
            vec![
                dir.to_string_lossy().to_string(),
                fresh_file.to_string_lossy().to_string(),
            ],
            &state,
            Some(&env.cache_dir),
        ))
        .unwrap();

        // External process recreates `reborn/` (empty, without `old.txt`) before scan publishes.
        fs::create_dir_all(&dir).unwrap();

        let published = rt().block_on(publish_scan_result(
            &state,
            &scan_job_id,
            walked_index,
            &mut summary,
            Some(&env.cache_dir),
        ));
        assert!(published);

        // `brand_new.txt` and `reborn/old.txt` must be gone; recreated `reborn` dir survives.
        assert_eq!(search_paths(&state, "brand_new.txt").0, 0);
        assert_eq!(search_paths(&state, "old.txt").0, 0);
        assert_eq!(search_paths(&state, "reborn").0, 1);
    }

    fn make_scan_summary(job_id: &str, env: &TestEnv, walked: &FileIndex) -> ScanComplete {
        let (files, dirs) = walked.root_tallies().get("r1").copied().unwrap_or((0, 0));
        ScanComplete {
            job_id: job_id.to_string(),
            total_files: files,
            total_dirs: dirs,
            elapsed_ms: 5,
            roots: vec![env.root_str()],
            per_root: vec![RootResult {
                root_id: "r1".to_string(),
                path: env.root_str(),
                canonical_path: env.root_str(),
                item_count: files + dirs,
                files,
                dirs,
                error: None,
                covered_by: None,
            }],
        }
    }

    #[cfg(unix)]
    #[test]
    fn index01_active_scan_partial_dir_failure_does_not_resurrect_walked_only_child() {
        let mut env = TestEnv::new("active_partial_dir");
        let dir = env.root_dir.join("mixed");
        let locked_sub = dir.join("locked_sub");
        let protected = locked_sub.join("protected.txt");
        fs::create_dir_all(&locked_sub).unwrap();
        fs::write(&protected, b"p").unwrap();

        // Prior live index knows only `mixed` and `locked_sub/protected.txt`.
        let initial_idx = env.build_index_from_disk("r1");
        let state = env.make_state("r1", initial_idx);

        // A new child appears on disk and is walked by the active scan (absent from prior live index).
        let walked_only = dir.join("walked_only.txt");
        fs::write(&walked_only, b"new").unwrap();
        let job_id = "job-partial-dir".to_string();
        *state.current_index_job.blocking_write() = Some(job_id.clone());
        let walked_index = env.build_index_from_disk("r1");
        let mut summary = make_scan_summary(&job_id, &env, &walked_index);

        // Lock locked_sub so `delete_permanently(mixed)` removes walked_only.txt then fails.
        env.set_mode(&locked_sub, 0o555);
        let err = rt()
            .block_on(delete_permanently_in_state(
                vec![dir.to_string_lossy().to_string()],
                &state,
                Some(&env.cache_dir),
            ))
            .unwrap_err();
        assert!(err.starts_with(&format!("Delete failed for '{}': ", dir.display())));
        assert!(!walked_only.exists());
        assert!(protected.exists());

        // Scan publication must reconcile the partial-dir intent and NOT resurrect walked_only.txt.
        let published = rt().block_on(publish_scan_result(
            &state,
            &job_id,
            walked_index,
            &mut summary,
            Some(&env.cache_dir),
        ));
        assert!(published);
        assert_eq!(
            search_paths(&state, "walked_only.txt").0,
            0,
            "partial dir failure must not let active scan resurrect a vanished walked-only child"
        );
        assert_eq!(search_paths(&state, "protected.txt").0, 1);
    }

    #[cfg(unix)]
    #[test]
    fn index01_active_scan_publishing_between_capture_and_reconcile_does_not_resurrect_child() {
        use std::sync::{Arc, Barrier};

        let mut env = TestEnv::new("active_barrier_b1");
        let dir = env.root_dir.join("mixed");
        let locked_sub = dir.join("locked_sub");
        let protected = locked_sub.join("protected.txt");
        fs::create_dir_all(&locked_sub).unwrap();
        fs::write(&protected, b"p").unwrap();

        // Build prior live index on `r1` (no `walked_only.txt`), plus an un-replaced
        // root `r2` carrying:
        //   - `r2_pre_absent.txt` (distinct path)
        //   - `shared_absent.txt` (IDENTICAL path to a file walked by `r1` that
        //     disappears BEFORE mutation capture — proving generation-derived
        //     reconciliation removes ONLY the newly published `r1` row and
        //     preserves `r2`'s pre-absent row).
        let mut initial_idx = env.build_index_from_disk("r1");
        initial_idx.upsert_root(RootMeta {
            id: "r2".into(),
            path: env.root_str(),
            canonical_path: env.root_str(),
        });
        initial_idx.push(&dir.to_string_lossy(), "r2_pre_absent.txt", 1, 1, false, "r2");
        initial_idx.push(&dir.to_string_lossy(), "shared_absent.txt", 1, 1, false, "r2");

        let settings = Settings {
            indexed_roots: vec![
                IndexRoot {
                    id: "r1".into(),
                    path: env.root_str(),
                    display_name: "r1".into(),
                    enabled: true,
                },
                IndexRoot {
                    id: "r2".into(),
                    path: env.root_str(),
                    display_name: "r2".into(),
                    enabled: true,
                },
            ],
            ..Default::default()
        };
        let mut runtime = HashMap::new();
        runtime.insert(
            "r1".into(),
            IndexRootRuntime {
                state: RootState::Ready,
                item_count: (initial_idx.len() - 2) as u64,
                last_indexed: 1_700_000_123,
                error: None,
            },
        );
        runtime.insert(
            "r2".into(),
            IndexRootRuntime {
                state: RootState::Ready,
                item_count: 2,
                last_indexed: 1_700_000_123,
                error: None,
            },
        );
        let state = new_test_app_state(
            initial_idx,
            settings,
            Some(IndexedSummary {
                roots: vec![env.root_str()],
                timestamp: 1_700_000_123,
            }),
            runtime,
        );

        // Both `walked_only.txt` and `shared_absent.txt` exist when active scan `job-b1`
        // walks `r1`, then `shared_absent.txt` disappears externally BEFORE capture.
        let walked_only = dir.join("walked_only.txt");
        let shared_absent = dir.join("shared_absent.txt");
        fs::write(&walked_only, b"new").unwrap();
        fs::write(&shared_absent, b"shared").unwrap();
        let job_id = "job-b1".to_string();
        *state.current_index_job.blocking_write() = Some(job_id.clone());
        let walked_index = env.build_index_from_disk("r1");
        let mut summary = make_scan_summary(&job_id, &env, &walked_index);
        fs::remove_file(&shared_absent).unwrap();

        env.set_mode(&locked_sub, 0o555);

        let before_publish = Arc::new(Barrier::new(2));
        let after_publish = Arc::new(Barrier::new(2));
        let b1_pub = before_publish.clone();
        let b2_pub = after_publish.clone();

        let runtime_exec = rt();
        let state_pub = state.clone();
        let cache_pub = env.cache_dir.clone();
        let job_pub = job_id.clone();

        // Task A: waits until capture + partial delete complete, then publishes scan `job-b1`
        // (installing `walked_only.txt` into live index + cache and clearing current_index_job)
        // BEFORE releasing Task B into `reconcile_index_removals`.
        let pub_handle = runtime_exec.spawn(async move {
            tokio::task::spawn_blocking(move || b1_pub.wait()).await.unwrap();
            let published = publish_scan_result(
                &state_pub,
                &job_pub,
                walked_index,
                &mut summary,
                Some(&cache_pub),
            )
            .await;
            assert!(published);
            tokio::task::spawn_blocking(move || b2_pub.wait()).await.unwrap();
        });

        let dir_str = dir.to_string_lossy().to_string();
        let del_res = runtime_exec.block_on(delete_permanently_in_state_with_hook(
            vec![dir_str],
            &state,
            Some(&env.cache_dir),
            move || {
                before_publish.wait();
                after_publish.wait();
            },
        ));
        runtime_exec.block_on(pub_handle).unwrap();

        assert!(del_res
            .unwrap_err()
            .starts_with(&format!("Delete failed for '{}': ", dir.display())));
        assert!(!walked_only.exists());
        assert!(protected.exists());

        // `walked_only.txt` must be gone from BOTH live Search AND persisted cache;
        // surviving `protected.txt` and un-replaced `r2_pre_absent.txt` must remain.
        assert_eq!(
            search_paths(&state, "walked_only.txt").0,
            0,
            "scan published between capture and reconcile must not resurrect walked_only.txt"
        );
        assert_eq!(search_paths(&state, "protected.txt").0, 1);
        assert_eq!(
            search_paths(&state, "r2_pre_absent.txt").0,
            1,
            "un-replaced root pre-absent entry must remain preserved"
        );

        let enabled: HashSet<String> = ["r1".to_string(), "r2".to_string()].into_iter().collect();
        // Same-path cross-root check: `r1`'s `shared_absent.txt` removed, `r2`'s preserved!
        let live_shared = run_search(
            &state.index.blocking_read(),
            "shared_absent.txt",
            &SearchFilters::default(),
            &SearchSort::default(),
            0,
            50,
            false,
            true,
            Some(&enabled),
        );
        assert_eq!(live_shared.total, 1, "only r2 shared_absent.txt must remain live");
        assert_eq!(live_shared.items[0].root_id, "r2");
        assert_eq!(state.root_runtime.blocking_read()["r2"].item_count, 2);

        let (_, reloaded) = cache::load_cache_in_dir(&env.cache_dir, Some(&enabled)).unwrap();
        let cached_walked_only = run_search(
            &reloaded,
            "walked_only.txt",
            &SearchFilters::default(),
            &SearchSort::default(),
            0,
            50,
            false,
            true,
            Some(&enabled),
        );
        assert_eq!(
            cached_walked_only.total, 0,
            "persisted cache must not retain walked_only.txt"
        );
        let cached_shared = run_search(
            &reloaded,
            "shared_absent.txt",
            &SearchFilters::default(),
            &SearchSort::default(),
            0,
            50,
            false,
            true,
            Some(&enabled),
        );
        assert_eq!(cached_shared.total, 1, "persisted cache must preserve r2 shared_absent.txt");
        assert_eq!(cached_shared.items[0].root_id, "r2");
    }

    #[cfg(unix)]
    #[test]
    fn index01_active_scan_dir_recreated_as_symlink_or_file_drops_old_descendants() {
        use std::os::unix::fs::symlink;

        let env = TestEnv::new("active_recreate_sym");
        let tree_sym = env.root_dir.join("tree_sym");
        let tree_file = env.root_dir.join("tree_file");
        let tree_nested = env.root_dir.join("tree_nested");
        let nested_branch = tree_nested.join("branch");
        let nested_was_dir = tree_nested.join("was_dir");
        let external_target = env.root_dir.join("external_target");
        fs::create_dir_all(&tree_sym).unwrap();
        fs::create_dir_all(&tree_file).unwrap();
        fs::create_dir_all(&nested_branch).unwrap();
        fs::create_dir_all(&nested_was_dir).unwrap();
        fs::create_dir_all(&external_target).unwrap();
        fs::write(tree_sym.join("old.txt"), b"old").unwrap();
        fs::write(tree_file.join("old2.txt"), b"old2").unwrap();
        fs::write(nested_branch.join("old.txt"), b"nested-old").unwrap();
        fs::write(nested_was_dir.join("stale.txt"), b"nested-stale").unwrap();
        // Put a same-named `old.txt` inside external_target to prove neither
        // top-level nor nested recreated symlinks dereference into external_target.
        fs::write(external_target.join("old.txt"), b"target").unwrap();

        let initial_idx = env.build_index_from_disk("r1");
        let state = env.make_state("r1", initial_idx);

        let job_id = "job-recreate-sym".to_string();
        *state.current_index_job.blocking_write() = Some(job_id.clone());
        let walked_index = env.build_index_from_disk("r1");
        let mut summary = make_scan_summary(&job_id, &env, &walked_index);

        rt().block_on(delete_permanently_in_state(
            vec![
                tree_sym.to_string_lossy().to_string(),
                tree_file.to_string_lossy().to_string(),
                tree_nested.to_string_lossy().to_string(),
            ],
            &state,
            Some(&env.cache_dir),
        ))
        .unwrap();

        // Top-level recreations: symlink and regular file.
        symlink(&external_target, &tree_sym).unwrap();
        fs::write(&tree_file, b"now a regular file").unwrap();
        // B2 nested recreation: real parent dir containing a symlink replacing `branch`
        // (target has same-named `old.txt`) and a regular file replacing `was_dir`.
        fs::create_dir_all(&tree_nested).unwrap();
        symlink(&external_target, &nested_branch).unwrap();
        fs::write(&nested_was_dir, b"now a nested regular file").unwrap();

        let published = rt().block_on(publish_scan_result(
            &state,
            &job_id,
            walked_index,
            &mut summary,
            Some(&env.cache_dir),
        ));
        assert!(published);

        // Recreated leaves survive; all old descendants under symlink/file replacements vanish.
        assert_eq!(search_paths(&state, "tree_sym").0, 1);
        assert_eq!(search_paths(&state, "tree_file").0, 1);
        assert_eq!(search_paths(&state, "old2.txt").0, 0);
        assert_eq!(search_paths(&state, "stale.txt").0, 0);
        assert_eq!(search_paths(&state, "branch").0, 1);
        assert_eq!(search_paths(&state, "was_dir").0, 1);
        let (old_count, old_paths) = search_paths(&state, "old.txt");
        assert_eq!(old_count, 1, "only external_target/old.txt may remain: {old_paths:?}");
        assert_eq!(
            old_paths,
            vec![external_target.join("old.txt").to_string_lossy().to_string()]
        );
    }

    #[test]
    fn index01_persisted_cache_does_not_resurrect_deleted_entries_after_restart() {
        let env = TestEnv::new("cache_restart");
        let doomed = env.root_dir.join("doomed.txt");
        let survivor = env.root_dir.join("survivor.txt");
        fs::write(&doomed, b"1").unwrap();
        fs::write(&survivor, b"2").unwrap();

        let idx = env.build_index_from_disk("r1");
        let initial_len = idx.len();
        cache::save_cache_in_dir(
            &env.cache_dir,
            &idx,
            cache::CacheTimestamp::Preserve(Some(1_700_000_123)),
        )
        .unwrap();
        let state = env.make_state("r1", idx);

        rt().block_on(delete_permanently_in_state(
            vec![doomed.to_string_lossy().to_string()],
            &state,
            Some(&env.cache_dir),
        ))
        .unwrap();

        // Simulate restart: load directly from disk cache into a fresh FileIndex.
        let enabled: HashSet<String> = std::iter::once("r1".to_string()).collect();
        let (info, reloaded) = cache::load_cache_in_dir(&env.cache_dir, Some(&enabled)).unwrap();
        assert_eq!(info.timestamp, 1_700_000_123, "incremental removal must preserve original scan timestamp");
        assert_eq!(info.entry_count, initial_len - 1);
        assert_eq!(reloaded.len(), initial_len - 1);
        assert_eq!(info.root_meta[0].item_count, (initial_len - 1) as u64);

        let doomed_hits = run_search(
            &reloaded,
            "doomed.txt",
            &SearchFilters::default(),
            &SearchSort::default(),
            0,
            50,
            false,
            true,
            Some(&enabled),
        );
        let survivor_hits = run_search(
            &reloaded,
            "survivor.txt",
            &SearchFilters::default(),
            &SearchSort::default(),
            0,
            50,
            false,
            true,
            Some(&enabled),
        );
        assert_eq!(doomed_hits.total, 0, "deleted file must not resurrect after restart");
        assert_eq!(survivor_hits.total, 1);
    }

    #[test]
    fn index01_perf_synthetic_reconciliation_and_cache_measurement() {
        use std::time::Instant;

        let dir = std::env::temp_dir().join(format!("cove_index01_perf_{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();

        let n_entries = 100_000usize;
        let mut idx = FileIndex::default();
        idx.upsert_root(RootMeta {
            id: "r1".to_string(),
            path: "/synthetic".to_string(),
            canonical_path: "/synthetic".to_string(),
        });
        for i in 0..n_entries {
            let folder = format!("/synthetic/dir_{:04}", i / 50);
            let name = format!("file_{i:06}.txt");
            idx.push(&folder, &name, 1024, 1_700_000_000, false, "r1");
        }
        // Add 1 directory with 20 descendants to remove.
        idx.push("/synthetic", "remove_me", 0, 1_700_000_000, true, "r1");
        for j in 0..20 {
            idx.push(
                "/synthetic/remove_me/sub",
                &format!("gone_{j}.txt"),
                512,
                1_700_000_000,
                false,
                "r1",
            );
        }
        idx.push("/synthetic/remove_me", "sub", 0, 1_700_000_000, true, "r1");

        let total_before = idx.len();
        let t0 = Instant::now();
        let report = idx.remove_paths(&[
            IndexRemoval {
                paths: vec!["/synthetic/dir_0000/file_000000.txt".to_string()],
                is_dir: false,
            },
            IndexRemoval {
                paths: vec!["/synthetic/remove_me".to_string()],
                is_dir: true,
            },
        ]);
        let reconcile_us = t0.elapsed().as_micros();

        let t1 = Instant::now();
        let enabled: HashSet<String> = std::iter::once("r1".to_string()).collect();
        let post_search = run_search(
            &idx,
            "remove_me",
            &SearchFilters::default(),
            &SearchSort::default(),
            0,
            250,
            false,
            true,
            Some(&enabled),
        );
        let search_us = t1.elapsed().as_micros();

        let t2 = Instant::now();
        cache::save_cache_in_dir(
            &dir,
            &idx,
            cache::CacheTimestamp::Preserve(Some(1_700_000_000)),
        )
        .unwrap();
        let cache_ms = t2.elapsed().as_millis();

        let _ = fs::remove_dir_all(&dir);

        // End-to-end directory mutation timing (capture + pre_existing_subtree +
        // remove_dir_all + remove_paths + persisted cache update + search refresh).
        let env = TestEnv::new("perf_e2e");
        let real_dir = env.root_dir.join("remove_me_real");
        let real_sub = real_dir.join("sub");
        fs::create_dir_all(&real_sub).unwrap();
        for j in 0..20 {
            fs::write(real_sub.join(format!("gone_{j}.txt")), b"payload").unwrap();
        }
        let mut e2e_idx = FileIndex::default();
        let root_str = env.root_str();
        e2e_idx.upsert_root(RootMeta {
            id: "r1".into(),
            path: root_str.clone(),
            canonical_path: root_str.clone(),
        });
        for i in 0..n_entries {
            let folder = format!("{root_str}/dir_{:04}", i / 50);
            let name = format!("file_{i:06}.txt");
            e2e_idx.push(&folder, &name, 1024, 1_700_000_000, false, "r1");
        }
        e2e_idx.push(&root_str, "remove_me_real", 0, 1_700_000_000, true, "r1");
        e2e_idx.push(&real_dir.to_string_lossy(), "sub", 0, 1_700_000_000, true, "r1");
        for j in 0..20 {
            e2e_idx.push(
                &real_sub.to_string_lossy(),
                &format!("gone_{j}.txt"),
                7,
                1_700_000_000,
                false,
                "r1",
            );
        }
        cache::save_cache_in_dir(
            &env.cache_dir,
            &e2e_idx,
            cache::CacheTimestamp::Preserve(Some(1_700_000_000)),
        )
        .unwrap();
        let e2e_state = env.make_state("r1", e2e_idx);
        let t_e2e = Instant::now();
        rt().block_on(delete_permanently_in_state(
            vec![real_dir.to_string_lossy().to_string()],
            &e2e_state,
            Some(&env.cache_dir),
        ))
        .unwrap();
        let e2e_ms = t_e2e.elapsed().as_millis();
        assert_eq!(search_paths(&e2e_state, "remove_me_real").0, 0);
        assert_eq!(e2e_state.index.blocking_read().len(), n_entries);

        eprintln!(
            "[INDEX-01 perf] entries_before={} removed={} entries_after={} reconcile={}us ({:.2}ms) search_refresh={}us ({:.2}ms) cache_save={}ms e2e_dir_delete_with_cache={}ms",
            total_before,
            report.removed_total,
            idx.len(),
            reconcile_us,
            reconcile_us as f64 / 1000.0,
            search_us,
            search_us as f64 / 1000.0,
            cache_ms,
            e2e_ms
        );
        assert_eq!(report.removed_total, 23);
        assert_eq!(post_search.total, 0);
        assert_eq!(idx.len(), n_entries - 1);
    }
}

#[cfg(test)]
mod index02_reconciliation_tests {
    use super::*;
    use crate::index::{FileIndex, RootMeta};
    use crate::rename::RenameRule;
    use crate::roots::{IndexRootRuntime, RootState};
    use crate::search::{search as run_search, SearchFilters, SearchSort};
    use crate::settings::{IndexRoot, Settings};
    use crate::state::{hydrate_from_cache_in_dir, new_test_app_state};
    use crate::walker::{RootResult, ScanComplete};
    use std::collections::{HashMap, HashSet};
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Barrier};

    struct TestEnv {
        base: PathBuf,
        root_dir: PathBuf,
        root2_dir: PathBuf,
        outside_dir: PathBuf,
        cache_dir: PathBuf,
        chmod_restore: Vec<PathBuf>,
    }

    impl TestEnv {
        fn new(tag: &str) -> Self {
            let base = std::env::temp_dir()
                .join(format!("cove_index02_{tag}_{}", uuid::Uuid::new_v4()));
            let root_dir = base.join("root1");
            let root2_dir = base.join("root2");
            let outside_dir = base.join("outside");
            let cache_dir = base.join("cache");
            fs::create_dir_all(&root_dir).unwrap();
            fs::create_dir_all(&root2_dir).unwrap();
            fs::create_dir_all(&outside_dir).unwrap();
            fs::create_dir_all(&cache_dir).unwrap();
            let root_dir = dunce::canonicalize(&root_dir).unwrap_or(root_dir);
            let root2_dir = dunce::canonicalize(&root2_dir).unwrap_or(root2_dir);
            let outside_dir = dunce::canonicalize(&outside_dir).unwrap_or(outside_dir);
            Self {
                base,
                root_dir,
                root2_dir,
                outside_dir,
                cache_dir,
                chmod_restore: Vec::new(),
            }
        }

        #[cfg(unix)]
        fn set_mode(&mut self, p: &Path, mode: u32) {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(p, fs::Permissions::from_mode(mode)).unwrap();
            self.chmod_restore.push(p.to_path_buf());
        }

        fn build_index_for_roots(
            &self,
            roots: &[(&str, &Path)],
            excluded: &[String],
        ) -> FileIndex {
            let mut idx = FileIndex::default();
            for (rid, dir) in roots {
                let canon = dunce::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
                let canon_str = canon.to_string_lossy().to_string();
                idx.upsert_root(RootMeta {
                    id: (*rid).to_string(),
                    path: canon_str.clone(),
                    canonical_path: canon_str,
                });
                let walk = walker::walk_subtree_entries(&canon, excluded);
                for entry in walk.entries {
                    idx.push(
                        &entry.parent,
                        &entry.name,
                        entry.size,
                        entry.mtime,
                        entry.is_dir,
                        rid,
                    );
                }
            }
            idx
        }

        fn make_state_for_roots(
            &self,
            roots: &[(&str, &Path, bool)],
            idx: FileIndex,
            excluded: Vec<String>,
        ) -> AppState {
            let tallies = idx.root_tallies();
            let mut configured = Vec::new();
            let mut runtime = HashMap::new();
            let mut summary_roots = Vec::new();
            for (rid, dir, enabled) in roots {
                let canon = dunce::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
                let canon_str = canon.to_string_lossy().to_string();
                configured.push(IndexRoot {
                    id: (*rid).to_string(),
                    path: canon_str.clone(),
                    display_name: (*rid).to_string(),
                    enabled: *enabled,
                });
                let (files, dirs) = tallies.get(*rid).copied().unwrap_or((0, 0));
                runtime.insert(
                    (*rid).to_string(),
                    IndexRootRuntime {
                        state: RootState::Ready,
                        item_count: files + dirs,
                        last_indexed: 1_700_000_200,
                        error: None,
                    },
                );
                if *enabled {
                    summary_roots.push(canon_str);
                }
            }
            let settings = Settings {
                indexed_roots: configured,
                excluded_patterns: excluded,
                ..Default::default()
            };
            let last = Some(IndexedSummary {
                roots: summary_roots,
                timestamp: 1_700_000_200,
            });
            new_test_app_state(idx, settings, last, runtime)
        }
    }

    impl Drop for TestEnv {
        fn drop(&mut self) {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                for p in self.chmod_restore.iter().rev() {
                    let _ = fs::set_permissions(p, fs::Permissions::from_mode(0o700));
                }
            }
            let _ = fs::remove_dir_all(&self.base);
        }
    }

    fn rt() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap()
    }

    fn search_hits(state: &AppState, query: &str) -> Vec<crate::index::SearchHit> {
        // Windows index paths use native separators, and Search does not normalize '/' queries.
        // Fixtures must therefore use native separators.
        let query = query.replace('/', &std::path::MAIN_SEPARATOR.to_string());
        let idx = state.index.blocking_read();
        let settings = state.settings.blocking_read();
        let enabled: HashSet<String> = settings
            .indexed_roots
            .iter()
            .filter(|r| r.enabled)
            .map(|r| r.id.clone())
            .collect();
        run_search(
            &idx,
            &query,
            &SearchFilters::default(),
            &SearchSort::default(),
            0,
            500,
            false,
            true,
            Some(&enabled),
        )
        .items
    }

    fn search_paths(state: &AppState, query: &str) -> Vec<String> {
        search_hits(state, query).into_iter().map(|h| h.path).collect()
    }

    fn make_scan_summary_multi(
        job_id: &str,
        walked: &FileIndex,
        roots: &[(&str, &Path, Option<&str>)],
    ) -> ScanComplete {
        let tallies = walked.root_tallies();
        let mut total_files = 0u64;
        let mut total_dirs = 0u64;
        let mut per_root = Vec::new();
        let mut canonical_roots = Vec::new();
        for (rid, dir, err) in roots {
            let canon = dunce::canonicalize(dir)
                .unwrap_or_else(|_| dir.to_path_buf())
                .to_string_lossy()
                .to_string();
            let (files, dirs) = if err.is_none() {
                tallies.get(*rid).copied().unwrap_or((0, 0))
            } else {
                (0, 0)
            };
            if err.is_none() {
                total_files += files;
                total_dirs += dirs;
                canonical_roots.push(canon.clone());
            }
            per_root.push(RootResult {
                root_id: (*rid).to_string(),
                path: canon.clone(),
                canonical_path: canon,
                item_count: files + dirs,
                files,
                dirs,
                error: err.map(|s| s.to_string()),
                covered_by: None,
            });
        }
        ScanComplete {
            job_id: job_id.to_string(),
            total_files,
            total_dirs,
            elapsed_ms: 5,
            roots: canonical_roots,
            per_root,
        }
    }

    #[test]
    fn index02_rename_file_dir_descendants_ancestor_symlink_and_failed_rename() {
        let env = TestEnv::new("rename");
        let old_file = env.root_dir.join("old-name.txt");
        let new_file = env.root_dir.join("new-name.txt");
        let existing_blocker = env.root_dir.join("blocker.txt");
        let old_dir = env.root_dir.join("project");
        let old_child = old_dir.join("sub/deep.txt");
        let new_dir = env.root_dir.join("renamed_project");
        let sibling = env.root_dir.join("project-backup").join("stay.txt");

        fs::create_dir_all(old_child.parent().unwrap()).unwrap();
        fs::create_dir_all(sibling.parent().unwrap()).unwrap();
        fs::write(&old_file, b"hello").unwrap();
        fs::write(&existing_blocker, b"keep").unwrap();
        fs::write(&old_child, b"deep-data").unwrap();
        fs::write(&sibling, b"safe").unwrap();

        let idx = env.build_index_for_roots(&[("r1", &env.root_dir)], &[]);
        let initial_len = idx.len();
        let state = env.make_state_for_roots(&[("r1", &env.root_dir, true)], idx, vec![]);

        // 1. Failed rename (destination already exists) must preserve both index rows.
        let err = rt()
            .block_on(rename_path_in_state(
                old_file.to_string_lossy().to_string(),
                existing_blocker.to_string_lossy().to_string(),
                &state,
                Some(&env.cache_dir),
            ))
            .unwrap_err();
        assert!(err.contains("Destination already exists"), "{err}");
        assert_eq!(search_paths(&state, "old-name.txt").len(), 1);
        assert_eq!(search_paths(&state, "blocker.txt").len(), 1);
        assert_eq!(state.index.blocking_read().len(), initial_len);

        // 2. Successful file rename.
        rt().block_on(rename_path_in_state(
            old_file.to_string_lossy().to_string(),
            new_file.to_string_lossy().to_string(),
            &state,
            Some(&env.cache_dir),
        ))
        .unwrap();
        assert!(search_paths(&state, "old-name.txt").is_empty());
        assert_eq!(
            search_paths(&state, "new-name.txt"),
            vec![new_file.to_string_lossy().to_string()]
        );
        assert_eq!(state.index.blocking_read().len(), initial_len);

        // 3. Successful directory rename reconciles descendants without touching `project-backup`.
        rt().block_on(rename_path_in_state(
            old_dir.to_string_lossy().to_string(),
            new_dir.to_string_lossy().to_string(),
            &state,
            Some(&env.cache_dir),
        ))
        .unwrap();
        assert!(!search_paths(&state, "project")
            .iter()
            .any(|p| {
                let p = p.replace(std::path::MAIN_SEPARATOR, "/");
                p.ends_with("/project") || p.contains("/project/")
            }));
        assert_eq!(
            search_paths(&state, "renamed_project/sub/deep.txt"),
            vec![new_dir.join("sub").join("deep.txt").to_string_lossy().to_string()]
        );
        assert_eq!(
            search_paths(&state, "project-backup/stay.txt"),
            vec![sibling.to_string_lossy().to_string()]
        );
        assert_eq!(state.index.blocking_read().len(), initial_len);
        assert_eq!(
            state.root_runtime.blocking_read()["r1"].item_count,
            initial_len as u64
        );

        // 4. Ancestor-symlink rename reconciles canonical index entries.
        #[cfg(unix)]
        {
            let alias = env.base.join("alias_root1");
            std::os::unix::fs::symlink(&env.root_dir, &alias).unwrap();
            let via_from = alias.join("new-name.txt");
            let via_to = alias.join("alias-renamed.txt");
            rt().block_on(rename_path_in_state(
                via_from.to_string_lossy().to_string(),
                via_to.to_string_lossy().to_string(),
                &state,
                Some(&env.cache_dir),
            ))
            .unwrap();
            assert!(search_paths(&state, "new-name.txt").is_empty());
            assert_eq!(
                search_paths(&state, "alias-renamed.txt"),
                vec![env.root_dir.join("alias-renamed.txt").to_string_lossy().to_string()]
            );
        }
    }

    #[test]
    fn index02_move_within_between_outside_into_same_folder_noop_and_root_move() {
        let env = TestEnv::new("move_scopes");
        let sub_a = env.root_dir.join("a");
        let sub_b = env.root_dir.join("b");
        fs::create_dir_all(&sub_a).unwrap();
        fs::create_dir_all(&sub_b).unwrap();

        let within_file = sub_a.join("within.txt");
        let between_dir = sub_a.join("transfer_dir");
        let between_child = between_dir.join("nested.txt");
        let exit_file = sub_a.join("leave.txt");
        let enter_dir = env.outside_dir.join("incoming_dir");
        let enter_child = enter_dir.join("arrived.txt");

        fs::create_dir_all(&between_dir).unwrap();
        fs::create_dir_all(&enter_dir).unwrap();
        fs::write(&within_file, b"w").unwrap();
        fs::write(&between_child, b"b").unwrap();
        fs::write(&exit_file, b"e").unwrap();
        fs::write(&enter_child, b"i").unwrap();

        let idx = env.build_index_for_roots(
            &[("r1", &env.root_dir), ("r2", &env.root2_dir)],
            &[],
        );
        cache::save_cache_in_dir(
            &env.cache_dir,
            &idx,
            cache::CacheTimestamp::Preserve(Some(1_700_000_200)),
        )
        .unwrap();
        let state = env.make_state_for_roots(
            &[("r1", &env.root_dir, true), ("r2", &env.root2_dir, true)],
            idx,
            vec![],
        );

        // 1. Same-folder no-op move must NOT alter index or rewrite cache.
        let before_count = state.index.blocking_read().len();
        let cache_data_path = env.cache_dir.join("index_cache.json");
        let sentinel_bytes = b"SENTINEL_UNTOUCHED";
        fs::write(&cache_data_path, sentinel_bytes).unwrap();
        rt().block_on(move_paths_in_state(
            vec![within_file.to_string_lossy().to_string()],
            sub_a.to_string_lossy().to_string(),
            &state,
            Some(&env.cache_dir),
        ))
        .unwrap();
        assert_eq!(state.index.blocking_read().len(), before_count);
        assert_eq!(
            fs::read(&cache_data_path).unwrap(),
            sentinel_bytes,
            "same-folder no-op move must not trigger cache writes"
        );

        // Restore valid cache before real moves.
        cache::save_cache_in_dir(
            &env.cache_dir,
            &state.index.blocking_read(),
            cache::CacheTimestamp::Preserve(Some(1_700_000_200)),
        )
        .unwrap();

        // 2. Move within one root.
        rt().block_on(move_paths_in_state(
            vec![within_file.to_string_lossy().to_string()],
            sub_b.to_string_lossy().to_string(),
            &state,
            Some(&env.cache_dir),
        ))
        .unwrap();
        assert!(search_paths(&state, "a/within.txt").is_empty());
        assert_eq!(
            search_paths(&state, "b/within.txt"),
            vec![sub_b.join("within.txt").to_string_lossy().to_string()]
        );

        // 3. Move directory between two indexed roots (r1 -> r2).
        let r1_before = state.root_runtime.blocking_read()["r1"].item_count;
        let r2_before = state.root_runtime.blocking_read()["r2"].item_count;
        rt().block_on(move_paths_in_state(
            vec![between_dir.to_string_lossy().to_string()],
            env.root2_dir.to_string_lossy().to_string(),
            &state,
            Some(&env.cache_dir),
        ))
        .unwrap();
        assert!(search_paths(&state, "a/transfer_dir").is_empty());
        let moved_hits = search_hits(&state, "transfer_dir/nested.txt");
        assert_eq!(moved_hits.len(), 1);
        assert_eq!(moved_hits[0].root_id, "r2");
        assert_eq!(state.root_runtime.blocking_read()["r1"].item_count, r1_before - 2);
        assert_eq!(state.root_runtime.blocking_read()["r2"].item_count, r2_before + 2);

        // 4. Move outside indexed roots.
        rt().block_on(move_paths_in_state(
            vec![exit_file.to_string_lossy().to_string()],
            env.outside_dir.to_string_lossy().to_string(),
            &state,
            Some(&env.cache_dir),
        ))
        .unwrap();
        assert!(search_paths(&state, "leave.txt").is_empty());
        assert!(env.outside_dir.join("leave.txt").exists());
        assert_eq!(state.root_runtime.blocking_read()["r1"].item_count, r1_before - 3);

        // 5. Move from outside into indexed root r1.
        rt().block_on(move_paths_in_state(
            vec![enter_dir.to_string_lossy().to_string()],
            sub_b.to_string_lossy().to_string(),
            &state,
            Some(&env.cache_dir),
        ))
        .unwrap();
        let arrived = search_hits(&state, "arrived.txt");
        assert_eq!(arrived.len(), 1);
        assert_eq!(arrived[0].root_id, "r1");
        assert_eq!(state.root_runtime.blocking_read()["r1"].item_count, r1_before - 1);

        // 6. Moving an indexed root directory itself removes its old contents and
        // does not create a new root or index destination outside indexed roots.
        let moved_root2 = env.outside_dir.join("root2_relocated");
        rt().block_on(rename_path_in_state(
            env.root2_dir.to_string_lossy().to_string(),
            moved_root2.to_string_lossy().to_string(),
            &state,
            Some(&env.cache_dir),
        ))
        .unwrap();
        assert!(search_paths(&state, "nested.txt").is_empty());
        assert!(search_paths(&state, "root2_relocated").is_empty());
        assert_eq!(state.root_runtime.blocking_read()["r2"].item_count, 0);
        assert!(state.index.blocking_read().roots.contains_key("r2"));
    }

    #[test]
    fn index02_copy_collisions_partial_batch_unindexed_scope_and_cleanup_error() {
        let env = TestEnv::new("copy");
        let src_dir = env.root_dir.join("src");
        let dst_dir = env.root_dir.join("dst");
        let copy_tree = src_dir.join("pkg");
        fs::create_dir_all(&copy_tree).unwrap();
        fs::create_dir_all(&dst_dir).unwrap();
        fs::write(src_dir.join("doc.txt"), b"original").unwrap();
        fs::write(dst_dir.join("doc.txt"), b"existing").unwrap();
        fs::write(copy_tree.join("leaf.txt"), b"leaf").unwrap();

        let idx = env.build_index_for_roots(&[("r1", &env.root_dir)], &[]);
        let state = env.make_state_for_roots(&[("r1", &env.root_dir, true)], idx, vec![]);

        // 1. Copy with collision resolution (`doc (copy).txt`) + directory copy.
        rt().block_on(copy_paths_in_state(
            vec![
                src_dir.join("doc.txt").to_string_lossy().to_string(),
                copy_tree.to_string_lossy().to_string(),
            ],
            dst_dir.to_string_lossy().to_string(),
            &state,
            Some(&env.cache_dir),
        ))
        .unwrap();
        assert_eq!(search_paths(&state, "src/doc.txt").len(), 1);
        assert_eq!(search_paths(&state, "dst/doc.txt").len(), 1);
        assert_eq!(
            search_paths(&state, "doc (copy).txt"),
            vec![dst_dir.join("doc (copy).txt").to_string_lossy().to_string()]
        );
        assert_eq!(
            search_paths(&state, "dst/pkg/leaf.txt"),
            vec![dst_dir.join("pkg").join("leaf.txt").to_string_lossy().to_string()]
        );

        // 2. Partial batch failure: item 0 publishes `doc (copy 2).txt`, item 1 fails.
        let missing = src_dir.join("no_such_file.txt");
        let err = rt()
            .block_on(copy_paths_in_state(
                vec![
                    src_dir.join("doc.txt").to_string_lossy().to_string(),
                    missing.to_string_lossy().to_string(),
                ],
                dst_dir.to_string_lossy().to_string(),
                &state,
                Some(&env.cache_dir),
            ))
            .unwrap_err();
        assert!(err.starts_with(&format!("Copy failed for '{}': ", missing.display())));
        assert_eq!(
            search_paths(&state, "doc (copy 2).txt"),
            vec![dst_dir.join("doc (copy 2).txt").to_string_lossy().to_string()]
        );

        // 3. Copy outside indexed root does not insert anything.
        rt().block_on(copy_paths_in_state(
            vec![src_dir.join("doc.txt").to_string_lossy().to_string()],
            env.outside_dir.to_string_lossy().to_string(),
            &state,
            Some(&env.cache_dir),
        ))
        .unwrap();
        assert!(search_paths(&state, "outside/doc.txt").is_empty());

        // 4. Never-indexed empty index does NOT expand scope when copying into configured root.
        let unindexed_state = env.make_state_for_roots(
            &[("r1", &env.root_dir, true)],
            FileIndex::default(),
            vec![],
        );
        rt().block_on(copy_paths_in_state(
            vec![src_dir.join("doc.txt").to_string_lossy().to_string()],
            dst_dir.to_string_lossy().to_string(),
            &unindexed_state,
            Some(&env.cache_dir),
        ))
        .unwrap();
        assert_eq!(
            unindexed_state.index.blocking_read().len(),
            0,
            "copying into a never-indexed root must not populate an empty index"
        );

        // 5. Published copy whose staging cleanup fails MUST index the published
        // destination while NEVER indexing the retained `.__cove_copy_<uuid>` wrapper.
        let special = src_dir.join("cleanup_case.txt");
        fs::write(&special, b"data").unwrap();
        let dst_for_hook = dst_dir.clone();
        let cleanup_err = rt()
            .block_on(copy_paths_in_state_with(
                vec![special.to_string_lossy().to_string()],
                dst_dir.to_string_lossy().to_string(),
                &state,
                Some(&env.cache_dir),
                move |src, dst| {
                    let dst_hook = dst_for_hook.clone();
                    crate::fileops::copy_into_outcome_with_during_copy(src, dst, move |_| {
                        // Drop an unknown sibling inside the private staging wrapper so cleanup retains it.
                        for ent in fs::read_dir(&dst_hook).unwrap().flatten() {
                            let name = ent.file_name().to_string_lossy().to_string();
                            if walker::is_cove_staging_name(&name) {
                                let _ = fs::write(ent.path().join("stranger.txt"), b"keep");
                            }
                        }
                    })
                },
            ))
            .unwrap_err();
        assert!(cleanup_err.contains("Copy published at"), "{cleanup_err}");
        assert_eq!(
            search_paths(&state, "dst/cleanup_case.txt"),
            vec![dst_dir.join("cleanup_case.txt").to_string_lossy().to_string()]
        );
        assert!(
            search_paths(&state, "__cove_copy_").is_empty(),
            "private staging wrapper must never be indexed"
        );
        assert!(
            search_paths(&state, "stranger.txt").is_empty(),
            "entries inside retained staging wrapper must never be indexed"
        );
    }

    #[cfg(unix)]
    #[test]
    fn index02_cross_device_move_source_retention_and_partial_source_removal() {
        let env = TestEnv::new("exdev");
        let retain_src = env.root_dir.join("retain_me.txt");
        let partial_dir = env.root_dir.join("partial_tree");
        let file_a = partial_dir.join("a_stays.txt");
        let file_z = partial_dir.join("z_removed.txt");
        fs::create_dir_all(&partial_dir).unwrap();
        fs::write(&retain_src, b"original-bytes").unwrap();
        fs::write(&file_a, b"aaaa").unwrap();
        fs::write(&file_z, b"zzzz").unwrap();

        let idx = env.build_index_for_roots(
            &[("r1", &env.root_dir), ("r2", &env.root2_dir)],
            &[],
        );
        let state = env.make_state_for_roots(
            &[("r1", &env.root_dir, true), ("r2", &env.root2_dir, true)],
            idx,
            vec![],
        );

        // 1. EXDEV Pass 1 retention: source modified before Pass 1 -> destination published, source retained.
        let retain_err = rt()
            .block_on(move_paths_in_state_with(
                vec![retain_src.to_string_lossy().to_string()],
                env.root2_dir.to_string_lossy().to_string(),
                &state,
                Some(&env.cache_dir),
                |src, dst| {
                    crate::fileops::move_into_outcome_forced_exdev(
                        src,
                        dst,
                        |s, _| {
                            fs::write(s, b"modified-before-pass1").unwrap();
                        },
                        |_| {},
                    )
                },
            ))
            .unwrap_err();
        assert!(retain_err.contains("retained"), "{retain_err}");
        assert!(retain_src.exists());
        assert!(env.root2_dir.join("retain_me.txt").exists());
        assert_eq!(search_paths(&state, "root1/retain_me.txt").len(), 1);
        assert_eq!(search_paths(&state, "root2/retain_me.txt").len(), 1);

        // 2. EXDEV Pass 2 partial removal: reverse BTreeMap order removes `z_removed.txt`
        // first, then mutating `a_stays.txt` before its removal halts Pass 2!
        let file_a_hook = file_a.clone();
        let partial_err = rt()
            .block_on(move_paths_in_state_with(
                vec![partial_dir.to_string_lossy().to_string()],
                env.root2_dir.to_string_lossy().to_string(),
                &state,
                Some(&env.cache_dir),
                move |src, dst| {
                    let a_path = file_a_hook.clone();
                    crate::fileops::move_into_outcome_forced_exdev(
                        src,
                        dst,
                        |_, _| {},
                        move |p| {
                            if p == a_path {
                                fs::write(&a_path, b"changed-in-pass2").unwrap();
                            }
                        },
                    )
                },
            ))
            .unwrap_err();
        assert!(partial_err.contains("partially removed"), "{partial_err}");
        assert!(!file_z.exists(), "z_removed.txt was removed in Pass 2");
        assert!(file_a.exists(), "a_stays.txt was retained in Pass 2");
        assert!(partial_dir.exists(), "partial_tree dir was retained");

        // Destination tree is fully indexed under r2.
        assert_eq!(search_paths(&state, "root2/partial_tree/a_stays.txt").len(), 1);
        assert_eq!(search_paths(&state, "root2/partial_tree/z_removed.txt").len(), 1);
        // Only the actually removed source entry disappeared from r1; retained entries stay.
        assert!(search_paths(&state, "root1/partial_tree/z_removed.txt").is_empty());
        assert_eq!(search_paths(&state, "root1/partial_tree/a_stays.txt").len(), 1);
        assert_eq!(search_paths(&state, "root1/partial_tree").len(), 2); // dir + a_stays.txt
        // 3. Real Linux EXDEV (when /dev/shm is mounted on a distinct st_dev from temp_dir).
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::fs::MetadataExt;
            let shm_base = Path::new("/dev/shm");
            if let (Ok(tmp_meta), Ok(shm_meta)) = (fs::metadata(&env.root_dir), fs::metadata(shm_base))
            {
                if tmp_meta.dev() != shm_meta.dev() {
                    let shm_root =
                        shm_base.join(format!("cove_index02_exdev_{}", uuid::Uuid::new_v4()));
                    fs::create_dir_all(&shm_root).unwrap();
                    let shm_canon = dunce::canonicalize(&shm_root).unwrap_or(shm_root.clone());
                    let shm_str = shm_canon.to_string_lossy().to_string();
                    let real_exdev_src = env.root_dir.join("real_exdev.txt");
                    fs::write(&real_exdev_src, b"cross-fs-payload").unwrap();
                    {
                        let mut idx_w = state.index.blocking_write();
                        idx_w.upsert_root(RootMeta {
                            id: "r_shm".into(),
                            path: shm_str.clone(),
                            canonical_path: shm_str.clone(),
                        });
                        idx_w.push(
                            &env.root_dir.to_string_lossy(),
                            "real_exdev.txt",
                            16,
                            1_700_000_200,
                            false,
                            "r1",
                        );
                    }
                    {
                        let mut s = state.settings.blocking_write();
                        s.indexed_roots.push(IndexRoot {
                            id: "r_shm".into(),
                            path: shm_str.clone(),
                            display_name: "r_shm".into(),
                            enabled: true,
                        });
                    }
                    state.root_runtime.blocking_write().insert(
                        "r_shm".into(),
                        IndexRootRuntime {
                            state: RootState::Ready,
                            item_count: 0,
                            last_indexed: 1_700_000_200,
                            error: None,
                        },
                    );
                    let res = rt().block_on(move_paths_in_state(
                        vec![real_exdev_src.to_string_lossy().to_string()],
                        shm_str.clone(),
                        &state,
                        Some(&env.cache_dir),
                    ));
                    let _ = fs::remove_dir_all(&shm_root);
                    res.unwrap();
                    let exdev_hits = search_hits(&state, "real_exdev.txt");
                    assert_eq!(exdev_hits.len(), 1);
                    assert_eq!(exdev_hits[0].root_id, "r_shm");
                    assert_eq!(exdev_hits[0].size, 16);
                }
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn index02_symlink_identity_preserved_across_rename_copy_and_move() {
        use std::os::unix::fs::symlink;

        let env = TestEnv::new("symlinks");
        let target_dir = env.root_dir.join("real_dir");
        let target_child = target_dir.join("inside.txt");
        let dest_dir = env.root_dir.join("dest");
        fs::create_dir_all(&target_dir).unwrap();
        fs::create_dir_all(&dest_dir).unwrap();
        fs::write(&target_child, b"secret").unwrap();

        let sym_rename = env.root_dir.join("sym_rename");
        let sym_copy = env.root_dir.join("sym_copy");
        let sym_move = env.root_dir.join("sym_move");
        let sym_dangling = env.root_dir.join("sym_dangling");
        symlink(&target_dir, &sym_rename).unwrap();
        symlink(&target_dir, &sym_copy).unwrap();
        symlink(&target_dir, &sym_move).unwrap();
        symlink("nonexistent_target", &sym_dangling).unwrap();

        let idx = env.build_index_for_roots(&[("r1", &env.root_dir)], &[]);
        let state = env.make_state_for_roots(&[("r1", &env.root_dir, true)], idx, vec![]);

        // 1. Rename symlink-to-dir.
        let sym_renamed = env.root_dir.join("sym_after_rename");
        rt().block_on(rename_path_in_state(
            sym_rename.to_string_lossy().to_string(),
            sym_renamed.to_string_lossy().to_string(),
            &state,
            Some(&env.cache_dir),
        ))
        .unwrap();
        assert!(search_paths(&state, "sym_rename").is_empty());
        let renamed_hits = search_hits(&state, "sym_after_rename");
        assert_eq!(renamed_hits.len(), 1);
        assert!(!renamed_hits[0].is_dir, "renamed symlink must keep is_dir=false");

        // 2. Copy live symlink-to-dir + dangling symlink.
        rt().block_on(copy_paths_in_state(
            vec![
                sym_copy.to_string_lossy().to_string(),
                sym_dangling.to_string_lossy().to_string(),
            ],
            dest_dir.to_string_lossy().to_string(),
            &state,
            Some(&env.cache_dir),
        ))
        .unwrap();
        let copied_sym = search_hits(&state, "dest/sym_copy");
        assert_eq!(copied_sym.len(), 1);
        assert!(!copied_sym[0].is_dir, "copied symlink-to-dir must not dereference");
        let copied_dangling = search_hits(&state, "dest/sym_dangling");
        assert_eq!(copied_dangling.len(), 1);
        assert!(!copied_dangling[0].is_dir);

        // 3. Move symlink-to-dir.
        rt().block_on(move_paths_in_state(
            vec![sym_move.to_string_lossy().to_string()],
            dest_dir.to_string_lossy().to_string(),
            &state,
            Some(&env.cache_dir),
        ))
        .unwrap();
        assert!(search_paths(&state, "root1/sym_move").is_empty());
        let moved_sym = search_hits(&state, "dest/sym_move");
        assert_eq!(moved_sym.len(), 1);
        assert!(!moved_sym[0].is_dir);

        // Target directory's child appears ONCE only (under real_dir, never duplicated via symlinks).
        assert_eq!(
            search_paths(&state, "inside.txt"),
            vec![target_child.to_string_lossy().to_string()]
        );
    }

    #[test]
    fn index02_excluded_destinations_and_staging_wrapper_filtering() {
        let env = TestEnv::new("exclusions");
        let excluded = vec!["node_modules".to_string(), ".git".to_string()];

        let nm_dir = env.root_dir.join("node_modules");
        let good_dir = env.root_dir.join("good_dir");
        let hidden_dir = env.root_dir.join(".git");
        let src_tree = env.outside_dir.join("import_proj");
        let staging_uuid = format!(".__cove_copy_{}", uuid::Uuid::new_v4());
        let rename_uuid = format!(".__cove_rename_{}", uuid::Uuid::new_v4());

        fs::create_dir_all(&nm_dir).unwrap();
        fs::create_dir_all(&good_dir).unwrap();
        fs::create_dir_all(&hidden_dir).unwrap();
        fs::create_dir_all(src_tree.join("node_modules")).unwrap();
        fs::create_dir_all(src_tree.join(&staging_uuid)).unwrap();
        fs::create_dir_all(src_tree.join(&rename_uuid)).unwrap();

        fs::write(good_dir.join("visible.txt"), b"v").unwrap();
        fs::write(hidden_dir.join("inside_git.txt"), b"g").unwrap();
        fs::write(src_tree.join("keep.txt"), b"k").unwrap();
        fs::write(src_tree.join(".__cove_copy_user_notes.txt"), b"user").unwrap();
        fs::write(src_tree.join("node_modules/dep.js"), b"dep").unwrap();
        fs::write(src_tree.join(&staging_uuid).join("tmp.txt"), b"tmp").unwrap();
        fs::write(src_tree.join(&rename_uuid).join("tmp2.txt"), b"tmp2").unwrap();

        let idx = env.build_index_for_roots(&[("r1", &env.root_dir)], &excluded);
        let state =
            env.make_state_for_roots(&[("r1", &env.root_dir, true)], idx, excluded.clone());

        // 1. Move good_dir/visible.txt INTO excluded node_modules -> disappears from index.
        rt().block_on(move_paths_in_state(
            vec![good_dir.join("visible.txt").to_string_lossy().to_string()],
            nm_dir.to_string_lossy().to_string(),
            &state,
            Some(&env.cache_dir),
        ))
        .unwrap();
        assert!(search_paths(&state, "visible.txt").is_empty());

        // 2. Rename excluded `.git` -> `recovered_dir` -> becomes indexed with its child!
        let recovered = env.root_dir.join("recovered_dir");
        rt().block_on(rename_path_in_state(
            hidden_dir.to_string_lossy().to_string(),
            recovered.to_string_lossy().to_string(),
            &state,
            Some(&env.cache_dir),
        ))
        .unwrap();
        assert_eq!(
            search_paths(&state, "inside_git.txt"),
            vec![recovered.join("inside_git.txt").to_string_lossy().to_string()]
        );

        // 3. Copy tree containing excluded `node_modules` and Cove UUID staging dirs
        // plus a non-UUID user file `.__cove_copy_user_notes.txt`.
        rt().block_on(copy_paths_in_state(
            vec![src_tree.to_string_lossy().to_string()],
            env.root_dir.to_string_lossy().to_string(),
            &state,
            Some(&env.cache_dir),
        ))
        .unwrap();
        assert_eq!(search_paths(&state, "import_proj/keep.txt").len(), 1);
        assert_eq!(
            search_paths(&state, ".__cove_copy_user_notes.txt").len(),
            1,
            "legitimate non-UUID filename must not be hidden by staging filter"
        );
        assert!(search_paths(&state, "dep.js").is_empty());
        assert!(search_paths(&state, "tmp.txt").is_empty());
        assert!(search_paths(&state, "tmp2.txt").is_empty());
        assert!(search_paths(&state, &staging_uuid).is_empty());
        assert!(search_paths(&state, &rename_uuid).is_empty());

        // Verify `walk_subtree_entries` itself prunes excluded/staging dirs before descending.
        let walked = walker::walk_subtree_entries(&env.root_dir.join("import_proj"), &excluded);
        let walked_names: Vec<&str> = walked.entries.iter().map(|e| e.name.as_str()).collect();
        assert!(walked_names.contains(&"keep.txt"));
        assert!(walked_names.contains(&".__cove_copy_user_notes.txt"));
        assert!(!walked_names.contains(&"dep.js"));
        assert!(!walked_names.contains(&"tmp.txt"));
        assert!(!walked_names.contains(&"tmp2.txt"));
    }

    #[test]
    fn index02_overlapping_roots_disabled_parent_enabled_child_and_coalesced_regions() {
        let env = TestEnv::new("overlap");
        let parent_root = env.root_dir.clone();
        let child_root = parent_root.join("sub_root");
        let src_dir = env.outside_dir.join("bundle");
        fs::create_dir_all(&child_root).unwrap();
        fs::create_dir_all(&src_dir).unwrap();
        fs::write(src_dir.join("item.txt"), b"x").unwrap();

        // Case A: BOTH parent_root (r_parent) and child_root (r_child) enabled in index.roots.
        let mut idx = env.build_index_for_roots(&[("r_parent", &parent_root)], &[]);
        idx.upsert_root(RootMeta {
            id: "r_child".into(),
            path: child_root.to_string_lossy().to_string(),
            canonical_path: child_root.to_string_lossy().to_string(),
        });
        let state = env.make_state_for_roots(
            &[
                ("r_parent", &parent_root, true),
                ("r_child", &child_root, true),
            ],
            idx,
            vec![],
        );

        rt().block_on(copy_paths_in_state(
            vec![src_dir.join("item.txt").to_string_lossy().to_string()],
            child_root.to_string_lossy().to_string(),
            &state,
            Some(&env.cache_dir),
        ))
        .unwrap();
        let hits = search_hits(&state, "item.txt");
        assert_eq!(hits.len(), 1, "overlapping roots must not duplicate inserted entries");
        assert_eq!(hits[0].root_id, "r_parent", "shallowest enabled root owns overlap");

        // Case B: Disable r_parent while r_child remains enabled -> r_child MUST win!
        {
            let mut s = state.settings.blocking_write();
            s.indexed_roots
                .iter_mut()
                .find(|r| r.id == "r_parent")
                .unwrap()
                .enabled = false;
        }
        let child_file = env.outside_dir.join("child_visible.txt");
        fs::write(&child_file, b"vis").unwrap();
        rt().block_on(copy_paths_in_state(
            vec![child_file.to_string_lossy().to_string()],
            child_root.to_string_lossy().to_string(),
            &state,
            Some(&env.cache_dir),
        ))
        .unwrap();
        let child_hits = search_hits(&state, "child_visible.txt");
        assert_eq!(child_hits.len(), 1, "disabled parent must not shadow enabled child");
        assert_eq!(child_hits[0].root_id, "r_child");

        // Source removal still removes rows from disabled r_parent.
        let moved_out = child_root.join("item.txt");
        rt().block_on(move_paths_in_state(
            vec![moved_out.to_string_lossy().to_string()],
            env.outside_dir.to_string_lossy().to_string(),
            &state,
            Some(&env.cache_dir),
        ))
        .unwrap();
        {
            let idx_r = state.index.blocking_read();
            let all: Vec<String> = (0..idx_r.len()).map(|i| idx_r.get_hit(i).path).collect();
            assert!(
                !all.iter().any(|p| p.replace(std::path::MAIN_SEPARATOR, "/").ends_with("sub_root/item.txt")),
                "source removal must still remove from disabled root: {all:?}"
            );
        }

        // Case C: Overlapping RefreshRegions (parent dir + child file in one batch) do not duplicate.
        let nested_dir = child_root.join("coalesce_dir");
        let nested_file = nested_dir.join("leaf.txt");
        fs::create_dir_all(&nested_dir).unwrap();
        fs::write(&nested_file, b"c").unwrap();
        let overlapping = vec![
            make_refresh_region_for_path(&nested_dir.to_string_lossy(), true),
            make_refresh_region_for_path(&nested_file.to_string_lossy(), false),
        ];
        rt().block_on(reconcile_index_removals(
            &state,
            &overlapping,
            Some(&env.cache_dir),
        ));
        assert_eq!(
            search_hits(&state, "coalesce_dir/leaf.txt").len(),
            1,
            "overlapping refresh regions must coalesce without duplicates"
        );
    }

    #[test]
    fn index02_bulk_rename_swap_cycle_rollbacks_and_partial_undo() {
        let env = TestEnv::new("bulk_undo");
        let dir = env.root_dir.join("batch");
        let folder = dir.join("old_folder");
        fs::create_dir_all(&folder).unwrap();
        let f_a = dir.join("a.txt");
        let f_b = dir.join("b.txt");
        let f_1 = dir.join("1.txt");
        let f_2 = dir.join("2.txt");
        let f_3 = dir.join("3.txt");
        fs::write(&f_a, b"A-short").unwrap();
        fs::write(&f_b, b"B-longer-payload").unwrap();
        fs::write(folder.join("kid.txt"), b"kid").unwrap();
        fs::write(&f_1, b"1").unwrap();
        fs::write(&f_2, b"22").unwrap();
        fs::write(&f_3, b"333").unwrap();

        let idx = env.build_index_for_roots(&[("r1", &env.root_dir)], &[]);
        let state = env.make_state_for_roots(&[("r1", &env.root_dir, true)], idx, vec![]);

        // 1. Bulk rename swap (`a.txt <-> b.txt`) using numbering/replace via custom swap rules.
        let swap_rules = vec![
            RenameRule::Replace {
                from: "a".into(),
                to: "__tmp__".into(),
                case_sensitive: true,
                stem_only: true,
            },
            RenameRule::Replace {
                from: "b".into(),
                to: "a".into(),
                case_sensitive: true,
                stem_only: true,
            },
            RenameRule::Replace {
                from: "__tmp__".into(),
                to: "b".into(),
                case_sensitive: true,
                stem_only: true,
            },
        ];
        let swapped = rt()
            .block_on(apply_rename_in_state(
                vec![
                    f_a.to_string_lossy().to_string(),
                    f_b.to_string_lossy().to_string(),
                ],
                swap_rules,
                &state,
                Some(&env.cache_dir),
            ))
            .unwrap();
        assert_eq!(swapped, 2);
        let hit_a = search_hits(&state, "batch/a.txt");
        let hit_b = search_hits(&state, "batch/b.txt");
        assert_eq!(hit_a.len(), 1);
        assert_eq!(hit_b.len(), 1);
        assert_eq!(hit_a[0].size, 16, "a.txt must now carry B-longer-payload size");
        assert_eq!(hit_b[0].size, 7, "b.txt must now carry A-short size");

        // 1b. Bulk rename 3-cycle (`1.txt -> 2.txt -> 3.txt -> 1.txt`).
        let cycle_rules = vec![
            RenameRule::Replace {
                from: "3".into(),
                to: "__c3__".into(),
                case_sensitive: true,
                stem_only: true,
            },
            RenameRule::Replace {
                from: "2".into(),
                to: "3".into(),
                case_sensitive: true,
                stem_only: true,
            },
            RenameRule::Replace {
                from: "1".into(),
                to: "2".into(),
                case_sensitive: true,
                stem_only: true,
            },
            RenameRule::Replace {
                from: "__c3__".into(),
                to: "1".into(),
                case_sensitive: true,
                stem_only: true,
            },
        ];
        let cycled = rt()
            .block_on(apply_rename_in_state(
                vec![
                    f_1.to_string_lossy().to_string(),
                    f_2.to_string_lossy().to_string(),
                    f_3.to_string_lossy().to_string(),
                ],
                cycle_rules,
                &state,
                Some(&env.cache_dir),
            ))
            .unwrap();
        assert_eq!(cycled, 3);
        assert_eq!(search_hits(&state, "batch/1.txt")[0].size, 3);
        assert_eq!(search_hits(&state, "batch/2.txt")[0].size, 1);
        assert_eq!(search_hits(&state, "batch/3.txt")[0].size, 2);

        // 2. Bulk rename of files + directory + full Undo!
        let prefix_rules = vec![RenameRule::Prefix {
            text: "pre_".into(),
        }];
        let renamed_count = rt()
            .block_on(apply_rename_in_state(
                vec![
                    f_1.to_string_lossy().to_string(),
                    f_2.to_string_lossy().to_string(),
                    f_3.to_string_lossy().to_string(),
                    folder.to_string_lossy().to_string(),
                ],
                prefix_rules.clone(),
                &state,
                Some(&env.cache_dir),
            ))
            .unwrap();
        assert_eq!(renamed_count, 4);
        assert!(!search_paths(&state, "old_folder")
            .iter()
            .any(|p| {
                let p = p.replace(std::path::MAIN_SEPARATOR, "/");
                p.ends_with("/old_folder") || p.contains("/old_folder/")
            }));
        assert_eq!(search_paths(&state, "pre_old_folder/kid.txt").len(), 1);
        assert_eq!(search_paths(&state, "pre_1.txt").len(), 1);
        assert!(search_paths(&state, "batch/1.txt").is_empty());

        // Undo restores all 4 including directory descendants!
        let undone = rt()
            .block_on(undo_rename_in_state(&state, Some(&env.cache_dir)))
            .unwrap();
        assert_eq!(undone, 4);
        assert!(search_paths(&state, "pre_old_folder").is_empty());
        assert_eq!(search_paths(&state, "batch/old_folder/kid.txt").len(), 1);
        assert_eq!(search_paths(&state, "batch/1.txt").len(), 1);
        assert!(search_paths(&state, "pre_1.txt").is_empty());

        // 3. Partial undo failure: apply rename to 1, 2, 3 -> externally delete pre_2.txt ->
        // undo runs in reverse: pre_3.txt succeeds, pre_2.txt fails, pre_1.txt stays at pre_1.txt.
        rt().block_on(apply_rename_in_state(
            vec![
                f_1.to_string_lossy().to_string(),
                f_2.to_string_lossy().to_string(),
                f_3.to_string_lossy().to_string(),
            ],
            prefix_rules,
            &state,
            Some(&env.cache_dir),
        ))
        .unwrap();
        fs::remove_file(dir.join("pre_2.txt")).unwrap();
        let undo_err = rt()
            .block_on(undo_rename_in_state(&state, Some(&env.cache_dir)))
            .unwrap_err();
        assert!(undo_err.contains("Failed to undo"), "{undo_err}");
        // pre_3 -> 3.txt succeeded and must be reconciled!
        assert_eq!(search_paths(&state, "batch/3.txt").len(), 1);
        assert!(search_paths(&state, "pre_3.txt").is_empty());
        // pre_1.txt was never reached and must remain searchable!
        assert_eq!(search_paths(&state, "pre_1.txt").len(), 1);

        // 4. Clean rollback on late destination collision leaves index intact.
        let r_x = dir.join("clean_x.txt");
        let r_y = dir.join("clean_y.txt");
        fs::write(&r_x, b"rx").unwrap();
        fs::write(&r_y, b"ry").unwrap();
        rt().block_on(reconcile_index_removals(
            &state,
            &[
                make_refresh_region_for_path(&r_x.to_string_lossy(), false),
                make_refresh_region_for_path(&r_y.to_string_lossy(), false),
            ],
            Some(&env.cache_dir),
        ));
        let clean_target_y = dir.join("rb_clean_y.txt");
        let clean_target_hook = clean_target_y.clone();
        let clean_rb_err = rt()
            .block_on(apply_rename_in_state_with(
                vec![
                    r_x.to_string_lossy().to_string(),
                    r_y.to_string_lossy().to_string(),
                ],
                vec![RenameRule::Prefix { text: "rb_".into() }],
                &state,
                Some(&env.cache_dir),
                move |previews| {
                    let target = clean_target_hook.clone();
                    rename::apply_rename_outcome_before_publish(previews, move |dst| {
                        if Path::new(dst) == target {
                            fs::write(&target, b"late-blocker").unwrap();
                        }
                    })
                },
            ))
            .unwrap_err();
        assert!(clean_rb_err.contains("Refusing to overwrite"), "{clean_rb_err}");
        assert_eq!(search_paths(&state, "clean_x.txt").len(), 1);
        assert_eq!(search_paths(&state, "clean_y.txt").len(), 1);
        assert!(search_paths(&state, "rb_clean_x.txt").is_empty());
        let _ = fs::remove_file(&clean_target_y);

        // 5. Partial rollback with external occupant: `p_x` finalized to `prb_p_x`,
        // then before `prb_p_y` publishes, late blocker appears at `prb_p_y` AND
        // external process creates a new file at `p_x` (`b"EXTERNAL"`).
        // Rollback cannot restore `p_x` (stranded in `.__cove_rename_<uuid>`),
        // restores `p_y`, and `prb_p_x` is parked out of public dir.
        let p_x = dir.join("p_x.txt");
        let p_y = dir.join("p_y.txt");
        fs::write(&p_x, b"orig").unwrap();
        fs::write(&p_y, b"orig_y").unwrap();
        rt().block_on(reconcile_index_removals(
            &state,
            &[
                make_refresh_region_for_path(&p_x.to_string_lossy(), false),
                make_refresh_region_for_path(&p_y.to_string_lossy(), false),
            ],
            Some(&env.cache_dir),
        ));
        let p_x_hook = p_x.clone();
        let target_py = dir.join("prb_p_y.txt");
        let target_py_hook = target_py.clone();
        let partial_rb_err = rt()
            .block_on(apply_rename_in_state_with(
                vec![
                    p_x.to_string_lossy().to_string(),
                    p_y.to_string_lossy().to_string(),
                ],
                vec![RenameRule::Prefix {
                    text: "prb_".into(),
                }],
                &state,
                Some(&env.cache_dir),
                move |previews| {
                    let px = p_x_hook.clone();
                    let py = target_py_hook.clone();
                    rename::apply_rename_outcome_before_publish(previews, move |dst| {
                        if Path::new(dst) == py {
                            fs::write(&py, b"late-y").unwrap();
                            fs::write(&px, b"EXTERNAL").unwrap();
                        }
                    })
                },
            ))
            .unwrap_err();
        assert!(partial_rb_err.contains("Rollback reported"), "{partial_rb_err}");
        // External occupant at `p_x.txt` is preserved & refreshed (size 8), `prb_p_x.txt` gone,
        // `p_y.txt` restored, and private `.__cove_rename_*` staging wrapper is NEVER indexed!
        let px_hits = search_hits(&state, "p_x.txt");
        assert_eq!(px_hits.len(), 1);
        assert_eq!(px_hits[0].size, 8);
        assert!(search_paths(&state, "prb_p_x.txt").is_empty());
        assert_eq!(search_paths(&state, "p_y.txt").len(), 1);
        assert!(
            search_paths(&state, "__cove_rename_").is_empty(),
            "private rename staging wrapper must never be indexed after partial rollback"
        );
    }

    #[test]
    fn index02_undo_conflicts_reconcile_only_restored_paths() {
        let env = TestEnv::new("undo_conflicts");
        let dir = env.root_dir.join("batch");
        fs::create_dir(&dir).unwrap();
        for (name, contents) in [
            ("chain.txt", "first"),
            ("x_chain.txt", "second"),
            ("a.txt", "A"),
            ("b.txt", "BB"),
            ("plain.txt", "plain contents"),
        ] {
            fs::write(dir.join(name), contents).unwrap();
        }
        let idx = env.build_index_for_roots(&[("r1", &env.root_dir)], &[]);
        let state = env.make_state_for_roots(&[("r1", &env.root_dir, true)], idx, vec![]);
        let runtime = rt();
        let apply = |names: &[&str], rules| {
            runtime
                .block_on(apply_rename_in_state(
                    names
                        .iter()
                        .map(|name| dir.join(name).to_string_lossy().into_owned())
                        .collect(),
                    rules,
                    &state,
                    Some(&env.cache_dir),
                ))
                .unwrap()
        };
        let assert_indexed_file = |name: &str, contents: &str| {
            let path = dir.join(name);
            let hits = search_hits(&state, &format!("batch/{name}"));
            assert_eq!(fs::read_to_string(&path).unwrap(), contents);
            assert_eq!(hits.len(), 1, "{name}");
            assert_eq!(Path::new(&hits[0].path), path);
            assert_eq!(hits[0].size, fs::metadata(path).unwrap().len());
        };

        assert_eq!(
            apply(
                &["chain.txt", "x_chain.txt"],
                vec![RenameRule::Prefix { text: "x_".into() }],
            ),
            2
        );
        let chain_hits = serde_json::to_value(search_hits(&state, "chain.txt")).unwrap();
        let error = runtime
            .block_on(undo_rename_in_state(&state, Some(&env.cache_dir)))
            .unwrap_err();
        assert!(error.contains("the original name is occupied"), "{error}");
        assert!(error.contains("0 of 2 renames were undone"), "{error}");
        assert_eq!(
            serde_json::to_value(search_hits(&state, "chain.txt")).unwrap(),
            chain_hits
        );
        assert_indexed_file("x_chain.txt", "first");
        assert_indexed_file("x_x_chain.txt", "second");
        assert!(!dir.join("chain.txt").exists());
        assert!(search_paths(&state, "batch/chain.txt").is_empty());

        let mixed_rules = [
            ("a", "swap_tmp"),
            ("b", "a"),
            ("swap_tmp", "b"),
            ("plain", "renamed"),
        ]
        .into_iter()
        .map(|(from, to)| RenameRule::RegexReplace {
            pattern: format!("^{from}$"),
            replacement: to.into(),
            stem_only: true,
        })
        .collect();
        assert_eq!(apply(&["a.txt", "b.txt", "plain.txt"], mixed_rules), 3);
        assert_indexed_file("renamed.txt", "plain contents");
        assert!(search_paths(&state, "batch/plain.txt").is_empty());

        let error = runtime
            .block_on(undo_rename_in_state(&state, Some(&env.cache_dir)))
            .unwrap_err();
        assert!(error.contains("the original name is occupied"), "{error}");
        assert!(error.contains("1 of 3 renames were undone"), "{error}");
        assert_indexed_file("plain.txt", "plain contents");
        assert!(!dir.join("renamed.txt").exists());
        assert!(search_paths(&state, "batch/renamed.txt").is_empty());
        assert_indexed_file("a.txt", "BB");
        assert_indexed_file("b.txt", "A");
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 5);
    }

    #[cfg(unix)]
    #[test]
    fn index02_unreadable_destination_subtree_preserves_existing_rows() {
        let mut env = TestEnv::new("unreadable_dst");
        let dst = env.root_dir.join("mixed_dst");
        let secret = dst.join("secret");
        let ok_file = dst.join("ok.txt");
        let hidden_file = secret.join("hidden.txt");
        fs::create_dir_all(&secret).unwrap();
        fs::write(&ok_file, b"v1").unwrap();
        fs::write(&hidden_file, b"keep-me").unwrap();

        let idx = env.build_index_for_roots(&[("r1", &env.root_dir)], &[]);
        let state = env.make_state_for_roots(&[("r1", &env.root_dir, true)], idx, vec![]);

        // Update ok.txt and make `secret` unreadable (chmod 0o000).
        fs::write(&ok_file, b"updated-content").unwrap();
        env.set_mode(&secret, 0o000);

        rt().block_on(reconcile_index_removals(
            &state,
            &[make_refresh_region_for_path(&dst.to_string_lossy(), true)],
            Some(&env.cache_dir),
        ));

        let ok_hits = search_hits(&state, "ok.txt");
        assert_eq!(ok_hits.len(), 1);
        assert_eq!(ok_hits[0].size, 15, "readable sibling must be refreshed");
        assert_eq!(
            search_hits(&state, "mixed_dst/secret").len(),
            2, // secret dir itself + preserved hidden.txt (no duplicate for secret!)
            "secret dir refreshed without duplicate while hidden.txt preserved"
        );
        assert_eq!(
            search_hits(&state, "hidden.txt").len(),
            1,
            "unreadable subtree entry must be preserved, not erased"
        );

        // Also test moving a directory containing a 0o000 subdir from outside into r1.
        let incoming = env.outside_dir.join("in_with_locked");
        let in_locked = incoming.join("locked_sub");
        fs::create_dir_all(&in_locked).unwrap();
        fs::write(incoming.join("readable.txt"), b"ok").unwrap();
        env.set_mode(&in_locked, 0o000);

        rt().block_on(move_paths_in_state(
            vec![incoming.to_string_lossy().to_string()],
            env.root_dir.to_string_lossy().to_string(),
            &state,
            Some(&env.cache_dir),
        ))
        .unwrap();
        assert_eq!(search_paths(&state, "in_with_locked/readable.txt").len(), 1);
        assert_eq!(search_paths(&state, "in_with_locked/locked_sub").len(), 1);
    }

    #[test]
    fn index02_active_scan_publication_races_temporal_sequences_and_retained_root() {
        let env = TestEnv::new("active_scan_races");
        let f_a = env.root_dir.join("seq_a.txt");
        let f_b = env.root_dir.join("seq_b.txt");
        let f_c = env.root_dir.join("seq_c.txt");
        let src_for_c = env.outside_dir.join("seq_c.txt");
        let d_old = env.root_dir.join("reborn_dir");
        let d_new = env.root_dir.join("reborn_dir_moved");
        let cross_file = env.root_dir.join("cross_move.txt");
        let ext_for_r2 = env.outside_dir.join("retained_copy.txt");

        fs::create_dir_all(&d_old).unwrap();
        fs::write(d_old.join("stale_kid.txt"), b"k").unwrap();
        fs::write(&f_a, b"a").unwrap();
        fs::write(&f_c, b"c-old").unwrap();
        fs::write(&src_for_c, b"c-brand-new-bytes").unwrap();
        fs::write(&cross_file, b"cross").unwrap();
        fs::write(&ext_for_r2, b"r2copy").unwrap();

        let initial_idx = env.build_index_for_roots(
            &[("r1", &env.root_dir), ("r2", &env.root2_dir)],
            &[],
        );
        let state = env.make_state_for_roots(
            &[("r1", &env.root_dir, true), ("r2", &env.root2_dir, true)],
            initial_idx,
            vec![],
        );

        // Active scan walked r1 (old snapshot); r2 FAILED in this scan so r2 is retained from state.index!
        let job_id = "job-idx02-1".to_string();
        *state.current_index_job.blocking_write() = Some(job_id.clone());
        let walked_r1 = env.build_index_for_roots(&[("r1", &env.root_dir)], &[]);
        let mut summary = make_scan_summary_multi(
            &job_id,
            &walked_r1,
            &[
                ("r1", &env.root_dir, None),
                ("r2", &env.root2_dir, Some("Temporarily unavailable")),
            ],
        );

        // Temporal Sequence 1: rename a -> b, THEN delete b.
        rt().block_on(rename_path_in_state(
            f_a.to_string_lossy().to_string(),
            f_b.to_string_lossy().to_string(),
            &state,
            Some(&env.cache_dir),
        ))
        .unwrap();
        rt().block_on(delete_permanently_in_state(
            vec![f_b.to_string_lossy().to_string()],
            &state,
            Some(&env.cache_dir),
        ))
        .unwrap();

        // Temporal Sequence 2: delete c, THEN copy new c into its place.
        rt().block_on(delete_permanently_in_state(
            vec![f_c.to_string_lossy().to_string()],
            &state,
            Some(&env.cache_dir),
        ))
        .unwrap();
        rt().block_on(copy_paths_in_state(
            vec![src_for_c.to_string_lossy().to_string()],
            env.root_dir.to_string_lossy().to_string(),
            &state,
            Some(&env.cache_dir),
        ))
        .unwrap();

        // Temporal Sequence 3: rename dir -> dir2, externally recreate old dir as a regular file.
        rt().block_on(rename_path_in_state(
            d_old.to_string_lossy().to_string(),
            d_new.to_string_lossy().to_string(),
            &state,
            Some(&env.cache_dir),
        ))
        .unwrap();
        fs::write(&d_old, b"now-a-file").unwrap();

        // Retained-root cross-root move (r1 -> retained r2) & copy into retained r2.
        rt().block_on(move_paths_in_state(
            vec![cross_file.to_string_lossy().to_string()],
            env.root2_dir.to_string_lossy().to_string(),
            &state,
            Some(&env.cache_dir),
        ))
        .unwrap();
        rt().block_on(copy_paths_in_state(
            vec![ext_for_r2.to_string_lossy().to_string()],
            env.root2_dir.to_string_lossy().to_string(),
            &state,
            Some(&env.cache_dir),
        ))
        .unwrap();

        // Active scan now publishes!
        let published = rt().block_on(publish_scan_result(
            &state,
            &job_id,
            walked_r1,
            &mut summary,
            Some(&env.cache_dir),
        ));
        assert!(published);

        // Sequence 1: neither seq_a nor seq_b may exist.
        assert!(search_paths(&state, "seq_a.txt").is_empty());
        assert!(search_paths(&state, "seq_b.txt").is_empty());
        // Sequence 2: fresh seq_c.txt must exist once with new size (17).
        let c_hits = search_hits(&state, "seq_c.txt");
        assert_eq!(c_hits.len(), 1);
        assert_eq!(c_hits[0].size, 17);
        // Sequence 3: reborn_dir is now a regular file (is_dir=false) with 0 stale kids;
        // reborn_dir_moved + stale_kid.txt are searchable!
        let reborn = search_hits(&state, "root1/reborn_dir");
        let exact_reborn: Vec<_> = reborn
            .iter()
            .filter(|h| h.path == d_old.to_string_lossy())
            .collect();
        assert_eq!(exact_reborn.len(), 1);
        assert!(!exact_reborn[0].is_dir);
        assert_eq!(
            search_paths(&state, "stale_kid.txt"),
            vec![d_new.join("stale_kid.txt").to_string_lossy().to_string()]
        );
        // Retained r2 entries survive without duplicates while r1/cross_move.txt is gone!
        assert_eq!(
            search_paths(&state, "cross_move.txt"),
            vec![env.root2_dir.join("cross_move.txt").to_string_lossy().to_string()]
        );
        assert_eq!(
            search_paths(&state, "retained_copy.txt"),
            vec![env.root2_dir.join("retained_copy.txt").to_string_lossy().to_string()]
        );

        // Initial scan over empty live state: mid-scan copy stays out of empty live
        // index during scan, then appears when initial scan publishes!
        let empty_state = env.make_state_for_roots(
            &[("r1", &env.root_dir, true)],
            FileIndex::default(),
            vec![],
        );
        let init_job = "job-initial".to_string();
        *empty_state.current_index_job.blocking_write() = Some(init_job.clone());
        let walked_init = env.build_index_for_roots(&[("r1", &env.root_dir)], &[]);
        let mut init_summary =
            make_scan_summary_multi(&init_job, &walked_init, &[("r1", &env.root_dir, None)]);

        let mid_init_src = env.outside_dir.join("mid_initial_copy.txt");
        fs::write(&mid_init_src, b"mid-init").unwrap();
        rt().block_on(copy_paths_in_state(
            vec![mid_init_src.to_string_lossy().to_string()],
            env.root_dir.to_string_lossy().to_string(),
            &empty_state,
            Some(&env.cache_dir),
        ))
        .unwrap();
        assert_eq!(
            empty_state.index.blocking_read().len(),
            0,
            "mid-scan copy must not populate empty live index before initial scan publishes"
        );
        let init_pub = rt().block_on(publish_scan_result(
            &empty_state,
            &init_job,
            walked_init,
            &mut init_summary,
            Some(&env.cache_dir),
        ));
        assert!(init_pub);
        assert_eq!(
            search_paths(&empty_state, "mid_initial_copy.txt").len(),
            1,
            "initial scan publication must replay queued mid-scan copy"
        );
    }

    #[test]
    fn index02_barrier_scan_publishes_between_rename_and_reconcile() {
        let env = TestEnv::new("barrier_rename");
        let old_f = env.root_dir.join("before_barrier.txt");
        let new_f = env.root_dir.join("after_barrier.txt");
        fs::write(&old_f, b"hello").unwrap();

        let initial_idx = env.build_index_for_roots(&[("r1", &env.root_dir)], &[]);
        let state = env.make_state_for_roots(&[("r1", &env.root_dir, true)], initial_idx, vec![]);

        let job_id = "job-barrier".to_string();
        *state.current_index_job.blocking_write() = Some(job_id.clone());
        let walked = env.build_index_for_roots(&[("r1", &env.root_dir)], &[]);
        let mut summary = make_scan_summary_multi(&job_id, &walked, &[("r1", &env.root_dir, None)]);

        let before_publish = Arc::new(Barrier::new(2));
        let after_publish = Arc::new(Barrier::new(2));
        let b1 = before_publish.clone();
        let b2 = after_publish.clone();

        let runtime_exec = rt();
        let state_pub = state.clone();
        let cache_pub = env.cache_dir.clone();
        let job_pub = job_id.clone();

        let pub_handle = runtime_exec.spawn(async move {
            tokio::task::spawn_blocking(move || b1.wait()).await.unwrap();
            let ok = publish_scan_result(&state_pub, &job_pub, walked, &mut summary, Some(&cache_pub))
                .await;
            assert!(ok);
            tokio::task::spawn_blocking(move || b2.wait()).await.unwrap();
        });

        runtime_exec
            .block_on(rename_path_in_state_with_hook(
                old_f.to_string_lossy().to_string(),
                new_f.to_string_lossy().to_string(),
                &state,
                Some(&env.cache_dir),
                move || {
                    before_publish.wait();
                    after_publish.wait();
                },
            ))
            .unwrap();
        runtime_exec.block_on(pub_handle).unwrap();

        assert!(search_paths(&state, "before_barrier.txt").is_empty());
        assert_eq!(search_paths(&state, "after_barrier.txt").len(), 1);

        // Persisted cache must also reflect the reconciled post-rename state!
        let enabled: HashSet<String> = std::iter::once("r1".to_string()).collect();
        let (_, reloaded) = cache::load_cache_in_dir(&env.cache_dir, Some(&enabled)).unwrap();
        assert_eq!(
            run_search(
                &reloaded,
                "before_barrier.txt",
                &SearchFilters::default(),
                &SearchSort::default(),
                0,
                50,
                false,
                true,
                Some(&enabled),
            )
            .total,
            0
        );
        assert_eq!(
            run_search(
                &reloaded,
                "after_barrier.txt",
                &SearchFilters::default(),
                &SearchSort::default(),
                0,
                50,
                false,
                true,
                Some(&enabled),
            )
            .total,
            1
        );
    }

    #[test]
    fn index02_normal_restart_and_empty_root_restart_accepts_new_insertions() {
        let env = TestEnv::new("restart");
        let f_orig = env.root_dir.join("persist_old.txt");
        let f_new = env.root_dir.join("persist_new.txt");
        let f_copied = env.outside_dir.join("from_outside.txt");
        fs::write(&f_orig, b"p").unwrap();
        fs::write(&f_copied, b"ext").unwrap();

        // 1. Standard restart after rename + copy preserves timestamp and reconciled state.
        let idx = env.build_index_for_roots(&[("r1", &env.root_dir)], &[]);
        cache::save_cache_in_dir(
            &env.cache_dir,
            &idx,
            cache::CacheTimestamp::Preserve(Some(1_700_000_200)),
        )
        .unwrap();
        let state = env.make_state_for_roots(&[("r1", &env.root_dir, true)], idx, vec![]);

        rt().block_on(rename_path_in_state(
            f_orig.to_string_lossy().to_string(),
            f_new.to_string_lossy().to_string(),
            &state,
            Some(&env.cache_dir),
        ))
        .unwrap();
        rt().block_on(copy_paths_in_state(
            vec![f_copied.to_string_lossy().to_string()],
            env.root_dir.to_string_lossy().to_string(),
            &state,
            Some(&env.cache_dir),
        ))
        .unwrap();

        let settings_snap = state.settings.blocking_read().clone();
        let (reloaded_idx, reloaded_last, reloaded_rt) =
            hydrate_from_cache_in_dir(&env.cache_dir, &settings_snap);
        assert_eq!(reloaded_last.as_ref().unwrap().timestamp, 1_700_000_200);
        let restarted = new_test_app_state(reloaded_idx, settings_snap.clone(), reloaded_last, reloaded_rt);
        assert!(search_paths(&restarted, "persist_old.txt").is_empty());
        assert_eq!(search_paths(&restarted, "persist_new.txt").len(), 1);
        assert_eq!(search_paths(&restarted, "from_outside.txt").len(), 1);

        // 2. Empty previously-indexed root restart invariant:
        // Build an index whose only entry is `only.txt` under r1, move it outside r1
        // so r1 drops to 0 entries while keeping its RootMeta, persist, restart via
        // `hydrate_from_cache_in_dir`, and prove a subsequent copy into r1 IS indexed!
        let empty_cache_dir = env.base.join("empty_root_cache");
        fs::create_dir_all(&empty_cache_dir).unwrap();
        let empty_root = env.root2_dir.clone();
        let only_file = empty_root.join("only_file.txt");
        fs::write(&only_file, b"only").unwrap();
        let mut solo_idx = FileIndex::default();
        let empty_root_str = empty_root.to_string_lossy().to_string();
        solo_idx.upsert_root(RootMeta {
            id: "r_solo".into(),
            path: empty_root_str.clone(),
            canonical_path: empty_root_str.clone(),
        });
        solo_idx.push(&empty_root_str, "only_file.txt", 4, 1_700_000_200, false, "r_solo");
        cache::save_cache_in_dir(
            &empty_cache_dir,
            &solo_idx,
            cache::CacheTimestamp::Preserve(Some(1_700_000_200)),
        )
        .unwrap();
        let solo_state =
            env.make_state_for_roots(&[("r_solo", &empty_root, true)], solo_idx, vec![]);

        // Move the only entry outside -> index has 0 entries, RootMeta preserved in cache.
        rt().block_on(move_paths_in_state(
            vec![only_file.to_string_lossy().to_string()],
            env.outside_dir.to_string_lossy().to_string(),
            &solo_state,
            Some(&empty_cache_dir),
        ))
        .unwrap();
        assert_eq!(solo_state.index.blocking_read().len(), 0);
        assert_eq!(solo_state.root_runtime.blocking_read()["r_solo"].item_count, 0);

        // Simulate restart!
        let solo_settings = solo_state.settings.blocking_read().clone();
        let (hydrated_idx, hydrated_last, hydrated_rt) =
            hydrate_from_cache_in_dir(&empty_cache_dir, &solo_settings);
        assert_eq!(hydrated_idx.len(), 0);
        assert!(
            hydrated_idx.roots.contains_key("r_solo"),
            "empty previously-indexed root must preserve RootMeta across restart"
        );
        let restarted_solo =
            new_test_app_state(hydrated_idx, solo_settings, hydrated_last, hydrated_rt);

        // Now copy a file into the restarted empty root -> must immediately become searchable!
        rt().block_on(copy_paths_in_state(
            vec![f_copied.to_string_lossy().to_string()],
            empty_root.to_string_lossy().to_string(),
            &restarted_solo,
            Some(&empty_cache_dir),
        ))
        .unwrap();
        assert_eq!(search_paths(&restarted_solo, "from_outside.txt").len(), 1);
        assert_eq!(restarted_solo.root_runtime.blocking_read()["r_solo"].item_count, 1);
    }

    #[test]
    fn index02_perf_incremental_rename_move_copy_at_100k_entries() {
        use std::time::Instant;

        let env = TestEnv::new("perf_100k");
        let n_entries = 100_000usize;
        let root_str = env.root_dir.to_string_lossy().to_string();

        let single_old = env.root_dir.join("single_old.txt");
        let single_new = env.root_dir.join("single_new.txt");
        let dir_old = env.root_dir.join("dir_old");
        let dir_old_sub = dir_old.join("sub");
        let dir_new = env.root_dir.join("dir_new");
        let move_dst = env.root_dir.join("move_dst");
        let copy_dst = env.root_dir.join("copy_dst");
        fs::create_dir_all(&dir_old_sub).unwrap();
        fs::create_dir_all(&move_dst).unwrap();
        fs::create_dir_all(&copy_dst).unwrap();
        fs::write(&single_old, b"single").unwrap();
        for j in 0..20 {
            fs::write(dir_old_sub.join(format!("item_{j:02}.txt")), b"payload").unwrap();
        }

        let mut idx = FileIndex::default();
        idx.upsert_root(RootMeta {
            id: "r1".into(),
            path: root_str.clone(),
            canonical_path: root_str.clone(),
        });
        for i in 0..n_entries {
            let folder = format!("{root_str}/dir_{:04}", i / 50);
            let name = format!("file_{i:06}.txt");
            idx.push(&folder, &name, 1024, 1_700_000_000, false, "r1");
        }
        idx.push(&root_str, "single_old.txt", 6, 1_700_000_000, false, "r1");
        idx.push(&root_str, "dir_old", 0, 1_700_000_000, true, "r1");
        idx.push(&dir_old.to_string_lossy(), "sub", 0, 1_700_000_000, true, "r1");
        for j in 0..20 {
            idx.push(
                &dir_old_sub.to_string_lossy(),
                &format!("item_{j:02}.txt"),
                7,
                1_700_000_000,
                false,
                "r1",
            );
        }

        cache::save_cache_in_dir(
            &env.cache_dir,
            &idx,
            cache::CacheTimestamp::Preserve(Some(1_700_000_000)),
        )
        .unwrap();
        let state = env.make_state_for_roots(&[("r1", &env.root_dir, true)], idx, vec![]);
        let exec = rt();

        // 1. Single file rename (end-to-end incl. cache persistence)
        let t_file = Instant::now();
        exec.block_on(rename_path_in_state(
            single_old.to_string_lossy().to_string(),
            single_new.to_string_lossy().to_string(),
            &state,
            Some(&env.cache_dir),
        ))
        .unwrap();
        let file_rename_ms = t_file.elapsed().as_secs_f64() * 1000.0;

        // 2. Directory rename (22 entries incl. cache persistence)
        let t_dir = Instant::now();
        exec.block_on(rename_path_in_state(
            dir_old.to_string_lossy().to_string(),
            dir_new.to_string_lossy().to_string(),
            &state,
            Some(&env.cache_dir),
        ))
        .unwrap();
        let dir_rename_ms = t_dir.elapsed().as_secs_f64() * 1000.0;

        // 3. Directory copy (22 entries incl. staged publish + walk + cache)
        let t_copy = Instant::now();
        exec.block_on(copy_paths_in_state(
            vec![dir_new.to_string_lossy().to_string()],
            copy_dst.to_string_lossy().to_string(),
            &state,
            Some(&env.cache_dir),
        ))
        .unwrap();
        let dir_copy_ms = t_copy.elapsed().as_secs_f64() * 1000.0;

        // 4. Directory move (22 entries incl. atomic move + walk + cache)
        let t_move = Instant::now();
        exec.block_on(move_paths_in_state(
            vec![dir_new.to_string_lossy().to_string()],
            move_dst.to_string_lossy().to_string(),
            &state,
            Some(&env.cache_dir),
        ))
        .unwrap();
        let dir_move_ms = t_move.elapsed().as_secs_f64() * 1000.0;

        // 5. Search refresh after mutations
        let t_search = Instant::now();
        let found = search_paths(&state, "item_19.txt");
        let search_ms = t_search.elapsed().as_secs_f64() * 1000.0;

        assert_eq!(found.len(), 2, "copy_dst and move_dst must both contain item_19.txt");
        assert!(search_paths(&state, "single_old.txt").is_empty());
        assert_eq!(search_paths(&state, "single_new.txt").len(), 1);
        assert!(search_paths(&state, "dir_old").is_empty());

        eprintln!(
            "[INDEX-02 perf @100k] file_rename={file_rename_ms:.2}ms dir_rename_22={dir_rename_ms:.2}ms dir_copy_22={dir_copy_ms:.2}ms dir_move_22={dir_move_ms:.2}ms search_refresh={search_ms:.2}ms"
        );
    }

    #[test]
    fn index02_clean_bulk_rename_rollback_preserves_originals_across_active_scan() {
        // R1 Finding 1 regression:
        // Case A: Active scan walks public parent WHILE originals (file + directory
        // with descendants) are staged inside `.__cove_rename_<uuid>`, missing them;
        // publication fails and clean rollback restores them; scan then publishes ->
        // queued RefreshRegions must restore all originals and descendants ONCE!
        let env = TestEnv::new("clean_rb_scan");
        let f_alpha = env.root_dir.join("alpha.txt");
        let f_beta = env.root_dir.join("beta.txt");
        let folder = env.root_dir.join("staged_dir");
        let folder_kid = folder.join("nested.txt");
        fs::create_dir_all(&folder).unwrap();
        fs::write(&f_alpha, b"alpha").unwrap();
        fs::write(&f_beta, b"beta").unwrap();
        fs::write(&folder_kid, b"nested").unwrap();

        let initial_idx = env.build_index_for_roots(&[("r1", &env.root_dir)], &[]);
        cache::save_cache_in_dir(
            &env.cache_dir,
            &initial_idx,
            cache::CacheTimestamp::Preserve(Some(1_700_000_200)),
        )
        .unwrap();
        let state = env.make_state_for_roots(&[("r1", &env.root_dir, true)], initial_idx, vec![]);

        let job_a = "job-clean-rb-a".to_string();
        *state.current_index_job.blocking_write() = Some(job_a.clone());

        let root_for_walk = env.root_dir.clone();
        let target_beta = env.root_dir.join("rb_beta.txt");
        let walked_during_stage: Arc<std::sync::Mutex<Option<FileIndex>>> =
            Arc::new(std::sync::Mutex::new(None));
        let walked_slot = walked_during_stage.clone();

        let err_a = rt()
            .block_on(apply_rename_in_state_with(
                vec![
                    f_alpha.to_string_lossy().to_string(),
                    folder.to_string_lossy().to_string(),
                    f_beta.to_string_lossy().to_string(),
                ],
                vec![RenameRule::Prefix { text: "rb_".into() }],
                &state,
                Some(&env.cache_dir),
                move |previews| {
                    let root_w = root_for_walk.clone();
                    let blocker = target_beta.clone();
                    let slot = walked_slot.clone();
                    let mut walked_once = false;
                    rename::apply_rename_outcome_before_publish(previews, move |dst| {
                        if !walked_once {
                            walked_once = true;
                            // All 3 items are currently staged inside `.__cove_rename_<uuid>`,
                            // which full scans exclude: this walk observes NONE of them!
                            let mut idx = FileIndex::default();
                            let root_str = root_w.to_string_lossy().to_string();
                            idx.upsert_root(RootMeta {
                                id: "r1".into(),
                                path: root_str.clone(),
                                canonical_path: root_str,
                            });
                            let walk = walker::walk_subtree_entries(&root_w, &[]);
                            for e in walk.entries {
                                idx.push(&e.parent, &e.name, e.size, e.mtime, e.is_dir, "r1");
                            }
                            *slot.lock().unwrap() = Some(idx);
                        }
                        if Path::new(dst) == blocker {
                            fs::write(&blocker, b"late-blocker").unwrap();
                        }
                    })
                },
            ))
            .unwrap_err();
        assert!(err_a.contains("Refusing to overwrite"), "{err_a}");
        assert!(!err_a.contains("Rollback reported"), "rollback must be clean: {err_a}");
        let _ = fs::remove_file(env.root_dir.join("rb_beta.txt"));

        let walked_a = walked_during_stage.lock().unwrap().take().unwrap();
        // Verify the mid-staging scan genuinely missed the staged originals and staging dir.
        let enabled: HashSet<String> = std::iter::once("r1".to_string()).collect();
        assert_eq!(
            run_search(
                &walked_a,
                "alpha.txt",
                &SearchFilters::default(),
                &SearchSort::default(),
                0,
                50,
                false,
                true,
                Some(&enabled),
            )
            .total,
            0,
            "mid-staging scan must have missed staged alpha.txt"
        );
        assert_eq!(
            run_search(
                &walked_a,
                "nested.txt",
                &SearchFilters::default(),
                &SearchSort::default(),
                0,
                50,
                false,
                true,
                Some(&enabled),
            )
            .total,
            0,
            "mid-staging scan must have missed staged_dir/nested.txt"
        );

        let mut summary_a =
            make_scan_summary_multi(&job_a, &walked_a, &[("r1", &env.root_dir, None)]);
        let pub_a = rt().block_on(publish_scan_result(
            &state,
            &job_a,
            walked_a,
            &mut summary_a,
            Some(&env.cache_dir),
        ));
        assert!(pub_a);

        // Clean rollback queued RefreshRegions -> restored originals & descendants appear ONCE!
        assert_eq!(search_hits(&state, "alpha.txt").len(), 1);
        assert_eq!(search_hits(&state, "beta.txt").len(), 1);
        assert_eq!(search_hits(&state, "staged_dir/nested.txt").len(), 1);
        assert!(search_paths(&state, "__cove_rename_").is_empty());

        // Case B: Scan walks AND publishes its incomplete snapshot DURING staging (before
        // clean rollback completes), dropping originals from live `state.index` -> clean
        // rollback's live reconciliation must repair both live `state.index` and cache!
        let job_b = "job-clean-rb-b".to_string();
        *state.current_index_job.blocking_write() = Some(job_b.clone());

        let before_pub = Arc::new(Barrier::new(2));
        let after_pub = Arc::new(Barrier::new(2));
        let b1 = before_pub.clone();
        let b2 = after_pub.clone();

        let walked_b_slot: Arc<std::sync::Mutex<Option<FileIndex>>> =
            Arc::new(std::sync::Mutex::new(None));
        let walked_b_prod = walked_b_slot.clone();
        let walked_b_cons = walked_b_slot.clone();

        let runtime_exec = rt();
        let state_pub = state.clone();
        let cache_pub = env.cache_dir.clone();
        let root_pub = env.root_dir.clone();
        let job_b_clone = job_b.clone();

        let pub_handle = runtime_exec.spawn(async move {
            tokio::task::spawn_blocking(move || b1.wait()).await.unwrap();
            let walked_b = walked_b_cons.lock().unwrap().take().unwrap();
            let mut summary_b =
                make_scan_summary_multi(&job_b_clone, &walked_b, &[("r1", &root_pub, None)]);
            let ok = publish_scan_result(
                &state_pub,
                &job_b_clone,
                walked_b,
                &mut summary_b,
                Some(&cache_pub),
            )
            .await;
            assert!(ok);
            tokio::task::spawn_blocking(move || b2.wait()).await.unwrap();
        });

        let root_for_walk_b = env.root_dir.clone();
        let target_beta_b = env.root_dir.join("rb2_beta.txt");
        let err_b = runtime_exec
            .block_on(apply_rename_in_state_with(
                vec![
                    f_alpha.to_string_lossy().to_string(),
                    folder.to_string_lossy().to_string(),
                    f_beta.to_string_lossy().to_string(),
                ],
                vec![RenameRule::Prefix {
                    text: "rb2_".into(),
                }],
                &state,
                Some(&env.cache_dir),
                move |previews| {
                    let root_w = root_for_walk_b.clone();
                    let blocker = target_beta_b.clone();
                    let slot = walked_b_prod.clone();
                    let mut published_mid_stage = false;
                    rename::apply_rename_outcome_before_publish(previews, move |dst| {
                        if !published_mid_stage {
                            published_mid_stage = true;
                            let mut idx = FileIndex::default();
                            let root_str = root_w.to_string_lossy().to_string();
                            idx.upsert_root(RootMeta {
                                id: "r1".into(),
                                path: root_str.clone(),
                                canonical_path: root_str,
                            });
                            let walk = walker::walk_subtree_entries(&root_w, &[]);
                            for e in walk.entries {
                                idx.push(&e.parent, &e.name, e.size, e.mtime, e.is_dir, "r1");
                            }
                            *slot.lock().unwrap() = Some(idx);
                            before_pub.wait();
                            after_pub.wait();
                        }
                        if Path::new(dst) == blocker {
                            fs::write(&blocker, b"late-blocker-2").unwrap();
                        }
                    })
                },
            ))
            .unwrap_err();
        runtime_exec.block_on(pub_handle).unwrap();
        assert!(err_b.contains("Refusing to overwrite"), "{err_b}");
        assert!(!err_b.contains("Rollback reported"), "rollback must be clean: {err_b}");
        let _ = fs::remove_file(env.root_dir.join("rb2_beta.txt"));

        // Live index AND persisted cache must have repaired all restored originals & descendants!
        assert_eq!(search_hits(&state, "alpha.txt").len(), 1);
        assert_eq!(search_hits(&state, "beta.txt").len(), 1);
        assert_eq!(search_hits(&state, "staged_dir/nested.txt").len(), 1);
        let (_, reloaded) = cache::load_cache_in_dir(&env.cache_dir, Some(&enabled)).unwrap();
        assert_eq!(
            run_search(
                &reloaded,
                "alpha.txt",
                &SearchFilters::default(),
                &SearchSort::default(),
                0,
                50,
                false,
                true,
                Some(&enabled),
            )
            .total,
            1
        );
        assert_eq!(
            run_search(
                &reloaded,
                &format!("staged_dir{}nested.txt", std::path::MAIN_SEPARATOR),
                &SearchFilters::default(),
                &SearchSort::default(),
                0,
                50,
                false,
                true,
                Some(&enabled),
            )
            .total,
            1
        );
    }

    #[test]
    fn index02_partial_dir_enumeration_refreshes_observed_child_once_and_preserves_unobserved() {
        // R1 Finding 2 + R2 Finding B1 regression:
        // Directory `/root/dir` contains:
        // - `a.txt` (observed before iterator error -> refreshed once, no dup)
        // - `b.txt` (unobserved existing child -> preserved)
        // - `sub/c.txt` (observed nested child -> refreshed once, no dup)
        // - `sub/unseen.txt` (unobserved nested child -> preserved)
        // - `was_dir` (previously a dir with `stale.txt`, now observed as a file)
        // - `gone_child.txt` (independently confirmed NotFound -> MUST be removed!)
        // - `gone_sub` + `gone_sub/old.txt` (independently confirmed NotFound dir -> MUST be removed!)
        let mut idx = FileIndex::default();
        idx.upsert_root(RootMeta {
            id: "r1".into(),
            path: "/root".into(),
            canonical_path: "/root".into(),
        });
        idx.push("/root", "dir", 0, 100, true, "r1");
        idx.push("/root/dir", "a.txt", 3, 100, false, "r1");
        idx.push("/root/dir", "b.txt", 7, 100, false, "r1");
        idx.push("/root/dir", "sub", 0, 100, true, "r1");
        idx.push("/root/dir/sub", "c.txt", 4, 100, false, "r1");
        idx.push("/root/dir/sub", "unseen.txt", 9, 100, false, "r1");
        idx.push("/root/dir", "was_dir", 0, 100, true, "r1");
        idx.push("/root/dir/was_dir", "stale.txt", 11, 100, false, "r1");
        idx.push("/root/dir", "gone_child.txt", 13, 100, false, "r1");
        idx.push("/root/dir", "gone_sub", 0, 100, true, "r1");
        idx.push("/root/dir/gone_sub", "old.txt", 15, 100, false, "r1");

        let obs = ObservedRefreshes {
            walk_removals: vec![ScopedWalkRemoval {
                removal: TaggedRemoval {
                    removal: IndexRemoval {
                        paths: vec!["/root/dir".into()],
                        is_dir: true,
                    },
                    only_if_owner_valid: Some("r1".into()),
                },
                preserve_descendants_of: vec!["/root/dir".into()],
                preserve_subtrees: vec![],
            }],
            confirmed_removals: vec![
                TaggedRemoval {
                    removal: IndexRemoval {
                        paths: vec!["/root/dir/gone_child.txt".into()],
                        is_dir: false,
                    },
                    only_if_owner_valid: None,
                },
                TaggedRemoval {
                    removal: IndexRemoval {
                        paths: vec!["/root/dir/gone_sub".into()],
                        is_dir: true,
                    },
                    only_if_owner_valid: None,
                },
            ],
            insertions: vec![
                (
                    "r1".into(),
                    walker::WalkedEntry {
                        parent: "/root".into(),
                        name: "dir".into(),
                        size: 0,
                        mtime: 200,
                        is_dir: true,
                    },
                ),
                (
                    "r1".into(),
                    walker::WalkedEntry {
                        parent: "/root/dir".into(),
                        name: "a.txt".into(),
                        size: 12,
                        mtime: 200,
                        is_dir: false,
                    },
                ),
                (
                    "r1".into(),
                    walker::WalkedEntry {
                        parent: "/root/dir".into(),
                        name: "sub".into(),
                        size: 0,
                        mtime: 200,
                        is_dir: true,
                    },
                ),
                (
                    "r1".into(),
                    walker::WalkedEntry {
                        parent: "/root/dir/sub".into(),
                        name: "c.txt".into(),
                        size: 19,
                        mtime: 200,
                        is_dir: false,
                    },
                ),
                (
                    "r1".into(),
                    walker::WalkedEntry {
                        parent: "/root/dir".into(),
                        name: "was_dir".into(),
                        size: 5,
                        mtime: 200,
                        is_dir: false,
                    },
                ),
            ],
        };

        let enabled: HashSet<String> = std::iter::once("r1".to_string()).collect();
        let (removed, inserted) = apply_observed_refreshes(&mut idx, &obs, &enabled, &[]);
        assert_eq!(
            removed, 9,
            "dir + a.txt + sub + c.txt + was_dir + stale.txt + gone_child + gone_sub + old.txt"
        );
        assert_eq!(inserted, 5);

        let hits: Vec<crate::index::SearchHit> = (0..idx.len()).map(|i| idx.get_hit(i)).collect();
        let by_path = |p: &str| -> Vec<&crate::index::SearchHit> {
            hits.iter().filter(|h| h.path.replace(std::path::MAIN_SEPARATOR, "/") == p).collect()
        };

        assert_eq!(by_path("/root/dir").len(), 1);
        assert_eq!(by_path("/root/dir")[0].mtime, 200);

        let a_hits = by_path("/root/dir/a.txt");
        assert_eq!(a_hits.len(), 1, "observed child must not duplicate old row");
        assert_eq!(a_hits[0].size, 12);

        let b_hits = by_path("/root/dir/b.txt");
        assert_eq!(b_hits.len(), 1, "unobserved sibling must remain preserved");
        assert_eq!(b_hits[0].size, 7);

        let sub_hits = by_path("/root/dir/sub");
        assert_eq!(sub_hits.len(), 1, "observed subdir must not duplicate");
        let c_hits = by_path("/root/dir/sub/c.txt");
        assert_eq!(c_hits.len(), 1, "observed nested child must not duplicate");
        assert_eq!(c_hits[0].size, 19);
        let unseen_hits = by_path("/root/dir/sub/unseen.txt");
        assert_eq!(unseen_hits.len(), 1, "unobserved nested child must remain preserved");
        assert_eq!(unseen_hits[0].size, 9);

        let was_dir_hits = by_path("/root/dir/was_dir");
        assert_eq!(was_dir_hits.len(), 1);
        assert!(!was_dir_hits[0].is_dir);
        assert_eq!(was_dir_hits[0].size, 5);
        assert!(
            by_path("/root/dir/was_dir/stale.txt").is_empty(),
            "stale child beneath now-file must be removed"
        );
        assert!(
            by_path("/root/dir/gone_child.txt").is_empty(),
            "independently confirmed NotFound child must be removed despite parent preserve mask"
        );
        assert!(
            by_path("/root/dir/gone_sub").is_empty()
                && by_path("/root/dir/gone_sub/old.txt").is_empty(),
            "independently confirmed NotFound subdir must be removed despite parent preserve mask"
        );
        assert_eq!(idx.len(), 7);
    }

    #[cfg(unix)]
    #[test]
    fn index02_active_scan_incomplete_dir_walk_does_not_resurrect_moved_child() {
        use std::os::unix::fs::PermissionsExt;

        struct ChmodRestore {
            path: PathBuf,
            mode: u32,
        }
        impl Drop for ChmodRestore {
            fn drop(&mut self) {
                let _ = fs::set_permissions(&self.path, fs::Permissions::from_mode(self.mode));
            }
        }

        // End-to-end R2 Finding B1 regression:
        // 1. Directory is renamed to `/root/newdir`, queuing a RefreshRegion.
        // 2. Active scan walks `/root/newdir` (seeing `a.txt`, `keep.txt`, `moved_sub/nested.txt`).
        // 3. Cove moves `a.txt` and `moved_sub` to `/root/elsewhere`, queuing RefreshRegions.
        // 4. Before scan publication, `/root/newdir` becomes execute-only (0o111) so
        //    `read_dir` fails with PermissionDenied (triggering preservation) while
        //    direct `symlink_metadata` probes for moved children return `NotFound`.
        // 5. Scan publishes: moved children must NOT resurrect in live index or cache,
        //    while unobserved sibling `keep.txt` remains preserved.
        let env = TestEnv::new("b1_scan_move");
        let olddir = env.root_dir.join("olddir");
        let elsewhere = env.root_dir.join("elsewhere");
        let locked = env.root_dir.join("locked");
        fs::create_dir_all(olddir.join("moved_sub")).unwrap();
        fs::create_dir_all(&elsewhere).unwrap();
        fs::create_dir_all(&locked).unwrap();
        fs::write(olddir.join("a.txt"), b"moved-file").unwrap();
        fs::write(olddir.join("keep.txt"), b"stay-sibling").unwrap();
        fs::write(olddir.join("moved_sub").join("nested.txt"), b"moved-nested").unwrap();
        fs::write(locked.join("secret.txt"), b"unreadable-dir-file").unwrap();

        let initial_idx = env.build_index_for_roots(&[("r1", &env.root_dir)], &[]);
        cache::save_cache_in_dir(
            &env.cache_dir,
            &initial_idx,
            cache::CacheTimestamp::Preserve(Some(1_700_000_300)),
        )
        .unwrap();
        let state = env.make_state_for_roots(&[("r1", &env.root_dir, true)], initial_idx, vec![]);
        let runtime = rt();
        let enabled: HashSet<String> = std::iter::once("r1".to_string()).collect();

        // Start active scan job before mutations.
        let job_id = "job-b1-scan-move".to_string();
        *state.current_index_job.blocking_write() = Some(job_id.clone());

        // 1. Rename directory olddir -> newdir while scan is active.
        let newdir = env.root_dir.join("newdir");
        runtime
            .block_on(rename_path_in_state(
                olddir.to_string_lossy().to_string(),
                newdir.to_string_lossy().to_string(),
                &state,
                Some(&env.cache_dir),
            ))
            .unwrap();

        // 2. Active scan walks root while a.txt, keep.txt, and moved_sub/nested.txt
        //    are all still inside newdir.
        let walked_scan = env.build_index_for_roots(&[("r1", &env.root_dir)], &[]);
        assert_eq!(
            run_search(
                &walked_scan,
                "newdir/a.txt",
                &SearchFilters::default(),
                &SearchSort::default(),
                0,
                50,
                false,
                true,
                Some(&enabled),
            )
            .total,
            1
        );

        // 3. Move newdir/a.txt and newdir/moved_sub into elsewhere while scan is active.
        runtime
            .block_on(move_paths_in_state(
                vec![
                    newdir.join("a.txt").to_string_lossy().to_string(),
                    newdir.join("moved_sub").to_string_lossy().to_string(),
                ],
                elsewhere.to_string_lossy().to_string(),
                &state,
                Some(&env.cache_dir),
            ))
            .unwrap();
        assert!(search_hits(&state, "newdir/a.txt").is_empty());
        assert!(search_hits(&state, "newdir/moved_sub").is_empty());
        assert_eq!(search_hits(&state, "elsewhere/a.txt").len(), 1);
        assert_eq!(search_hits(&state, "elsewhere/moved_sub/nested.txt").len(), 1);

        // 4. Make `newdir` execute-only (0o111) so `read_dir` fails with PermissionDenied
        //    while `symlink_metadata` on absent children returns `NotFound`.
        //    Also make `locked` 0o000 (no read OR execute) to verify non-NotFound
        //    metadata errors stay conservatively preserved.
        fs::set_permissions(&newdir, fs::Permissions::from_mode(0o111)).unwrap();
        let _restore_newdir = ChmodRestore {
            path: newdir.clone(),
            mode: 0o755,
        };
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
        let _restore_locked = ChmodRestore {
            path: locked.clone(),
            mode: 0o755,
        };
        // Queue locked + locked/secret.txt as refresh regions to verify PermissionDenied
        // probe does not drop `secret.txt` on live reconciliation OR scan publication.
        runtime.block_on(reconcile_index_removals(
            &state,
            &[
                make_refresh_region_for_path(&locked.to_string_lossy(), true),
                make_refresh_region_for_path(&locked.join("secret.txt").to_string_lossy(), false),
            ],
            Some(&env.cache_dir),
        ));

        // Skip permission assertions only if running as uid 0 where chmod 0o111/0o000 is bypassed.
        if fs::read_dir(&newdir).is_err() {
            // 5. Publish active scan!
            let mut summary =
                make_scan_summary_multi(&job_id, &walked_scan, &[("r1", &env.root_dir, None)]);
            let published = runtime.block_on(publish_scan_result(
                &state,
                &job_id,
                walked_scan,
                &mut summary,
                Some(&env.cache_dir),
            ));
            assert!(published);

            // Live index checks:
            assert!(
                search_hits(&state, "olddir").is_empty(),
                "olddir must stay removed"
            );
            assert!(
                search_hits(&state, "newdir/a.txt").is_empty(),
                "moved child a.txt must NOT resurrect when parent newdir read_dir fails"
            );
            assert!(
                search_hits(&state, "newdir/moved_sub").is_empty(),
                "moved subdir must NOT resurrect when parent newdir read_dir fails"
            );
            assert_eq!(
                search_hits(&state, "newdir/keep.txt").len(),
                1,
                "unobserved sibling keep.txt must remain preserved"
            );
            assert_eq!(search_hits(&state, "elsewhere/a.txt").len(), 1);
            assert_eq!(search_hits(&state, "elsewhere/moved_sub/nested.txt").len(), 1);
            assert_eq!(
                search_hits(&state, "locked/secret.txt").len(),
                1,
                "non-NotFound PermissionDenied probe must conservatively preserve row"
            );

            // Persisted cache must match live index (no stale resurrection on restart):
            let (_, reloaded) = cache::load_cache_in_dir(&env.cache_dir, Some(&enabled)).unwrap();
            let cache_total = |q: &str| {
                run_search(
                    &reloaded,
                    q,
                    &SearchFilters::default(),
                    &SearchSort::default(),
                    0,
                    50,
                    false,
                    true,
                    Some(&enabled),
                )
                .total
            };
            assert_eq!(cache_total("newdir/a.txt"), 0);
            assert_eq!(cache_total("newdir/moved_sub"), 0);
            assert_eq!(cache_total("newdir/keep.txt"), 1);
            assert_eq!(cache_total("elsewhere/a.txt"), 1);
            assert_eq!(cache_total("elsewhere/moved_sub/nested.txt"), 1);
            assert_eq!(cache_total("locked/secret.txt"), 1);
        }
    }
}
