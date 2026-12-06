use serde::Serialize;
use std::collections::{HashMap, HashSet};
use string_interner::{DefaultBackend, StringInterner, Symbol};

pub type SymbolId = u32;

const FLAG_IS_DIR: u8 = 1;

/// Join a parent directory and a leaf name into a full path string. Skips
/// the platform separator when `parent` already ends with one — otherwise
/// filesystem roots like `/` or `C:\` would produce `//home` / `C:\\Users`,
/// which then disagree with user-typed paths in path-mode search and sort.
pub fn join_path(parent: &str, name: &str) -> String {
    if parent.is_empty() {
        return name.to_string();
    }
    let last = parent.chars().last();
    let already_separated = matches!(last, Some('/')) || last == Some(std::path::MAIN_SEPARATOR);
    if already_separated {
        format!("{parent}{name}")
    } else {
        format!("{}{}{}", parent, std::path::MAIN_SEPARATOR, name)
    }
}

/// Describes a confirmed filesystem removal to reconcile against `FileIndex`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IndexRemoval {
    /// Equivalent path representations for the removed entry (e.g. exact input
    /// path plus parent-canonicalized path when an ancestor symlink was
    /// traversed). Must never dereference a leaf symlink target.
    pub paths: Vec<String>,
    /// True ONLY when the removed entry was confirmed to be a real directory
    /// (never a symlink, even a symlink to a directory).
    pub is_dir: bool,
}

/// Summary of entries removed during a `FileIndex::remove_paths` pass.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RemovalReport {
    pub removed_total: usize,
    pub removed_files: usize,
    pub removed_dirs: usize,
    pub removed_by_root: HashMap<String, u64>,
}

/// Normalize a path string for index matching without dereferencing symlinks
/// or lexically collapsing `..`. Collapses redundant separators and strips
/// trailing separators while preserving filesystem roots (`/` or `C:\`).
pub fn normalize_index_path(raw: &str) -> String {
    if raw.is_empty() {
        return String::new();
    }

    #[cfg(not(windows))]
    {
        let mut out = String::with_capacity(raw.len());
        let mut prev_sep = false;
        for ch in raw.chars() {
            if ch == '/' {
                if !prev_sep {
                    out.push('/');
                    prev_sep = true;
                }
            } else {
                out.push(ch);
                prev_sep = false;
            }
        }
        if out.len() > 1 && out.ends_with('/') {
            out.pop();
        }
        out
    }

    #[cfg(windows)]
    {
        let mut out = String::with_capacity(raw.len());
        let replaced = raw.replace('/', "\\");
        let is_unc = replaced.starts_with("\\\\");
        let mut chars = replaced.chars().peekable();
        if is_unc {
            out.push_str("\\\\");
            while matches!(chars.peek(), Some('\\')) {
                chars.next();
            }
        }
        let mut prev_sep = false;
        for ch in chars {
            if ch == '\\' {
                if !prev_sep {
                    out.push('\\');
                    prev_sep = true;
                }
            } else {
                out.push(ch);
                prev_sep = false;
            }
        }
        while out.ends_with('\\') && !is_windows_root(&out) {
            out.pop();
        }
        out
    }
}

#[cfg(windows)]
fn is_windows_root(path: &str) -> bool {
    if path == "\\" || path == "\\\\" {
        return true;
    }
    let bytes = path.as_bytes();
    bytes.len() == 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && bytes[2] == b'\\'
}

/// Split a normalized non-root path into `(parent, name)` matching `FileIndex`
/// storage conventions.
pub(crate) fn split_normalized_path(norm: &str) -> Option<(&str, &str)> {
    if norm.is_empty() {
        return None;
    }

    #[cfg(not(windows))]
    {
        if norm == "/" {
            return None;
        }
        match norm.rfind('/') {
            Some(0) => Some(("/", &norm[1..])),
            Some(pos) => Some((&norm[..pos], &norm[pos + 1..])),
            None => Some(("", norm)),
        }
    }

    #[cfg(windows)]
    {
        if is_windows_root(norm) {
            return None;
        }
        match norm.rfind('\\') {
            Some(0) => Some(("\\", &norm[1..])),
            Some(2) if norm.as_bytes().get(1) == Some(&b':') => Some((&norm[..3], &norm[3..])),
            Some(pos) => Some((&norm[..pos], &norm[pos + 1..])),
            None => Some(("", norm)),
        }
    }
}

