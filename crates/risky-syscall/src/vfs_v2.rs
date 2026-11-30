//! Mount table and host-directory backend.
//!
//! - [`MountTable`] normalizes guest paths with [`normalize_guest_path`],
//!   routes them to child [`VirtualFs`] backends by the longest matching
//!   path prefix, and gives the guest one fd namespace across them.
//! - [`HostDirFs`] exposes one host directory to the guest. It is read-only
//!   unless built with [`HostDirFs::writable`]. On Linux the kernel confines
//!   every lookup beneath the directory (`openat2` with `RESOLVE_BENEATH`);
//!   elsewhere each path is checked before it is used. [`HostDirFs`]
//!   describes both and the cases they do not cover.
//! - [`FileRights`] records at open time whether a [`HostDirFs`] fd may be
//!   read or written. `read` and `write` check only these flags.
//!
//! # Example
//!
//! ```
//! use risky_syscall::vfs::{AT_FDCWD, O_RDONLY, O_WRONLY, VfsError, VirtualFs};
//! use risky_syscall::vfs_v2::{HostDirFs, MountTable};
//!
//! let dir = std::env::temp_dir().join(format!("risky-vfs-doc-{}", std::process::id()));
//! std::fs::create_dir_all(&dir)?;
//! std::fs::write(dir.join("hello.txt"), "hello")?;
//!
//! let mut fs = MountTable::new().mount("/data", HostDirFs::new(&dir).unwrap());
//!
//! let fd = fs.openat(AT_FDCWD, b"/data/hello.txt", O_RDONLY, 0).unwrap();
//! let mut buf = [0u8; 16];
//! let n = fs.read(fd, &mut buf).unwrap();
//! assert_eq!(&buf[..n], b"hello");
//!
//! // Read-only by default: write intent is refused before the path is used.
//! assert!(matches!(
//!     fs.openat(AT_FDCWD, b"/data/hello.txt", O_WRONLY, 0),
//!     Err(VfsError::Denied)
//! ));
//! // Paths are normalized before routing: this is `/etc/passwd`, which no
//! // mount owns.
//! assert!(matches!(
//!     fs.openat(AT_FDCWD, b"/data/../../etc/passwd", O_RDONLY, 0),
//!     Err(VfsError::NotFound)
//! ));
//!
//! // Used directly, `HostDirFs` refuses `..` above its root.
//! let mut host = HostDirFs::new(&dir).unwrap();
//! assert!(matches!(
//!     host.openat(AT_FDCWD, b"/../etc/passwd", O_RDONLY, 0),
//!     Err(VfsError::Denied)
//! ));
//!
//! std::fs::remove_dir_all(&dir)?;
//! # Ok::<(), std::io::Error>(())
//! ```

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};

use crate::vfs::{mode, VfsError, VfsStat, VirtualFs, AT_FDCWD, AT_REMOVEDIR, O_RDWR, O_WRONLY};

/// Linux `O_CREAT`: create the file if it does not exist. Requires a
/// writable [`HostDirFs`].
pub const O_CREAT: i32 = 0o100;
/// Linux `O_TRUNC`: truncate the file to zero length. Requires a writable
/// [`HostDirFs`].
pub const O_TRUNC: i32 = 0o1000;
/// Linux `O_APPEND`: every write goes to the end of the file.
pub const O_APPEND: i32 = 0o2000;
/// Linux `O_DIRECTORY`: fail unless the path is a directory.
pub const O_DIRECTORY: i32 = 0o200000;
/// Linux `O_EXCL`: with [`O_CREAT`], fail if the path already exists.
pub const O_EXCL: i32 = 0o200;

/// Read and write permission recorded on a [`HostDirFs`] fd when it is
/// opened.
///
/// Derived from the access mode (`flags & 3`): [`O_RDONLY`](crate::vfs::O_RDONLY)
/// and the invalid value 3 give read only, [`O_WRONLY`] gives write only,
/// and [`O_RDWR`] gives both. `read` and `write` on the fd check these flags
/// and nothing else.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct FileRights {
    /// The fd may be read.
    pub read: bool,
    /// The fd may be written.
    pub write: bool,
}

impl FileRights {
    fn from_flags(flags: i32) -> Self {
        match flags & 0o3 {
            O_WRONLY => Self { read: false, write: true },
            O_RDWR => Self { read: true, write: true },
            _ => Self { read: true, write: false }, // O_RDONLY
        }
    }
}

/// A directory entry returned by [`VirtualFs::readdir`].
#[derive(Clone, Debug)]
pub struct DirEntry {
    /// File name within the directory, not a path. [`HostDirFs`] converts
    /// non-UTF-8 host names lossily (invalid sequences become U+FFFD), so
    /// such entries cannot be opened by the reported name.
    pub name: String,
    /// Linux `d_type`, such as [`DT_REG`], [`DT_DIR`], or [`DT_LNK`].
    pub d_type: u8,
}

/// `d_type` for a directory.
pub const DT_DIR: u8 = 4;
/// `d_type` for a regular file. [`HostDirFs`] also reports FIFOs, sockets,
/// and devices with this value.
pub const DT_REG: u8 = 8;
/// `d_type` for a symbolic link.
pub const DT_LNK: u8 = 10;

// ---------------------------------------------------------------------
// HostDirFs — confined real-directory access
// ---------------------------------------------------------------------

#[derive(Debug)]
struct HostOpen {
    file: File,
    rights: FileRights,
    is_dir: bool,
    /// Canonical host path (for readdir / fstat without re-resolving).
    real: PathBuf,
    /// `getdents64` is stateful: once the directory's entries have been
    /// handed out, subsequent `readdir` calls return empty so the guest
    /// sees EOF (returning the full list every call is an infinite loop
    /// for a guest that reads until 0 — e.g. CPython's path scan).
    dents_done: bool,
}

