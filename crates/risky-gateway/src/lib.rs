//! MCP tool gateway that runs a signed capsule in a fresh runtime for each
//! tool call.
//!
//! **Status:** experimental.
//!
//! - [`caps_from_manifest`] converts a capsule [`ManifestSpec`] into runtime
//!   [`Caps`].
//! - [`run_capsule`] builds a new [`Runtime`] with those caps and an
//!   [`AuditLog`] tracer, runs the payload, and returns its stdout and audit
//!   chain.
//! - [`certify`] runs a capsule over a list of inputs and summarizes the
//!   syscalls, capability denials, and traps it observed.
//! - [`mcp`] handles the JSON-RPC methods `initialize`, `tools/list`, and
//!   `tools/call`.
//!
//! The `jit` feature enables `risky-runtime/jit`; without it, runs use the
//! predecoded interpreter.
//!
//! # What a run is limited by
//!
//! - Every run gets the [`RunLimits`] in effect: by default at most
//!   10^9 instructions (lowered, never raised, by a finite `Cycles` cap in
//!   the effective manifest), 100,000 syscalls, and 10 seconds of wall time.
//!   Limits are checked at engine checkpoints and cannot interrupt a blocking
//!   host call. The capsule's [`Envelope`](risky_capsule::Envelope) `fuel` and
//!   `wall_ms` are not applied. A run blocks the calling thread until it ends.
//! - The runtime uses `LinuxLike::new()`, whose virtual filesystem is empty,
//!   so `File` caps never reach host files. Guest stdout is captured and
//!   returned; stderr is captured and discarded.
//! - [`mcp::Registry`] intersects every declared manifest with a host
//!   [`Policy`](risky_capsule::policy::Policy) before granting it (by default
//!   [`mcp::default_policy`]), and accepts capsules only from configured
//!   trusted signers unless trusting any signer is explicitly enabled.
//! - Capabilities are enforced as described in the `risky-runtime` docs: by
//!   kind, plus path and operation checks for file syscalls.

use std::sync::Arc;
use std::time::Duration;

use risky_capsule::{CapSpec, ManifestSpec, PathSpec, RngSpec, VerifiedCapsule};
use risky_runtime::{
    AuditEvent, AuditLog, AuditRecord, Cap, Caps, Engine, FileOps, Limits, Module, ModuleConfig,
    NetTarget, PathPattern, RngSource, RunOutcome, Runtime, RuntimeConfig,
};

/// Convert manifest caps one-to-one into runtime [`Cap`]s, in order.
///
/// `Spawn` caps are dropped. `Time` resolutions become nanosecond
/// [`Duration`]s, and each [`NetSpec`](risky_capsule::NetSpec) becomes a
/// [`NetTarget::Host`], where a `"*"` host or port 0 is a literal value, not
/// a wildcard. Because the runtime gates syscalls by kind, any `Net`,
/// `Time`, or `Rng` cap enables those syscalls regardless of its fields.
///
/// ```
/// use risky_capsule::{CapSpec, ManifestSpec};
///
/// let caps = risky_gateway::caps_from_manifest(&ManifestSpec::new(vec![
///     CapSpec::Cycles { max: 1_000_000 },
///     CapSpec::Spawn { children: vec![] },
/// ]));
/// assert_eq!(caps.len(), 1); // the Spawn cap is dropped
/// ```
#[must_use]
pub fn caps_from_manifest(m: &ManifestSpec) -> Caps {
    let mut caps = Caps::empty();
    for c in &m.required {
        let cap = match c {
            CapSpec::Cycles { max } => Some(Cap::Cycles { max: *max }),
            CapSpec::Time { resolution_ns } => {
                Some(Cap::Time { resolution: Duration::from_nanos(*resolution_ns) })
            }
            CapSpec::Rng { source } => Some(Cap::Rng {
                source: match source {
                    RngSpec::HostEntropy => RngSource::HostEntropy,
                    RngSpec::Seed(s) => RngSource::Deterministic { seed: *s },
                },
            }),
            CapSpec::Mem { read, write } => Some(Cap::Mem {
                read: read.start..read.end,
                write: write.start..write.end,
            }),
            CapSpec::File { paths, ops } => Some(Cap::File {
                paths: paths.iter().map(convert_path).collect(),
                ops: FileOps { read: ops.read, write: ops.write, stat: ops.stat },
            }),
            CapSpec::Net { dial, listen } => Some(Cap::Net {
                dial: dial.iter().map(|n| NetTarget::Host(n.host.clone(), n.port)).collect(),
                listen: listen.clone(),
            }),
            CapSpec::Spawn { .. } => None,
        };
        if let Some(cap) = cap {
            caps = caps.grant(cap);
        }
    }
    caps
}

fn convert_path(p: &PathSpec) -> PathPattern {
    match p {
        PathSpec::Exact(s) => PathPattern::Exact(s.clone()),
        PathSpec::Prefix(s) => PathPattern::Prefix(s.clone()),
        PathSpec::Glob(s) => PathPattern::Glob(s.clone()),
    }
}

/// Execution limits applied to every capsule run.
///
/// [`RunLimits::default`] is deliberately conservative; raise it for tools
/// that need more. A zero `instructions` or `syscalls` value, or `wall: None`,
/// disables that limit, which is not recommended for untrusted capsules.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RunLimits {
    /// Maximum retired instructions per run. A finite `Cycles` cap in the
    /// effective manifest lowers the limit for that run; a larger, zero
    /// (unlimited), or missing `Cycles` cap does not raise it. Default:
    /// [`RunLimits::DEFAULT_INSTRUCTIONS`].
    pub instructions: u64,
    /// Maximum syscalls per run. Default: [`RunLimits::DEFAULT_SYSCALLS`].
    pub syscalls: u64,
    /// Maximum wall time per run, measured from runtime construction.
    /// Default: [`RunLimits::DEFAULT_WALL`].
    pub wall: Option<Duration>,
}

impl RunLimits {
    /// Default instruction limit: 10^9.
    pub const DEFAULT_INSTRUCTIONS: u64 = 1_000_000_000;
    /// Default syscall limit: 100,000.
    pub const DEFAULT_SYSCALLS: u64 = 100_000;
    /// Default wall-time limit: 10 seconds.
    pub const DEFAULT_WALL: Duration = Duration::from_secs(10);

