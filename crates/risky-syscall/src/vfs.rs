//! Virtual filesystem trait and in-process backends.
//!
//! [`VirtualFs`] is the interface [`crate::LinuxLike`] uses for file
//! syscalls. [`Empty`] exposes no files. [`InMemory`] serves read-only files
//! from byte buffers held by the host. To expose host directories, use
//! [`crate::vfs_v2::HostDirFs`] and [`crate::vfs_v2::MountTable`].
//! [`RoMount`] is a placeholder that rejects every operation.
//!
//! A backend runs in the host process with that process's operating-system
//! permissions, and the guest reaches it only through these trait methods.
//! The backend's checks therefore decide which host files the guest can read
//! or change.

use std::collections::HashMap;
use thiserror::Error;

/// Failure reported by a [`VirtualFs`] method. [`vfs_errno`] converts it to
/// the errno the guest sees.
#[derive(Debug, Error)]
pub enum VfsError {
    /// The path does not exist or no mount owns it. Guest sees `-ENOENT`.
    #[error("file not found")]
    NotFound,
    /// The backend refused the operation: a write on a read-only mount or
    /// fd, a path outside the mount root, or a host permission error. Guest
    /// sees `-EPERM`.
    #[error("permission denied")]
    Denied,
    /// The fd is not open in this backend. Guest sees `-EBADF`.
    #[error("invalid fd")]
    BadFd,
    /// End of file. Guest sees 0. No backend in this crate returns it;
    /// `read` reports end of file as `Ok(0)`.
    #[error("end of file")]
    Eof,
    /// Invalid argument, such as a non-UTF-8 path or unknown `whence`.
    /// [`crate::vfs_v2::HostDirFs`] also returns it for host I/O errors other
    /// than not-found and permission-denied. Guest sees `-EINVAL`.
    #[error("invalid argument")]
    Invalid,
    /// The backend does not implement the operation or flag combination.
    /// Guest sees `-ENOSYS`.
    #[error("not supported")]
    Unsupported,
    /// The path already exists, for example with `O_CREAT | O_EXCL`. Guest
    /// sees `-EEXIST`.
    #[error("file exists")]
    Exists,
    /// A path component that must be a directory is not one, or `unlinkat`
    /// with [`AT_REMOVEDIR`] named a non-directory. Guest sees `-ENOTDIR`.
    #[error("not a directory")]
    NotDir,
    /// The operation needs a non-directory, for example `unlinkat` without
    /// [`AT_REMOVEDIR`] on a directory, or opening a directory for writing.
    /// Guest sees `-EISDIR`.
    #[error("is a directory")]
    IsDir,
    /// The directory to remove is not empty. Guest sees `-ENOTEMPTY`.
    #[error("directory not empty")]
    NotEmpty,
    /// The target is in use and cannot be removed, such as a mount root.
    /// Guest sees `-EBUSY`.
    #[error("resource busy")]
    Busy,
    /// The backend cannot allocate another fd number. Guest sees `-EMFILE`.
    #[error("too many open files")]
    TooManyFiles,
}

/// File-type bits for [`VfsStat::mode`] (`st_mode`), as defined by Linux.
pub mod mode {
    /// Regular file.
    pub const S_IFREG: u32 = 0o100000;
    /// Directory.
    pub const S_IFDIR: u32 = 0o040000;
    /// Character device. [`crate::LinuxLike`] reports fds 0-2 with this type.
    pub const S_IFCHR: u32 = 0o020000;
}

/// File metadata returned by [`VirtualFs::fstat`] and [`VirtualFs::statat`].
///
/// [`crate::LinuxLike`] writes these three fields into the 128-byte RV64
/// `struct stat` and leaves every other field zero.
#[derive(Clone, Copy, Debug, Default)]
pub struct VfsStat {
    /// `st_mode`: a file-type value from [`mode`] ORed with permission bits.
    pub mode: u32,
    /// `st_size` in bytes.
    pub size: u64,
    /// `st_ino`.
    pub ino: u64,
}

/// Linux access mode "read only". The access mode is `flags & 3`.
pub const O_RDONLY: i32 = 0o0;
/// Linux access mode "write only".
pub const O_WRONLY: i32 = 0o1;
/// Linux access mode "read and write".
pub const O_RDWR: i32 = 0o2;

