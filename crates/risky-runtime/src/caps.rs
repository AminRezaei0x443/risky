//! Capability declarations, manifest admission, and runtime mediation.
//!
//! [`Caps`] is the set granted to a guest and defaults to no grants.
//! [`Manifest`] is the set a guest declares it requires;
//! [`Manifest::validate`] checks kinds and scopes at runtime construction.
//! During execution the runtime's [`CapMediator`] gates host allocation and
//! syscalls by capability kind only, and the runtime adds a path check for
//! `openat`. Scopes inside a capability are not applied to individual
//! operations; resource-specific enforcement belongs to the syscall handler
//! and filesystem adapter. See the crate-level "Capabilities" section.

use std::ops::Range;
use std::time::Duration;

/// A capability granted by the host (in [`Caps`]) or required by a guest
/// (in a [`Manifest`]).
///
/// During execution, the runtime checks whether a grant of the required
/// *kind* exists (see [`syscall_required_cap`]) and, for file syscalls, the
/// `File` paths and operations. The fields of each variant are scopes that
/// [`Manifest::validate`] compares; unless a variant says otherwise, the
/// runtime does not apply them to guest operations.
#[derive(Clone, Debug)]
pub enum Cap {
    /// Allows [`Runtime::host_alloc`](crate::Runtime::host_alloc). The
    /// ranges are not checked against allocations or guest memory accesses;
    /// the memory backend's own mappings and permissions bound guest
    /// accesses.
    Mem {
        /// Declared readable guest address range.
        read: Range<u64>,
        /// Declared writable guest address range.
        write: Range<u64>,
    },
    /// Allows `openat`, `unlinkat`, and the path form of `newfstatat` for
    /// normalized guest paths that match one of `paths`, when `ops` includes
    /// what the call needs (see [`Caps::allows_file`]). Operations on
    /// descriptors that are already open are not checked again.
    File {
        /// Patterns matched against the normalized guest path (as the
        /// guest names it, not a host path).
        paths: Vec<PathPattern>,
        /// Operations allowed on matching paths.
        ops: FileOps,
    },
    /// Allows the socket-family syscalls (`socket`, `socketpair`, `bind`,
    /// `listen`, `accept`, `connect`, `sendto`, `recvfrom`) by kind. Targets
    /// and ports are not checked by the runtime; [`Caps::allows_dial`] and
    /// [`Caps::allows_listen`] are helpers for handlers that want to.
    Net {
        /// Declared remote endpoints.
        dial: Vec<NetTarget>,
        /// Declared listen ports.
        listen: Vec<u16>,
    },
    /// Allows `clone` and `execve` by kind. The allowlist is not checked by
    /// the runtime, so an empty `children` list still allows both calls.
    Spawn {
        /// Declared allowlist of child module hashes.
        children: Vec<ModuleHash>,
    },
    /// Allows `clock_gettime` and `gettimeofday` by kind. The runtime does
    /// not coarsen clocks to `resolution`; what the guest reads is up to the
    /// handler (`LinuxLike` always returns 0).
    Time {
        /// Declared clock resolution.
        resolution: Duration,
    },
    /// Allows `getrandom` by kind. The runtime does not select the source;
    /// the bytes come from the handler (`LinuxLike` returns zeros).
    Rng {
        /// Declared randomness source.
        source: RngSource,
    },
    /// Declared instruction budget, compared only by manifest validation.
    /// No syscall maps to this kind and the runtime does not enforce it; set
    /// [`Limits::instruction_limit`](crate::Limits::instruction_limit) for an
    /// enforced budget. `0` = unlimited.
    Cycles {
        /// Declared maximum retired instructions; `0` = unlimited.
        max: u64,
    },
}

/// Path pattern for [`Cap::File`].
///
/// [`PathPattern::matches`] compares strings as given. The runtime
/// normalizes a guest path with [`normalize_guest_path`] before matching it
/// (see [`Caps::allows_file`]).
#[derive(Clone, Debug)]
pub enum PathPattern {
    /// Matches exactly this string.
    Exact(String),
    /// Matches any string that starts with this one. `Prefix("/data")`
    /// also matches `"/database"`; include the trailing `/` to match a
    /// directory. An empty prefix matches everything.
    Prefix(String),
    /// Shell-style glob over bytes: `*` matches any run of bytes,
    /// **including `/`**, and `?` matches exactly one byte. There are no
    /// character classes or escapes.
    Glob(String),
}

impl PathPattern {
    /// A pattern matching every path: `PathPattern::Prefix(String::new())`.
    #[must_use]
    pub fn any() -> Self {
        PathPattern::Prefix(String::new())
    }