/// Backend that exposes one host directory, the mount root, to the guest.
///
/// Guest paths name files under the root, and `/` is the root itself.
/// Absolute paths ignore `dirfd`; a relative path is resolved from the root
/// when `dirfd` is [`AT_FDCWD`] and returns
/// [`VfsError::Unsupported`] otherwise. The empty path returns
/// [`VfsError::NotFound`]. Host operations run with the host process's own
/// permissions.
///
/// # Read-only and writable mode
///
/// The backend is read-only unless built with
/// [`writable(true)`](Self::writable). A read-only backend returns
/// [`VfsError::Denied`] from `openat` with `O_WRONLY`, `O_RDWR`, [`O_CREAT`],
/// or [`O_TRUNC`], before the path is resolved, and from `unlinkat`. A
/// writable backend lets the guest create, truncate, overwrite, and delete
/// any regular file, symbolic link, or empty directory under the root, but
/// not the root itself.
///
/// # Path resolution
///
/// The guest path is first normalized lexically: it must be UTF-8
/// ([`VfsError::Invalid`] otherwise), `.` and empty components are dropped,
/// each `..` removes the previous component, a `..` above the root returns
/// [`VfsError::Denied`], and a leading `/` is ignored.
///
/// On Linux 5.6 and later the kernel then resolves the result relative to a
/// descriptor for the root, with `openat2(2)` and `RESOLVE_BENEATH |
/// RESOLVE_NO_MAGICLINKS` ([`kernel_confined`](Self::kernel_confined)
/// reports this). No step of the lookup can leave the root, even while
/// another process changes the tree, and every file is opened, stat'ed,
/// listed, and unlinked through descriptors rather than host paths. A
/// symbolic link is followed only if it is relative and stays inside the
/// root; an absolute link, or one that climbs out, returns
/// [`VfsError::Denied`], even if it is dangling or points back inside. The
/// rules for creating files and opening links below are otherwise the same.
///
/// Elsewhere, or when the kernel refuses `openat2` (for example under a
/// seccomp filter), the backend falls back to the path checks below.
///
/// # Path checks
///
/// Without kernel confinement, `openat`, `statat`, and `unlinkat` check the
/// guest path as follows:
///
/// 1. The path must be UTF-8, or [`VfsError::Invalid`] is returned.
/// 2. `.` and empty components are dropped and each `..` removes the
///    previous component. A `..` above the root returns
///    [`VfsError::Denied`]. A leading `/` is ignored. (Under a
///    [`MountTable`], paths arrive already normalized and contain no `..`.)
/// 3. The parent directory of the final component is canonicalized, which
///    resolves every symbolic link in it, and must equal the root or lie
///    beneath it, or [`VfsError::Denied`] is returned.
/// 4. The final component is looked up in that parent without following a
///    symbolic link:
///    - `unlinkat` removes the entry itself. A symbolic link is removed,
///      never its target.
///    - `openat` with [`O_CREAT`] on a missing entry creates it with
///      exclusive-create semantics (`O_CREAT | O_EXCL`), so the kernel
///      refuses to follow anything that appears at that name. `openat` with
///      [`O_CREAT`] on a symbolic link, dangling or not, returns
///      [`VfsError::Denied`].
///    - Otherwise (`openat` without [`O_CREAT`], and `statat`), a symbolic
///      link is canonicalized and its target must exist under the root
///      ([`VfsError::NotFound`] if it does not exist, [`VfsError::Denied`] if
///      it is outside).
///
/// # What the checks do not cover
///
/// - **Race with other host processes, without kernel confinement.** The
///   path checks and the later open, stat, or unlink are separate system
///   calls on host paths. If another process replaces a directory under the
///   root with a symbolic link between them, the operation can follow the
///   new link outside the root. Newly created files are not affected,
///   because exclusive create does not follow a link at the final
///   component. The guest cannot cause the race itself, because no syscall
///   handled by [`crate::LinuxLike`] creates links or renames files. Kernel
///   confinement closes this race.
/// - **Hard links.** A hard link under the root to a file elsewhere is
///   indistinguishable from a regular file and is opened like one.
/// - **Special files.** FIFOs, sockets, and device nodes under the root are
///   opened like regular files. Opening a FIFO blocks the guest's thread
///   until a writer opens it.
/// - **Resource limits.** Each open fd holds a host file descriptor until
///   the guest closes it or the backend is dropped. At most
///   [`max_open_files`](Self::max_open_files) (default
///   [`DEFAULT_MAX_OPEN_FILES`]) are open at once; another `openat` returns
///   [`VfsError::TooManyFiles`]. File sizes and disk usage are not limited.
///
/// # Other behavior
///
/// - Directories can be opened only without write intent, for `readdir`;
///   write intent returns [`VfsError::IsDir`]. [`O_DIRECTORY`] on a
///   non-directory returns [`VfsError::NotDir`].
/// - [`O_EXCL`] with [`O_CREAT`] returns [`VfsError::Exists`] for an
///   existing entry. [`O_APPEND`] is honored for writable fds. `O_NOFOLLOW`
///   and other flags are ignored. `mode` is ignored, so new files get the
///   host process's default permissions.
/// - `unlinkat` without [`AT_REMOVEDIR`] returns
///   [`VfsError::IsDir`] for a directory. With it, a non-directory returns
///   [`VfsError::NotDir`], a non-empty directory [`VfsError::NotEmpty`], and
///   the root [`VfsError::Busy`]. Other flag bits return
///   [`VfsError::Invalid`].
/// - `read` on a directory returns [`VfsError::IsDir`]; `read` on a
///   write-only fd and `write` on a read-only fd return [`VfsError::BadFd`],
///   as Linux does. Reads and writes are single host calls and can be short.
/// - `lseek` to a negative offset returns [`VfsError::Invalid`]. On a directory
///   fd, only `lseek(fd, 0, SEEK_SET)` is accepted; it rewinds `readdir`.
/// - `readdir` returns every entry except `.` and `..` on the first call for
///   an fd (or after a rewind) and an empty list afterwards. Entries are
///   listed by host path at that time.
/// - `fstat` and `statat` report `S_IFDIR | 0o755` for directories and
///   `S_IFREG | 0o644` for everything else, with the host size and inode
///   number. Host permission bits are not reported. `statat` reports the
///   target of a symbolic link, never the link.
/// - Host errors map to the [`VfsError`] variant of the same kind
///   (not found, permission denied, exists, not a directory, is a
///   directory, not empty, busy) and to [`VfsError::Invalid`] otherwise.
#[derive(Debug)]
pub struct HostDirFs {
    /// Canonicalized mount root. All resolution is confined beneath it.
    root: PathBuf,
    writable: bool,
    open: HashMap<i32, HostOpen>,
    /// Most fds open at once; see [`max_open_files`](Self::max_open_files).
    max_open: usize,
    /// The root, opened `O_PATH`, when the kernel supports `openat2` with
    /// `RESOLVE_BENEATH`; every path is then resolved by the kernel relative
    /// to it. `None` uses the path checks.
    #[cfg(target_os = "linux")]
    root_fd: Option<std::os::fd::OwnedFd>,
}

/// Default for [`HostDirFs::max_open_files`].
pub const DEFAULT_MAX_OPEN_FILES: usize = 256;

impl HostDirFs {
    /// Create a read-only backend rooted at `host_dir`.
    ///
    /// `host_dir` is canonicalized once, resolving symbolic links, and the
    /// result is the root for the backend's lifetime.
    ///
    /// # Errors
    ///
    /// [`VfsError::NotFound`] if `host_dir` cannot be canonicalized (for
    /// example, it does not exist or a component is not searchable), and
    /// [`VfsError::Invalid`] if it is not a directory.
    pub fn new(host_dir: impl AsRef<Path>) -> Result<Self, VfsError> {
        let root = std::fs::canonicalize(host_dir.as_ref()).map_err(|_| VfsError::NotFound)?;
        if !root.is_dir() {
            return Err(VfsError::Invalid);
        }
        Ok(Self {
            #[cfg(target_os = "linux")]
            root_fd: confined::open_root(&root),
            root,
            writable: false,
            open: HashMap::new(),
            max_open: DEFAULT_MAX_OPEN_FILES,
        })
    }

    /// Set the most fds the guest may have open in this backend at once
    /// (default [`DEFAULT_MAX_OPEN_FILES`]). Each one holds a host file
    /// descriptor. `openat` beyond the limit returns
    /// [`VfsError::TooManyFiles`] (`EMFILE`) before touching the path.
    #[must_use]
    pub fn max_open_files(mut self, n: usize) -> Self {
        self.max_open = n;
        self
    }

    /// Whether the kernel confines path resolution (`openat2` with
    /// `RESOLVE_BENEATH`, Linux 5.6 and later). If `false`, the path checks
    /// under "Path checks" apply instead.
    #[must_use]
    pub fn kernel_confined(&self) -> bool {
        #[cfg(target_os = "linux")]
        {
            self.root_fd.is_some()
        }
        #[cfg(not(target_os = "linux"))]
        {
            false
        }
    }

    /// Use the path checks even when the kernel could confine resolution.
    /// Meant for testing the fallback; it gives weaker guarantees.
    #[must_use]
    #[cfg_attr(not(target_os = "linux"), allow(unused_mut))]
    pub fn without_kernel_confinement(mut self) -> Self {
        #[cfg(target_os = "linux")]
        {
            self.root_fd = None;
        }
        self
    }

    /// Set whether the guest may create, write, truncate, and delete files
    /// under the root (`true`), or only read (`false`, the default).
    #[must_use]
    pub fn writable(mut self, on: bool) -> Self {
        self.writable = on;
        self
    }

    /// Map a guest path to a host path under the root.
    ///
    /// Applies the checks listed under "Path checks" on [`HostDirFs`] and
    /// returns:
    ///
    /// - for an existing entry that is not a symbolic link, its canonical
    ///   path;
    /// - for a symbolic link, its canonical target if that exists and is
    ///   under the root ([`VfsError::Denied`] if it is outside,
    ///   [`VfsError::NotFound`] if it does not exist). With `for_create`, a
    ///   symbolic link returns [`VfsError::Denied`] instead;
    /// - for a missing entry, its path below the canonical parent if
    ///   `for_create` is set, otherwise [`VfsError::NotFound`].
    ///
    /// The returned path is valid only at the time of the call; see "What
    /// the checks do not cover". This method always applies the path checks,
    /// even when the backend itself is kernel-confined.
    ///
    /// # Errors
    ///
    /// [`VfsError::Invalid`] for a non-UTF-8 path, [`VfsError::Denied`] if
    /// the path, its parent, or a followed link is outside the root,
    /// [`VfsError::NotFound`] if the path or its parent does not exist, and
    /// [`VfsError::NotDir`] if a parent component is not a directory.
    pub fn resolve(&self, guest_path: &[u8], for_create: bool) -> Result<PathBuf, VfsError> {
        let (entry, md) = self.locate(guest_path)?;
        match md {
            None if for_create => Ok(entry),
            None => Err(VfsError::NotFound),
            Some(md) if md.file_type().is_symlink() => {
                if for_create {
                    return Err(VfsError::Denied);
                }
                self.follow_link(&entry)
            }
            Some(_) => Ok(entry),
        }
    }

    /// Locate the directory entry a guest path names, without following a
    /// symbolic link at the final component.
    ///
    /// Returns the entry's host path (the canonical parent joined with the
    /// final name, or the root for `/`) and its `symlink_metadata`, or
    /// `None` if the entry does not exist.
    fn locate(&self, guest_path: &[u8]) -> Result<(PathBuf, Option<std::fs::Metadata>), VfsError> {
        let p = std::str::from_utf8(guest_path).map_err(|_| VfsError::Invalid)?;
        let rel = lexical_confine(p)?; // relative, guaranteed no `..`
        let entry = match (rel.parent(), rel.file_name()) {
            (Some(parent), Some(leaf)) => {
                // Every symbolic link in the parent is resolved here, and the
                // result must still be under the root.
                let cparent = std::fs::canonicalize(self.root.join(parent)).map_err(map_io)?;
                if !self.contains(&cparent) {
                    return Err(VfsError::Denied);
                }
                cparent.join(leaf)
            }
            _ => self.root.clone(),
        };
        match std::fs::symlink_metadata(&entry) {
            Ok(md) => Ok((entry, Some(md))),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok((entry, None)),
            Err(e) => Err(map_io(e)),
        }
    }