/// `lseek` whence: offset is absolute.
pub const SEEK_SET: i32 = 0;
/// `lseek` whence: offset is relative to the current position.
pub const SEEK_CUR: i32 = 1;
/// `lseek` whence: offset is relative to the end of the file.
pub const SEEK_END: i32 = 2;

/// Linux `AT_FDCWD` (-100), the `dirfd` value meaning "current directory".
///
/// The guest's current directory is always `/`. The path-based backends in
/// this crate ([`crate::vfs_v2::HostDirFs`] and
/// [`crate::vfs_v2::MountTable`]) resolve relative paths from `/` when
/// `dirfd` is `AT_FDCWD` and return [`VfsError::Unsupported`] for a relative
/// path with any other `dirfd`, because they do not track which directory
/// an fd refers to. `dirfd` is ignored for absolute paths.
pub const AT_FDCWD: i32 = -100;

/// Linux `AT_REMOVEDIR` (0x200): `unlinkat` flag to remove a directory
/// instead of a file.
pub const AT_REMOVEDIR: i32 = 0x200;

/// Linux `AT_EMPTY_PATH` (0x1000): with an empty path, `newfstatat` stats
/// `dirfd` itself. Handled by [`crate::LinuxLike`]; backends never see it.
pub const AT_EMPTY_PATH: i32 = 0x1000;

/// File operations behind [`crate::LinuxLike`]'s file syscalls.
///
/// Arguments and return values use Linux conventions: `flags` are Linux
/// `open` flags, fds are the numbers the guest sees, and paths are the raw
/// guest bytes without the NUL terminator, not normalized. Errors are
/// converted with [`vfs_errno`].
///
/// [`crate::LinuxLike`] handles some calls on fds 0-2 itself (`write` to 1
/// and 2, `close`, `lseek`, `fstat`), so backends should hand out fds
/// starting at 3.
///
/// [`crate::LinuxLike`] calls these methods synchronously on the thread that
/// runs the guest, so a method that blocks stops the guest until it returns.
/// The methods without a default body are required; the others return
/// [`VfsError::Unsupported`] unless overridden.
pub trait VirtualFs {
    /// Open `path` with Linux `flags` and creation `mode`, and return a new
    /// fd.
    fn openat(&mut self, dirfd: i32, path: &[u8], flags: i32, mode: u32) -> Result<i32, VfsError>;
    /// Close `fd`. [`VfsError::BadFd`] if it is not open.
    fn close(&mut self, fd: i32) -> Result<(), VfsError>;
    /// Read up to `buf.len()` bytes from the current offset of `fd` into
    /// `buf`, advance the offset, and return the count; `Ok(0)` at end of
    /// file. [`crate::LinuxLike`] passes at most 1 MiB.
    fn read(&mut self, fd: i32, buf: &mut [u8]) -> Result<usize, VfsError>;
    /// Move the offset of `fd` to `offset` relative to `whence`
    /// ([`SEEK_SET`], [`SEEK_CUR`], or [`SEEK_END`]) and return the new
    /// offset.
    fn lseek(&mut self, fd: i32, offset: i64, whence: i32) -> Result<i64, VfsError>;
    /// Return metadata for the open `fd`.
    fn fstat(&mut self, fd: i32) -> Result<VfsStat, VfsError>;
    /// Copy the target of the symbolic link at `path` into `buf` and return
    /// its length. [`crate::LinuxLike`] does not call this method; its
    /// `readlinkat` returns `-EINVAL`.
    fn readlinkat(&mut self, _dirfd: i32, _path: &[u8], _buf: &mut [u8]) -> Result<usize, VfsError> {
        Err(VfsError::Unsupported)
    }

    // ---- extensions (default: unsupported) ----

    /// Write `buf` to `fd` and return the number of bytes written, which may
    /// be less than `buf.len()`. [`crate::LinuxLike`] passes at most 1 MiB.
    fn write(&mut self, _fd: i32, _buf: &[u8]) -> Result<usize, VfsError> {
        Err(VfsError::Unsupported)
    }

    /// Return metadata for `path` without opening it (`newfstatat`).
    fn statat(&mut self, _dirfd: i32, _path: &[u8]) -> Result<VfsStat, VfsError> {
        Err(VfsError::Unsupported)
    }

    /// Return entries of the directory open as `fd` (`getdents64`).
    ///
    /// [`crate::LinuxLike`] calls this when it has no entries pending for
    /// `fd`, returns as many as fit in the guest's buffer, and keeps the rest
    /// for later `getdents64` calls. It reports end of directory when this
    /// method returns an empty list, so each call must return only entries
    /// not returned before (until a rewind), and eventually an empty list, or
    /// the guest loops forever.
    fn readdir(&mut self, _fd: i32) -> Result<Vec<crate::vfs_v2::DirEntry>, VfsError> {
        Err(VfsError::Unsupported)
    }

