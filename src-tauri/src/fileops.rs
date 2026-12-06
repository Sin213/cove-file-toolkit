use std::io;
use std::path::Path;

/// Refusal or failure of an atomic no-replace rename.
#[derive(Debug)]
pub(crate) enum AtomicRenameError {
    DestinationExists,
    Unsupported,
    CrossDevice,
    Io(io::Error),
}

impl std::fmt::Display for AtomicRenameError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::DestinationExists => write!(f, "destination already exists"),
            Self::Unsupported => {
                write!(f, "atomic no-replace rename is unavailable or was rejected")
            }
            Self::CrossDevice => write!(f, "atomic no-replace rename cannot cross filesystems"),
            Self::Io(e) => write!(f, "{}", e),
        }
    }
}

/// Occupancy includes dangling links and every other directory entry.
pub(crate) fn entry_occupied(path: &Path) -> io::Result<bool> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

/// Probe a file move inside an exclusively reserved Cove directory.
pub(crate) fn probe_no_replace(dir: &Path) -> Result<(), AtomicRenameError> {
    probe_no_replace_with(dir, atomic_rename_no_replace)
}

fn probe_no_replace_with(
    dir: &Path,
    op: impl FnOnce(&Path, &Path) -> Result<(), AtomicRenameError>,
) -> Result<(), AtomicRenameError> {
    let token = uuid::Uuid::new_v4();
    let src = dir.join(format!("probe-{}-src", token));
    let dst = dir.join(format!("probe-{}-dst", token));
    // create_new owns only this source. A coincidentally occupied destination
    // belongs to someone else and must never be removed on refusal.
    let file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&src)
        .map_err(AtomicRenameError::Io)?;
    drop(file);
    struct Artifacts {
        owned: Option<std::path::PathBuf>,
    }
    impl Artifacts {
        fn cleanup(&mut self) -> io::Result<()> {
            // Relinquish the name before deletion; Drop must never retry it.
            let Some(path) = self.owned.take() else {
                return Ok(());
            };
            match std::fs::remove_file(path) {
                Ok(()) => Ok(()),
                Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
                Err(e) => Err(e),
            }
        }
    }
    impl Drop for Artifacts {
        fn drop(&mut self) {
            let _ = self.cleanup();
        }
    }
    let mut artifacts = Artifacts {
        owned: Some(src.clone()),
    };
    let result = op(&src, &dst);
    if result.is_ok() {
        // Publication vacated src; any entry recreated there is not ours.
        artifacts.owned = Some(dst);
    }
    let cleanup = artifacts.cleanup();
    result?;
    cleanup.map_err(AtomicRenameError::Io)
}

/// Kernel no-replace operation for files and directories. Cross-volume moves
/// and unavailable primitives are refused; there is no ordinary-rename fallback.
#[cfg(target_os = "linux")]
pub(crate) fn atomic_rename_no_replace(src: &Path, dst: &Path) -> Result<(), AtomicRenameError> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    let src_c = CString::new(src.as_os_str().as_bytes())
        .map_err(|e| AtomicRenameError::Io(io::Error::new(io::ErrorKind::InvalidInput, e)))?;
    let dst_c = CString::new(dst.as_os_str().as_bytes())
        .map_err(|e| AtomicRenameError::Io(io::Error::new(io::ErrorKind::InvalidInput, e)))?;

    // RENAME_NOREPLACE is defined in <linux/fs.h>; libc may not expose it
    // on older targets, so define it locally.
    const RENAME_NOREPLACE: libc::c_uint = 1;

    let ret = unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            libc::AT_FDCWD,
            src_c.as_ptr(),
            libc::AT_FDCWD,
            dst_c.as_ptr(),
            RENAME_NOREPLACE,
        )
    };

    if ret == 0 {
        return Ok(());
    }

    let err = io::Error::last_os_error();
    match err.raw_os_error() {
        Some(libc::EEXIST) | Some(libc::ENOTEMPTY) => Err(AtomicRenameError::DestinationExists),
        Some(libc::EXDEV) => Err(AtomicRenameError::CrossDevice),
        // ENOTSUP and EOPNOTSUPP have the same value on Linux.
        // EINVAL can have several causes; refuse without an overwriting fallback.
        Some(libc::ENOSYS) | Some(libc::EINVAL) | Some(libc::EOPNOTSUPP) => {
            Err(AtomicRenameError::Unsupported)
        }
        _ => Err(AtomicRenameError::Io(err)),
    }
}