    /// Canonicalize the symbolic link at `link` and require the target to
    /// exist under the root.
    fn follow_link(&self, link: &Path) -> Result<PathBuf, VfsError> {
        let target = std::fs::canonicalize(link).map_err(map_io)?;
        if self.contains(&target) { Ok(target) } else { Err(VfsError::Denied) }
    }

    fn contains(&self, p: &Path) -> bool {
        p == self.root || p.starts_with(&self.root)
    }

    fn alloc_fd(&mut self) -> Result<i32, VfsError> {
        crate::vfs::lowest_free_fd(&self.open)
    }

    fn insert_open(&mut self, open: HostOpen) -> Result<i32, VfsError> {
        if self.open.len() >= self.max_open {
            return Err(VfsError::TooManyFiles);
        }
        let fd = self.alloc_fd()?;
        self.open.insert(fd, open);
        Ok(fd)
    }
}

/// Reject a relative path with a `dirfd` other than [`AT_FDCWD`]: the
/// backends here do not track which directory an fd names, so resolving it
/// from `/` would reach a different file than Linux would. Also rejects the
/// empty path, which Linux reports as `ENOENT`.
fn check_path_arg(dirfd: i32, path: &[u8]) -> Result<(), VfsError> {
    if path.is_empty() {
        return Err(VfsError::NotFound);
    }
    if path[0] != b'/' && dirfd != AT_FDCWD {
        return Err(VfsError::Unsupported);
    }
    Ok(())
}

/// Lexically normalize a guest path into a root-relative `PathBuf`,
/// rejecting any `..` that climbs above the root. Absolute guest paths
/// are treated as relative to the mount root (the guest's `/` is the
/// mount).
fn lexical_confine(path: &str) -> Result<PathBuf, VfsError> {
    let mut out = PathBuf::new();
    let mut depth = 0i32;
    for comp in Path::new(path).components() {
        match comp {
            Component::RootDir | Component::Prefix(_) => {} // guest-absolute → root-relative
            Component::CurDir => {}
            Component::ParentDir => {
                if depth == 0 {
                    return Err(VfsError::Denied); // escape above the mount root
                }
                depth -= 1;
                out.pop();
            }
            Component::Normal(seg) => {
                depth += 1;
                out.push(seg);
            }
        }
    }
    Ok(out)
}

impl VirtualFs for HostDirFs {
    fn openat(&mut self, dirfd: i32, path: &[u8], flags: i32, _mode: u32) -> Result<i32, VfsError> {
        check_path_arg(dirfd, path)?;
        let rights = FileRights::from_flags(flags);
        let create = (flags & O_CREAT) != 0;
        let wants_write = rights.write || (flags & (O_CREAT | O_TRUNC)) != 0;
        if wants_write && !self.writable {
            return Err(VfsError::Denied);
        }
        if self.open.len() >= self.max_open {
            return Err(VfsError::TooManyFiles);
        }
        #[cfg(target_os = "linux")]
        if let Some(root) = &self.root_fd {
            let rel = confined::relative(path)?;
            let (file, is_dir) = confined::open(root, &rel, flags, rights, wants_write)?;
            let real = self.root.join(&rel);
            return self.insert_open(HostOpen { file, rights, is_dir, real, dents_done: false });
        }
        let (entry, md) = self.locate(path)?;

        let real = match md {
            None => {
                if !create {
                    return Err(VfsError::NotFound);
                }
                if (flags & O_DIRECTORY) != 0 {
                    return Err(VfsError::Invalid);
                }
                // `create_new` is O_CREAT|O_EXCL: the kernel creates the leaf
                // in the already-checked parent and fails with EEXIST rather
                // than follow anything (including a symbolic link) that
                // appeared there since `locate`. The host handle is opened
                // for writing because `create_new` requires it; the guest's
                // access is still limited by `rights`.
                let mut opts = OpenOptions::new();
                opts.read(rights.read).write(true).create_new(true);
                if (flags & O_APPEND) != 0 {
                    opts.append(true);
                }
                let file = opts.open(&entry).map_err(map_io)?;
                return self.insert_open(HostOpen { file, rights, is_dir: false, real: entry, dents_done: false });
            }
            Some(md) if md.file_type().is_symlink() => {
                // Never create, truncate, or exclusively open through a link.
                if create {
                    return Err(VfsError::Denied);
                }
                self.follow_link(&entry)?
            }
            Some(_) => {
                if create && (flags & O_EXCL) != 0 {
                    return Err(VfsError::Exists);
                }
                entry
            }
        };

        // Existing file or directory at a canonical path under the root.
        let md = std::fs::metadata(&real).map_err(map_io)?;
        if md.is_dir() {
            if wants_write {
                return Err(VfsError::IsDir);
            }
            let file = File::open(&real).map_err(map_io)?;
            return self.insert_open(HostOpen { file, rights, is_dir: true, real, dents_done: false });
        }
        if (flags & O_DIRECTORY) != 0 {
            return Err(VfsError::NotDir);
        }
        let mut opts = OpenOptions::new();
        opts.read(rights.read).write(rights.write);
        if (flags & O_TRUNC) != 0 {
            opts.truncate(true);
        }
        if rights.write && (flags & O_APPEND) != 0 {
            opts.append(true);
        }
        let file = opts.open(&real).map_err(map_io)?;
        self.insert_open(HostOpen { file, rights, is_dir: false, real, dents_done: false })
    }

    fn close(&mut self, fd: i32) -> Result<(), VfsError> {
        self.open.remove(&fd).map(|_| ()).ok_or(VfsError::BadFd)
    }

    fn read(&mut self, fd: i32, buf: &mut [u8]) -> Result<usize, VfsError> {
        let f = self.open.get_mut(&fd).ok_or(VfsError::BadFd)?;
        // As Linux: EISDIR for a directory, EBADF for a write-only fd.
        if f.is_dir {
            return Err(VfsError::IsDir);
        }
        if !f.rights.read {
            return Err(VfsError::BadFd);
        }
        f.file.read(buf).map_err(map_io)
    }

    fn write(&mut self, fd: i32, buf: &[u8]) -> Result<usize, VfsError> {
        let f = self.open.get_mut(&fd).ok_or(VfsError::BadFd)?;
        if !f.rights.write {
            return Err(VfsError::BadFd); // EBADF, as Linux
        }
        f.file.write(buf).map_err(map_io)
    }

    fn lseek(&mut self, fd: i32, offset: i64, whence: i32) -> Result<i64, VfsError> {
        use crate::vfs::{SEEK_CUR, SEEK_END, SEEK_SET};
        let f = self.open.get_mut(&fd).ok_or(VfsError::BadFd)?;
        if f.is_dir {
            // Only rewinding (`rewinddir`) is supported on a directory.
            if whence == SEEK_SET && offset == 0 {
                f.dents_done = false;
                return Ok(0);
            }
            return Err(VfsError::Invalid);
        }
        let pos = match whence {
            SEEK_SET if offset < 0 => return Err(VfsError::Invalid),
            SEEK_SET => SeekFrom::Start(offset as u64),
            SEEK_CUR => SeekFrom::Current(offset),
            SEEK_END => SeekFrom::End(offset),
            _ => return Err(VfsError::Invalid),
        };
        f.file.seek(pos).map(|n| n as i64).map_err(map_io)
    }

    fn fstat(&mut self, fd: i32) -> Result<VfsStat, VfsError> {
        let f = self.open.get(&fd).ok_or(VfsError::BadFd)?;
        let md = f.file.metadata().map_err(map_io)?;
        Ok(VfsStat {
            mode: if f.is_dir { mode::S_IFDIR | 0o755 } else { mode::S_IFREG | 0o644 },
            size: md.size(),
            ino: md.ino(),
        })
    }

    fn statat(&mut self, dirfd: i32, path: &[u8]) -> Result<VfsStat, VfsError> {
        check_path_arg(dirfd, path)?;
        #[cfg(target_os = "linux")]
        if let Some(root) = &self.root_fd {
            return confined::statat(root, &confined::relative(path)?);
        }
        let real = self.resolve(path, false)?;
        let md = std::fs::metadata(&real).map_err(map_io)?;
        let mode_bits = if md.is_dir() {
            mode::S_IFDIR | 0o755
        } else {
            mode::S_IFREG | 0o644
        };
        Ok(VfsStat { mode: mode_bits, size: md.size(), ino: md.ino() })
    }

    fn readdir(&mut self, fd: i32) -> Result<Vec<DirEntry>, VfsError> {
        let f = self.open.get_mut(&fd).ok_or(VfsError::BadFd)?;
        if !f.is_dir {
            return Err(VfsError::Invalid);
        }
        // Stateful: hand out the entries once, then EOF (empty).
        if f.dents_done {
            return Ok(Vec::new());
        }
        f.dents_done = true;
        let f = self.open.get(&fd).unwrap();
        #[cfg(target_os = "linux")]
        if self.root_fd.is_some() {
            return confined::readdir(&f.file);
        }
        let mut out = Vec::new();
        for entry in std::fs::read_dir(&f.real).map_err(map_io)? {
            let entry = entry.map_err(map_io)?;
            let ft = entry.file_type().map_err(map_io)?;
            let d_type = if ft.is_dir() {
                DT_DIR
            } else if ft.is_symlink() {
                DT_LNK
            } else {
                DT_REG
            };
            out.push(DirEntry { name: entry.file_name().to_string_lossy().into_owned(), d_type });
        }
        Ok(out)
    }

