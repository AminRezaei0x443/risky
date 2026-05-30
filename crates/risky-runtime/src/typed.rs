//! Typed wrappers around [`Runtime::call`].
//!
//! [`Runtime::typed_call`] does the RISC-V calling-convention
//! marshalling automatically: arguments implementing [`HostInt`] go
//! into `a0..a7` with the right sign/zero extension, and the return
//! value comes back unpacked from `a0` as the requested type. A
//! [`TypedCallResult`] mirrors [`CallResult`] but with a typed
//! `Returned` variant.
//!
//! Most embedders use the [`crate::declare_calls!`] macro, which
//! emits one wrapper function per declared signature. `typed_call`
//! is also usable directly for one-offs or cases the macro can't
//! express.
//!
//! # Supported types
//!
//! - Integer primitives: `u8`/`u16`/`u32`/`u64`, `i8`/`i16`/`i32`/
//!   `i64`, `usize`/`isize`, and `bool`. RV64 sign-extends signed
//!   values smaller than XLEN and zero-extends unsigned ones; the
//!   `HostInt` impls match.
//! - `()` as a return type — meaning "ignore `a0`".
//! - Argument arities 0 through 8 (the register-only fast path; pass
//!   more by reaching for [`Runtime::call`] directly).
//!
//! Floats are intentionally out of scope: RV64F/D values travel in
//! `fa0..fa7`, not the integer arg registers, and our high-level
//! [`Runtime::call`] surface doesn't expose float-arg staging.

#[cfg(target_arch = "aarch64")]
use crate::runtime::JitBackend;
use crate::runtime::{CallError, CallResult, CallTarget, Runtime};
use crate::Module;
#[cfg(not(target_arch = "aarch64"))]
use risky_core::LoaderMemory;
use risky_core::Trap;
use risky_syscall::SyscallHandler;

