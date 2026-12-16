use crate::fileops::{self, atomic_rename_no_replace, AtomicRenameError};
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};

#[derive(Deserialize, Clone, Debug)]
#[serde(tag = "type")]
pub enum RenameRule {
    #[serde(rename = "prefix")]
    Prefix { text: String },
    #[serde(rename = "suffix")]
    Suffix { text: String },
    #[serde(rename = "remove")]
    Remove {
        text: String,
        case_sensitive: bool,
        #[serde(default)]
        stem_only: bool,
    },
    #[serde(rename = "remove_range")]
    RemoveRange { start: i32, end: i32 },
    #[serde(rename = "replace")]
    Replace {
        from: String,
        to: String,
        case_sensitive: bool,
        #[serde(default)]
        stem_only: bool,
    },
    #[serde(rename = "regex_replace")]
    RegexReplace {
        pattern: String,
        replacement: String,
        #[serde(default)]
        stem_only: bool,
    },
    #[serde(rename = "numbering")]
    Numbering {
        start: u32,
        step: u32,
        padding: u32,
        position: String,
        #[serde(default)]
        separator: Option<String>,
    },
    #[serde(rename = "case_change")]
    CaseChange { mode: String },
    #[serde(rename = "ext_change")]
    ExtChange { new_ext: String },
    #[serde(rename = "ext_case")]
    ExtCase { mode: String },
    #[serde(rename = "remove_ends")]
    RemoveEnds { first: u32, last: u32 },
    #[serde(rename = "insert_at")]
    InsertAt { text: String, position: i32 },
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct RenamePreviewItem {
    pub original_path: String,
    pub original_name: String,
    pub new_name: String,
    pub new_path: String,
    pub status: String,
    pub message: Option<String>,
}

#[derive(Clone, Debug)]
pub struct RenameRecord {
    pub original: String,
    pub renamed: String,
}

fn split_stem_ext(name: &str) -> (&str, &str) {
    match name.rfind('.') {
        Some(pos) if pos > 0 => (&name[..pos], &name[pos..]),
        _ => (name, ""),
    }
}

fn apply_to_stem<F: Fn(&str) -> String>(name: &str, f: F) -> String {
    let (stem, ext) = split_stem_ext(name);
    format!("{}{}", f(stem), ext)
}

fn apply_rule(name: &str, rule: &RenameRule, index: usize) -> Result<String, String> {
    let (stem, ext) = split_stem_ext(name);

    match rule {
        RenameRule::Prefix { text } => Ok(format!("{}{}{}", text, stem, ext)),
        RenameRule::Suffix { text } => Ok(format!("{}{}{}", stem, text, ext)),
        RenameRule::Remove {
            text,
            case_sensitive,
            stem_only,
        } => {
            let f = |s: &str| -> String {
                if *case_sensitive {
                    s.replace(text.as_str(), "")
                } else {
                    case_insensitive_replace(s, text, "")
                }
            };
            if *stem_only {
                Ok(apply_to_stem(name, f))
            } else {
                Ok(f(name))
            }
        }
        RenameRule::RemoveRange { start, end } => {
            let chars: Vec<char> = stem.chars().collect();
            let len = chars.len() as i32;
            let s = normalize_index(*start, len);
            let e = normalize_index(*end, len);
            if e <= s || s >= len {
                return Ok(name.to_string());
            }
            let new_stem: String = chars
                .iter()
                .enumerate()
                .filter(|(i, _)| {
                    let i = *i as i32;
                    i < s || i >= e
                })
                .map(|(_, c)| *c)
                .collect();
            Ok(format!("{}{}", new_stem, ext))
        }
        RenameRule::Replace {
            from,
            to,
            case_sensitive,
            stem_only,
        } => {
            let f = |s: &str| -> String {
                if *case_sensitive {
                    s.replace(from.as_str(), to.as_str())
                } else {
                    case_insensitive_replace(s, from, to)
                }
            };
            if *stem_only {
                Ok(apply_to_stem(name, f))
            } else {
                Ok(f(name))
            }
        }
        RenameRule::RegexReplace {
            pattern,
            replacement,
            stem_only,
        } => {
            let re = Regex::new(pattern).map_err(|e| format!("Invalid regex: {e}"))?;
            if *stem_only {
                Ok(apply_to_stem(name, |s| {
                    re.replace_all(s, replacement.as_str()).to_string()
                }))
            } else {
                Ok(re.replace_all(name, replacement.as_str()).to_string())
            }
        }
        RenameRule::Numbering {
            start,
            step,
            padding,
            position,
            separator,
        } => {
            let number = start + (index as u32 * step);
            let formatted = format!("{:0>width$}", number, width = *padding as usize);
            let sep = separator.clone().unwrap_or_else(|| "_".to_string());
            match position.as_str() {
                "prefix" => Ok(format!("{}{}{}{}", formatted, sep, stem, ext)),
                _ => Ok(format!("{}{}{}{}", stem, sep, formatted, ext)),
            }
        }
        RenameRule::CaseChange { mode } => {
            let new_stem = match mode.as_str() {
                "upper" => stem.to_uppercase(),
                "lower" => stem.to_lowercase(),
                "title" => title_case(stem),
                "sentence" => sentence_case(stem),
                _ => stem.to_string(),
            };
            Ok(format!("{}{}", new_stem, ext))
        }
        RenameRule::ExtCase { mode } => {
            let new_ext = match mode.as_str() {
                "upper" => ext.to_uppercase(),
                "lower" => ext.to_lowercase(),
                _ => ext.to_string(),
            };
            Ok(format!("{}{}", stem, new_ext))
        }
        RenameRule::ExtChange { new_ext } => {
            if new_ext.is_empty() {
                Ok(stem.to_string())
            } else if new_ext.starts_with('.') {
                Ok(format!("{}{}", stem, new_ext))
            } else {
                Ok(format!("{}.{}", stem, new_ext))
            }
        }
        RenameRule::RemoveEnds { first, last } => {
            let chars: Vec<char> = stem.chars().collect();
            let len = chars.len() as i32;
            let start = *first as i32;
            let end = (len - *last as i32).max(start);
            if start >= len || start >= end {
                return Ok(name.to_string());
            }
            let new_stem: String = chars[start as usize..end as usize].iter().collect();
            Ok(format!("{}{}", new_stem, ext))
        }
        RenameRule::InsertAt { text, position } => {
            if text.is_empty() {
                return Ok(name.to_string());
            }
            let chars: Vec<char> = stem.chars().collect();
            let len = chars.len() as i32;
            // Symmetric indexing: 0 = start of stem, -1 = end of stem
            // (i.e. just before extension), -2 = before last stem char, ...
            // Positive overflow clamps to end; negative overflow clamps to 0.
            let mut idx = if *position < 0 {
                len + 1 + *position
            } else {
                *position
            };
            if idx < 0 {
                idx = 0;
            }
            if idx > len {
                idx = len;
            }
            let mut new_stem: String = chars[..idx as usize].iter().collect();
            new_stem.push_str(text);
            new_stem.extend(chars[idx as usize..].iter());
            Ok(format!("{}{}", new_stem, ext))
        }
    }
}

fn normalize_index(idx: i32, len: i32) -> i32 {
    if idx < 0 {
        (len + idx).max(0)
    } else {
        idx.min(len)
    }
}

fn case_insensitive_replace(haystack: &str, needle: &str, replacement: &str) -> String {
    if needle.is_empty() {
        return haystack.to_string();
    }
    let lower_haystack = haystack.to_lowercase();
    let lower_needle = needle.to_lowercase();
    let mut result = String::new();
    let mut last = 0;
    for (idx, _) in lower_haystack.match_indices(&lower_needle) {
        result.push_str(&haystack[last..idx]);
        result.push_str(replacement);
        last = idx + needle.len();
    }
    result.push_str(&haystack[last..]);
    result
}

fn title_case(s: &str) -> String {
    let mut result = String::new();
    let mut capitalize_next = true;
    for c in s.chars() {
        if c.is_whitespace() || c == '_' || c == '-' {
            result.push(c);
            capitalize_next = true;
        } else if capitalize_next {
            result.extend(c.to_uppercase());
            capitalize_next = false;
        } else {
            result.extend(c.to_lowercase());
            capitalize_next = false;
        }
    }
    result
}

fn sentence_case(s: &str) -> String {
    let mut result = String::new();
    let mut capitalize = true;
    for c in s.chars() {
        if capitalize && c.is_alphabetic() {
            result.extend(c.to_uppercase());
            capitalize = false;
        } else {
            result.extend(c.to_lowercase());
        }
    }
    result
}

pub fn preview_rename(paths: &[String], rules: &[RenameRule]) -> Vec<RenamePreviewItem> {
    let mut previews: Vec<RenamePreviewItem> = Vec::with_capacity(paths.len());

    for (index, path) in paths.iter().enumerate() {
        let p = Path::new(path);
        let original_name = p
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        let parent = p
            .parent()
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_default();

        let mut name = original_name.clone();
        let mut error: Option<String> = None;

        for rule in rules {
            match apply_rule(&name, rule, index) {
                Ok(new_name) => name = new_name,
                Err(e) => {
                    error = Some(e);
                    break;
                }
            }
        }

        if error.is_none() {
            if let Some(msg) = validate_filename(&name) {
                error = Some(msg);
            }
        }

        let new_path = if parent.is_empty() {
            name.clone()
        } else {
            format!("{}{}{}", parent, std::path::MAIN_SEPARATOR, name)
        };

        let status = if error.is_some() {
            "error".to_string()
        } else if name == original_name {
            "unchanged".to_string()
        } else {
            "ok".to_string()
        };

        previews.push(RenamePreviewItem {
            original_path: path.clone(),
            original_name,
            new_name: name,
            new_path,
            status,
            message: error,
        });
    }

    detect_conflicts(&mut previews, paths);
    previews
}

/// Approximation of the FS's case-folding rule for collision detection.
/// Windows NTFS and macOS HFS+/APFS default volumes fold ASCII case; Linux
/// ext4/btrfs/etc. do not. We use this only for in-memory comparison —
/// `Path::exists()` already handles filesystem-side folding correctly.
fn normalize_path_for_collision(p: &str) -> String {
    if cfg!(any(target_os = "windows", target_os = "macos")) {
        p.to_lowercase()
    } else {
        p.to_string()
    }
}

/// Cross-platform filename validation. Rejects names that would be
/// invalid on any major OS so that renames produced on Linux/macOS don't
/// silently break when files later land on a Windows share, OneDrive
/// sync, or Windows guest. Returns the user-facing error message when
/// the name is invalid, `None` when it's fine.
fn validate_filename(name: &str) -> Option<String> {
    if name.is_empty() {
        return Some("Name would be empty".to_string());
    }
    if name.contains('/') || name.contains('\\') {
        return Some("Name contains path separators".to_string());
    }
    if name.contains('\0') {
        return Some("Name contains null bytes".to_string());
    }
    for c in name.chars() {
        let cp = c as u32;
        if cp < 0x20 || cp == 0x7f {
            return Some("Name contains control characters".to_string());
        }
    }
    const WIN_INVALID: &[char] = &['<', '>', ':', '"', '|', '?', '*'];
    for c in name.chars() {
        if WIN_INVALID.contains(&c) {
            return Some(format!("Name contains invalid character: {c}"));
        }
    }
    if name.ends_with(' ') || name.ends_with('.') {
        return Some("Name ends with a space or dot".to_string());
    }
    let stem = match name.rfind('.') {
        Some(pos) if pos > 0 => &name[..pos],
        _ => name,
    };
    let upper = stem.to_ascii_uppercase();
    const RESERVED: &[&str] = &[
        "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7",
        "COM8", "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
    ];
    if RESERVED.contains(&upper.as_str()) {
        return Some(format!("Name is a reserved device name: {stem}"));
    }
    None
}

fn detect_conflicts(previews: &mut [RenamePreviewItem], original_paths: &[String]) {
    // Duplicate-target detection uses the platform-aware normalized form so
    // foo.txt and FOO.txt are caught as conflicts on case-insensitive
    // filesystems even though their raw strings differ.
    let mut seen: HashMap<String, usize> = HashMap::new();
    let mut conflict_indices: Vec<(usize, usize)> = Vec::new();

    for (i, preview) in previews.iter().enumerate() {
        if preview.status != "ok" {
            continue;
        }
        let key = normalize_path_for_collision(&preview.new_path);
        if let Some(&first) = seen.get(&key) {
            conflict_indices.push((first, i));
        } else {
            seen.insert(key, i);
        }
    }

    for (a, b) in conflict_indices {
        previews[a].status = "conflict".to_string();
        previews[a].message = Some("Duplicate target name".to_string());
        previews[b].status = "conflict".to_string();
        previews[b].message = Some("Duplicate target name".to_string());
    }

    // External collision: target normalizes to an existing filesystem path
    // that is NOT another original being renamed in this same batch.
    // Within-batch collisions (swap A↔B, cycle A→B→C→A, case-only flip
    // on a case-insensitive FS) are resolved by the staging in
    // `apply_rename` and must not be flagged here.
    let original_set: HashSet<String> = original_paths
        .iter()
        .map(|p| normalize_path_for_collision(p))
        .collect();
    for preview in previews.iter_mut() {
        if preview.status != "ok" {
            continue;
        }
        let new_norm = normalize_path_for_collision(&preview.new_path);
        let orig_norm = normalize_path_for_collision(&preview.original_path);
        if new_norm == orig_norm {
            // No-op or pure case-only rename — staging handles it.
            continue;
        }
        if original_set.contains(&new_norm) {
            // In-batch swap/cycle — staging handles it.
            continue;
        }
        match fileops::entry_occupied(Path::new(&preview.new_path)) {
            Ok(false) => {}
            Ok(true) => {
                preview.status = "conflict".to_string();
                preview.message = Some("Would overwrite existing file".to_string());
            }
            Err(e) => {
                preview.status = "conflict".to_string();
                preview.message = Some(format!("Cannot check destination: {}", e));
            }
        }
    }
}

struct StagedRename {
    original: String,
    temp: String,
    final_path: String,
    original_name: String,
}

/// A directory reserved exclusively by this rename operation. Created with
/// `fs::create_dir`, which fails atomically when the path already exists.
/// Once the reservation succeeds, the OS guarantees no other process can
/// have allocated the same path, so any temp filenames placed inside are
/// protected from sibling collisions.
struct ReservedTempDir {
    path: PathBuf,
}

impl ReservedTempDir {
    /// Reserve a hidden, unique-named temp directory beside `parent`. Same
    /// filesystem as `parent`, so subsequent `std::fs::rename` moves into
    /// the directory remain atomic. Retries on `AlreadyExists`; bubbles
    /// other errors to the caller.
    fn create_in(parent: &Path) -> Result<Self, String> {
        Self::create_in_with(parent, || uuid::Uuid::new_v4().to_string())
    }

