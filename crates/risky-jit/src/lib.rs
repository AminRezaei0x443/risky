//! risky-jit: baseline single-pass JIT.
//!
//! M5 ships the AArch64 backend first (matches the development host).
//! x86_64 lands in M6 per a deviation from DESIGN-v1's stated order, so
//! we can validate JIT output natively in CI without emulation.
//!
//! Public surface is intentionally tiny in M5 — see [`ExecMem`] for the
//! W^X executable-memory primitive everything else is built on.

#[cfg(target_arch = "aarch64")]
pub mod aarch64;
#[cfg(target_arch = "aarch64")]
pub mod codegen;
pub mod execmem;
pub mod helpers;
#[cfg(target_arch = "aarch64")]
pub mod cse;
#[cfg(target_arch = "aarch64")]
pub mod dce;
#[cfg(target_arch = "aarch64")]
pub mod ir;
#[cfg(target_arch = "aarch64")]
pub mod lower;

pub use execmem::{ExecError, ExecMem};

#[cfg(target_arch = "aarch64")]
pub use codegen::{
    BackendKind, CompiledBlock, LinkSite, STOP_FAULT, STOP_NEXT_BLOCK, STOP_UNSUPPORTED,
    compile_block, compile_block_for, jit_exit_to_runtime,
};
