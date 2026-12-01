#![no_main]
//! Fuzz `HostDirFs` path handling with guest-chosen paths and operations.
//!
//! Each input runs one sequence of `openat`, `statat`, `unlinkat`, `read`,
//! `readdir`, and `close` calls against two writable `HostDirFs` instances
//! over identical, freshly built trees: one kernel-confined (`openat2` with
//! `RESOLVE_BENEATH`) and one using the path checks. Each tree's root holds
//! files, a directory, a relative link inside the root, and links that
//! escape it (relative, absolute, to a directory, and a loop); a sibling
//! directory holds a secret. The target checks that:
//!
//! - no read returns the secret's contents, and no `statat` reports the
//!   secret or its directory;
//! - no open reaches the secret or its directory, and no listing is of that
//!   directory (both by inode: the mount may hold its own file named
//!   `secret`, which inputs can create);
//! - the directory outside the root is unchanged after every input;
//! - both instances agree on whether each call succeeds, and return the same
//!   data from reads and listings.
use libfuzzer_sys::arbitrary::{self, Arbitrary};
use libfuzzer_sys::fuzz_target;
use risky_syscall::vfs::{AT_FDCWD, AT_REMOVEDIR, O_RDONLY, O_RDWR, O_WRONLY, VirtualFs};
use risky_syscall::vfs_v2::{HostDirFs, O_APPEND, O_CREAT, O_DIRECTORY, O_EXCL, O_TRUNC};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

const SECRET: &[u8] = b"SECRET-CONTENTS";
const NAMES: &[&str] = &["a.txt", "d", "b.txt", "in", "up", "abs", "loop", "dirlink", "new", "secret", "outside", "root"];
const FLAGS: &[i32] = &[
    O_RDONLY,
    O_WRONLY,
    O_RDWR,
    O_RDONLY | O_DIRECTORY,
    O_WRONLY | O_CREAT,
    O_WRONLY | O_CREAT | O_EXCL,
    O_RDWR | O_CREAT | O_TRUNC,
    O_WRONLY | O_APPEND,
    O_WRONLY | O_TRUNC,
];

#[derive(Arbitrary, Debug)]
enum Component {
    Dot,
    DotDot,
    Empty,
    Name(u8),
    Raw(Vec<u8>),
}

#[derive(Arbitrary, Debug)]
struct GuestPath {
    absolute: bool,
    components: Vec<Component>,
}

impl GuestPath {
    fn bytes(&self) -> Vec<u8> {
        let mut out = Vec::new();
        if self.absolute {
            out.push(b'/');
        }
        for (i, c) in self.components.iter().take(8).enumerate() {
            if i > 0 {
                out.push(b'/');
            }
            match c {
                Component::Dot => out.push(b'.'),
                Component::DotDot => out.extend_from_slice(b".."),
                Component::Empty => {}
                Component::Name(n) => out.extend_from_slice(NAMES[usize::from(*n) % NAMES.len()].as_bytes()),
                Component::Raw(r) => out.extend(r.iter().take(16).copied().filter(|&b| b != 0)),
            }
        }
        out
    }
}

#[derive(Arbitrary, Debug)]
enum Op {
    Open { path: GuestPath, flags: u8 },
    Stat { path: GuestPath },
    Unlink { path: GuestPath, dir: bool },
    Read { fd: u8 },
    Write { fd: u8, data: Vec<u8> },
    Readdir { fd: u8 },
    Close { fd: u8 },
}

/// Build `base/root` (the mount) and `base/outside` (with the secret).
fn build(base: &Path) -> (PathBuf, PathBuf) {
    let _ = std::fs::remove_dir_all(base);
    let (root, outside) = (base.join("root"), base.join("outside"));
    std::fs::create_dir_all(root.join("d")).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(outside.join("secret"), SECRET).unwrap();
    std::fs::write(root.join("a.txt"), b"inside a").unwrap();
    std::fs::write(root.join("d/b.txt"), b"inside b").unwrap();
    let link = |target: &Path, at: &str| std::os::unix::fs::symlink(target, root.join(at)).unwrap();
    link(Path::new("a.txt"), "in");
    link(Path::new("../../outside/secret"), "d/up");
    link(&outside.join("secret"), "abs");
    link(Path::new("loop"), "loop");
    link(Path::new("../outside"), "dirlink");
    (root, outside)
}

fn outside_listing(outside: &Path) -> Vec<(String, Vec<u8>)> {
    let mut v: Vec<_> = std::fs::read_dir(outside)
        .unwrap()
        .map(|e| {
            let e = e.unwrap();
            (e.file_name().to_string_lossy().into_owned(), std::fs::read(e.path()).unwrap_or_default())
        })
        .collect();
    v.sort();
    v
}

