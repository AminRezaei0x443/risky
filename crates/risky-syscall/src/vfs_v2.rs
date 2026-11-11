//! M18 — VFS v2: mount table, confined host-directory backend, and
//! per-fd rights.
//!
//! This layer sits behind the [`crate::vfs::VirtualFs`] trait (whose
//! surface M18 widens with default-`Unsupported` methods, so the M3
//! `Empty`/`InMemory` backends keep compiling). Three pieces:
//!
//! - [`MountTable`] routes guest paths to child backends by longest
//!   matching prefix, owning a single global fd namespace.
//! - [`HostDirFs`] exposes a *real* host directory to the guest,
//!   **confined** so no guest path can escape the mount root (see
//!   [`HostDirFs::resolve`] for the exact rules and their limits).
//! - Per-fd [`FileRights`] freeze read/write at open time; a write to a
//!   read-only fd is refused without re-consulting any policy.

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};

use crate::vfs::{mode, VfsError, VfsStat, VirtualFs, O_RDWR, O_WRONLY};

/// Linux open-flag bits M18 honors beyond the access mode.
pub const O_CREAT: i32 = 0o100;
pub const O_TRUNC: i32 = 0o1000;
pub const O_APPEND: i32 = 0o2000;
pub const O_DIRECTORY: i32 = 0o200000;

/// Rights frozen onto an fd at open time (M18 Capsicum-style model).
/// Hot-path ops check these bits; they never re-walk a path pattern.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct FileRights {
    pub read: bool,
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

/// A directory entry yielded by [`VirtualFs::readdir`].
#[derive(Clone, Debug)]
pub struct DirEntry {
    pub name: String,
    /// Linux `d_type`: `DT_REG` (8), `DT_DIR` (4), `DT_LNK` (10), …
    pub d_type: u8,
}

pub const DT_DIR: u8 = 4;
pub const DT_REG: u8 = 8;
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

/// Read/write access to a host directory, confined to that directory.
///
/// The default posture is read-only (`writable = false`); opt into
/// writes with [`HostDirFs::writable`]. Even writable, every path is
/// confined to the root — see [`resolve`](Self::resolve).
#[derive(Debug)]
pub struct HostDirFs {
    /// Canonicalized mount root. All resolution is confined beneath it.
    root: PathBuf,
    writable: bool,
    open: HashMap<i32, HostOpen>,
    next_fd: i32,
}

impl HostDirFs {
    /// Mount `host_dir` read-only. Returns `Err` if the directory does
    /// not exist / cannot be canonicalized (a mount root must be real).
    pub fn new(host_dir: impl AsRef<Path>) -> Result<Self, VfsError> {
        let root = std::fs::canonicalize(host_dir.as_ref()).map_err(|_| VfsError::NotFound)?;
        if !root.is_dir() {
            return Err(VfsError::Invalid);
        }
        Ok(Self { root, writable: false, open: HashMap::new(), next_fd: 3 })
    }

    /// Allow writes/creates/truncation under the mount root.
    #[must_use]
    pub fn writable(mut self, on: bool) -> Self {
        self.writable = on;
        self
    }

