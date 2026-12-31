//! TOCTOU-free, symlink-proof, FIFO-safe directory traversal and file reading.
//!
//! On Unix, every directory descent and file open uses `openat(2)` relative to
//! a previously opened directory descriptor with `O_NOFOLLOW | O_CLOEXEC` (plus
//! `O_DIRECTORY` for directories and `O_NONBLOCK` for leaf files), followed by
//! an `fstat` (`file.metadata()?.is_file()`) check on the opened descriptor.
//! Symlinks, FIFOs, sockets, and special device nodes are skipped without ever
//! traversing outside the root or blocking the thread.

#![cfg_attr(unix, allow(unsafe_code))]

use std::fs::File;
use std::io;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EntryKind {
    Dir,
    File,
}

#[cfg(unix)]
mod imp {
    use super::EntryKind;
    use std::ffi::{CStr, CString};
    use std::fs::File;
    use std::io;
    use std::os::unix::ffi::OsStrExt as _;
    use std::os::unix::io::{AsRawFd as _, FromRawFd as _, OwnedFd};
    use std::path::Path;

    pub(crate) struct DirHandle(OwnedFd);

    struct DirStream(*mut libc::DIR);

    impl Drop for DirStream {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: `self.0` was returned by a successful `fdopendir`
                // and has not been closed yet.
                unsafe {
                    libc::closedir(self.0);
                }
            }
        }
    }

    #[cfg(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "dragonfly"
    ))]
    fn set_errno_zero() {
        // SAFETY: `__error` returns a valid thread-local pointer to `errno`.
        unsafe {
            *libc::__error() = 0;
        }
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn set_errno_zero() {
        // SAFETY: `__errno_location` returns a valid thread-local pointer to `errno`.
        unsafe {
            *libc::__errno_location() = 0;
        }
    }

    #[cfg(any(target_os = "openbsd", target_os = "netbsd"))]
    fn set_errno_zero() {
        // SAFETY: `__errno` returns a valid thread-local pointer to `errno`.
        unsafe {
            *libc::__errno() = 0;
        }
    }

    fn component_cstring(name: &str) -> io::Result<CString> {
        if name.is_empty() || name == "." || name == ".." || name.contains('/') {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid directory entry component",
            ));
        }
        CString::new(name).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "path component contains interior NUL",
            )
        })
    }

    impl DirHandle {
        pub(crate) fn open_root(path: &Path) -> io::Result<Self> {
            let c_path = CString::new(path.as_os_str().as_bytes()).map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidInput, "path contains interior NUL")
            })?;
            let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
            // SAFETY: `c_path` is a valid NUL-terminated C string.
            let fd = unsafe { libc::open(c_path.as_ptr(), flags) };
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: `fd` is a newly opened, owned file descriptor.
            Ok(Self(unsafe { OwnedFd::from_raw_fd(fd) }))
        }

        pub(crate) fn open_subdir(&self, name: &str) -> io::Result<Option<Self>> {
            let c_name = component_cstring(name)?;
            let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
            // SAFETY: `self.0` is an open directory FD and `c_name` is a valid C string.
            let fd = unsafe { libc::openat(self.0.as_raw_fd(), c_name.as_ptr(), flags) };
            if fd < 0 {
                let err = io::Error::last_os_error();
                if matches!(
                    err.raw_os_error(),
                    Some(libc::ELOOP | libc::ENOTDIR | libc::ENOENT)
                ) {
                    return Ok(None);
                }
                return Err(err);
            }
            // SAFETY: `fd` is a newly opened, owned directory descriptor.
            Ok(Some(Self(unsafe { OwnedFd::from_raw_fd(fd) })))
        }

        pub(crate) fn open_file(&self, name: &str) -> io::Result<Option<File>> {
            let c_name = component_cstring(name)?;
            let flags = libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC;
            // SAFETY: `self.0` is an open directory FD and `c_name` is a valid C string.
            let fd = unsafe { libc::openat(self.0.as_raw_fd(), c_name.as_ptr(), flags) };
            if fd < 0 {
                let err = io::Error::last_os_error();
                if matches!(
                    err.raw_os_error(),
                    Some(
                        libc::ELOOP | libc::ENXIO | libc::EISDIR | libc::ENOENT | libc::EOPNOTSUPP
                    )
                ) {
                    return Ok(None);
                }
                return Err(err);
            }
            // SAFETY: `fd` is a newly opened, owned file descriptor.
            let file = unsafe { File::from_raw_fd(fd) };
            // Verify on the opened FD itself (via `fstat`) that this is a
            // regular file, rejecting FIFOs, sockets, device nodes, and dirs.
            if !file.metadata()?.is_file() {
                return Ok(None);
            }
            Ok(Some(file))
        }

        pub(crate) fn read_entries(
            &self,
            include_hidden: bool,
        ) -> io::Result<Vec<(String, EntryKind)>> {
            // Duplicate the directory FD so `closedir` does not close `self.0`.
            // SAFETY: `self.0` is a valid open file descriptor.
            let dup_fd = unsafe { libc::fcntl(self.0.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0) };
            if dup_fd < 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: `dup_fd` is a newly duplicated owned directory FD; on
            // success `fdopendir` takes ownership of `dup_fd`.
            let dir_ptr = unsafe { libc::fdopendir(dup_fd) };
            if dir_ptr.is_null() {
                let err = io::Error::last_os_error();
                // SAFETY: `fdopendir` failed, so we still own `dup_fd`.
                unsafe {
                    libc::close(dup_fd);
                }
                return Err(err);
            }
            let stream = DirStream(dir_ptr);
            // SAFETY: `stream.0` is a valid open `DIR*`.
            unsafe {
                libc::rewinddir(stream.0);
            }

            let mut entries = Vec::new();
            loop {
                set_errno_zero();
                // SAFETY: `stream.0` is a valid open `DIR*` owned exclusively
                // by this function call.
                let entry = unsafe { libc::readdir(stream.0) };
                if entry.is_null() {
                    let err = io::Error::last_os_error();
                    if err.raw_os_error().is_some_and(|code| code != 0) {
                        return Err(err);
                    }
                    break;
                }
                // SAFETY: `entry` is non-null and `d_name` is NUL-terminated.
                let c_name = unsafe { CStr::from_ptr((*entry).d_name.as_ptr()) };
                let raw = c_name.to_bytes();
                if raw == b"." || raw == b".." {
                    continue;
                }
                if !include_hidden && raw.starts_with(b".") {
                    continue;
                }
                // SAFETY: `entry` is non-null.
                let d_type = unsafe { (*entry).d_type };
                let kind = match d_type {
                    libc::DT_DIR => Some(EntryKind::Dir),
                    libc::DT_REG => Some(EntryKind::File),
                    libc::DT_LNK | libc::DT_FIFO | libc::DT_SOCK | libc::DT_BLK | libc::DT_CHR => {
                        None
                    }
                    _ => {
                        // Filesystems returning `DT_UNKNOWN` (e.g. XFS/NFS)
                        // fall back to `fstatat(..., AT_SYMLINK_NOFOLLOW)`.
                        let mut st = std::mem::MaybeUninit::<libc::stat>::uninit();
                        // SAFETY: `self.0` is an open directory FD, `c_name` is
                        // a valid NUL-terminated entry name, and `st` is valid
                        // writable memory.
                        let rc = unsafe {
                            libc::fstatat(
                                self.0.as_raw_fd(),
                                c_name.as_ptr(),
                                st.as_mut_ptr(),
                                libc::AT_SYMLINK_NOFOLLOW,
                            )
                        };
                        if rc != 0 {
                            let err = io::Error::last_os_error();
                            if err.raw_os_error() == Some(libc::ENOENT) {
                                continue;
                            }
                            return Err(err);
                        }
                        // SAFETY: `fstatat` succeeded and initialized `st`.
                        let mode = unsafe { st.assume_init().st_mode } & libc::S_IFMT;
                        if mode == libc::S_IFDIR {
                            Some(EntryKind::Dir)
                        } else if mode == libc::S_IFREG {
                            Some(EntryKind::File)
                        } else {
                            None
                        }
                    }
                };
                let Some(kind) = kind else {
                    continue;
                };
                let name = std::str::from_utf8(raw)
                    .map_err(|_| {
                        io::Error::new(io::ErrorKind::InvalidData, "non-UTF-8 catalog path")
                    })?
                    .to_owned();
                entries.push((name, kind));
            }
            entries.sort_by(|a, b| a.0.cmp(&b.0));
            Ok(entries)
        }
    }
}

