//! M34 — the MCP gateway: run a signed capsule per tool call.
//!
//! Three pieces:
//! - [`caps_from_manifest`] bridges the capsule's effective [`ManifestSpec`]
//!   (M29/M30) to the runtime's [`Caps`].
//! - [`run_capsule`] instantiates a fresh [`Runtime`] with those caps and an
//!   attached [`AuditLog`], runs the guest, and returns its output plus the
//!   tamper-evident audit head (M31).
//! - [`mcp`] speaks JSON-RPC: `initialize`, `tools/list`, `tools/call`. Each
//!   `tools/call` gets a fresh instance — per-call reset by construction.

use std::sync::Arc;
use std::time::Duration;

use risky_capsule::{CapSpec, ManifestSpec, PathSpec, RngSpec, VerifiedCapsule};
use risky_runtime::{
    AuditEvent, AuditLog, AuditRecord, Cap, Caps, Engine, FileOps, Module, ModuleConfig, NetTarget,
    PathPattern, RngSource, RunOutcome, Runtime, RuntimeConfig,
};

/// Bridge an effective capsule manifest to the runtime's granted [`Caps`].
/// `Spawn` mapping is a follow-on; every other kind maps directly.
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

fn fuel_of(m: &ManifestSpec) -> u64 {
    m.required
        .iter()
        .find_map(|c| if let CapSpec::Cycles { max } = c { Some(*max) } else { None })
        .unwrap_or(0)
}