    /// Whether `path` matches: string equality for `Exact`, `starts_with`
    /// for `Prefix`, and the glob rules above for `Glob`.
    ///
    /// ```
    /// use risky_runtime::PathPattern;
    ///
    /// assert!(PathPattern::Prefix("/data/".into()).matches("/data/in.txt"));
    /// assert!(PathPattern::Glob("/logs/*.txt".into()).matches("/logs/a/b.txt"));
    /// // `matches` does not normalize; the runtime normalizes first.
    /// assert!(PathPattern::Prefix("/data/".into()).matches("/data/../secret"));
    /// let normalized = risky_runtime::normalize_guest_path("/data/../secret");
    /// assert!(!PathPattern::Prefix("/data/".into()).matches(&normalized));
    /// ```
    #[must_use]
    pub fn matches(&self, path: &str) -> bool {
        match self {
            PathPattern::Exact(p) => p == path,
            PathPattern::Prefix(p) => path.starts_with(p.as_str()),
            PathPattern::Glob(g) => glob_match(g.as_bytes(), path.as_bytes()),
        }
    }

    /// Whether this pattern (a grant) matches every path that `required`
    /// (a manifest requirement) can match.
    ///
    /// Conservative: returns `false` whenever coverage is not established
    /// by one of these rules:
    ///
    /// - identical patterns cover each other;
    /// - `Prefix(g)` covers `Exact(p)` / `Prefix(p)` when `p` starts
    ///   with `g`, and covers `Glob(p)` when the glob's leading literal
    ///   run starts with `g` (every glob match begins with that run);
    /// - `Glob(g)` covers `Exact(p)` when the glob matches `p`.
    ///
    /// Notably *not* proven: glob-covers-glob and glob-covers-prefix
    /// beyond string equality.
    #[must_use]
    pub fn covers(&self, required: &PathPattern) -> bool {
        match (self, required) {
            (PathPattern::Exact(g), PathPattern::Exact(r)) => g == r,
            (PathPattern::Prefix(g), PathPattern::Exact(r) | PathPattern::Prefix(r)) => {
                r.starts_with(g.as_str())
            }
            (PathPattern::Prefix(g), PathPattern::Glob(r)) => {
                glob_literal_prefix(r).starts_with(g.as_str())
            }
            (PathPattern::Glob(g), PathPattern::Exact(r)) => {
                glob_match(g.as_bytes(), r.as_bytes())
            }
            (PathPattern::Glob(g), PathPattern::Glob(r)) => g == r,
            _ => false,
        }
    }
}

/// The leading literal run of a glob pattern (everything before the first
/// `*` or `?`). Every path the glob can match starts with this.
fn glob_literal_prefix(glob: &str) -> &str {
    let end = glob.find(['*', '?']).unwrap_or(glob.len());
    &glob[..end]
}

/// Minimal shell-style glob: `*` matches any (possibly empty) run, `?` any
/// single byte, everything else literal. Iterative backtracking — no regex.
fn glob_match(pat: &[u8], text: &[u8]) -> bool {
    let (mut p, mut t) = (0usize, 0usize);
    let (mut star, mut mark) = (None, 0usize);
    while t < text.len() {
        if p < pat.len() && (pat[p] == b'?' || pat[p] == text[t]) {
            p += 1;
            t += 1;
        } else if p < pat.len() && pat[p] == b'*' {
            star = Some(p);
            mark = t;
            p += 1;
        } else if let Some(sp) = star {
            p = sp + 1;
            mark += 1;
            t = mark;
        } else {
            return false;
        }
    }
    while p < pat.len() && pat[p] == b'*' {
        p += 1;
    }
    p == pat.len()
}

/// File operations for [`Cap::File`].
///
/// The runtime checks them when a path is opened, unlinked, or stat'ed
/// (see [`Caps::allows_file`]), and [`Manifest::validate`] compares them
/// with [`FileOps::covers`]. `read` and `write` on an open descriptor are not
/// checked again; a read-only filesystem backend remains the stronger
/// guarantee against writes.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct FileOps {
    /// Declares reading file contents.
    pub read: bool,
    /// Declares writing, creating, or truncating files.
    pub write: bool,
    /// Declares metadata queries.
    pub stat: bool,
}

impl FileOps {
    /// `stat` only.
    pub const STAT: Self = Self { read: false, write: false, stat: true };
    /// `read` and `stat`.
    pub const READ: Self = Self { read: true, write: false, stat: true };
    /// `read`, `write`, and `stat`.
    pub const ALL: Self = Self { read: true, write: true, stat: true };