    /// The instruction limit for a run granted `effective`: the smallest
    /// non-zero `Cycles` cap in `effective`, capped at
    /// [`instructions`](Self::instructions) unless that is 0.
    ///
    /// ```
    /// use risky_capsule::{CapSpec, ManifestSpec};
    /// use risky_gateway::RunLimits;
    ///
    /// let limits = RunLimits::default();
    /// let none = ManifestSpec::empty();
    /// let small = ManifestSpec::new(vec![CapSpec::Cycles { max: 5_000 }]);
    /// let unlimited = ManifestSpec::new(vec![CapSpec::Cycles { max: 0 }]);
    /// assert_eq!(limits.instruction_limit_for(&none), RunLimits::DEFAULT_INSTRUCTIONS);
    /// assert_eq!(limits.instruction_limit_for(&small), 5_000);
    /// assert_eq!(limits.instruction_limit_for(&unlimited), RunLimits::DEFAULT_INSTRUCTIONS);
    /// ```
    #[must_use]
    pub fn instruction_limit_for(&self, effective: &ManifestSpec) -> u64 {
        let declared = effective
            .required
            .iter()
            .filter_map(|c| match c {
                CapSpec::Cycles { max } if *max != 0 => Some(*max),
                _ => None,
            })
            .min();
        match (declared, self.instructions) {
            (Some(declared), 0) => declared,
            (Some(declared), cap) => declared.min(cap),
            (None, cap) => cap,
        }
    }
}

impl Default for RunLimits {
    fn default() -> Self {
        Self {
            instructions: Self::DEFAULT_INSTRUCTIONS,
            syscalls: Self::DEFAULT_SYSCALLS,
            wall: Some(Self::DEFAULT_WALL),
        }
    }
}

/// Result of [`run_capsule`].
#[derive(Clone, Debug)]
pub struct RunReport {
    /// Captured guest stdout, decoded as UTF-8 with invalid sequences
    /// replaced.
    pub output: String,
    /// Head hash of the run's audit chain. It identifies the recorded
    /// events only if the caller keeps or publishes it; it is not signed.
    pub audit_head: [u8; 32],
    /// Number of records in `audit`.
    pub audit_records: usize,
    /// Retired instructions.
    pub instret: u64,
    /// The exit code for `RunOutcome::Exited`; `-2` for `LimitReached`,
    /// `-3` for `Halted`, and `-1` for any other outcome (a trap).
    pub code: i64,
    /// The audit chain: an `Invocation` record, one record per syscall,
    /// capability decision, and limit stop, then an `Outcome` record.
    pub audit: Vec<AuditRecord>,
}

fn outcome_code(o: &RunOutcome) -> i64 {
    match o {
        RunOutcome::Exited(c) => i64::from(*c),
        RunOutcome::Halted(_) => -3,
        RunOutcome::LimitReached(_) => -2,
        _ => -1,
    }
}

/// [`run_capsule_with`] using [`RunLimits::default`].
///
/// # Errors
///
/// As for [`run_capsule_with`].
pub fn run_capsule(
    name: &str,
    payload: &[u8],
    effective: &ManifestSpec,
    argv: &[String],
    mem_bytes: usize,
) -> Result<RunReport, String> {
    run_capsule_with(name, payload, effective, argv, mem_bytes, &RunLimits::default())
}

/// Run `payload` once in a new runtime and report the result.
///
/// The runtime has `mem_bytes` of contiguous guest memory with the stack at
/// its top, `argv` as the guest's full argument vector (including
/// `argv[0]`), the caps from [`caps_from_manifest`]`(effective)`, the
/// instruction limit [`RunLimits::instruction_limit_for`]`(effective)`, the
/// syscall and wall-time limits from `limits`, and `Engine::Jit`. `name` is
/// recorded in the audit chain's `Invocation` record together with the
/// number of caps in `effective`.
///
/// `effective` should already be narrowed by host policy (see
/// [`risky_capsule::policy::Policy::restrict`]); it is granted as given.
///
/// # Errors
///
/// The error text if the payload is not a valid ELF or the runtime cannot be
/// constructed, for example when `mem_bytes` is too small for the ELF and
/// stack.
pub fn run_capsule_with(
    name: &str,
    payload: &[u8],
    effective: &ManifestSpec,
    argv: &[String],
    mem_bytes: usize,
    limits: &RunLimits,
) -> Result<RunReport, String> {
    let module =
        Module::from_elf(payload.to_vec(), &ModuleConfig::new()).map_err(|e| e.to_string())?;

    let audit = Arc::new(AuditLog::new());
    audit.record(AuditEvent::Invocation {
        name: name.to_string(),
        granted_caps: effective.required.len() as u32,
    });

    let mut cfg = RuntimeConfig::default().with_mem_size(mem_bytes);
    cfg.caps = caps_from_manifest(effective);
    cfg.engine = Engine::Jit;
    cfg.limits = Limits {
        instruction_limit: limits.instruction_limit_for(effective),
        syscall_limit: limits.syscalls,
        wall_deadline: limits.wall,
        ..Limits::default()
    };
    cfg.tracer = Some(audit.clone());
    cfg.argv = argv.iter().map(|s| s.as_bytes().to_vec()).collect();

    let mut rt = Runtime::instantiate(&module, cfg).map_err(|e| e.to_string())?;
    rt.syscalls.passthrough_io = false;
    let outcome = rt.run_engine();
    let output = String::from_utf8_lossy(&rt.syscalls.captured_stdout).to_string();
    let instret = rt.cpu().instret;

    audit.record(AuditEvent::Outcome { code: outcome_code(&outcome), instret });

    Ok(RunReport {
        output,
        audit_head: audit.head(),
        audit_records: audit.len(),
        instret,
        code: outcome_code(&outcome),
        audit: audit.snapshot(),
    })
}

/// Run a capsule over several inputs and summarize what it did.
///
/// This observes the runs it performs; it does not prove anything about
/// inputs that were not tried.
pub mod certify {
    use std::collections::BTreeSet;

    use risky_capsule::ManifestSpec;
    use risky_runtime::{AuditEvent, CapVerdict};

    use super::run_capsule;