/// The result of running a capsule.
#[derive(Clone, Debug)]
pub struct RunReport {
    /// Guest stdout.
    pub output: String,
    /// The audit-chain head hash — a tamper-evident receipt of the run.
    pub audit_head: [u8; 32],
    /// Number of audit records.
    pub audit_records: usize,
    /// Retired instructions.
    pub instret: u64,
    /// Outcome code (exit code, or a negative sentinel).
    pub code: i64,
    /// The full audit chain (for behavioral certification, M35.2).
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

/// Instantiate a fresh runtime for `payload` with `effective` caps and an
/// attached audit chain, run it with `argv`, and return the output + audit head.
pub fn run_capsule(
    name: &str,
    payload: &[u8],
    effective: &ManifestSpec,
    argv: &[String],
    mem_bytes: usize,
) -> Result<RunReport, String> {
    let module =
        Module::from_elf(payload.to_vec(), &ModuleConfig::new()).map_err(|e| e.to_string())?;

    let audit = Arc::new(AuditLog::new());
    audit.record(AuditEvent::Invocation {
        name: name.to_string(),
        granted_caps: effective.required.len() as u32,
    });

    let mut cfg = RuntimeConfig::default();
    cfg.mem_size = mem_bytes;
    cfg.stack_top = mem_bytes as u64;
    cfg.caps = caps_from_manifest(effective);
    cfg.engine = Engine::Jit;
    cfg.limits.instruction_limit = fuel_of(effective);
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

/// M35.2 — behavioral certification: run a capsule against canary/adversarial
/// inputs and check its *observed* behavior against its *declared* manifest.
pub mod certify {
    use std::collections::BTreeSet;

    use risky_capsule::ManifestSpec;
    use risky_runtime::{AuditEvent, CapVerdict};

    use super::run_capsule;

    /// What one certification run observed.
    #[derive(Clone, Debug)]
    pub struct CertRun {
        /// Input label.
        pub label: String,
        /// Outcome code.
        pub code: i64,
        /// Retired instructions.
        pub instret: u64,
        /// Audit-chain head hash for this run.
        pub audit_head: [u8; 32],
        /// Distinct syscall numbers the guest issued.
        pub syscalls: Vec<u64>,
        /// Capability denials/halts observed (should be 0 — caps are enforced).
        pub denials: usize,
        /// Whether the guest trapped (a crash — notable on adversarial input).
        pub trapped: bool,
    }

    /// Overall verdict.
    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    pub enum CertVerdict {
        /// No denials, no traps across all inputs.
        Clean,
        /// The guest tried something outside its granted caps (denied/halted).
        Denials,
        /// The guest trapped on some input.
        Trapped,
    }

    /// The signed-able behavior report.
    #[derive(Clone, Debug)]
    pub struct CertReport {
        /// Per-input runs.
        pub runs: Vec<CertRun>,
        /// Number of declared caps.
        pub declared_caps: usize,
        /// Overall verdict.
        pub verdict: CertVerdict,
    }

    /// Run `payload` (with `manifest` as its granted caps) against each
    /// `(label, argv)` input and summarize the observed behavior.
    #[must_use]
    pub fn certify(
        name: &str,
        payload: &[u8],
        manifest: &ManifestSpec,
        inputs: &[(String, Vec<String>)],
        mem_bytes: usize,
    ) -> CertReport {
        let mut runs = Vec::new();
        let mut verdict = CertVerdict::Clean;
        for (label, argv) in inputs {
            let Ok(r) = run_capsule(name, payload, manifest, argv, mem_bytes) else {
                continue;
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
            let trapped = r.code == -1;
            if trapped {
                verdict = CertVerdict::Trapped;
            } else if denials > 0 && verdict == CertVerdict::Clean {
                verdict = CertVerdict::Denials;
            }
            runs.push(CertRun {
                label: label.clone(),
                code: r.code,
                instret: r.instret,
                audit_head: r.audit_head,
                syscalls: sys.into_iter().collect(),
                denials,
                trapped,
            });
        }
        CertReport { runs, declared_caps: manifest.required.len(), verdict }
    }
}

/// MCP JSON-RPC surface.
pub mod mcp {
    use super::{VerifiedCapsule, run_capsule};
    use risky_capsule::policy::Policy;
    use risky_capsule::{ManifestSpec, SignedCapsule};
    use serde_json::{Value, json};

    /// A registered tool: a verified capsule + how to invoke its guest.
    pub struct ToolEntry {
        /// Tool name (from the capsule body).
        pub name: String,
        /// One-line description.
        pub description: String,
        /// The verified capsule.
        pub capsule: VerifiedCapsule,
        /// Guest memory bytes.
        pub mem_bytes: usize,
        /// Argv prefix before the script argument (e.g. `["qjs", "-e"]`).
        pub argv_prefix: Vec<String>,
    }

    /// The gateway's tool registry + call-time policy.
    #[derive(Default)]
    pub struct Registry {
        /// Registered tools.
        pub tools: Vec<ToolEntry>,
        /// Host policy intersected with each capsule's manifest at call time
        /// (M30). `None` = grant the manifest as declared.
        pub policy: Option<Policy>,
        /// If set, `tools/call` requires a matching bearer token.
        pub auth_token: Option<String>,
        /// Trusted signer keys for code-mode (agent-supplied) capsules.
        pub trusted_signers: Vec<[u8; 32]>,
        /// Default memory for code-mode capsules whose envelope is unset.
        pub codemode_mem: usize,
    }

    impl Registry {
        /// Empty registry.
        #[must_use]
        pub fn new() -> Self {
            Self { codemode_mem: 805_306_368, ..Self::default() }
        }

        /// Register a tool.
        pub fn add(&mut self, tool: ToolEntry) {
            self.tools.push(tool);
        }

        /// Set the call-time host policy (M30).
        #[must_use]
        pub fn with_policy(mut self, policy: Policy) -> Self {
            self.policy = Some(policy);
            self
        }

        /// Require a bearer token on `tools/call`.
        #[must_use]
        pub fn with_auth(mut self, token: impl Into<String>) -> Self {
            self.auth_token = Some(token.into());
            self
        }

        /// Trust these signer keys for code-mode capsules.
        #[must_use]
        pub fn with_trusted(mut self, signers: Vec<[u8; 32]>) -> Self {
            self.trusted_signers = signers;
            self
        }

        fn find(&self, name: &str) -> Option<&ToolEntry> {
            self.tools.iter().find(|t| t.name == name)
        }

        /// `manifest ∩ policy` if a policy is set, else the manifest as-is.
        fn effective(&self, manifest: &ManifestSpec) -> ManifestSpec {
            self.policy.as_ref().map_or_else(|| manifest.clone(), |p| p.restrict(manifest))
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

    /// Handle one JSON-RPC request against `reg`, returning the response value.
    /// Each `tools/call` spawns a fresh capsule instance (per-call reset).
    #[must_use]
    pub fn handle(req: &Value, reg: &Registry) -> Value {
        let id = req.get("id").cloned().unwrap_or(Value::Null);
        let method = req.get("method").and_then(Value::as_str).unwrap_or("");
        match method {
            "initialize" => ok(
                &id,
                json!({
                    "protocolVersion": "2025-06-18",
                    "capabilities": {"tools": {}},
                    "serverInfo": {"name": "risky-gateway", "version": "0.7.0"}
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
            "tools/call" => {
                let params = req.get("params").cloned().unwrap_or(Value::Null);
                // Auth: if a token is configured, require a matching one.
                if let Some(want) = &reg.auth_token {
                    let got = params.get("token").and_then(Value::as_str).unwrap_or("");
                    if got != want {
                        return err(&id, -32001, "unauthorized");
                    }
                }
                let script = params
                    .get("arguments")
                    .and_then(|a| a.get("script"))
                    .and_then(Value::as_str)
                    .unwrap_or("");

                // Code mode: an agent-supplied capsule (hex) verified against the
                // trusted signer set, run under the same per-call sandbox.
                if let Some(hexcap) = params.get("capsule").and_then(Value::as_str) {
                    let Some(bytes) = from_hex(hexcap) else {
                        return err(&id, -32602, "bad capsule hex");
                    };
                    let verified = match SignedCapsule::from_bytes(&bytes)
                        .and_then(|c| c.verify(&reg.trusted_signers))
                    {
                        Ok(v) => v,
                        Err(e) => return err(&id, -32003, &format!("capsule rejected: {e}")),
                    };
                    let effective = reg.effective(verified.manifest());
                    let argv = call_argv(&verified, &["qjs".into(), "-e".into()], script);
                    return run_result(&id, verified.body().name.clone(), verified.payload(), &effective, &argv, reg.codemode_mem);
                }

                // Registered tool.
                let name = params.get("name").and_then(Value::as_str).unwrap_or("");
                let Some(tool) = reg.find(name) else {
                    return err(&id, -32602, "unknown tool");
                };
                let effective = reg.effective(tool.capsule.manifest());
                let argv = call_argv(&tool.capsule, &tool.argv_prefix, script);
                run_result(&id, tool.name.clone(), tool.capsule.payload(), &effective, &argv, tool.mem_bytes)
            }
            _ => err(&id, -32601, "method not found"),
        }
    }

    fn run_result(
        id: &Value,
        name: String,
        payload: &[u8],
        effective: &ManifestSpec,
        argv: &[String],
        mem: usize,
    ) -> Value {
        match run_capsule(&name, payload, effective, argv, mem) {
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

    fn from_hex(s: &str) -> Option<Vec<u8>> {
        let s = s.trim();
        if !s.len().is_multiple_of(2) {
            return None;
        }
        (0..s.len() / 2)
            .map(|i| u8::from_str_radix(&s[2 * i..2 * i + 2], 16).ok())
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

        let init = mcp::handle(&json_req(1, "initialize", serde_json::Value::Null), &reg);
        assert_eq!(init["result"]["serverInfo"]["name"], "risky-gateway");

        let list = mcp::handle(&json_req(2, "tools/list", serde_json::Value::Null), &reg);
        assert_eq!(list["result"]["tools"][0]["name"], "echo");
    }

    #[test]
    fn mcp_unknown_tool_errors() {
        let reg = mcp::Registry::new();
        let params = serde_json::json!({"name": "nope", "arguments": {"script": "x"}});
        let resp = mcp::handle(&json_req(3, "tools/call", params), &reg);
        assert_eq!(resp["error"]["code"], -32602);
    }

    #[test]
    fn auth_rejects_missing_token() {
        let reg = mcp::Registry::new().with_auth("s3cret");
        let params = serde_json::json!({"name": "x", "arguments": {"script": "1"}});
        let resp = mcp::handle(&json_req(4, "tools/call", params), &reg);
        assert_eq!(resp["error"]["code"], -32001);
        // Correct token gets past auth (then fails on unknown tool, not auth).
        let ok_params = serde_json::json!({"name": "x", "token": "s3cret", "arguments": {"script": "1"}});
        let resp2 = mcp::handle(&json_req(5, "tools/call", ok_params), &reg);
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
        let resp = mcp::handle(&json_req(6, "tools/call", params), &reg);
        assert_eq!(resp["error"]["code"], -32003, "untrusted code-mode capsule must be rejected");
    }

    fn json_req(id: i64, method: &str, params: serde_json::Value) -> serde_json::Value {
        serde_json::json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})
    }

    // A tiny ELF that loops forever (`jal x0, 0`); under a Cycles budget it stops
    // deterministically with no syscalls — a hermetic certification subject.
    fn looping_elf() -> Vec<u8> {
        const ENTRY: u64 = 0x10000;
        let text: Vec<u8> = 0x0000_006fu32.to_le_bytes().to_vec();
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
}
