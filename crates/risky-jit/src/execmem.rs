//! Page-aligned executable memory with a W^X discipline.
//!
//! [`ExecMem`] owns one anonymous private mapping. Code is copied in with
//! [`ExecMem::write`], made executable with [`ExecMem::finalize`], and called
//! through a function pointer obtained from [`ExecMem::as_fn`]. The mapping is
//! never writable and executable at the same time from the point of view of
//! the calling thread.
//!
//! ## macOS on AArch64
//!
//! The mapping is created with `MAP_JIT` and `PROT_READ | PROT_WRITE |
//! PROT_EXEC`. Writes are bracketed by `pthread_jit_write_protect_np(0)` and
//! `pthread_jit_write_protect_np(1)`, which switch only the *calling thread*
//! between writable and executable views. [`ExecMem::finalize`] leaves the
//! thread in executable mode and invalidates the instruction cache with
//! `sys_icache_invalidate`.
//!
//! ## Other Unix hosts
//!
//! The mapping is created `PROT_READ | PROT_WRITE`. [`ExecMem::finalize`]
//! changes the whole mapping to `PROT_READ | PROT_EXEC` with `mprotect`, so
//! the change applies to every thread in the process. On Linux AArch64 it
//! then cleans the data cache and invalidates the instruction cache for the
//! written range. x86-64 needs no explicit instruction-cache maintenance.

use core::ptr;
use std::io;
use std::sync::{Mutex, PoisonError};

/// Error returned by [`ExecMem::alloc`] and [`ExecMem::try_write`].
#[derive(Debug, thiserror::Error)]
pub enum ExecError {
    /// `mmap` failed. Carries the OS error read immediately after the call.
    #[error("mmap failed: {0}")]
    Mmap(io::Error),
    /// Reserved for `mprotect` failures. No current function returns it:
    /// [`ExecMem::finalize`] and [`ExecMem::patch_u64`] panic instead when
    /// `mprotect` fails.
    #[error("mprotect failed: {0}")]
    Mprotect(io::Error),
    /// [`ExecMem::alloc`] was called with a size of zero.
    #[error("requested size 0")]
    ZeroSize,
    /// [`ExecMem::try_write`] was called after [`ExecMem::finalize`].
    #[error("write after finalize")]
    Finalized,
    /// [`ExecMem::try_write`] would have written past
    /// [`ExecMem::capacity`].
    #[error("write exceeds the mapping's capacity")]
    CapacityExceeded,
}

/// One page-aligned mapping that holds native code. Dropping it unmaps the
/// pages.
///
/// The lifecycle is: [`alloc`](Self::alloc), one or more
/// [`write`](Self::write) calls that append bytes, one
/// [`finalize`](Self::finalize), then any number of calls through
/// [`as_fn`](Self::as_fn) or [`as_ptr`](Self::as_ptr). Block linking may
/// later rewrite 8-byte data words in place with
/// [`patch_u64`](Self::patch_u64).
///
/// Function pointers derived from the mapping are plain addresses and do not
/// borrow it. Callers must keep the `ExecMem` alive for as long as any such
/// pointer may be called, including pointers stored in other blocks' link
/// pools.
///
/// # Examples
///
/// ```
/// # #[cfg(target_arch = "x86_64")]
/// # fn main() -> Result<(), risky_jit::ExecError> {
/// use risky_jit::ExecMem;
///
/// // x86-64 SysV: `mov rax, rdi; ret` returns its first argument.
/// let mut mem = ExecMem::alloc(16)?;
/// mem.write(&[0x48, 0x89, 0xf8, 0xc3]);
/// mem.finalize();
/// // SAFETY: the mapping is finalized and holds a complete function with
/// // this signature; `mem` outlives every call through `f`.
/// let f: extern "C" fn(u64) -> u64 = unsafe { mem.as_fn() };
/// assert_eq!(f(42), 42);
/// # Ok(())
/// # }
/// # #[cfg(not(target_arch = "x86_64"))]
/// # fn main() {}
/// ```
pub struct ExecMem {
    ptr: *mut u8,
    size: usize,
    written: usize,
    finalized: bool,
    /// Serializes `patch_u64` calls on this mapping.
    patch_lock: Mutex<()>,
}