    /// Remove the directory entry at `path` (`unlinkat`).
    ///
    /// `flags` is the guest's `unlinkat` flags argument. Without
    /// [`AT_REMOVEDIR`] the entry must not be a directory; with it, the entry
    /// must be an empty directory. A symbolic link is removed itself, never
    /// its target.
    fn unlinkat(&mut self, _dirfd: i32, _path: &[u8], _flags: i32) -> Result<(), VfsError> {
        Err(VfsError::Unsupported)
    }
}

// -------- Empty: refuse everything cleanly.

/// Backend with no files. `openat` returns [`VfsError::NotFound`], the other
/// required methods return [`VfsError::BadFd`], and the optional methods
/// return [`VfsError::Unsupported`]. Default backend of
/// [`crate::LinuxLike`].
#[derive(Default, Debug)]
pub struct Empty;

impl VirtualFs for Empty {
    fn openat(&mut self, _: i32, _: &[u8], _: i32, _: u32) -> Result<i32, VfsError> {
        Err(VfsError::NotFound)
    }
    fn close(&mut self, _: i32) -> Result<(), VfsError> {
        Err(VfsError::BadFd)
    }
    fn read(&mut self, _: i32, _: &mut [u8]) -> Result<usize, VfsError> {
        Err(VfsError::BadFd)
    }
    fn lseek(&mut self, _: i32, _: i64, _: i32) -> Result<i64, VfsError> {
        Err(VfsError::BadFd)
    }
    fn fstat(&mut self, _: i32) -> Result<VfsStat, VfsError> {
        Err(VfsError::BadFd)
    }
}

// -------- InMemory: programmable file map.

#[derive(Debug)]
struct OpenFile {
    path: String,
    offset: u64,
}

/// Read-only files held in host memory, keyed by path.
///
/// `openat` looks the path bytes up exactly as given: there is no
/// normalization, `dirfd` is ignored, and `"/etc//x"` or a relative path
/// matches only a key stored in that form. The access mode must be
/// [`O_RDONLY`] (other modes return [`VfsError::Unsupported`]); other flag
/// bits are ignored. Fds start at 3 and are not reused. `fstat` reports
/// `S_IFREG | 0o644`, the content length, and inode 1. `write`, `statat`,
/// `readdir`, and `unlinkat` return [`VfsError::Unsupported`]. `lseek`
/// returns [`VfsError::Invalid`] for a negative or overflowing result.
/// [`Default`] is the same as [`InMemory::new`].
#[derive(Debug)]
pub struct InMemory {
    /// Path -> content. Keyed by Linux-style absolute path strings.
    files: HashMap<String, Vec<u8>>,
    /// Active open files indexed by guest fd. Guest fds we hand out are
    /// 3.., to avoid collision with stdio (0/1/2).
    open: HashMap<i32, OpenFile>,
}

impl InMemory {
    /// Create a backend with no files. Each `openat` returns the lowest fd
    /// of 3 or more that is not open, as Linux does.
    pub fn new() -> Self {
        Self { files: HashMap::new(), open: HashMap::new() }
    }

    /// Add a file at `path` with contents `bytes`, replacing any existing
    /// file at that path, and return `self` for chaining. Fds already open
    /// for `path` read the new contents, at their current offsets.
    pub fn insert(&mut self, path: impl Into<String>, bytes: impl Into<Vec<u8>>) -> &mut Self {
        self.files.insert(path.into(), bytes.into());
        self
    }

    fn alloc_fd(&mut self) -> Result<i32, VfsError> {
        lowest_free_fd(&self.open)
    }
}

/// The lowest fd of 3 or more that is not a key of `open`: the number
/// Linux gives a new descriptor when 0 to 2 are taken.
pub(crate) fn lowest_free_fd<V>(open: &HashMap<i32, V>) -> Result<i32, VfsError> {
    (3..=i32::MAX).find(|fd| !open.contains_key(fd)).ok_or(VfsError::TooManyFiles)
}

impl Default for InMemory {
    fn default() -> Self {
        Self::new()
    }
}