/// True iff normalized `candidate` equals normalized `dir` or is a descendant
/// of `dir` along a path-component boundary (so `/data/project` never matches
/// `/data/project-backup`).
pub fn is_same_or_under_path(candidate: &str, dir: &str) -> bool {
    if dir.is_empty() {
        return false;
    }
    if candidate == dir {
        return true;
    }
    if !candidate.starts_with(dir) {
        return false;
    }

    #[cfg(not(windows))]
    {
        dir == "/" || candidate.as_bytes().get(dir.len()) == Some(&b'/')
    }

    #[cfg(windows)]
    {
        dir.ends_with('\\') || candidate.as_bytes().get(dir.len()) == Some(&b'\\')
    }
}

/// Per-root identity stored inside the index. `id` matches the configured
/// IndexRoot's stable id; `path` is the configured path; `canonical_path`
/// is the resolved path at scan time (or the configured path when the root
/// was unavailable). Carries through cache and search results so entries
/// can be attributed, preserved, removed, or filtered by root.
#[derive(Serialize, Clone, Debug)]
pub struct RootMeta {
    pub id: String,
    pub path: String,
    pub canonical_path: String,
}

#[derive(Serialize, Debug, Clone)]
pub struct SearchHit {
    pub name: String,
    pub path: String,
    pub is_dir: bool,
    pub size: u64,
    pub mtime: i64,
    pub root_id: String,
    pub root_path: String,
}

pub struct FileIndex {
    pub interner: StringInterner<DefaultBackend>,
    pub parent_id: Vec<SymbolId>,
    pub name_id: Vec<SymbolId>,
    pub root_sym: Vec<SymbolId>,
    pub size: Vec<u64>,
    pub mtime: Vec<i64>,
    pub flags: Vec<u8>,
    /// Map root_id -> metadata. Populated from the walker / cache.
    pub roots: HashMap<String, RootMeta>,
}

impl Default for FileIndex {
    fn default() -> Self {
        Self {
            interner: StringInterner::new(),
            parent_id: Vec::new(),
            name_id: Vec::new(),
            root_sym: Vec::new(),
            size: Vec::new(),
            mtime: Vec::new(),
            flags: Vec::new(),
            roots: HashMap::new(),
        }
    }
}

impl FileIndex {
    pub fn len(&self) -> usize {
        self.name_id.len()
    }

    pub fn push(
        &mut self,
        parent: &str,
        name: &str,
        size: u64,
        mtime: i64,
        is_dir: bool,
        root_id: &str,
    ) {
        let pid = self.interner.get_or_intern(parent).to_usize() as SymbolId;
        let nid = self.interner.get_or_intern(name).to_usize() as SymbolId;
        let rid = self.interner.get_or_intern(root_id).to_usize() as SymbolId;
        self.parent_id.push(pid);
        self.name_id.push(nid);
        self.root_sym.push(rid);
        self.size.push(size);
        self.mtime.push(mtime);
        self.flags.push(if is_dir { FLAG_IS_DIR } else { 0 });
    }

    pub fn upsert_root(&mut self, meta: RootMeta) {
        self.roots.insert(meta.id.clone(), meta);
    }

    pub fn get_name(&self, idx: usize) -> Option<&str> {
        let sym = string_interner::Symbol::try_from_usize(self.name_id[idx] as usize)?;
        self.interner.resolve(sym)
    }

    pub fn get_parent(&self, idx: usize) -> Option<&str> {
        let sym = string_interner::Symbol::try_from_usize(self.parent_id[idx] as usize)?;
        self.interner.resolve(sym)
    }

    pub fn get_root_id(&self, idx: usize) -> Option<&str> {
        let sym = string_interner::Symbol::try_from_usize(self.root_sym[idx] as usize)?;
        self.interner.resolve(sym)
    }