    fn unlinkat(&mut self, dirfd: i32, path: &[u8], flags: i32) -> Result<(), VfsError> {
        if (flags & !AT_REMOVEDIR) != 0 {
            return Err(VfsError::Invalid);
        }
        check_path_arg(dirfd, path)?;
        if !self.writable {
            return Err(VfsError::Denied);
        }
        #[cfg(target_os = "linux")]
        if let Some(root) = &self.root_fd {
            return confined::unlinkat(root, &confined::relative(path)?, flags);
        }
        // The final component is not followed: a symbolic link is removed
        // itself, and its target is never touched.
        let (entry, md) = self.locate(path)?;
        let md = md.ok_or(VfsError::NotFound)?;
        if (flags & AT_REMOVEDIR) != 0 {
            if !md.is_dir() {
                return Err(VfsError::NotDir);
            }
            if entry == self.root {
                return Err(VfsError::Busy);
            }
            std::fs::remove_dir(&entry).map_err(map_io)
        } else {
            if md.is_dir() {
                return Err(VfsError::IsDir);
            }
            std::fs::remove_file(&entry).map_err(map_io)
        }
    }
}

/// Kernel-confined path resolution: every guest path is resolved by
/// `openat2(2)` relative to the root's `O_PATH` descriptor with
/// `RESOLVE_BENEATH | RESOLVE_NO_MAGICLINKS`, so no step of the lookup,
/// including symbolic links met along the way, can leave the root, even if
/// another process changes the tree concurrently.
#[cfg(target_os = "linux")]
mod confined {
    use super::{DirEntry, FileRights, VfsError, VfsStat, DT_DIR, DT_LNK, DT_REG, O_APPEND, O_CREAT, O_DIRECTORY, O_EXCL, O_TRUNC};
    use crate::vfs::{AT_REMOVEDIR, mode};
    use rustix::fs::{AtFlags, FileType, Mode, OFlags, ResolveFlags};
    use rustix::io::Errno;
    use std::fs::File;
    use std::os::fd::{AsFd, OwnedFd};
    use std::path::{Path, PathBuf};

    const RESOLVE: ResolveFlags = ResolveFlags::BENEATH.union(ResolveFlags::NO_MAGICLINKS);

    /// The root opened `O_PATH`, if `openat2` with `RESOLVE_BENEATH` works
    /// on this kernel (Linux 5.6 or later, and not blocked by a seccomp
    /// filter).
    pub(super) fn open_root(root: &Path) -> Option<OwnedFd> {
        let fd = rustix::fs::open(root, OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC, Mode::empty()).ok()?;
        rustix::fs::openat2(&fd, ".", OFlags::PATH | OFlags::CLOEXEC, Mode::empty(), RESOLVE).ok()?;
        Some(fd)
    }

    /// The guest path as a root-relative path with no `.` or `..`.
    pub(super) fn relative(path: &[u8]) -> Result<PathBuf, VfsError> {
        let p = std::str::from_utf8(path).map_err(|_| VfsError::Invalid)?;
        super::lexical_confine(p)
    }

    fn errno(e: Errno) -> VfsError {
        match e {
            // An escape from the root: `..` above it, an absolute symbolic
            // link, or a link whose target is outside.
            Errno::XDEV => VfsError::Denied,
            Errno::NOENT => VfsError::NotFound,
            Errno::ACCESS | Errno::PERM => VfsError::Denied,
            Errno::EXIST => VfsError::Exists,
            Errno::NOTDIR => VfsError::NotDir,
            Errno::ISDIR => VfsError::IsDir,
            Errno::NOTEMPTY => VfsError::NotEmpty,
            Errno::BUSY => VfsError::Busy,
            _ => VfsError::Invalid,
        }
    }

    /// `openat2` beneath `root`. The kernel returns `EAGAIN` when a
    /// concurrent rename or mount could have let `..` escape; retry a few
    /// times, then give up.
    fn open_at(root: &OwnedFd, rel: &Path, flags: OFlags, mode: Mode) -> Result<OwnedFd, VfsError> {
        let path = if rel.as_os_str().is_empty() { Path::new(".") } else { rel };
        for _ in 0..16 {
            match rustix::fs::openat2(root, path, flags | OFlags::CLOEXEC, mode, RESOLVE) {
                Err(Errno::AGAIN) => continue,
                r => return r.map_err(errno),
            }
        }
        Err(VfsError::Busy)
    }

    fn file_type(fd: impl AsFd) -> Result<FileType, VfsError> {
        rustix::fs::fstat(fd).map(|st| FileType::from_raw_mode(st.st_mode)).map_err(errno)
    }

    fn access(read: bool, write: bool) -> OFlags {
        match (read, write) {
            (true, true) => OFlags::RDWR,
            (false, true) => OFlags::WRONLY,
            _ => OFlags::RDONLY,
        }
    }

    /// Open `rel` with the guest's `flags`, following the same rules as the
    /// path-checked backend: create only with exclusive semantics, never
    /// create or truncate through a symbolic link, open directories only
    /// for reading. Returns the file and whether it is a directory.
    pub(super) fn open(
        root: &OwnedFd,
        rel: &Path,
        flags: i32,
        rights: FileRights,
        wants_write: bool,
    ) -> Result<(File, bool), VfsError> {
        let create = flags & O_CREAT != 0;
        // The entry itself, without following a final symbolic link.
        let leaf = match open_at(root, rel, OFlags::PATH | OFlags::NOFOLLOW, Mode::empty()) {
            Err(VfsError::NotFound) if create => {
                if flags & O_DIRECTORY != 0 {
                    return Err(VfsError::Invalid);
                }
                // O_CREAT | O_EXCL: the kernel never follows anything at the
                // final component. Opened for writing as the path-checked
                // backend does; the guest is still limited by `rights`.
                let mut f = access(rights.read, true) | OFlags::CREATE | OFlags::EXCL;
                if flags & O_APPEND != 0 {
                    f |= OFlags::APPEND;
                }
                let fd = open_at(root, rel, f, Mode::from_raw_mode(0o666))?;
                return Ok((File::from(fd), false));
            }
            r => r?,
        };
        if file_type(&leaf)? == FileType::Symlink {
            if create {
                return Err(VfsError::Denied);
            }
        } else if create && flags & O_EXCL != 0 {
            return Err(VfsError::Exists);
        }
        // What it names, following links inside the root only.
        let target = open_at(root, rel, OFlags::PATH, Mode::empty())?;
        if file_type(&target)? == FileType::Directory {
            if wants_write {
                return Err(VfsError::IsDir);
            }
            let fd = open_at(root, rel, OFlags::RDONLY | OFlags::DIRECTORY, Mode::empty())?;
            return Ok((File::from(fd), true));
        }
        if flags & O_DIRECTORY != 0 {
            return Err(VfsError::NotDir);
        }
        let mut f = access(rights.read, rights.write);
        if flags & O_TRUNC != 0 {
            f |= OFlags::TRUNC;
        }
        if rights.write && flags & O_APPEND != 0 {
            f |= OFlags::APPEND;
        }
        // A directory swapped in since the check is refused by the kernel
        // for write access and listed nowhere, so the type can only change
        // from what was checked to another non-directory.
        let fd = open_at(root, rel, f, Mode::empty())?;
        Ok((File::from(fd), false))
    }

    pub(super) fn statat(root: &OwnedFd, rel: &Path) -> Result<VfsStat, VfsError> {
        let fd = open_at(root, rel, OFlags::PATH, Mode::empty())?;
        let st = rustix::fs::fstat(&fd).map_err(errno)?;
        let dir = FileType::from_raw_mode(st.st_mode) == FileType::Directory;
        Ok(VfsStat {
            mode: if dir { mode::S_IFDIR | 0o755 } else { mode::S_IFREG | 0o644 },
            size: st.st_size as u64,
            ino: st.st_ino,
        })
    }

    /// Entries of an open directory, read through its descriptor.
    pub(super) fn readdir(dir: &File) -> Result<Vec<DirEntry>, VfsError> {
        let mut d = rustix::fs::Dir::read_from(dir).map_err(errno)?;
        let mut out = Vec::new();
        while let Some(entry) = d.read() {
            let entry = entry.map_err(errno)?;
            let name = entry.file_name().to_bytes();
            if name == b"." || name == b".." {
                continue;
            }
            let ft = match entry.file_type() {
                FileType::Unknown => rustix::fs::statat(dir, entry.file_name(), AtFlags::SYMLINK_NOFOLLOW)
                    .map(|st| FileType::from_raw_mode(st.st_mode))
                    .map_err(errno)?,
                t => t,
            };
            let d_type = match ft {
                FileType::Directory => DT_DIR,
                FileType::Symlink => DT_LNK,
                _ => DT_REG,
            };
            out.push(DirEntry { name: String::from_utf8_lossy(name).into_owned(), d_type });
        }
        Ok(out)
    }