    fn create_in_with<F: FnMut() -> String>(
        parent: &Path,
        mut gen_token: F,
    ) -> Result<Self, String> {
        for _ in 0..32 {
            let token = gen_token();
            let name = format!(".__cove_rename_{}", token);
            let path = parent.join(name);
            match std::fs::create_dir(&path) {
                Ok(()) => return Ok(Self { path }),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => {
                    return Err(format!(
                        "Cannot reserve temp directory in '{}': {}",
                        parent.display(),
                        e
                    ));
                }
            }
        }
        Err(format!(
            "Could not reserve a unique temp directory in '{}'",
            parent.display()
        ))
    }

    fn child(&self, name: &str) -> PathBuf {
        self.path.join(name)
    }

    /// Remove the reserved directory if (and only if) it is empty. Returns
    /// `true` when removed (or already gone) and `false` when files remain
    /// inside — those must be preserved for manual recovery.
    fn try_cleanup(&self) -> bool {
        match std::fs::remove_dir(&self.path) {
            Ok(()) => true,
            Err(e) if e.kind() == io::ErrorKind::NotFound => true,
            Err(_) => false,
        }
    }
}

/// One reserved temp directory per source parent. Renames in this app stay
/// within their parent, but a batch can span multiple parents, so we keep a
/// dir per parent and reuse it for both forward staging temps and rollback
/// temps. The map is also the cleanup roster.
struct TempRegistry {
    dirs: HashMap<PathBuf, ReservedTempDir>,
}

impl TempRegistry {
    fn new() -> Self {
        Self {
            dirs: HashMap::new(),
        }
    }

    fn reserve_for(&mut self, parent: &Path) -> Result<&ReservedTempDir, String> {
        if !self.dirs.contains_key(parent) {
            let reserved = ReservedTempDir::create_in(parent)?;
            self.dirs.insert(parent.to_path_buf(), reserved);
        }
        Ok(self.dirs.get(parent).expect("just inserted"))
    }

    /// Reserve (or reuse) the temp dir for `host_path`'s parent and return
    /// `<reserved_dir>/<child_name>`. Within a parent, callers pass distinct
    /// `child_name`s (e.g. `s_<orig>` for staging vs `r_<final>` for
    /// rollback) to avoid intra-batch collisions.
    fn child_path(&mut self, host_path: &str, child_name: &str) -> Result<PathBuf, String> {
        let p = Path::new(host_path);
        let parent = p
            .parent()
            .ok_or_else(|| format!("'{}' has no parent directory", host_path))?;
        let dir = self.reserve_for(parent)?;
        Ok(dir.child(child_name))
    }

