//! Syscall recording through [`Tracer`].
//!
//! [`SyscallAudit`] records syscall numbers and arguments for inspection after
//! execution. Recording is observational and does not change any decision.

use crate::caps::{CapCheck, CapDecision};
use crate::tracer::Tracer;
use std::sync::Mutex;

/// One recorded syscall.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SyscallRecord {
    /// RV64 syscall number (`a7`).
    pub nr: u64,
    /// [`syscall_name`] of `nr`; `"<unknown>"` for unlisted numbers.
    pub name: &'static str,
    /// Argument registers `a0..a5`.
    pub args: [u64; 6],
}

/// A [`Tracer`] that records every userspace syscall and every denied
/// capability check. Requires the `audit` feature.
///
/// Records accumulate without bound across all runs and runtimes the
/// auditor is attached to. `Send + Sync`, so one auditor can be shared.
///
/// # Panics
///
/// Methods panic if the internal mutex was poisoned by a panic in another
/// thread.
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

    /// Every syscall observed, in order, including denied ones.
    #[must_use]
    pub fn records(&self) -> Vec<SyscallRecord> {
        self.syscalls.lock().expect("audit poisoned").clone()
    }

    /// Distinct [`syscall_name`] values observed, in first-seen order.
    /// Unlisted numbers all collapse to `"<unknown>"`; use
    /// [`records`](Self::records) for the numbers.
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

    /// One entry per [`CapDecision::Deny`] observed: the missing kind name
    /// for [`DenyReason::NotGranted`](crate::DenyReason::NotGranted), or
    /// `"OutOfScope"` for a scope denial. `Halt` decisions (with
    /// `halt_on_cap_deny`) are not recorded here.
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

/// Name of an RV64 (asm-generic) Linux syscall number, or `"<unknown>"`.
///
/// Covers a fixed subset of common calls. Some numbers that `LinuxLike`
/// implements, such as `newfstatat` (79), `unlinkat` (35), `getdents64`
/// (61), and `fcntl` (25), are not listed and return `"<unknown>"`.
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