impl VirtualFs for InMemory {
    fn openat(&mut self, _dirfd: i32, path: &[u8], flags: i32, _mode: u32) -> Result<i32, VfsError> {
        let path = std::str::from_utf8(path).map_err(|_| VfsError::Invalid)?;
        // This backend supports read-only access to its stored files.
        if (flags & 0o3) != O_RDONLY {
            return Err(VfsError::Unsupported);
        }
        if !self.files.contains_key(path) {
            return Err(VfsError::NotFound);
        }
        let fd = self.alloc_fd()?;
        self.open.insert(fd, OpenFile { path: path.to_string(), offset: 0 });
        Ok(fd)
    }

    fn close(&mut self, fd: i32) -> Result<(), VfsError> {
        self.open.remove(&fd).map(|_| ()).ok_or(VfsError::BadFd)
    }

    fn read(&mut self, fd: i32, buf: &mut [u8]) -> Result<usize, VfsError> {
        let f = self.open.get_mut(&fd).ok_or(VfsError::BadFd)?;
        let contents = self.files.get(&f.path).ok_or(VfsError::NotFound)?;
        if f.offset >= contents.len() as u64 {
            return Ok(0);
        }
        let start = f.offset as usize;
        let end = (start + buf.len()).min(contents.len());
        let n = end - start;
        buf[..n].copy_from_slice(&contents[start..end]);
        f.offset += n as u64;
        Ok(n)
    }

    fn lseek(&mut self, fd: i32, offset: i64, whence: i32) -> Result<i64, VfsError> {
        let f = self.open.get_mut(&fd).ok_or(VfsError::BadFd)?;
        let contents = self.files.get(&f.path).ok_or(VfsError::NotFound)?;
        let len = contents.len() as i64;
        // `offset` comes from the guest; overflow is an invalid seek.
        let new_off = match whence {
            SEEK_SET => Some(offset),
            SEEK_CUR => i64::try_from(f.offset).ok().and_then(|cur| cur.checked_add(offset)),
            SEEK_END => len.checked_add(offset),
            _ => return Err(VfsError::Invalid),
        }
        .ok_or(VfsError::Invalid)?;
        if new_off < 0 {
            return Err(VfsError::Invalid);
        }
        f.offset = new_off as u64;
        Ok(new_off)
    }

    fn fstat(&mut self, fd: i32) -> Result<VfsStat, VfsError> {
        let f = self.open.get(&fd).ok_or(VfsError::BadFd)?;
        let contents = self.files.get(&f.path).ok_or(VfsError::NotFound)?;
        Ok(VfsStat {
            mode: mode::S_IFREG | 0o644,
            size: contents.len() as u64,
            ino: 1,
        })
    }
}

// -------- RoMount placeholder.

/// Unsupported placeholder for a read-only host mount.
///
/// All filesystem operations return [`VfsError::Unsupported`]. Use
/// [`crate::vfs_v2::HostDirFs`] for the implemented host-directory backend;
/// its documentation describes the path-resolution trust assumptions.
#[derive(Debug)]
pub struct RoMount {
    _placeholder: (),
}

impl RoMount {
    /// Create the placeholder. Both arguments are ignored and nothing on the
    /// host is opened.
    pub fn new(_host_dir: impl Into<std::path::PathBuf>, _mount_at: impl Into<String>) -> Self {
        Self { _placeholder: () }
    }
}

impl VirtualFs for RoMount {
    fn openat(&mut self, _: i32, _: &[u8], _: i32, _: u32) -> Result<i32, VfsError> {
        Err(VfsError::Unsupported)
    }
    fn close(&mut self, _: i32) -> Result<(), VfsError> { Err(VfsError::Unsupported) }
    fn read(&mut self, _: i32, _: &mut [u8]) -> Result<usize, VfsError> { Err(VfsError::Unsupported) }
    fn lseek(&mut self, _: i32, _: i64, _: i32) -> Result<i64, VfsError> { Err(VfsError::Unsupported) }
    fn fstat(&mut self, _: i32) -> Result<VfsStat, VfsError> { Err(VfsError::Unsupported) }
}

// ---- errno mapping