    /// What one run observed.
    #[derive(Clone, Debug)]
    pub struct CertRun {
        /// The input's label.
        pub label: String,
        /// [`RunReport::code`](super::RunReport::code).
        pub code: i64,
        /// Retired instructions.
        pub instret: u64,
        /// Audit-chain head hash for this run.
        pub audit_head: [u8; 32],
        /// Distinct syscall numbers the guest issued, ascending.
        pub syscalls: Vec<u64>,
        /// Number of `Deny` or `Halt` capability decisions.
        pub denials: usize,
        /// Whether `code` is -1, i.e. the run ended in a trap (or another
        /// outcome that is not an exit, limit, or halt).
        pub trapped: bool,
    }

    /// An input whose run could not start.
    #[derive(Clone, Debug)]
    pub struct CertError {
        /// The input's label.
        pub label: String,
        /// Why the run did not start (from [`run_capsule`]).
        pub error: String,
    }

    /// Overall verdict over the inputs of a [`CertReport`]. Precedence:
    /// `Error`, then `Trapped`, then `Denials`.
    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    pub enum CertVerdict {
        /// Every run started, and none trapped or had a capability denial.
        /// Also the verdict for an empty input list.
        Clean,
        /// Some run had a denied or halted capability check; every run
        /// started and none trapped.
        Denials,
        /// Some run trapped; every run started.
        Trapped,
        /// At least one input's run could not start; see
        /// [`CertReport::errors`]. Nothing is certified.
        Error,
    }

    /// Result of [`certify()`]. Not signed.
    #[derive(Clone, Debug)]
    pub struct CertReport {
        /// One entry per input whose run started, in input order.
        pub runs: Vec<CertRun>,
        /// One entry per input whose run could not start, in input order.
        pub errors: Vec<CertError>,
        /// Number of caps in the manifest passed to `certify`.
        pub declared_caps: usize,
        /// Overall verdict.
        pub verdict: CertVerdict,
    }

    /// Call [`run_capsule`] for each `(label, argv)` input, granting
    /// `manifest` as given under the default [`RunLimits`](super::RunLimits),
    /// and summarize the audit records. Inputs whose run cannot start are
    /// listed in [`CertReport::errors`] and make the verdict
    /// [`CertVerdict::Error`].
    #[must_use]
    pub fn certify(
        name: &str,
        payload: &[u8],
        manifest: &ManifestSpec,
        inputs: &[(String, Vec<String>)],
        mem_bytes: usize,
    ) -> CertReport {
        let mut runs = Vec::new();
        let mut errors = Vec::new();
        for (label, argv) in inputs {
            let r = match run_capsule(name, payload, manifest, argv, mem_bytes) {
                Ok(r) => r,
                Err(error) => {
                    errors.push(CertError { label: label.clone(), error });
                    continue;
                }
            };
            let mut sys = BTreeSet::new();
            let mut denials = 0usize;
            for rec in &r.audit {
                match &rec.event {
                    AuditEvent::Syscall { nr, .. } => {
                        sys.insert(*nr);
                    }
                    AuditEvent::Cap { verdict, .. } if *verdict != CapVerdict::Allow => {
                        denials += 1;
                    }
                    _ => {}
                }
            }
            runs.push(CertRun {
                label: label.clone(),
                code: r.code,
                instret: r.instret,
                audit_head: r.audit_head,
                syscalls: sys.into_iter().collect(),
                denials,
                trapped: r.code == -1,
            });
        }
        let verdict = if !errors.is_empty() {
            CertVerdict::Error
        } else if runs.iter().any(|r| r.trapped) {
            CertVerdict::Trapped
        } else if runs.iter().any(|r| r.denials > 0) {
            CertVerdict::Denials
        } else {
            CertVerdict::Clean
        };
        CertReport { runs, errors, declared_caps: manifest.required.len(), verdict }
    }
}

/// JSON-RPC request handling for an MCP server.
///
/// [`handle`](mcp::handle) serves `initialize`, `tools/list`, and
/// `tools/call`, and [`serve`](mcp::serve) runs it over a byte stream. Every
/// `tools/call` runs in a new runtime through [`run_capsule_with`], so no
/// guest state survives between calls.
///
/// A [`Registry`](mcp::Registry) fails closed: code-mode capsules are refused
/// until trusted signers are configured (or trusting any signer is explicitly
/// enabled), and every manifest is narrowed by a host policy, by default
/// [`default_policy`](mcp::default_policy).
pub mod mcp {
    use std::io::{self, BufRead, Read, Write};

    use super::{RunLimits, VerifiedCapsule, run_capsule_with};
    use risky_capsule::policy::Policy;
    use risky_capsule::{CapSpec, ManifestSpec, RngSpec, SignedCapsule};
    use serde_json::{Value, json};

    /// Largest `Content-Length` body [`serve`] reads; larger frames are
    /// discarded and answered with an error.
    pub const MAX_MESSAGE_BYTES: usize = 128 * 1024 * 1024;

    /// The policy a [`Registry`] starts with.
    ///
    /// Allows `Cycles` (any budget; runs are still bounded by
    /// [`RunLimits`]), `Time` at a resolution of at least 1 ms, and `Rng`
    /// from any source. It allows no `File`, `Net`, `Mem`, or `Spawn` caps,
    /// so those are dropped from every effective manifest. With `LinuxLike`,
    /// the clock and `getrandom` return zeros, so the allowed kinds expose no
    /// host state.
    #[must_use]
    pub fn default_policy() -> Policy {
        Policy::new(vec![
            CapSpec::Cycles { max: 0 },
            CapSpec::Time { resolution_ns: 1_000_000 },
            CapSpec::Rng { source: RngSpec::HostEntropy },
        ])
    }

    /// A registered tool: a verified capsule and how to invoke it.
    pub struct ToolEntry {
        /// Name matched against `params.name` in `tools/call` and listed
        /// by `tools/list`.
        pub name: String,
        /// Description listed by `tools/list`.
        pub description: String,
        /// The capsule. Its manifest is narrowed by [`Registry::policy`] at
        /// each call.
        pub capsule: VerifiedCapsule,
        /// Guest memory size for each run.
        pub mem_bytes: usize,
        /// Used only if the capsule has no signed `entry`: the guest argv is
        /// this prefix followed by the call's `arguments.script` (for
        /// example `["qjs", "-e"]`). Otherwise the signed entry is used as-is
        /// and the script is ignored.
        pub argv_prefix: Vec<String>,
    }