    /// Whether every flag set in `required` is also set in `self`.
    #[must_use]
    pub const fn covers(self, required: Self) -> bool {
        (self.read || !required.read)
            && (self.write || !required.write)
            && (self.stat || !required.stat)
    }
}

/// Network endpoint for [`Cap::Net`].
#[derive(Clone, Debug)]
pub enum NetTarget {
    /// Host name or literal address, compared as a string, and a port.
    /// Port 0 is not a wildcard.
    Host(String, u16),
    /// A CIDR string such as `"10.0.0.0/8"`. It is compared as a string
    /// only; no address arithmetic is performed.
    Cidr(String),
    /// Any endpoint.
    Any,
}

/// Module identity for [`Cap::Spawn`]: 32 bytes chosen by the embedder,
/// conventionally the SHA-256 of the child's ELF bytes. The runtime never
/// computes or checks it.
pub type ModuleHash = [u8; 32];

/// Declared randomness source for [`Cap::Rng`]. The runtime does not use
/// it to produce random bytes; the syscall handler does that.
#[derive(Clone, Debug)]
pub enum RngSource {
    /// Host entropy.
    HostEntropy,
    /// A deterministic stream from a fixed seed. [`Manifest::validate`]
    /// treats any seed as covering any other.
    Deterministic {
        /// Seed for the deterministic stream.
        seed: u64,
    },
}

/// Capabilities granted to a guest, fixed when the runtime is constructed.
///
/// [`Caps::empty`] (the default) denies host allocation and every syscall that
/// maps to a capability kind. Add grants with [`Caps::grant`]. Grants are only
/// ever added; a set has no deny entries.
///
/// ```
/// use risky_runtime::{Cap, Caps, FileOps, Manifest, PathPattern};
///
/// let caps = Caps::empty().grant(Cap::File {
///     paths: vec![PathPattern::Prefix("/data/".into())],
///     ops: FileOps::READ,
/// });
/// // File syscalls are allowed only for covered paths and operations.
/// assert!(caps.allows_file("/data/input.txt", FileOps::READ));
/// assert!(!caps.allows_file("/data/input.txt", FileOps::ALL));
/// assert!(!caps.allows_file("/data/../etc/passwd", FileOps::READ));
///
/// // Construction fails if the guest's manifest requires more than this.
/// let needs_write = Manifest::empty().requires(Cap::File {
///     paths: vec![PathPattern::Prefix("/data/".into())],
///     ops: FileOps::ALL,
/// });
/// assert!(needs_write.validate(&caps).is_err());
/// ```
#[derive(Clone, Debug, Default)]
pub struct Caps {
    granted: Vec<Cap>,
}

impl Caps {
    /// A set with no grants. Same as [`Caps::default`].
    #[must_use]
    pub fn empty() -> Self {
        Self::default()
    }

    /// One grant of every kind, for trusted workloads only.
    ///
    /// Contains `Mem` over all addresses, `File` with [`PathPattern::any`]
    /// and [`FileOps::ALL`], `Net` with [`NetTarget::Any`] and no listen
    /// ports, `Spawn` with an empty allowlist, `Time` at 1 ns,
    /// `Rng` from host entropy, and `Cycles` with `u64::MAX`. Because the
    /// runtime gates by kind, this allows every gated syscall and
    /// `host_alloc`.
    #[must_use]
    pub fn permissive_legacy() -> Self {
        Self {
            granted: vec![
                Cap::Mem { read: 0..u64::MAX, write: 0..u64::MAX },
                Cap::File { paths: vec![PathPattern::any()], ops: FileOps::ALL },
                Cap::Net { dial: vec![NetTarget::Any], listen: vec![] },
                Cap::Spawn { children: vec![] },
                Cap::Time { resolution: Duration::from_nanos(1) },
                Cap::Rng { source: RngSource::HostEntropy },
                Cap::Cycles { max: u64::MAX },
            ],
        }
    }

    /// Add `cap` to the set and return it. Grants of the same kind
    /// accumulate.
    #[must_use]
    pub fn grant(mut self, cap: Cap) -> Self {
        self.granted.push(cap);
        self
    }

    /// The grants, in the order they were added.
    pub fn iter(&self) -> impl Iterator<Item = &Cap> {
        self.granted.iter()
    }

    /// Whether any granted [`Cap::File`] has a [`PathPattern`] that
    /// matches `path` as given, without normalization or `FileOps`. The
    /// runtime uses [`Caps::allows_file`] instead.
    #[must_use]
    pub fn allows_file_path(&self, path: &str) -> bool {
        self.iter().any(|c| match c {
            Cap::File { paths, .. } => paths.iter().any(|p| p.matches(path)),
            _ => false,
        })
    }

