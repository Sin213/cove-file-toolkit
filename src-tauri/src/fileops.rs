use std::collections::BTreeMap;
use std::fs;
#[cfg(not(windows))]
use std::io::{self, Read, Write};
#[cfg(windows)]
use std::io::{self, Read};
use std::path::{Path, PathBuf};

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

#[cfg(windows)]
fn to_wide(p: &Path) -> Result<Vec<u16>, AtomicRenameError> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::GetFullPathNameW;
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

#[cfg(windows)]
#[derive(Debug)]
struct NativeCopy {
    result: io::Result<()>,
    created: Option<EntryIdentity>,
    source_mismatch: bool,
    dest_mismatch: bool,
    identity_error: Option<io::Error>,
}

#[cfg(windows)]
fn copy_file_native_windows(src: &Path, dst: &Path, expected_src: &EntryIdentity) -> NativeCopy {
    use std::ffi::c_void;
    use std::os::windows::io::BorrowedHandle;
    use std::panic::{catch_unwind, AssertUnwindSafe};
    use windows_sys::Win32::Foundation::{HANDLE, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Storage::FileSystem::{
        CopyFileExW, CALLBACK_STREAM_SWITCH, COPY_FILE_ALLOW_DECRYPTED_DESTINATION,
        COPY_FILE_FAIL_IF_EXISTS, FILE_ATTRIBUTE_REPARSE_POINT, PROGRESS_CANCEL, PROGRESS_CONTINUE,
    };

    struct State<'a> {
        dst: &'a Path,
        expected_src: &'a EntryIdentity,
        native: NativeCopy,
        source_verified: bool,
    }

    fn handle_identity(handle: HANDLE, role: &str) -> io::Result<EntryIdentity> {
        if handle.is_null() || handle == INVALID_HANDLE_VALUE {
            return Err(io::Error::new(io::ErrorKind::InvalidInput,
                format!("invalid native {role} handle")));
        }
        // SAFETY: CopyFileExW keeps this borrowed handle valid for the callback.
        // Duplicate it so File owns only the duplicate, never the native handle.
        let borrowed = unsafe { BorrowedHandle::borrow_raw(handle) };
        let owned = borrowed.try_clone_to_owned().map_err(|error|
            io::Error::new(error.kind(), format!("duplicate native {role} handle: {error}")))?;
        let file = fs::File::from(owned);
        EntryIdentity::from_file(&file).map_err(|error|
            io::Error::new(error.kind(), format!("inspect native {role} handle: {error}")))
    }

    unsafe extern "system" fn progress(
        _total: i64, _transferred: i64, _stream_size: i64, _stream_transferred: i64,
        _stream_number: u32, reason: u32, source: HANDLE, destination: HANDLE,
        data: *const c_void,
    ) -> u32 {
        let outcome = catch_unwind(AssertUnwindSafe(|| -> io::Result<u32> {
            if data.is_null() {
                return Err(io::Error::new(io::ErrorKind::InvalidInput, "missing native copy state"));
            }
            // SAFETY: lpData points to the live caller-owned State. CopyFileExW
            // invokes callbacks synchronously on this thread, without overlap.
            let state = unsafe { &mut *(data as *mut State<'_>) };
            if state.native.source_mismatch || state.native.dest_mismatch
                || state.native.identity_error.is_some()
            {
                return Ok(PROGRESS_CANCEL);
            }
            let first = state.native.created.is_none();
            if !first && reason != CALLBACK_STREAM_SWITCH {
                return Ok(PROGRESS_CONTINUE);
            }
            if first {
                let created = handle_identity(destination, "destination")?;
                if !created.is_file() || created.attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                    return Err(io::Error::other("native destination is not a regular file"));
                }
                state.native.created = Some(created);
                let path_identity = EntryIdentity::from_path(state.dst).map_err(|error|
                    io::Error::new(error.kind(), format!("inspect native destination path: {error}")))?;
                if !state.native.created.as_ref().is_some_and(|id| id.same_entry(&path_identity)) {
                    state.native.dest_mismatch = true;
                    return Ok(PROGRESS_CANCEL);
                }
            }
            // Stream metadata is unfinished and may describe a named stream:
            // compare entry identity only, on the first callback and each switch.
            let actual_source = handle_identity(source, "source")?;
            if !state.expected_src.same_entry(&actual_source) {
                state.native.source_mismatch = true;
                return Ok(PROGRESS_CANCEL);
            }
            state.source_verified = true;
            Ok(PROGRESS_CONTINUE)
        }));
        match outcome {
            Ok(Ok(action)) => action,
            failure => {
                if !data.is_null() {
                    // SAFETY: same live, exclusive callback state as above; the
                    // closure has returned, so its mutable borrow has ended.
                    let state = unsafe { &mut *(data as *mut State<'_>) };
                    state.native.identity_error = Some(match failure {
                        Ok(Err(error)) => error,
                        _ => io::Error::other("native copy progress callback panicked"),
                    });
                }
                PROGRESS_CANCEL
            }
        }
    }

    let mut state = State {
        dst, expected_src, source_verified: false,
        native: NativeCopy {
            result: Ok(()), created: None, source_mismatch: false,
            dest_mismatch: false, identity_error: None,
        },
    };
    // Ownership comes from the native destination handle. Source comparisons use
    // the handle CopyFileExW actually reads, including through junctions; source
    // share mode is defense in depth for the final file, not its ancestors.
    // The callback cancels dangling-destination redirection. Later substitutions
    // fail path/cleanup identity checks; unverified ownership retains staging.
    let result = (|| -> io::Result<()> {
        let as_io = |error| match error {
            AtomicRenameError::Io(error) => error,
            other => io::Error::other(other.to_string()),
        };
        let src_w = to_wide(src).map_err(as_io)?;
        let dst_w = to_wide(dst).map_err(as_io)?;
        // SAFETY: terminated path buffers and stack State stay live throughout
        // this synchronous call. Its progress routine runs on this same thread;
        // lpData uniquely borrows State until CopyFileExW returns. The routine
        // duplicates native handles, catches unwinding and continues or cancels.
        let copied = unsafe {
            CopyFileExW(
                src_w.as_ptr(), dst_w.as_ptr(), Some(progress),
                &mut state as *mut State<'_> as *const c_void, std::ptr::null_mut(),
                COPY_FILE_FAIL_IF_EXISTS | COPY_FILE_ALLOW_DECRYPTED_DESTINATION,
            )
        };
        if copied == 0 {
            return Err(io::Error::last_os_error());
        }
        if state.native.created.is_none() || !state.source_verified {
            return Err(io::Error::other("could not verify staged copy identity"));
        }
        if state.native.source_mismatch || state.native.dest_mismatch
            || state.native.identity_error.is_some()
        {
            return Err(io::Error::other("native copy identity verification failed"));
        }
        Ok(())
    })();
    state.native.result = result;
    state.native
}

#[cfg(windows)]
fn verify_native_destination(dst: &Path, created: &EntryIdentity) -> io::Result<()> {
    use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
    let now = EntryIdentity::from_path(dst)?;
    if !now.is_file() || now.attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0
        || !created.same_entry(&now)
    {
        return Err(io::Error::other("staged copy identity changed"));
    }
    Ok(())
}

#[cfg(target_os = "windows")]
pub(crate) fn atomic_rename_no_replace(src: &Path, dst: &Path) -> Result<(), AtomicRenameError> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::{
        GetLastError, ERROR_ALREADY_EXISTS, ERROR_FILE_EXISTS, ERROR_NOT_SAME_DEVICE,
    };
    use windows_sys::Win32::Storage::FileSystem::MoveFileExW;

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

// Copy/move destination publication. The private wrapper limits accidental
// interference; UUID names alone are not ownership or access-control proof.
// Path-based identity checks protect against collisions and detect common
// concurrent mutations under cooperative writers; they do not make path
// traversal or check-then-unlink atomic against adversarial same-user races.

#[cfg(unix)]
#[derive(Clone, Debug)]
struct EntryIdentity {
    dev: u64,
    ino: u64,
    file_type: fs::FileType,
    len: u64,
    mtime: i64,
    mtime_nsec: i64,
    ctime: i64,
    ctime_nsec: i64,
}

#[cfg(unix)]
impl EntryIdentity {
    fn from_metadata(meta: &fs::Metadata) -> Self {
        use std::os::unix::fs::MetadataExt;
        Self {
            dev: meta.dev(),
            ino: meta.ino(),
            file_type: meta.file_type(),
            len: meta.len(),
            mtime: meta.mtime(),
            mtime_nsec: meta.mtime_nsec(),
            ctime: meta.ctime(),
            ctime_nsec: meta.ctime_nsec(),
        }
    }

    fn from_path(path: &Path) -> io::Result<Self> {
        let meta = fs::symlink_metadata(path)?;
        Ok(Self::from_metadata(&meta))
    }

    fn from_file(file: &fs::File) -> io::Result<Self> {
        let meta = file.metadata()?;
        Ok(Self::from_metadata(&meta))
    }

    fn same_entry(&self, other: &Self) -> bool {
        self.dev == other.dev && self.ino == other.ino && self.file_type == other.file_type
    }

    fn unchanged_entry(&self, other: &Self) -> bool {
        self.same_entry(other)
            && self.len == other.len
            && self.mtime == other.mtime
            && self.mtime_nsec == other.mtime_nsec
            && self.ctime == other.ctime
            && self.ctime_nsec == other.ctime_nsec
    }

    fn is_unsupported_reparse_point(&self) -> bool {
        false
    }

    fn is_symlink(&self) -> bool {
        self.file_type.is_symlink()
    }

    fn is_dir(&self) -> bool {
        self.file_type.is_dir()
    }

    fn is_file(&self) -> bool {
        self.file_type.is_file()
    }

    fn is_dir_for_remove(&self) -> bool {
        self.file_type.is_dir()
    }
}

#[cfg(windows)]
#[derive(Clone, Debug)]
struct EntryIdentity {
    volume_serial: u32,
    file_index: u64,
    file_type: fs::FileType,
    attributes: u32,
    len: u64,
    creation_time: u64,
    last_write_time: u64,
}

#[cfg(windows)]
impl EntryIdentity {
    fn from_handle(
        handle: windows_sys::Win32::Foundation::HANDLE,
        file_type: fs::FileType,
    ) -> io::Result<Self> {
        use windows_sys::Win32::Storage::FileSystem::{
            GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION,
        };

        let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
        let ok = unsafe { GetFileInformationByHandle(handle, &mut info) };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        let file_index = ((info.nFileIndexHigh as u64) << 32) | (info.nFileIndexLow as u64);
        if info.dwVolumeSerialNumber == 0 && file_index == 0 {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "filesystem did not report a stable entry identity",
            ));
        }
        let len = ((info.nFileSizeHigh as u64) << 32) | (info.nFileSizeLow as u64);
        let creation_time = ((info.ftCreationTime.dwHighDateTime as u64) << 32)
            | (info.ftCreationTime.dwLowDateTime as u64);
        let last_write_time = ((info.ftLastWriteTime.dwHighDateTime as u64) << 32)
            | (info.ftLastWriteTime.dwLowDateTime as u64);
        Ok(Self {
            volume_serial: info.dwVolumeSerialNumber,
            file_index,
            file_type,
            attributes: info.dwFileAttributes,
            len,
            creation_time,
            last_write_time,
        })
    }

    fn from_path(path: &Path) -> io::Result<Self> {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_DELETE,
            FILE_SHARE_READ, FILE_SHARE_WRITE,
        };

        let file = fs::OpenOptions::new()
            .access_mode(0)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)?;
        Self::from_file(&file)
    }

    fn from_file(file: &fs::File) -> io::Result<Self> {
        use std::os::windows::io::AsRawHandle;
        let meta = file.metadata()?;
        Self::from_handle(file.as_raw_handle() as _, meta.file_type())
    }

    fn same_entry(&self, other: &Self) -> bool {
        self.volume_serial == other.volume_serial
            && self.file_index == other.file_index
            && self.file_type == other.file_type
    }

    fn unchanged_entry(&self, other: &Self) -> bool {
        self.same_entry(other)
            && self.attributes == other.attributes
            && self.len == other.len
            && self.creation_time == other.creation_time
            && self.last_write_time == other.last_write_time
    }

    fn is_unsupported_reparse_point(&self) -> bool {
        use std::os::windows::fs::FileTypeExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        (self.attributes & FILE_ATTRIBUTE_REPARSE_POINT) != 0
            && !self.file_type.is_symlink_file()
            && !self.file_type.is_symlink_dir()
    }

    fn is_symlink(&self) -> bool {
        use std::os::windows::fs::FileTypeExt;
        self.file_type.is_symlink_file() || self.file_type.is_symlink_dir()
    }

    fn is_dir(&self) -> bool {
        self.file_type.is_dir() && !self.is_unsupported_reparse_point()
    }

    fn is_file(&self) -> bool {
        self.file_type.is_file() && !self.is_unsupported_reparse_point()
    }

    fn is_dir_for_remove(&self) -> bool {
        use std::os::windows::fs::FileTypeExt;
        self.file_type.is_dir() || self.file_type.is_symlink_dir()
    }
}

#[cfg(not(any(unix, windows)))]
#[derive(Clone, Debug)]
struct EntryIdentity;

#[cfg(not(any(unix, windows)))]
impl EntryIdentity {
    fn unsupported() -> io::Error {
        io::Error::new(
            io::ErrorKind::Unsupported,
            "atomic staged copy/move is unsupported without reliable entry identity on this platform",
        )
    }

    fn from_path(_path: &Path) -> io::Result<Self> {
        Err(Self::unsupported())
    }

    fn from_file(_file: &fs::File) -> io::Result<Self> {
        Err(Self::unsupported())
    }

    fn same_entry(&self, _other: &Self) -> bool {
        false
    }

    fn unchanged_entry(&self, _other: &Self) -> bool {
        false
    }

    fn is_unsupported_reparse_point(&self) -> bool {
        false
    }

    fn is_symlink(&self) -> bool {
        false
    }

    fn is_dir(&self) -> bool {
        false
    }

    fn is_file(&self) -> bool {
        false
    }

    fn is_dir_for_remove(&self) -> bool {
        false
    }
}

fn remove_owned_staging_entry(path: &Path, id: &EntryIdentity) {
    if id.is_dir_for_remove() {
        let _ = fs::remove_dir(path);
        return;
    }
    match fs::remove_file(path) {
        Ok(()) => {}
        #[cfg(windows)]
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
            // Only invoked after `ancestors_intact` verified this exact owned staging entry.
            if let Ok(meta) = fs::symlink_metadata(path) {
                let mut perms = meta.permissions();
                if perms.readonly() {
                    perms.set_readonly(false);
                    let _ = fs::set_permissions(path, perms);
                    let _ = fs::remove_file(path);
                }
            }
        }
        Err(_) => {}
    }
}