    /// Resolve a guest path to a confined host path, or `Err(Denied)` if
    /// it would escape the mount root.
    ///
    /// Two layers, both required:
    ///
    /// 1. **Lexical**: normalize `.`/`..`/`//` against the root; a `..`
    ///    that would climb above the root is rejected outright. So the
    ///    *textual* path can never point outside.
    /// 2. **Symlink**: the resolved path (or, for a not-yet-existing
    ///    target, its parent) is `canonicalize`d and required to still
    ///    start with the canonical root — so a symlink inside the mount
    ///    pointing outside it is rejected too.
    ///
    /// **Known limit vs `openat2(RESOLVE_BENEATH)`**: this is
    /// resolve-then-open, so it is not perfectly TOCTOU-safe against a
    /// concurrent rename of a directory component between the
    /// `canonicalize` and the `open`. Under risky the host directory is
    /// controlled by the (trusted) embedder, not the guest, so the race
    /// window is not guest-reachable; the kernel-enforced upgrade
    /// (openat2) is a documented follow-up needing a libc/nix dep.
    pub fn resolve(&self, guest_path: &[u8], for_create: bool) -> Result<PathBuf, VfsError> {
        let p = std::str::from_utf8(guest_path).map_err(|_| VfsError::Invalid)?;
        let rel = lexical_confine(p)?; // relative, guaranteed no leading `..`
        let candidate = self.root.join(&rel);

        // Symlink layer: canonicalize the deepest existing prefix.
        let check = if candidate.exists() {
            std::fs::canonicalize(&candidate).map_err(|_| VfsError::NotFound)?
        } else if for_create {
            // Canonicalize the parent (must exist), re-join the leaf.
            let parent = candidate.parent().ok_or(VfsError::Invalid)?;
            let leaf = candidate.file_name().ok_or(VfsError::Invalid)?;
            let cparent = std::fs::canonicalize(parent).map_err(|_| VfsError::NotFound)?;
            cparent.join(leaf)
        } else {
            return Err(VfsError::NotFound);
        };

        if check == self.root || check.starts_with(&self.root) {
            Ok(check)
        } else {
            Err(VfsError::Denied)
        }
    }

    fn alloc_fd(&mut self) -> i32 {
        let fd = self.next_fd;
        self.next_fd += 1;
        fd
    }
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
    fn openat(&mut self, _dirfd: i32, path: &[u8], flags: i32, _mode: u32) -> Result<i32, VfsError> {
        let rights = FileRights::from_flags(flags);
        let wants_write = rights.write || (flags & (O_CREAT | O_TRUNC)) != 0;
        if wants_write && !self.writable {
            return Err(VfsError::Denied);
        }
        let real = self.resolve(path, (flags & O_CREAT) != 0)?;

        // Directory open (readdir target).
        if real.is_dir() {
            if wants_write {
                return Err(VfsError::Denied);
            }
            let file = File::open(&real).map_err(map_io)?;
            let fd = self.alloc_fd();
            self.open.insert(fd, HostOpen { file, rights, is_dir: true, real, dents_done: false });
            return Ok(fd);
        }
        if (flags & O_DIRECTORY) != 0 {
            return Err(VfsError::Invalid);
        }

        let mut opts = OpenOptions::new();
        opts.read(rights.read).write(rights.write);
        if (flags & O_CREAT) != 0 {
            opts.create(true);
        }
        if (flags & O_TRUNC) != 0 {
            opts.truncate(true);
        }
        if (flags & O_APPEND) != 0 {
            opts.append(true);
        }
        let file = opts.open(&real).map_err(map_io)?;
        let fd = self.alloc_fd();
        self.open.insert(fd, HostOpen { file, rights, is_dir: false, real, dents_done: false });
        Ok(fd)
    }

    fn close(&mut self, fd: i32) -> Result<(), VfsError> {
        self.open.remove(&fd).map(|_| ()).ok_or(VfsError::BadFd)
    }

    fn read(&mut self, fd: i32, buf: &mut [u8]) -> Result<usize, VfsError> {
        let f = self.open.get_mut(&fd).ok_or(VfsError::BadFd)?;
        if !f.rights.read || f.is_dir {
            return Err(VfsError::Denied);
        }
        f.file.read(buf).map_err(map_io)
    }

    fn write(&mut self, fd: i32, buf: &[u8]) -> Result<usize, VfsError> {
        let f = self.open.get_mut(&fd).ok_or(VfsError::BadFd)?;
        if !f.rights.write {
            return Err(VfsError::Denied);
        }
        f.file.write(buf).map_err(map_io)
    }