    /// Whether one granted [`Cap::File`] both matches `path` and includes
    /// every operation in `ops`. This is the check the runtime applies to
    /// guest paths for `openat`, `unlinkat`, and `newfstatat`.
    ///
    /// `path` is first normalized with [`normalize_guest_path`], so `.` and
    /// `..` segments cannot move a path into or out of a pattern's scope.
    /// A pattern also matches a directory named without its trailing slash:
    /// `Prefix("/data/")` covers `/data`, so the directory itself can be
    /// opened and listed.
    #[must_use]
    pub fn allows_file(&self, path: &str, ops: FileOps) -> bool {
        let path = normalize_guest_path(path);
        let as_dir = format!("{path}/");
        self.iter().any(|c| match c {
            Cap::File { paths, ops: granted } => {
                granted.covers(ops) && paths.iter().any(|p| p.matches(&path) || p.matches(&as_dir))
            }
            _ => false,
        })
    }

    /// Whether any granted [`Cap::Net`] lists a dial target matching
    /// `host:port`: [`NetTarget::Any`] matches everything, `Host` requires
    /// string-equal `host` and equal `port`, and `Cidr` matches only if its
    /// string equals `host`.
    ///
    /// The runtime does not call this; it is for syscall handlers or network
    /// adapters. Call it with the name the guest requested, before
    /// resolution, if grants are written as host names.
    #[must_use]
    pub fn allows_dial(&self, host: &str, port: u16) -> bool {
        self.iter().any(|c| match c {
            Cap::Net { dial, .. } => dial.iter().any(|t| match t {
                NetTarget::Any => true,
                NetTarget::Host(h, p) => h == host && *p == port,
                NetTarget::Cidr(c) => c == host,
            }),
            _ => false,
        })
    }

    /// Whether any granted [`Cap::Net`] lists `port` in `listen`. The
    /// runtime does not call this; it is for syscall handlers or network
    /// adapters.
    #[must_use]
    pub fn allows_listen(&self, port: u16) -> bool {
        self.iter().any(|c| match c {
            Cap::Net { listen, .. } => listen.contains(&port),
            _ => false,
        })
    }

    /// Number of grants, counting each [`Caps::grant`] call.
    #[must_use]
    pub fn len(&self) -> usize {
        self.granted.len()
    }

    /// Whether the set has no grants.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.granted.is_empty()
    }
}

/// An operation presented to a [`Mediator`] and reported to
/// [`Tracer::on_cap_check`](crate::Tracer::on_cap_check).
#[derive(Debug, Clone, Copy)]
pub enum CapCheck {
    /// [`Runtime::host_alloc`](crate::Runtime::host_alloc) was called. The
    /// default mediator allows it if any [`Cap::Mem`] is granted.
    MemAlloc {
        /// Requested allocation length in bytes.
        len: u64,
    },
    /// The guest executed `ECALL` in userspace mode. Presented for every
    /// syscall, not only gated ones. The default mediator allows calls for
    /// which [`syscall_required_cap`] returns `None` and otherwise requires
    /// a grant of the returned kind. For file syscalls, the runtime then also
    /// applies [`Caps::allows_file`] to the path argument.
    Syscall {
        /// RV64 Linux syscall number (`a7`).
        nr: u64,
        /// Argument registers `a0..a5`.
        args: [u64; 6],
    },
}