/// Outcome of [`Runtime::typed_call`] / a [`declare_calls!`]-generated
/// wrapper. Mirrors [`CallResult`] but with `Returned` carrying a
/// value of the requested host type.
#[derive(Debug, Clone)]
pub enum TypedCallResult<T> {
    /// Guest returned. `value` is the typed unpacking of `a0`.
    Returned(T),
    /// Guest invoked the exit syscall mid-call.
    Exited(i32),
    /// Guest tripped a trap that the runtime doesn't translate back
    /// into a return (illegal instruction, misalignment, page fault).
    Trapped(Trap),
    /// Hit a resource limit before returning.
    LimitReached(&'static str),
}

/// Host types that fit in a single RISC-V register (`a0..a7` for
/// args, `a0` for the single return value).
///
/// Implemented for the primitive integer types and `bool`, with
/// representation matching the RV64 calling convention. `()` is also
/// implemented — meaningful only as a return type, where it means
/// "ignore the return register".
pub trait HostInt: Sized {
    /// Pack `self` into the 64-bit register slot.
    fn into_arg(self) -> u64;
    /// Unpack a 64-bit register value back into the host type.
    fn from_ret(v: u64) -> Self;
}

macro_rules! impl_host_int_unsigned {
    ($($t:ty),*) => {$(
        impl HostInt for $t {
            #[inline]
            fn into_arg(self) -> u64 { self as u64 }
            #[inline]
            fn from_ret(v: u64) -> Self { v as $t }
        }
    )*};
}
macro_rules! impl_host_int_signed {
    ($($t:ty),*) => {$(
        impl HostInt for $t {
            #[inline]
            fn into_arg(self) -> u64 { self as i64 as u64 }
            #[inline]
            fn from_ret(v: u64) -> Self { v as $t }
        }
    )*};
}

impl_host_int_unsigned!(u8, u16, u32, u64, usize);
impl_host_int_signed!(i8, i16, i32, i64, isize);

impl HostInt for bool {
    #[inline]
    fn into_arg(self) -> u64 {
        u64::from(self)
    }
    #[inline]
    fn from_ret(v: u64) -> Self {
        v != 0
    }
}

impl HostInt for () {
    #[inline]
    fn into_arg(self) -> u64 {
        0
    }
    #[inline]
    fn from_ret(_: u64) -> Self {}
}

/// Up-to-8-slot argument buffer (matches the a0..a7 capacity of the
/// RISC-V calling convention). Pass [`as_slice`](Self::as_slice) to
/// the underlying [`Runtime::call`].
pub struct ArgBuf {
    buf: [u64; 8],
    len: usize,
}

impl ArgBuf {
    /// View the populated prefix as a slice ready for `Runtime::call`.
    #[inline]
    pub fn as_slice(&self) -> &[u64] {
        &self.buf[..self.len]
    }
}

/// Tuples of [`HostInt`] that pack into the up-to-eight register
/// arguments of the RISC-V calling convention. Implemented for
/// arities 0 through 8.
pub trait HostArgs {
    fn into_args(self) -> ArgBuf;
}

impl HostArgs for () {
    #[inline]
    fn into_args(self) -> ArgBuf {
        ArgBuf { buf: [0; 8], len: 0 }
    }
}

macro_rules! impl_host_args_for_tuple {
    ($n:literal; $($t:ident => $idx:tt),+) => {
        impl<$($t: HostInt),+> HostArgs for ($($t,)+) {
            #[inline]
            fn into_args(self) -> ArgBuf {
                let mut buf = [0u64; 8];
                $( buf[$idx] = self.$idx.into_arg(); )+
                ArgBuf { buf, len: $n }
            }
        }
    };
}

impl_host_args_for_tuple!(1; A => 0);
impl_host_args_for_tuple!(2; A => 0, B => 1);
impl_host_args_for_tuple!(3; A => 0, B => 1, C => 2);
impl_host_args_for_tuple!(4; A => 0, B => 1, C => 2, D => 3);
impl_host_args_for_tuple!(5; A => 0, B => 1, C => 2, D => 3, E => 4);
impl_host_args_for_tuple!(6; A => 0, B => 1, C => 2, D => 3, E => 4, F => 5);
impl_host_args_for_tuple!(7; A => 0, B => 1, C => 2, D => 3, E => 4, F => 5, G => 6);
impl_host_args_for_tuple!(8; A => 0, B => 1, C => 2, D => 3, E => 4, F => 5, G => 6, H => 7);

/// Map an untyped [`CallResult`] into a typed [`TypedCallResult<R>`]
/// by unpacking `a0` through `R`'s [`HostInt`] impl.
#[inline]
fn map_result<R: HostInt>(r: CallResult) -> TypedCallResult<R> {
    match r {
        CallResult::Returned { a0, .. } => TypedCallResult::Returned(R::from_ret(a0)),
        CallResult::Exited(c) => TypedCallResult::Exited(c),
        CallResult::Trapped(t) => TypedCallResult::Trapped(t),
        CallResult::LimitReached(s) => TypedCallResult::LimitReached(s),
    }
}

#[cfg(target_arch = "aarch64")]
impl<H: SyscallHandler, M: JitBackend> Runtime<H, M> {
    /// Call a guest function by symbol with typed arguments and a
    /// typed return. Runs under the configured [`crate::Engine`],
    /// same as [`Runtime::call`].
    pub fn typed_call<A, R>(
        &mut self,
        module: &Module,
        name: &str,
        args: A,
    ) -> Result<TypedCallResult<R>, CallError>
    where
        A: HostArgs,
        R: HostInt,
    {
        let buf = args.into_args();
        let r = self.call(module, CallTarget::Symbol(name), buf.as_slice())?;
        Ok(map_result::<R>(r))
    }
}

#[cfg(not(target_arch = "aarch64"))]
impl<H: SyscallHandler, M: LoaderMemory> Runtime<H, M> {
    /// Call a guest function by symbol with typed arguments and a
    /// typed return.
    pub fn typed_call<A, R>(
        &mut self,
        module: &Module,
        name: &str,
        args: A,
    ) -> Result<TypedCallResult<R>, CallError>
    where
        A: HostArgs,
        R: HostInt,
    {
        let buf = args.into_args();
        let r = self.call(module, CallTarget::Symbol(name), buf.as_slice())?;
        Ok(map_result::<R>(r))
    }
}