    /// Registered tools and call-time settings for [`handle`].
    ///
    /// [`Registry::new`] and `Registry::default()` are equivalent: no tools,
    /// [`default_policy`], [`RunLimits::default`], no auth token, no trusted
    /// signers (so code mode is refused), and 768 MiB of guest memory for
    /// code-mode calls.
    pub struct Registry {
        /// Registered tools. Lookup by name returns the first match.
        pub tools: Vec<ToolEntry>,
        /// Policy applied with [`Policy::restrict`] to the manifest of every
        /// registered and code-mode capsule at call time. Declared caps the
        /// policy does not cover are dropped.
        pub policy: Policy,
        /// Limits for every run.
        pub limits: RunLimits,
        /// If set, `tools/call` requires `params.token` to equal it. This is
        /// a plain string comparison on a non-standard field, and other
        /// methods are not checked.
        pub auth_token: Option<String>,
        /// Signer keys accepted by [`verify_capsule`](Self::verify_capsule),
        /// which checks code-mode capsules (sent by the client in
        /// `params.capsule`) and, in the `risky-gateway` binary, registered
        /// capsule files. When empty, those capsules are refused unless
        /// `trust_any_signer` is set.
        pub trusted_signers: Vec<[u8; 32]>,
        /// Accept capsules from any signer when `trusted_signers` is empty.
        /// **Development only:** any client can then run self-signed code
        /// with whatever caps `policy` allows. Default: `false`.
        pub trust_any_signer: bool,
        /// Guest memory size for every code-mode run. The capsule's envelope
        /// is not consulted.
        pub codemode_mem: usize,
    }

    impl Default for Registry {
        fn default() -> Self {
            Self::new()
        }
    }

    impl Registry {
        /// See the type-level docs for the starting configuration.
        #[must_use]
        pub fn new() -> Self {
            Self {
                tools: Vec::new(),
                policy: default_policy(),
                limits: RunLimits::default(),
                auth_token: None,
                trusted_signers: Vec::new(),
                trust_any_signer: false,
                codemode_mem: 805_306_368,
            }
        }

        /// Append a tool.
        pub fn add(&mut self, tool: ToolEntry) {
            self.tools.push(tool);
        }

        /// Set [`policy`](Self::policy).
        #[must_use]
        pub fn with_policy(mut self, policy: Policy) -> Self {
            self.policy = policy;
            self
        }

        /// Set [`limits`](Self::limits).
        #[must_use]
        pub fn with_limits(mut self, limits: RunLimits) -> Self {
            self.limits = limits;
            self
        }

        /// Set [`auth_token`](Self::auth_token).
        #[must_use]
        pub fn with_auth(mut self, token: impl Into<String>) -> Self {
            self.auth_token = Some(token.into());
            self
        }

        /// Set [`trusted_signers`](Self::trusted_signers).
        #[must_use]
        pub fn with_trusted(mut self, signers: Vec<[u8; 32]>) -> Self {
            self.trusted_signers = signers;
            self
        }

        /// Set [`trust_any_signer`](Self::trust_any_signer). Development
        /// only.
        #[must_use]
        pub fn with_trust_any_signer(mut self, trust_any: bool) -> Self {
            self.trust_any_signer = trust_any;
            self
        }

        /// Decode and verify a capsule against
        /// [`trusted_signers`](Self::trusted_signers).
        ///
        /// # Errors
        ///
        /// A message if no signer is trusted and `trust_any_signer` is off,
        /// or if decoding or verification fails (including an untrusted
        /// signer).
        pub fn verify_capsule(&self, bytes: &[u8]) -> Result<VerifiedCapsule, String> {
            if self.trusted_signers.is_empty() && !self.trust_any_signer {
                return Err("no trusted signers are configured".into());
            }
            SignedCapsule::from_bytes(bytes)
                .and_then(|c| c.verify(&self.trusted_signers))
                .map_err(|e| e.to_string())
        }

        fn find(&self, name: &str) -> Option<&ToolEntry> {
            self.tools.iter().find(|t| t.name == name)
        }

        /// `manifest ∩ policy`.
        fn effective(&self, manifest: &ManifestSpec) -> ManifestSpec {
            self.policy.restrict(manifest)
        }
    }

    // Build the argv for a call: a frozen `entry` (Python/JS tool) runs as-is;
    // otherwise the host supplies `argv_prefix + script`.
    fn call_argv(capsule: &VerifiedCapsule, argv_prefix: &[String], script: &str) -> Vec<String> {
        if capsule.entry().is_empty() {
            let mut a = argv_prefix.to_vec();
            a.push(script.to_string());
            a
        } else {
            capsule.entry().to_vec()
        }
    }

    fn ok(id: &Value, result: Value) -> Value {
        json!({"jsonrpc": "2.0", "id": id, "result": result})
    }
    fn err(id: &Value, code: i64, msg: &str) -> Value {
        json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": msg}})
    }

