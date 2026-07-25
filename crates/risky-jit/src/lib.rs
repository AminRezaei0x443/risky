//! risky-jit: baseline single-pass JIT.
//!
//! M5 shipped the AArch64 backend first. M11 brings up the x86_64
//! backend so Linux servers can run the JIT natively.
//!
//! Public surface is intentionally tiny in M5 — see [`ExecMem`] for the
//! W^X executable-memory primitive everything else is built on.

#[cfg(target_arch = "aarch64")]
pub mod aarch64;
#[cfg(target_arch = "aarch64")]
pub mod codegen;
#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
pub mod cse;
#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
pub mod dce;
pub mod execmem;
pub mod helpers;
#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
pub mod ir;
#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
pub mod lower;
#[cfg(target_arch = "x86_64")]
pub mod x86_64;
#[cfg(all(feature = "cranelift", target_arch = "x86_64"))]
pub mod cranelift_backend;
#[cfg(all(feature = "cranelift", target_arch = "x86_64"))]
pub mod trace;

pub use execmem::{ExecError, ExecMem};

/// Native host ISA selected at compile time.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HostIsa {
    /// AArch64 host backend.
    Aarch64,
    /// x86_64 host backend.
    X86_64,
    /// Host ISA without a native JIT backend.
    Unsupported,
}

impl HostIsa {
    /// Return the host ISA this crate was compiled for.
    pub const fn current() -> Self {
        #[cfg(target_arch = "aarch64")]
        {
            Self::Aarch64
        }
        #[cfg(target_arch = "x86_64")]
        {
            Self::X86_64
        }
        #[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
        {
            Self::Unsupported
        }
    }
}

#[cfg(target_arch = "aarch64")]
pub use codegen::{
    BackendKind, CompiledBlock, LinkSite, STOP_FAULT, STOP_NEXT_BLOCK, STOP_UNSUPPORTED,
    compile_block, compile_block_for, jit_exit_to_runtime,
};

#[cfg(target_arch = "x86_64")]
pub use x86_64::{
    BackendKind, CompiledBlock, LinkSite, STOP_FAULT, STOP_FUEL, STOP_NEXT_BLOCK, STOP_UNSUPPORTED,
    compile_block, compile_block_for, jit_exit_to_runtime,
};