#[cfg(target_os = "macos")]
pub(crate) fn atomic_rename_no_replace(src: &Path, dst: &Path) -> Result<(), AtomicRenameError> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    let src_c = CString::new(src.as_os_str().as_bytes())
        .map_err(|e| AtomicRenameError::Io(io::Error::new(io::ErrorKind::InvalidInput, e)))?;
    let dst_c = CString::new(dst.as_os_str().as_bytes())
        .map_err(|e| AtomicRenameError::Io(io::Error::new(io::ErrorKind::InvalidInput, e)))?;

    // RENAME_EXCL = 0x4 — fail if dst exists. Atomic, file + directory
    // capable on APFS/HFS+.
    const RENAME_EXCL: libc::c_uint = 0x0000_0004;

    extern "C" {
        fn renamex_np(
            from: *const libc::c_char,
            to: *const libc::c_char,
            flags: libc::c_uint,
        ) -> libc::c_int;
    }

    let ret = unsafe { renamex_np(src_c.as_ptr(), dst_c.as_ptr(), RENAME_EXCL) };
    if ret == 0 {
        return Ok(());
    }

    let err = io::Error::last_os_error();
    match err.raw_os_error() {
        Some(libc::EEXIST) | Some(libc::ENOTEMPTY) => Err(AtomicRenameError::DestinationExists),
        Some(libc::EXDEV) => Err(AtomicRenameError::CrossDevice),
        Some(libc::ENOSYS) | Some(libc::ENOTSUP) | Some(libc::EOPNOTSUPP) | Some(libc::EINVAL) => {
            Err(AtomicRenameError::Unsupported)
        }
        _ => Err(AtomicRenameError::Io(err)),
    }
}

