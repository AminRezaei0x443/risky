//! Typed calls into guest functions, built on [`Runtime::call`].
//!
//! The public contract is documented on [`Runtime::typed_call`] and
//! [`crate::declare_calls!`].

use crate::Module;
#[cfg(all(feature = "jit", any(target_arch = "aarch64", target_arch = "x86_64")))]
use crate::runtime::JitBackend;
use crate::runtime::{CallError, CallResult, CallTarget, Runtime};
use risky_core::host::{AllocError, SyscallHandler};
use risky_core::{LoaderMemory, Trap};

/// Outcome of [`Runtime::typed_call`] or a
/// [`declare_calls!`](crate::declare_calls) wrapper: [`CallResult`] with the
/// returned value converted to `T`.
#[derive(Debug, Clone)]
pub enum TypedCallResult<T> {
    /// The function returned; the value is [`HostInt::from_ret`] of `a0`
    /// (`a1` is discarded).
    Returned(T),
    /// See [`CallResult::Exited`].
    Exited(i32),
    /// See [`CallResult::Trapped`].
    Trapped(Trap),
    /// See [`CallResult::LimitReached`].
    LimitReached(&'static str),
    /// See [`CallResult::Halted`].
    Halted(crate::DenyReason),
    /// See [`CallResult::TestSignal`].
    TestSignal {
        /// Raw value read from `tohost`.
        raw: u64,
    },
}

/// Errors that prevent a typed call from starting the guest.
#[derive(Debug)]
pub enum TypedCallError {
    /// The symbol is not in the module's ELF symbol table.
    UnknownSymbol(String),
    /// [`Runtime::host_alloc`] failed while staging a `&[u8]` or `&str`
    /// argument: [`AllocError::Denied`] without a `Cap::Mem` grant,
    /// [`AllocError::Unsupported`] for handlers without host allocation, or
    /// [`AllocError::OutOfMemory`] when the mmap region is exhausted.
    HostAlloc(AllocError),
    /// Copying a staged buffer into guest memory faulted.
    GuestMem(Trap),
    /// The arguments need more than the eight argument registers
    /// `a0..a7`. Each [`HostInt`] takes one register and each buffer two.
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

/// A host value passed or returned in one 64-bit register.
///
/// Implemented for `u8`, `u16`, `u32`, `u64`, `usize`, `i8`, `i16`, `i32`,
/// `i64`, `isize`, `bool`, and `()`. Arguments are widened to 64 bits as
/// the RISC-V LP64 calling convention requires: signed values and `u32` are
/// sign-extended (so `0x8000_0000u32` is passed as `0xffff_ffff_8000_0000`),
/// and `u8`, `u16`, and `bool` are zero-extended. Returns are truncated with
/// `as`; `bool` is `a0 != 0`, and `()` ignores the register (as an argument
/// it still uses one register, holding 0).
pub trait HostInt: Sized {
    /// Register value for `self`.
    fn into_arg(self) -> u64;
    /// `Self` from a register value.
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

impl_host_int_unsigned!(u8, u16, u64, usize);

// LP64: 32-bit values in 64-bit registers are sign-extended, including
// `unsigned int`.
impl HostInt for u32 {
    #[inline]
    fn into_arg(self) -> u64 {
        self as i32 as i64 as u64
    }
    #[inline]
    fn from_ret(v: u64) -> Self {
        v as u32
    }
}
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

/// Register values and guest buffers staged for one typed call.
///
/// Created by [`HostArgs::stage`] and passed to [`HostArg::stage`]. Holds up
/// to eight register values and the `(addr, len)` of each buffer allocated
/// with [`Runtime::host_alloc`], which [`Runtime::typed_call`] frees after the
/// call.
pub struct StagedArgs {
    slots: [u64; 8],
    slots_len: usize,
    /// `(addr, allocated length)` of each staged buffer.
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

    /// The staged register values, in `a0..` order.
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

    /// Fail with `TooManyArgs` unless `n` more register slots are free.
    #[inline]
    fn check_room(&self, n: usize) -> Result<(), TypedCallError> {
        if self.slots_len + n > 8 {
            return Err(TypedCallError::TooManyArgs {
                requested: self.slots_len + n,
            });
        }
        Ok(())
    }