/// Resolve a guest path to the absolute path the built-in filesystem
/// adapters open.
///
/// Repeated `/` and `.` segments are dropped, `..` removes the previous
/// segment (`..` at `/` stays at `/`, as on Linux), and a relative path is
/// resolved from `/`, which is always the guest's working directory. The
/// result starts with `/` and has no trailing slash. This matches
/// `risky_syscall::vfs_v2::normalize_guest_path`, which `MountTable` uses for
/// routing, so a scope check and the filesystem agree on the target. The
/// normalization is textual: a symlink inside a mounted host directory can
/// still lead elsewhere inside that mount.
///
/// ```
/// use risky_runtime::normalize_guest_path;
///
/// assert_eq!(normalize_guest_path("/data/x/../secret"), "/data/secret");
/// assert_eq!(normalize_guest_path("x//./y/"), "/x/y");
/// assert_eq!(normalize_guest_path("/../etc"), "/etc");
/// ```
#[must_use]
pub fn normalize_guest_path(path: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for segment in path.split('/') {
        match segment {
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
    parts.iter().fold(String::with_capacity(path.len() + 1), |mut out, part| {
        out.push('/');
        out.push_str(part);
        out
    })
}

/// The [`Cap`] kind name required for an RV64 (asm-generic) Linux syscall
/// number, or `None` if the default mediator allows it unconditionally.
///
/// | Kind | Syscalls |
/// | --- | --- |
/// | `"File"` | `openat` (56), `unlinkat` (35) |
/// | `"Net"` | `socket`, `socketpair`, `bind`, `listen`, `accept`, `connect`, `sendto`, `recvfrom` (198–203, 206, 207) |
/// | `"Time"` | `clock_gettime` (113), `gettimeofday` (169) |
/// | `"Rng"` | `getrandom` (278) |
/// | `"Spawn"` | `clone` (220), `execve` (221) |
///
/// Every other number returns `None`. This includes I/O on already-open
/// descriptors (`read`, `write`, `close`, `fstat`) and `newfstatat` (79),
/// whose descriptor form (`AT_EMPTY_PATH` with an empty path) C libraries use
/// to implement `fstat`. The runtime separately checks the path arguments of
/// `openat`, `unlinkat`, and the path form of `newfstatat` against
/// [`Cap::File`] scopes and operations; see [`Caps::allows_file`]. Other
/// path-based calls, such as `faccessat` (48), `readlinkat` (78), `openat2`,
/// and `statx`, are not checked, and a handler that services them must
/// confine them itself.
#[must_use]
pub fn syscall_required_cap(nr: u64) -> Option<&'static str> {
    match nr {
        56 | 35 => Some("File"),                  // openat / unlinkat
        198 | 199 | 200 | 201 | 202 | 203 | 206 | 207 => Some("Net"),
        // socket/socketpair/bind/listen/accept/connect/sendto/recvfrom
        113 | 169 => Some("Time"),                // clock_gettime / gettimeofday
        278 => Some("Rng"),                       // getrandom
        220 | 221 => Some("Spawn"),               // clone / execve
        _ => None,
    }
}

/// A [`Mediator`]'s verdict on a [`CapCheck`].
#[derive(Debug, Clone)]
pub enum CapDecision {
    /// The operation proceeds.
    Allow,
    /// The operation is skipped. For a syscall, the runtime sets `a0` to
    /// `-EPERM` (-1), advances past the `ECALL`, and the guest continues;
    /// for `host_alloc`, it returns [`AllocError::Denied`](crate::AllocError::Denied).
    Deny(DenyReason),
    /// The operation is skipped and, for a syscall, the run ends with
    /// [`RunOutcome::Halted`](crate::RunOutcome::Halted). The runtime
    /// produces this from a denial when
    /// [`RuntimeConfig::halt_on_cap_deny`](crate::RuntimeConfig::halt_on_cap_deny)
    /// is set. For `host_alloc` it is treated as `Deny`.
    Halt(DenyReason),
}

/// Why a [`CapDecision::Deny`] was returned.
#[derive(Debug, Clone)]
pub enum DenyReason {
    /// The required capability kind was not in the granted set.
    NotGranted {
        /// Name of the missing cap kind (`"Mem"`, `"File"`, …).
        cap_kind: &'static str,
    },
    /// The kind was granted but the request is outside its scope. The
    /// runtime produces this for file syscalls whose path is unreadable,
    /// relative to a directory descriptor, or not covered by a granted
    /// [`Cap::File`] with the needed operations.
    OutOfScope {
        /// Human-readable description of the scope mismatch.
        detail: String,
    },
}

impl std::fmt::Display for DenyReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DenyReason::NotGranted { cap_kind } => {
                write!(f, "capability `{cap_kind}` not granted")
            }
            DenyReason::OutOfScope { detail } => {
                write!(f, "out of granted scope: {detail}")
            }
        }
    }
}

/// Policy that decides whether a host allocation or guest syscall may
/// proceed.
///
/// A [`Runtime`](crate::Runtime) always uses a [`CapMediator`] built from
/// [`RuntimeConfig::caps`](crate::RuntimeConfig::caps); there is currently no
/// API to install a different `Mediator` in a runtime. The trait is public so
/// hosts can evaluate the same decisions elsewhere, for example in a custom
/// syscall handler.
pub trait Mediator: Send + Sync {
    /// Decide `op`. Called before the operation runs.
    fn check(&self, op: CapCheck) -> CapDecision;
}