    /// Handle one JSON-RPC message and return the response, or `None` for a
    /// notification.
    ///
    /// A request object without an `id` member is a notification: it is not
    /// processed and gets no response. A message that is not an object
    /// (including a batch array) gets error -32600 with `"id": null`.
    ///
    /// - `initialize` returns protocol version `2025-06-18`, a `tools`
    ///   capability, and `serverInfo` with this crate's version.
    /// - `tools/list` lists each tool with an input schema of one required
    ///   string property, `script`.
    /// - `tools/call` checks `auth_token` (error -32001), then runs either a
    ///   code-mode capsule from `params.capsule` (hex; checked with
    ///   [`Registry::verify_capsule`], with argv prefix `["qjs", "-e"]`) or
    ///   the tool named by `params.name` (error -32602 if unknown). The
    ///   manifest is narrowed by [`Registry::policy`] and the run is bounded
    ///   by [`Registry::limits`]. The result's `content` is the guest's
    ///   stdout, `isError` is `code != 0`, and `_meta` carries the audit head
    ///   (hex), record count, instructions, code, and number of effective
    ///   caps.
    ///
    /// Other error codes: -32602 for invalid capsule hex, -32003 when a
    /// code-mode capsule is refused, -32000 when the run cannot start, and
    /// -32601 for any other method. Each call runs synchronously and blocks
    /// until the guest finishes.
    #[must_use]
    pub fn handle(req: &Value, reg: &Registry) -> Option<Value> {
        let Some(obj) = req.as_object() else {
            return Some(err(&Value::Null, -32600, "invalid request"));
        };
        let id = obj.get("id")?.clone();
        let method = req.get("method").and_then(Value::as_str).unwrap_or("");
        Some(match method {
            "initialize" => ok(
                &id,
                json!({
                    "protocolVersion": "2025-06-18",
                    "capabilities": {"tools": {}},
                    "serverInfo": {"name": "risky-gateway", "version": env!("CARGO_PKG_VERSION")}
                }),
            ),
            "tools/list" => {
                let tools: Vec<Value> = reg
                    .tools
                    .iter()
                    .map(|t| {
                        json!({
                            "name": t.name,
                            "description": t.description,
                            "inputSchema": {
                                "type": "object",
                                "properties": {"script": {"type": "string"}},
                                "required": ["script"]
                            }
                        })
                    })
                    .collect();
                ok(&id, json!({"tools": tools}))
            }
            "tools/call" => tools_call(&id, req, reg),
            _ => err(&id, -32601, "method not found"),
        })
    }

    fn tools_call(id: &Value, req: &Value, reg: &Registry) -> Value {
        let params = req.get("params").cloned().unwrap_or(Value::Null);
        // Auth: if a token is configured, require a matching one.
        if let Some(want) = &reg.auth_token {
            let got = params.get("token").and_then(Value::as_str).unwrap_or("");
            if got != want {
                return err(id, -32001, "unauthorized");
            }
        }
        let script = params
            .get("arguments")
            .and_then(|a| a.get("script"))
            .and_then(Value::as_str)
            .unwrap_or("");

        // Code mode: a client-supplied capsule (hex) verified against the
        // trusted signer set, run under the same per-call sandbox.
        if let Some(hexcap) = params.get("capsule").and_then(Value::as_str) {
            let Some(bytes) = from_hex(hexcap) else {
                return err(id, -32602, "bad capsule hex");
            };
            let verified = match reg.verify_capsule(&bytes) {
                Ok(v) => v,
                Err(e) => return err(id, -32003, &format!("capsule rejected: {e}")),
            };
            let effective = reg.effective(verified.manifest());
            let argv = call_argv(&verified, &["qjs".into(), "-e".into()], script);
            return run_result(id, reg, &verified.body().name, verified.payload(), &effective, &argv, reg.codemode_mem);
        }

        // Registered tool.
        let name = params.get("name").and_then(Value::as_str).unwrap_or("");
        let Some(tool) = reg.find(name) else {
            return err(id, -32602, "unknown tool");
        };
        let effective = reg.effective(tool.capsule.manifest());
        let argv = call_argv(&tool.capsule, &tool.argv_prefix, script);
        run_result(id, reg, &tool.name, tool.capsule.payload(), &effective, &argv, tool.mem_bytes)
    }

    fn run_result(
        id: &Value,
        reg: &Registry,
        name: &str,
        payload: &[u8],
        effective: &ManifestSpec,
        argv: &[String],
        mem: usize,
    ) -> Value {
        match run_capsule_with(name, payload, effective, argv, mem, &reg.limits) {
            Ok(r) => ok(
                id,
                json!({
                    "content": [{"type": "text", "text": r.output}],
                    "isError": r.code != 0,
                    "_meta": {
                        "audit_head": hex32(&r.audit_head),
                        "audit_records": r.audit_records,
                        "instret": r.instret,
                        "code": r.code,
                        "granted_caps": effective.required.len()
                    }
                }),
            ),
            Err(e) => err(id, -32000, &e),
        }
    }

    /// One message read by [`serve`].
    enum Incoming {
        Message { text: String, framed: bool },
        Malformed { framed: bool, reason: &'static str },
        Eof,
    }

    /// Read one message: a `Content-Length` frame or one line of
    /// newline-delimited JSON. Invalid UTF-8 is replaced, not rejected.
    fn read_message<R: BufRead>(r: &mut R) -> io::Result<Incoming> {
        let mut line = Vec::new();
        loop {
            line.clear();
            if r.read_until(b'\n', &mut line)? == 0 {
                return Ok(Incoming::Eof);
            }
            let text = String::from_utf8_lossy(&line);
            let text = text.trim_end();
            if text.is_empty() {
                continue;
            }
            let Some(rest) = text.strip_prefix("Content-Length:") else {
                return Ok(Incoming::Message { text: text.to_string(), framed: false });
            };
            let len = rest.trim().parse::<usize>();
            // Consume the remaining headers up to the blank separator line.
            loop {
                line.clear();
                if r.read_until(b'\n', &mut line)? == 0 {
                    return Ok(Incoming::Eof);
                }
                if line.iter().all(u8::is_ascii_whitespace) {
                    break;
                }
            }
            let Ok(len) = len else {
                return Ok(Incoming::Malformed { framed: true, reason: "invalid Content-Length" });
            };
            if len > MAX_MESSAGE_BYTES {
                io::copy(&mut r.take(len as u64), &mut io::sink())?;
                return Ok(Incoming::Malformed { framed: true, reason: "message too large" });
            }
            let mut body = vec![0u8; len];
            return match r.read_exact(&mut body) {
                Ok(()) => Ok(Incoming::Message {
                    text: String::from_utf8_lossy(&body).into_owned(),
                    framed: true,
                }),
                Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => Ok(Incoming::Eof),
                Err(e) => Err(e),
            };
        }
    }

    fn write_message<W: Write>(w: &mut W, msg: &Value, framed: bool) -> io::Result<()> {
        let s = msg.to_string();
        if framed {
            write!(w, "Content-Length: {}\r\n\r\n{s}", s.len())?;
        } else {
            writeln!(w, "{s}")?;
        }
        w.flush()
    }