    /// Remove every reserved dir that is now empty. Non-empty dirs are kept
    /// (they hold files for manual recovery) and their paths are returned.
    fn cleanup_empty(&self) -> Vec<PathBuf> {
        let mut leftovers: Vec<PathBuf> = Vec::new();
        for d in self.dirs.values() {
            if !d.try_cleanup() {
                leftovers.push(d.path.clone());
            }
        }
        leftovers
    }
}

/// Move `temp` back to `original` using an atomic no-overwrite primitive.
/// Returns `Err(reason)` when the original is occupied, the platform lacks
/// a safe directory-capable no-replace primitive, or the move fails for
/// any other reason. In every error case the temp path is left in place
/// for manual recovery and the reserved temp directory is preserved by
/// the registry's `cleanup_empty`. The destination existence check and
/// the move are performed atomically by the kernel.
fn restore_no_overwrite(temp: &Path, original: &Path) -> Result<(), String> {
    match atomic_rename_no_replace(temp, original) {
        Ok(()) => Ok(()),
        Err(AtomicRenameError::DestinationExists) => {
            Err("original path is occupied by another file".to_string())
        }
        Err(AtomicRenameError::Unsupported) => Err(
            "atomic directory-capable no-replace rename is not supported on this platform"
                .to_string(),
        ),
        Err(AtomicRenameError::CrossDevice) => Err(format!(
            "atomic no-overwrite restore '{}' -> '{}' cannot cross filesystems",
            temp.display(),
            original.display()
        )),
        Err(AtomicRenameError::Io(e)) => Err(format!(
            "atomic no-overwrite restore '{}' -> '{}' failed: {}",
            temp.display(),
            original.display(),
            e
        )),
    }
}

/// Roll back a partially-finalized batch without ever overwriting a path
/// that might be occupied. Phase 1 parks finalized files into the reserved
/// temp dir; phase 2 restores those temps to originals only if the original
/// is empty; phase 3 does the same for staged-but-not-finalized items.
/// Occupied originals are left alone and reported with full recovery
/// information so the user can finish the restore by hand.
fn rollback_full(
    registry: &mut TempRegistry,
    records: &[RenameRecord],
    staged: &[StagedRename],
    failed_idx: usize,
) -> Vec<String> {
    let mut errors: Vec<String> = Vec::new();

    // Phase 1: park each finalized file at a unique rollback temp inside
    // its parent's reserved directory. The reserved dir is exclusive to
    // this operation, so no external process can hijack the temp path.
    let mut rollback_temps: Vec<(PathBuf, String, String)> = Vec::with_capacity(records.len());
    for r in records {
        let renamed_path = Path::new(&r.renamed);
        let renamed_name = match renamed_path.file_name() {
            Some(n) => n.to_string_lossy().to_string(),
            None => {
                errors.push(format!(
                    "Rollback could not derive basename for FINALIZED file '{}' (original '{}'). \
                     Manual restore required.",
                    r.renamed, r.original
                ));
                continue;
            }
        };
        let temp_path = match registry.child_path(&r.renamed, &format!("r_{}", renamed_name)) {
            Ok(p) => p,
            Err(e) => {
                errors.push(format!(
                    "Rollback could not reserve temp for FINALIZED file '{}' (original '{}'): {}. \
                     Manual restore required.",
                    r.renamed, r.original, e
                ));
                continue;
            }
        };
        if let Err(e) = std::fs::rename(&r.renamed, &temp_path) {
            errors.push(format!(
                "Rollback could not park FINALIZED file '{}' at temp '{}' (original '{}'): {}. \
                 Manual restore required.",
                r.renamed,
                temp_path.display(),
                r.original,
                e
            ));
            continue;
        }
        rollback_temps.push((temp_path, r.original.clone(), r.renamed.clone()));
    }

    // Phase 2: move each rollback temp back to its original path. If the
    // original was recreated by another process, leave the temp in place
    // and report rather than overwrite.
    for (temp_path, original, renamed) in &rollback_temps {
        let orig_path = Path::new(original);
        if let Err(reason) = restore_no_overwrite(temp_path, orig_path) {
            errors.push(format!(
                "Rollback skipped restore of FINALIZED file: original '{}' (was renamed to '{}'); \
                 file preserved at '{}'; reason: {}. Move it back manually if appropriate.",
                original,
                renamed,
                temp_path.display(),
                reason
            ));
        }
    }

    // Phase 3: restore staged-but-not-finalized files. Their originals were
    // vacated in stage 1 of the forward pass, but a third party could have
    // re-created them in the meantime, so the same no-overwrite check
    // applies.
    for s in staged[failed_idx..].iter().rev() {
        let temp_path = Path::new(&s.temp);
        let orig_path = Path::new(&s.original);
        if let Err(reason) = restore_no_overwrite(temp_path, orig_path) {
            errors.push(format!(
                "Rollback skipped restore of STAGED file '{}': original '{}'; \
                 file preserved at '{}'; reason: {}. Move it back manually if appropriate.",
                s.original_name, s.original, s.temp, reason
            ));
        }
    }

    errors
}

fn format_rollback_error(
    primary: String,
    rollback_errors: &[String],
    leftover_dirs: &[PathBuf],
) -> String {
    let mut out = primary;
    if !rollback_errors.is_empty() {
        out.push_str(&format!(
            "\nRollback reported {} issue(s): {}",
            rollback_errors.len(),
            rollback_errors.join(" | ")
        ));
    }
    if !leftover_dirs.is_empty() {
        let paths: Vec<String> = leftover_dirs
            .iter()
            .map(|p| p.display().to_string())
            .collect();
        out.push_str(&format!(
            "\nFiles preserved for manual recovery in: {}",
            paths.join(", ")
        ));
    }
    out
}

#[derive(Debug)]
pub(crate) struct ApplyRenameOutcome {
    pub records: Option<Vec<RenameRecord>>,
    /// Public original/final paths whose filesystem state may have changed
    /// (empty when validation/probe failed before staging or nothing needed
    /// renaming; includes staged public paths even after a clean rollback so
    /// concurrent scans that walked during staging cannot drop restored
    /// originals). Never includes private staging directories.
    pub affected_public_paths: Vec<String>,
    pub error: Option<String>,
}

#[derive(Debug)]
pub(crate) struct UndoRenameOutcome {
    pub applied: Vec<RenameRecord>,
    pub error: Option<String>,
}

fn collect_unique_public_paths(
    staged: &[StagedRename],
    records: &[RenameRecord],
) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for s in staged {
        if seen.insert(s.original.clone()) {
            out.push(s.original.clone());
        }
    }
    for r in records {
        if seen.insert(r.original.clone()) {
            out.push(r.original.clone());
        }
        if seen.insert(r.renamed.clone()) {
            out.push(r.renamed.clone());
        }
    }
    out
}

#[cfg(test)]
pub fn apply_rename(previews: &[RenamePreviewItem]) -> Result<Vec<RenameRecord>, String> {
    apply_rename_inner(
        previews,
        fileops::probe_no_replace,
        atomic_rename_no_replace,
        |_| {},
    )
}

pub(crate) fn apply_rename_outcome(previews: &[RenamePreviewItem]) -> ApplyRenameOutcome {
    apply_rename_outcome_inner(
        previews,
        fileops::probe_no_replace,
        atomic_rename_no_replace,
        |_| {},
    )
}

#[cfg(test)]
pub(crate) fn apply_rename_outcome_before_publish(
    previews: &[RenamePreviewItem],
    before_publish: impl FnMut(&str),
) -> ApplyRenameOutcome {
    apply_rename_outcome_inner(
        previews,
        fileops::probe_no_replace,
        atomic_rename_no_replace,
        before_publish,
    )
}

#[cfg(test)]
fn apply_rename_inner(
    previews: &[RenamePreviewItem],
    probe: impl FnMut(&Path) -> Result<(), AtomicRenameError>,
    publish: impl FnMut(&Path, &Path) -> Result<(), AtomicRenameError>,
    before_publish: impl FnMut(&str),
) -> Result<Vec<RenameRecord>, String> {
    let outcome = apply_rename_outcome_inner(previews, probe, publish, before_publish);
    match outcome.records {
        Some(records) => Ok(records),
        None => Err(outcome.error.unwrap_or_default()),
    }
}