/// The [`Mediator`] used by every runtime: decides by capability kind
/// against a [`Caps`] set.
///
/// - `MemAlloc` is allowed if any [`Cap::Mem`] is granted. The address and
///   length are not checked against its ranges.
/// - `Syscall` is allowed if [`syscall_required_cap`] returns `None` or a
///   grant of the returned kind exists; otherwise it is denied with
///   [`DenyReason::NotGranted`].
///
/// It never returns `Halt` and never inspects syscall arguments; the
/// runtime's `openat` path check and halt escalation happen after it.
#[derive(Debug, Clone)]
pub struct CapMediator {
    caps: Caps,
}

impl CapMediator {
    /// A mediator for the given grants.
    #[must_use]
    pub fn new(caps: Caps) -> Self {
        Self { caps }
    }

    /// The grants this mediator decides against.
    #[must_use]
    pub fn caps(&self) -> &Caps {
        &self.caps
    }
}

impl Mediator for CapMediator {
    fn check(&self, op: CapCheck) -> CapDecision {
        match op {
            CapCheck::MemAlloc { .. } => {
                let granted = self.caps.iter().any(|c| matches!(c, Cap::Mem { .. }));
                if granted {
                    CapDecision::Allow
                } else {
                    CapDecision::Deny(DenyReason::NotGranted { cap_kind: "Mem" })
                }
            }
            CapCheck::Syscall { nr, .. } => match syscall_required_cap(nr) {
                None => CapDecision::Allow,
                Some(kind) => {
                    let granted = self.caps.iter().any(|c| cap_kind_name(c) == kind);
                    if granted {
                        CapDecision::Allow
                    } else {
                        CapDecision::Deny(DenyReason::NotGranted { cap_kind: kind })
                    }
                }
            },
        }
    }
}

/// Capabilities a guest declares it requires.
///
/// Every runtime constructor that takes a [`RuntimeConfig`](crate::RuntimeConfig)
/// calls [`Manifest::validate`] against the granted [`Caps`] before allocating
/// memory, and fails with
/// [`RuntimeError::ManifestUnsatisfied`](crate::RuntimeError::ManifestUnsatisfied)
/// if a requirement is not covered. The snapshot constructors do not validate.
///
/// A manifest is an admission check only: it never grants anything, and
/// passing validation does not narrow what the guest may do at run time.
///
/// ```
/// use risky_runtime::{Cap, Caps, FileOps, Manifest, ManifestError, PathPattern};
///
/// let manifest = Manifest::empty()
///     .requires(Cap::Cycles { max: 10_000_000 })
///     .requires(Cap::File {
///         paths: vec![PathPattern::Prefix("/tmp/safe/".into())],
///         ops: FileOps::READ,
///     });
///
/// let granted = Caps::empty()
///     .grant(Cap::Cycles { max: 50_000_000 })
///     .grant(Cap::File { paths: vec![PathPattern::Prefix("/tmp/".into())], ops: FileOps::READ });
/// assert!(manifest.validate(&granted).is_ok());
///
/// let narrower = Caps::empty()
///     .grant(Cap::Cycles { max: 50_000_000 })
///     .grant(Cap::File { paths: vec![PathPattern::Prefix("/tmp/safe/x/".into())], ops: FileOps::READ });
/// assert!(matches!(
///     manifest.validate(&narrower),
///     Err(ManifestError::OutOfScope { cap_kind: "File", .. })
/// ));
/// ```
#[derive(Clone, Debug, Default)]
pub struct Manifest {
    required: Caps,
}

impl Manifest {
    /// A manifest with no requirements. Validates against any [`Caps`].
    #[must_use]
    pub fn empty() -> Self {
        Self::default()
    }

    /// Add a requirement and return the manifest.
    #[must_use]
    pub fn requires(mut self, cap: Cap) -> Self {
        self.required = self.required.grant(cap);
        self
    }

    /// The requirements, as a [`Caps`] set.
    #[must_use]
    pub fn required(&self) -> &Caps {
        &self.required
    }