    pub fn get_hit(&self, idx: usize) -> SearchHit {
        let name = self.get_name(idx).unwrap_or("").to_string();
        let parent = self.get_parent(idx).unwrap_or("").to_string();
        let path = join_path(&parent, &name);
        let root_id = self.get_root_id(idx).unwrap_or("").to_string();
        let root_path = self
            .roots
            .get(&root_id)
            .map(|r| r.path.clone())
            .unwrap_or_default();
        SearchHit {
            name,
            path,
            is_dir: self.flags[idx] & FLAG_IS_DIR != 0,
            size: self.size[idx],
            mtime: self.mtime[idx],
            root_id,
            root_path,
        }
    }

    pub fn is_dir(&self, idx: usize) -> bool {
        self.flags[idx] & FLAG_IS_DIR != 0
    }

    /// Build a fresh FileIndex from `old` (entries owned by roots NOT in
    /// `replaced_roots`) plus `new_index` in full. Used after a scan to
    /// preserve entries for failed/missing roots while replacing entries
    /// for roots that were just rescanned.
    pub fn merge_replacing(
        old: &FileIndex,
        new_index: FileIndex,
        replaced_roots: &std::collections::HashSet<String>,
    ) -> FileIndex {
        let mut out = FileIndex::default();
        // Carry over metadata for roots we are NOT replacing.
        for (id, meta) in &old.roots {
            if !replaced_roots.contains(id) {
                out.upsert_root(meta.clone());
            }
        }
        // Replacement roots' metadata wins.
        for (_id, meta) in &new_index.roots {
            out.upsert_root(meta.clone());
        }
        // Preserve old entries owned by roots not being replaced.
        for i in 0..old.len() {
            let rid = old.get_root_id(i).unwrap_or("").to_string();
            if replaced_roots.contains(&rid) {
                continue;
            }
            let parent = old.get_parent(i).unwrap_or("").to_string();
            let name = old.get_name(i).unwrap_or("").to_string();
            out.push(
                &parent,
                &name,
                old.size[i],
                old.mtime[i],
                old.is_dir(i),
                &rid,
            );
        }
        // Append all new entries.
        for i in 0..new_index.len() {
            let rid = new_index.get_root_id(i).unwrap_or("").to_string();
            let parent = new_index.get_parent(i).unwrap_or("").to_string();
            let name = new_index.get_name(i).unwrap_or("").to_string();
            out.push(
                &parent,
                &name,
                new_index.size[i],
                new_index.mtime[i],
                new_index.is_dir(i),
                &rid,
            );
        }
        out
    }

    /// Incrementally remove entries matching `removals` in-place via a single
    /// compaction pass over the parallel vectors without re-interning strings.
    ///
    /// - Exact-path matches remove files, symlinks, and the directory row
    ///   itself.
    /// - Descendants (entries whose parent equals or lies under a target along
    ///   a path-component boundary) are removed ONLY when `removal.is_dir` is
    ///   true.
    /// - Matches across all roots so duplicate root memberships are removed
    ///   together while each removed row is counted once for its owning root.
    pub fn remove_paths(&mut self, removals: &[IndexRemoval]) -> RemovalReport {
        self.remove_paths_for_roots(removals, None)
    }

    /// Like `remove_paths`, optionally restricting removal to rows whose
    /// `root_id` belongs to `only_roots`. Used when reconciling entries newly
    /// published by specific replaced roots without disturbing preserved rows
    /// owned by un-replaced roots.
    pub fn remove_paths_for_roots(
        &mut self,
        removals: &[IndexRemoval],
        only_roots: Option<&HashSet<String>>,
    ) -> RemovalReport {
        self.remove_paths_with_exclusions(removals, only_roots, &[], &[])
    }

