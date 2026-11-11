//! Typed wrappers around [`Runtime::call`].
//!
//! [`Runtime::typed_call`] does the RISC-V calling-convention marshalling
//! automatically: each argument's `HostArg` impl writes itself into the
//! next free register slot(s) and, for buffer types, allocates guest
//! memory via the host-driven mmap path. The return value comes back
//! in `a0` unpacked through [`HostInt::from_ret`]. A
//! [`TypedCallResult`] mirrors [`CallResult`] but with a typed
//! `Returned` variant.
//!
//! Most embedders use the [`crate::declare_calls!`] macro, which emits
//! one wrapper function per declared signature. The direct
//! `typed_call` API is also usable for one-offs or cases the macro
//! can't express.
//!
//! # Supported argument types
//!
//! - **Single-register primitives** (`HostInt`): `u8`/`u16`/`u32`/`u64`,
//!   `i8`/`i16`/`i32`/`i64`, `usize`/`isize`, `bool`, `()`. RV64 sign-
//!   extends signed values smaller than XLEN.
//! - **Byte slices** (`&[u8]`, `&str`): two register slots `(ptr, len)`.
//!   The wrapper allocates guest memory via [`Runtime::host_alloc`],
//!   copies the host bytes in, hands the guest `(ptr, len)`, then frees
//!   on return (LIFO order so the bump allocator reclaims fully).
//!
//! # Return types
//!
//! Single-register `HostInt` for v1. Buffer returns (`Vec<u8>`,
//! `String`) are tracked as a follow-up — they need a caller-allocated
//! convention or guest cooperation.
//!
//! # Handler support
//!
//! `typed_call` is generic over the syscall handler `H` — any
//! `SyscallHandler` works for primitive-only calls. Buffer args
//! (`&[u8]`, `&str`) route through [`SyscallHandler::host_alloc`],
//! whose default impl returns [`AllocError::Unsupported`] —
//! [`LinuxLike`] overrides it with mmap-backed allocation. Custom
//! handlers that want buffer support implement `host_alloc` /
//! `host_free` themselves.

use crate::Module;
#[cfg(all(feature = "jit", any(target_arch = "aarch64", target_arch = "x86_64")))]
use crate::runtime::JitBackend;
use crate::runtime::{CallError, CallResult, CallTarget, Runtime};
use risky_core::host::{AllocError, SyscallHandler};
use risky_core::{LoaderMemory, Trap};

/// Outcome of [`Runtime::typed_call`] / a
/// [`declare_calls!`](crate::declare_calls)-generated wrapper.
/// Mirrors [`CallResult`] but with `Returned` carrying a value of
/// the requested host type.
#[derive(Debug, Clone)]
pub enum TypedCallResult<T> {
    /// Guest returned. `Returned(T)` is the typed unpacking of `a0`.
    Returned(T),
    /// Guest invoked the exit syscall mid-call.
    Exited(i32),
    /// Guest tripped a trap the runtime doesn't translate back into a
    /// return (illegal instruction, misalignment, page fault).
    Trapped(Trap),
    /// Hit a resource limit before returning.
    LimitReached(&'static str),
    /// The capability layer hard-aborted the call (M12.11) — see
    /// [`RunOutcome::Halted`](crate::RunOutcome::Halted).
    Halted(crate::DenyReason),
}

/// Error from a typed call. Covers symbol lookup, host-side allocation,
/// and guest-memory writes for buffer args.
#[derive(Debug)]
pub enum TypedCallError {
    /// Symbol not found in the module's exports.
    UnknownSymbol(String),
    /// Host-driven `mmap` failed — guest mmap region is full.
    HostAlloc(AllocError),
    /// Writing the staged buffer into guest memory faulted.
    GuestMem(Trap),
    /// More than 8 register slots were requested (RV64 register-only
    /// fast path tops out at a0..a7).
    TooManyArgs {
        /// Total register-slot count the caller tried to pack.
        requested: usize,
    },
}

impl std::fmt::Display for TypedCallError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TypedCallError::UnknownSymbol(s) => write!(f, "unknown symbol `{s}`"),
            TypedCallError::HostAlloc(e) => write!(f, "host_alloc failed: {e}"),
            TypedCallError::GuestMem(t) => write!(f, "guest memory fault: {t:?}"),
            TypedCallError::TooManyArgs { requested } => {
                write!(f, "{requested} register slots requested; max 8")
            }
        }
    }
}

impl std::error::Error for TypedCallError {}

impl From<CallError> for TypedCallError {
    fn from(e: CallError) -> Self {
        match e {
            CallError::UnknownSymbol(s) => TypedCallError::UnknownSymbol(s),
        }
    }
}

/// Host types that fit in a single RISC-V register. See module docs.
pub trait HostInt: Sized {
    /// Pack `self` into a single u64 register slot.
    fn into_arg(self) -> u64;
    /// Unpack a u64 register value back into `Self`.
    fn from_ret(v: u64) -> Self;
}