// Safe to send between threads (no shared mutable state); on Apple
// Silicon the W^X toggle is per-thread but our typical use creates +
// finalizes on one thread.
unsafe impl Send for ExecMem {}

// Safe to share immutable references between threads. After `finalize`,
// the mapping is exec-only. `write` and `finalize` take `&mut self`.
// `patch_u64` takes `&self` and writes; it serializes itself with
// `patch_lock`, and on Linux never makes the code non-executable.
unsafe impl Sync for ExecMem {}

impl ExecMem {
    /// Map `size` bytes, rounded up to a whole number of host pages.
    ///
    /// The new mapping is writable and not yet executable (except on macOS
    /// AArch64, where executability is controlled per thread; see the module
    /// documentation). [`len`](Self::len) is 0 and
    /// [`capacity`](Self::capacity) is the rounded size.
    ///
    /// # Errors
    ///
    /// Returns [`ExecError::ZeroSize`] if `size` is 0 and
    /// [`ExecError::Mmap`] if the kernel refuses the mapping.
    ///
    /// The page rounding is unchecked arithmetic: a `size` within one page
    /// of `usize::MAX` panics in debug builds and wraps in release builds.
    pub fn alloc(size: usize) -> Result<Self, ExecError> {
        if size == 0 {
            return Err(ExecError::ZeroSize);
        }
        let page = page_size();
        let rounded = (size + page - 1) & !(page - 1);

        // SAFETY: mmap with the documented flags is well-defined; we
        // null-check the return and propagate errors.
        let ptr = unsafe {
            #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
            let flags = libc::MAP_PRIVATE | libc::MAP_ANON | libc::MAP_JIT;
            #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
            let flags = libc::MAP_PRIVATE | libc::MAP_ANON;

            #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
            let prot = libc::PROT_READ | libc::PROT_WRITE | libc::PROT_EXEC;
            #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
            let prot = libc::PROT_READ | libc::PROT_WRITE;

            libc::mmap(ptr::null_mut(), rounded, prot, flags, -1, 0)
        };
        if ptr == libc::MAP_FAILED {
            return Err(ExecError::Mmap(io::Error::last_os_error()));
        }
        Ok(Self {
            ptr: ptr.cast::<u8>(),
            size: rounded,
            written: 0,
            finalized: false,
            patch_lock: Mutex::new(()),
        })
    }

    /// Copy `bytes` to the mapping immediately after the bytes already
    /// written.
    ///
    /// [`try_write`](Self::try_write) with a panic instead of an error.
    ///
    /// # Panics
    ///
    /// Panics if [`finalize`](Self::finalize) has already been called or if
    /// the total written length would exceed [`capacity`](Self::capacity).
    pub fn write(&mut self, bytes: &[u8]) {
        if let Err(error) = self.try_write(bytes) {
            panic!("ExecMem::write: {error}");
        }
    }

    /// Copy `bytes` to the mapping immediately after the bytes already
    /// written. On macOS AArch64 this switches the calling thread to
    /// writable mode for the copy and back to executable mode afterwards.
    ///
    /// # Errors
    ///
    /// Returns [`ExecError::Finalized`] after [`finalize`](Self::finalize)
    /// and [`ExecError::CapacityExceeded`] if the total written length would
    /// exceed [`capacity`](Self::capacity). Nothing is written on error.
    pub fn try_write(&mut self, bytes: &[u8]) -> Result<(), ExecError> {
        if self.finalized {
            return Err(ExecError::Finalized);
        }
        if bytes.len() > self.size - self.written {
            return Err(ExecError::CapacityExceeded);
        }
        with_writable(|| {
            // SAFETY: bounds checked above; both pointers are valid for
            // the duration of the copy.
            unsafe {
                ptr::copy_nonoverlapping(bytes.as_ptr(), self.ptr.add(self.written), bytes.len());
            }
        });
        self.written += bytes.len();
        Ok(())
    }