    /// Like `remove_paths_for_roots`, additionally preserving:
    /// - strict descendants whose parent is equal to or under any directory in
    ///   `preserve_descendants_of` (used when `read_dir` fails on a directory
    ///   while the directory entry itself was refreshed), and
    /// - both the entry itself and any descendants matching `preserve_subtrees`
    ///   (used when `symlink_metadata` fails with a non-`NotFound` error).
    pub fn remove_paths_with_exclusions(
        &mut self,
        removals: &[IndexRemoval],
        only_roots: Option<&HashSet<String>>,
        preserve_descendants_of: &[String],
        preserve_subtrees: &[String],
    ) -> RemovalReport {
        let len = self.len();
        if removals.is_empty() || len == 0 {
            return RemovalReport::default();
        }
        if let Some(roots) = only_roots {
            if roots.is_empty() {
                return RemovalReport::default();
            }
        }

        let norm_preserve_desc: Vec<String> = preserve_descendants_of
            .iter()
            .map(|p| normalize_index_path(p))
            .filter(|p| !p.is_empty())
            .collect();
        let norm_preserve_subtrees: Vec<String> = preserve_subtrees
            .iter()
            .map(|p| normalize_index_path(p))
            .filter(|p| !p.is_empty())
            .collect();

        let mut dir_targets: Vec<String> = Vec::new();
        let mut dir_seen: HashSet<String> = HashSet::new();
        let mut exact_by_parent: HashMap<String, Vec<String>> = HashMap::new();
        let mut exact_full: HashSet<String> = HashSet::new();

        for removal in removals {
            for raw in &removal.paths {
                let norm = normalize_index_path(raw);
                if norm.is_empty() {
                    continue;
                }
                if removal.is_dir && dir_seen.insert(norm.clone()) {
                    dir_targets.push(norm.clone());
                }
                if let Some((parent, name)) = split_normalized_path(&norm) {
                    if !name.is_empty() {
                        let list = exact_by_parent.entry(parent.to_string()).or_default();
                        if !list.iter().any(|existing| existing == name) {
                            list.push(name.to_string());
                        }
                    }
                }
                exact_full.insert(norm);
            }
        }

        if dir_targets.is_empty() && exact_full.is_empty() {
            return RemovalReport::default();
        }

        // Per-parent_id classification cache:
        // 0 = unclassified, 1 = skip, 2 = remove all children, 3 = check exact names,
        // 4 = fallback full-path check (empty parent).
        const CLASS_UNCHECKED: u8 = 0;
        const CLASS_SKIP: u8 = 1;
        const CLASS_REMOVE_ALL: u8 = 2;
        const CLASS_CHECK_EXACT: u8 = 3;
        const CLASS_FALLBACK_FULL: u8 = 4;

        let mut parent_class: Vec<u8> = vec![CLASS_UNCHECKED; self.interner.len()];
        let mut exact_names_by_pid: HashMap<SymbolId, Vec<String>> = HashMap::new();

        let mut report = RemovalReport::default();
        let mut write = 0usize;

        for read in 0..len {
            let root_allowed = match only_roots {
                Some(roots) => self
                    .get_root_id(read)
                    .is_some_and(|rid| roots.contains(rid)),
                None => true,
            };
            if !root_allowed {
                if write != read {
                    self.parent_id[write] = self.parent_id[read];
                    self.name_id[write] = self.name_id[read];
                    self.root_sym[write] = self.root_sym[read];
                    self.size[write] = self.size[read];
                    self.mtime[write] = self.mtime[read];
                    self.flags[write] = self.flags[read];
                }
                write += 1;
                continue;
            }

            let pid = self.parent_id[read];
            let pid_idx = pid as usize;
            let mut class = parent_class.get(pid_idx).copied().unwrap_or(CLASS_UNCHECKED);

            if class == CLASS_UNCHECKED {
                let raw_parent = self.get_parent(read).unwrap_or("");
                class = if raw_parent.is_empty() {
                    CLASS_FALLBACK_FULL
                } else {
                    let norm_parent = normalize_index_path(raw_parent);
                    if (!norm_preserve_desc.is_empty()
                        && norm_preserve_desc
                            .iter()
                            .any(|p| is_same_or_under_path(&norm_parent, p)))
                        || (!norm_preserve_subtrees.is_empty()
                            && norm_preserve_subtrees
                                .iter()
                                .any(|p| is_same_or_under_path(&norm_parent, p)))
                    {
                        CLASS_SKIP
                    } else if dir_targets
                        .iter()
                        .any(|d| is_same_or_under_path(&norm_parent, d))
                    {
                        CLASS_REMOVE_ALL
                    } else if let Some(names) = exact_by_parent.get(&norm_parent) {
                        exact_names_by_pid.insert(pid, names.clone());
                        CLASS_CHECK_EXACT
                    } else {
                        CLASS_SKIP
                    }
                };
                if let Some(slot) = parent_class.get_mut(pid_idx) {
                    *slot = class;
                }
            }

            let mut should_remove = match class {
                CLASS_SKIP => false,
                CLASS_REMOVE_ALL => true,
                CLASS_CHECK_EXACT => {
                    let name = self.get_name(read).unwrap_or("");
                    exact_names_by_pid
                        .get(&pid)
                        .is_some_and(|names| names.iter().any(|n| n == name))
                }
                _ => {
                    let parent = self.get_parent(read).unwrap_or("");
                    let name = self.get_name(read).unwrap_or("");
                    let full = normalize_index_path(&join_path(parent, name));
                    let preserved = (!norm_preserve_desc.is_empty()
                        && split_normalized_path(&full).is_some_and(|(p, _)| {
                            norm_preserve_desc
                                .iter()
                                .any(|d| is_same_or_under_path(p, d))
                        }))
                        || (!norm_preserve_subtrees.is_empty()
                            && norm_preserve_subtrees
                                .iter()
                                .any(|d| is_same_or_under_path(&full, d)));
                    !preserved
                        && (exact_full.contains(&full)
                            || dir_targets.iter().any(|d| is_same_or_under_path(&full, d)))
                }
            };

            if should_remove && !norm_preserve_subtrees.is_empty() && class != CLASS_FALLBACK_FULL {
                let parent = self.get_parent(read).unwrap_or("");
                let name = self.get_name(read).unwrap_or("");
                let full = normalize_index_path(&join_path(parent, name));
                if norm_preserve_subtrees
                    .iter()
                    .any(|p| is_same_or_under_path(&full, p))
                {
                    should_remove = false;
                }
            }

            if should_remove {
                report.removed_total += 1;
                if self.is_dir(read) {
                    report.removed_dirs += 1;
                } else {
                    report.removed_files += 1;
                }
                if let Some(rid) = self.get_root_id(read) {
                    if !rid.is_empty() {
                        *report.removed_by_root.entry(rid.to_string()).or_insert(0) += 1;
                    }
                }
            } else {
                if write != read {
                    self.parent_id[write] = self.parent_id[read];
                    self.name_id[write] = self.name_id[read];
                    self.root_sym[write] = self.root_sym[read];
                    self.size[write] = self.size[read];
                    self.mtime[write] = self.mtime[read];
                    self.flags[write] = self.flags[read];
                }
                write += 1;
            }
        }

        if write != len {
            self.parent_id.truncate(write);
            self.name_id.truncate(write);
            self.root_sym.truncate(write);
            self.size.truncate(write);
            self.mtime.truncate(write);
            self.flags.truncate(write);
        }

        report
    }