macro_rules! impl_host_int_unsigned {
    ($($t:ty),*) => {$(
        impl HostInt for $t {
            #[inline] fn into_arg(self) -> u64 { self as u64 }
            #[inline] fn from_ret(v: u64) -> Self { v as $t }
        }
    )*};
}
macro_rules! impl_host_int_signed {
    ($($t:ty),*) => {$(
        impl HostInt for $t {
            #[inline] fn into_arg(self) -> u64 { self as i64 as u64 }
            #[inline] fn from_ret(v: u64) -> Self { v as $t }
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

/// Mutable scratch space that arg-staging code writes into. Holds the
/// up-to-8 register slots and a list of `(addr, len)` pairs for each
/// `host_alloc`'d region — used to release allocations after the call.
pub struct StagedArgs {
    slots: [u64; 8],
    slots_len: usize,
    allocs: [(u64, u64); 8],
    allocs_len: usize,
}

impl StagedArgs {
    fn new() -> Self {
        Self {
            slots: [0; 8],
            slots_len: 0,
            allocs: [(0, 0); 8],
            allocs_len: 0,
        }
    }

    /// View the populated register slots as a slice (a0..a_N).
    #[inline]
    pub fn as_slice(&self) -> &[u64] {
        &self.slots[..self.slots_len]
    }

    /// Push a single-register primitive into the next slot.
    #[inline]
    fn push_int(&mut self, v: u64) -> Result<(), TypedCallError> {
        if self.slots_len >= 8 {
            return Err(TypedCallError::TooManyArgs {
                requested: self.slots_len + 1,
            });
        }
        self.slots[self.slots_len] = v;
        self.slots_len += 1;
        Ok(())
    }

    /// Push a `(ptr, len)` pair and track the allocation for later release.
    #[inline]
    fn push_buf(&mut self, addr: u64, len: u64) -> Result<(), TypedCallError> {
        if self.slots_len + 2 > 8 {
            return Err(TypedCallError::TooManyArgs {
                requested: self.slots_len + 2,
            });
        }
        self.slots[self.slots_len] = addr;
        self.slots[self.slots_len + 1] = len;
        self.slots_len += 2;
        // allocs always has room (≤ 4 since each buf takes 2 slots).
        self.allocs[self.allocs_len] = (addr, len);
        self.allocs_len += 1;
        Ok(())
    }

    /// Release every staged allocation, LIFO. Pairs with `host_alloc`
    /// calls so the bump allocator reclaims fully.
    fn release<H: SyscallHandler, M: LoaderMemory>(self, rt: &mut Runtime<H, M>) {
        for i in (0..self.allocs_len).rev() {
            let (addr, len) = self.allocs[i];
            rt.host_free(addr, len);
        }
    }
}

/// One argument's-worth of work for [`Runtime::typed_call`]: knows its
/// register footprint, how to write itself into the staging buffer
/// (allocating guest memory if needed for buffer args).
pub trait HostArg: Sized {
    /// Number of `u64` register slots this arg occupies.
    const SLOTS: usize;
    /// Stage: append the arg's representation onto `staged`. May allocate
    /// guest memory via `rt.host_alloc` for buffer types — that path
    /// surfaces [`AllocError::Unsupported`] on handlers that don't
    /// implement [`SyscallHandler::host_alloc`].
    fn stage<H: SyscallHandler, M: LoaderMemory>(
        self,
        rt: &mut Runtime<H, M>,
        staged: &mut StagedArgs,
    ) -> Result<(), TypedCallError>;
}

// Blanket: every `HostInt` is a single-slot `HostArg`. Does not touch
// the allocator, so it works with any `H: SyscallHandler`.
impl<T: HostInt> HostArg for T {
    const SLOTS: usize = 1;
    #[inline]
    fn stage<H: SyscallHandler, M: LoaderMemory>(
        self,
        _: &mut Runtime<H, M>,
        staged: &mut StagedArgs,
    ) -> Result<(), TypedCallError> {
        staged.push_int(self.into_arg())
    }
}

// `&[u8]` — two slots; allocates via the handler's `host_alloc`. With
// the default `SyscallHandler` impl that returns `Unsupported`, this
// arg type surfaces an error for custom handlers without buffer
// support; `LinuxLike` overrides with real mmap-backed allocation.
impl HostArg for &[u8] {
    const SLOTS: usize = 2;
    fn stage<H: SyscallHandler, M: LoaderMemory>(
        self,
        rt: &mut Runtime<H, M>,
        staged: &mut StagedArgs,
    ) -> Result<(), TypedCallError> {
        let len = self.len() as u64;
        let addr = rt.host_alloc(len).map_err(TypedCallError::HostAlloc)?;
        rt.write_guest(addr, self)
            .map_err(TypedCallError::GuestMem)?;
        staged.push_buf(addr, len)
    }
}

// `&str` — same wire shape as `&[u8]`; go through the byte impl.
impl HostArg for &str {
    const SLOTS: usize = 2;
    #[inline]
    fn stage<H: SyscallHandler, M: LoaderMemory>(
        self,
        rt: &mut Runtime<H, M>,
        staged: &mut StagedArgs,
    ) -> Result<(), TypedCallError> {
        <&[u8] as HostArg>::stage(self.as_bytes(), rt, staged)
    }
}

/// Tuple of [`HostArg`]s. Implemented for arities 0–8.
pub trait HostArgs: Sized {
    /// Stage every arg in the tuple into a fresh [`StagedArgs`],
    /// allocating guest memory for buffer args.
    fn stage<H: SyscallHandler, M: LoaderMemory>(
        self,
        rt: &mut Runtime<H, M>,
    ) -> Result<StagedArgs, TypedCallError>;
}

impl HostArgs for () {
    #[inline]
    fn stage<H: SyscallHandler, M: LoaderMemory>(
        self,
        _: &mut Runtime<H, M>,
    ) -> Result<StagedArgs, TypedCallError> {
        Ok(StagedArgs::new())
    }
}

// Tuple impls. The 8-arity case uses `I` for its last type param to
// avoid clashing with the method-level `H: SyscallHandler` bound.
macro_rules! impl_host_args_tuple {
    ($($ty:ident => $field:tt),+) => {
        impl<$($ty: HostArg),+> HostArgs for ($($ty,)+) {
            fn stage<H: SyscallHandler, M: LoaderMemory>(
                self,
                rt: &mut Runtime<H, M>,
            ) -> Result<StagedArgs, TypedCallError> {
                let mut staged = StagedArgs::new();
                $(
                    <$ty as HostArg>::stage(self.$field, rt, &mut staged)?;
                )+
                Ok(staged)
            }
        }
    };
}

impl_host_args_tuple!(A => 0);
impl_host_args_tuple!(A => 0, B => 1);
impl_host_args_tuple!(A => 0, B => 1, C => 2);
impl_host_args_tuple!(A => 0, B => 1, C => 2, D => 3);
impl_host_args_tuple!(A => 0, B => 1, C => 2, D => 3, E => 4);
impl_host_args_tuple!(A => 0, B => 1, C => 2, D => 3, E => 4, F => 5);
impl_host_args_tuple!(A => 0, B => 1, C => 2, D => 3, E => 4, F => 5, G => 6);
impl_host_args_tuple!(A => 0, B => 1, C => 2, D => 3, E => 4, F => 5, G => 6, I => 7);

/// Map an untyped [`CallResult`] into a typed [`TypedCallResult<R>`].
#[inline]
fn map_result<R: HostInt>(r: CallResult) -> TypedCallResult<R> {
    match r {
        CallResult::Returned { a0, .. } => TypedCallResult::Returned(R::from_ret(a0)),
        CallResult::Exited(c) => TypedCallResult::Exited(c),
        CallResult::Trapped(t) => TypedCallResult::Trapped(t),
        CallResult::LimitReached(s) => TypedCallResult::LimitReached(s),
        CallResult::Halted(r) => TypedCallResult::Halted(r),
    }
}

#[cfg(all(feature = "jit", any(target_arch = "aarch64", target_arch = "x86_64")))]
impl<H: SyscallHandler, M: JitBackend> Runtime<H, M> {
    /// Call a guest function by symbol with typed arguments and a typed
    /// return. Slice / string args are auto-marshalled into guest
    /// memory via [`Runtime::host_alloc`]; allocations are released
    /// (LIFO) after the call returns — even on call error — so the
    /// host-mmap bump allocator reclaims fully.
    ///
    /// Generic over the syscall handler: primitive-only arg lists
    /// work with any `H: SyscallHandler`. Buffer args (`&[u8]`,
    /// `&str`) require the handler's `host_alloc` to succeed — for
    /// custom handlers without buffer support the default impl
    /// returns [`AllocError::Unsupported`], surfaced as
    /// [`TypedCallError::HostAlloc`].
    ///
    /// Runs under the configured [`crate::Engine`].
    pub fn typed_call<A, R>(
        &mut self,
        module: &Module,
        name: &str,
        args: A,
    ) -> Result<TypedCallResult<R>, TypedCallError>
    where
        A: HostArgs,
        R: HostInt,
    {
        let staged = args.stage(self)?;
        let call_result = self.call(module, CallTarget::Symbol(name), staged.as_slice());
        staged.release(self);
        let r = call_result.map_err(TypedCallError::from)?;
        Ok(map_result::<R>(r))
    }
}

#[cfg(not(all(feature = "jit", any(target_arch = "aarch64", target_arch = "x86_64"))))]
impl<H: SyscallHandler, M: LoaderMemory> Runtime<H, M> {
    /// Call a guest function by symbol with typed arguments and a typed
    /// return. See the native-JIT impl for full semantics.
    pub fn typed_call<A, R>(
        &mut self,
        module: &Module,
        name: &str,
        args: A,
    ) -> Result<TypedCallResult<R>, TypedCallError>
    where
        A: HostArgs,
        R: HostInt,
    {
        let staged = args.stage(self)?;
        let call_result = self.call(module, CallTarget::Symbol(name), staged.as_slice());
        staged.release(self);
        let r = call_result.map_err(TypedCallError::from)?;
        Ok(map_result::<R>(r))
    }
}