fn apply_rename_outcome_inner(
    previews: &[RenamePreviewItem],
    mut probe: impl FnMut(&Path) -> Result<(), AtomicRenameError>,
    mut publish: impl FnMut(&Path, &Path) -> Result<(), AtomicRenameError>,
    mut before_publish: impl FnMut(&str),
) -> ApplyRenameOutcome {
    for p in previews {
        if p.status == "error" || p.status == "conflict" {
            return ApplyRenameOutcome {
                records: None,
                affected_public_paths: Vec::new(),
                error: Some(format!(
                    "Cannot apply: '{}' has status '{}'",
                    p.original_name, p.status
                )),
            };
        }
    }

    // Only operations that actually change the path need to move; "unchanged"
    // rows are skipped, and rows where the raw string differs but the
    // normalized form matches the original (some pathological no-ops) also
    // skip — staging would just shuffle them through a temp for nothing.
    let ops: Vec<&RenamePreviewItem> = previews
        .iter()
        .filter(|p| p.status == "ok" && p.original_path != p.new_path)
        .collect();

    if ops.is_empty() {
        return ApplyRenameOutcome {
            records: Some(Vec::new()),
            affected_public_paths: Vec::new(),
            error: None,
        };
    }

    let mut registry = TempRegistry::new();

    // Reserve every needed parent before probing, and probe every reservation
    // before any user source moves. Refusal leaves all originals untouched.
    for p in &ops {
        let reservation = Path::new(&p.original_path)
            .parent()
            .ok_or_else(|| format!("'{}' has no parent directory", p.original_path))
            .and_then(|parent| registry.reserve_for(parent).map(|_| ()));
        if let Err(e) = reservation {
            let leftovers = registry.cleanup_empty();
            return ApplyRenameOutcome {
                records: None,
                affected_public_paths: Vec::new(),
                error: Some(format_rollback_error(e, &[], &leftovers)),
            };
        }
    }
    for dir in registry.dirs.values() {
        if let Err(e) = probe(&dir.path) {
            let leftovers = registry.cleanup_empty();
            return ApplyRenameOutcome {
                records: None,
                affected_public_paths: Vec::new(),
                error: Some(format_rollback_error(
                    format!(
                        "Atomic no-replace capability probe in '{}' failed: {}",
                        dir.path.display(),
                        e
                    ),
                    &[],
                    &leftovers,
                )),
            };
        }
    }

    // Stage 1: rename every source into its parent's reserved temp dir.
    // The reserved dir is created with `fs::create_dir`, which is atomic
    // wrt other processes, so paths inside it are immune to the
    // check-then-rename race the previous helper had. Staging breaks
    // in-batch cycles/swaps and moves case-only renames out of the way
    // on case-insensitive filesystems before the final name is reused.
    let mut staged: Vec<StagedRename> = Vec::with_capacity(ops.len());
    for p in &ops {
        let temp_path =
            match registry.child_path(&p.original_path, &format!("s_{}", p.original_name)) {
                Ok(t) => t,
                Err(e) => {
                    let rb = rollback_full(&mut registry, &[], &staged, 0);
                    let leftovers = registry.cleanup_empty();
                    let affected = collect_unique_public_paths(&staged, &[]);
                    return ApplyRenameOutcome {
                        records: None,
                        affected_public_paths: affected,
                        error: Some(format_rollback_error(
                            format!("Cannot reserve temp for '{}': {}", p.original_name, e),
                            &rb,
                            &leftovers,
                        )),
                    };
                }
            };
        if let Err(e) = std::fs::rename(&p.original_path, &temp_path) {
            let rb = rollback_full(&mut registry, &[], &staged, 0);
            let leftovers = registry.cleanup_empty();
            let affected = collect_unique_public_paths(&staged, &[]);
            return ApplyRenameOutcome {
                records: None,
                affected_public_paths: affected,
                error: Some(format_rollback_error(
                    format!("Failed to stage '{}': {}", p.original_name, e),
                    &rb,
                    &leftovers,
                )),
            };
        }
        staged.push(StagedRename {
            original: p.original_path.clone(),
            temp: temp_path.to_string_lossy().to_string(),
            final_path: p.new_path.clone(),
            original_name: p.original_name.clone(),
        });
    }

    // Stage 2: atomically publish temp -> final without replacing any entry.
    let mut records: Vec<RenameRecord> = Vec::with_capacity(staged.len());
    for (i, s) in staged.iter().enumerate() {
        before_publish(&s.final_path);
        if let Err(e) = publish(Path::new(&s.temp), Path::new(&s.final_path)) {
            let rb = rollback_full(&mut registry, &records, &staged, i);
            let leftovers = registry.cleanup_empty();
            let primary = match e {
                AtomicRenameError::DestinationExists => {
                    format!("Refusing to overwrite existing file: {}", s.final_path)
                }
                other => format!(
                    "Failed to rename '{}' to '{}': {}",
                    s.original_name, s.final_path, other
                ),
            };
            let affected = collect_unique_public_paths(&staged, &records);
            return ApplyRenameOutcome {
                records: None,
                affected_public_paths: affected,
                error: Some(format_rollback_error(primary, &rb, &leftovers)),
            };
        }
        records.push(RenameRecord {
            original: s.original.clone(),
            renamed: s.final_path.clone(),
        });
    }

    // Success: every reserved temp dir is now empty. Remove them. If any
    // are non-empty (defensive — should not happen on success), preserve
    // them so the user can investigate manually.
    let _ = registry.cleanup_empty();

    let affected_public_paths = collect_unique_public_paths(&[], &records);
    ApplyRenameOutcome {
        records: Some(records),
        affected_public_paths,
        error: None,
    }
}