    /// Serve JSON-RPC messages from `reader` until end of input, writing
    /// responses to `writer`.
    ///
    /// Accepts newline-delimited JSON and `Content-Length`-framed messages,
    /// and answers in the framing of each request. Notifications get no
    /// response (see [`handle`]). A message that is not valid JSON gets
    /// error -32700, and a frame with an invalid or oversized
    /// (`>` [`MAX_MESSAGE_BYTES`]) `Content-Length` gets error -32600; both
    /// use `"id": null` and serving continues. After an invalid
    /// `Content-Length` the body length is unknown, so the following bytes are
    /// read as further messages.
    ///
    /// # Errors
    ///
    /// I/O errors from `reader` or `writer`.
    pub fn serve<R: BufRead, W: Write>(mut reader: R, mut writer: W, reg: &Registry) -> io::Result<()> {
        loop {
            match read_message(&mut reader)? {
                Incoming::Eof => return Ok(()),
                Incoming::Malformed { framed, reason } => {
                    write_message(&mut writer, &err(&Value::Null, -32600, reason), framed)?;
                }
                Incoming::Message { text, framed } => {
                    let response = match serde_json::from_str::<Value>(&text) {
                        Ok(req) => handle(&req, reg),
                        Err(_) => Some(err(&Value::Null, -32700, "parse error")),
                    };
                    if let Some(response) = response {
                        write_message(&mut writer, &response, framed)?;
                    }
                }
            }
        }
    }

    /// Decode a hex string; `None` for odd length or any non-hex byte.
    pub(crate) fn from_hex(s: &str) -> Option<Vec<u8>> {
        let s = s.trim().as_bytes();
        if !s.len().is_multiple_of(2) {
            return None;
        }
        s.as_chunks::<2>()
            .0
            .iter()
            .map(|pair| {
                let hi = char::from(pair[0]).to_digit(16)?;
                let lo = char::from(pair[1]).to_digit(16)?;
                u8::try_from(hi * 16 + lo).ok()
            })
            .collect()
    }

    fn hex32(b: &[u8; 32]) -> String {
        use std::fmt::Write;
        let mut s = String::with_capacity(64);
        for x in b {
            let _ = write!(s, "{x:02x}");
        }
        s
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use risky_capsule::{
        Capsule, Envelope, ExecutionProfile, NetSpec, PayloadKind, Provenance, signing_key_from_seed,
    };

    fn manifest() -> ManifestSpec {
        ManifestSpec::new(vec![
            CapSpec::Cycles { max: 1_000_000 },
            CapSpec::Rng { source: RngSpec::Seed(7) },
            CapSpec::Net { dial: vec![NetSpec { host: "api.github.com".into(), port: 443 }], listen: vec![] },
        ])
    }

    #[test]
    fn bridge_maps_all_kinds() {
        let caps = caps_from_manifest(&manifest());
        // Cycles, Rng (deterministic), and Net should all be present.
        assert!(caps.iter().any(|c| matches!(c, Cap::Cycles { max: 1_000_000 })));
        assert!(caps.iter().any(|c| matches!(c, Cap::Rng { source: RngSource::Deterministic { seed: 7 } })));
        assert!(caps.iter().any(|c| matches!(c, Cap::Net { .. })));
    }

    fn verified_capsule(payload: Vec<u8>) -> VerifiedCapsule {
        let sk = signing_key_from_seed(&[3u8; 32]);
        Capsule::new(
            "tool",
            ExecutionProfile::Mcp,
            PayloadKind::Elf,
            payload,
            manifest(),
            Envelope::default(),
            Provenance::default(),
        )
        .unwrap()
        .sign(&sk)
        .verify(&[])
        .unwrap()
    }

    #[test]
    fn mcp_initialize_and_tools_list() {
        let mut reg = mcp::Registry::new();
        reg.add(mcp::ToolEntry {
            name: "echo".into(),
            description: "a tool".into(),
            capsule: verified_capsule(b"\x7fELF".to_vec()),
            mem_bytes: 1 << 20,
            argv_prefix: vec!["qjs".into(), "-e".into()],
        });

        let init = call(&json_req(1, "initialize", serde_json::Value::Null), &reg);
        assert_eq!(init["result"]["serverInfo"]["name"], "risky-gateway");

        let list = call(&json_req(2, "tools/list", serde_json::Value::Null), &reg);
        assert_eq!(list["result"]["tools"][0]["name"], "echo");
    }

    #[test]
    fn mcp_unknown_tool_errors() {
        let reg = mcp::Registry::new();
        let params = serde_json::json!({"name": "nope", "arguments": {"script": "x"}});
        let resp = call(&json_req(3, "tools/call", params), &reg);
        assert_eq!(resp["error"]["code"], -32602);
    }

    #[test]
    fn auth_rejects_missing_token() {
        let reg = mcp::Registry::new().with_auth("s3cret");
        let params = serde_json::json!({"name": "x", "arguments": {"script": "1"}});
        let resp = call(&json_req(4, "tools/call", params), &reg);
        assert_eq!(resp["error"]["code"], -32001);
        // Correct token gets past auth (then fails on unknown tool, not auth).
        let ok_params = serde_json::json!({"name": "x", "token": "s3cret", "arguments": {"script": "1"}});
        let resp2 = call(&json_req(5, "tools/call", ok_params), &reg);
        assert_eq!(resp2["error"]["code"], -32602);
    }

    fn hex(b: &[u8]) -> String {
        use std::fmt::Write;
        let mut s = String::new();
        for x in b {
            let _ = write!(s, "{x:02x}");
        }
        s
    }

    #[test]
    fn codemode_rejects_untrusted_signer() {
        use risky_capsule::Capsule;
        let sk_a = signing_key_from_seed(&[1u8; 32]);
        let bytes = Capsule::new(
            "agent-tool",
            ExecutionProfile::Mcp,
            PayloadKind::Elf,
            b"\x7fELF".to_vec(),
            manifest(),
            Envelope::default(),
            Provenance::default(),
        )
        .unwrap()
        .sign(&sk_a)
        .to_bytes();
        let b_pub = signing_key_from_seed(&[2u8; 32]).verifying_key().to_bytes();
        let reg = mcp::Registry::new().with_trusted(vec![b_pub]);
        let params = serde_json::json!({"capsule": hex(&bytes), "arguments": {"script": ""}});
        let resp = call(&json_req(6, "tools/call", params), &reg);
        assert_eq!(resp["error"]["code"], -32003, "untrusted code-mode capsule must be rejected");
    }

    fn json_req(id: i64, method: &str, params: serde_json::Value) -> serde_json::Value {
        serde_json::json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})
    }