    /// Remove the final component of `rel` from its parent, which the kernel
    /// resolves beneath the root. The component itself is never followed.
    pub(super) fn unlinkat(root: &OwnedFd, rel: &Path, flags: i32) -> Result<(), VfsError> {
        let remove_dir = flags & AT_REMOVEDIR != 0;
        let (Some(parent), Some(leaf)) = (rel.parent(), rel.file_name()) else {
            // The root itself.
            return Err(if remove_dir { VfsError::Busy } else { VfsError::IsDir });
        };
        let dir = open_at(root, parent, OFlags::PATH | OFlags::DIRECTORY, Mode::empty())?;
        let st = rustix::fs::statat(&dir, leaf, AtFlags::SYMLINK_NOFOLLOW).map_err(errno)?;
        let is_dir = FileType::from_raw_mode(st.st_mode) == FileType::Directory;
        match (remove_dir, is_dir) {
            (true, false) => Err(VfsError::NotDir),
            (false, true) => Err(VfsError::IsDir),
            (true, true) => rustix::fs::unlinkat(&dir, leaf, AtFlags::REMOVEDIR).map_err(errno),
            (false, false) => rustix::fs::unlinkat(&dir, leaf, AtFlags::empty()).map_err(errno),
        }
    }
}

fn map_io(e: std::io::Error) -> VfsError {
    use std::io::ErrorKind;
    match e.kind() {
        ErrorKind::NotFound => VfsError::NotFound,
        ErrorKind::PermissionDenied => VfsError::Denied,
        ErrorKind::AlreadyExists => VfsError::Exists,
        ErrorKind::NotADirectory => VfsError::NotDir,
        ErrorKind::IsADirectory => VfsError::IsDir,
        ErrorKind::DirectoryNotEmpty => VfsError::NotEmpty,
        ErrorKind::ResourceBusy => VfsError::Busy,
        _ => VfsError::Invalid,
    }
}

// ---------------------------------------------------------------------
// Guest path normalization
// ---------------------------------------------------------------------

/// Lexically normalize a guest path to the absolute form [`MountTable`]
/// routes on.
///
/// The result always starts with `/`, has no empty, `.`, or `..`
/// components, and has no trailing `/` (except for `/` itself). Applying
/// the function to its own output returns the same string. The rules
/// follow Linux path resolution as seen by a guest whose current directory
/// is `/`:
///
/// - A relative path is resolved from `/`.
/// - Repeated `/` and `.` components are dropped.
/// - `..` removes the previous component; `..` at `/` stays at `/`.
///
/// Normalization is purely textual. It does not look at any filesystem, so
/// `a/link/..` becomes `a` even if `link` is a symbolic link, and a trailing
/// `/` that Linux would use to require a directory is dropped.
///
/// Callers must handle two cases before calling this, as [`MountTable`]
/// does: the empty path (Linux returns `ENOENT`; this function returns
/// `/`), and a relative path whose `dirfd` is not
/// [`AT_FDCWD`] ([`MountTable`] returns
/// [`VfsError::Unsupported`]). Non-UTF-8 paths cannot be passed;
/// [`MountTable`] returns [`VfsError::Invalid`] for them.
///
/// A permission check that compares a guest path against allowed prefixes
/// should call this function on the same bytes that it passes to
/// [`MountTable`], so the check and the routing see the same target.
///
/// ```
/// use risky_syscall::vfs_v2::normalize_guest_path;
///
/// assert_eq!(normalize_guest_path("/data/x/../secret"), "/data/secret");
/// assert_eq!(normalize_guest_path("/other/../data/./x//ok.txt"), "/data/x/ok.txt");
/// assert_eq!(normalize_guest_path("../../etc/passwd"), "/etc/passwd");
/// assert_eq!(normalize_guest_path("/data/"), "/data");
/// assert_eq!(normalize_guest_path(""), "/");
/// ```
#[must_use]
pub fn normalize_guest_path(path: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for comp in path.split('/') {
        match comp {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            name => parts.push(name),
        }
    }
    if parts.is_empty() {
        return "/".to_string();
    }
    let mut out = String::with_capacity(path.len() + 1);
    for part in parts {
        out.push('/');
        out.push_str(part);
    }
    out
}

// ---------------------------------------------------------------------
// MountTable — route by longest matching prefix, one fd namespace
// ---------------------------------------------------------------------

struct Mount {
    /// Normalized with [`normalize_guest_path`].
    prefix: String,
    fs: Box<dyn VirtualFs + Send>,
}

/// Backend that routes guest paths to child [`VirtualFs`] backends by path
/// prefix.
///
/// # Routing
///
/// Every path-taking method (`openat`, `statat`, `unlinkat`, `readlinkat`)
/// first rejects the empty path ([`VfsError::NotFound`]), a non-UTF-8 path
/// ([`VfsError::Invalid`]), and a relative path whose `dirfd` is not
/// [`AT_FDCWD`] ([`VfsError::Unsupported`]). It then
/// normalizes the path with [`normalize_guest_path`] and routes the result.
/// `/data/x/../secret` is therefore routed as `/data/secret`, and
/// `/other/../data/f` as `/data/f`.
///
/// A mount at normalized prefix `P` owns normalized path `S` if `S == P` or
/// `S` starts with `P` followed by `/`. A mount at `/` owns every path. The
/// longest matching prefix wins; among equal prefixes, the mount added last
/// wins. A path no mount owns returns [`VfsError::NotFound`]. The child
/// receives `S` with `P` removed (`/` if nothing remains), always absolute
/// and with no `..`, and `dirfd` set to [`AT_FDCWD`].
///
/// # File descriptors
///
/// `openat` returns a table-wide fd, the lowest of 3 or more that is not
/// open (as Linux allocates them), mapped to the child's own fd. Calls on that fd are forwarded to the child that
/// opened it. `close` removes the mapping even if the child's `close` fails.
/// [`Default`] is the same as [`MountTable::new`].
pub struct MountTable {
    mounts: Vec<Mount>,
    /// global fd -> (mount index, child fd)
    open: HashMap<i32, (usize, i32)>,
}

impl std::fmt::Debug for MountTable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MountTable")
            .field("mounts", &self.mounts.iter().map(|m| &m.prefix).collect::<Vec<_>>())
            .field("open_fds", &self.open.len())
            .finish_non_exhaustive()
    }
}

impl Default for MountTable {
    fn default() -> Self {
        Self::new()
    }
}

impl MountTable {
    /// Create a table with no mounts. Each `openat` returns the lowest fd of
    /// 3 or more that is not open, as Linux does.
    #[must_use]
    pub fn new() -> Self {
        Self { mounts: Vec::new(), open: HashMap::new() }
    }

    /// Add `fs` at guest path prefix `at`, such as `"/data"`, and return the
    /// table. `at` is normalized with [`normalize_guest_path`], so `"data/"`
    /// and `"/data"` are the same prefix. See "Routing" above for how
    /// overlapping prefixes are chosen.
    #[must_use]
    pub fn mount(mut self, at: impl Into<String>, fs: impl VirtualFs + Send + 'static) -> Self {
        let prefix = normalize_guest_path(&at.into());
        self.mounts.push(Mount { prefix, fs: Box::new(fs) });
        self
    }

    /// Normalize a guest path and pick the mount that owns it (longest
    /// prefix, last added on ties). Returns the mount index and the
    /// normalized path with the prefix removed (always absolute).
    fn route(&self, dirfd: i32, path: &[u8]) -> Result<(usize, String), VfsError> {
        check_path_arg(dirfd, path)?;
        let s = std::str::from_utf8(path).map_err(|_| VfsError::Invalid)?;
        let norm = normalize_guest_path(s);
        let mut best: Option<(usize, usize)> = None; // (mount idx, prefix len)
        for (i, m) in self.mounts.iter().enumerate() {
            let pfx = m.prefix.as_str();
            let matches = pfx == "/"
                || norm == pfx
                || (norm.starts_with(pfx) && norm.as_bytes().get(pfx.len()) == Some(&b'/'));
            if matches && best.is_none_or(|(_, l)| pfx.len() >= l) {
                best = Some((i, pfx.len()));
            }
        }
        let (i, len) = best.ok_or(VfsError::NotFound)?;
        let sub = if self.mounts[i].prefix == "/" {
            norm
        } else if norm.len() == len {
            "/".to_string()
        } else {
            norm[len..].to_string()
        };
        Ok((i, sub))
    }
}

impl VirtualFs for MountTable {
    fn openat(&mut self, dirfd: i32, path: &[u8], flags: i32, mode: u32) -> Result<i32, VfsError> {
        let (idx, sub) = self.route(dirfd, path)?;
        // The child sees an absolute path, so `dirfd` no longer matters.
        let child_fd = self.mounts[idx].fs.openat(AT_FDCWD, sub.as_bytes(), flags, mode)?;
        let g = match crate::vfs::lowest_free_fd(&self.open) {
            Ok(g) => g,
            Err(e) => {
                let _ = self.mounts[idx].fs.close(child_fd);
                return Err(e);
            }
        };
        self.open.insert(g, (idx, child_fd));
        Ok(g)
    }