    /// Make the mapping executable and synchronize the instruction cache
    /// with the written bytes.
    ///
    /// Call this after the last [`write`](Self::write) and before executing
    /// any code from the mapping; later writes are rejected. See the module
    /// documentation for the per-host mechanism.
    ///
    /// # Panics
    ///
    /// Panics if `mprotect` fails (hosts other than macOS AArch64).
    pub fn finalize(&mut self) {
        self.finalized = true;
        // On macOS we toggle write-protect ON (= executable).
        // Elsewhere we mprotect to RX.
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        {
            unsafe {
                pthread_jit_write_protect_np(1);
                sys_icache_invalidate(self.ptr.cast(), self.written);
            }
        }
        #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
        {
            unsafe {
                mprotect_or_panic(self.ptr, self.size, libc::PROT_READ | libc::PROT_EXEC);
                #[cfg(target_arch = "aarch64")]
                aarch64_icache_invalidate(self.ptr, self.written);
            }
        }
    }

    /// Number of bytes written so far.
    pub fn len(&self) -> usize {
        self.written
    }

    /// Returns `true` if no bytes have been written.
    pub fn is_empty(&self) -> bool {
        self.written == 0
    }

    /// Size of the mapping in bytes: the size passed to
    /// [`alloc`](Self::alloc) rounded up to a whole number of pages.
    pub fn capacity(&self) -> usize {
        self.size
    }

    /// Address of the first byte of the mapping.
    ///
    /// Native entry points are this address plus an offset (for example
    /// `CompiledBlock::linked_entry_offset` on x86-64). The pointer is valid
    /// only while `self` is alive.
    pub fn as_ptr(&self) -> *const u8 {
        self.ptr
    }