    // A tiny ELF that loops forever (`jal x0, 0`); under a Cycles budget it stops
    // deterministically with no syscalls — a hermetic certification subject.
    fn looping_elf() -> Vec<u8> {
        elf_with_text(&[0x0000_006f]) // jal x0, 0
    }

    // `ecall; j .-4`: an endless stream of syscall 0 (unknown to LinuxLike,
    // which returns -ENOSYS).
    fn syscall_loop_elf() -> Vec<u8> {
        elf_with_text(&[0x0000_0073, 0xffdf_f06f])
    }

    fn elf_with_text(words: &[u32]) -> Vec<u8> {
        const ENTRY: u64 = 0x10000;
        let text: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
        let off = 0x1000usize;
        let mut o = vec![0u8; off + text.len()];
        o[0..4].copy_from_slice(b"\x7fELF");
        o[4] = 2;
        o[5] = 1;
        o[6] = 1;
        let w16 = |o: &mut [u8], p: usize, v: u16| o[p..p + 2].copy_from_slice(&v.to_le_bytes());
        let w32 = |o: &mut [u8], p: usize, v: u32| o[p..p + 4].copy_from_slice(&v.to_le_bytes());
        let w64 = |o: &mut [u8], p: usize, v: u64| o[p..p + 8].copy_from_slice(&v.to_le_bytes());
        w16(&mut o, 0x10, 2);
        w16(&mut o, 0x12, 243);
        w32(&mut o, 0x14, 1);
        w64(&mut o, 0x18, ENTRY);
        w64(&mut o, 0x20, 0x40);
        w16(&mut o, 0x34, 64);
        w16(&mut o, 0x36, 56);
        w16(&mut o, 0x38, 1);
        w32(&mut o, 0x40, 1);
        w32(&mut o, 0x44, 5);
        w64(&mut o, 0x48, off as u64);
        w64(&mut o, 0x50, ENTRY);
        w64(&mut o, 0x58, ENTRY);
        w64(&mut o, 0x60, text.len() as u64);
        w64(&mut o, 0x68, text.len() as u64);
        w64(&mut o, 0x70, 0x1000);
        o[off..].copy_from_slice(&text);
        o
    }

    #[test]
    fn certify_reports_clean_behavior() {
        use crate::certify::{CertVerdict, certify};
        let payload = looping_elf();
        let m = ManifestSpec::new(vec![CapSpec::Cycles { max: 5000 }]);
        let inputs = vec![
            ("canary".to_string(), vec!["p".to_string()]),
            ("adversarial".to_string(), vec!["p".to_string()]),
        ];
        let report = certify("loop", &payload, &m, &inputs, 1 << 20);
        assert_eq!(report.runs.len(), 2);
        assert_eq!(report.declared_caps, 1);
        // A pure compute loop stops on the fuel budget: no syscalls, no denials,
        // no trap -> Clean.
        assert_eq!(report.verdict, CertVerdict::Clean);
        assert!(report.runs.iter().all(|r| r.syscalls.is_empty() && r.denials == 0 && !r.trapped));
    }

    fn call(req: &serde_json::Value, reg: &mcp::Registry) -> serde_json::Value {
        mcp::handle(req, reg).expect("request with an id gets a response")
    }

    fn self_signed(name: &str, seed: u8, payload: Vec<u8>, caps: Vec<CapSpec>) -> (Vec<u8>, [u8; 32]) {
        let sk = signing_key_from_seed(&[seed; 32]);
        let bytes = Capsule::new(
            name,
            ExecutionProfile::Mcp,
            PayloadKind::Elf,
            payload,
            ManifestSpec::new(caps),
            Envelope::default(),
            Provenance::default(),
        )
        .unwrap()
        .sign(&sk)
        .to_bytes();
        (bytes, sk.verifying_key().to_bytes())
    }