    /// Whether no requirements are declared.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.required.is_empty()
    }

    /// Check that `granted` covers every requirement, by kind and scope.
    /// Requirements are checked in the order they were added and the first
    /// failure is returned.
    ///
    /// # Errors
    ///
    /// [`ManifestError::Unsatisfied`] if no grant has the required kind;
    /// [`ManifestError::OutOfScope`] if same-kind grants exist but none
    /// covers the requirement's scope. Coverage is conservative; anything
    /// not established by these rules is a mismatch:
    ///
    /// - **Mem** — required read/write ranges contained in one grant's
    ///   ranges.
    /// - **File** — each required path pattern covered by some grant
    ///   whose ops include the required ops
    ///   ([`PathPattern::covers`], [`FileOps::covers`]); coverage may
    ///   come from different grants per pattern.
    /// - **Net** — each required dial target covered by some grant
    ///   (`Any` covers all; `Host`/`Cidr` by equality) and each
    ///   required listen port granted.
    /// - **Spawn** — each required child hash present in some grant's
    ///   allowlist.
    /// - **Time** — some grant offers a resolution at least as fine as
    ///   required.
    /// - **Rng** — some grant has the same source kind (the seed of a
    ///   deterministic source is a replay parameter, not a scope).
    /// - **Cycles** — some grant is unlimited (`0` or `u64::MAX`), or the
    ///   requirement is finite and some grant's budget is `>=` it. An
    ///   unlimited requirement (`0`) needs an unlimited grant.
    pub fn validate(&self, granted: &Caps) -> Result<(), ManifestError> {
        for req in self.required.iter() {
            let kind = cap_kind_name(req);
            let same_kind: Vec<&Cap> =
                granted.iter().filter(|g| cap_kind_name(g) == kind).collect();
            if same_kind.is_empty() {
                return Err(ManifestError::Unsatisfied { cap_kind: kind });
            }
            if let Err(detail) = requirement_covered(req, &same_kind) {
                return Err(ManifestError::OutOfScope { cap_kind: kind, detail });
            }
        }
        Ok(())
    }
}

/// Is `req`'s scope covered by the same-kind grants? `Err`
/// carries a human-readable description of the first uncovered piece.
fn requirement_covered(req: &Cap, grants: &[&Cap]) -> Result<(), String> {
    match req {
        Cap::Mem { read, write } => {
            let ok = grants.iter().any(|g| match g {
                Cap::Mem { read: gr, write: gw } => {
                    range_covers(gr, read) && range_covers(gw, write)
                }
                _ => false,
            });
            ok.then_some(()).ok_or_else(|| {
                format!("required read {read:?} / write {write:?} not contained in any granted Mem range")
            })
        }
        Cap::File { paths, ops } => {
            for p in paths {
                let ok = grants.iter().any(|g| match g {
                    Cap::File { paths: gp, ops: go } => {
                        go.covers(*ops) && gp.iter().any(|gpat| gpat.covers(p))
                    }
                    _ => false,
                });
                if !ok {
                    return Err(format!(
                        "required path {p:?} with ops {ops:?} not covered by any granted File cap"
                    ));
                }
            }
            Ok(())
        }
        Cap::Net { dial, listen } => {
            for d in dial {
                let ok = grants.iter().any(|g| match g {
                    Cap::Net { dial: gd, .. } => gd.iter().any(|gt| net_target_covers(gt, d)),
                    _ => false,
                });
                if !ok {
                    return Err(format!("required dial target {d:?} not covered by any granted Net cap"));
                }
            }
            for port in listen {
                let ok = grants.iter().any(|g| match g {
                    Cap::Net { listen: gl, .. } => gl.contains(port),
                    _ => false,
                });
                if !ok {
                    return Err(format!("required listen port {port} not granted by any Net cap"));
                }
            }
            Ok(())
        }
        Cap::Spawn { children } => {
            for c in children {
                let ok = grants.iter().any(|g| match g {
                    Cap::Spawn { children: gc } => gc.contains(c),
                    _ => false,
                });
                if !ok {
                    return Err(format!(
                        "required child module {:02x}{:02x}{:02x}{:02x}… not in any granted Spawn allowlist",
                        c[0], c[1], c[2], c[3]
                    ));
                }
            }
            Ok(())
        }
        Cap::Time { resolution } => {
            let ok = grants.iter().any(
                |g| matches!(g, Cap::Time { resolution: gr } if gr <= resolution),
            );
            ok.then_some(()).ok_or_else(|| {
                format!("required clock resolution {resolution:?} is finer than any granted Time cap")
            })
        }
        Cap::Rng { source } => {
            let ok = grants.iter().any(|g| match g {
                Cap::Rng { source: gs } => {
                    std::mem::discriminant(gs) == std::mem::discriminant(source)
                }
                _ => false,
            });
            ok.then_some(())
                .ok_or_else(|| format!("required Rng source {source:?} kind not granted"))
        }
        Cap::Cycles { max } => {
            let ok = grants.iter().any(|g| match g {
                Cap::Cycles { max: gm } => {
                    cycles_unlimited(*gm) || (*max != 0 && *gm >= *max)
                }
                _ => false,
            });
            ok.then_some(()).ok_or_else(|| {
                format!("required cycle budget {max} exceeds every granted Cycles budget")
            })
        }
    }
}