#[cfg(windows)]
mod imp {
    use super::EntryKind;
    use std::fs::File;
    use std::io;
    use std::os::windows::fs::MetadataExt as _;
    use std::path::{Path, PathBuf};

    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;

    fn is_reparse_point(meta: &std::fs::Metadata) -> bool {
        meta.file_type().is_symlink()
            || (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0
    }

    fn validate_component(name: &str) -> io::Result<()> {
        if name.is_empty()
            || name == "."
            || name == ".."
            || name.contains('/')
            || name.contains('\\')
            || name.contains('\0')
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid directory entry component",
            ));
        }
        Ok(())
    }

    pub(crate) struct DirHandle(PathBuf);

    impl DirHandle {
        pub(crate) fn open_root(path: &Path) -> io::Result<Self> {
            let meta = std::fs::symlink_metadata(path)?;
            if is_reparse_point(&meta) || !meta.is_dir() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "skill catalog root must be a non-reparse directory",
                ));
            }
            Ok(Self(path.to_path_buf()))
        }

        pub(crate) fn open_subdir(&self, name: &str) -> io::Result<Option<Self>> {
            validate_component(name)?;
            let path = self.0.join(name);
            let meta = match std::fs::symlink_metadata(&path) {
                Ok(meta) => meta,
                Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
                Err(err) => return Err(err),
            };
            if is_reparse_point(&meta) || !meta.is_dir() {
                return Ok(None);
            }
            Ok(Some(Self(path)))
        }

        pub(crate) fn open_file(&self, name: &str) -> io::Result<Option<File>> {
            validate_component(name)?;
            let path = self.0.join(name);
            let meta = match std::fs::symlink_metadata(&path) {
                Ok(meta) => meta,
                Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
                Err(err) => return Err(err),
            };
            if is_reparse_point(&meta) || !meta.is_file() {
                return Ok(None);
            }
            let file = match File::open(&path) {
                Ok(file) => file,
                Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
                Err(err) => return Err(err),
            };
            let opened_meta = file.metadata()?;
            if is_reparse_point(&opened_meta) || !opened_meta.is_file() {
                return Ok(None);
            }
            Ok(Some(file))
        }

        pub(crate) fn read_entries(
            &self,
            include_hidden: bool,
        ) -> io::Result<Vec<(String, EntryKind)>> {
            let mut entries = Vec::new();
            for entry in std::fs::read_dir(&self.0)? {
                let entry = entry?;
                let file_name = entry.file_name();
                let Some(name) = file_name.to_str() else {
                    if !include_hidden && file_name.to_string_lossy().starts_with('.') {
                        continue;
                    }
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "non-UTF-8 catalog path",
                    ));
                };
                if !include_hidden && name.starts_with('.') {
                    continue;
                }
                let meta = match std::fs::symlink_metadata(entry.path()) {
                    Ok(meta) => meta,
                    Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
                    Err(err) => return Err(err),
                };
                if is_reparse_point(&meta) {
                    continue;
                }
                if meta.is_dir() {
                    entries.push((name.to_owned(), EntryKind::Dir));
                } else if meta.is_file() {
                    entries.push((name.to_owned(), EntryKind::File));
                }
            }
            entries.sort_by(|a, b| a.0.cmp(&b.0));
            Ok(entries)
        }
    }
}