    /// Overwrite the 8-byte word at byte offset `off` with `value` in a
    /// finalized mapping.
    ///
    /// Block linking uses this to retarget literal-pool entries that native
    /// exits load (with a data load, not an instruction fetch) before an
    /// indirect jump. No instruction-cache maintenance is performed, so
    /// `off` must not cover instruction bytes.
    ///
    /// Concurrent calls on the same mapping are serialized. How the word is
    /// written depends on the host:
    ///
    /// - **Linux:** the page containing `off` is copied into a fresh
    ///   mapping, the word is written there, the copy is made
    ///   `PROT_READ | PROT_EXEC` (with instruction-cache maintenance on
    ///   AArch64), and `mremap(MREMAP_FIXED)` replaces the original page
    ///   with it in one step. The code stays executable throughout, so other
    ///   threads may keep running code from the mapping. A thread that loads
    ///   the word concurrently sees either the old or the new value.
    /// - **macOS AArch64:** the word is written with the calling thread
    ///   temporarily in writable mode; other threads stay in executable
    ///   mode.
    /// - **Other Unix hosts:** the whole mapping is changed to
    ///   `PROT_READ | PROT_WRITE` with `mprotect`, written, and changed back
    ///   to `PROT_READ | PROT_EXEC`. During that window no thread can execute
    ///   code from the mapping.
    ///
    /// # Safety
    ///
    /// The caller must ensure that:
    ///
    /// - [`finalize`](Self::finalize) has already been called;
    /// - `off + 8 <= self.capacity()` and `off` is a multiple of 8 (checked
    ///   only by `debug_assert!`);
    /// - the 8 bytes at `off` are a data word that native code reads with a
    ///   normal load, not instruction bytes;
    /// - on hosts other than Linux and macOS AArch64, no thread executes
    ///   code from this mapping while the call runs (an instruction fetch
    ///   during the writable window faults with `SIGSEGV`);
    /// - `value` is a valid target for every native exit that reads this
    ///   word (for block-link pools: the entry address of a live compiled
    ///   block with the matching entry ABI, or the runtime-exit target).
    ///
    /// # Panics
    ///
    /// Panics if `mmap`, `mprotect`, or `mremap` fails.
    #[allow(clippy::cast_ptr_alignment)] // off asserted 8-byte aligned
    pub unsafe fn patch_u64(&self, off: usize, value: u64) {
        debug_assert!(off + 8 <= self.size);
        debug_assert!(off & 7 == 0, "pool entry must be 8-byte aligned");
        // SAFETY: caller-provided `off` is 8-byte aligned (asserted)
        // and within bounds; the underlying mapping is page-aligned so
        // ptr + off satisfies u64 alignment.
        let _patching = self.patch_lock.lock().unwrap_or_else(PoisonError::into_inner);
        #[cfg(target_os = "linux")]
        // SAFETY: `off` is in bounds (caller contract), so the page that
        // contains it lies inside this mapping.
        unsafe {
            replace_page_with_patched_copy(self.ptr, off, value);
        }
        #[cfg(not(target_os = "linux"))]
        {
            let dst = unsafe { self.ptr.add(off) }.cast::<u64>();
            #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
            unsafe {
                mprotect_or_panic(self.ptr, self.size, libc::PROT_READ | libc::PROT_WRITE);
            }
            with_writable(|| unsafe {
                ptr::write_volatile(dst, value);
            });
            #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
            unsafe {
                mprotect_or_panic(self.ptr, self.size, libc::PROT_READ | libc::PROT_EXEC);
            }
        }
        // Data-sync barrier so the new value is observable before any
        // subsequent LDR completes. Pool entries are data, fetched by
        // a normal load — no instruction-cache flush needed.
        #[cfg(target_arch = "aarch64")]
        unsafe {
            core::arch::asm!("dsb ish", options(nostack, preserves_flags));
        }
    }

    /// Reinterpret the start of the mapping as a function pointer of type
    /// `F`.
    ///
    /// The returned pointer does not borrow `self`.
    ///
    /// # Safety
    ///
    /// The caller must ensure that:
    ///
    /// - `F` is a function pointer type (for example
    ///   `extern "C" fn(*mut Cpu64, *mut ContigArena) -> u64`);
    /// - [`finalize`](Self::finalize) has been called;
    /// - offset 0 holds a complete function whose ABI, parameters, and
    ///   return type match `F`;
    /// - `self` stays alive, and is not dropped, while the pointer may still
    ///   be called;
    /// - every precondition of the native code itself is met at each call
    ///   (for compiled guest blocks, see the crate-level documentation).
    ///
    /// # Panics
    ///
    /// Panics if `size_of::<F>()` differs from the size of a pointer.
    pub unsafe fn as_fn<F: Copy>(&self) -> F {
        assert_eq!(
            core::mem::size_of::<F>(),
            core::mem::size_of::<*const ()>(),
            "F must be a function pointer"
        );
        // SAFETY: precondition guaranteed by caller.
        unsafe { core::mem::transmute_copy::<*const u8, F>(&(self.ptr.cast_const())) }
    }
}

impl Drop for ExecMem {
    fn drop(&mut self) {
        // SAFETY: ptr/size are from a successful mmap; munmap takes them
        // back exactly.
        unsafe {
            libc::munmap(self.ptr.cast(), self.size);
        }
    }
}

fn page_size() -> usize {
    // SAFETY: sysconf is safe to call.
    unsafe { libc::sysconf(libc::_SC_PAGESIZE) as usize }
}