#[cfg(target_os = "windows")]
pub(crate) fn atomic_rename_no_replace(src: &Path, dst: &Path) -> Result<(), AtomicRenameError> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::{
        GetLastError, ERROR_ALREADY_EXISTS, ERROR_FILE_EXISTS, ERROR_NOT_SAME_DEVICE,
    };
    use windows_sys::Win32::Storage::FileSystem::{GetFullPathNameW, MoveFileExW};

    fn to_wide(p: &Path) -> Result<Vec<u16>, AtomicRenameError> {
        let mut v: Vec<u16> = p.as_os_str().encode_wide().collect();
        if v.contains(&0) {
            return Err(AtomicRenameError::Io(io::Error::new(
                io::ErrorKind::InvalidInput,
                "path contains a NUL character",
            )));
        }
        let verbatim: Vec<u16> = r"\\?\".encode_utf16().collect();
        let device: Vec<u16> = r"\\.\".encode_utf16().collect();
        let needs_extension =
            v.len() >= 248 && !v.starts_with(&verbatim) && !v.starts_with(&device);
        v.push(0);
        if !needs_extension {
            return Ok(v);
        }

        // GetFullPathNameW's insufficient-buffer result includes the NUL;
        // a successful fill returns the length without it. Retry if needed.
        let mut capacity =
            unsafe { GetFullPathNameW(v.as_ptr(), 0, std::ptr::null_mut(), std::ptr::null_mut()) };
        if capacity == 0 {
            return Err(AtomicRenameError::Io(io::Error::last_os_error()));
        }
        let full = loop {
            let mut buffer = vec![0u16; capacity as usize];
            let length = unsafe {
                GetFullPathNameW(
                    v.as_ptr(),
                    capacity,
                    buffer.as_mut_ptr(),
                    std::ptr::null_mut(),
                )
            };
            if length == 0 {
                return Err(AtomicRenameError::Io(io::Error::last_os_error()));
            }
            if length >= capacity {
                capacity = length;
                continue;
            }
            buffer.truncate(length as usize);
            break buffer;
        };
        let unc: Vec<u16> = r"\\".encode_utf16().collect();
        let is_drive_absolute = full.len() >= 3
            && ((b'A' as u16..=b'Z' as u16).contains(&full[0])
                || (b'a' as u16..=b'z' as u16).contains(&full[0]))
            && full[1] == b':' as u16
            && full[2] == b'\\' as u16;
        let mut extended: Vec<u16> = if full.starts_with(&unc) {
            r"\\?\UNC\"
                .encode_utf16()
                .chain(full[2..].iter().copied())
                .collect()
        } else if is_drive_absolute {
            verbatim.into_iter().chain(full).collect()
        } else {
            full
        };
        extended.push(0);
        Ok(extended)
    }

    // Validate both inputs before even the long-path Win32 size query.
    if src
        .as_os_str()
        .encode_wide()
        .chain(dst.as_os_str().encode_wide())
        .any(|unit| unit == 0)
    {
        return Err(AtomicRenameError::Io(io::Error::new(
            io::ErrorKind::InvalidInput,
            "path contains a NUL character",
        )));
    }
    let src_w = to_wide(src)?;
    let dst_w = to_wide(dst)?;

    let ok = unsafe { MoveFileExW(src_w.as_ptr(), dst_w.as_ptr(), 0) };
    if ok != 0 {
        return Ok(());
    }

    let code = unsafe { GetLastError() };
    match code {
        ERROR_ALREADY_EXISTS | ERROR_FILE_EXISTS => Err(AtomicRenameError::DestinationExists),
        ERROR_NOT_SAME_DEVICE => Err(AtomicRenameError::CrossDevice),
        _ => Err(AtomicRenameError::Io(io::Error::from_raw_os_error(
            code as i32,
        ))),
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
pub(crate) fn atomic_rename_no_replace(src: &Path, dst: &Path) -> Result<(), AtomicRenameError> {
    if [src, dst]
        .iter()
        .any(|path| path.as_os_str().as_encoded_bytes().contains(&0))
    {
        return Err(AtomicRenameError::Io(io::Error::new(
            io::ErrorKind::InvalidInput,
            "path contains a NUL character",
        )));
    }
    Err(AtomicRenameError::Unsupported)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, path::PathBuf};

    fn tmp_dir(label: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("cove_fileops_{}_{}", label, uuid::Uuid::new_v4()));
        fs::create_dir(&dir).unwrap();
        dir
    }

    fn touch(path: &PathBuf, contents: &str) {
        fs::write(path, contents).unwrap();
    }

    struct Fixture(PathBuf);

    impl Fixture {
        fn new(label: &str) -> Self {
            Self(tmp_dir(label))
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn tk03a_entry_occupied_file_directory_and_missing() {
        let f = Fixture::new("occupancy");
        fs::write(f.0.join("file"), b"S").unwrap();
        fs::create_dir(f.0.join("dir")).unwrap();
        assert!(entry_occupied(&f.0.join("file")).unwrap());
        assert!(entry_occupied(&f.0.join("dir")).unwrap());
        assert!(!entry_occupied(&f.0.join("missing")).unwrap());
        assert_eq!(fs::read(f.0.join("file")).unwrap(), b"S");
        assert_eq!(fs::read_dir(&f.0).unwrap().count(), 2);
    }

    #[cfg(unix)]
    #[test]
    fn tk03a_entry_occupied_live_and_dangling_links() {
        let f = Fixture::new("links");
        fs::write(f.0.join("file"), b"S").unwrap();
        for (name, target) in [("live", "file"), ("dangling", "missing")] {
            let path = f.0.join(name);
            std::os::unix::fs::symlink(target, &path).unwrap();
            assert!(entry_occupied(&path).unwrap());
            assert_eq!(fs::read_link(&path).unwrap(), Path::new(target));
        }
        assert_eq!(fs::read(f.0.join("file")).unwrap(), b"S");
        assert_eq!(fs::read_dir(&f.0).unwrap().count(), 3);
    }

    #[cfg(unix)]
    #[test]
    fn tk03a_entry_occupied_propagates_metadata_error() {
        let f = Fixture::new("metadata_error");
        let file = f.0.join("file");
        fs::write(&file, b"S").unwrap();
        // ENOTDIR is deterministic even for root, unlike chmod-based EACCES.
        let path = file.join("child");
        assert_eq!(
            fs::symlink_metadata(&path).unwrap_err().raw_os_error(),
            Some(libc::ENOTDIR)
        );
        let error = entry_occupied(&path).unwrap_err();
        assert_eq!(error.raw_os_error(), Some(libc::ENOTDIR));
        assert_ne!(error.kind(), io::ErrorKind::NotFound);
        assert_eq!(fs::read(&file).unwrap(), b"S");
        assert_eq!(fs::read_dir(&f.0).unwrap().count(), 1);
    }

    #[test]
    fn tk03a_probe_success_cleans_artifacts() {
        let f = Fixture::new("probe_success");
        probe_no_replace(&f.0).unwrap();
        assert_eq!(fs::read_dir(&f.0).unwrap().count(), 0);
    }

    #[test]
    fn tk03a_probe_preserves_recreated_source_after_success() {
        let f = Fixture::new("probe_recreated_source");
        let mut paths = None;
        let result = probe_no_replace_with(&f.0, |src, dst| {
            atomic_rename_no_replace(src, dst)?;
            fs::write(src, b"KEEP").unwrap();
            paths = Some((src.to_path_buf(), dst.to_path_buf()));
            Ok(())
        });
        assert!(result.is_ok(), "probe failed: {result:?}");
        let (src, dst) = paths.unwrap();
        assert_eq!(fs::read(&src).unwrap(), b"KEEP");
        assert!(!entry_occupied(&dst).unwrap());
        assert_eq!(fs::read_dir(&f.0).unwrap().count(), 1);
    }

    #[test]
    fn tk03a_atomic_rename_rejects_interior_nul_paths() {
        let f = Fixture::new("interior_nul");
        let victim = f.0.join("victim");
        fs::write(&victim, b"S").unwrap();
        for (src, dst) in [
            (f.0.join("victim\0suffix"), f.0.join("dst")),
            (victim.clone(), f.0.join("dst\0suffix")),
        ] {
            let result = atomic_rename_no_replace(&src, &dst);
            assert!(
                matches!(result, Err(AtomicRenameError::Io(e)) if e.kind() == io::ErrorKind::InvalidInput)
            );
            assert_eq!(fs::read(&victim).unwrap(), b"S");
            assert!(!entry_occupied(&f.0.join("dst")).unwrap());
            // No truncated or other dst-prefixed entry may have been created.
            assert_eq!(fs::read_dir(&f.0).unwrap().count(), 1);
        }
    }

    #[cfg(windows)]
    fn long_path_fixture() -> (Fixture, PathBuf) {
        use std::os::windows::ffi::OsStrExt;
        let fixture = Fixture::new("long_path");
        let mut dir = fixture.0.clone();
        while dir.as_os_str().encode_wide().count() <= 300 {
            dir.push("long_component_0123456789abcdef");
        }
        fs::create_dir_all(&dir).unwrap();
        (fixture, dir)
    }

    #[cfg(windows)]
    #[test]
    fn tk03a_atomic_rename_windows_long_path_success() {
        let (_fixture, dir) = long_path_fixture();
        let src = dir.join("victim");
        let dst = dir.join("dst");
        fs::write(&src, b"S").unwrap();
        atomic_rename_no_replace(&src, &dst).unwrap();
        assert_eq!(fs::read(&dst).unwrap(), b"S");
        assert!(!entry_occupied(&src).unwrap());
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
    }

    #[cfg(windows)]
    #[test]
    fn tk03a_atomic_rename_windows_long_path_preserves_destination() {
        let (_fixture, dir) = long_path_fixture();
        let src = dir.join("victim");
        let dst = dir.join("dst");
        fs::write(&src, b"S").unwrap();
        fs::write(&dst, b"D").unwrap();
        let result = atomic_rename_no_replace(&src, &dst);
        assert!(matches!(result, Err(AtomicRenameError::DestinationExists)));
        assert_eq!(fs::read(&src).unwrap(), b"S");
        assert_eq!(fs::read(&dst).unwrap(), b"D");
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 2);
    }

    #[test]
    fn tk03a_probe_unsupported_cleans_only_owned_artifacts() {
        let f = Fixture::new("probe_unsupported");
        let keep = f.0.join("unrelated");
        fs::write(&keep, b"KEEP").unwrap();
        let result = probe_no_replace_with(&f.0, |src, dst| {
            assert!(entry_occupied(src).unwrap());
            assert!(!entry_occupied(dst).unwrap());
            assert_ne!(src, dst);
            Err(AtomicRenameError::Unsupported)
        });
        assert!(matches!(result, Err(AtomicRenameError::Unsupported)));
        assert_eq!(fs::read_dir(&f.0).unwrap().count(), 1);
        assert_eq!(fs::read(&keep).unwrap(), b"KEEP");
    }

    #[test]
    fn tk03a_probe_io_cleans_artifacts() {
        let f = Fixture::new("probe_io");
        let result = probe_no_replace_with(&f.0, |_, _| {
            Err(AtomicRenameError::Io(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "injected probe denial",
            )))
        });
        assert!(
            matches!(result, Err(AtomicRenameError::Io(e)) if e.kind() == io::ErrorKind::PermissionDenied)
        );
        assert_eq!(fs::read_dir(&f.0).unwrap().count(), 0);
    }

    #[test]
    fn tk03a_probe_collision_preserves_unowned_destination() {
        let f = Fixture::new("probe_collision");
        let mut destination = None;
        let result = probe_no_replace_with(&f.0, |src, dst| {
            fs::write(dst, b"D").unwrap();
            destination = Some(dst.to_path_buf());
            atomic_rename_no_replace(src, dst)
        });
        assert!(matches!(result, Err(AtomicRenameError::DestinationExists)));
        assert_eq!(fs::read(destination.unwrap()).unwrap(), b"D");
        assert_eq!(fs::read_dir(&f.0).unwrap().count(), 1);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn tk03a_atomic_rename_classifies_real_cross_device() {
        use std::os::unix::fs::MetadataExt;
        let f = Fixture::new("cross_device_src");
        let shm = Path::new("/dev/shm");
        let shm_metadata = match fs::metadata(shm) {
            Ok(meta) => meta,
            Err(e) => {
                eprintln!("SKIP real CrossDevice: /dev/shm unavailable: {e}");
                return;
            }
        };
        let src_dev = fs::metadata(&f.0).unwrap().dev();
        if src_dev == shm_metadata.dev() {
            eprintln!("SKIP real CrossDevice: /tmp and /dev/shm have the same st_dev={src_dev}");
            return;
        }
        let dst_dir = shm.join(format!("cove_cross_device_{}", uuid::Uuid::new_v4()));
        if let Err(e) = fs::create_dir(&dst_dir) {
            eprintln!("SKIP real CrossDevice: /dev/shm not writable: {e}");
            return;
        }
        let dst_fixture = Fixture(dst_dir);
        let src = f.0.join("src");
        let dst = dst_fixture.0.join("dst");
        fs::write(&src, b"S").unwrap();
        let result = atomic_rename_no_replace(&src, &dst);
        eprintln!(
            "real CrossDevice: src st_dev={src_dev}, dst st_dev={}, result={result:?}",
            shm_metadata.dev()
        );
        assert!(matches!(result, Err(AtomicRenameError::CrossDevice)));
        assert_eq!(fs::read(&src).unwrap(), b"S");
        assert!(!entry_occupied(&dst).unwrap());
        assert_eq!(fs::read_dir(&f.0).unwrap().count(), 1);
        assert_eq!(fs::read_dir(&dst_fixture.0).unwrap().count(), 0);
    }

    #[test]
    fn atomic_rename_no_replace_refuses_occupied_destination() {
        // The atomic primitive must surface `DestinationExists` without
        // touching the destination's contents and without removing the
        // source — leaving the temp file fully recoverable.
        let dir = tmp_dir("atomic_dst_exists");
        let src = dir.join("src.txt");
        let dst = dir.join("dst.txt");
        touch(&src, "SRC");
        touch(&dst, "DST_PRESERVED");

        let err = atomic_rename_no_replace(&src, &dst)
            .expect_err("must refuse to overwrite an occupied destination");
        assert!(
            matches!(err, AtomicRenameError::DestinationExists),
            "expected DestinationExists, got {:?}",
            err
        );
        assert_eq!(
            fs::read_to_string(&dst).unwrap(),
            "DST_PRESERVED",
            "destination contents must not be touched"
        );
        assert_eq!(
            fs::read_to_string(&src).unwrap(),
            "SRC",
            "source must remain available for manual recovery"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn atomic_rename_no_replace_moves_to_free_destination() {
        // Sanity check: when the destination is free, the helper must move
        // the data and unlink the source.
        let dir = tmp_dir("atomic_dst_free");
        let src = dir.join("src.txt");
        let dst = dir.join("dst.txt");
        touch(&src, "PAYLOAD");

        atomic_rename_no_replace(&src, &dst).expect("must succeed when dst is free");
        assert!(!src.exists(), "source must be unlinked after success");
        assert_eq!(fs::read_to_string(&dst).unwrap(), "PAYLOAD");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn atomic_rename_no_replace_moves_directory_to_free_destination() {
        // Directories must be restored as well as regular files. The
        // hard_link-based implementation could not satisfy this; the
        // platform no-replace primitive must.
        let dir = tmp_dir("atomic_dir_free");
        let src = dir.join("src_dir");
        let dst = dir.join("dst_dir");
        fs::create_dir(&src).unwrap();
        fs::write(src.join("inside.txt"), "PAYLOAD").unwrap();

        match atomic_rename_no_replace(&src, &dst) {
            Ok(()) => {
                assert!(!src.exists(), "source dir must be gone after success");
                assert!(dst.is_dir(), "dst dir must exist after success");
                assert_eq!(
                    fs::read_to_string(dst.join("inside.txt")).unwrap(),
                    "PAYLOAD",
                    "directory contents must be preserved verbatim"
                );
            }
            Err(AtomicRenameError::Unsupported) => {
                // Acceptable on platforms without a directory-capable
                // no-replace primitive — the helper must still leave src
                // intact instead of clobbering anything.
                assert!(src.is_dir(), "src dir must be untouched on Unsupported");
                assert!(!dst.exists(), "dst must not be created on Unsupported");
            }
            Err(other) => panic!("unexpected error moving directory: {:?}", other),
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn atomic_rename_no_replace_refuses_occupied_directory_destination() {
        // An occupied directory destination must surface DestinationExists
        // and leave both the source directory and the destination contents
        // intact.
        let dir = tmp_dir("atomic_dir_exists");
        let src = dir.join("src_dir");
        let dst = dir.join("dst_dir");
        fs::create_dir(&src).unwrap();
        fs::write(src.join("inside.txt"), "SRC_INSIDE").unwrap();
        fs::create_dir(&dst).unwrap();
        fs::write(dst.join("keep.txt"), "DST_PRESERVED").unwrap();

        match atomic_rename_no_replace(&src, &dst) {
            Err(AtomicRenameError::DestinationExists) => {}
            Err(AtomicRenameError::Unsupported) => {
                // Acceptable on unsupported platforms; src/dst must both
                // remain untouched.
            }
            other => panic!("expected DestinationExists or Unsupported, got {:?}", other),
        }
        assert!(src.is_dir(), "source directory must remain available");
        assert_eq!(
            fs::read_to_string(src.join("inside.txt")).unwrap(),
            "SRC_INSIDE"
        );
        assert!(dst.is_dir(), "destination directory must remain in place");
        assert_eq!(
            fs::read_to_string(dst.join("keep.txt")).unwrap(),
            "DST_PRESERVED",
            "destination contents must not be touched"
        );
        let _ = fs::remove_dir_all(&dir);
    }
}
