//! Capability vocabulary for the M13 sandbox.
//!
//! **M13.1 — vocabulary only.** This module defines the *shape* of
//! the capability system. Embedders can already declare what a plugin
//! is allowed to do via [`Caps`] + [`RuntimeBuilder::caps`], but
//! **enforcement is not yet wired**. M13.2 will land the `Mediator`
//! trait that gates syscalls against the declared caps; M13.3 wires
//! audit hooks through the M12.2 tracer; M13.4 adds compile-time
//! manifest validation.
//!
//! The intent of shipping vocabulary before enforcement is to lock
//! the public API shape early — so embedders writing M13.x callers
//! don't have to rewrite once gating lands.
//!
//! # Default-deny is the eventual discipline
//!
//! M13's design (per `docs/roadmap-m11-plus.md`) is "default-deny;
//! the host explicitly grants." For M13.1 the default is
//! [`Caps::permissive_legacy`] so existing code keeps working without
//! changes; M13.2 will flip the default to [`Caps::empty`] and
//! existing call sites will need to opt into `permissive_legacy()`
//! explicitly or migrate to a tighter cap set.

use std::ops::Range;
use std::time::Duration;

/// One declarative capability the embedder grants to a plugin.
///
/// Variants mirror the roadmap M13 deliverables. Not all inner types
/// are final — M13.2 may refine `PathPattern` and `NetTarget` once
/// gating implementations land.
#[derive(Clone, Debug)]
pub enum Cap {
    /// Guest may read / write within the given address ranges. The
    /// arena itself is bounded by `mem_size`; this further restricts
    /// what guest code can touch via the typed-call buffer ABI or
    /// direct memory ops.
    Mem {
        /// Guest address range readable by the plugin.
        read: Range<u64>,
        /// Guest address range writable by the plugin.
        write: Range<u64>,
    },
    /// Guest may open host files matching these patterns, with the
    /// given operation set.
    File {
        /// Host paths the plugin can open.
        paths: Vec<PathPattern>,
        /// Operations (read / write / stat) the plugin can perform on
        /// matching paths.
        ops: FileOps,
    },
    /// Guest may dial these network endpoints and listen on these
    /// host ports.
    Net {
        /// Remote endpoints the plugin can dial.
        dial: Vec<NetTarget>,
        /// Host ports the plugin can bind / listen on.
        listen: Vec<u16>,
    },
    /// Guest may invoke sub-plugins whose module hash matches.
    /// Empty `Vec` = no children allowed.
    Spawn {
        /// Hash-allowlist of sub-plugin modules the plugin may invoke.
        children: Vec<ModuleHash>,
    },
    /// Clock precision the guest sees (coarse for side-channel
    /// mitigation; finer for plugins that need real timing).
    Time {
        /// Granularity at which the plugin sees the clock.
        resolution: Duration,
    },
    /// Randomness source — host entropy or a deterministic seed for
    /// replayable test runs.
    Rng {
        /// Underlying randomness source the host exposes.
        source: RngSource,
    },
    /// Instruction budget per invocation. `0` = unlimited (matches
    /// the [`Limits`](crate::Limits) convention).
    Cycles {
        /// Maximum retired instructions; `0` = unlimited.
        max: u64,
    },
}

/// File path matching for [`Cap::File`].
#[derive(Clone, Debug)]
pub enum PathPattern {
    /// Match an exact host path.
    Exact(String),
    /// Match any host path starting with this prefix. An empty prefix
    /// matches every path — used by [`Caps::permissive_legacy`].
    Prefix(String),
    /// Shell-style glob (e.g. `/var/log/*.log`). Glob matching is
    /// implemented by the M13.2 mediator.
    Glob(String),
}

impl PathPattern {
    /// Wildcard pattern matching every path. Equivalent to
    /// `PathPattern::Prefix(String::new())`.
    #[must_use]
    pub fn any() -> Self {
        PathPattern::Prefix(String::new())
    }