pub(crate) fn undo_rename_outcome_with(
    records: &[RenameRecord],
    mut before_step: impl FnMut(&RenameRecord),
) -> UndoRenameOutcome {
    let mut applied = Vec::new();
    for record in records.iter().rev() {
        before_step(record);
        match atomic_rename_no_replace(Path::new(&record.renamed), Path::new(&record.original)) {
            Ok(()) => applied.push(record.clone()),
            Err(error) => {
                let reason = match error {
                    AtomicRenameError::DestinationExists => {
                        "the original name is occupied. Nothing was overwritten".to_string()
                    }
                    other => other.to_string(),
                };
                let error = format!(
                    "Failed to undo '{}' to '{}' because {reason}. {} of {} renames were undone. The rest were left unchanged.",
                    record.renamed,
                    record.original,
                    applied.len(),
                    records.len(),
                );
                return UndoRenameOutcome {
                    applied,
                    error: Some(error),
                };
            }
        }
    }
    UndoRenameOutcome {
        applied,
        error: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;

    fn tmp_dir(label: &str) -> PathBuf {
        let mut d = std::env::temp_dir();
        d.push(format!(
            "cove_rename_test_{}_{}",
            label,
            uuid::Uuid::new_v4()
        ));
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn touch(p: &PathBuf, contents: &str) {
        fs::write(p, contents).unwrap();
    }

    fn apply_undo_fixture(dir: &Path, names: &[(&str, &str)]) -> Vec<RenameRecord> {
        let previews: Vec<_> = names
            .iter()
            .map(|&(from, to)| RenamePreviewItem {
                original_path: dir.join(from).to_string_lossy().into_owned(),
                original_name: from.into(),
                new_name: to.into(),
                new_path: dir.join(to).to_string_lossy().into_owned(),
                status: "ok".into(),
                message: None,
            })
            .collect();
        apply_rename(&previews).unwrap()
    }

    fn assert_undo_refused(
        outcome: &UndoRenameOutcome,
        blocked: &RenameRecord,
        undone: usize,
        total: usize,
    ) {
        assert_eq!(outcome.applied.len(), undone);
        let error = outcome.error.as_deref().expect("undo should be refused");
        assert!(
            error.starts_with(&format!(
                "Failed to undo '{}' to '{}'",
                blocked.renamed, blocked.original
            )),
            "{error}"
        );
        assert!(error.contains("the original name is occupied"), "{error}");
        assert!(error.contains("Nothing was overwritten"), "{error}");
        assert!(
            error.contains(&format!("{undone} of {total} renames were undone")),
            "{error}"
        );
        assert!(error.contains("The rest were left unchanged"), "{error}");
    }

    fn assert_undo_files(dir: &Path, expected: &[(&str, &str)]) {
        assert_eq!(fs::read_dir(dir).unwrap().count(), expected.len());
        for &(name, contents) in expected {
            assert_eq!(
                fs::read_to_string(dir.join(name)).unwrap(),
                contents,
                "{name}"
            );
        }
    }

    #[test]
    fn undo_refuses_recreated_original() {
        let dir = tmp_dir("undo_recreated");
        touch(&dir.join("original.txt"), "original contents");
        let records = apply_undo_fixture(&dir, &[("original.txt", "renamed.txt")]);
        touch(&dir.join("original.txt"), "new contents");

        let outcome = undo_rename_outcome_with(&records, |_| {});

        assert_undo_refused(&outcome, &records[0], 0, 1);
        assert_undo_files(
            &dir,
            &[
                ("original.txt", "new contents"),
                ("renamed.txt", "original contents"),
            ],
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn undo_refuses_overlapping_batches() {
        let swap = [("a.txt", "b.txt"), ("b.txt", "a.txt")];
        let cycle = [("a.txt", "b.txt"), ("b.txt", "c.txt"), ("c.txt", "a.txt")];
        let shift = [("1.txt", "2.txt"), ("2.txt", "3.txt")];
        for (label, names) in [
            ("swap", &swap[..]),
            ("cycle", &cycle[..]),
            ("shift", &shift[..]),
        ] {
            let dir = tmp_dir(label);
            for &(name, _) in names {
                touch(&dir.join(name), name);
            }
            let records = apply_undo_fixture(&dir, names);

            let outcome = undo_rename_outcome_with(&records, |_| {});

            assert_undo_refused(&outcome, records.last().unwrap(), 0, names.len());
            let expected: Vec<_> = names.iter().map(|&(from, to)| (to, from)).collect();
            assert_undo_files(&dir, &expected);
            let _ = fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn undo_refuses_prefix_overlap() {
        let dir = tmp_dir("undo_prefix_overlap");
        let paths = ["a.txt", "x_a.txt"].map(|name| {
            let path = dir.join(name);
            touch(&path, name);
            path.to_string_lossy().into_owned()
        });
        let previews = preview_rename(&paths, &[RenameRule::Prefix { text: "x_".into() }]);
        let records = apply_rename(&previews).unwrap();

        let outcome = undo_rename_outcome_with(&records, |_| {});

        assert_undo_refused(&outcome, &records[1], 0, 2);
        assert_undo_files(&dir, &[("x_a.txt", "a.txt"), ("x_x_a.txt", "x_a.txt")]);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn undo_restores_prefix_overlap_in_reverse_selection_order() {
        let dir = tmp_dir("undo_prefix_overlap_reverse");
        let paths = ["x_a.txt", "a.txt"].map(|name| {
            let path = dir.join(name);
            touch(&path, name);
            path.to_string_lossy().into_owned()
        });
        let previews = preview_rename(&paths, &[RenameRule::Prefix { text: "x_".into() }]);
        let records = apply_rename(&previews).unwrap();

        let outcome = undo_rename_outcome_with(&records, |_| {});

        assert!(outcome.error.is_none(), "{:?}", outcome.error);
        assert_eq!(outcome.applied.len(), 2);
        assert_undo_files(&dir, &[("a.txt", "a.txt"), ("x_a.txt", "x_a.txt")]);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn undo_restores_unique_batch_with_directory() {
        let dir = tmp_dir("undo_unique");
        let folder = dir.join("folder");
        fs::create_dir(&folder).unwrap();
        touch(&folder.join("child.txt"), "child contents");
        touch(&dir.join("a.txt"), "A");
        touch(&dir.join("b.txt"), "B");
        let records = apply_undo_fixture(
            &dir,
            &[
                ("a.txt", "x_a.txt"),
                ("b.txt", "x_b.txt"),
                ("folder", "x_folder"),
            ],
        );

        let outcome = undo_rename_outcome_with(&records, |_| {});

        assert!(outcome.error.is_none(), "{:?}", outcome.error);
        assert_eq!(outcome.applied.len(), 3);
        for (applied, expected) in outcome.applied.iter().zip(records.iter().rev()) {
            assert_eq!(applied.original, expected.original);
            assert_eq!(applied.renamed, expected.renamed);
        }
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 3);
        assert_eq!(fs::read_to_string(dir.join("a.txt")).unwrap(), "A");
        assert_eq!(fs::read_to_string(dir.join("b.txt")).unwrap(), "B");
        assert_undo_files(&folder, &[("child.txt", "child contents")]);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn undo_stops_after_restoring_only_the_unrelated_rename() {
        let dir = tmp_dir("undo_mixed");
        touch(&dir.join("a.txt"), "A");
        touch(&dir.join("b.txt"), "B");
        touch(&dir.join("plain.txt"), "plain contents");
        let records = apply_undo_fixture(
            &dir,
            &[
                ("a.txt", "b.txt"),
                ("b.txt", "a.txt"),
                ("plain.txt", "renamed.txt"),
            ],
        );
        let mut attempted = Vec::new();

        let outcome = undo_rename_outcome_with(&records, |record| {
            attempted.push(record.renamed.clone());
        });

        assert_undo_refused(&outcome, &records[1], 1, 3);
        assert_eq!(
            attempted,
            [records[2].renamed.clone(), records[1].renamed.clone()]
        );
        assert_eq!(outcome.applied[0].original, records[2].original);
        assert_eq!(outcome.applied[0].renamed, records[2].renamed);
        assert_undo_files(
            &dir,
            &[
                ("a.txt", "B"),
                ("b.txt", "A"),
                ("plain.txt", "plain contents"),
            ],
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn undo_refuses_dangling_symlink_at_original_path() {
        let dir = tmp_dir("undo_symlink");
        touch(&dir.join("original"), "original contents");
        let records = apply_undo_fixture(&dir, &[("original", "renamed")]);
        let original = dir.join("original");
        std::os::unix::fs::symlink("missing-target", &original).unwrap();

        let outcome = undo_rename_outcome_with(&records, |_| {});

        assert_undo_refused(&outcome, &records[0], 0, 1);
        assert_eq!(
            fs::read_link(&original).unwrap(),
            Path::new("missing-target")
        );
        assert!(!original.exists());
        assert_eq!(
            fs::read_to_string(dir.join("renamed")).unwrap(),
            "original contents"
        );
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 2);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn undo_refuses_directory_at_original_path() {
        let dir = tmp_dir("undo_directory");
        let original = dir.join("original");
        fs::create_dir(&original).unwrap();
        touch(&original.join("child.txt"), "child contents");
        let records = apply_undo_fixture(&dir, &[("original", "renamed")]);
        fs::create_dir(&original).unwrap();

        let outcome = undo_rename_outcome_with(&records, |_| {});

        assert_undo_refused(&outcome, &records[0], 0, 1);
        assert_undo_files(&original, &[]);
        assert_undo_files(&dir.join("renamed"), &[("child.txt", "child contents")]);
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 2);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn undo_reports_io_reason_for_missing_renamed_path() {
        let dir = tmp_dir("undo_io_failure");
        let missing = dir.join("missing.txt");
        let original = dir.join("original.txt");
        let records = [RenameRecord {
            original: original.to_string_lossy().into_owned(),
            renamed: missing.to_string_lossy().into_owned(),
        }];
        let Err(AtomicRenameError::Io(reason)) = atomic_rename_no_replace(&missing, &original)
        else {
            panic!("expected a missing source to yield an I/O error");
        };

        let outcome = undo_rename_outcome_with(&records, |_| {});

        assert!(outcome.applied.is_empty());
        let error = outcome.error.unwrap();
        assert!(error.starts_with("Failed to undo"), "{error}");
        assert!(error.contains(&reason.to_string()), "{error}");
        assert!(!error.contains("the original name is occupied"), "{error}");
        assert!(!error.contains("Nothing was overwritten"), "{error}");
        assert!(error.contains("0 of 1 renames were undone"), "{error}");
        assert_undo_files(&dir, &[]);
        let _ = fs::remove_dir_all(&dir);
    }

    struct PublicationFixture(PathBuf);

    impl PublicationFixture {
        fn new() -> Self {
            let dir = tmp_dir("publication");
            fs::write(dir.join("src"), b"S").unwrap();
            Self(dir)
        }

        fn previews(&self) -> Vec<RenamePreviewItem> {
            preview_rename(
                &[self.0.join("src").to_string_lossy().into_owned()],
                &[RenameRule::Replace {
                    from: "src".into(),
                    to: "dst".into(),
                    case_sensitive: true,
                    stem_only: false,
                }],
            )
        }

        fn assert_clean(&self, expected: usize) {
            assert_eq!(fs::read_dir(&self.0).unwrap().count(), expected);
        }
    }

    impl Drop for PublicationFixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[cfg(unix)]
    #[test]
    fn tk03a_a1_bulk_preserves_late_dangling_destination() {
        let f = PublicationFixture::new();
        let previews = f.previews();
        assert_eq!(previews[0].status, "ok");
        let dst = f.0.join("dst");
        std::os::unix::fs::symlink("missing-target", &dst).unwrap();
        let result = apply_rename(&previews);
        eprintln!("A1 initial source=S; initial destination link=missing-target; result={:?}; source={:?}; destination bytes={:?}; destination link={:?}", result.as_ref().map(|r| r.len()), fs::read(f.0.join("src")), fs::read(&dst), fs::read_link(&dst));
        assert!(result.is_err());
        assert_eq!(fs::read(f.0.join("src")).unwrap(), b"S");
        assert_eq!(fs::read_link(&dst).unwrap(), Path::new("missing-target"));
        f.assert_clean(2);
    }

    #[test]
    fn tk03a_a2_bulk_preserves_late_file_destination() {
        let f = PublicationFixture::new();
        let previews = f.previews();
        let result = apply_rename_inner(
            &previews,
            fileops::probe_no_replace,
            atomic_rename_no_replace,
            |dst| fs::write(dst, b"D").unwrap(),
        );
        eprintln!(
            "A2 initial source=S; hook destination=D; result={:?}; source={:?}; destination={:?}",
            result.as_ref().map(|r| r.len()),
            fs::read(f.0.join("src")),
            fs::read(f.0.join("dst"))
        );
        assert!(result.is_err());
        assert_eq!(fs::read(f.0.join("src")).unwrap(), b"S");
        assert_eq!(fs::read(f.0.join("dst")).unwrap(), b"D");
        f.assert_clean(2);
    }

    #[cfg(unix)]
    #[test]
    fn tk03a_dangling_preview_is_conflict() {
        let f = PublicationFixture::new();
        let dst = f.0.join("dst");
        std::os::unix::fs::symlink("missing-target", &dst).unwrap();
        let previews = f.previews();
        eprintln!(
            "dangling-preview source={:?}; destination link={:?}; status={}; message={:?}",
            fs::read(f.0.join("src")),
            fs::read_link(&dst),
            previews[0].status,
            previews[0].message
        );
        assert_eq!(previews[0].status, "conflict");
        assert_eq!(
            previews[0].message.as_deref(),
            Some("Would overwrite existing file")
        );
        assert_eq!(fs::read_link(&dst).unwrap(), Path::new("missing-target"));
        assert_eq!(fs::read(f.0.join("src")).unwrap(), b"S");
        f.assert_clean(2);
    }

    #[cfg(unix)]
    #[test]
    fn tk03a_preview_metadata_error_is_conflict() {
        let f = PublicationFixture::new();
        let blocker = f.0.join("not_a_directory");
        fs::write(&blocker, b"KEEP").unwrap();
        let mut previews = f.previews();
        previews[0].new_path = blocker.join("child").to_string_lossy().into_owned();
        let error = fs::symlink_metadata(&previews[0].new_path).unwrap_err();
        assert_eq!(error.raw_os_error(), Some(libc::ENOTDIR));
        let originals = [previews[0].original_path.clone()];
        detect_conflicts(&mut previews, &originals);
        assert_eq!(previews[0].status, "conflict");
        assert_eq!(
            previews[0].message,
            Some(format!("Cannot check destination: {}", error))
        );
        assert_eq!(fs::read(&blocker).unwrap(), b"KEEP");
        assert_eq!(fs::read(f.0.join("src")).unwrap(), b"S");
        f.assert_clean(2);
    }

    #[test]
    fn tk03a_bulk_probe_refuses_before_staging_all_parents() {
        let a = PublicationFixture::new();
        let b = PublicationFixture::new();
        fs::write(b.0.join("src"), b"B").unwrap();
        let mut previews = a.previews();
        previews.extend(b.previews());
        let mut probes = 0;
        let mut publications = 0;
        let result = apply_rename_inner(
            &previews,
            |dir| {
                probes += 1;
                // All parents must be reserved and all originals intact,
                // including after the first successful capability probe.
                assert_eq!(fs::read(a.0.join("src")).unwrap(), b"S");
                assert_eq!(fs::read(b.0.join("src")).unwrap(), b"B");
                a.assert_clean(2);
                b.assert_clean(2);
                assert_eq!(fs::read_dir(dir).unwrap().count(), 0);
                if probes == 1 {
                    fileops::probe_no_replace(dir)
                } else {
                    Err(AtomicRenameError::Unsupported)
                }
            },
            |src, dst| {
                publications += 1;
                atomic_rename_no_replace(src, dst)
            },
            |_| {},
        );
        assert!(result.unwrap_err().contains("capability probe"));
        assert_eq!(probes, 2);
        assert_eq!(publications, 0);
        assert_eq!(fs::read(a.0.join("src")).unwrap(), b"S");
        assert_eq!(fs::read(b.0.join("src")).unwrap(), b"B");
        assert!(!fileops::entry_occupied(&a.0.join("dst")).unwrap());
        assert!(!fileops::entry_occupied(&b.0.join("dst")).unwrap());
        a.assert_clean(1);
        b.assert_clean(1);
    }

    fn assert_bulk_publication_refusal(cross_device: bool) {
        let a = PublicationFixture::new();
        let b = PublicationFixture::new();
        fs::write(b.0.join("src"), b"B").unwrap();
        let mut previews = a.previews();
        previews.extend(b.previews());
        let mut publications = 0;
        let result = apply_rename_inner(
            &previews,
            fileops::probe_no_replace,
            |src, dst| {
                publications += 1;
                assert_eq!(
                    fs::read(src).unwrap(),
                    if publications == 1 { b"S" } else { b"B" }
                );
                if publications == 1 {
                    atomic_rename_no_replace(src, dst)
                } else if cross_device {
                    Err(AtomicRenameError::CrossDevice)
                } else {
                    Err(AtomicRenameError::Unsupported)
                }
            },
            |_| {
                assert!(!fileops::entry_occupied(&a.0.join("src")).unwrap());
                assert!(!fileops::entry_occupied(&b.0.join("src")).unwrap());
            },
        );
        let error = result.unwrap_err();
        assert!(error.contains(if cross_device {
            "cannot cross filesystems"
        } else {
            "unavailable or was rejected"
        }));
        assert_eq!(publications, 2);
        assert_eq!(fs::read(a.0.join("src")).unwrap(), b"S");
        assert_eq!(fs::read(b.0.join("src")).unwrap(), b"B");
        assert!(!fileops::entry_occupied(&a.0.join("dst")).unwrap());
        assert!(!fileops::entry_occupied(&b.0.join("dst")).unwrap());
        a.assert_clean(1);
        b.assert_clean(1);
    }

    #[test]
    fn tk03a_bulk_unsupported_publication_has_no_fallback() {
        assert_bulk_publication_refusal(false);
    }

    #[test]
    fn tk03a_bulk_cross_device_publication_has_no_fallback() {
        assert_bulk_publication_refusal(true);
    }

    #[test]
    fn validate_filename_rejects_windows_invalid() {
        assert!(validate_filename("").is_some());
        assert!(validate_filename("foo/bar").is_some());
        assert!(validate_filename("foo\\bar").is_some());
        assert!(validate_filename("foo\0bar").is_some());
        assert!(validate_filename("foo\x07bar").is_some()); // bell
        assert!(validate_filename("foo\x7fbar").is_some()); // DEL
        for c in ['<', '>', ':', '"', '|', '?', '*'] {
            assert!(
                validate_filename(&format!("name{c}txt")).is_some(),
                "expected reject for {c}"
            );
        }
        assert!(validate_filename("trailing ").is_some());
        assert!(validate_filename("trailing.").is_some());
        for r in ["CON", "con", "PRN", "Aux", "NUL", "COM1", "lpt9"] {
            assert!(
                validate_filename(r).is_some(),
                "expected reject for reserved {r}"
            );
        }
        assert!(validate_filename("CON.txt").is_some());
        // Sane names accepted.
        assert!(validate_filename("ok.txt").is_none());
        assert!(validate_filename("space inside.txt").is_none());
        assert!(validate_filename("dot.in.middle.txt").is_none());
    }

    #[test]
    fn preview_marks_invalid_windows_names() {
        let dir = tmp_dir("invalid_names");
        let src = dir.join("src.txt");
        touch(&src, "x");
        let previews = preview_rename(
            &[src.to_string_lossy().to_string()],
            &[RenameRule::Replace {
                from: "src".to_string(),
                to: "CON".to_string(),
                case_sensitive: true,
                stem_only: true,
            }],
        );
        assert_eq!(previews[0].status, "error");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn preview_flags_duplicate_targets() {
        let dir = tmp_dir("dup_targets");
        let a = dir.join("a.txt");
        let b = dir.join("b.txt");
        touch(&a, "1");
        touch(&b, "2");
        let paths = vec![
            a.to_string_lossy().to_string(),
            b.to_string_lossy().to_string(),
        ];
        // Replace stem with constant — both end up the same.
        let previews = preview_rename(
            &paths,
            &[RenameRule::RegexReplace {
                pattern: "^.*$".to_string(),
                replacement: "same".to_string(),
                stem_only: true,
            }],
        );
        assert!(previews.iter().all(|p| p.status == "conflict"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn apply_rename_handles_swap_safely() {
        let dir = tmp_dir("swap");
        let a = dir.join("a.txt");
        let b = dir.join("b.txt");
        touch(&a, "A");
        touch(&b, "B");
        let previews = vec![
            RenamePreviewItem {
                original_path: a.to_string_lossy().to_string(),
                original_name: "a.txt".to_string(),
                new_name: "b.txt".to_string(),
                new_path: b.to_string_lossy().to_string(),
                status: "ok".to_string(),
                message: None,
            },
            RenamePreviewItem {
                original_path: b.to_string_lossy().to_string(),
                original_name: "b.txt".to_string(),
                new_name: "a.txt".to_string(),
                new_path: a.to_string_lossy().to_string(),
                status: "ok".to_string(),
                message: None,
            },
        ];
        let records = apply_rename(&previews).expect("swap should succeed");
        assert_eq!(records.len(), 2);
        // Contents should be swapped: a.txt now holds B, b.txt now holds A.
        assert_eq!(fs::read_to_string(&a).unwrap(), "B");
        assert_eq!(fs::read_to_string(&b).unwrap(), "A");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn apply_rename_handles_three_cycle() {
        let dir = tmp_dir("cycle");
        let a = dir.join("a.txt");
        let b = dir.join("b.txt");
        let c = dir.join("c.txt");
        touch(&a, "A");
        touch(&b, "B");
        touch(&c, "C");
        // A -> B, B -> C, C -> A
        let previews = vec![
            RenamePreviewItem {
                original_path: a.to_string_lossy().to_string(),
                original_name: "a.txt".to_string(),
                new_name: "b.txt".to_string(),
                new_path: b.to_string_lossy().to_string(),
                status: "ok".to_string(),
                message: None,
            },
            RenamePreviewItem {
                original_path: b.to_string_lossy().to_string(),
                original_name: "b.txt".to_string(),
                new_name: "c.txt".to_string(),
                new_path: c.to_string_lossy().to_string(),
                status: "ok".to_string(),
                message: None,
            },
            RenamePreviewItem {
                original_path: c.to_string_lossy().to_string(),
                original_name: "c.txt".to_string(),
                new_name: "a.txt".to_string(),
                new_path: a.to_string_lossy().to_string(),
                status: "ok".to_string(),
                message: None,
            },
        ];
        let records = apply_rename(&previews).expect("cycle should succeed");
        assert_eq!(records.len(), 3);
        assert_eq!(fs::read_to_string(&a).unwrap(), "C");
        assert_eq!(fs::read_to_string(&b).unwrap(), "A");
        assert_eq!(fs::read_to_string(&c).unwrap(), "B");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn apply_rename_refuses_external_overwrite() {
        let dir = tmp_dir("ext_collision");
        let src = dir.join("src.txt");
        let dst = dir.join("dst.txt");
        touch(&src, "S");
        touch(&dst, "D");
        // The preview should flag this as a conflict.
        let previews = preview_rename(
            &[src.to_string_lossy().to_string()],
            &[RenameRule::Replace {
                from: "src".to_string(),
                to: "dst".to_string(),
                case_sensitive: true,
                stem_only: true,
            }],
        );
        assert_eq!(previews[0].status, "conflict");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn cycle_rollback_preserves_all_contents() {
        // A → B, B → C, C → D where D pre-exists. Stage 1 parks all three at
        // unique temps; stage 2 finalizes A→B and B→C, then trips the
        // existence check on D and triggers rollback. The pre-fix code
        // unwound finalized renames in reverse with direct std::fs::rename,
        // overwriting B's content during the C→B step. Cycle-safe rollback
        // must restore A=A, B=B, C=C with no data loss.
        let dir = tmp_dir("cycle_rollback");
        let a = dir.join("a.txt");
        let b = dir.join("b.txt");
        let c = dir.join("c.txt");
        let d = dir.join("d.txt");
        touch(&a, "A");
        touch(&b, "B");
        touch(&c, "C");
        touch(&d, "D"); // blocker — final step will refuse to overwrite

        let previews = vec![
            RenamePreviewItem {
                original_path: a.to_string_lossy().to_string(),
                original_name: "a.txt".to_string(),
                new_name: "b.txt".to_string(),
                new_path: b.to_string_lossy().to_string(),
                status: "ok".to_string(),
                message: None,
            },
            RenamePreviewItem {
                original_path: b.to_string_lossy().to_string(),
                original_name: "b.txt".to_string(),
                new_name: "c.txt".to_string(),
                new_path: c.to_string_lossy().to_string(),
                status: "ok".to_string(),
                message: None,
            },
            RenamePreviewItem {
                original_path: c.to_string_lossy().to_string(),
                original_name: "c.txt".to_string(),
                new_name: "d.txt".to_string(),
                new_path: d.to_string_lossy().to_string(),
                status: "ok".to_string(),
                message: None,
            },
        ];

        let result = apply_rename(&previews);
        assert!(result.is_err(), "apply must fail on blocker");

        // Originals fully restored, blocker untouched, no stray temps left.
        assert_eq!(fs::read_to_string(&a).unwrap(), "A");
        assert_eq!(fs::read_to_string(&b).unwrap(), "B");
        assert_eq!(fs::read_to_string(&c).unwrap(), "C");
        assert_eq!(fs::read_to_string(&d).unwrap(), "D");
        let leftover: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with(".__cove_rename_")
            })
            .collect();
        assert!(leftover.is_empty(), "no temp artifacts should remain");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn reserved_temp_dir_collision_retries_safely() {
        // Pre-create a directory matching the first generated token so
        // `fs::create_dir` returns AlreadyExists; verify the loop retries
        // with the next token and reserves a fresh, free directory.
        let dir = tmp_dir("reserved_collision");
        let first = "fixed-token-aaaa";
        let second = "fixed-token-bbbb";
        let blocker = dir.join(format!(".__cove_rename_{}", first));
        fs::create_dir(&blocker).unwrap();

        let mut tokens = vec![second.to_string(), first.to_string()];
        let r =
            ReservedTempDir::create_in_with(&dir, || tokens.pop().unwrap()).unwrap();

        assert_ne!(r.path, blocker, "must not return the colliding path");
        assert!(r.path.is_dir(), "reserved dir must exist");
        assert!(
            r.path.to_string_lossy().contains(second),
            "should have advanced past the collision to the next token"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn reserved_temp_dir_is_unique_per_creation() {
        // Real-UUID path: two reservations in the same parent must produce
        // distinct, non-overlapping directories.
        let dir = tmp_dir("reserved_unique");
        let r1 = ReservedTempDir::create_in(&dir).unwrap();
        let r2 = ReservedTempDir::create_in(&dir).unwrap();
        assert_ne!(r1.path, r2.path);
        assert!(r1.path.is_dir());
        assert!(r2.path.is_dir());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn successful_apply_cleans_up_temp_dirs() {
        // After a successful batch, no `.__cove_rename_*` directory should
        // remain in the source parent.
        let dir = tmp_dir("apply_cleanup");
        let a = dir.join("a.txt");
        touch(&a, "A");
        let previews = vec![RenamePreviewItem {
            original_path: a.to_string_lossy().to_string(),
            original_name: "a.txt".to_string(),
            new_name: "renamed.txt".to_string(),
            new_path: dir.join("renamed.txt").to_string_lossy().to_string(),
            status: "ok".to_string(),
            message: None,
        }];
        apply_rename(&previews).expect("rename should succeed");
        let leftover: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with(".__cove_rename_")
            })
            .collect();
        assert!(
            leftover.is_empty(),
            "reserved temp dirs must be removed after a clean apply"
        );
        let _ = fs::remove_dir_all(&dir);
    }


    #[test]
    fn rollback_restores_finalized_directory_when_original_is_free() {
        // Directories arriving from Search/Disk Usage flow must round-trip
        // through rollback the same way regular files do. Before this fix
        // the hard_link-based restore failed for directories and left the
        // original path missing.
        let dir = tmp_dir("rollback_dir_finalized");
        let mut registry = TempRegistry::new();

        let original = dir.join("orig_dir");
        let renamed = dir.join("renamed_dir");
        fs::create_dir(&renamed).unwrap();
        fs::write(renamed.join("payload.txt"), "DIR_PAYLOAD").unwrap();

        let records = vec![RenameRecord {
            original: original.to_string_lossy().to_string(),
            renamed: renamed.to_string_lossy().to_string(),
        }];

        let errors = rollback_full(&mut registry, &records, &[], 0);

        if errors.is_empty() {
            assert!(
                original.is_dir(),
                "original directory must be restored when free"
            );
            assert_eq!(
                fs::read_to_string(original.join("payload.txt")).unwrap(),
                "DIR_PAYLOAD",
                "directory payload must survive the rollback round-trip"
            );
            assert!(!renamed.exists(), "renamed path must be vacated");
            let leftovers = registry.cleanup_empty();
            assert!(
                leftovers.is_empty(),
                "reserved dir must be cleaned up after a successful directory restore"
            );
        } else {
            // Platforms without a directory-capable no-replace primitive
            // must fail safely: original stays missing, payload is parked
            // in the reserved temp dir, and the report names the temp
            // path so the user can recover by hand.
            assert!(!original.exists(), "original must remain untouched on unsupported platforms");
            assert_eq!(errors.len(), 1, "exactly one safe-fail report expected");
            assert!(
                errors[0].contains("FINALIZED") && errors[0].contains("preserved at"),
                "expected recovery report, got: {}",
                errors[0]
            );
            let leftovers = registry.cleanup_empty();
            assert_eq!(
                leftovers.len(),
                1,
                "reserved dir with unrestored content must be preserved"
            );
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rollback_does_not_overwrite_recreated_finalized_original() {
        // Simulate the finalized-then-recreated case: A was renamed to B
        // and the rename finalized; before rollback runs, another process
        // recreates A. Rollback must leave the recreated A alone and
        // preserve A's original content in the reserved temp dir.
        let dir = tmp_dir("rollback_recreated_finalized");
        let mut registry = TempRegistry::new();

        let a = dir.join("a.txt");
        let b = dir.join("b.txt");
        touch(&b, "A_CONTENT_NOW_AT_B");
        touch(&a, "RECREATED_BY_OTHER_PROCESS");

        let records = vec![RenameRecord {
            original: a.to_string_lossy().to_string(),
            renamed: b.to_string_lossy().to_string(),
        }];

        let errors = rollback_full(&mut registry, &records, &[], 0);

        // Recreated A must be untouched.
        assert_eq!(fs::read_to_string(&a).unwrap(), "RECREATED_BY_OTHER_PROCESS");
        // B is now empty (its content was parked in temp).
        assert!(!b.exists());
        // Exactly one error reporting the skipped FINALIZED restore.
        assert_eq!(errors.len(), 1);
        assert!(
            errors[0].contains("FINALIZED") && errors[0].contains("occupied"),
            "expected occupied-original report, got: {}",
            errors[0]
        );

        // Cleanup leaves the reserved dir in place because it still holds
        // the unrestored content.
        let leftovers = registry.cleanup_empty();
        assert_eq!(
            leftovers.len(),
            1,
            "reserved dir with unrestored content must be reported"
        );
        let recovered: Vec<String> = fs::read_dir(&leftovers[0])
            .unwrap()
            .filter_map(|e| e.ok())
            .filter_map(|e| fs::read_to_string(e.path()).ok())
            .collect();
        assert!(
            recovered.iter().any(|c| c == "A_CONTENT_NOW_AT_B"),
            "original content must be preserved in the reserved temp dir"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rollback_does_not_overwrite_recreated_staged_original() {
        // Simulate the staged-but-not-finalized case: source was moved
        // into a forward staging temp, another process recreated the
        // original, rollback must not overwrite it.
        let dir = tmp_dir("rollback_recreated_staged");
        let mut registry = TempRegistry::new();

        // Reserve the dir up front so we can plant a controlled temp file.
        let reserved_path = registry.reserve_for(&dir).unwrap().path.clone();
        let temp_file = reserved_path.join("s_a.txt");
        touch(&temp_file, "ORIGINAL_A_CONTENT");

        let a = dir.join("a.txt");
        touch(&a, "RECREATED_A");

        let staged = vec![StagedRename {
            original: a.to_string_lossy().to_string(),
            temp: temp_file.to_string_lossy().to_string(),
            final_path: dir.join("b.txt").to_string_lossy().to_string(),
            original_name: "a.txt".to_string(),
        }];

        let errors = rollback_full(&mut registry, &[], &staged, 0);

        assert_eq!(fs::read_to_string(&a).unwrap(), "RECREATED_A");
        assert!(temp_file.exists(), "staged temp must remain for recovery");
        assert_eq!(fs::read_to_string(&temp_file).unwrap(), "ORIGINAL_A_CONTENT");
        assert_eq!(errors.len(), 1);
        assert!(
            errors[0].contains("STAGED"),
            "expected STAGED report, got: {}",
            errors[0]
        );

        let leftovers = registry.cleanup_empty();
        assert_eq!(leftovers.len(), 1);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rollback_restores_safe_items_when_some_originals_occupied() {
        // Two finalized records: one original is recreated, the other isn't.
        // Rollback must restore the safe one and report only the occupied one.
        let dir = tmp_dir("rollback_partial");
        let mut registry = TempRegistry::new();

        let a_orig = dir.join("a.txt");
        let a_renamed = dir.join("a_renamed.txt");
        let b_orig = dir.join("b.txt");
        let b_renamed = dir.join("b_renamed.txt");

        touch(&a_renamed, "A_CONTENT");
        touch(&b_renamed, "B_CONTENT");
        touch(&a_orig, "RECREATED_A"); // occupied — must NOT be overwritten

        let records = vec![
            RenameRecord {
                original: a_orig.to_string_lossy().to_string(),
                renamed: a_renamed.to_string_lossy().to_string(),
            },
            RenameRecord {
                original: b_orig.to_string_lossy().to_string(),
                renamed: b_renamed.to_string_lossy().to_string(),
            },
        ];

        let errors = rollback_full(&mut registry, &records, &[], 0);

        assert_eq!(fs::read_to_string(&a_orig).unwrap(), "RECREATED_A");
        assert_eq!(
            fs::read_to_string(&b_orig).unwrap(),
            "B_CONTENT",
            "B's original was free, so its content should have been restored"
        );
        assert!(!a_renamed.exists());
        assert!(!b_renamed.exists());

        assert_eq!(
            errors.len(),
            1,
            "only A should be reported (B succeeded), got: {:?}",
            errors
        );

        let leftovers = registry.cleanup_empty();
        assert_eq!(leftovers.len(), 1, "reserved dir holds A's content");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn failed_rollback_preserves_temp_dir_for_recovery() {
        // When rollback cannot restore some files because their originals
        // are occupied, the reserved temp dir must NOT be removed — the
        // files inside are the only remaining copy.
        let dir = tmp_dir("rollback_preserve_dir");
        let mut registry = TempRegistry::new();

        let a_orig = dir.join("a.txt");
        let a_renamed = dir.join("a_renamed.txt");
        touch(&a_renamed, "A_CONTENT");
        touch(&a_orig, "RECREATED");

        let records = vec![RenameRecord {
            original: a_orig.to_string_lossy().to_string(),
            renamed: a_renamed.to_string_lossy().to_string(),
        }];

        let _ = rollback_full(&mut registry, &records, &[], 0);
        let leftovers = registry.cleanup_empty();
        assert_eq!(leftovers.len(), 1);

        // Calling cleanup again must not remove the still-non-empty dir.
        assert!(
            leftovers[0].is_dir(),
            "non-empty reserved dir must remain on disk"
        );
        let entries: Vec<_> = fs::read_dir(&leftovers[0])
            .unwrap()
            .filter_map(|e| e.ok())
            .collect();
        assert_eq!(entries.len(), 1, "the unrestored file is still in the dir");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn temp_paths_live_inside_reserved_directory() {
        // The forward staging temp returned by the registry must live
        // inside the reserved directory, not as a sibling of the source.
        let dir = tmp_dir("temp_inside_reserved");
        let mut registry = TempRegistry::new();
        let host = dir.join("file.txt").to_string_lossy().to_string();
        let temp = registry.child_path(&host, "s_file.txt").unwrap();
        let temp_parent = temp.parent().unwrap();
        assert_ne!(temp_parent, dir.as_path(), "must not be a sibling of source");
        assert_eq!(
            temp_parent.parent().unwrap(),
            dir.as_path(),
            "reserved dir must live inside the source's parent"
        );
        assert!(
            temp_parent
                .file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with(".__cove_rename_"),
            "reserved dir must use the cove rename prefix"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn remove_ends_trims_both_sides() {
        let rule = RenameRule::RemoveEnds { first: 6, last: 6 };
        assert_eq!(apply_rule("prefix_name_suffix.txt", &rule, 0).unwrap(), "_name_.txt");
    }

    #[test]
    fn remove_ends_first_only() {
        let rule = RenameRule::RemoveEnds { first: 3, last: 0 };
        assert_eq!(apply_rule("abcHello.txt", &rule, 0).unwrap(), "Hello.txt");
    }

    #[test]
    fn remove_ends_last_only() {
        let rule = RenameRule::RemoveEnds { first: 0, last: 4 };
        assert_eq!(apply_rule("Hello_end.txt", &rule, 0).unwrap(), "Hello.txt");
    }

    #[test]
    fn remove_ends_exceeds_length_returns_original() {
        let rule = RenameRule::RemoveEnds { first: 50, last: 50 };
        assert_eq!(apply_rule("short.txt", &rule, 0).unwrap(), "short.txt");
    }

    #[test]
    fn insert_at_zero_acts_like_prefix() {
        let rule = RenameRule::InsertAt { text: "X".to_string(), position: 0 };
        assert_eq!(apply_rule("name.txt", &rule, 0).unwrap(), "Xname.txt");
    }

    #[test]
    fn insert_at_negative_one_inserts_before_ext() {
        let rule = RenameRule::InsertAt { text: "_v2".to_string(), position: -1 };
        assert_eq!(apply_rule("name.txt", &rule, 0).unwrap(), "name_v2.txt");
    }

    #[test]
    fn insert_at_negative_two_before_last_stem_char() {
        let rule = RenameRule::InsertAt { text: "X".to_string(), position: -2 };
        assert_eq!(apply_rule("abcd.txt", &rule, 0).unwrap(), "abcXd.txt");
    }

    #[test]
    fn insert_at_stem_len_inserts_before_ext() {
        let rule = RenameRule::InsertAt { text: "_v2".to_string(), position: 4 };
        assert_eq!(apply_rule("name.txt", &rule, 0).unwrap(), "name_v2.txt");
    }

    #[test]
    fn insert_at_middle() {
        let rule = RenameRule::InsertAt { text: "MID".to_string(), position: 2 };
        assert_eq!(apply_rule("abcd.txt", &rule, 0).unwrap(), "abMIDcd.txt");
    }

    #[test]
    fn insert_at_oob_clamps_to_end_of_stem() {
        let rule = RenameRule::InsertAt { text: "Z".to_string(), position: 99 };
        assert_eq!(apply_rule("abcd.txt", &rule, 0).unwrap(), "abcdZ.txt");
    }

    #[test]
    fn insert_at_empty_text_noop() {
        let rule = RenameRule::InsertAt { text: "".to_string(), position: 0 };
        assert_eq!(apply_rule("abcd.txt", &rule, 0).unwrap(), "abcd.txt");
    }

    #[test]
    fn insert_at_no_extension() {
        let rule = RenameRule::InsertAt { text: "_X".to_string(), position: -1 };
        assert_eq!(apply_rule("README", &rule, 0).unwrap(), "README_X");
    }

    #[test]
    fn case_insensitive_collision_in_batch() {
        // On Linux this is a real collision (different bytes); on macOS/Win
        // the FS folds them together. Both code paths flag it as conflict.
        let previews_two = vec![
            RenamePreviewItem {
                original_path: "/tmp/cove_test/a.txt".to_string(),
                original_name: "a.txt".to_string(),
                new_name: "FOO.txt".to_string(),
                new_path: "/tmp/cove_test/FOO.txt".to_string(),
                status: "ok".to_string(),
                message: None,
            },
            RenamePreviewItem {
                original_path: "/tmp/cove_test/b.txt".to_string(),
                original_name: "b.txt".to_string(),
                new_name: "foo.txt".to_string(),
                new_path: "/tmp/cove_test/foo.txt".to_string(),
                status: "ok".to_string(),
                message: None,
            },
        ];
        if cfg!(any(target_os = "windows", target_os = "macos")) {
            let mut p = previews_two.clone();
            detect_conflicts(&mut p, &[
                "/tmp/cove_test/a.txt".to_string(),
                "/tmp/cove_test/b.txt".to_string(),
            ]);
            assert!(p.iter().all(|x| x.status == "conflict"));
        }
    }
}
