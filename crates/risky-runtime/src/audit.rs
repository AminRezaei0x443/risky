//! M16: a ready-made syscall-audit [`Tracer`].
//!
//! Attach a [`SyscallAudit`] to a `Runtime` and run a plugin to discover
//! exactly which syscalls it reaches (and which capability checks fired).
//! This is the "run M15 plugins under `tracer=audit-syscalls` to produce a
//! list of every syscall they touch" tool from the roadmap — useful on its own
//! for sizing the `LinuxLike` surface a plugin needs.

use crate::caps::{CapCheck, CapDecision};
use crate::tracer::Tracer;
use std::sync::Mutex;

/// One recorded syscall.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SyscallRecord {
    /// RV64 syscall number (`a7`).
    pub nr: u64,
    /// Human-readable name, or `"sys_<nr>"` if unknown to [`syscall_name`].
    pub name: &'static str,
    /// Argument registers `a0..a5`.
    pub args: [u64; 6],
}

/// Recording syscall-audit tracer. `Send + Sync`, so one auditor can observe
/// many `Runtime` instances of a `Module`.
#[derive(Default)]
pub struct SyscallAudit {
    syscalls: Mutex<Vec<SyscallRecord>>,
    denials: Mutex<Vec<&'static str>>,
}

impl SyscallAudit {
    /// A fresh, empty auditor.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Every syscall observed, in order.
    #[must_use]
    pub fn records(&self) -> Vec<SyscallRecord> {
        self.syscalls.lock().expect("audit poisoned").clone()
    }

    /// Distinct syscall names observed, deduplicated, in first-seen order —
    /// the "what does this plugin need" summary.
    #[must_use]
    pub fn distinct_names(&self) -> Vec<&'static str> {
        let mut seen = Vec::new();
        for r in self.syscalls.lock().expect("audit poisoned").iter() {
            if !seen.contains(&r.name) {
                seen.push(r.name);
            }
        }
        seen
    }

    /// Capability-kind names that were denied during the run.
    #[must_use]
    pub fn denials(&self) -> Vec<&'static str> {
        self.denials.lock().expect("audit poisoned").clone()
    }
}

impl Tracer for SyscallAudit {
    fn on_syscall(&self, nr: u64, args: &[u64; 6]) {
        self.syscalls.lock().expect("audit poisoned").push(SyscallRecord {
            nr,
            name: syscall_name(nr),
            args: *args,
        });
    }

    fn on_cap_check(&self, _op: &CapCheck, decision: &CapDecision) {
        if let CapDecision::Deny(reason) = decision {
            let kind = match reason {
                crate::caps::DenyReason::NotGranted { cap_kind } => cap_kind,
                crate::caps::DenyReason::OutOfScope { .. } => "OutOfScope",
            };
            self.denials.lock().expect("audit poisoned").push(kind);
        }
    }
}

/// Map a RV64 (asm-generic) Linux syscall number to a stable name. Covers the
/// syscalls `LinuxLike` implements plus the common ones a ported runtime
/// reaches; unknown numbers return `"sys_<nr>"`-style is not possible without
/// allocation, so they return `"<unknown>"` (the number is still in the record).
#[must_use]
pub fn syscall_name(nr: u64) -> &'static str {
    match nr {
        17 => "getcwd",
        29 => "ioctl",
        48 => "faccessat",
        56 => "openat",
        57 => "close",
        62 => "lseek",
        63 => "read",
        64 => "write",
        66 => "writev",
        78 => "readlinkat",
        80 => "fstat",
        93 => "exit",
        94 => "exit_group",
        96 => "set_tid_address",
        98 => "futex",
        113 => "clock_gettime",
        134 => "rt_sigaction",
        135 => "rt_sigprocmask",
        153 => "times",
        160 => "uname",
        169 => "gettimeofday",
        172 => "getpid",
        174 => "getuid",
        178 => "gettid",
        198 => "socket",
        203 => "connect",
        214 => "brk",
        215 => "munmap",
        220 => "clone",
        221 => "execve",
        222 => "mmap",
        226 => "mprotect",
        233 => "madvise",
        261 => "prlimit64",
        278 => "getrandom",
        _ => "<unknown>",
    }
}