    fn limit_events(report: &RunReport) -> Vec<String> {
        report
            .audit
            .iter()
            .filter_map(|r| match &r.event {
                AuditEvent::Limit { which } => Some(which.clone()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn missing_or_unlimited_cycles_cap_gets_the_default_limit() {
        let limits = RunLimits::default();
        assert_ne!(limits.instructions, 0);
        assert_ne!(limits.syscalls, 0);
        assert!(limits.wall.is_some());
        let big = ManifestSpec::new(vec![CapSpec::Cycles { max: u64::MAX }]);
        let tight = ManifestSpec::new(vec![CapSpec::Cycles { max: 0 }, CapSpec::Cycles { max: 7 }]);
        assert_eq!(limits.instruction_limit_for(&big), RunLimits::DEFAULT_INSTRUCTIONS);
        assert_eq!(limits.instruction_limit_for(&tight), 7);
    }

    #[test]
    fn run_without_cycles_cap_stops_at_the_instruction_limit() {
        // Previously a manifest without a Cycles cap ran with no instruction
        // limit at all.
        let limits = RunLimits { instructions: 20_000, ..RunLimits::default() };
        let r = run_capsule_with("loop", &looping_elf(), &ManifestSpec::empty(), &["p".into()], 1 << 20, &limits)
            .unwrap();
        assert_eq!(r.code, -2);
        assert_eq!(limit_events(&r), vec!["instruction_limit".to_string()]);
        assert!(r.instret >= 20_000);
    }

    #[test]
    fn wall_limit_applies() {
        let limits = RunLimits { instructions: 0, syscalls: 0, wall: Some(Duration::from_millis(50)) };
        let r = run_capsule_with("loop", &looping_elf(), &ManifestSpec::empty(), &["p".into()], 1 << 20, &limits)
            .unwrap();
        assert_eq!(r.code, -2);
        assert_eq!(limit_events(&r), vec!["wall_deadline".to_string()]);
    }

    #[test]
    fn syscall_limit_applies() {
        let limits = RunLimits { syscalls: 5, ..RunLimits::default() };
        let r = run_capsule_with("sys", &syscall_loop_elf(), &ManifestSpec::empty(), &["p".into()], 1 << 20, &limits)
            .unwrap();
        assert_eq!(r.code, -2);
        assert_eq!(limit_events(&r), vec!["syscall_limit".to_string()]);
        let syscalls = r.audit.iter().filter(|rec| matches!(rec.event, AuditEvent::Syscall { .. })).count();
        assert_eq!(syscalls, 5);
    }

    #[test]
    fn codemode_is_refused_without_trusted_signers() {
        // Previously an empty trusted set accepted any self-signed capsule.
        let (bytes, signer) = self_signed("agent", 1, looping_elf(), vec![CapSpec::Cycles { max: 1_000 }]);
        let params = serde_json::json!({"capsule": hex(&bytes), "arguments": {"script": ""}});
        let req = json_req(7, "tools/call", params);

        let resp = call(&req, &mcp::Registry::new());
        assert_eq!(resp["error"]["code"], -32003);

        let trusted = mcp::Registry::new().with_trusted(vec![signer]);
        let ran = call(&req, &trusted);
        assert_eq!(ran["result"]["_meta"]["code"], -2, "ran and stopped at its Cycles budget: {ran}");

        let dev = mcp::Registry::new().with_trust_any_signer(true);
        assert!(call(&req, &dev)["result"].is_object());
    }

    #[test]
    fn declared_caps_are_narrowed_by_the_default_policy() {
        // Previously, with no policy configured, manifests were granted as
        // declared. The default policy drops Net (and File, Mem, Spawn).
        let mut reg = mcp::Registry::new();
        reg.add(mcp::ToolEntry {
            name: "net-tool".into(),
            description: String::new(),
            capsule: verified_capsule(looping_elf()),
            mem_bytes: 1 << 20,
            argv_prefix: vec!["p".into()],
        });
        let resp = call(&json_req(8, "tools/call", serde_json::json!({"name": "net-tool"})), &reg);
        // manifest() declares Cycles, Rng, and Net; Net is dropped.
        assert_eq!(resp["result"]["_meta"]["granted_caps"], 2, "{resp}");
        let effective = mcp::default_policy().restrict(&manifest());
        assert!(!effective.required.iter().any(|c| matches!(c, CapSpec::Net { .. })));
    }

    #[test]
    fn server_version_is_the_crate_version() {
        let init = call(&json_req(1, "initialize", serde_json::Value::Null), &mcp::Registry::new());
        assert_eq!(init["result"]["serverInfo"]["version"], env!("CARGO_PKG_VERSION"));
    }

    #[test]
    fn default_registry_matches_new() {
        let (d, n) = (mcp::Registry::default(), mcp::Registry::new());
        assert_eq!(d.codemode_mem, n.codemode_mem);
        assert_ne!(d.codemode_mem, 0);
        assert_eq!(d.limits, n.limits);
        assert_eq!(d.policy.allowed, n.policy.allowed);
        assert!(!d.trust_any_signer && d.trusted_signers.is_empty());
    }

    #[test]
    fn notifications_get_no_response() {
        let reg = mcp::Registry::new();
        let note = serde_json::json!({"jsonrpc": "2.0", "method": "notifications/initialized"});
        assert!(mcp::handle(&note, &reg).is_none());
        let call_note = serde_json::json!({"jsonrpc": "2.0", "method": "tools/call", "params": {"name": "x"}});
        assert!(mcp::handle(&call_note, &reg).is_none());
        let batch = serde_json::json!([{"jsonrpc": "2.0", "id": 1, "method": "initialize"}]);
        assert_eq!(call(&batch, &reg)["error"]["code"], -32600);
    }

    #[test]
    fn serve_survives_malformed_input() {
        // Previously a malformed Content-Length header ended the server.
        let body = br#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#;
        let mut input = Vec::new();
        input.extend_from_slice(b"Content-Length: abc\r\n\r\n");
        input.extend_from_slice(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\"}\n");
        input.extend_from_slice(b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n");
        input.extend_from_slice(b"not json\n\xff\xfe\n");
        input.extend_from_slice(format!("Content-Length: {}\r\n\r\n", body.len()).as_bytes());
        input.extend_from_slice(body);
        let mut out = Vec::new();
        mcp::serve(&input[..], &mut out, &mcp::Registry::new()).unwrap();
        let out = String::from_utf8(out).unwrap();
        assert_eq!(out.matches("\"jsonrpc\"").count(), 5, "{out}");
        assert_eq!(out.matches("-32600").count(), 1, "{out}");
        assert_eq!(out.matches("-32700").count(), 2, "{out}");
        assert!(out.contains("\"id\":1"), "{out}");
        assert!(out.contains(r#""id":2,"jsonrpc":"2.0","result":{"tools":[]}"#), "{out}");
        assert_eq!(out.matches("Content-Length:").count(), 2, "framed requests get framed replies");
    }

    #[test]
    fn serve_discards_oversized_frames() {
        let input = format!("Content-Length: {}\r\n\r\nshort", mcp::MAX_MESSAGE_BYTES + 1);
        let mut out = Vec::new();
        mcp::serve(input.as_bytes(), &mut out, &mcp::Registry::new()).unwrap();
        let out = String::from_utf8(out).unwrap();
        assert!(out.contains("message too large"), "{out}");
    }

    #[test]
    fn non_ascii_capsule_hex_is_rejected_without_panicking() {
        assert_eq!(mcp::from_hex("\u{e9}\u{e9}"), None);
        assert_eq!(mcp::from_hex("0aFF"), Some(vec![0x0a, 0xff]));
        let params = serde_json::json!({"capsule": "\u{e9}\u{e9}", "arguments": {}});
        let resp = call(&json_req(9, "tools/call", params), &mcp::Registry::new().with_trust_any_signer(true));
        assert_eq!(resp["error"]["code"], -32602);
    }

    #[test]
    fn certify_reports_an_error_when_a_run_cannot_start() {
        // Previously failed runs were skipped and the verdict was Clean.
        use crate::certify::{CertVerdict, certify};
        let inputs = vec![("a".to_string(), vec!["p".to_string()]), ("b".to_string(), vec!["p".to_string()])];
        let report = certify("bad", b"not an elf", &ManifestSpec::empty(), &inputs, 1 << 20);
        assert_eq!(report.verdict, CertVerdict::Error);
        assert!(report.runs.is_empty());
        assert_eq!(report.errors.len(), 2);
        assert_eq!(report.errors[0].label, "a");
    }
}