/// Replace the page of the mapping at `base` that contains byte `off` with
/// an executable copy whose 8-byte word at `off` is `value`.
///
/// # Safety
///
/// `base` must be the page-aligned start of a live mapping whose page
/// containing `off` is readable, `off` must be 8-aligned, and no other
/// thread may write that page concurrently.
#[cfg(target_os = "linux")]
#[allow(clippy::cast_ptr_alignment)] // `off` is 8-aligned and pages are page-aligned
unsafe fn replace_page_with_patched_copy(base: *mut u8, off: usize, value: u64) {
    let page = page_size();
    let page_off = off & !(page - 1);
    // SAFETY: `page_off <= off`, inside the mapping (caller contract).
    let target = unsafe { base.add(page_off) };
    // SAFETY: anonymous private mapping; the result is checked below.
    let copy = unsafe {
        libc::mmap(
            ptr::null_mut(),
            page,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANON,
            -1,
            0,
        )
    };
    assert!(copy != libc::MAP_FAILED, "mmap failed: {}", io::Error::last_os_error());
    let copy = copy.cast::<u8>();
    // SAFETY: both ranges are one readable page; `copy` is writable and
    // distinct from `target`. `off - page_off` is 8-aligned and `+ 8` fits
    // in the page.
    unsafe {
        ptr::copy_nonoverlapping(target.cast_const(), copy, page);
        ptr::write(copy.add(off - page_off).cast::<u64>(), value);
        // Make the copied instructions visible to instruction fetch before
        // the copy becomes reachable at `target`.
        #[cfg(target_arch = "aarch64")]
        aarch64_icache_invalidate(copy, page);
        mprotect_or_panic(copy, page, libc::PROT_READ | libc::PROT_EXEC);
        // Atomically replace the old page: concurrent fetches and loads see
        // either the old or the new page, never an unmapped address.
        let moved = libc::mremap(
            copy.cast(),
            page,
            page,
            libc::MREMAP_MAYMOVE | libc::MREMAP_FIXED,
            target.cast::<libc::c_void>(),
        );
        if moved == libc::MAP_FAILED {
            let error = io::Error::last_os_error();
            libc::munmap(copy.cast(), page);
            panic!("mremap failed: {error}");
        }
        #[cfg(target_arch = "aarch64")]
        aarch64_icache_invalidate(target, page);
    }
}

#[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
unsafe fn mprotect_or_panic(ptr: *mut u8, size: usize, prot: i32) {
    // SAFETY: callers pass an mmap-owned page-aligned range from ExecMem.
    let rc = unsafe { libc::mprotect(ptr.cast(), size, prot) };
    assert_eq!(rc, 0, "mprotect failed: {}", io::Error::last_os_error());
}

/// Run `f` with the current thread in write-mode. On macOS-aarch64 we
/// toggle write-protect off, run the closure, toggle back on (so the
/// thread is in exec-mode by default). Elsewhere this is a no-op.
fn with_writable<F: FnOnce()>(f: F) {
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    unsafe {
        pthread_jit_write_protect_np(0);
        f();
        pthread_jit_write_protect_np(1);
    }
    #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
    {
        f();
    }
}

// ---- macOS / Apple Silicon JIT helpers
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
unsafe extern "C" {
    fn pthread_jit_write_protect_np(enabled: i32);
    fn sys_icache_invalidate(start: *mut core::ffi::c_void, len: usize);
}