    /// Collect deduplicated indexed full paths under any directory in
    /// `dir_paths` along path-component boundaries. When `include_self` is
    /// false, only strict descendants (not the directory row itself) are
    /// returned. When `only_roots` is `Some`, restricts results to entries
    /// owned by a root in that set.
    pub fn collect_subtree_paths(
        &self,
        dir_paths: &[String],
        include_self: bool,
        only_roots: Option<&HashSet<String>>,
    ) -> Vec<String> {
        let targets: Vec<String> = dir_paths
            .iter()
            .map(|p| normalize_index_path(p))
            .filter(|p| !p.is_empty())
            .collect();
        if targets.is_empty() || self.len() == 0 {
            return Vec::new();
        }

        let mut exact_by_parent: HashMap<String, Vec<String>> = HashMap::new();
        if include_self {
            for t in &targets {
                if let Some((parent, name)) = split_normalized_path(t) {
                    if !name.is_empty() {
                        exact_by_parent
                            .entry(parent.to_string())
                            .or_default()
                            .push(name.to_string());
                    }
                }
            }
        }

        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for i in 0..self.len() {
            if let Some(roots) = only_roots {
                let rid = self.get_root_id(i).unwrap_or("");
                if !roots.contains(rid) {
                    continue;
                }
            }
            let raw_parent = self.get_parent(i).unwrap_or("");
            let name = self.get_name(i).unwrap_or("");
            let norm_parent = normalize_index_path(raw_parent);
            let in_subtree = if raw_parent.is_empty() {
                let full = normalize_index_path(&join_path(raw_parent, name));
                targets.iter().any(|t| {
                    is_same_or_under_path(&full, t) && (include_self || full != *t)
                })
            } else if targets.iter().any(|t| is_same_or_under_path(&norm_parent, t)) {
                true
            } else {
                include_self
                    && exact_by_parent
                        .get(&norm_parent)
                        .is_some_and(|names| names.iter().any(|n| n == name))
            };
            if in_subtree {
                let full = join_path(raw_parent, name);
                if seen.insert(full.clone()) {
                    out.push(full);
                }
            }
        }
        out
    }