    /// M13.7: does this pattern match `path`? `Exact` is string equality,
    /// `Prefix` is `starts_with` (so `Prefix("")` matches everything), and
    /// `Glob` supports `*` (any run, non-`/`-crossing is *not* enforced) and
    /// `?` (any single char).
    #[must_use]
    pub fn matches(&self, path: &str) -> bool {
        match self {
            PathPattern::Exact(p) => p == path,
            PathPattern::Prefix(p) => path.starts_with(p.as_str()),
            PathPattern::Glob(g) => glob_match(g.as_bytes(), path.as_bytes()),
        }
    }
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

/// Operation set for [`Cap::File`]. Each field independently grants
/// the corresponding host filesystem op.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct FileOps {
    /// Permit reading file contents (`read`, `pread`, `readv`, …).
    pub read: bool,
    /// Permit writing file contents (`write`, `pwrite`, `writev`, …).
    pub write: bool,
    /// Permit metadata queries (`stat`, `fstat`, `access`, …).
    pub stat: bool,
}

impl FileOps {
    /// `stat` only — guest can check existence but not read or write.
    pub const STAT: Self = Self { read: false, write: false, stat: true };
    /// Read + stat.
    pub const READ: Self = Self { read: true, write: false, stat: true };
    /// Full filesystem access: read + write + stat.
    pub const ALL: Self = Self { read: true, write: true, stat: true };
}

/// Network endpoint for [`Cap::Net`].
#[derive(Clone, Debug)]
pub enum NetTarget {
    /// Specific host (DNS name or literal IP) and port.
    Host(String, u16),
    /// CIDR block (e.g. `"10.0.0.0/8"`).
    Cidr(String),
    /// Any endpoint — used by [`Caps::permissive_legacy`].
    Any,
}

/// Module identity for [`Cap::Spawn`]. SHA-256 of the canonical ELF
/// bytes; computed by the embedder.
pub type ModuleHash = [u8; 32];

/// Source of randomness for [`Cap::Rng`].
#[derive(Clone, Debug)]
pub enum RngSource {
    /// Real host entropy (e.g. `/dev/urandom`).
    HostEntropy,
    /// Deterministic stream from a fixed seed — for replay-correct
    /// test runs.
    Deterministic {
        /// Seed initializing the deterministic PRNG.
        seed: u64,
    },
}

/// Set of capabilities granted to a plugin at instantiation.
///
/// Construct via [`Caps::empty`] (default-deny — the M13.2 endpoint)
/// or [`Caps::permissive_legacy`] (open — the M13.1 default for
/// migration). Add individual grants with [`Caps::grant`].
#[derive(Clone, Debug, Default)]
pub struct Caps {
    granted: Vec<Cap>,
}

impl Caps {
    /// No capabilities granted. Reserved as the future default-deny
    /// baseline once M13.2 lands enforcement.
    #[must_use]
    pub fn empty() -> Self {
        Self::default()
    }

    /// Migration helper: grant every capability with a permissive
    /// pattern. Existing pre-M13 callers get this implicitly via
    /// [`RuntimeConfig::default`](crate::RuntimeConfig). New code
    /// should grant only what's needed.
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

    /// Append one grant. Fluent — chain via
    /// `Caps::empty().grant(...).grant(...)`.
    #[must_use]
    pub fn grant(mut self, cap: Cap) -> Self {
        self.granted.push(cap);
        self
    }

    /// Iterate all granted caps in declaration order.
    pub fn iter(&self) -> impl Iterator<Item = &Cap> {
        self.granted.iter()
    }

    /// M13.7: is `path` within the scope of some granted [`Cap::File`]? True
    /// iff at least one `Cap::File` carries a [`PathPattern`] matching `path`.
    /// (`permissive_legacy` grants `PathPattern::any()`, so it matches all.)
    #[must_use]
    pub fn allows_file_path(&self, path: &str) -> bool {
        self.iter().any(|c| match c {
            Cap::File { paths, .. } => paths.iter().any(|p| p.matches(path)),
            _ => false,
        })
    }