/// Normalize a source path without dereferencing a final symlink. Rejects
/// empty paths, roots, trailing `.` / `..`, and trailing path separators on
/// non-directory entries (including symlinks to directories).
fn normalize_source_path(src: &Path) -> Result<PathBuf, String> {
    if src.as_os_str().is_empty() {
        return Err("Source path is empty".into());
    }

    #[cfg(unix)]
    let (normalized, had_trailing_sep) = {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;

        let bytes = src.as_os_str().as_bytes();
        let trimmed_len = bytes
            .iter()
            .rposition(|&b| b != b'/')
            .map(|idx| idx + 1)
            .unwrap_or(0);
        if trimmed_len == 0 {
            return Err(format!("Cannot determine filename for '{}'", src.display()));
        }
        let had_trailing_sep = trimmed_len < bytes.len();
        let trimmed = &bytes[..trimmed_len];
        let last_segment = trimmed
            .iter()
            .rposition(|&b| b == b'/')
            .map(|idx| &trimmed[idx + 1..])
            .unwrap_or(trimmed);
        if last_segment == b"." || last_segment == b".." {
            return Err(format!(
                "Ambiguous source path '{}': trailing '.' or '..' is not allowed",
                src.display()
            ));
        }
        (PathBuf::from(OsStr::from_bytes(trimmed)), had_trailing_sep)
    };

    #[cfg(windows)]
    let (normalized, had_trailing_sep) = {
        use std::ffi::OsString;
        use std::os::windows::ffi::{OsStrExt, OsStringExt};

        let units: Vec<u16> = src.as_os_str().encode_wide().collect();
        let is_sep = |u: u16| u == b'\\' as u16 || u == b'/' as u16;
        let trimmed_len = units
            .iter()
            .rposition(|&u| !is_sep(u))
            .map(|idx| idx + 1)
            .unwrap_or(0);
        if trimmed_len == 0 {
            return Err(format!("Cannot determine filename for '{}'", src.display()));
        }
        let had_trailing_sep = trimmed_len < units.len();
        let trimmed = &units[..trimmed_len];
        if trimmed.last() == Some(&(b':' as u16)) {
            return Err(format!("Cannot determine filename for '{}'", src.display()));
        }
        let last_segment = trimmed
            .iter()
            .rposition(|&u| is_sep(u))
            .map(|idx| &trimmed[idx + 1..])
            .unwrap_or(trimmed);
        let dot = [b'.' as u16];
        let dotdot = [b'.' as u16, b'.' as u16];
        if last_segment == dot || last_segment == dotdot {
            return Err(format!(
                "Ambiguous source path '{}': trailing '.' or '..' is not allowed",
                src.display()
            ));
        }
        (
            PathBuf::from(OsString::from_wide(trimmed)),
            had_trailing_sep,
        )
    };

    #[cfg(not(any(unix, windows)))]
    let (normalized, had_trailing_sep) = {
        let s = src.to_string_lossy();
        let trimmed = s.trim_end_matches(['/', '\\']);
        if trimmed.is_empty() {
            return Err(format!("Cannot determine filename for '{}'", src.display()));
        }
        let had_trailing_sep = trimmed.len() < s.len();
        let last_segment = trimmed.rsplit(['/', '\\']).next().unwrap_or(trimmed);
        if last_segment == "." || last_segment == ".." {
            return Err(format!(
                "Ambiguous source path '{}': trailing '.' or '..' is not allowed",
                src.display()
            ));
        }
        (PathBuf::from(trimmed), had_trailing_sep)
    };

    if normalized.file_name().is_none() {
        return Err(format!("Cannot determine filename for '{}'", src.display()));
    }
    let meta =
        fs::symlink_metadata(&normalized).map_err(|e| format!("Cannot inspect source: {e}"))?;
    if had_trailing_sep && !meta.is_dir() {
        return Err(format!(
            "Ambiguous trailing path separator on non-directory source '{}'",
            src.display()
        ));
    }
    Ok(normalized)
}

fn candidate_path(target: &Path, index: usize) -> PathBuf {
    if index == 0 {
        return target.to_path_buf();
    }
    let mut name = target.file_stem().unwrap_or_default().to_os_string();
    if index == 1 {
        name.push(" (copy)");
    } else {
        name.push(format!(" (copy {index})"));
    }
    if let Some(ext) = target.extension() {
        name.push(".");
        name.push(ext);
    }
    target.with_file_name(name)
}

fn publish_candidates(
    src: &Path,
    target: &Path,
    mut publish: impl FnMut(&Path, &Path) -> Result<(), AtomicRenameError>,
) -> Result<PathBuf, AtomicRenameError> {
    for index in 0..=999 {
        let candidate = candidate_path(target, index);
        match publish(src, &candidate) {
            Ok(()) => return Ok(candidate),
            Err(AtomicRenameError::DestinationExists) => continue,
            Err(e) => return Err(e),
        }
    }
    Err(AtomicRenameError::Io(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "collision candidates exhausted (original through copy 999)",
    )))
}

fn transfer_target(src: &Path, dest_dir: &Path) -> Result<PathBuf, String> {
    let dest = dunce::canonicalize(dest_dir)
        .map_err(|e| format!("Cannot access destination '{}': {e}", dest_dir.display()))?;
    if !dest.is_dir() {
        return Err(format!(
            "Destination is not a directory: {}",
            dest.display()
        ));
    }
    let name = src
        .file_name()
        .ok_or_else(|| format!("Cannot determine filename for '{}'", src.display()))?;
    let meta = fs::symlink_metadata(src).map_err(|e| format!("Cannot inspect source: {e}"))?;
    // Inspect the source entry, not its referent: moving a link to a directory
    // must move the link, including when it points at the destination parent.
    if meta.is_dir() {
        let source = dunce::canonicalize(src).map_err(|e| e.to_string())?;
        if dest.starts_with(&source) {
            return Err(format!(
                "Cannot copy or move '{}' into itself or a descendant",
                src.display()
            ));
        }
    }
    Ok(dest.join(name))
}

#[derive(Debug)]
struct CopiedSource {
    id: EntryIdentity,
    /// SHA-256 of the exact bytes copied into staging (for regular files).
    /// Used by cross-device source cleanup so mapped/same-timestamp overwrites
    /// cannot silently bypass metadata checks.
    content_hash: Option<[u8; 32]>,
}

#[cfg(not(windows))]
fn copy_and_hash(input: &mut fs::File, output: &mut fs::File) -> io::Result<[u8; 32]> {
    use sha2::{Digest, Sha256};

    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        match input.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                hasher.update(&buf[..n]);
                output.write_all(&buf[..n])?;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(hasher.finalize().into())
}

fn verify_source_file_content(
    path: &Path,
    recorded: &EntryIdentity,
    expected_hash: Option<&[u8; 32]>,
) -> Result<(), String> {
    use sha2::{Digest, Sha256};

    let Some(expected_hash) = expected_hash else {
        return Err(format!(
            "missing copy-time content hash for '{}'",
            path.display()
        ));
    };
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let mut file = options
        .open(path)
        .map_err(|e| format!("cannot verify source '{}': {e}", path.display()))?;
    let opened = EntryIdentity::from_file(&file)
        .map_err(|e| format!("cannot verify source '{}': {e}", path.display()))?;
    if !recorded.unchanged_entry(&opened) {
        return Err(format!(
            "source changed since copying began: '{}'",
            path.display()
        ));
    }
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        match file.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => hasher.update(&buf[..n]),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => {
                return Err(format!(
                    "cannot read source '{}' for verification: {e}",
                    path.display()
                ))
            }
        }
    }
    let digest: [u8; 32] = hasher.finalize().into();
    if &digest != expected_hash {
        return Err(format!(
            "source content changed since copying began: '{}'",
            path.display()
        ));
    }
    let after = EntryIdentity::from_file(&file)
        .map_err(|e| format!("cannot verify source '{}': {e}", path.display()))?;
    if !opened.unchanged_entry(&after) {
        return Err(format!(
            "source changed during verification: '{}'",
            path.display()
        ));
    }
    Ok(())
}

struct CopyStage {
    root: PathBuf,
    // Reverse path order visits children before parents. Ancestor lookups must
    // not scan the entire roster per entry (quadratic for large copies).
    owned: BTreeMap<PathBuf, EntryIdentity>,
    // Source entries verified during copying (not freshly captured afterward).
    copied_sources: BTreeMap<PathBuf, CopiedSource>,
}

impl CopyStage {
    fn create(parent: &Path) -> Result<Self, String> {
        for _ in 0..32 {
            let root = parent.join(format!(".__cove_copy_{}", uuid::Uuid::new_v4()));
            #[allow(unused_mut)]
            let mut builder = fs::DirBuilder::new();
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                builder.mode(0o700);
            }
            match builder.create(&root) {
                Ok(()) => {
                    let id = EntryIdentity::from_path(&root).map_err(|e| {
                        format!(
                            "Cannot inspect staging directory '{}'; retained: {e}",
                            root.display()
                        )
                    })?;
                    return Ok(Self {
                        root: root.clone(),
                        owned: [(root, id)].into_iter().collect(),
                        copied_sources: BTreeMap::new(),
                    });
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(format!("Cannot create staging directory: {e}")),
            }
        }
        Err("Cannot reserve a staging directory after 32 attempts".into())
    }

    fn record_path(&mut self, path: &Path) -> Result<(), String> {
        let id = EntryIdentity::from_path(path).map_err(|e| e.to_string())?;
        self.owned.insert(path.to_path_buf(), id);
        Ok(())
    }

    fn record_identity(&mut self, path: &Path, id: EntryIdentity) {
        self.owned.insert(path.to_path_buf(), id);
    }

    fn copy_entry(
        &mut self,
        src: &Path,
        dst: &Path,
        before_open_file: &mut impl FnMut(&Path),
        during_copy_file: &mut impl FnMut(&Path),
    ) -> Result<(), String> {
        let before = EntryIdentity::from_path(src).map_err(|e| e.to_string())?;
        if before.is_unsupported_reparse_point() {
            return Err(format!(
                "Unsupported reparse point source: '{}'",
                src.display()
            ));
        }
        #[cfg(windows)]
        let mut source_handle = None;
        #[cfg_attr(windows, allow(unused_mut))]
        let mut content_hash = None;
        if before.is_symlink() {
            let target = fs::read_link(src).map_err(|e| e.to_string())?;
            #[cfg(unix)]
            std::os::unix::fs::symlink(target, dst).map_err(|e| e.to_string())?;
            #[cfg(windows)]
            {
                use std::os::windows::fs::FileTypeExt;
                if before.file_type.is_symlink_dir() {
                    std::os::windows::fs::symlink_dir(target, dst)
                } else {
                    std::os::windows::fs::symlink_file(target, dst)
                }
                .map_err(|e| e.to_string())?;
            }
            #[cfg(not(any(unix, windows)))]
            return Err("Copying symlinks is unsupported on this platform".into());
            self.record_path(dst)?;
        } else if before.is_dir() {
            fs::create_dir(dst).map_err(|e| e.to_string())?;
            self.record_path(dst)?;
            self.copied_sources.insert(
                src.to_path_buf(),
                CopiedSource {
                    id: before.clone(),
                    content_hash: None,
                },
            );
            for entry in fs::read_dir(src).map_err(|e| e.to_string())? {
                let entry = entry.map_err(|e| e.to_string())?;
                self.copy_entry(
                    &entry.path(),
                    &dst.join(entry.file_name()),
                    before_open_file,
                    during_copy_file,
                )?;
            }
        } else if before.is_file() {
            #[cfg(windows)]
            match fs::symlink_metadata(dst) {
                Ok(_) => return Err(format!("Staging target already exists: '{}'", dst.display())),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.to_string()),
            }
            before_open_file(src);
            let mut options = fs::OpenOptions::new();
            options.read(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
            }
            #[cfg(windows)]
            {
                use std::os::windows::fs::OpenOptionsExt;
                use windows_sys::Win32::Storage::FileSystem::{
                    FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ, FILE_SHARE_WRITE,
                };
                options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
                options.share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE);
            }
            #[cfg_attr(windows, allow(unused_mut))]
            let mut input = options.open(src).map_err(|e| e.to_string())?;
            let opened = EntryIdentity::from_file(&input).map_err(|e| e.to_string())?;
            if !before.unchanged_entry(&opened) {
                return Err(format!("Source changed before copying '{}'", src.display()));
            }
            #[cfg(windows)]
            {
                let native = copy_file_native_windows(src, dst, &opened);
                if let Some(created) = &native.created {
                    self.record_identity(dst, created.clone());
                }
                if let Err(error) = native.result {
                    if native.source_mismatch {
                        return Err(format!("Source changed before copying '{}': {error}", src.display()));
                    }
                    if native.dest_mismatch || native.identity_error.is_some() {
                        let detail = native.identity_error.as_ref().unwrap_or(&error);
                        return Err(format!("Cannot verify native copy identity: {detail}"));
                    }
                    return Err(error.to_string());
                }
                let created = native.created.as_ref().ok_or_else(||
                    "could not verify staged copy identity".to_string())?;
                verify_native_destination(dst, created)
                    .map_err(|error| format!("Cannot verify staged copy: {error}"))?;
                during_copy_file(src);
            }
            #[cfg(not(windows))]
            let mut output = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(dst)
                .map_err(|e| e.to_string())?;
            #[cfg(not(windows))]
            let out_id = EntryIdentity::from_file(&output).map_err(|e| e.to_string())?;
            #[cfg(not(windows))]
            self.record_identity(dst, out_id);
            #[cfg(not(windows))]
            {
            content_hash = Some(copy_and_hash(&mut input, &mut output).map_err(|e| e.to_string())?);
            }
            #[cfg(not(windows))]
            during_copy_file(src);
            // Match the previous fs::copy file-permissions behavior. Directory
            // permissions retain the previous create_dir defaults.
            #[cfg(not(windows))]
            let perms = input.metadata().map_err(|e| e.to_string())?.permissions();
            #[cfg(not(windows))]
            output.set_permissions(perms).map_err(|e| e.to_string())?;
            let opened_after = EntryIdentity::from_file(&input).map_err(|e| e.to_string())?;
            if !opened.unchanged_entry(&opened_after) {
                return Err(format!("Source changed while copying '{}'", src.display()));
            }
            #[cfg(windows)]
            {
                // Keep the delete-denying handle alive through the final path check.
                source_handle = Some(input);
            }
        } else {
            return Err(format!(
                "Unsupported source entry type: '{}'",
                src.display()
            ));
        }
        let after = EntryIdentity::from_path(src).map_err(|e| e.to_string())?;
        if !before.unchanged_entry(&after) {
            return Err(format!("Source changed while copying '{}'", src.display()));
        }
        #[cfg(windows)]
        drop(source_handle);
        self.copied_sources.insert(
            src.to_path_buf(),
            CopiedSource {
                id: before,
                content_hash,
            },
        );
        Ok(())
    }

    fn cleanup(&mut self) -> Result<(), String> {
        for (path, id) in self.owned.iter().rev() {
            // If any owned ancestor (or this entry itself) was substituted, do not traverse or remove it.
            let ancestors_intact = path.ancestors().all(|p| {
                self.owned
                    .get(p)
                    .is_none_or(|m| EntryIdentity::from_path(p).is_ok_and(|now| m.same_entry(&now)))
            });
            if !ancestors_intact {
                continue;
            }
            remove_owned_staging_entry(path, id);
        }
        self.owned.clear();
        match entry_occupied(&self.root) {
            Ok(false) => Ok(()),
            _ => Err(format!(
                "Staging entries retained for recovery at '{}'",
                self.root.display()
            )),
        }
    }
}

