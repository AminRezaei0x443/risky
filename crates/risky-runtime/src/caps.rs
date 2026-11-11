//! Capability vocabulary and enforcement for the M13 sandbox.
//!
//! The pieces, in the order they landed:
//!
//! - **Vocabulary** ([`Cap`], [`Caps`], M13.1): declares what a plugin
//!   is allowed to do, via [`Caps`] + `RuntimeBuilder::caps`.
//! - **Mediation** ([`Mediator`], [`CapMediator`], M13.2): every
//!   boundary-crossing operation is checked against the granted set.
//! - **Auditing** (M13.3): each check fires
//!   `Tracer::on_cap_check(op, decision)` for a complete audit trail.
//! - **Manifest validation** ([`Manifest`], M13.4 + M13.8): plugins
//!   declare required caps; instantiate fails fast on a grant set that
//!   doesn't cover them — kind *and* scope (see
//!   [`Manifest::validate`]).
//! - **Syscall gating** (M13.5): boundary-crossing syscalls map to cap
//!   kinds via [`syscall_required_cap`]; a deny surfaces as `-EPERM`.
//! - **Path scoping** (M13.7): `openat` checks the guest-supplied path
//!   against the granted [`PathPattern`]s.
//!
//! # Default-deny
//!
//! Since M13.6 the [`RuntimeConfig`](crate::RuntimeConfig) default is
//! [`Caps::empty`] — secure by default. Pre-M13 callers opt into
//! [`Caps::permissive_legacy`] explicitly; new code grants only what
//! the plugin needs.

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

    /// M13.8: does this pattern (a *grant*) cover every path that
    /// `required` (a manifest requirement) can match?
    ///
    /// Conservative — returns `false` whenever coverage can't be proven
    /// cheaply. What is proven:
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

    /// M13.8: does this op set (a grant) include every op that
    /// `required` asks for?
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

    /// M21: is dialing `host:port` within the scope of some granted
    /// [`Cap::Net`]? `NetTarget::Any` matches everything; `Host` matches
    /// by exact name + port; `Cidr` is matched literally by string (no
    /// CIDR math here — conservative, real subnet checks are the
    /// embedder's `Dialer`). The check runs on the *name* the guest
    /// asked for, before any DNS resolution, so name-scoped grants can't
    /// be bypassed via a resolver.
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

    /// M21: is binding/listening on `port` within some granted
    /// [`Cap::Net`]?
    #[must_use]
    pub fn allows_listen(&self, port: u16) -> bool {
        self.iter().any(|c| match c {
            Cap::Net { listen, .. } => listen.contains(&port),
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
    /// M12.11: action denied **and the run must abort**. A syscall gate
    /// returning `Halt` ends the run with
    /// [`RunOutcome::Halted`](crate::RunOutcome::Halted) instead of
    /// letting the guest continue past an `-EPERM`. Enable for the
    /// built-in mediator via
    /// [`RuntimeConfig::halt_on_cap_deny`](crate::RuntimeConfig::halt_on_cap_deny);
    /// custom [`Mediator`]s may return it directly. Outside a run
    /// (`host_alloc`), `Halt` degrades to a deny — there is no run to
    /// abort.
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
/// Since M13.8 validation checks kind **and scope**: a required
/// `Cap::File` for `/tmp/safe/` is only satisfied by a grant whose
/// path patterns cover that prefix (see [`Manifest::validate`] for
/// the per-kind rules).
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

    /// Verify the granted [`Caps`] satisfy every requirement, by kind
    /// **and scope** (M13.8).
    ///
    /// A requirement with no same-kind grant fails with
    /// [`ManifestError::Unsatisfied`]. A requirement whose scope is not
    /// covered by the same-kind grants fails with
    /// [`ManifestError::OutOfScope`]. Per-kind coverage rules
    /// (conservative — unprovable coverage is treated as a mismatch):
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
    /// - **Cycles** — some grant's budget is `>=` the required budget;
    ///   `0` and `u64::MAX` both read as unlimited.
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

/// M13.8: is `req`'s scope covered by the same-kind grants? `Err`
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

/// Why a [`Manifest::validate`] check failed.
#[derive(Debug, Clone)]
pub enum ManifestError {
    /// A required capability kind was not present in the granted
    /// set at all.
    Unsatisfied {
        /// Name of the missing cap kind (`"Mem"`, `"File"`, …).
        cap_kind: &'static str,
    },
    /// The capability kind was granted, but the required scope is not
    /// covered by the grants (M13.8) — e.g. a required path prefix
    /// outside every granted pattern, or a memory range wider than
    /// granted.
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
// M22 — Kani bounded proofs of the decidable capability logic.
//
// Run: `cargo kani --harness <name>` (see docs/bench/m22-assurance-audit.md).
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