    /// Tally `(files, dirs)` currently indexed for each `root_id`.
    pub fn root_tallies(&self) -> HashMap<String, (u64, u64)> {
        let mut tallies: HashMap<String, (u64, u64)> = HashMap::new();
        for i in 0..self.len() {
            if let Some(rid) = self.get_root_id(i) {
                if !rid.is_empty() {
                    let entry = tallies.entry(rid.to_string()).or_insert((0, 0));
                    if self.is_dir(i) {
                        entry.1 += 1;
                    } else {
                        entry.0 += 1;
                    }
                }
            }
        }
        tallies
    }
}

#[cfg(test)]
mod index_removal_tests {
    use super::*;

    #[test]
    fn path_normalization_and_boundaries_avoid_prefix_collisions() {
        #[cfg(not(windows))]
        {
            assert_eq!(normalize_index_path("/"), "/");
            assert_eq!(normalize_index_path("///"), "/");
            assert_eq!(normalize_index_path("/data/project/"), "/data/project");
            assert_eq!(normalize_index_path("/data//project///"), "/data/project");
            assert_eq!(
                normalize_index_path("/data/link/../other"),
                "/data/link/../other"
            );

            assert!(is_same_or_under_path("/data/project", "/data/project"));
            assert!(is_same_or_under_path("/data/project/sub", "/data/project"));
            assert!(!is_same_or_under_path(
                "/data/project-backup",
                "/data/project"
            ));
            assert!(!is_same_or_under_path(
                "/data/project-backup/a",
                "/data/project"
            ));
            assert!(!is_same_or_under_path("/data/Project", "/data/project"));
            assert!(is_same_or_under_path("/anything", "/"));
            assert!(!is_same_or_under_path("/anything", ""));
        }
    }

    #[test]
    fn remove_paths_handles_root_level_and_case_sensitivity() {
        #[cfg(not(windows))]
        {
            let mut idx = FileIndex::default();
            idx.upsert_root(RootMeta {
                id: "r1".into(),
                path: "/".into(),
                canonical_path: "/".into(),
            });
            idx.push("/", "Alpha", 10, 1, false, "r1");
            idx.push("/", "alpha", 10, 1, false, "r1");
            idx.push("/", "dir", 0, 1, true, "r1");
            idx.push("/dir", "child.txt", 5, 1, false, "r1");
            idx.push("/", "dir2", 0, 1, true, "r1");
            idx.push("/dir2", "stay.txt", 5, 1, false, "r1");

            let report = idx.remove_paths(&[
                IndexRemoval {
                    paths: vec!["/alpha".into()],
                    is_dir: false,
                },
                IndexRemoval {
                    paths: vec!["/dir".into()],
                    is_dir: true,
                },
            ]);
            assert_eq!(report.removed_total, 3);
            assert_eq!(report.removed_files, 2);
            assert_eq!(report.removed_dirs, 1);
            assert_eq!(report.removed_by_root.get("r1"), Some(&3));
            assert_eq!(idx.len(), 3);
            let remaining: Vec<String> = (0..idx.len()).map(|i| idx.get_hit(i).path).collect();
            assert_eq!(remaining, vec!["/Alpha", "/dir2", "/dir2/stay.txt"]);
        }
    }
}