struct Side {
    fs: HostDirFs,
    fds: Vec<i32>,
    forbidden_inodes: [u64; 2],
}

fuzz_target!(|ops: Vec<Op>| {
    let tmp = std::env::temp_dir().join(format!("risky-fuzz-hostdir-{}", std::process::id()));
    let mut sides = Vec::new();
    let mut outsides = Vec::new();
    for (name, kernel) in [("kernel", true), ("paths", false)] {
        let (root, outside) = build(&tmp.join(name));
        let fs = HostDirFs::new(&root).unwrap().writable(true);
        let fs = if kernel { fs } else { fs.without_kernel_confinement() };
        let forbidden_inodes = [
            std::fs::metadata(outside.join("secret")).unwrap().ino(),
            std::fs::metadata(&outside).unwrap().ino(),
        ];
        sides.push(Side { fs, fds: Vec::new(), forbidden_inodes });
        outsides.push(outside);
    }
    let expected_outside = outside_listing(&outsides[0]);

    for op in ops.iter().take(32) {
        let mut results = Vec::new();
        for side in &mut sides {
            let fd_at = |i: u8, fds: &[i32]| fds.get(usize::from(i) % fds.len().max(1)).copied();
            let r: Result<Vec<u8>, ()> = match op {
                Op::Open { path, flags } => {
                    let flags = FLAGS[usize::from(*flags) % FLAGS.len()];
                    side.fs
                        .openat(AT_FDCWD, &path.bytes(), flags, 0o644)
                        .map(|fd| {
                            if let Ok(st) = side.fs.fstat(fd) {
                                assert!(!side.forbidden_inodes.contains(&st.ino), "opened something outside the root");
                            }
                            side.fds.push(fd);
                            Vec::new()
                        })
                        .map_err(drop)
                }
                Op::Stat { path } => side
                    .fs
                    .statat(AT_FDCWD, &path.bytes())
                    .map(|st| {
                        assert!(!side.forbidden_inodes.contains(&st.ino), "statat reached outside the root");
                        st.size.to_le_bytes().to_vec()
                    })
                    .map_err(drop),
                Op::Unlink { path, dir } => {
                    side.fs.unlinkat(AT_FDCWD, &path.bytes(), if *dir { AT_REMOVEDIR } else { 0 }).map(|()| Vec::new()).map_err(drop)
                }
                Op::Read { fd } => match fd_at(*fd, &side.fds) {
                    Some(fd) => {
                        let mut buf = [0u8; 64];
                        side.fs
                            .read(fd, &mut buf)
                            .map(|n| {
                                // Only file contents: other results (a
                                // listing's names) may legally contain the
                                // marker, since generated names can.
                                assert!(!buf[..n].windows(SECRET.len()).any(|w| w == SECRET), "read the secret");
                                buf[..n].to_vec()
                            })
                            .map_err(drop)
                    }
                    None => Err(()),
                },
                Op::Write { fd, data } => match fd_at(*fd, &side.fds) {
                    // No `S`, so written data never contains the secret's
                    // contents and a read of it is not mistaken for a leak.
                    Some(fd) => {
                        let data: Vec<u8> = data.iter().take(64).map(|&b| if b == b'S' { b's' } else { b }).collect();
                        side.fs.write(fd, &data).map(|n| vec![n as u8]).map_err(drop)
                    }
                    None => Err(()),
                },
                Op::Readdir { fd } => match fd_at(*fd, &side.fds) {
                    Some(fd) => side
                        .fs
                        .readdir(fd)
                        .map(|mut entries| {
                            // By identity: the mount may hold its own file
                            // named `secret`, which the inputs can create.
                            if let Ok(st) = side.fs.fstat(fd) {
                                assert!(!side.forbidden_inodes.contains(&st.ino), "listed the directory outside the root");
                            }
                            entries.sort_by(|a, b| a.name.cmp(&b.name));
                            entries.iter().flat_map(|e| e.name.bytes().chain([e.d_type])).collect()
                        })
                        .map_err(drop),
                    None => Err(()),
                },
                Op::Close { fd } => match fd_at(*fd, &side.fds) {
                    Some(fd) => {
                        side.fds.retain(|&f| f != fd);
                        side.fs.close(fd).map(|()| Vec::new()).map_err(drop)
                    }
                    None => Err(()),
                },
            };
            results.push(r);
        }
        assert_eq!(results[0], results[1], "kernel and path-check modes disagree on {op:?}");
    }
    for outside in &outsides {
        assert_eq!(outside_listing(outside), expected_outside, "outside the root changed");
    }
});