    /// Number of grants in the set.
    #[must_use]
    pub fn len(&self) -> usize {
        self.granted.len()
    }

    /// True if no caps are granted (default-deny baseline).
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.granted.is_empty()
    }
}

/// A capability check the host performs before crossing the trust
/// boundary. Each variant names the action and supplies the context
/// the mediator needs to decide.
///
/// **M13.2:** only `MemAlloc` is wired today (gates
/// [`Runtime::host_alloc`](crate::Runtime::host_alloc)). Future
/// M13.x adds variants per syscall as they're implemented.
#[derive(Debug, Clone, Copy)]
pub enum CapCheck {
    /// Host wants to carve `len` bytes from the guest mmap region
    /// (via `Runtime::host_alloc`). Gated on [`Cap::Mem`].
    MemAlloc {
        /// Requested allocation length in bytes.
        len: u64,
    },
    /// The guest issued a boundary-crossing syscall (M13.5). `nr` is the
    /// syscall number; `args` are `a0..a5`. Gated on the capability kind the
    /// syscall maps to (see [`syscall_required_cap`]) — `openat`→`File`,
    /// `connect`→`Net`, etc. Non-boundary syscalls (`write`/`exit`/`brk`/…)
    /// are always allowed. Argument-scoped checks (which path, which host)
    /// are M13.7; M13.5 gates by kind.
    Syscall {
        /// RV64 Linux syscall number (`a7`).
        nr: u64,
        /// Argument registers `a0..a5`.
        args: [u64; 6],
    },
}

/// Map a RV64 (asm-generic) Linux syscall number to the [`Cap`] kind it
/// requires, or `None` if it does not cross the trust boundary (always
/// allowed). Capability semantics gate at *acquisition*: `openat` needs
/// `File`, but `read`/`write`/`close` on an already-open fd do not.
#[must_use]
pub fn syscall_required_cap(nr: u64) -> Option<&'static str> {
    match nr {
        56 => Some("File"),                       // openat
        198 | 199 | 200 | 201 | 202 | 203 | 206 | 207 => Some("Net"),
        // socket/socketpair/bind/listen/accept/connect/sendto/recvfrom
        113 | 169 => Some("Time"),                // clock_gettime / gettimeofday
        278 => Some("Rng"),                       // getrandom
        220 | 221 => Some("Spawn"),               // clone / execve
        _ => None,
    }
}

/// Mediator verdict for a [`CapCheck`].
#[derive(Debug, Clone)]
pub enum CapDecision {
    /// Action allowed.
    Allow,
    /// Action denied with the given reason. The caller is
    /// responsible for surfacing the denial to the guest (e.g.,
    /// returning `-EPERM` from a syscall, or an alloc error from
    /// `host_alloc`).
    Deny(DenyReason),
}

/// Why a [`CapDecision::Deny`] was returned.
#[derive(Debug, Clone)]
pub enum DenyReason {
    /// The required capability kind was not in the granted set.
    NotGranted {
        /// Name of the missing cap kind (`"Mem"`, `"File"`, …).
        cap_kind: &'static str,
    },
    /// The capability was granted, but the specific request fell
    /// outside its bounds (e.g., path didn't match, addr range
    /// outside Cap::Mem's spans).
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

/// Decides whether an operation is permitted, given the granted
/// [`Caps`]. The default impl is [`CapMediator`], which interprets
/// the granted Caps directly. Embedders that need richer policy
/// (custom audit, decision logging, per-syscall denials) can ship
/// their own `Mediator`.
///
/// **M13.2:** the mediator is currently consulted only by
/// `Runtime::host_alloc`. Future M13.x will route syscall gating
/// through it.
pub trait Mediator: Send + Sync {
    /// Return whether `op` is permitted, given the policy this
    /// mediator encodes.
    fn check(&self, op: CapCheck) -> CapDecision;
}

/// Default [`Mediator`] — interprets a [`Caps`] set directly.
///
/// `MemAlloc` is allowed iff at least one [`Cap::Mem`] grant exists.
/// (M13.2 simplification: doesn't yet verify the returned address
/// falls inside the granted range — `mmap` chooses the address, so
/// the check would have to be post-hoc.)
#[derive(Debug, Clone)]
pub struct CapMediator {
    caps: Caps,
}

impl CapMediator {
    /// Build a mediator from a granted [`Caps`] set.
    #[must_use]
    pub fn new(caps: Caps) -> Self {
        Self { caps }
    }