    fn lseek(&mut self, fd: i32, offset: i64, whence: i32) -> Result<i64, VfsError> {
        use crate::vfs::{SEEK_CUR, SEEK_END, SEEK_SET};
        let f = self.open.get_mut(&fd).ok_or(VfsError::BadFd)?;
        let pos = match whence {
            SEEK_SET => SeekFrom::Start(offset.max(0) as u64),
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

    fn statat(&mut self, _dirfd: i32, path: &[u8]) -> Result<VfsStat, VfsError> {
        let real = self.resolve(path, false)?;
        let md = std::fs::symlink_metadata(&real).map_err(map_io)?;
        let ft = md.file_type();
        let mode_bits = if ft.is_dir() {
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

    fn unlinkat(&mut self, _dirfd: i32, path: &[u8]) -> Result<(), VfsError> {
        if !self.writable {
            return Err(VfsError::Denied);
        }
        let real = self.resolve(path, false)?;
        if real.is_dir() {
            std::fs::remove_dir(&real).map_err(map_io)
        } else {
            std::fs::remove_file(&real).map_err(map_io)
        }
    }
}

fn map_io(e: std::io::Error) -> VfsError {
    use std::io::ErrorKind;
    match e.kind() {
        ErrorKind::NotFound => VfsError::NotFound,
        ErrorKind::PermissionDenied => VfsError::Denied,
        _ => VfsError::Invalid,
    }
}

// ---------------------------------------------------------------------
// MountTable — route by longest matching prefix, one fd namespace
// ---------------------------------------------------------------------

struct Mount {
    prefix: String,
    fs: Box<dyn VirtualFs + Send>,
}

/// Routes guest paths to child [`VirtualFs`] backends by longest
/// matching path prefix, owning a single global fd namespace so child
/// backends never collide.
#[derive(Default)]
pub struct MountTable {
    mounts: Vec<Mount>,
    /// global fd -> (mount index, child fd)
    open: HashMap<i32, (usize, i32)>,
    next_fd: i32,
}

impl std::fmt::Debug for MountTable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MountTable")
            .field("mounts", &self.mounts.iter().map(|m| &m.prefix).collect::<Vec<_>>())
            .field("open_fds", &self.open.len())
            .finish_non_exhaustive()
    }
}

impl MountTable {
    #[must_use]
    pub fn new() -> Self {
        Self { mounts: Vec::new(), open: HashMap::new(), next_fd: 3 }
    }

    /// Mount `fs` at guest path prefix `at` (e.g. `"/data"`). Later
    /// mounts with longer prefixes win for overlapping paths.
    #[must_use]
    pub fn mount(mut self, at: impl Into<String>, fs: impl VirtualFs + Send + 'static) -> Self {
        self.mounts.push(Mount { prefix: at.into(), fs: Box::new(fs) });
        self
    }

    /// Pick the mount owning `path` (longest prefix), return its index
    /// and the path with the prefix stripped (kept absolute-in-mount).
    fn route(&self, path: &str) -> Option<(usize, String)> {
        let mut best: Option<(usize, usize)> = None; // (mount idx, prefix len)
        for (i, m) in self.mounts.iter().enumerate() {
            let pfx = m.prefix.trim_end_matches('/');
            let matches = path == pfx
                || (path.starts_with(pfx)
                    && (pfx.is_empty() || path.as_bytes().get(pfx.len()) == Some(&b'/')));
            if matches && best.is_none_or(|(_, l)| pfx.len() >= l) {
                best = Some((i, pfx.len()));
            }
        }
        best.map(|(i, l)| {
            let stripped = &path[l..];
            let stripped = if stripped.is_empty() { "/" } else { stripped };
            (i, stripped.to_string())
        })
    }

    fn alloc_fd(&mut self) -> i32 {
        let fd = self.next_fd;
        self.next_fd += 1;
        fd
    }
}

impl VirtualFs for MountTable {
    fn openat(&mut self, dirfd: i32, path: &[u8], flags: i32, mode: u32) -> Result<i32, VfsError> {
        let s = std::str::from_utf8(path).map_err(|_| VfsError::Invalid)?;
        let (idx, sub) = self.route(s).ok_or(VfsError::NotFound)?;
        let child_fd = self.mounts[idx].fs.openat(dirfd, sub.as_bytes(), flags, mode)?;
        let g = self.alloc_fd();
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
        let s = std::str::from_utf8(path).map_err(|_| VfsError::Invalid)?;
        let (idx, sub) = self.route(s).ok_or(VfsError::NotFound)?;
        self.mounts[idx].fs.statat(dirfd, sub.as_bytes())
    }

    fn readdir(&mut self, fd: i32) -> Result<Vec<DirEntry>, VfsError> {
        let (idx, cfd) = *self.open.get(&fd).ok_or(VfsError::BadFd)?;
        self.mounts[idx].fs.readdir(cfd)
    }

    fn unlinkat(&mut self, dirfd: i32, path: &[u8]) -> Result<(), VfsError> {
        let s = std::str::from_utf8(path).map_err(|_| VfsError::Invalid)?;
        let (idx, sub) = self.route(s).ok_or(VfsError::NotFound)?;
        self.mounts[idx].fs.unlinkat(dirfd, sub.as_bytes())
    }

    fn readlinkat(&mut self, dirfd: i32, path: &[u8], buf: &mut [u8]) -> Result<usize, VfsError> {
        let s = std::str::from_utf8(path).map_err(|_| VfsError::Invalid)?;
        let (idx, sub) = self.route(s).ok_or(VfsError::NotFound)?;
        self.mounts[idx].fs.readlinkat(dirfd, sub.as_bytes(), buf)
    }
}

// ---------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vfs::{O_RDONLY, AT_FDCWD};

    // Build a unique temp dir tree under the system temp dir. No external
    // dep — uses pid + a per-call counter for uniqueness.
    fn scratch(tag: &str) -> PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};
        static N: AtomicU64 = AtomicU64::new(0);
        let n = N.fetch_add(1, Ordering::Relaxed);
        let mut d = std::env::temp_dir();
        d.push(format!("risky-vfs-{}-{}-{}", std::process::id(), tag, n));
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
        let mut fs = HostDirFs::new(&root).unwrap();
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

