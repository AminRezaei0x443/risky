//! M31.1 — tamper-evident, hash-chained audit log.
//!
//! [`AuditLog`] is a [`Tracer`] that records every syscall, capability
//! decision, and limit trip as an append-only chain: each [`AuditRecord`]
//! commits to the previous record's hash, so any insertion, deletion, or edit
//! anywhere in the log changes the head hash and is localized by
//! [`AuditLog::verify`]. Sign the head hash (e.g. with `risky-capsule`) to make
//! the whole chain externally verifiable.
//!
//! This is the "perfect auditability" core of the capsule product: attach an
//! `AuditLog` to a per-call [`Runtime`](crate::Runtime), run the tool, and hand
//! a reviewer a record they cannot silently alter.

use std::sync::Mutex;

use sha2::{Digest, Sha256};

use crate::caps::{CapCheck, CapDecision, syscall_required_cap};
use crate::tracer::Tracer;

/// The verdict a capability check produced.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum CapVerdict {
    /// Allowed.
    Allow,
    /// Denied (guest saw `-EPERM` / alloc failure).
    Deny,
    /// Denied and the run was aborted.
    Halt,
}

impl CapVerdict {
    fn tag(self) -> u8 {
        match self {
            CapVerdict::Allow => 0,
            CapVerdict::Deny => 1,
            CapVerdict::Halt => 2,
        }
    }
}

/// One audited event.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum AuditEvent {
    /// Invocation envelope, recorded first.
    Invocation {
        /// Capsule / tool name.
        name: String,
        /// Number of granted caps.
        granted_caps: u32,
    },
    /// The guest issued an `ECALL`.
    Syscall {
        /// Syscall number (`a7`).
        nr: u64,
        /// Argument registers `a0..a5`.
        args: [u64; 6],
    },
    /// The capability mediator was consulted.
    Cap {
        /// Verdict.
        verdict: CapVerdict,
        /// Required capability kind (`"File"`, `"Net"`, `"Mem"`, …).
        kind: String,
        /// Operation description.
        op: String,
        /// Deny reason (empty when allowed).
        reason: String,
    },
    /// A resource limit tripped.
    Limit {
        /// Which limit.
        which: String,
    },
    /// The run finished.
    Outcome {
        /// Exit/outcome code.
        code: i64,
        /// Retired instructions at exit.
        instret: u64,
    },
}

impl AuditEvent {
    /// Deterministic byte encoding used for the chain hash.
    fn encode(&self, out: &mut Vec<u8>) {
        fn put_str(out: &mut Vec<u8>, s: &str) {
            out.extend_from_slice(&(s.len() as u32).to_le_bytes());
            out.extend_from_slice(s.as_bytes());
        }
        match self {
            AuditEvent::Invocation { name, granted_caps } => {
                out.push(0);
                put_str(out, name);
                out.extend_from_slice(&granted_caps.to_le_bytes());
            }
            AuditEvent::Syscall { nr, args } => {
                out.push(1);
                out.extend_from_slice(&nr.to_le_bytes());
                for a in args {
                    out.extend_from_slice(&a.to_le_bytes());
                }
            }
            AuditEvent::Cap { verdict, kind, op, reason } => {
                out.push(2);
                out.push(verdict.tag());
                put_str(out, kind);
                put_str(out, op);
                put_str(out, reason);
            }
            AuditEvent::Limit { which } => {
                out.push(3);
                put_str(out, which);
            }
            AuditEvent::Outcome { code, instret } => {
                out.push(4);
                out.extend_from_slice(&code.to_le_bytes());
                out.extend_from_slice(&instret.to_le_bytes());
            }
        }
    }

    fn kind_str(&self) -> &'static str {
        match self {
            AuditEvent::Invocation { .. } => "invocation",
            AuditEvent::Syscall { .. } => "syscall",
            AuditEvent::Cap { .. } => "cap",
            AuditEvent::Limit { .. } => "limit",
            AuditEvent::Outcome { .. } => "outcome",
        }
    }
}

/// One link in the audit chain.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct AuditRecord {
    /// Zero-based sequence number.
    pub seq: u64,
    /// Hash of the previous record (`[0; 32]` for the genesis record).
    pub prev_hash: [u8; 32],
    /// `SHA-256(seq || prev_hash || encode(event))`.
    pub hash: [u8; 32],
    /// The recorded event.
    pub event: AuditEvent,
}

fn record_hash(seq: u64, prev: &[u8; 32], event: &AuditEvent) -> [u8; 32] {
    let mut buf = Vec::with_capacity(64);
    buf.extend_from_slice(&seq.to_le_bytes());
    buf.extend_from_slice(prev);
    event.encode(&mut buf);
    Sha256::digest(&buf).into()
}

/// Append-only, hash-chained audit log. Implements [`Tracer`].
#[derive(Default)]
pub struct AuditLog {
    records: Mutex<Vec<AuditRecord>>,
}

impl AuditLog {
    /// A fresh, empty log.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Append `event`, extending the chain.
    pub fn record(&self, event: AuditEvent) {
        let mut recs = self.records.lock().expect("audit mutex poisoned");
        let seq = recs.len() as u64;
        let prev = recs.last().map_or([0u8; 32], |r| r.hash);
        let hash = record_hash(seq, &prev, &event);
        recs.push(AuditRecord { seq, prev_hash: prev, hash, event });
    }

    /// Number of records.
    #[must_use]
    pub fn len(&self) -> usize {
        self.records.lock().expect("audit mutex poisoned").len()
    }