// ---- AArch64 i-cache flush for Linux
#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
unsafe fn aarch64_icache_invalidate(ptr: *const u8, len: usize) {
    // __builtin___clear_cache equivalent — inlined here to avoid pulling
    // a build.rs. Range is [ptr, ptr+len).
    use core::arch::asm;
    let mut p = ptr as usize;
    let end = p + len;
    let line: usize;
    // SAFETY: reads the architectural cache-type register only.
    unsafe { asm!("mrs {0}, ctr_el0", out(reg) line) };
    let dline = 4usize << ((line >> 16) & 0xf);
    let iline = 4usize << (line & 0xf);
    let mut q = p & !(dline - 1);
    while q < end {
        // SAFETY: `q` is one data-cache line within the caller-provided
        // executable allocation range.
        unsafe { asm!("dc cvau, {0}", in(reg) q) };
        q += dline;
    }
    // SAFETY: architectural cache-maintenance ordering barrier.
    unsafe { asm!("dsb ish") };
    p &= !(iline - 1);
    while p < end {
        // SAFETY: `p` is one instruction-cache line within the
        // caller-provided executable allocation range.
        unsafe { asm!("ic ivau, {0}", in(reg) p) };
        p += iline;
    }
    // SAFETY: required architectural barriers after cache maintenance.
    unsafe {
        asm!("dsb ish");
        asm!("isb");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// On AArch64: `ret` = 0xd65f03c0 little-endian. A function that
    /// returns immediately. Returns whatever was in x0 at entry — which
    /// the C ABI says is the first argument.
    #[cfg(target_arch = "aarch64")]
    #[test]
    fn alloc_write_finalize_call_ret() {
        let mut mem = ExecMem::alloc(64).unwrap();
        // `ret` instruction.
        mem.write(&0xd65f03c0u32.to_le_bytes());
        mem.finalize();
        let f: extern "C" fn(u64) -> u64 = unsafe { mem.as_fn() };
        // The ABI says x0 carries both the first arg and the return,
        // so identity through `ret` => returns its argument.
        assert_eq!(f(42), 42);
    }

    /// Function that returns 0x1234 via:
    ///   movz x0, #0x1234
    ///   ret
    #[cfg(target_arch = "aarch64")]
    #[test]
    fn return_constant_via_movz() {
        let mut mem = ExecMem::alloc(64).unwrap();
        // movz x0, #0x1234, lsl 0  =>  0xd2824680
        // Encoding: sf=1 (64-bit), opc=10 (movz), hw=00, imm16=0x1234, Rd=0
        // Bits: 1 10 10010 1 00 0001001000110100 00000
        // = 1101_0010_1000_0010_0100_0110_1000_0000 = 0xd2824680
        mem.write(&0xd2824680u32.to_le_bytes());
        mem.write(&0xd65f03c0u32.to_le_bytes()); // ret
        mem.finalize();
        let f: extern "C" fn() -> u64 = unsafe { mem.as_fn() };
        assert_eq!(f(), 0x1234);
    }

    /// x86_64 System V: first integer arg arrives in RDI, return value
    /// leaves in RAX. Emit `mov rax, rdi; ret`.
    #[cfg(target_arch = "x86_64")]
    #[test]
    fn x86_64_alloc_write_finalize_call_identity() {
        let mut mem = ExecMem::alloc(64).unwrap();
        mem.write(&[0x48, 0x89, 0xf8]); // mov rax, rdi
        mem.write(&[0xc3]); // ret
        mem.finalize();
        let f: extern "C" fn(u64) -> u64 = unsafe { mem.as_fn() };
        assert_eq!(f(42), 42);
    }

    /// Function that returns 0x1234 via `mov rax, imm64; ret`.
    #[cfg(target_arch = "x86_64")]
    #[test]
    fn x86_64_return_constant_via_mov_imm64() {
        let mut mem = ExecMem::alloc(64).unwrap();
        mem.write(&[0x48, 0xb8]); // mov rax, imm64
        mem.write(&0x1234u64.to_le_bytes());
        mem.write(&[0xc3]); // ret
        mem.finalize();
        let f: extern "C" fn() -> u64 = unsafe { mem.as_fn() };
        assert_eq!(f(), 0x1234);
    }

    #[test]
    fn write_after_finalize_is_rejected() {
        let mut mem = ExecMem::alloc(64).unwrap();
        mem.write(&[0xc3]);
        mem.finalize();
        assert!(matches!(mem.try_write(&[0x90]), Err(ExecError::Finalized)));
        assert_eq!(mem.len(), 1);
    }

    #[test]
    #[should_panic(expected = "write after finalize")]
    fn write_after_finalize_panics_instead_of_faulting() {
        let mut mem = ExecMem::alloc(64).unwrap();
        mem.finalize();
        mem.write(&[0x90]);
    }

    #[test]
    fn try_write_rejects_overflow_without_writing() {
        let mut mem = ExecMem::alloc(1).unwrap();
        let cap = mem.capacity();
        assert!(matches!(
            mem.try_write(&vec![0; cap + 1]),
            Err(ExecError::CapacityExceeded)
        ));
        assert!(mem.is_empty());
    }

    /// A function that returns the 8-byte literal at offset 8 of its own
    /// mapping.
    fn literal_loader() -> ExecMem {
        let mut mem = ExecMem::alloc(64).unwrap();
        #[cfg(target_arch = "x86_64")]
        {
            mem.write(&[0x48, 0x8b, 0x05]); // mov rax, [rip + 1]
            mem.write(&1i32.to_le_bytes());
            mem.write(&[0xc3]); // ret
        }
        #[cfg(target_arch = "aarch64")]
        {
            mem.write(&0x5800_0040u32.to_le_bytes()); // ldr x0, #8
            mem.write(&0xd65f_03c0u32.to_le_bytes()); // ret
        }
        mem.write(&0u64.to_le_bytes());
        mem.finalize();
        mem
    }

    /// Regression: patching used to `mprotect` the whole mapping to RW, so a
    /// thread executing code in it at that moment died with `SIGSEGV`.
    #[cfg(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64")))]
    #[test]
    fn patch_u64_while_other_threads_execute_the_mapping() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        let mem = Arc::new(literal_loader());
        let stop = Arc::new(AtomicBool::new(false));
        let runners: Vec<_> = (0..3)
            .map(|_| {
                let mem = Arc::clone(&mem);
                let stop = Arc::clone(&stop);
                std::thread::spawn(move || {
                    // SAFETY: finalized mapping holding the loader above.
                    let f: extern "C" fn() -> u64 = unsafe { mem.as_fn() };
                    let mut calls = 0u64;
                    while !stop.load(Ordering::Relaxed) {
                        let v = f();
                        assert!(v < 2_000, "loaded a value that was never stored: {v}");
                        calls += 1;
                    }
                    calls
                })
            })
            .collect();
        for value in 1..2_000u64 {
            // SAFETY: offset 8 is the aligned literal the loader reads.
            unsafe { mem.patch_u64(8, value) };
        }
        stop.store(true, Ordering::Relaxed);
        for runner in runners {
            runner.join().expect("runner thread survived concurrent patching");
        }
        // SAFETY: as above.
        let f: extern "C" fn() -> u64 = unsafe { mem.as_fn() };
        assert_eq!(f(), 1_999);
    }

    /// Patch a finalized RX mapping, then execute code that loads the
    /// patched literal via RIP-relative addressing:
    /// `mov rax, [rip + 1]; ret; .quad value`.
    #[cfg(target_arch = "x86_64")]
    #[test]
    fn x86_64_patch_u64_preserves_executable_mapping() {
        let mut mem = ExecMem::alloc(64).unwrap();
        mem.write(&[0x48, 0x8b, 0x05]); // mov rax, qword ptr [rip + disp32]
        mem.write(&1i32.to_le_bytes()); // pool at offset 8, next RIP is 7
        mem.write(&[0xc3]); // ret
        mem.write(&0u64.to_le_bytes());
        mem.finalize();
        // SAFETY: offset 8 is the aligned literal pool written above.
        unsafe {
            mem.patch_u64(8, 0xfeed_face_cafe_beefu64);
        }
        let f: extern "C" fn() -> u64 = unsafe { mem.as_fn() };
        assert_eq!(f(), 0xfeed_face_cafe_beefu64);
    }
}