    fn close(&mut self, fd: i32) -> Result<(), VfsError> {
        let (idx, cfd) = self.open.remove(&fd).ok_or(VfsError::BadFd)?;
        self.mounts[idx].fs.close(cfd)
    }

    fn read(&mut self, fd: i32, buf: &mut [u8]) -> Result<usize, VfsError> {
        let (idx, cfd) = *self.open.get(&fd).ok_or(VfsError::BadFd)?;
        self.mounts[idx].fs.read(cfd, buf)
    }

    fn write(&mut self, fd: i32, buf: &[u8]) -> Result<usize, VfsError> {
        let (idx, cfd) = *self.open.get(&fd).ok_or(VfsError::BadFd)?;
        self.mounts[idx].fs.write(cfd, buf)
    }

    fn lseek(&mut self, fd: i32, offset: i64, whence: i32) -> Result<i64, VfsError> {
        let (idx, cfd) = *self.open.get(&fd).ok_or(VfsError::BadFd)?;
        self.mounts[idx].fs.lseek(cfd, offset, whence)
    }

    fn fstat(&mut self, fd: i32) -> Result<VfsStat, VfsError> {
        let (idx, cfd) = *self.open.get(&fd).ok_or(VfsError::BadFd)?;
        self.mounts[idx].fs.fstat(cfd)
    }

    fn statat(&mut self, dirfd: i32, path: &[u8]) -> Result<VfsStat, VfsError> {
        let (idx, sub) = self.route(dirfd, path)?;
        self.mounts[idx].fs.statat(AT_FDCWD, sub.as_bytes())
    }

    fn readdir(&mut self, fd: i32) -> Result<Vec<DirEntry>, VfsError> {
        let (idx, cfd) = *self.open.get(&fd).ok_or(VfsError::BadFd)?;
        self.mounts[idx].fs.readdir(cfd)
    }

    fn unlinkat(&mut self, dirfd: i32, path: &[u8], flags: i32) -> Result<(), VfsError> {
        let (idx, sub) = self.route(dirfd, path)?;
        self.mounts[idx].fs.unlinkat(AT_FDCWD, sub.as_bytes(), flags)
    }

    fn readlinkat(&mut self, dirfd: i32, path: &[u8], buf: &mut [u8]) -> Result<usize, VfsError> {
        let (idx, sub) = self.route(dirfd, path)?;
        self.mounts[idx].fs.readlinkat(AT_FDCWD, sub.as_bytes(), buf)
    }
}

// ---------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------