/// Convert a [`VfsError`] into the value a syscall returns to the guest.
/// Each variant's documentation names its errno; `Eof` becomes 0.
pub fn vfs_errno(e: VfsError) -> i64 {
    use crate::{
        EBADF, EBUSY, EEXIST, EINVAL, EISDIR, EMFILE, ENOENT, ENOSYS, ENOTDIR, ENOTEMPTY, EPERM,
    };
    match e {
        VfsError::NotFound => -ENOENT,
        VfsError::Denied => -EPERM,
        VfsError::BadFd => -EBADF,
        VfsError::Eof => 0, // EOF is read() returning 0
        VfsError::Invalid => -EINVAL,
        VfsError::Unsupported => -ENOSYS,
        VfsError::Exists => -EEXIST,
        VfsError::NotDir => -ENOTDIR,
        VfsError::IsDir => -EISDIR,
        VfsError::NotEmpty => -ENOTEMPTY,
        VfsError::Busy => -EBUSY,
        VfsError::TooManyFiles => -EMFILE,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inmemory_open_read_seek() {
        let mut fs = InMemory::new();
        fs.insert("/etc/hello", "hello world\n".as_bytes().to_vec());
        let fd = fs.openat(AT_FDCWD, b"/etc/hello", O_RDONLY, 0).unwrap();
        let mut buf = [0u8; 5];
        let n = fs.read(fd, &mut buf).unwrap();
        assert_eq!(n, 5);
        assert_eq!(&buf, b"hello");
        let off = fs.lseek(fd, 6, SEEK_SET).unwrap();
        assert_eq!(off, 6);
        let mut buf2 = [0u8; 16];
        let n2 = fs.read(fd, &mut buf2).unwrap();
        assert_eq!(n2, 6);
        assert_eq!(&buf2[..n2], b"world\n");
        fs.close(fd).unwrap();
        // double-close fails
        assert!(matches!(fs.close(fd), Err(VfsError::BadFd)));
    }

    #[test]
    fn inmemory_rejects_missing() {
        let mut fs = InMemory::new();
        assert!(matches!(
            fs.openat(AT_FDCWD, b"/nope", O_RDONLY, 0),
            Err(VfsError::NotFound)
        ));
    }

    #[test]
    fn inmemory_fstat_size() {
        let mut fs = InMemory::new();
        fs.insert("/d", vec![0u8; 1234]);
        let fd = fs.openat(AT_FDCWD, b"/d", O_RDONLY, 0).unwrap();
        let st = fs.fstat(fd).unwrap();
        assert_eq!(st.size, 1234);
        assert_eq!(st.mode & 0o170000, mode::S_IFREG);
    }

    #[test]
    fn inmemory_default_starts_fds_at_3() {
        let mut fs = InMemory::default();
        fs.insert("/f", b"x".to_vec());
        assert_eq!(fs.openat(AT_FDCWD, b"/f", O_RDONLY, 0).unwrap(), 3);
    }

    #[test]
    fn inmemory_lseek_overflow_is_invalid() {
        let mut fs = InMemory::new();
        fs.insert("/f", b"abc".to_vec());
        let fd = fs.openat(AT_FDCWD, b"/f", O_RDONLY, 0).unwrap();
        assert!(matches!(fs.lseek(fd, i64::MAX, SEEK_END), Err(VfsError::Invalid)));
        assert_eq!(fs.lseek(fd, i64::MAX, SEEK_SET).unwrap(), i64::MAX);
        assert!(matches!(fs.lseek(fd, 1, SEEK_CUR), Err(VfsError::Invalid)));
        // A failed seek leaves the offset unchanged.
        assert_eq!(fs.lseek(fd, 0, SEEK_CUR).unwrap(), i64::MAX);
    }

    #[test]
    fn inmemory_reuses_the_lowest_free_fd() {
        let mut fs = InMemory::new();
        fs.insert("/f", b"x".to_vec());
        let fds: Vec<i32> = (0..3).map(|_| fs.openat(AT_FDCWD, b"/f", O_RDONLY, 0).unwrap()).collect();
        assert_eq!(fds, [3, 4, 5]);
        fs.close(4).unwrap();
        fs.close(3).unwrap();
        assert_eq!(fs.openat(AT_FDCWD, b"/f", O_RDONLY, 0).unwrap(), 3);
        assert_eq!(fs.openat(AT_FDCWD, b"/f", O_RDONLY, 0).unwrap(), 4);
        assert_eq!(fs.openat(AT_FDCWD, b"/f", O_RDONLY, 0).unwrap(), 6);
    }

    #[test]
    fn empty_refuses_all() {
        let mut fs = Empty;
        assert!(matches!(
            fs.openat(AT_FDCWD, b"/anything", O_RDONLY, 0),
            Err(VfsError::NotFound)
        ));
    }
}