    /// Inspect the underlying caps.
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

/// Declaration of the capabilities a plugin requires.
///
/// At [`Runtime::instantiate`](crate::Runtime::instantiate) the host's
/// granted [`Caps`] are validated against the manifest — if the
/// plugin requires `Cap::File` but the host hasn't granted any
/// `Cap::File`, instantiation fails fast with a clear error instead
/// of the guest hitting a denial mid-execution.
///
/// **M13.4 v1**: kind-only check. Future M13.x will tighten to
/// scope subsumption (e.g. required path prefix is covered by the
/// granted prefix).
///
/// Currently constructed inline via the fluent API:
///
/// ```
/// # use risky_runtime::{Cap, FileOps, Manifest, PathPattern};
/// let m = Manifest::empty()
///     .requires(Cap::Cycles { max: 10_000_000 })
///     .requires(Cap::File {
///         paths: vec![PathPattern::Prefix("/tmp/safe/".into())],
///         ops: FileOps::READ,
///     });
/// ```
///
/// Sidecar TOML loading and ELF-embedded manifests are tracked as
/// M13.x follow-ups — they're sugar over this core API.
#[derive(Clone, Debug, Default)]
pub struct Manifest {
    required: Caps,
}

impl Manifest {
    /// Empty manifest — the plugin requires no capabilities. The
    /// default; validation against any granted [`Caps`] succeeds.
    #[must_use]
    pub fn empty() -> Self {
        Self::default()
    }

    /// Declare that the plugin requires this capability. Chains
    /// fluently.
    #[must_use]
    pub fn requires(mut self, cap: Cap) -> Self {
        self.required = self.required.grant(cap);
        self
    }

    /// View the required-caps set.
    #[must_use]
    pub fn required(&self) -> &Caps {
        &self.required
    }

    /// True if no requirements are declared.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.required.is_empty()
    }

    /// Verify the granted [`Caps`] satisfy every requirement. v1
    /// check is **kind-only**: each required cap variant must
    /// appear in `granted` at least once; inner-scope subsumption
    /// (path prefix, address range) is not yet enforced.
    pub fn validate(&self, granted: &Caps) -> Result<(), ManifestError> {
        for req in self.required.iter() {
            let satisfied = granted
                .iter()
                .any(|g| std::mem::discriminant(g) == std::mem::discriminant(req));
            if !satisfied {
                return Err(ManifestError::Unsatisfied {
                    cap_kind: cap_kind_name(req),
                });
            }
        }
        Ok(())
    }
}

/// Why a [`Manifest::validate`] check failed.
#[derive(Debug, Clone)]
pub enum ManifestError {
    /// A required capability kind was not present in the granted
    /// set. (Inner-scope mismatches will get a more specific variant
    /// once subsumption checking lands.)
    Unsatisfied {
        /// Name of the missing cap kind (`"Mem"`, `"File"`, …).
        cap_kind: &'static str,
    },
}

impl std::fmt::Display for ManifestError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ManifestError::Unsatisfied { cap_kind } => {
                write!(f, "manifest requires `Cap::{cap_kind}` but it was not granted")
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