#[cfg(test)]
mod tests {
    /// Every test runs twice: with the kernel confining resolution (where
    /// `openat2` is available) and with the path checks.
    macro_rules! suite {
        ($name:ident, $fallback:expr) => {
            mod $name {
                use super::super::*;
                use crate::vfs::{O_RDONLY, SEEK_SET};

                fn host(p: impl AsRef<Path>) -> HostDirFs {
                    let fs = HostDirFs::new(p).unwrap();
                    if $fallback { fs.without_kernel_confinement() } else { fs }
                }

                /// Whether this copy of the suite runs kernel-confined.
                fn kernel() -> bool {
                    host(std::env::temp_dir()).kernel_confined()
                }

    // Build a unique temp dir tree under the system temp dir. No external
    // dep — uses pid + a per-call counter for uniqueness.
    fn scratch(tag: &str) -> PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};
        static N: AtomicU64 = AtomicU64::new(0);
        let n = N.fetch_add(1, Ordering::Relaxed);
        let mut d = std::env::temp_dir();
        d.push(format!("risky-vfs-{}-{}-{}-{}", std::process::id(), module_path!().replace("::", "-"), tag, n));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn writefile(dir: &Path, rel: &str, contents: &str) {
        let p = dir.join(rel);
        if let Some(parent) = p.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        let mut f = File::create(&p).unwrap();
        f.write_all(contents.as_bytes()).unwrap();
    }

    #[test]
    fn hostdir_reads_a_confined_file() {
        let root = scratch("read");
        writefile(&root, "a.txt", "hello vfs");
        let mut fs = host(&root);
        let fd = fs.openat(AT_FDCWD, b"/a.txt", O_RDONLY, 0).unwrap();
        let mut buf = [0u8; 32];
        let n = fs.read(fd, &mut buf).unwrap();
        assert_eq!(&buf[..n], b"hello vfs");
        assert_eq!(fs.fstat(fd).unwrap().size, 9);
        fs.close(fd).unwrap();
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn hostdir_escape_attempts_all_denied() {
        let root = scratch("escape");
        std::fs::create_dir_all(root.join("sub")).unwrap();
        writefile(&root, "inside.txt", "ok");
        // A secret OUTSIDE the mount root (sibling of root).
        let outside = root.parent().unwrap().join(format!(
            "risky-vfs-secret-{}.txt",
            std::process::id()
        ));
        std::fs::write(&outside, "TOP SECRET").unwrap();

        let mut fs = host(&root);

        // 1. dot-dot climb out of the mount.
        assert!(matches!(
            fs.openat(AT_FDCWD, b"/../secret", O_RDONLY, 0),
            Err(VfsError::Denied)
        ), "../ escape must be denied");
        // 2. dot-dot to a specific outside file.
        let attack = format!("/../{}", outside.file_name().unwrap().to_str().unwrap());
        assert!(matches!(
            fs.openat(AT_FDCWD, attack.as_bytes(), O_RDONLY, 0),
            Err(VfsError::Denied)
        ), "targeted ../ escape must be denied");
        // 3. deep dot-dot.
        assert!(matches!(
            fs.openat(AT_FDCWD, b"/sub/../../../../etc/passwd", O_RDONLY, 0),
            Err(VfsError::Denied)
        ));
        // 4. absolute host path (guest-absolute is mount-relative, so this
        //    resolves under the mount and simply doesn't exist).
        assert!(matches!(
            fs.openat(AT_FDCWD, b"/etc/passwd", O_RDONLY, 0),
            Err(VfsError::NotFound)
        ));
        // 5. symlink inside the mount pointing OUTSIDE it.
        #[cfg(unix)]
        {
            let link = root.join("evil-link");
            std::os::unix::fs::symlink(&outside, &link).unwrap();
            assert!(matches!(
                fs.openat(AT_FDCWD, b"/evil-link", O_RDONLY, 0),
                Err(VfsError::Denied)
            ), "symlink-out escape must be denied");
        }
        // The legit inside file still opens.
        assert!(fs.openat(AT_FDCWD, b"/inside.txt", O_RDONLY, 0).is_ok());

        std::fs::remove_file(&outside).ok();
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn hostdir_fd_rights_block_writes_on_ro() {
        let root = scratch("rights");
        writefile(&root, "a.txt", "data");
        // read-only mount: any write-intent open is denied.
        let mut ro = host(&root);
        assert!(matches!(
            ro.openat(AT_FDCWD, b"/a.txt", O_WRONLY, 0),
            Err(VfsError::Denied)
        ), "write open on a read-only mount must be denied");

        // writable mount: RDWR opens, but a read-only fd still can't write.
        let mut rw = host(&root).writable(true);
        let rofd = rw.openat(AT_FDCWD, b"/a.txt", O_RDONLY, 0).unwrap();
        assert!(matches!(rw.write(rofd, b"x"), Err(VfsError::BadFd)),
            "write on an O_RDONLY fd must be refused (EBADF) by the rights mask");
        let rwfd = rw.openat(AT_FDCWD, b"/a.txt", O_RDWR, 0).unwrap();
        assert_eq!(rw.write(rwfd, b"XXXX").unwrap(), 4);
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn hostdir_create_and_unlink_when_writable() {
        let root = scratch("create");
        let mut fs = host(&root).writable(true);
        let fd = fs.openat(AT_FDCWD, b"/new.txt", O_WRONLY | O_CREAT, 0o644).unwrap();
        fs.write(fd, b"created").unwrap();
        fs.close(fd).unwrap();
        assert!(root.join("new.txt").exists());
        fs.unlinkat(AT_FDCWD, b"/new.txt", 0).unwrap();
        assert!(!root.join("new.txt").exists());
        // create outside the mount is refused at resolve time.
        assert!(matches!(
            fs.openat(AT_FDCWD, b"/../evil.txt", O_WRONLY | O_CREAT, 0o644),
            Err(VfsError::Denied)
        ));
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn hostdir_readdir_lists_entries() {
        let root = scratch("dir");
        writefile(&root, "one.txt", "1");
        writefile(&root, "two.txt", "2");
        std::fs::create_dir_all(root.join("sub")).unwrap();
        let mut fs = host(&root);
        let fd = fs.openat(AT_FDCWD, b"/", O_RDONLY, 0).unwrap();
        let mut names: Vec<String> = fs.readdir(fd).unwrap().into_iter().map(|e| e.name).collect();
        names.sort();
        assert_eq!(names, vec!["one.txt", "sub", "two.txt"]);
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn mount_table_routes_longest_prefix() {
        let root_a = scratch("mt-a");
        let root_b = scratch("mt-b");
        writefile(&root_a, "x", "from-a");
        writefile(&root_b, "y", "from-b");
        let mut mt = MountTable::new()
            .mount("/data", host(&root_a))
            .mount("/data/inner", host(&root_b));

        // /data/x -> mount A
        let fda = mt.openat(AT_FDCWD, b"/data/x", O_RDONLY, 0).unwrap();
        let mut buf = [0u8; 8];
        let n = mt.read(fda, &mut buf).unwrap();
        assert_eq!(&buf[..n], b"from-a");
        // /data/inner/y -> mount B (longer prefix wins)
        let fdb = mt.openat(AT_FDCWD, b"/data/inner/y", O_RDONLY, 0).unwrap();
        let n = mt.read(fdb, &mut buf).unwrap();
        assert_eq!(&buf[..n], b"from-b");
        // unmounted path -> NotFound
        assert!(matches!(mt.openat(AT_FDCWD, b"/nope", O_RDONLY, 0), Err(VfsError::NotFound)));
        // global fd namespace: the two fds differ.
        assert_ne!(fda, fdb);
        std::fs::remove_dir_all(&root_a).ok();
        std::fs::remove_dir_all(&root_b).ok();
    }

    /// A scratch dir with `root/` (the mount) and a sibling `outside/`.
    fn root_and_outside(tag: &str) -> (PathBuf, PathBuf, PathBuf) {
        let base = scratch(tag);
        let root = base.join("root");
        let outside = base.join("outside");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        (base, root, outside)
    }

    #[test]
    fn open_files_are_bounded() {
        let root = scratch("limit");
        writefile(&root, "a.txt", "a");
        let mut fs = host(&root).writable(true).max_open_files(2);
        let a = fs.openat(AT_FDCWD, b"/a.txt", O_RDONLY, 0).unwrap();
        let _b = fs.openat(AT_FDCWD, b"/", O_RDONLY, 0).unwrap();
        assert!(matches!(fs.openat(AT_FDCWD, b"/a.txt", O_RDONLY, 0), Err(VfsError::TooManyFiles)));
        // The limit is checked before the path is used: nothing is created.
        assert!(matches!(fs.openat(AT_FDCWD, b"/new.txt", O_WRONLY | O_CREAT, 0o644), Err(VfsError::TooManyFiles)));
        assert!(!root.join("new.txt").exists());
        fs.close(a).unwrap();
        fs.openat(AT_FDCWD, b"/a.txt", O_RDONLY, 0).unwrap();
        assert_eq!(HostDirFs::new(&root).unwrap().max_open, DEFAULT_MAX_OPEN_FILES);
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn relative_links_that_climb_out_are_denied() {
        let (base, root, outside) = root_and_outside("climb");
        std::fs::write(outside.join("secret"), "x").unwrap();
        std::fs::create_dir(root.join("d")).unwrap();
        std::os::unix::fs::symlink("../../outside/secret", root.join("d/up")).unwrap();
        std::os::unix::fs::symlink("../../outside", root.join("d/updir")).unwrap();
        let mut fs = host(&root);
        assert!(matches!(fs.openat(AT_FDCWD, b"/d/up", O_RDONLY, 0), Err(VfsError::Denied)));
        assert!(matches!(fs.openat(AT_FDCWD, b"/d/updir/secret", O_RDONLY, 0), Err(VfsError::Denied)));
        assert!(matches!(fs.statat(AT_FDCWD, b"/d/up"), Err(VfsError::Denied)));
        std::fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn create_through_dangling_symlink_is_denied() {
        let (base, root, outside) = root_and_outside("dangling");
        let target = outside.join("created.txt");
        std::os::unix::fs::symlink(&target, root.join("link")).unwrap();
        let mut fs = host(&root).writable(true);
        for flags in [O_WRONLY | O_CREAT, O_RDWR | O_CREAT | O_TRUNC, O_WRONLY | O_CREAT | O_EXCL] {
            assert!(matches!(fs.openat(AT_FDCWD, b"/link", flags, 0o644), Err(VfsError::Denied)));
        }
        assert!(!target.exists(), "create followed a dangling symlink out of the root");
        // Without O_CREAT, the path checks find nothing at a dangling link;
        // the kernel refuses the absolute link outright.
        let want = if kernel() { VfsError::Denied } else { VfsError::NotFound };
        let got = fs.openat(AT_FDCWD, b"/link", O_RDONLY, 0).unwrap_err();
        assert_eq!(std::mem::discriminant(&got), std::mem::discriminant(&want), "{got:?}");
        std::fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn create_never_follows_a_symlink_leaf_even_inside_the_root() {
        let (base, root, _) = root_and_outside("inner-link");
        writefile(&root, "real.txt", "keep");
        std::os::unix::fs::symlink(root.join("real.txt"), root.join("alias")).unwrap();
        let mut fs = host(&root).writable(true);
        assert!(matches!(
            fs.openat(AT_FDCWD, b"/alias", O_WRONLY | O_CREAT | O_TRUNC, 0o644),
            Err(VfsError::Denied)
        ));
        assert_eq!(std::fs::read_to_string(root.join("real.txt")).unwrap(), "keep");
        // Plain opens may still follow a link whose target is inside the
        // root. The kernel follows only relative links: an absolute one is
        // refused even when it points inside.
        if kernel() {
            assert!(matches!(fs.openat(AT_FDCWD, b"/alias", O_RDONLY, 0), Err(VfsError::Denied)));
        } else {
            let fd = fs.openat(AT_FDCWD, b"/alias", O_RDONLY, 0).unwrap();
            let mut buf = [0u8; 8];
            assert_eq!(fs.read(fd, &mut buf).unwrap(), 4);
        }
        std::os::unix::fs::symlink("real.txt", root.join("relative")).unwrap();
        let fd = fs.openat(AT_FDCWD, b"/relative", O_RDONLY, 0).unwrap();
        let mut buf = [0u8; 8];
        assert_eq!(fs.read(fd, &mut buf).unwrap(), 4);
        std::fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn create_under_a_parent_symlinked_outside_is_denied() {
        let (base, root, outside) = root_and_outside("parent-link");
        std::os::unix::fs::symlink(&outside, root.join("out")).unwrap();
        let mut fs = host(&root).writable(true);
        assert!(matches!(
            fs.openat(AT_FDCWD, b"/out/new.txt", O_WRONLY | O_CREAT, 0o644),
            Err(VfsError::Denied)
        ));
        assert!(!outside.join("new.txt").exists());
        std::fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn create_excl_reports_existing_files() {
        let (base, root, _) = root_and_outside("excl");
        writefile(&root, "a.txt", "x");
        let mut fs = host(&root).writable(true);
        assert!(matches!(
            fs.openat(AT_FDCWD, b"/a.txt", O_WRONLY | O_CREAT | O_EXCL, 0o644),
            Err(VfsError::Exists)
        ));
        assert!(fs.openat(AT_FDCWD, b"/b.txt", O_WRONLY | O_CREAT | O_EXCL, 0o644).is_ok());
        assert!(root.join("b.txt").exists());
        std::fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn unlink_removes_the_link_not_its_target() {
        let (base, root, outside) = root_and_outside("unlink-link");
        writefile(&root, "target.txt", "keep");
        writefile(&outside, "secret.txt", "keep");
        std::os::unix::fs::symlink(root.join("target.txt"), root.join("in-link")).unwrap();
        std::os::unix::fs::symlink(outside.join("secret.txt"), root.join("out-link")).unwrap();
        let mut fs = host(&root).writable(true);
        fs.unlinkat(AT_FDCWD, b"/in-link", 0).unwrap();
        fs.unlinkat(AT_FDCWD, b"/out-link", 0).unwrap();
        assert!(root.join("in-link").symlink_metadata().is_err());
        assert!(root.join("out-link").symlink_metadata().is_err());
        assert!(root.join("target.txt").exists(), "unlink removed the link's target");
        assert!(outside.join("secret.txt").exists(), "unlink removed a file outside the root");
        std::fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn unlink_through_a_parent_symlinked_outside_is_denied() {
        let (base, root, outside) = root_and_outside("unlink-parent");
        writefile(&outside, "secret.txt", "keep");
        std::os::unix::fs::symlink(&outside, root.join("out")).unwrap();
        let mut fs = host(&root).writable(true);
        assert!(matches!(fs.unlinkat(AT_FDCWD, b"/out/secret.txt", 0), Err(VfsError::Denied)));
        assert!(outside.join("secret.txt").exists());
        std::fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn unlink_refuses_the_root_and_honors_at_removedir() {
        use crate::vfs::AT_REMOVEDIR;
        let (base, root, _) = root_and_outside("removedir");
        writefile(&root, "f.txt", "x");
        writefile(&root, "full/inner.txt", "x");
        std::fs::create_dir_all(root.join("empty")).unwrap();
        std::fs::create_dir_all(root.join("empty2")).unwrap();
        std::os::unix::fs::symlink(root.join("empty2"), root.join("dirlink")).unwrap();
        let mut fs = host(&root).writable(true);

        assert!(matches!(fs.unlinkat(AT_FDCWD, b"/", 0), Err(VfsError::IsDir)));
        assert!(matches!(fs.unlinkat(AT_FDCWD, b"/", AT_REMOVEDIR), Err(VfsError::Busy)));
        // `..` is resolved lexically, so these name the root too.
        assert!(matches!(fs.unlinkat(AT_FDCWD, b"/missing/..", AT_REMOVEDIR), Err(VfsError::Busy)));
        assert!(matches!(fs.unlinkat(AT_FDCWD, b"/empty/..", AT_REMOVEDIR), Err(VfsError::Busy)));
        assert!(root.exists(), "the mount root was removed");

        assert!(matches!(fs.unlinkat(AT_FDCWD, b"/empty", 0), Err(VfsError::IsDir)));
        assert!(matches!(fs.unlinkat(AT_FDCWD, b"/f.txt", AT_REMOVEDIR), Err(VfsError::NotDir)));
        assert!(matches!(fs.unlinkat(AT_FDCWD, b"/dirlink", AT_REMOVEDIR), Err(VfsError::NotDir)));
        assert!(matches!(fs.unlinkat(AT_FDCWD, b"/full", AT_REMOVEDIR), Err(VfsError::NotEmpty)));
        assert!(matches!(fs.unlinkat(AT_FDCWD, b"/f.txt", 0x1), Err(VfsError::Invalid)));

        fs.unlinkat(AT_FDCWD, b"/empty", AT_REMOVEDIR).unwrap();
        fs.unlinkat(AT_FDCWD, b"/f.txt", 0).unwrap();
        assert!(!root.join("empty").exists() && !root.join("f.txt").exists());
        assert!(root.join("empty2").exists(), "rmdir followed a symlink");
        std::fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn relative_paths_need_at_fdcwd_and_empty_paths_are_not_found() {
        let (base, root, _) = root_and_outside("relative");
        writefile(&root, "a.txt", "x");
        let mut fs = host(&root);
        assert!(fs.openat(AT_FDCWD, b"a.txt", O_RDONLY, 0).is_ok());
        assert!(fs.openat(7, b"/a.txt", O_RDONLY, 0).is_ok());
        assert!(matches!(fs.openat(7, b"a.txt", O_RDONLY, 0), Err(VfsError::Unsupported)));
        assert!(matches!(fs.statat(7, b"a.txt"), Err(VfsError::Unsupported)));
        assert!(matches!(fs.openat(AT_FDCWD, b"", O_RDONLY, 0), Err(VfsError::NotFound)));
        std::fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn directory_rewind_lists_entries_again() {
        let (base, root, _) = root_and_outside("rewind");
        writefile(&root, "a", "");
        let mut fs = host(&root);
        let fd = fs.openat(AT_FDCWD, b"/", O_RDONLY, 0).unwrap();
        assert_eq!(fs.readdir(fd).unwrap().len(), 1);
        assert!(fs.readdir(fd).unwrap().is_empty());
        assert_eq!(fs.lseek(fd, 0, SEEK_SET).unwrap(), 0);
        assert_eq!(fs.readdir(fd).unwrap().len(), 1);
        assert!(matches!(fs.lseek(fd, 5, SEEK_SET), Err(VfsError::Invalid)));
        std::fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn normalize_guest_path_rules() {
        let cases = [
            ("/", "/"),
            ("", "/"),
            ("//", "/"),
            ("/..", "/"),
            ("/../../a", "/a"),
            ("a/b", "/a/b"),
            ("./a/./b/", "/a/b"),
            ("/a//b///c", "/a/b/c"),
            ("/data/x/../secret", "/data/secret"),
            ("/other/../data/x/ok.txt", "/data/x/ok.txt"),
            ("/a/b/../../..", "/"),
            ("/a/.../b", "/a/.../b"),
            ("/a/..b", "/a/..b"),
        ];
        for (input, want) in cases {
            let got = normalize_guest_path(input);
            assert_eq!(got, want, "normalize_guest_path({input:?})");
            assert_eq!(normalize_guest_path(&got), got, "not idempotent for {input:?}");
        }
    }

    /// A [`VirtualFs`] that records the paths it is asked to open.
    #[derive(Default)]
    struct Recorder(std::sync::Arc<std::sync::Mutex<Vec<String>>>);

    impl VirtualFs for Recorder {
        fn openat(&mut self, dirfd: i32, path: &[u8], _: i32, _: u32) -> Result<i32, VfsError> {
            assert_eq!(dirfd, AT_FDCWD, "children always see AT_FDCWD");
            self.0.lock().unwrap().push(String::from_utf8(path.to_vec()).unwrap());
            Ok(3)
        }
        fn close(&mut self, _: i32) -> Result<(), VfsError> { Ok(()) }
        fn read(&mut self, _: i32, _: &mut [u8]) -> Result<usize, VfsError> { Ok(0) }
        fn lseek(&mut self, _: i32, _: i64, _: i32) -> Result<i64, VfsError> { Ok(0) }
        fn fstat(&mut self, _: i32) -> Result<VfsStat, VfsError> { Ok(VfsStat::default()) }
    }

    #[test]
    fn mount_table_routes_the_normalized_path() {
        let (root_log, data_log, x_log) = (Recorder::default(), Recorder::default(), Recorder::default());
        let (r, d, x) = (root_log.0.clone(), data_log.0.clone(), x_log.0.clone());
        let mut mt = MountTable::new()
            .mount("/", root_log)
            .mount("data/", data_log) // prefixes are normalized too
            .mount("/data/x", x_log);
        for path in [
            &b"/data/x/../secret"[..],
            b"/other/../data/x/ok.txt",
            b"/data/../etc/passwd",
            b"/../../data/x",
            b"data//x/./y",
            b"/datax",
        ] {
            mt.openat(AT_FDCWD, path, O_RDONLY, 0).unwrap();
        }
        assert_eq!(*d.lock().unwrap(), ["/secret"]);
        assert_eq!(*x.lock().unwrap(), ["/ok.txt", "/", "/y"]);
        assert_eq!(*r.lock().unwrap(), ["/etc/passwd", "/datax"]);

        assert!(matches!(mt.openat(AT_FDCWD, b"", O_RDONLY, 0), Err(VfsError::NotFound)));
        assert!(matches!(mt.openat(5, b"data/x", O_RDONLY, 0), Err(VfsError::Unsupported)));
        assert!(matches!(mt.openat(AT_FDCWD, b"/\xff", O_RDONLY, 0), Err(VfsError::Invalid)));
    }

    #[test]
    fn mount_table_parent_segments_cannot_reach_a_sibling_file_through_the_wrong_mount() {
        let a = scratch("mt-norm-a");
        writefile(&a, "x/ok.txt", "ok");
        writefile(&a, "secret.txt", "secret");
        let mut mt = MountTable::new().mount("/data", host(&a));
        // `/data/x/../secret.txt` is `/data/secret.txt`, and is resolved as such.
        let fd = mt.openat(AT_FDCWD, b"/data/x/../secret.txt", O_RDONLY, 0).unwrap();
        let mut buf = [0u8; 16];
        let n = mt.read(fd, &mut buf).unwrap();
        assert_eq!(&buf[..n], b"secret");
        // Leaving the mount by `..` lands outside every mount.
        assert!(matches!(
            mt.openat(AT_FDCWD, b"/data/../data/../secret.txt", O_RDONLY, 0),
            Err(VfsError::NotFound)
        ));
        assert!(mt.statat(AT_FDCWD, b"/nowhere/../data/x/ok.txt").is_ok());
        std::fs::remove_dir_all(&a).ok();
    }

    #[test]
    fn mount_table_default_starts_fds_at_3() {
        let mut mt = MountTable::default().mount("/", Recorder::default());
        assert_eq!(mt.openat(AT_FDCWD, b"/f", O_RDONLY, 0).unwrap(), 3);
    }

    #[test]
    fn lexical_confine_rules() {
        assert_eq!(lexical_confine("/a/b").unwrap(), PathBuf::from("a/b"));
        assert_eq!(lexical_confine("a/./b").unwrap(), PathBuf::from("a/b"));
        assert_eq!(lexical_confine("/a/../b").unwrap(), PathBuf::from("b"));
        assert!(matches!(lexical_confine("/../x"), Err(VfsError::Denied)));
        assert!(matches!(lexical_confine("a/../../x"), Err(VfsError::Denied)));
    }
            }
        };
    }

    suite!(kernel, false);
    suite!(paths, true);

    /// Set `RISKY_REQUIRE_OPENAT2=1` (as CI does) on hosts known to support
    /// `openat2`, so a regression to the path checks fails the run. Without
    /// it, for example under qemu user mode, which does not forward
    /// `openat2`, the test only reports which mode is in use.
    #[test]
    #[cfg(target_os = "linux")]
    fn the_kernel_confines_resolution_on_this_host() {
        let dir = std::env::temp_dir();
        let confined = super::HostDirFs::new(&dir).unwrap().kernel_confined();
        if std::env::var_os("RISKY_REQUIRE_OPENAT2").is_some_and(|v| v == "1") {
            assert!(confined, "openat2 unavailable");
        } else {
            eprintln!("HostDirFs kernel confinement: {confined}");
        }
        assert!(!super::HostDirFs::new(&dir).unwrap().without_kernel_confinement().kernel_confined());
    }
}