#[derive(Debug)]
pub(crate) struct CopyOutcome {
    pub published: Option<PathBuf>,
    pub error: Option<String>,
}

#[derive(Debug)]
pub(crate) enum MoveSourceOutcome {
    /// Source was not removed (same-folder no-op, failed before removal,
    /// cross-device Pass 1 retention, or Windows fail-closed).
    Unchanged,
    /// Source was completely moved/removed (same-device atomic rename or
    /// cross-device Pass 2 completed).
    RemovedAll,
    /// Cross-device Pass 2 removed these exact entries `(path, is_dir)` before
    /// failing; remaining source entries were retained.
    PartiallyRemoved(Vec<(PathBuf, bool)>),
}

#[derive(Debug)]
pub(crate) struct MoveOutcome {
    /// Actual published destination path on disk (`None` on same-folder no-op
    /// or publication failure).
    pub published: Option<PathBuf>,
    pub source_outcome: MoveSourceOutcome,
    pub error: Option<String>,
}

#[cfg(test)]
pub(crate) fn copy_into(src: &Path, dest_dir: &Path) -> Result<PathBuf, String> {
    copy_into_with(src, dest_dir, atomic_rename_no_replace)
}

pub(crate) fn copy_into_outcome(src: &Path, dest_dir: &Path) -> CopyOutcome {
    match copy_into_with_manifest_outcome(
        src,
        dest_dir,
        atomic_rename_no_replace,
        |_| {},
        |_| {},
    ) {
        Ok((path, _)) => CopyOutcome {
            published: Some(path),
            error: None,
        },
        Err((published, err)) => CopyOutcome {
            published,
            error: Some(err),
        },
    }
}

#[cfg(test)]
pub(crate) fn copy_into_outcome_with_during_copy(
    src: &Path,
    dest_dir: &Path,
    during_copy_file: impl FnMut(&Path),
) -> CopyOutcome {
    match copy_into_with_manifest_outcome(
        src,
        dest_dir,
        atomic_rename_no_replace,
        |_| {},
        during_copy_file,
    ) {
        Ok((path, _)) => CopyOutcome {
            published: Some(path),
            error: None,
        },
        Err((published, err)) => CopyOutcome {
            published,
            error: Some(err),
        },
    }
}

#[cfg(test)]
fn copy_into_with(
    src: &Path,
    dest_dir: &Path,
    publish: impl FnMut(&Path, &Path) -> Result<(), AtomicRenameError>,
) -> Result<PathBuf, String> {
    copy_into_with_manifest(src, dest_dir, publish, |_| {}, |_| {}).map(|(path, _)| path)
}

#[cfg(test)]
fn copy_into_with_manifest(
    src: &Path,
    dest_dir: &Path,
    publish: impl FnMut(&Path, &Path) -> Result<(), AtomicRenameError>,
    before_open_file: impl FnMut(&Path),
    during_copy_file: impl FnMut(&Path),
) -> Result<(PathBuf, BTreeMap<PathBuf, CopiedSource>), String> {
    copy_into_with_manifest_outcome(src, dest_dir, publish, before_open_file, during_copy_file)
        .map_err(|(_, e)| e)
}

type CopyManifestResult =
    Result<(PathBuf, BTreeMap<PathBuf, CopiedSource>), (Option<PathBuf>, String)>;

fn copy_into_with_manifest_outcome(
    src: &Path,
    dest_dir: &Path,
    publish: impl FnMut(&Path, &Path) -> Result<(), AtomicRenameError>,
    mut before_open_file: impl FnMut(&Path),
    mut during_copy_file: impl FnMut(&Path),
) -> CopyManifestResult {
    if !cfg!(any(unix, windows)) {
        return Err((
            None,
            "Atomic staged copy is unsupported without reliable source/staging entry identity on this platform; source unchanged".into(),
        ));
    }
    let src = normalize_source_path(src).map_err(|e| (None, e))?;
    let target = transfer_target(&src, dest_dir).map_err(|e| (None, e))?;
    let mut stage = CopyStage::create(target.parent().expect("canonical destination parent"))
        .map_err(|e| (None, e))?;
    let payload = stage.root.join("payload");
    let result = stage
        .copy_entry(&src, &payload, &mut before_open_file, &mut during_copy_file)
        .and_then(|()| {
            publish_candidates(&payload, &target, publish)
                .map_err(|e| format!("Copy publication failed: {e}"))
        });
    let copied_sources = std::mem::take(&mut stage.copied_sources);
    if result.is_ok() {
        // Publication vacated payload and its descendants. Never clean up any
        // entries another writer creates at these old names afterwards.
        stage.owned.retain(|path, _| path == &stage.root);
    }
    let cleanup = stage.cleanup();
    match (result, cleanup) {
        (Ok(path), Ok(())) => Ok((path, copied_sources)),
        (Ok(path), Err(e)) => {
            let msg = format!("Copy published at '{}'; {e}", path.display());
            Err((Some(path), msg))
        }
        (Err(e), Ok(())) => Err((None, e)),
        (Err(e), Err(cleanup)) => Err((None, format!("{e}; {cleanup}"))),
    }
}

/// Remove a copied cross-device source tree using a two-pass manifest-verified,
/// non-recursive strategy. Never uses `remove_dir_all`.
///
/// Pass 1 verifies every recorded source entry is unchanged (including copy-time
/// SHA-256 content verification for regular files, catching dirty `MAP_SHARED`
/// writes that leave metadata untouched) and no recorded directory gained
/// uncopied children before any deletion occurs. Pass 2 removes entries
/// deepest-first: ancestors and directories are verified by entry identity
/// (`same_entry`) since child removals update parent timestamps, while regular
/// files re-verify both metadata and content hash (intra-tree hardlinks sharing
/// an inode will conservatively trigger partial retention after the first link
/// is unlinked).
fn remove_copied_sources(
    src_root: &Path,
    published: &Path,
    copied_sources: &BTreeMap<PathBuf, CopiedSource>,
    mut before_pass2: impl FnMut(&Path, &Path),
    mut before_entry_remove: impl FnMut(&Path),
    mut remove_leaf: impl FnMut(&Path, &EntryIdentity) -> io::Result<()>,
    mut remove_dir: impl FnMut(&Path) -> io::Result<()>,
) -> Result<(), (Vec<(PathBuf, bool)>, String)> {
    let report = |removed_any: bool, reason: String| {
        if removed_any {
            format!(
                "Destination published at '{}'; source '{}' partially removed; remaining entries retained: {reason}",
                published.display(),
                src_root.display()
            )
        } else {
            format!(
                "Destination published at '{}'; source '{}' retained: {reason}",
                published.display(),
                src_root.display()
            )
        }
    };

    // Windows does not guarantee last-write time updates while writable handles
    // remain open (e.g., same-length overwrites or mapped writes), so metadata
    // checks cannot prove a source file was unmodified before deletion. Fail
    // closed until writer-excluding handle locks are implemented.
    if cfg!(windows) {
        return Err((
            Vec::new(),
            report(
                false,
                "automatic cross-device source deletion is disabled on Windows until writer-excluding handle locks are implemented".into(),
            ),
        ));
    }

    // Pass 1: verify all recorded source entries are unchanged (including
    // copy-time SHA-256 content hashes for regular files) AND no recorded
    // directory has gained uncopied children before deleting anything.
    for (path, recorded) in copied_sources {
        let now = EntryIdentity::from_path(path).map_err(|e| {
            (
                Vec::new(),
                report(false, format!("cannot verify source '{}': {e}", path.display())),
            )
        })?;
        if !recorded.id.unchanged_entry(&now) {
            return Err((
                Vec::new(),
                report(
                    false,
                    format!("source changed since copying began: '{}'", path.display()),
                ),
            ));
        }
        if recorded.id.is_file() {
            verify_source_file_content(path, &recorded.id, recorded.content_hash.as_ref())
                .map_err(|reason| (Vec::new(), report(false, reason)))?;
        } else if recorded.id.is_dir() {
            for entry in fs::read_dir(path).map_err(|e| {
                (
                    Vec::new(),
                    report(
                        false,
                        format!("cannot inspect source directory '{}': {e}", path.display()),
                    ),
                )
            })? {
                let entry = entry.map_err(|e| {
                    (
                        Vec::new(),
                        report(
                            false,
                            format!("cannot read source directory '{}': {e}", path.display()),
                        ),
                    )
                })?;
                if !copied_sources.contains_key(&entry.path()) {
                    return Err((
                        Vec::new(),
                        report(
                            false,
                            format!(
                                "source directory '{}' gained uncopied entry '{}'",
                                path.display(),
                                entry.path().display()
                            ),
                        ),
                    ));
                }
            }
        }
    }

    before_pass2(src_root, published);

    // Pass 2: remove recorded entries deepest-first without remove_dir_all.
    let mut removed_entries: Vec<(PathBuf, bool)> = Vec::new();
    for (path, recorded) in copied_sources.iter().rev() {
        before_entry_remove(path);
        let removed_any = !removed_entries.is_empty();
        for ancestor in path.ancestors().skip(1) {
            if let Some(anc_recorded) = copied_sources.get(ancestor) {
                let anc_now = match EntryIdentity::from_path(ancestor) {
                    Ok(now) => now,
                    Err(e) => {
                        return Err((
                            removed_entries,
                            report(
                                removed_any,
                                format!("cannot verify source ancestor '{}': {e}", ancestor.display()),
                            ),
                        ));
                    }
                };
                if !anc_recorded.id.same_entry(&anc_now) {
                    return Err((
                        removed_entries,
                        report(
                            removed_any,
                            format!(
                                "source ancestor changed before removal: '{}'",
                                ancestor.display()
                            ),
                        ),
                    ));
                }
            }
        }
        let now = match EntryIdentity::from_path(path) {
            Ok(now) => now,
            Err(e) => {
                return Err((
                    removed_entries,
                    report(
                        removed_any,
                        format!("cannot verify source '{}': {e}", path.display()),
                    ),
                ));
            }
        };
        if recorded.id.is_dir() {
            if !recorded.id.same_entry(&now) {
                return Err((
                    removed_entries,
                    report(
                        removed_any,
                        format!("source directory changed before removal: '{}'", path.display()),
                    ),
                ));
            }
            if let Err(e) = remove_dir(path) {
                return Err((
                    removed_entries,
                    report(
                        removed_any,
                        format!("source removal failed for '{}': {e}", path.display()),
                    ),
                ));
            }
            removed_entries.push((path.to_path_buf(), true));
        } else {
            if !recorded.id.unchanged_entry(&now) {
                return Err((
                    removed_entries,
                    report(
                        removed_any,
                        format!("source changed since copying began: '{}'", path.display()),
                    ),
                ));
            }
            if recorded.id.is_file() {
                if let Err(reason) =
                    verify_source_file_content(path, &recorded.id, recorded.content_hash.as_ref())
                {
                    return Err((removed_entries, report(removed_any, reason)));
                }
            }
            if let Err(e) = remove_leaf(path, &recorded.id) {
                return Err((
                    removed_entries,
                    report(
                        removed_any,
                        format!("source removal failed for '{}': {e}", path.display()),
                    ),
                ));
            }
            removed_entries.push((path.to_path_buf(), false));
        }
    }

    Ok(())
}

#[cfg(test)]
pub(crate) fn move_into(src: &Path, dest_dir: &Path) -> Result<PathBuf, String> {
    move_into_with(
        src,
        dest_dir,
        atomic_rename_no_replace,
        atomic_rename_no_replace,
        |_, _| {},
        |path| fs::remove_file(path),
    )
}

pub(crate) fn move_into_outcome(src: &Path, dest_dir: &Path) -> MoveOutcome {
    move_into_with_hooks_outcome(
        src,
        dest_dir,
        atomic_rename_no_replace,
        atomic_rename_no_replace,
        |_, _| {},
        |_, _| {},
        |_| {},
        |path, id| {
            if id.is_dir_for_remove() {
                fs::remove_dir(path)
            } else {
                fs::remove_file(path)
            }
        },
        |path| fs::remove_dir(path),
    )
    .0
}

#[cfg(test)]
pub(crate) fn move_into_outcome_forced_exdev(
    src: &Path,
    dest_dir: &Path,
    before_pass1: impl FnOnce(&Path, &Path),
    before_entry_remove: impl FnMut(&Path),
) -> MoveOutcome {
    move_into_with_hooks_outcome(
        src,
        dest_dir,
        |_, _| Err(AtomicRenameError::CrossDevice),
        atomic_rename_no_replace,
        before_pass1,
        |_, _| {},
        before_entry_remove,
        |path, id| {
            if id.is_dir_for_remove() {
                fs::remove_dir(path)
            } else {
                fs::remove_file(path)
            }
        },
        |path| fs::remove_dir(path),
    )
    .0
}