#[cfg(not(any(unix, windows)))]
mod imp {
    use super::EntryKind;
    use std::fs::File;
    use std::io;
    use std::path::{Path, PathBuf};

    pub(crate) struct DirHandle(PathBuf);

    impl DirHandle {
        pub(crate) fn open_root(path: &Path) -> io::Result<Self> {
            let meta = std::fs::symlink_metadata(path)?;
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "skill catalog root must be a regular directory",
                ));
            }
            Ok(Self(path.to_path_buf()))
        }

        pub(crate) fn open_subdir(&self, name: &str) -> io::Result<Option<Self>> {
            let path = self.0.join(name);
            let meta = match std::fs::symlink_metadata(&path) {
                Ok(meta) => meta,
                Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
                Err(err) => return Err(err),
            };
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Ok(None);
            }
            Ok(Some(Self(path)))
        }

        pub(crate) fn open_file(&self, name: &str) -> io::Result<Option<File>> {
            let path = self.0.join(name);
            let meta = match std::fs::symlink_metadata(&path) {
                Ok(meta) => meta,
                Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
                Err(err) => return Err(err),
            };
            if meta.file_type().is_symlink() || !meta.is_file() {
                return Ok(None);
            }
            let file = File::open(&path)?;
            if !file.metadata()?.is_file() {
                return Ok(None);
            }
            Ok(Some(file))
        }

        pub(crate) fn read_entries(
            &self,
            include_hidden: bool,
        ) -> io::Result<Vec<(String, EntryKind)>> {
            let mut entries = Vec::new();
            for entry in std::fs::read_dir(&self.0)? {
                let entry = entry?;
                let file_type = entry.file_type()?;
                if file_type.is_symlink() {
                    continue;
                }
                let name = entry.file_name().into_string().map_err(|_| {
                    io::Error::new(io::ErrorKind::InvalidData, "non-UTF-8 catalog path")
                })?;
                if !include_hidden && name.starts_with('.') {
                    continue;
                }
                if file_type.is_dir() {
                    entries.push((name, EntryKind::Dir));
                } else if file_type.is_file() {
                    entries.push((name, EntryKind::File));
                }
            }
            entries.sort_by(|a, b| a.0.cmp(&b.0));
            Ok(entries)
        }
    }
}

pub(crate) use imp::DirHandle;

impl DirHandle {
    /// Open a leaf file at a `/`-separated relative path by descending each
    /// directory component via `open_subdir` before opening the leaf via
    /// `open_file`.
    pub(crate) fn open_relative_file(&self, relative: &str) -> io::Result<Option<File>> {
        let mut parts = relative.split('/').peekable();
        let mut current: Option<DirHandle> = None;
        while let Some(part) = parts.next() {
            let dir = current.as_ref().unwrap_or(self);
            if parts.peek().is_none() {
                return dir.open_file(part);
            }
            let Some(next) = dir.open_subdir(part)? else {
                return Ok(None);
            };
            current = Some(next);
        }
        Ok(None)
    }
}
