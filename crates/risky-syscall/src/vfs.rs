//! Virtual filesystem trait + standard backends.
//!
//! Per DESIGN-v1, this is a sandbox boundary: the default is `Empty`
//! (no files), and any production sandbox should think carefully before
//! granting access to a real host directory via `RoMount`.
//!
//! M3 ships `Empty` and `InMemory`. A safe `RoMount` implementation
//! lands when it has documented path-canonicalization invariants and
//! cargo-deny-style audit; the placeholder here errors out so embedders
//! can't accidentally grant host-fs access without explicit code.

use std::collections::HashMap;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum VfsError {
    #[error("file not found")]
    NotFound,
    #[error("permission denied")]
    Denied,
    #[error("invalid fd")]
    BadFd,
    #[error("end of file")]
    Eof,
    #[error("invalid argument")]
    Invalid,
    #[error("not supported")]
    Unsupported,
}

/// Linux-flavored file mode bits we synthesize for `fstat`.
pub mod mode {
    pub const S_IFREG: u32 = 0o100000;
    pub const S_IFDIR: u32 = 0o040000;
    pub const S_IFCHR: u32 = 0o020000;
}

/// Minimal Linux-style stat struct. The syscall handler serializes this
/// into Linux's 128-byte RV64 `struct stat` layout.
#[derive(Clone, Copy, Debug, Default)]
pub struct VfsStat {
    pub mode: u32,
    pub size: u64,
    pub ino: u64,
}

/// File open flags we care about. Map from Linux O_RDONLY/O_WRONLY/O_RDWR.
pub const O_RDONLY: i32 = 0o0;
pub const O_WRONLY: i32 = 0o1;
pub const O_RDWR: i32 = 0o2;

/// Whence values for lseek.
pub const SEEK_SET: i32 = 0;
pub const SEEK_CUR: i32 = 1;
pub const SEEK_END: i32 = 2;

/// `AT_FDCWD` — special "dirfd" meaning "current working directory".
pub const AT_FDCWD: i32 = -100;

/// Contract for a guest file system. Methods take/return Linux-shaped
/// integers; errors are typed.
pub trait VirtualFs {
    fn openat(&mut self, dirfd: i32, path: &[u8], flags: i32, mode: u32) -> Result<i32, VfsError>;
    fn close(&mut self, fd: i32) -> Result<(), VfsError>;
    fn read(&mut self, fd: i32, buf: &mut [u8]) -> Result<usize, VfsError>;
    fn lseek(&mut self, fd: i32, offset: i64, whence: i32) -> Result<i64, VfsError>;
    fn fstat(&mut self, fd: i32) -> Result<VfsStat, VfsError>;
    fn readlinkat(&mut self, _dirfd: i32, _path: &[u8], _buf: &mut [u8]) -> Result<usize, VfsError> {
        Err(VfsError::Unsupported)
    }

    // ---- M18 extensions (default: unsupported) ----

    /// Write `buf` to a writable fd. Read-only backends leave the default.
    fn write(&mut self, _fd: i32, _buf: &[u8]) -> Result<usize, VfsError> {
        Err(VfsError::Unsupported)
    }

    /// Path-based stat (`newfstatat`/`statx`), resolved from the mount.
    fn statat(&mut self, _dirfd: i32, _path: &[u8]) -> Result<VfsStat, VfsError> {
        Err(VfsError::Unsupported)
    }

    /// List a directory fd's entries (`getdents64`). The syscall layer
    /// serializes these into the kernel dirent format.
    fn readdir(&mut self, _fd: i32) -> Result<Vec<crate::vfs_v2::DirEntry>, VfsError> {
        Err(VfsError::Unsupported)
    }

    /// Remove a file or (empty) directory (`unlinkat`).
    fn unlinkat(&mut self, _dirfd: i32, _path: &[u8]) -> Result<(), VfsError> {
        Err(VfsError::Unsupported)
    }
}

// -------- Empty: refuse everything cleanly.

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

#[derive(Default, Debug)]
pub struct InMemory {
    /// Path -> content. Keyed by Linux-style absolute path strings.
    files: HashMap<String, Vec<u8>>,
    /// Active open files indexed by guest fd. Guest fds we hand out are
    /// 3.., to avoid collision with stdio (0/1/2).
    open: HashMap<i32, OpenFile>,
    /// Next fd to hand out.
    next_fd: i32,
}

impl InMemory {
    pub fn new() -> Self {
        Self { files: HashMap::new(), open: HashMap::new(), next_fd: 3 }
    }

    /// Insert a file at `path` with the given bytes. Replaces any
    /// existing entry.
    pub fn insert(&mut self, path: impl Into<String>, bytes: impl Into<Vec<u8>>) -> &mut Self {
        self.files.insert(path.into(), bytes.into());
        self
    }

    fn alloc_fd(&mut self) -> i32 {
        let fd = self.next_fd;
        self.next_fd += 1;
        fd
    }
}

impl VirtualFs for InMemory {
    fn openat(&mut self, _dirfd: i32, path: &[u8], flags: i32, _mode: u32) -> Result<i32, VfsError> {
        let path = std::str::from_utf8(path).map_err(|_| VfsError::Invalid)?;
        // Only support reads in M3 — opening for write would require a
        // separate copy and we don't want to commit to write semantics yet.
        if (flags & 0o3) != O_RDONLY {
            return Err(VfsError::Unsupported);
        }
        if !self.files.contains_key(path) {
            return Err(VfsError::NotFound);
        }
        let fd = self.alloc_fd();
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
        let new_off = match whence {
            SEEK_SET => offset,
            SEEK_CUR => f.offset as i64 + offset,
            SEEK_END => len + offset,
            _ => return Err(VfsError::Invalid),
        };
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

/// Read-only mount of a host directory.
///
/// **Not implemented.** This is a sandbox boundary: a careless RoMount
/// breaks the "no host filesystem passthrough" guarantee documented in
/// `docs/SECURITY.md`. A correct implementation requires:
///
/// 1. Canonicalize the requested path within the mount; reject any path
///    that escapes via `..`, symlinks pointing outside, or absolute
///    paths that don't begin with the mount prefix.
/// 2. Refuse to open special files (sockets, devices, fifos).
/// 3. Enforce per-file-size limits to prevent reading enormous files
///    into guest memory.
///
/// Until M4 ships a reviewed implementation, embedders that need host
/// access should write a custom `VirtualFs` impl matching their threat
/// model.
#[derive(Debug)]
pub struct RoMount {
    _placeholder: (),
}

impl RoMount {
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

/// Convert a [`VfsError`] into a Linux errno (negative for the syscall ABI).
pub fn vfs_errno(e: VfsError) -> i64 {
    use crate::{EBADF, EFAULT, EINVAL, ENOENT, ENOSYS, EPERM};
    let _ = EFAULT; // referenced from other call sites
    match e {
        VfsError::NotFound => -ENOENT,
        VfsError::Denied => -EPERM,
        VfsError::BadFd => -EBADF,
        VfsError::Eof => 0, // EOF is read() returning 0
        VfsError::Invalid => -EINVAL,
        VfsError::Unsupported => -ENOSYS,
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
    fn empty_refuses_all() {
        let mut fs = Empty;
        assert!(matches!(
            fs.openat(AT_FDCWD, b"/anything", O_RDONLY, 0),
            Err(VfsError::NotFound)
        ));
    }
}