#[cfg(test)]
fn move_into_with(
    src: &Path,
    dest_dir: &Path,
    rename: impl FnMut(&Path, &Path) -> Result<(), AtomicRenameError>,
    publish_copy: impl FnMut(&Path, &Path) -> Result<(), AtomicRenameError>,
    before_remove: impl FnOnce(&Path, &Path),
    mut remove: impl FnMut(&Path) -> io::Result<()>,
) -> Result<PathBuf, String> {
    move_into_with_hooks(
        src,
        dest_dir,
        rename,
        publish_copy,
        before_remove,
        |_, _| {},
        |_| {},
        move |path, id| {
            if id.is_dir_for_remove() {
                fs::remove_dir(path)
            } else {
                remove(path)
            }
        },
        |path| fs::remove_dir(path),
    )
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn move_into_with_hooks(
    src: &Path,
    dest_dir: &Path,
    rename: impl FnMut(&Path, &Path) -> Result<(), AtomicRenameError>,
    publish_copy: impl FnMut(&Path, &Path) -> Result<(), AtomicRenameError>,
    before_pass1: impl FnOnce(&Path, &Path),
    before_pass2: impl FnMut(&Path, &Path),
    before_entry_remove: impl FnMut(&Path),
    remove_leaf: impl FnMut(&Path, &EntryIdentity) -> io::Result<()>,
    remove_dir: impl FnMut(&Path) -> io::Result<()>,
) -> Result<PathBuf, String> {
    let (outcome, noop_path) = move_into_with_hooks_outcome(
        src,
        dest_dir,
        rename,
        publish_copy,
        before_pass1,
        before_pass2,
        before_entry_remove,
        remove_leaf,
        remove_dir,
    );
    if let Some(err) = outcome.error {
        return Err(err);
    }
    if let Some(published) = outcome.published {
        return Ok(published);
    }
    Ok(noop_path.expect("same-folder no-op returns normalized src"))
}

#[allow(clippy::too_many_arguments)]
fn move_into_with_hooks_outcome(
    src: &Path,
    dest_dir: &Path,
    rename: impl FnMut(&Path, &Path) -> Result<(), AtomicRenameError>,
    publish_copy: impl FnMut(&Path, &Path) -> Result<(), AtomicRenameError>,
    before_pass1: impl FnOnce(&Path, &Path),
    before_pass2: impl FnMut(&Path, &Path),
    before_entry_remove: impl FnMut(&Path),
    remove_leaf: impl FnMut(&Path, &EntryIdentity) -> io::Result<()>,
    remove_dir: impl FnMut(&Path) -> io::Result<()>,
) -> (MoveOutcome, Option<PathBuf>) {
    let src = match normalize_source_path(src) {
        Ok(s) => s,
        Err(e) => {
            return (
                MoveOutcome {
                    published: None,
                    source_outcome: MoveSourceOutcome::Unchanged,
                    error: Some(e),
                },
                None,
            );
        }
    };
    let target = match transfer_target(&src, dest_dir) {
        Ok(t) => t,
        Err(e) => {
            return (
                MoveOutcome {
                    published: None,
                    source_outcome: MoveSourceOutcome::Unchanged,
                    error: Some(e),
                },
                None,
            );
        }
    };
    let parent = src
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let canon_parent = match dunce::canonicalize(parent) {
        Ok(p) => p,
        Err(e) => {
            return (
                MoveOutcome {
                    published: None,
                    source_outcome: MoveSourceOutcome::Unchanged,
                    error: Some(e.to_string()),
                },
                None,
            );
        }
    };
    if canon_parent == target.parent().unwrap() {
        return (
            MoveOutcome {
                published: None,
                source_outcome: MoveSourceOutcome::Unchanged,
                error: None,
            },
            Some(src),
        );
    }
    match publish_candidates(&src, &target, rename) {
        Ok(path) => {
            return (
                MoveOutcome {
                    published: Some(path),
                    source_outcome: MoveSourceOutcome::RemovedAll,
                    error: None,
                },
                None,
            );
        }
        Err(AtomicRenameError::CrossDevice) => {}
        Err(e) => {
            return (
                MoveOutcome {
                    published: None,
                    source_outcome: MoveSourceOutcome::Unchanged,
                    error: Some(e.to_string()),
                },
                None,
            );
        }
    }
    let (published, copied_sources) = match copy_into_with_manifest_outcome(
        &src,
        dest_dir,
        publish_copy,
        |_| {},
        |_| {},
    ) {
        Ok(v) => v,
        Err((published, err)) => {
            return (
                MoveOutcome {
                    published,
                    source_outcome: MoveSourceOutcome::Unchanged,
                    error: Some(err),
                },
                None,
            );
        }
    };
    before_pass1(&src, &published);
    match remove_copied_sources(
        &src,
        &published,
        &copied_sources,
        before_pass2,
        before_entry_remove,
        remove_leaf,
        remove_dir,
    ) {
        Ok(()) => (
            MoveOutcome {
                published: Some(published),
                source_outcome: MoveSourceOutcome::RemovedAll,
                error: None,
            },
            None,
        ),
        Err((removed_entries, err)) => {
            let source_outcome = if removed_entries.is_empty() {
                MoveSourceOutcome::Unchanged
            } else {
                MoveSourceOutcome::PartiallyRemoved(removed_entries)
            };
            (
                MoveOutcome {
                    published: Some(published),
                    source_outcome,
                    error: Some(err),
                },
                None,
            )
        }
    }
}

#[cfg(all(test, unix))]
mod transfer_tests {
    use super::*;
    use std::os::unix::fs::{symlink, FileTypeExt, MetadataExt, PermissionsExt};

    struct Fixture(PathBuf);
    impl Fixture {
        fn at(parent: &Path) -> Self {
            let root = parent.join(format!("cove_tk03b_{}", uuid::Uuid::new_v4()));
            fs::create_dir(&root).unwrap();
            Self(root)
        }
        fn new() -> Self {
            Self::at(&std::env::temp_dir())
        }
        fn setup(&self) -> (PathBuf, PathBuf) {
            let src = self.0.join("item.txt");
            fs::write(&src, b"SOURCE").unwrap();
            let dst = self.0.join("dst");
            fs::create_dir(&dst).unwrap();
            (src, dst)
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    fn force_cross(_: &Path, _: &Path) -> Result<(), AtomicRenameError> {
        Err(AtomicRenameError::CrossDevice)
    }

    #[test]
    fn tk03b_late_occupied_entries_are_never_overwritten() {
        for directory_source in [false, true] {
            for kind in ["file", "dir", "empty_dir", "live_link", "dangling_link"] {
                let f = Fixture::new();
                let (src, dst) = f.setup();
                if directory_source {
                    fs::remove_file(&src).unwrap();
                    fs::create_dir(&src).unwrap();
                    fs::write(src.join("inside"), b"SOURCE").unwrap();
                }
                let original = dst.join("item.txt");
                let referent = f.0.join("referent");
                fs::write(&referent, b"REFERENT").unwrap();
                let mut attempts = 0;
                let published = copy_into_with(&src, &dst, |payload, target| {
                    attempts += 1;
                    if attempts == 1 {
                        // Verify complete staging before inducing the collision.
                        assert_eq!(
                            fs::read(if directory_source {
                                payload.join("inside")
                            } else {
                                payload.to_path_buf()
                            })
                            .unwrap(),
                            b"SOURCE"
                        );
                        match kind {
                            "file" => fs::write(target, b"KEEP").unwrap(),
                            "dir" => {
                                fs::create_dir(target).unwrap();
                                fs::write(target.join("keep"), b"KEEP").unwrap();
                            }
                            "empty_dir" => fs::create_dir(target).unwrap(),
                            "live_link" => symlink(&referent, target).unwrap(),
                            _ => symlink("missing", target).unwrap(),
                        }
                    }
                    atomic_rename_no_replace(payload, target)
                })
                .unwrap();
                assert_eq!(attempts, 2);
                assert_eq!(published, dst.join("item (copy).txt"));
                assert_eq!(
                    fs::read(if directory_source {
                        published.join("inside")
                    } else {
                        published
                    })
                    .unwrap(),
                    b"SOURCE"
                );
                match kind {
                    "file" => assert_eq!(fs::read(&original).unwrap(), b"KEEP"),
                    "dir" => {
                        assert_eq!(fs::read(original.join("keep")).unwrap(), b"KEEP");
                        assert_eq!(fs::read_dir(&original).unwrap().count(), 1);
                    }
                    "empty_dir" => assert_eq!(fs::read_dir(&original).unwrap().count(), 0),
                    "live_link" => assert_eq!(fs::read_link(&original).unwrap(), referent),
                    _ => assert_eq!(fs::read_link(&original).unwrap(), Path::new("missing")),
                }
                assert_eq!(fs::read(&referent).unwrap(), b"REFERENT");
                assert!(!dst.join("missing").exists());
                assert_eq!(fs::read_dir(&dst).unwrap().count(), 2);
                assert!(src.exists());
            }
        }
    }

    #[test]
    fn tk03b_two_copies_compete_for_one_candidate() {
        use std::sync::{Arc, Barrier};
        let f = Fixture::new();
        let dst = f.0.join("dst");
        fs::create_dir(&dst).unwrap();
        let barrier = Arc::new(Barrier::new(2));
        let mut workers = Vec::new();
        for bytes in [b"A", b"B"] {
            let parent = f.0.join(std::str::from_utf8(bytes).unwrap());
            fs::create_dir(&parent).unwrap();
            let src = parent.join("item.txt");
            fs::write(&src, bytes).unwrap();
            let dst = dst.clone();
            let barrier = barrier.clone();
            workers.push(std::thread::spawn(move || {
                let mut first = true;
                copy_into_with(&src, &dst, |s, d| {
                    if first {
                        first = false;
                        barrier.wait();
                    }
                    atomic_rename_no_replace(s, d)
                })
                .unwrap()
            }));
        }
        let mut paths: Vec<_> = workers.into_iter().map(|w| w.join().unwrap()).collect();
        paths.sort();
        paths.dedup();
        assert_eq!(paths.len(), 2);
        let mut contents: Vec<_> = paths.iter().map(|p| fs::read(p).unwrap()).collect();
        contents.sort();
        assert_eq!(contents, vec![b"A".to_vec(), b"B".to_vec()]);
        assert_eq!(fs::read_dir(&dst).unwrap().count(), 2);
    }

    #[test]
    fn tk03b_only_destination_exists_is_retried() {
        for error in [
            AtomicRenameError::Unsupported,
            AtomicRenameError::CrossDevice,
            AtomicRenameError::Io(io::Error::from(io::ErrorKind::PermissionDenied)),
            AtomicRenameError::Io(io::Error::from(io::ErrorKind::NotFound)),
        ] {
            let f = Fixture::new();
            let (src, dst) = f.setup();
            let expected = error.to_string();
            let mut error = Some(error);
            let mut attempts = 0;
            let result = copy_into_with(&src, &dst, |_, _| {
                attempts += 1;
                Err(error.take().unwrap())
            });
            assert!(result.unwrap_err().contains(&expected));
            assert_eq!(attempts, 1);
            assert_eq!(fs::read(&src).unwrap(), b"SOURCE");
            assert_eq!(fs::read_dir(&dst).unwrap().count(), 0);
        }
    }

    #[test]
    fn tk03b_move_unsupported_and_io_have_no_copy_fallback() {
        for error in [
            AtomicRenameError::Unsupported,
            AtomicRenameError::Io(io::Error::from(io::ErrorKind::PermissionDenied)),
            AtomicRenameError::Io(io::Error::from(io::ErrorKind::NotFound)),
        ] {
            let f = Fixture::new();
            let (src, dst) = f.setup();
            let expected = error.to_string();
            let mut error = Some(error);
            let result = move_into_with(
                &src,
                &dst,
                |_, _| Err(error.take().unwrap()),
                |_, _| panic!("must not copy"),
                |_, _| panic!("must not remove"),
                |_| panic!("must not remove"),
            );
            assert!(result.unwrap_err().contains(&expected));
            assert_eq!(fs::read(&src).unwrap(), b"SOURCE");
            assert_eq!(fs::read_dir(&dst).unwrap().count(), 0);
        }
    }

    #[test]
    fn tk03b_cross_device_failed_publication_preserves_source() {
        let f = Fixture::new();
        let (src, dst) = f.setup();
        let result = move_into_with(
            &src,
            &dst,
            force_cross,
            |payload, _| {
                assert_eq!(fs::read(&src).unwrap(), b"SOURCE");
                assert_eq!(fs::read(payload).unwrap(), b"SOURCE");
                Err(AtomicRenameError::Unsupported)
            },
            |_, _| {},
            |path| fs::remove_file(path),
        );
        assert!(result.unwrap_err().contains("unavailable"));
        assert_eq!(fs::read(&src).unwrap(), b"SOURCE");
        assert_eq!(fs::read_dir(&dst).unwrap().count(), 0);
    }

    #[test]
    fn tk03b_move_same_folder_noop_and_descendant_rejection() {
        let f = Fixture::new();
        let (src, _) = f.setup();
        assert_eq!(move_into(&src, &f.0).unwrap(), src);
        assert_eq!(fs::read(&src).unwrap(), b"SOURCE");
        let folder = f.0.join("folder");
        fs::create_dir(&folder).unwrap();
        let child = folder.join("child");
        fs::create_dir(&child).unwrap();
        let alias = f.0.join("alias");
        symlink(&child, &alias).unwrap();
        for dest in [&folder, &child, &alias] {
            assert!(copy_into(&folder, dest).unwrap_err().contains("descendant"));
            assert!(move_into(&folder, dest).unwrap_err().contains("descendant"));
        }
        assert_eq!(fs::read_dir(&folder).unwrap().count(), 1);
        assert_eq!(fs::read_dir(&child).unwrap().count(), 0);
    }

    #[test]
    fn tk03b_same_device_move_preserves_symlink_identity_and_destinations() {
        for link_target in ["../referent", "missing", "dst"] {
            let f = Fixture::new();
            let (src, dst) = f.setup();
            fs::remove_file(&src).unwrap();
            symlink(link_target, &src).unwrap();
            symlink("other-missing", dst.join("item.txt")).unwrap();
            let inode = fs::symlink_metadata(&src).unwrap().ino();
            let published = move_into(&src, &dst).unwrap();
            assert_eq!(published, dst.join("item (copy).txt"));
            assert_eq!(fs::read_link(&published).unwrap(), Path::new(link_target));
            assert_eq!(fs::symlink_metadata(&published).unwrap().ino(), inode);
            assert!(!entry_occupied(&src).unwrap());
            assert_eq!(
                fs::read_link(dst.join("item.txt")).unwrap(),
                Path::new("other-missing")
            );
            assert_eq!(fs::read_dir(&dst).unwrap().count(), 2);
        }
    }

    #[test]
    fn tk03b_move_late_collision_retries_without_overwrite() {
        let f = Fixture::new();
        let (src, dst) = f.setup();
        let mut calls = 0;
        let published = move_into_with(
            &src,
            &dst,
            |s, d| {
                calls += 1;
                if calls == 1 {
                    fs::write(d, b"KEEP").unwrap();
                }
                atomic_rename_no_replace(s, d)
            },
            |_, _| panic!("must not copy"),
            |_, _| {},
            |_| panic!("must not remove"),
        )
        .unwrap();
        assert_eq!(calls, 2);
        assert_eq!(fs::read(dst.join("item.txt")).unwrap(), b"KEEP");
        assert_eq!(fs::read(published).unwrap(), b"SOURCE");
        assert!(!entry_occupied(&src).unwrap());
    }

    #[test]
    fn tk03b_move_exhaustion_preserves_source_and_all_destinations() {
        let f = Fixture::new();
        let (src, dst) = f.setup();
        for i in 0..=999 {
            fs::write(candidate_path(&dst.join("item.txt"), i), b"KEEP").unwrap();
        }
        fs::write(dst.join("item_dup.txt"), b"UNRELATED").unwrap();
        assert!(move_into(&src, &dst).unwrap_err().contains("exhausted"));
        assert_eq!(fs::read(&src).unwrap(), b"SOURCE");
        for i in 0..=999 {
            assert_eq!(
                fs::read(candidate_path(&dst.join("item.txt"), i)).unwrap(),
                b"KEEP"
            );
        }
        assert_eq!(fs::read(dst.join("item_dup.txt")).unwrap(), b"UNRELATED");
        assert_eq!(fs::read_dir(&dst).unwrap().count(), 1001);
    }

    #[test]
    fn tk03b_missing_source_and_invalid_destination_do_not_stage() {
        let f = Fixture::new();
        let (src, dst) = f.setup();
        for moving in [false, true] {
            let op = if moving { move_into } else { copy_into };
            assert!(op(&f.0.join("missing"), &dst).is_err());
            assert!(op(&src, &src).is_err());
            assert_eq!(fs::read(&src).unwrap(), b"SOURCE");
            assert_eq!(fs::read_dir(&dst).unwrap().count(), 0);
        }
    }

    #[test]
    fn tk03b_stage_is_private_and_non_collision_after_collision_stops() {
        let f = Fixture::new();
        let (src, dst) = f.setup();
        let mut attempts = 0;
        let result = copy_into_with(&src, &dst, |payload, target| {
            attempts += 1;
            assert_eq!(
                fs::metadata(payload.parent().unwrap())
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o700
            );
            if attempts == 1 {
                fs::write(target, b"KEEP").unwrap();
                atomic_rename_no_replace(payload, target)
            } else {
                Err(AtomicRenameError::Unsupported)
            }
        });
        assert!(result.unwrap_err().contains("unavailable"));
        assert_eq!(attempts, 2);
        assert_eq!(fs::read(dst.join("item.txt")).unwrap(), b"KEEP");
        assert_eq!(fs::read(&src).unwrap(), b"SOURCE");
        assert_eq!(fs::read_dir(&dst).unwrap().count(), 1);
    }

    #[test]
    fn tk03b_candidate_sequence_is_bounded_and_lossless() {
        use std::os::unix::ffi::{OsStrExt, OsStringExt};
        let name = std::ffi::OsString::from_vec(b"bad\xff.txt".to_vec());
        let target = Path::new("/tmp").join(&name);
        assert_eq!(
            candidate_path(&target, 1).file_name().unwrap().as_bytes(),
            b"bad\xff (copy).txt"
        );
        let mut count = 0;
        let error = publish_candidates(Path::new("unused"), &target, |_, dst| {
            assert_eq!(dst, candidate_path(&target, count));
            count += 1;
            Err(AtomicRenameError::DestinationExists)
        })
        .unwrap_err();
        assert_eq!(count, 1000);
        assert!(error.to_string().contains("exhausted"));
    }

    #[test]
    fn tk03b_cleanup_preserves_unknown_entry_and_recreated_payload() {
        for publish in [false, true] {
            let f = Fixture::new();
            let (src, dst) = f.setup();
            let mut leftover = None;
            let result = copy_into_with(&src, &dst, |payload, target| {
                if publish {
                    atomic_rename_no_replace(payload, target)?;
                    fs::write(payload, b"UNRELATED").unwrap();
                    leftover = Some(payload.to_path_buf());
                    Ok(())
                } else {
                    let other = payload.parent().unwrap().join("unrelated");
                    fs::write(&other, b"UNRELATED").unwrap();
                    leftover = Some(other);
                    Err(AtomicRenameError::Unsupported)
                }
            });
            let error = result.unwrap_err();
            assert!(error.contains("retained for recovery"));
            if publish {
                assert!(error.contains("Copy published at"));
                assert_eq!(fs::read(dst.join("item.txt")).unwrap(), b"SOURCE");
            } else {
                assert!(!entry_occupied(&dst.join("item.txt")).unwrap());
            }
            assert_eq!(fs::read(leftover.unwrap()).unwrap(), b"UNRELATED");
            assert_eq!(fs::read(&src).unwrap(), b"SOURCE");
        }
    }

    #[test]
    fn tk03b_cleanup_refuses_substituted_wrapper() {
        let f = Fixture::new();
        let (src, dst) = f.setup();
        let elsewhere = f.0.join("original-wrapper");
        let mut replacement = None;
        let result = copy_into_with(&src, &dst, |payload, _| {
            let root = payload.parent().unwrap();
            fs::rename(root, &elsewhere).unwrap();
            fs::create_dir(root).unwrap();
            let path = root.join("payload");
            fs::write(&path, b"UNRELATED").unwrap();
            replacement = Some(path);
            Err(AtomicRenameError::Unsupported)
        });
        assert!(result.unwrap_err().contains("retained"));
        assert_eq!(fs::read(replacement.unwrap()).unwrap(), b"UNRELATED");
        assert_eq!(fs::read(elsewhere.join("payload")).unwrap(), b"SOURCE");
        assert_eq!(fs::read(&src).unwrap(), b"SOURCE");
    }

    #[test]
    fn tk03b_partial_copy_failure_cleans_only_owned_payload() {
        use std::os::unix::net::UnixListener;
        let f = Fixture::new();
        let (_, dst) = f.setup();
        let src = f.0.join("folder");
        fs::create_dir(&src).unwrap();
        fs::write(src.join("file"), b"SOURCE").unwrap();
        let _socket = UnixListener::bind(src.join("socket")).unwrap();
        assert!(copy_into(&src, &dst)
            .unwrap_err()
            .contains("Unsupported source entry"));
        assert_eq!(fs::read(src.join("file")).unwrap(), b"SOURCE");
        assert!(fs::symlink_metadata(src.join("socket"))
            .unwrap()
            .file_type()
            .is_socket());
        assert_eq!(fs::read_dir(&dst).unwrap().count(), 0);
    }

    #[test]
    fn tk03b_copy_preserves_file_permissions_and_recursive_links() {
        let f = Fixture::new();
        let (src, dst) = f.setup();
        fs::set_permissions(&src, fs::Permissions::from_mode(0o751)).unwrap();
        let published = copy_into(&src, &dst).unwrap();
        assert_eq!(
            fs::metadata(published).unwrap().permissions().mode() & 0o777,
            0o751
        );
        let dir = f.0.join("folder");
        fs::create_dir(&dir).unwrap();
        symlink("missing", dir.join("dangling")).unwrap();
        symlink(".", dir.join("cycle")).unwrap();
        let result = copy_into(&dir, &dst).unwrap();
        assert_eq!(
            fs::read_link(result.join("dangling")).unwrap(),
            Path::new("missing")
        );
        assert_eq!(fs::read_link(result.join("cycle")).unwrap(), Path::new("."));
        assert_eq!(fs::read_dir(result).unwrap().count(), 2);
    }

    #[test]
    fn tk03b_source_removal_failure_retains_published_destination() {
        let f = Fixture::new();
        let (src, dst) = f.setup();
        let result = move_into_with(
            &src,
            &dst,
            force_cross,
            atomic_rename_no_replace,
            |_, published| assert_eq!(fs::read(published).unwrap(), b"SOURCE"),
            |_| Err(io::Error::from(io::ErrorKind::PermissionDenied)),
        );
        let error = result.unwrap_err();
        assert!(error.contains("source removal failed"));
        assert!(error.contains(dst.join("item.txt").to_str().unwrap()));
        assert_eq!(fs::read(&src).unwrap(), b"SOURCE");
        assert_eq!(fs::read(dst.join("item.txt")).unwrap(), b"SOURCE");
        assert_eq!(fs::read_dir(&dst).unwrap().count(), 1);
    }

    #[test]
    fn tk03b_modified_or_replaced_source_is_retained_after_publication() {
        for replace in [false, true] {
            let f = Fixture::new();
            let (src, dst) = f.setup();
            let result = move_into_with(
                &src,
                &dst,
                force_cross,
                atomic_rename_no_replace,
                |source, _| {
                    if replace {
                        fs::rename(source, f.0.join("old-source")).unwrap();
                    }
                    fs::write(source, b"NEWNEW").unwrap();
                },
                |path| fs::remove_file(path),
            );
            assert!(result.unwrap_err().contains("source changed"));
            assert_eq!(fs::read(&src).unwrap(), b"NEWNEW");
            assert_eq!(fs::read(dst.join("item.txt")).unwrap(), b"SOURCE");
        }
    }

    #[test]
    fn tk03b_directory_move_preserves_newly_added_source_data() {
        let f = Fixture::new();
        let (_, dst) = f.setup();
        let src = f.0.join("folder");
        fs::create_dir(&src).unwrap();
        fs::write(src.join("original"), b"ORIGINAL").unwrap();
        let result = move_into_with(
            &src,
            &dst,
            force_cross,
            atomic_rename_no_replace,
            |source, published| {
                assert_eq!(fs::read(published.join("original")).unwrap(), b"ORIGINAL");
                fs::write(source.join("new-data"), b"NEW DATA").unwrap();
            },
            |_| panic!("Pass 1 must abort before deleting any source entry"),
        );
        let error = result.unwrap_err();
        assert!(error.contains("source"));
        assert!(error.contains("retained"));
        assert!(!error.contains("partially removed"));
        assert_eq!(fs::read(src.join("original")).unwrap(), b"ORIGINAL");
        assert_eq!(fs::read(src.join("new-data")).unwrap(), b"NEW DATA");
        assert_eq!(fs::read(dst.join("folder/original")).unwrap(), b"ORIGINAL");
        assert!(!dst.join("folder/new-data").exists());
        assert_eq!(fs::read_dir(&dst).unwrap().count(), 1);
    }

    #[test]
    fn tk03b_directory_move_mutation_between_passes_and_during_pass2() {
        // Case 1: new file arrives between Pass 1 and Pass 2 -> original is unlinked,
        // non-recursive remove_dir refuses nonempty dir, new-data is preserved, and
        // error honestly reports partial removal.
        {
            let f = Fixture::new();
            let (_, dst) = f.setup();
            let src = f.0.join("folder");
            fs::create_dir(&src).unwrap();
            fs::write(src.join("original"), b"ORIGINAL").unwrap();
            let result = move_into_with_hooks(
                &src,
                &dst,
                force_cross,
                atomic_rename_no_replace,
                |_, _| {},
                |source, _| fs::write(source.join("late-new"), b"LATE").unwrap(),
                |_| {},
                |path, _| fs::remove_file(path),
                |path| fs::remove_dir(path),
            );
            let error = result.unwrap_err();
            assert!(
                error.contains("partially removed; remaining entries retained"),
                "expected partial removal message, got: {error}"
            );
            assert!(!src.join("original").exists());
            assert_eq!(fs::read(src.join("late-new")).unwrap(), b"LATE");
            assert_eq!(fs::read(dst.join("folder/original")).unwrap(), b"ORIGINAL");
        }

        // Case 2: file `a` is mutated during Pass 2 after `b` has already been removed.
        {
            let f = Fixture::new();
            let (_, dst) = f.setup();
            let src = f.0.join("folder");
            fs::create_dir(&src).unwrap();
            fs::write(src.join("a"), b"A").unwrap();
            fs::write(src.join("b"), b"B").unwrap();
            let target_a = src.join("a");
            let result = move_into_with_hooks(
                &src,
                &dst,
                force_cross,
                atomic_rename_no_replace,
                |_, _| {},
                |_, _| {},
                |path| {
                    if path == target_a {
                        fs::write(&target_a, b"A_MODIFIED_LONGER").unwrap();
                    }
                },
                |path, _| fs::remove_file(path),
                |path| fs::remove_dir(path),
            );
            let error = result.unwrap_err();
            assert!(
                error.contains("partially removed; remaining entries retained"),
                "expected partial removal message, got: {error}"
            );
            assert!(!src.join("b").exists());
            assert_eq!(fs::read(&target_a).unwrap(), b"A_MODIFIED_LONGER");
            assert_eq!(fs::read(dst.join("folder/a")).unwrap(), b"A");
            assert_eq!(fs::read(dst.join("folder/b")).unwrap(), b"B");
        }

        // Case 3: ancestor directory is substituted during Pass 2 before child unlink.
        {
            let f = Fixture::new();
            let (_, dst) = f.setup();
            let src = f.0.join("folder");
            let sub = src.join("sub");
            fs::create_dir_all(&sub).unwrap();
            let child = sub.join("leaf");
            fs::write(&child, b"LEAF").unwrap();
            let parked = f.0.join("parked-sub");
            let mut substituted = false;
            let result = move_into_with_hooks(
                &src,
                &dst,
                force_cross,
                atomic_rename_no_replace,
                |_, _| {},
                |_, _| {},
                |path| {
                    if path == child && !substituted {
                        substituted = true;
                        fs::rename(&sub, &parked).unwrap();
                        fs::create_dir(&sub).unwrap();
                        fs::write(sub.join("leaf"), b"UNRELATED_LEAF").unwrap();
                    }
                },
                |path, _| fs::remove_file(path),
                |path| fs::remove_dir(path),
            );
            let error = result.unwrap_err();
            assert!(
                error.contains("source ancestor changed before removal"),
                "expected ancestor change error, got: {error}"
            );
            assert!(!error.contains("partially removed"));
            assert_eq!(fs::read(sub.join("leaf")).unwrap(), b"UNRELATED_LEAF");
            assert_eq!(fs::read(parked.join("leaf")).unwrap(), b"LEAF");
            assert_eq!(fs::read(dst.join("folder/sub/leaf")).unwrap(), b"LEAF");
        }
    }

    #[test]
    fn tk03b_directory_move_hardlinks_conservatively_retain_shared_inode() {
        let f = Fixture::new();
        let (_, dst) = f.setup();
        let src = f.0.join("folder");
        fs::create_dir(&src).unwrap();
        let link1 = src.join("link1");
        let link2 = src.join("link2");
        fs::write(&link1, b"SHARED").unwrap();
        fs::hard_link(&link1, &link2).unwrap();
        let result = move_into_with(
            &src,
            &dst,
            force_cross,
            atomic_rename_no_replace,
            |_, _| {},
            |path| fs::remove_file(path),
        );
        // Unlinking the first hardlink updates shared inode ctime/nlink; Pass 2
        // conservatively retains the remaining hardlink instead of weakening file checks.
        let error = result.unwrap_err();
        assert!(
            error.contains("partially removed; remaining entries retained"),
            "expected conservative partial retention on hardlink ctime change, got: {error}"
        );
        assert_eq!(fs::read(dst.join("folder/link1")).unwrap(), b"SHARED");
        assert_eq!(fs::read(dst.join("folder/link2")).unwrap(), b"SHARED");
        assert_eq!(fs::read(&link1).unwrap(), b"SHARED");
        assert!(!link2.exists());
    }

    #[test]
    fn tk03b_trailing_separators_and_ambiguous_dot_paths() {
        let f = Fixture::new();
        let (file, dst) = f.setup();
        let dir = f.0.join("real_dir");
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("inside"), b"INSIDE").unwrap();
        let dir_link = f.0.join("dir_link");
        symlink(&dir, &dir_link).unwrap();

        // Real directory with trailing slash is normalized and works.
        let dir_with_slash = PathBuf::from(format!("{}/", dir.display()));
        let copied_dir = copy_into(&dir_with_slash, &dst).unwrap();
        assert_eq!(copied_dir, dst.join("real_dir"));
        assert_eq!(fs::read(copied_dir.join("inside")).unwrap(), b"INSIDE");

        // Symlink-to-directory or regular file with trailing slash is rejected explicitly.
        let link_with_slash = PathBuf::from(format!("{}/", dir_link.display()));
        let file_with_slash = PathBuf::from(format!("{}/", file.display()));
        for bad in [
            link_with_slash,
            file_with_slash,
            dir.join("."),
            dir.join(".."),
            PathBuf::from("."),
            PathBuf::from(".."),
            PathBuf::from("/"),
        ] {
            assert!(
                copy_into(&bad, &dst).is_err(),
                "copy_into should reject ambiguous/invalid path {}",
                bad.display()
            );
            assert!(
                move_into(&bad, &dst).is_err(),
                "move_into should reject ambiguous/invalid path {}",
                bad.display()
            );
        }
        // Link and original directory untouched.
        assert_eq!(fs::read_link(&dir_link).unwrap(), dir);
        assert_eq!(fs::read(dir.join("inside")).unwrap(), b"INSIDE");
        assert_eq!(fs::read_dir(&dst).unwrap().count(), 1);
    }

    #[test]
    fn tk03b_source_replaced_before_open_or_mutated_during_copy_fails() {
        // Replace regular file between symlink_metadata and open.
        {
            let f = Fixture::new();
            let (src, dst) = f.setup();
            let replacement = f.0.join("other");
            fs::write(&replacement, b"DIFFERENT_CONTENT").unwrap();
            let result = copy_into_with_manifest(
                &src,
                &dst,
                atomic_rename_no_replace,
                |p| {
                    fs::rename(&replacement, p).unwrap();
                },
                |_| {},
            );
            assert!(result.unwrap_err().contains("Source changed before copying"));
            assert_eq!(fs::read_dir(&dst).unwrap().count(), 0);
            assert_eq!(fs::read(&src).unwrap(), b"DIFFERENT_CONTENT");
        }

        // Mutate regular file while copying.
        {
            let f = Fixture::new();
            let (src, dst) = f.setup();
            let result = copy_into_with_manifest(
                &src,
                &dst,
                atomic_rename_no_replace,
                |_| {},
                |p| {
                    fs::write(p, b"MUTATED_DURING_COPY").unwrap();
                },
            );
            assert!(result.unwrap_err().contains("Source changed while copying"));
            assert_eq!(fs::read_dir(&dst).unwrap().count(), 0);
            assert_eq!(fs::read(&src).unwrap(), b"MUTATED_DURING_COPY");
        }
    }

    #[test]
    fn tk03b_permissions_readonly_sources_and_unreadable_entries() {
        let f = Fixture::new();
        let (src, dst) = f.setup();

        // Read-only file copies, preserves 0o444, and cleans up cleanly on publish failure.
        fs::set_permissions(&src, fs::Permissions::from_mode(0o444)).unwrap();
        let copied = copy_into(&src, &dst).unwrap();
        assert_eq!(fs::metadata(&copied).unwrap().permissions().mode() & 0o777, 0o444);
        let failed = copy_into_with(&src, &dst, |_, _| Err(AtomicRenameError::Unsupported));
        assert!(failed.unwrap_err().contains("unavailable"));
        assert_eq!(fs::read_dir(&dst).unwrap().count(), 1);

        // Read-only directory (0o555) copies cleanly without locking out staging dir.
        let ro_dir = f.0.join("ro_dir");
        fs::create_dir(&ro_dir).unwrap();
        fs::write(ro_dir.join("inside"), b"RO").unwrap();
        fs::set_permissions(&ro_dir, fs::Permissions::from_mode(0o555)).unwrap();
        let copied_dir = copy_into(&ro_dir, &dst).unwrap();
        assert_eq!(fs::read(copied_dir.join("inside")).unwrap(), b"RO");

        // Cross-device move of read-only directory publishes destination and retains
        // untouched source when unlinking inside the read-only dir is denied (non-root).
        if unsafe { libc::geteuid() } != 0 {
            let err = move_into_with(
                &ro_dir,
                &dst,
                force_cross,
                atomic_rename_no_replace,
                |_, _| {},
                |path| fs::remove_file(path),
            )
            .unwrap_err();
            assert!(err.contains("retained"));
            assert!(!err.contains("partially removed"));
            assert_eq!(fs::read(ro_dir.join("inside")).unwrap(), b"RO");
            assert_eq!(fs::read(dst.join("ro_dir (copy)/inside")).unwrap(), b"RO");

            // Unreadable file fails cleanly with staging removed.
            let unreadable = f.0.join("secret");
            fs::write(&unreadable, b"SECRET").unwrap();
            fs::set_permissions(&unreadable, fs::Permissions::from_mode(0o000)).unwrap();
            assert!(copy_into(&unreadable, &dst).is_err());
            fs::set_permissions(&unreadable, fs::Permissions::from_mode(0o600)).unwrap();
        }
        // Restore writable perms so Fixture Drop cleans up cleanly.
        fs::set_permissions(&ro_dir, fs::Permissions::from_mode(0o700)).unwrap();
        fs::set_permissions(&src, fs::Permissions::from_mode(0o600)).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn tk03b_real_cross_device_files_links_directories_and_collisions() {
        let f = Fixture::new();
        let shm = Path::new("/dev/shm");
        let meta = match fs::metadata(shm) {
            Ok(m) => m,
            Err(e) => {
                eprintln!("SKIP: /dev/shm unavailable: {e}");
                return;
            }
        };
        if fs::metadata(&f.0).unwrap().dev() == meta.dev() {
            eprintln!("SKIP: same device");
            return;
        }
        let other = Fixture::at(shm);
        eprintln!(
            "TK03B real EXDEV: src dev={}, dst dev={}",
            fs::metadata(&f.0).unwrap().dev(),
            meta.dev()
        );

        // Regular file cross-device move with pre-occupied original + dangling link suffix.
        let file = f.0.join("file.txt");
        fs::write(&file, b"SOURCE").unwrap();
        fs::write(other.0.join("file.txt"), b"KEEP_ORIG").unwrap();
        symlink("missing", other.0.join("file (copy).txt")).unwrap();
        let result = move_into(&file, &other.0).unwrap();
        assert_eq!(result, other.0.join("file (copy 2).txt"));
        assert_eq!(fs::read(&result).unwrap(), b"SOURCE");
        assert!(!file.exists());
        assert_eq!(fs::read(other.0.join("file.txt")).unwrap(), b"KEEP_ORIG");
        assert_eq!(
            fs::read_link(other.0.join("file (copy).txt")).unwrap(),
            Path::new("missing")
        );

        // Live, dangling, and directory symlinks cross-device move.
        let referent = f.0.join("referent");
        fs::write(&referent, b"KEEP").unwrap();
        for (name, target) in [
            ("live", referent.clone()),
            ("dangling", PathBuf::from("missing")),
            ("dirlink", f.0.clone()),
        ] {
            let link = f.0.join(name);
            symlink(&target, &link).unwrap();
            let result = move_into(&link, &other.0).unwrap();
            assert_eq!(fs::read_link(result).unwrap(), target);
            assert!(!entry_occupied(&link).unwrap());
        }
        assert_eq!(fs::read(&referent).unwrap(), b"KEEP");

        // Nested directory cross-device move with files, empty subdir, and dangling symlink.
        let dir = f.0.join("folder");
        fs::create_dir_all(dir.join("nested/empty")).unwrap();
        fs::write(dir.join("top.txt"), b"TOP").unwrap();
        fs::write(dir.join("nested/child.txt"), b"CHILD").unwrap();
        symlink("missing-target", dir.join("nested/dangling")).unwrap();
        let moved_dir = move_into(&dir, &other.0).unwrap();
        assert_eq!(moved_dir, other.0.join("folder"));
        assert!(!entry_occupied(&dir).unwrap());
        assert_eq!(fs::read(moved_dir.join("top.txt")).unwrap(), b"TOP");
        assert_eq!(fs::read(moved_dir.join("nested/child.txt")).unwrap(), b"CHILD");
        assert!(moved_dir.join("nested/empty").is_dir());
        assert_eq!(
            fs::read_link(moved_dir.join("nested/dangling")).unwrap(),
            Path::new("missing-target")
        );

        // Cross-device exhaustion preserves source and all occupied destinations.
        let exh_dir = Fixture::at(shm);
        let exh_src = f.0.join("full.txt");
        fs::write(&exh_src, b"EXH_SRC").unwrap();
        for i in 0..=999 {
            fs::write(candidate_path(&exh_dir.0.join("full.txt"), i), b"OCC").unwrap();
        }
        let err = move_into(&exh_src, &exh_dir.0).unwrap_err();
        assert!(err.contains("exhausted"));
        assert_eq!(fs::read(&exh_src).unwrap(), b"EXH_SRC");
        assert_eq!(fs::read_dir(&exh_dir.0).unwrap().count(), 1000);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn tk03b_linux_shared_mmap_overwrite_without_metadata_change_retains_source() {
        use std::os::fd::AsRawFd;

        struct MmapGuard {
            ptr: *mut libc::c_void,
            len: usize,
        }
        impl Drop for MmapGuard {
            fn drop(&mut self) {
                unsafe {
                    let _ = libc::munmap(self.ptr, self.len);
                }
            }
        }

        let f = Fixture::new();
        let (src, dst) = f.setup();
        fs::write(&src, b"ORIG01").unwrap();

        let file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&src)
            .unwrap();
        let len = 6usize;
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                file.as_raw_fd(),
                0,
            )
        };
        assert_ne!(ptr, libc::MAP_FAILED, "mmap failed: {}", io::Error::last_os_error());
        let guard = MmapGuard { ptr, len };

        // Dirty the writable shared page BEFORE copying so subsequent mapped stores
        // need not fault or advance file timestamps.
        unsafe {
            std::ptr::copy_nonoverlapping(b"ORIG01".as_ptr(), guard.ptr as *mut u8, len);
        }
        let meta_before = EntryIdentity::from_path(&src).unwrap();

        let result = move_into_with(
            &src,
            &dst,
            force_cross,
            atomic_rename_no_replace,
            |source, published| {
                assert_eq!(fs::read(published).unwrap(), b"ORIG01");
                unsafe {
                    std::ptr::copy_nonoverlapping(b"MOD999".as_ptr(), guard.ptr as *mut u8, len);
                }
                let meta_after = EntryIdentity::from_path(source).unwrap();
                assert!(
                    meta_before.unchanged_entry(&meta_after),
                    "test requires mapped overwrite to leave compared metadata unchanged"
                );
            },
            |_| panic!("Pass 1 content verification must retain mapped-overwritten source"),
        );

        let err = result.unwrap_err();
        assert!(err.contains("Destination published at"), "got: {err}");
        assert!(err.contains("retained"), "got: {err}");
        assert!(err.contains("content changed"), "got: {err}");
        assert!(!err.contains("partially removed"), "got: {err}");

        drop(guard);
        drop(file);
        assert_eq!(fs::read(&src).unwrap(), b"MOD999");
        assert_eq!(fs::read(dst.join("item.txt")).unwrap(), b"ORIG01");
    }
}

#[cfg(all(test, windows))]
mod windows_transfer_tests {
    use super::*;
    use std::io::{Seek, SeekFrom, Write};
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    };

    struct Fixture(PathBuf);
    impl Fixture {
        fn new() -> Self {
            let root =
                std::env::temp_dir().join(format!("cove_tk03b_win_{}", uuid::Uuid::new_v4()));
            fs::create_dir(&root).unwrap();
            Self(root)
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    // RELEASE-06 fixtures exercise the public copy route and private staging boundary.
    fn tk03b_stream(path: &Path, name: &str) -> PathBuf {
        let mut stream = path.as_os_str().to_os_string();
        stream.push(format!(":{name}"));
        PathBuf::from(stream)
    }

    fn tk03b_large_stream() -> Vec<u8> {
        (0..(224 * 1024 + 37)).map(|i| (i % 251) as u8).collect()
    }

    fn tk03b_assert_stream(path: &Path, name: &str, expected: &[u8]) {
        let bytes = fs::read(tk03b_stream(path, name));
        assert!(bytes.is_ok(), "missing named stream {name} on {}: {:?}",
            path.display(), bytes.as_ref().err());
        assert_eq!(bytes.unwrap(), expected, "named stream {name}: {}", path.display());
    }

    fn tk03b_set_attributes(path: &Path, attributes: u32) -> io::Result<()> {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Storage::FileSystem::SetFileAttributesW;
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
        // SAFETY: wide is a live, NUL-terminated fixture path for this call.
        if unsafe { SetFileAttributesW(wide.as_ptr(), attributes) } == 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }

    fn tk03b_attributes(path: &Path) -> u32 {
        use std::os::windows::fs::MetadataExt;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_ATTRIBUTE_ARCHIVE, FILE_ATTRIBUTE_HIDDEN,
            FILE_ATTRIBUTE_READONLY, FILE_ATTRIBUTE_SYSTEM,
        };
        fs::metadata(path).unwrap().file_attributes()
            & (FILE_ATTRIBUTE_ARCHIVE | FILE_ATTRIBUTE_HIDDEN
                | FILE_ATTRIBUTE_READONLY | FILE_ATTRIBUTE_SYSTEM)
    }

    fn tk03b_set_old_mtime(path: &Path) {
        let old = std::time::UNIX_EPOCH
            + std::time::Duration::new(946_684_800, 123_456_700);
        let file = fs::OpenOptions::new().write(true).open(path).unwrap();
        file.set_times(fs::FileTimes::new().set_modified(old)).unwrap();
        drop(file);
        assert_eq!(fs::metadata(path).unwrap().modified().unwrap(), old,
            "fixture must retain exact 100ns timestamp");
    }

    fn tk03b_decorate(path: &Path) {
        fs::write(path, b"DEFAULT STREAM").unwrap();
        fs::write(tk03b_stream(path, "empty"), b"").unwrap();
        fs::write(tk03b_stream(path, "large"), tk03b_large_stream()).unwrap();
        tk03b_assert_stream(path, "empty", b"");
        tk03b_assert_stream(path, "large", &tk03b_large_stream());
        tk03b_set_old_mtime(path);
    }

    fn tk03b_assert_no_entries(path: &Path) {
        let entries: Vec<_> = fs::read_dir(path).unwrap()
            .map(|e| e.unwrap().file_name()).collect();
        assert!(entries.is_empty(), "unexpected published/staging entries: {entries:?}");
    }

    #[test]
    fn tk03b_windows_t1_named_streams() {
        let f = Fixture::new();
        let src = f.0.join("streams.txt");
        let dst = f.0.join("dst");
        fs::create_dir(&dst).unwrap();
        tk03b_decorate(&src);
        let copied = copy_into(&src, &dst).unwrap();
        assert_eq!(fs::read(&copied).unwrap(), fs::read(&src).unwrap());
        tk03b_assert_stream(&copied, "empty", b"");
        tk03b_assert_stream(&copied, "large", &tk03b_large_stream());
    }

    #[test]
    fn tk03b_windows_t2_exact_last_write_time() {
        let f = Fixture::new();
        let src = f.0.join("time.txt");
        let dst = f.0.join("dst");
        fs::create_dir(&dst).unwrap();
        fs::write(&src, b"OLD").unwrap();
        tk03b_set_old_mtime(&src);
        let expected = fs::metadata(&src).unwrap().modified().unwrap();
        let copied = copy_into(&src, &dst).unwrap();
        assert_eq!(fs::metadata(copied).unwrap().modified().unwrap(), expected,
            "copy must preserve exact last-write time");
    }

    #[test]
    fn tk03b_windows_t3_attributes_and_readonly_cleanup() {
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_ATTRIBUTE_ARCHIVE as A, FILE_ATTRIBUTE_HIDDEN as H,
            FILE_ATTRIBUTE_READONLY as R, FILE_ATTRIBUTE_SYSTEM as S,
            FILE_ATTRIBUTE_NORMAL,
        };
        let f = Fixture::new();
        let dst = f.0.join("dst");
        fs::create_dir(&dst).unwrap();
        for (index, attributes) in [H, R, A, H | R | A, S | A].into_iter().enumerate() {
            let src = f.0.join(format!("attrs-{index}.txt"));
            fs::write(&src, b"ATTRIBUTES").unwrap();
            if let Err(error) = tk03b_set_attributes(&src, attributes) {
                if attributes & S != 0 {
                    eprintln!("SKIP SYSTEM attribute variant: host refused SetFileAttributesW: {error}");
                    continue;
                }
                panic!("attribute fixture failed: {error}");
            }
            assert_eq!(tk03b_attributes(&src), attributes, "attribute fixture");
            let copied = copy_into(&src, &dst).unwrap();
            // CopyFileExW always sets ARCHIVE on a new destination.
            let expected = (tk03b_attributes(&src) & (R | H | S)) | A;
            assert_eq!(tk03b_attributes(&copied), expected, "copied attribute mask");
            assert_eq!(fs::read(&copied).unwrap(), b"ATTRIBUTES");
            if attributes & R != 0 {
                let error = copy_into_with(&src, &dst, |_, _| {
                    Err(AtomicRenameError::Unsupported)
                }).unwrap_err();
                assert!(error.contains("unavailable"), "{error}");
                assert_eq!(fs::read(&copied).unwrap(), b"ATTRIBUTES");
                assert_eq!(tk03b_attributes(&copied), expected);
                assert!(!fs::read_dir(&dst).unwrap().any(|e|
                    e.unwrap().file_name().to_string_lossy().starts_with(".__cove_copy_")));
            }
            tk03b_set_attributes(&src, FILE_ATTRIBUTE_NORMAL).unwrap();
            tk03b_set_attributes(&copied, FILE_ATTRIBUTE_NORMAL).unwrap();
        }
    }

    fn tk03b_tree(root: &Path) -> Vec<(PathBuf, bool)> {
        fn visit(root: &Path, dir: &Path, entries: &mut Vec<(PathBuf, bool)>) {
            for entry in fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                let is_dir = path.is_dir();
                entries.push((path.strip_prefix(root).unwrap().to_path_buf(), is_dir));
                if is_dir { visit(root, &path, entries); }
            }
        }
        let mut entries = Vec::new();
        visit(root, root, &mut entries);
        entries.sort();
        entries
    }

    #[test]
    fn tk03b_windows_t4_recursive_file_integrity() {
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_ATTRIBUTE_ARCHIVE, FILE_ATTRIBUTE_HIDDEN,
            FILE_ATTRIBUTE_READONLY, FILE_ATTRIBUTE_SYSTEM,
        };
        let f = Fixture::new();
        let src = f.0.join("tree");
        let dst = f.0.join("dst");
        fs::create_dir_all(src.join("nested/deeper")).unwrap();
        fs::create_dir(src.join("empty")).unwrap();
        fs::create_dir(&dst).unwrap();
        let names = ["plain.txt", "nested/hidden.txt", "nested/deeper/readonly.txt"];
        for (index, name) in names.iter().enumerate() {
            let path = src.join(name);
            let bytes = format!("distinct default stream {index}");
            let tag = format!("distinct named stream {index}");
            let large: Vec<u8> = (0..(224 * 1024 + 37))
                .map(|i| ((i + index) % 251) as u8).collect();
            fs::write(&path, bytes.as_bytes()).unwrap();
            fs::write(tk03b_stream(&path, "tag"), tag.as_bytes()).unwrap();
            fs::write(tk03b_stream(&path, "large"), &large).unwrap();
            let old = std::time::UNIX_EPOCH
                + std::time::Duration::new(946_684_800 + index as u64, 123_456_700);
            let file = fs::OpenOptions::new().write(true).open(&path).unwrap();
            file.set_times(fs::FileTimes::new().set_modified(old)).unwrap();
            drop(file);
            assert_eq!(fs::read(&path).unwrap(), bytes.as_bytes(), "default fixture");
            tk03b_assert_stream(&path, "tag", tag.as_bytes());
            tk03b_assert_stream(&path, "large", &large);
            assert_eq!(fs::metadata(&path).unwrap().modified().unwrap(), old, "mtime fixture");
        }
        tk03b_set_attributes(&src.join(names[1]), FILE_ATTRIBUTE_HIDDEN).unwrap();
        tk03b_set_attributes(&src.join(names[2]), FILE_ATTRIBUTE_READONLY).unwrap();
        assert_eq!(tk03b_attributes(&src.join(names[0])), FILE_ATTRIBUTE_ARCHIVE);
        assert_eq!(tk03b_attributes(&src.join(names[1])), FILE_ATTRIBUTE_HIDDEN);
        assert_eq!(tk03b_attributes(&src.join(names[2])), FILE_ATTRIBUTE_READONLY);
        let copied = copy_into(&src, &dst).unwrap();
        assert_eq!(tk03b_tree(&copied), tk03b_tree(&src), "directory structure");
        for name in names {
            let source = src.join(name);
            let target = copied.join(name);
            assert_eq!(fs::read(&target).unwrap(), fs::read(&source).unwrap());
            tk03b_assert_stream(&target, "tag", &fs::read(tk03b_stream(&source, "tag")).unwrap());
            tk03b_assert_stream(&target, "large", &fs::read(tk03b_stream(&source, "large")).unwrap());
            assert_eq!(fs::metadata(&target).unwrap().modified().unwrap(),
                fs::metadata(&source).unwrap().modified().unwrap(), "mtime: {name}");
            // CopyFileExW always sets ARCHIVE on a new destination.
            let expected = (tk03b_attributes(&source)
                & (FILE_ATTRIBUTE_READONLY | FILE_ATTRIBUTE_HIDDEN | FILE_ATTRIBUTE_SYSTEM))
                | FILE_ATTRIBUTE_ARCHIVE;
            assert_eq!(tk03b_attributes(&target), expected, "attributes: {name}");
        }
    }

    #[test]
    fn tk03b_windows_t5_existing_and_late_collisions() {
        for late in [false, true] {
            let f = Fixture::new();
            let src = f.0.join("item.txt");
            let dst = f.0.join("dst");
            fs::create_dir(&dst).unwrap();
            fs::write(&src, b"SOURCE").unwrap();
            let occupant = dst.join("item.txt");
            let create_occupant = || {
                fs::write(&occupant, b"OCCUPANT").unwrap();
                fs::write(tk03b_stream(&occupant, "keep"), b"OCCUPANT ADS").unwrap();
            };
            if !late { create_occupant(); }
            let mut first = true;
            let copied = copy_into_with(&src, &dst, |payload, target| {
                if first && late { create_occupant(); }
                first = false;
                atomic_rename_no_replace(payload, target)
            }).unwrap();
            assert_eq!(copied, dst.join("item (copy).txt"));
            assert_eq!(fs::read(&copied).unwrap(), b"SOURCE");
            assert_eq!(fs::read(&occupant).unwrap(), b"OCCUPANT");
            tk03b_assert_stream(&occupant, "keep", b"OCCUPANT ADS");
            assert_eq!(fs::read_dir(&dst).unwrap().count(), 2);
        }
    }

    #[test]
    fn tk03b_windows_t6a_exclusively_locked_source() {
        let f = Fixture::new();
        let src = f.0.join("locked.txt");
        let dst = f.0.join("dst");
        fs::create_dir(&dst).unwrap();
        fs::write(&src, b"LOCKED").unwrap();
        let lock = fs::OpenOptions::new().read(true).share_mode(0).open(&src).unwrap();
        assert!(copy_into(&src, &dst).is_err());
        tk03b_assert_no_entries(&dst);
        drop(lock);
        assert_eq!(fs::read(&src).unwrap(), b"LOCKED");
    }

    #[test]
    fn tk03b_windows_t6b_mutated_source_cleans_staging() {
        let f = Fixture::new();
        let src = f.0.join("changing.txt");
        let dst = f.0.join("dst");
        fs::create_dir(&dst).unwrap();
        fs::write(&src, b"ORIGINAL").unwrap();
        let mut invoked = false;
        let error = copy_into_with_manifest(&src, &dst, atomic_rename_no_replace,
            |_| {}, |path| {
                invoked = true;
                assert_eq!(fs::read(tk03b_staged_payload(&dst)).unwrap(), b"ORIGINAL",
                    "during_copy_file must observe already-copied original bytes");
                fs::write(path, b"CHANGED AND LONGER").unwrap();
            }).unwrap_err();
        assert!(invoked, "during_copy_file must run after bytes are copied");
        assert!(error.contains("Source changed while copying"), "{error}");
        tk03b_assert_no_entries(&dst);
        assert_eq!(fs::read(&src).unwrap(), b"CHANGED AND LONGER");
    }

    #[test]
    fn tk03b_windows_t6c_missing_source() {
        let f = Fixture::new();
        let dst = f.0.join("dst");
        fs::create_dir(&dst).unwrap();
        assert!(copy_into(&f.0.join("missing.txt"), &dst).is_err());
        tk03b_assert_no_entries(&dst);
    }

    #[test]
    fn tk03b_windows_t6d_existing_staging_target_is_never_owned() {
        let f = Fixture::new();
        let src = f.0.join("source.txt");
        fs::write(&src, b"SOURCE").unwrap();
        let mut stage = CopyStage::create(&f.0).unwrap();
        let existing = stage.root.join("payload");
        fs::write(&existing, b"PREEXISTING").unwrap();
        fs::write(tk03b_stream(&existing, "keep"), b"EXISTING ADS").unwrap();
        let identity = EntryIdentity::from_path(&existing).unwrap();
        let result = stage.copy_entry(&src, &existing, &mut |_| {}, &mut |_| {});
        assert!(result.is_err(), "copy must refuse an existing staging target");
        let owned = stage.owned.contains_key(&existing);
        let cleanup = stage.cleanup();
        assert_eq!(fs::read(&existing).unwrap(), b"PREEXISTING",
            "cleanup must preserve the unowned existing file");
        tk03b_assert_stream(&existing, "keep", b"EXISTING ADS");
        assert!(identity.same_entry(&EntryIdentity::from_path(&existing).unwrap()));
        assert!(!owned, "pre-existing target must never enter staging ownership");
        assert!(cleanup.unwrap_err().contains("retained"));
        fs::remove_file(&existing).unwrap();
        fs::remove_dir(&stage.root).unwrap();
    }

    fn tk03b_staged_payload(destination: &Path) -> PathBuf {
        let stages: Vec<_> = fs::read_dir(destination).unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.file_name().unwrap().to_string_lossy().starts_with(".__cove_copy_"))
            .collect();
        assert_eq!(stages.len(), 1, "fixture must have exactly one private stage");
        stages[0].join("payload")
    }

    fn tk03b_existing_target_variant(kind: &str) {
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_READONLY, FILE_ATTRIBUTE_NORMAL,
        };
        let f = Fixture::new();
        let src = f.0.join("source.txt");
        fs::write(&src, b"SOURCE").unwrap();
        let mut stage = CopyStage::create(&f.0).unwrap();
        let target = stage.root.join("payload");
        let external = f.0.join("external-target.txt");
        match kind {
            "file" | "hidden-readonly" => {
                fs::write(&target, b"OCCUPANT").unwrap();
                fs::write(tk03b_stream(&target, "keep"), b"OCCUPANT ADS").unwrap();
                if kind == "hidden-readonly" {
                    tk03b_set_attributes(&target, FILE_ATTRIBUTE_HIDDEN | FILE_ATTRIBUTE_READONLY).unwrap();
                }
            }
            "empty-directory" => fs::create_dir(&target).unwrap(),
            "nonempty-directory" => {
                fs::create_dir(&target).unwrap();
                fs::write(target.join("child.txt"), b"CHILD").unwrap();
                fs::write(tk03b_stream(&target.join("child.txt"), "keep"), b"CHILD ADS").unwrap();
            }
            "dangling-symlink" => {
                if let Err(error) = std::os::windows::fs::symlink_file(&external, &target) {
                    if error.raw_os_error() == Some(1314) {
                        eprintln!("SKIP dangling-symlink variant: symlink privilege unavailable: {error}");
                        stage.cleanup().unwrap();
                        return;
                    }
                    panic!("dangling-symlink fixture failed: {error}");
                }
                assert!(!external.exists(), "external fixture target must start absent");
                assert_eq!(fs::read_link(&target).unwrap(), external);
            }
            _ => panic!("unknown fixture variant"),
        }
        let before = EntryIdentity::from_path(&target).unwrap();
        let attributes = fs::symlink_metadata(&target).unwrap().permissions();
        let result = stage.copy_entry(&src, &target, &mut |_| {}, &mut |_| {});
        let was_owned = stage.owned.contains_key(&target);
        let cleanup = stage.cleanup();
        assert!(!external.exists(), "copy followed pre-existing dangling symlink and created external target");
        assert!(result.is_err(), "pre-existing {kind} must be refused: {result:?}");
        assert!(fs::symlink_metadata(&target).is_ok(), "cleanup removed pre-existing {kind}");
        assert!(!was_owned, "pre-existing {kind} was recorded as owned");
        let after = EntryIdentity::from_path(&target).unwrap();
        assert!(before.unchanged_entry(&after), "pre-existing {kind} identity/metadata changed");
        assert_eq!(fs::symlink_metadata(&target).unwrap().permissions(), attributes);
        assert!(cleanup.unwrap_err().contains("retained"));
        match kind {
            "file" | "hidden-readonly" => {
                assert_eq!(fs::read(&target).unwrap(), b"OCCUPANT");
                tk03b_assert_stream(&target, "keep", b"OCCUPANT ADS");
                tk03b_set_attributes(&target, FILE_ATTRIBUTE_NORMAL).unwrap();
                fs::remove_file(&target).unwrap();
            }
            "nonempty-directory" => {
                assert_eq!(fs::read(target.join("child.txt")).unwrap(), b"CHILD");
                tk03b_assert_stream(&target.join("child.txt"), "keep", b"CHILD ADS");
                fs::remove_file(target.join("child.txt")).unwrap();
                fs::remove_dir(&target).unwrap();
            }
            "empty-directory" => fs::remove_dir(&target).unwrap(),
            "dangling-symlink" => {
                assert_eq!(fs::read_link(&target).unwrap(), external);
                fs::remove_file(&target).unwrap();
            }
            _ => unreachable!(),
        }
        fs::remove_dir(&stage.root).unwrap();
    }

    #[test]
    fn tk03b_windows_d5a_existing_file() { tk03b_existing_target_variant("file"); }

    #[test]
    fn tk03b_windows_d5a_existing_hidden_readonly() { tk03b_existing_target_variant("hidden-readonly"); }

    #[test]
    fn tk03b_windows_d5a_existing_empty_directory() { tk03b_existing_target_variant("empty-directory"); }

    #[test]
    fn tk03b_windows_d5a_existing_nonempty_directory() { tk03b_existing_target_variant("nonempty-directory"); }

    #[test]
    fn tk03b_windows_d5a_existing_dangling_symlink() { tk03b_existing_target_variant("dangling-symlink"); }

    #[test]
    fn tk03b_windows_d5b_native_existing_file() {
        let f = Fixture::new();
        let src = f.0.join("source.txt");
        let target = f.0.join("occupant.txt");
        fs::write(&src, b"SOURCE").unwrap();
        fs::write(&target, b"OCCUPANT").unwrap();
        fs::write(tk03b_stream(&target, "keep"), b"OCCUPANT ADS").unwrap();
        let before = EntryIdentity::from_path(&target).unwrap();
        let expected = EntryIdentity::from_path(&src).unwrap();
        let native = copy_file_native_windows(&src, &target, &expected);
        assert!(native.created.is_none(), "native collision must not acquire ownership");
        let error = native.result.unwrap_err();
        assert!(matches!(error.raw_os_error(), Some(80) | Some(183)), "native collision: {error}");
        assert_eq!(fs::read(&target).unwrap(), b"OCCUPANT");
        tk03b_assert_stream(&target, "keep", b"OCCUPANT ADS");
        assert!(before.unchanged_entry(&EntryIdentity::from_path(&target).unwrap()));
    }

    #[test]
    fn tk03b_windows_d5c_late_staging_occupant() {
        let f = Fixture::new();
        let src = f.0.join("source.txt");
        fs::write(&src, b"SOURCE").unwrap();
        let mut stage = CopyStage::create(&f.0).unwrap();
        let target = stage.root.join("payload");
        let mut invoked = false;
        let mut occupant_id = None;
        let result = stage.copy_entry(&src, &target, &mut |_| {
            invoked = true;
            assert!(!target.exists(), "race hook must run after the absent-target check");
            fs::write(&target, b"LATE OCCUPANT").unwrap();
            fs::write(tk03b_stream(&target, "keep"), b"LATE ADS").unwrap();
            occupant_id = Some(EntryIdentity::from_path(&target).unwrap());
        }, &mut |_| {});
        let was_owned = stage.owned.contains_key(&target);
        let cleanup = stage.cleanup();
        assert!(invoked);
        assert!(result.is_err(), "native copy must refuse a late staging occupant");
        assert_eq!(fs::read(&target).unwrap(), b"LATE OCCUPANT");
        tk03b_assert_stream(&target, "keep", b"LATE ADS");
        assert!(!was_owned, "late occupant must not be owned");
        assert!(occupant_id.unwrap().unchanged_entry(&EntryIdentity::from_path(&target).unwrap()));
        assert!(cleanup.unwrap_err().contains("retained"));
        fs::remove_file(&target).unwrap();
        fs::remove_dir(&stage.root).unwrap();
    }

    #[test]
    fn tk03b_windows_d5d_source_handle_blocks_rename_and_delete() {
        let f = Fixture::new();
        let src = f.0.join("source.txt");
        let renamed = f.0.join("renamed.txt");
        let dst = f.0.join("dst");
        fs::create_dir(&dst).unwrap();
        fs::write(&src, b"BOUND SOURCE").unwrap();
        let mut invoked = false;
        let result = copy_into_with_manifest(&src, &dst, atomic_rename_no_replace,
            |_| {}, |path| {
                invoked = true;
                let rename_result = fs::rename(path, &renamed);
                if rename_result.is_ok() { fs::rename(&renamed, path).unwrap(); }
                let delete_result = fs::remove_file(path);
                assert!(rename_result.is_err() && delete_result.is_err(),
                    "validated source must reject rename/delete while held: rename={rename_result:?}, delete={delete_result:?}");
                assert_eq!(fs::read(path).unwrap(), b"BOUND SOURCE");
            });
        let (copied, _) = result.unwrap();
        assert!(invoked);
        assert_eq!(fs::read(&copied).unwrap(), b"BOUND SOURCE");
        assert_eq!(fs::read(&src).unwrap(), b"BOUND SOURCE");
        assert!(!renamed.exists());
        assert_eq!(fs::read_dir(&dst).unwrap().count(), 1);
    }

    fn tk03b_junction_source(use_b: bool) -> (Fixture, PathBuf, EntryIdentity) {
        let f = Fixture::new();
        let a = f.0.join("A");
        let b = f.0.join("B");
        fs::create_dir(&a).unwrap();
        fs::create_dir(&b).unwrap();
        fs::write(a.join("file.txt"), b"A BYTES").unwrap();
        fs::write(b.join("file.txt"), b"B BYTES").unwrap();
        let expected = EntryIdentity::from_path(&a.join("file.txt")).unwrap();
        let junction = f.0.join("junction");
        let target = if use_b { &b } else { &a };
        let output = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"]).arg(&junction).arg(target).output().unwrap();
        assert!(output.status.success(), "junction fixture failed: stdout={} stderr={}",
            String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
        let source = junction.join("file.txt");
        assert_eq!(fs::read(&source).unwrap(), if use_b { b"B BYTES" } else { b"A BYTES" });
        (f, source, expected)
    }

    #[test]
    fn tk03b_windows_g1_junction_source_mismatch() {
        let (f, source, expected) = tk03b_junction_source(true);
        let dst = f.0.join("payload");
        let native = copy_file_native_windows(&source, &dst, &expected);
        assert!(native.result.is_err(), "native copy accepted B through junction with A's expected identity");
        assert!(native.source_mismatch, "actual native source mismatch must be reported");
        assert!(native.created.is_some(), "cancelled native copy must capture its created file identity");
        assert!(!dst.exists(), "cancelled source mismatch must delete partial B bytes");
        assert!(native.identity_error.is_none(), "{:?}", native.identity_error);
    }

    #[test]
    fn tk03b_windows_g1_junction_source_matches() {
        let (f, source, expected) = tk03b_junction_source(false);
        let dst = f.0.join("payload");
        let native = copy_file_native_windows(&source, &dst, &expected);
        assert!(native.result.is_ok(), "{:?}", native.result);
        assert!(!native.source_mismatch && !native.dest_mismatch);
        assert!(native.identity_error.is_none(), "{:?}", native.identity_error);
        assert!(native.created.unwrap().same_entry(&EntryIdentity::from_path(&dst).unwrap()));
        assert_eq!(fs::read(&dst).unwrap(), b"A BYTES");
    }

    #[test]
    fn tk03b_windows_g2_dangling_destination_cancelled() {
        let f = Fixture::new();
        let source = f.0.join("source.txt");
        fs::write(&source, b"SOURCE").unwrap();
        let expected = EntryIdentity::from_path(&source).unwrap();
        let external = f.0.join("external.txt");
        let mut stage = CopyStage::create(&f.0).unwrap();
        let dst = stage.root.join("payload");
        if let Err(error) = std::os::windows::fs::symlink_file(&external, &dst) {
            if error.raw_os_error() == Some(1314) {
                eprintln!("SKIP G2 dangling destination: symlink privilege unavailable: {error}");
                stage.cleanup().unwrap();
                return;
            }
            panic!("G2 symlink fixture failed: {error}");
        }
        let link_id = EntryIdentity::from_path(&dst).unwrap();
        assert!(!external.exists());
        let native = copy_file_native_windows(&source, &dst, &expected);
        assert!(native.created.is_some(),
            "ownership must be captured from the native destination handle even when the destination was redirected");
        let created = native.created.as_ref().unwrap();
        assert!(!created.same_entry(&link_id), "native ownership must not be captured from the substituted path");
        stage.record_identity(&dst, created.clone());
        let cleanup = stage.cleanup();
        assert!(native.result.is_err(), "native copy accepted dangling destination and wrote external target");
        assert!(native.dest_mismatch || native.result.is_err());
        assert!(!external.exists(), "cancelled dangling destination left external bytes");
        assert_eq!(fs::read_link(&dst).unwrap(), external);
        assert!(link_id.unchanged_entry(&EntryIdentity::from_path(&dst).unwrap()));
        assert!(cleanup.unwrap_err().contains("retained"));
        fs::remove_file(&dst).unwrap();
        fs::remove_dir(&stage.root).unwrap();
    }

    #[test]
    fn tk03b_windows_g3_verify_destination_identity_and_type() {
        let f = Fixture::new();
        let dst = f.0.join("payload");
        fs::write(&dst, b"X").unwrap();
        let held = fs::File::open(&dst).unwrap();
        let created = EntryIdentity::from_file(&held).unwrap();
        assert!(verify_native_destination(&dst, &created).is_ok(), "unchanged destination rejected");
        fs::remove_file(&dst).unwrap();
        fs::write(&dst, b"DIFFERENT Y").unwrap();
        drop(held);
        assert!(!created.same_entry(&EntryIdentity::from_path(&dst).unwrap()), "replacement fixture reused identity");
        assert!(verify_native_destination(&dst, &created).is_err(), "replacement destination accepted");
        fs::remove_file(&dst).unwrap();
        fs::create_dir(&dst).unwrap();
        assert!(verify_native_destination(&dst, &created).is_err(), "directory destination accepted");
        fs::remove_dir(&dst).unwrap();
        let referent = f.0.join("referent.txt");
        fs::write(&referent, b"REFERENT").unwrap();
        if let Err(error) = std::os::windows::fs::symlink_file(&referent, &dst) {
            if error.raw_os_error() == Some(1314) {
                eprintln!("SKIP G3 reparse variant: symlink privilege unavailable: {error}");
                return;
            }
            panic!("G3 reparse fixture failed: {error}");
        }
        let reparse_id = EntryIdentity::from_path(&dst).unwrap();
        assert!(verify_native_destination(&dst, &reparse_id).is_err(), "reparse destination accepted");
        assert_eq!(fs::read(&referent).unwrap(), b"REFERENT");
    }

    #[test]
    fn tk03b_windows_g4_cleanup_keeps_replacement_removes_owned() {
        for replace in [false, true] {
            let f = Fixture::new();
            let mut stage = CopyStage::create(&f.0).unwrap();
            let dst = stage.root.join("payload");
            fs::write(&dst, b"X").unwrap();
            let created = EntryIdentity::from_path(&dst).unwrap();
            stage.record_identity(&dst, created.clone());
            if replace {
                let held = fs::File::open(&dst).unwrap();
                fs::remove_file(&dst).unwrap();
                fs::write(&dst, b"REPLACEMENT Y").unwrap();
                drop(held);
                assert!(!created.same_entry(&EntryIdentity::from_path(&dst).unwrap()), "replacement fixture reused identity");
            }
            let cleanup = stage.cleanup();
            if replace {
                assert_eq!(fs::read(&dst).unwrap(), b"REPLACEMENT Y", "cleanup removed substituted entry");
                assert!(cleanup.unwrap_err().contains("retained"));
                fs::remove_file(&dst).unwrap();
                fs::remove_dir(&stage.root).unwrap();
            } else {
                cleanup.unwrap();
                assert!(!dst.exists());
                assert!(!stage.root.exists());
            }
        }
    }

    #[test]
    fn tk03b_windows_g5_zero_byte_and_empty_stream_identity() {
        for with_stream in [false, true] {
            let f = Fixture::new();
            let source = f.0.join("zero.txt");
            let destination = f.0.join("destination");
            fs::create_dir(&destination).unwrap();
            fs::write(&source, b"").unwrap();
            if with_stream { fs::write(tk03b_stream(&source, "empty"), b"").unwrap(); }
            let copied = copy_into(&source, &destination).unwrap();
            assert_eq!(fs::read(&copied).unwrap(), b"");
            if with_stream { tk03b_assert_stream(&copied, "empty", b""); }
            let mut stage = CopyStage::create(&destination).unwrap();
            let payload = stage.root.join("payload");
            stage.copy_entry(&source, &payload, &mut |_| {}, &mut |_| {}).unwrap();
            assert!(stage.owned.get(&payload).expect("native copy must register zero-byte payload")
                .same_entry(&EntryIdentity::from_path(&payload).unwrap()));
            if with_stream { tk03b_assert_stream(&payload, "empty", b""); }
            stage.cleanup().unwrap();
            assert_eq!(fs::read_dir(&destination).unwrap().count(), 1);
        }
    }

    #[test]
    fn tk03b_windows_g6_source_mismatch_leaves_no_payload() {
        let (f, source, expected) = tk03b_junction_source(true);
        let dst = f.0.join("payload");
        let native = copy_file_native_windows(&source, &dst, &expected);
        assert!(!dst.exists(), "source-mismatched native copy must leave no staging payload");
        assert!(native.result.is_err());
        assert!(native.source_mismatch);
        assert!(native.created.is_some());
    }

    #[test]
    fn tk03b_windows_copy_readonly_cleanup_and_trailing_separators() {
        let f = Fixture::new();
        let src = f.0.join("item.txt");
        let dst = f.0.join("dst");
        fs::create_dir(&dst).unwrap();
        fs::write(&src, b"SOURCE").unwrap();
        let mut perms = fs::metadata(&src).unwrap().permissions();
        perms.set_readonly(true);
        fs::set_permissions(&src, perms).unwrap();

        let copied = copy_into(&src, &dst).unwrap();
        assert_eq!(fs::read(&copied).unwrap(), b"SOURCE");

        let failed = copy_into_with(&src, &dst, |_, _| Err(AtomicRenameError::Unsupported));
        assert!(failed.unwrap_err().contains("unavailable"));
        assert_eq!(fs::read_dir(&dst).unwrap().count(), 1);

        let mut writable = fs::metadata(&src).unwrap().permissions();
        writable.set_readonly(false);
        fs::set_permissions(&src, writable).unwrap();

        assert!(copy_into(&PathBuf::from(format!("{}\\", src.display())), &dst).is_err());
        assert!(copy_into(&dst.join("."), &dst).is_err());
    }

    #[test]
    fn tk03b_windows_cross_device_move_retains_source_with_open_writable_handle() {
        let f = Fixture::new();
        let src = f.0.join("item.txt");
        let dst = f.0.join("dst");
        fs::create_dir(&dst).unwrap();
        fs::write(&src, b"ORIG01").unwrap();

        // Hold an open writable, delete-sharing handle to src across copy+publish,
        // then perform a same-length overwrite before source cleanup runs.
        let mut writer = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
            .open(&src)
            .unwrap();

        let result = move_into_with(
            &src,
            &dst,
            |_, _| Err(AtomicRenameError::CrossDevice),
            atomic_rename_no_replace,
            |_, published| {
                assert_eq!(fs::read(published).unwrap(), b"ORIG01");
                writer.seek(SeekFrom::Start(0)).unwrap();
                writer.write_all(b"MOD999").unwrap();
            },
            |_| panic!("Windows EXDEV cleanup must fail closed without deleting source"),
        );

        let err = result.unwrap_err();
        assert!(err.contains("Destination published at"), "got: {err}");
        assert!(err.contains("retained"), "got: {err}");
        assert!(!err.contains("partially removed"), "got: {err}");
        drop(writer);
        assert_eq!(fs::read(&src).unwrap(), b"MOD999");
        assert_eq!(fs::read(dst.join("item.txt")).unwrap(), b"ORIG01");
    }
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