/// Range containment for [`Cap::Mem`] subsumption. An empty required
/// range is vacuously covered.
fn range_covers(granted: &Range<u64>, required: &Range<u64>) -> bool {
    required.is_empty() || (granted.start <= required.start && required.end <= granted.end)
}

/// [`NetTarget`] subsumption: `Any` covers everything; `Host` and
/// `Cidr` cover by equality (no CIDR-in-CIDR math — conservative).
fn net_target_covers(granted: &NetTarget, required: &NetTarget) -> bool {
    match (granted, required) {
        (NetTarget::Any, _) => true,
        (NetTarget::Host(gh, gp), NetTarget::Host(rh, rp)) => gh == rh && gp == rp,
        (NetTarget::Cidr(gc), NetTarget::Cidr(rc)) => gc == rc,
        _ => false,
    }
}

/// `Cap::Cycles` convention: `0` means unlimited (matching `Limits`);
/// `u64::MAX` (what [`Caps::permissive_legacy`] grants) is treated the
/// same for subsumption.
const fn cycles_unlimited(max: u64) -> bool {
    max == 0 || max == u64::MAX
}

/// Why [`Manifest::validate`] failed.
#[derive(Debug, Clone)]
pub enum ManifestError {
    /// No grant has the required kind.
    Unsatisfied {
        /// Name of the missing cap kind (`"Mem"`, `"File"`, …).
        cap_kind: &'static str,
    },
    /// Grants of the kind exist, but none covers the required scope, for
    /// example a required path prefix outside every granted pattern.
    OutOfScope {
        /// Name of the cap kind whose scope check failed.
        cap_kind: &'static str,
        /// Human-readable description of the first uncovered piece.
        detail: String,
    },
}

impl std::fmt::Display for ManifestError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ManifestError::Unsatisfied { cap_kind } => {
                write!(f, "manifest requires `Cap::{cap_kind}` but it was not granted")
            }
            ManifestError::OutOfScope { cap_kind, detail } => {
                write!(f, "manifest requires `Cap::{cap_kind}` beyond the granted scope: {detail}")
            }
        }
    }
}

impl std::error::Error for ManifestError {}

/// String name of a [`Cap`] variant for diagnostic output.
fn cap_kind_name(c: &Cap) -> &'static str {
    match c {
        Cap::Mem { .. } => "Mem",
        Cap::File { .. } => "File",
        Cap::Net { .. } => "Net",
        Cap::Spawn { .. } => "Spawn",
        Cap::Time { .. } => "Time",
        Cap::Rng { .. } => "Rng",
        Cap::Cycles { .. } => "Cycles",
    }
}

// ---------------------------------------------------------------------
// Kani bounded proofs of the decidable capability logic.
//
// Run: `cargo kani -p risky-runtime --harness <name>`.
// These discharge, exhaustively over bounded inputs, the soundness
// properties that `tests/cap_properties.rs` samples.
// ---------------------------------------------------------------------
#[cfg(kani)]
mod kani_proofs {
    use super::*;

    /// `FileOps::covers` is sound: a grant that claims to cover a
    /// requirement includes every op the requirement asks for. (2^6
    /// cases — Kani checks all.)
    #[kani::proof]
    fn fileops_covers_sound() {
        let g = FileOps { read: kani::any(), write: kani::any(), stat: kani::any() };
        let r = FileOps { read: kani::any(), write: kani::any(), stat: kani::any() };
        if g.covers(r) {
            assert!(!r.read || g.read);
            assert!(!r.write || g.write);
            assert!(!r.stat || g.stat);
        }
    }

    /// `range_covers` is sound: if a granted range covers a required
    /// range, every address in the required range is in the granted one.
    #[kani::proof]
    fn range_covers_sound() {
        let (gs, ge): (u64, u64) = (kani::any(), kani::any());
        let (rs, re): (u64, u64) = (kani::any(), kani::any());
        kani::assume(gs <= ge && rs <= re);
        let g = gs..ge;
        let r = rs..re;
        if range_covers(&g, &r) {
            let x: u64 = kani::any();
            kani::assume(r.contains(&x));
            assert!(g.contains(&x), "covered range must contain every required address");
        }
    }

    /// `cycles_unlimited` matches its documented convention (0 or MAX).
    #[kani::proof]
    fn cycles_unlimited_convention() {
        let m: u64 = kani::any();
        assert_eq!(cycles_unlimited(m), m == 0 || m == u64::MAX);
    }
}