    /// Push a `(ptr, len)` pair and track the allocation (`alloc_len`
    /// bytes at `addr`) for later release. The caller has checked room.
    #[inline]
    fn push_buf(&mut self, addr: u64, len: u64, alloc_len: u64) {
        self.slots[self.slots_len] = addr;
        self.slots[self.slots_len + 1] = len;
        self.slots_len += 2;
        // allocs always has room (≤ 4 since each buf takes 2 slots).
        self.allocs[self.allocs_len] = (addr, alloc_len);
        self.allocs_len += 1;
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

/// One argument of [`Runtime::typed_call`].
///
/// Implemented for every [`HostInt`] (one register) and for `&[u8]` and
/// `&str` (two registers: guest pointer, then length in bytes). Buffer
/// arguments are copied into memory from [`Runtime::host_alloc`], so they
/// need a [`Cap::Mem`](crate::Cap::Mem) grant and a handler that supports
/// host allocation (`LinuxLike` with `linux_stack`). An empty buffer is
/// passed as a valid, non-null pointer to a one-byte allocation with length
/// 0. The guest must not keep the pointer after returning; the buffer is
/// freed after the call. A `&str` is passed without a NUL terminator.
pub trait HostArg: Sized {
    /// Number of registers this argument occupies.
    const SLOTS: usize;
    /// Append this argument's register values to `staged`, allocating and
    /// filling guest memory for buffers.
    ///
    /// # Errors
    ///
    /// [`TypedCallError::HostAlloc`], [`TypedCallError::GuestMem`], or
    /// [`TypedCallError::TooManyArgs`]. An implementation must free anything
    /// it allocated for this argument before returning an error; buffers
    /// already recorded in `staged` are freed by [`HostArgs::stage`].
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
        staged.check_room(2)?;
        let len = self.len() as u64;
        // An empty buffer still gets a real allocation, so the guest sees a
        // valid non-null pointer.
        let alloc_len = len.max(1);
        let addr = rt.host_alloc(alloc_len).map_err(TypedCallError::HostAlloc)?;
        if let Err(trap) = rt.write_guest(addr, self) {
            rt.host_free(addr, alloc_len);
            return Err(TypedCallError::GuestMem(trap));
        }
        staged.push_buf(addr, len, alloc_len);
        Ok(())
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

/// A tuple of [`HostArg`]s, staged left to right into `a0..a7`.
/// Implemented for tuples of 0 to 8 elements.
pub trait HostArgs: Sized {
    /// Stage every element into a new [`StagedArgs`].
    ///
    /// # Errors
    ///
    /// The first error from [`HostArg::stage`]. Buffers staged before the
    /// failing element are freed before returning.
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
                    if let Err(e) = <$ty as HostArg>::stage(self.$field, rt, &mut staged) {
                        staged.release(rt);
                        return Err(e);
                    }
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
        CallResult::TestSignal { raw } => TypedCallResult::TestSignal { raw },
    }
}

#[cfg(all(feature = "jit", any(target_arch = "aarch64", target_arch = "x86_64")))]
impl<H: SyscallHandler, M: JitBackend> Runtime<H, M> {
    /// Call the guest function `name` with typed arguments and convert
    /// `a0` to `R`. Requires the `typed` feature.
    ///
    /// Arguments are staged left to right into `a0..a7` (see [`HostArg`]);
    /// buffer arguments are copied into guest memory from
    /// [`Runtime::host_alloc`]. The call then runs exactly like
    /// [`Runtime::call`] under the configured [`Engine`](crate::Engine),
    /// including its register and limit semantics. Afterwards the staged
    /// buffers are freed in reverse order, whatever the outcome.
    ///
    /// ```no_run
    /// use risky_runtime::{Cap, Caps, Module, ModuleConfig, Runtime, TypedCallResult};
    ///
    /// let module = Module::from_elf(std::fs::read("plugin.elf")?, &ModuleConfig::new())?;
    /// // Buffer arguments use host_alloc, which needs a Cap::Mem grant.
    /// let caps = Caps::empty().grant(Cap::Mem { read: 0..u64::MAX, write: 0..u64::MAX });
    /// let mut rt = Runtime::builder().caps(caps).build(&module)?;
    /// // Guest: `u64 count_bytes(const uint8_t *ptr, size_t len, uint8_t byte)`.
    /// let n: TypedCallResult<u64> = rt.typed_call(&module, "count_bytes", (&b"banana"[..], b'a'))?;
    /// # let _ = n;
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    ///
    /// # Errors
    ///
    /// - [`TypedCallError::HostAlloc`], [`TypedCallError::GuestMem`], or
    ///   [`TypedCallError::TooManyArgs`] while staging. The guest does not
    ///   run, and every buffer staged for the call is freed.
    /// - [`TypedCallError::UnknownSymbol`] if `name` is not in the symbol
    ///   table. Staging happens first, so the buffers are allocated and then
    ///   freed.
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
    /// Call the guest function `name` with typed arguments and convert
    /// `a0` to `R`. Requires the `typed` feature.
    ///
    /// Arguments are staged left to right into `a0..a7` (see [`HostArg`]);
    /// buffer arguments are copied into guest memory from
    /// [`Runtime::host_alloc`]. The call then runs exactly like
    /// [`Runtime::call`] under the configured [`Engine`](crate::Engine),
    /// including its register and limit semantics. Afterwards the staged
    /// buffers are freed in reverse order, whatever the outcome.
    ///
    /// ```no_run
    /// use risky_runtime::{Cap, Caps, Module, ModuleConfig, Runtime, TypedCallResult};
    ///
    /// let module = Module::from_elf(std::fs::read("plugin.elf")?, &ModuleConfig::new())?;
    /// // Buffer arguments use host_alloc, which needs a Cap::Mem grant.
    /// let caps = Caps::empty().grant(Cap::Mem { read: 0..u64::MAX, write: 0..u64::MAX });
    /// let mut rt = Runtime::builder().caps(caps).build(&module)?;
    /// // Guest: `u64 count_bytes(const uint8_t *ptr, size_t len, uint8_t byte)`.
    /// let n: TypedCallResult<u64> = rt.typed_call(&module, "count_bytes", (&b"banana"[..], b'a'))?;
    /// # let _ = n;
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    ///
    /// # Errors
    ///
    /// - [`TypedCallError::HostAlloc`], [`TypedCallError::GuestMem`], or
    ///   [`TypedCallError::TooManyArgs`] while staging. The guest does not
    ///   run, and every buffer staged for the call is freed.
    /// - [`TypedCallError::UnknownSymbol`] if `name` is not in the symbol
    ///   table. Staging happens first, so the buffers are allocated and then
    ///   freed.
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