    /// Whether the log is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The chain head hash — commits to the entire log. `[0; 32]` if empty.
    #[must_use]
    pub fn head(&self) -> [u8; 32] {
        self.records
            .lock()
            .expect("audit mutex poisoned")
            .last()
            .map_or([0u8; 32], |r| r.hash)
    }

    /// A snapshot of the records.
    #[must_use]
    pub fn snapshot(&self) -> Vec<AuditRecord> {
        self.records.lock().expect("audit mutex poisoned").clone()
    }

    /// Verify the internal chain. `Ok(())` if intact, else `Err(seq)` of the
    /// first record whose hash or back-link is inconsistent.
    pub fn verify(&self) -> Result<(), u64> {
        verify_chain(&self.records.lock().expect("audit mutex poisoned"))
    }

    /// Export the chain as JSON Lines (one record per line).
    #[must_use]
    pub fn to_jsonl(&self) -> String {
        use std::fmt::Write;
        let recs = self.records.lock().expect("audit mutex poisoned");
        let mut s = String::new();
        for r in recs.iter() {
            let _ = writeln!(
                s,
                "{{\"seq\":{},\"kind\":\"{}\",\"prev\":\"{}\",\"hash\":\"{}\"}}",
                r.seq,
                r.event.kind_str(),
                hex32(&r.prev_hash),
                hex32(&r.hash),
            );
        }
        s
    }
}

/// Verify an externally-held chain (e.g. one loaded from disk). `Ok(())` if
/// intact, else `Err(seq)` of the first inconsistent record.
pub fn verify_chain(records: &[AuditRecord]) -> Result<(), u64> {
    let mut prev = [0u8; 32];
    for (i, r) in records.iter().enumerate() {
        if r.seq != i as u64 || r.prev_hash != prev {
            return Err(i as u64);
        }
        if record_hash(r.seq, &r.prev_hash, &r.event) != r.hash {
            return Err(i as u64);
        }
        prev = r.hash;
    }
    Ok(())
}

fn hex32(b: &[u8; 32]) -> String {
    use std::fmt::Write;
    let mut s = String::with_capacity(64);
    for x in b {
        let _ = write!(s, "{x:02x}");
    }
    s
}

impl Tracer for AuditLog {
    fn on_syscall(&self, nr: u64, args: &[u64; 6]) {
        self.record(AuditEvent::Syscall { nr, args: *args });
    }

    fn on_limit(&self, which: &str) {
        self.record(AuditEvent::Limit { which: which.to_string() });
    }

    fn on_cap_check(&self, op: &CapCheck, decision: &CapDecision) {
        let (kind, opdesc) = match op {
            CapCheck::MemAlloc { len } => ("Mem".to_string(), format!("MemAlloc({len})")),
            CapCheck::Syscall { nr, .. } => (
                syscall_required_cap(*nr).unwrap_or("none").to_string(),
                format!("Syscall({nr})"),
            ),
        };
        let (verdict, reason) = match decision {
            CapDecision::Allow => (CapVerdict::Allow, String::new()),
            CapDecision::Deny(r) => (CapVerdict::Deny, r.to_string()),
            CapDecision::Halt(r) => (CapVerdict::Halt, r.to_string()),
        };
        self.record(AuditEvent::Cap { verdict, kind, op: opdesc, reason });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::caps::DenyReason;

    #[test]
    fn chain_builds_and_verifies() {
        let log = AuditLog::new();
        log.record(AuditEvent::Invocation { name: "gh-search".into(), granted_caps: 2 });
        log.on_syscall(56, &[3, 0x1000, 0, 0, 0, 0]); // openat
        log.on_cap_check(
            &CapCheck::Syscall { nr: 56, args: [3, 0x1000, 0, 0, 0, 0] },
            &CapDecision::Allow,
        );
        log.on_cap_check(
            &CapCheck::Syscall { nr: 198, args: [0; 6] },
            &CapDecision::Halt(DenyReason::NotGranted { cap_kind: "Net" }),
        );
        log.record(AuditEvent::Outcome { code: 0, instret: 74_500_000 });

        assert_eq!(log.len(), 5);
        assert_ne!(log.head(), [0u8; 32]);
        assert_eq!(log.verify(), Ok(()));
        // JSONL has one line per record.
        assert_eq!(log.to_jsonl().lines().count(), 5);
    }

    #[test]
    fn tamper_is_detected_and_localized() {
        let log = AuditLog::new();
        log.on_syscall(64, &[1, 0, 0, 0, 0, 0]); // write
        log.on_syscall(56, &[3, 0x2000, 0, 0, 0, 0]); // openat
        log.on_syscall(57, &[3, 0, 0, 0, 0, 0]); // close
        let mut recs = log.snapshot();
        assert_eq!(verify_chain(&recs), Ok(()));

        // Forge the middle event (change which path was opened) without
        // recomputing hashes — the chain must reject it at that record.
        recs[1].event = AuditEvent::Syscall { nr: 56, args: [3, 0xdead, 0, 0, 0, 0] };
        assert_eq!(verify_chain(&recs), Err(1));
    }

    #[test]
    fn deletion_is_detected() {
        let log = AuditLog::new();
        for nr in [64u64, 56, 57, 93] {
            log.on_syscall(nr, &[0; 6]);
        }
        let mut recs = log.snapshot();
        recs.remove(2); // drop a record; seq/back-links no longer line up
        assert!(verify_chain(&recs).is_err());
    }

    #[test]
    fn head_changes_with_any_edit() {
        let build = |args: [u64; 6]| {
            let log = AuditLog::new();
            log.on_syscall(56, &args);
            log.head()
        };
        assert_ne!(build([3, 0x1000, 0, 0, 0, 0]), build([3, 0x1001, 0, 0, 0, 0]));
    }
}