        let mut fs = HostDirFs::new(&root).unwrap();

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
        let mut ro = HostDirFs::new(&root).unwrap();
        assert!(matches!(
            ro.openat(AT_FDCWD, b"/a.txt", O_WRONLY, 0),
            Err(VfsError::Denied)
        ), "write open on a read-only mount must be denied");

        // writable mount: RDWR opens, but a read-only fd still can't write.
        let mut rw = HostDirFs::new(&root).unwrap().writable(true);
        let rofd = rw.openat(AT_FDCWD, b"/a.txt", O_RDONLY, 0).unwrap();
        assert!(matches!(rw.write(rofd, b"x"), Err(VfsError::Denied)),
            "write on an O_RDONLY fd must be denied by the rights mask");
        let rwfd = rw.openat(AT_FDCWD, b"/a.txt", O_RDWR, 0).unwrap();
        assert_eq!(rw.write(rwfd, b"XXXX").unwrap(), 4);
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn hostdir_create_and_unlink_when_writable() {
        let root = scratch("create");
        let mut fs = HostDirFs::new(&root).unwrap().writable(true);
        let fd = fs.openat(AT_FDCWD, b"/new.txt", O_WRONLY | O_CREAT, 0o644).unwrap();
        fs.write(fd, b"created").unwrap();
        fs.close(fd).unwrap();
        assert!(root.join("new.txt").exists());
        fs.unlinkat(AT_FDCWD, b"/new.txt").unwrap();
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
        let mut fs = HostDirFs::new(&root).unwrap();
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
            .mount("/data", HostDirFs::new(&root_a).unwrap())
            .mount("/data/inner", HostDirFs::new(&root_b).unwrap());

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

    #[test]
    fn lexical_confine_rules() {
        assert_eq!(lexical_confine("/a/b").unwrap(), PathBuf::from("a/b"));
        assert_eq!(lexical_confine("a/./b").unwrap(), PathBuf::from("a/b"));
        assert_eq!(lexical_confine("/a/../b").unwrap(), PathBuf::from("b"));
        assert!(matches!(lexical_confine("/../x"), Err(VfsError::Denied)));
        assert!(matches!(lexical_confine("a/../../x"), Err(VfsError::Denied)));
    }
}
