//! Page-aligned executable memory with W^X discipline.
//!
//! ## Apple Silicon (macOS aarch64)
//!
//! macOS on Apple Silicon requires `MAP_JIT` to mmap RWX-eligible
//! memory, and per-thread `pthread_jit_write_protect_np` to toggle
//! between writable (W) and executable (X). The kernel never lets a
//! page be both writable AND executable at the same time for a given
//! thread — that's the whole point of the discipline.
//!
//! The flow:
//! 1. `mmap` with `MAP_JIT | MAP_PRIVATE | MAP_ANON`, prot = RWX.
//! 2. Toggle write-mode (`pthread_jit_write_protect_np(0)`), write code.
//! 3. Toggle exec-mode (`pthread_jit_write_protect_np(1)`).
//! 4. `sys_icache_invalidate(ptr, len)` to flush the i-cache.
//! 5. Cast `ptr` to a `fn` pointer and call.
//!
//! ## Linux (x86_64 / aarch64)
//!
//! Simpler: `mmap` with `PROT_READ | PROT_WRITE`, write code, then
//! `mprotect` to `PROT_READ | PROT_EXEC`. AArch64 still needs an
//! i-cache flush (via a small inline-asm sequence) before execution.

use core::ptr;
use std::io;

#[derive(Debug, thiserror::Error)]
pub enum ExecError {
    #[error("mmap failed: {0}")]
    Mmap(io::Error),
    #[error("mprotect failed: {0}")]
    Mprotect(io::Error),
    #[error("requested size 0")]
    ZeroSize,
}

/// One page-aligned executable mapping. Drop unmaps.
///
/// The typical lifecycle is:
///
/// ```ignore
/// let mut mem = ExecMem::alloc(4096)?;
/// mem.write(&native_bytes);    // toggles to writable on Apple Silicon
/// let f: extern "C" fn() -> u64 = unsafe { mem.as_fn() };
/// let result = f();
/// ```
pub struct ExecMem {
    ptr: *mut u8,
    size: usize,
    written: usize,
}

// Safe to send between threads (no shared mutable state); on Apple
// Silicon the W^X toggle is per-thread but our typical use creates +
// finalizes on one thread.
unsafe impl Send for ExecMem {}

// Safe to share immutable references between threads. After `finalize`,
// the mapping is exec-only and never written through `&self`. Mutating
// methods (`write`, `finalize`) take `&mut self`, so the only operation
// that can race is reading the function pointer / dispatching into the
// code — both are race-free on read-only executable memory.
unsafe impl Sync for ExecMem {}

impl ExecMem {
    /// Allocate `size` bytes of executable memory rounded up to a page.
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
        })
    }

    /// Append `bytes` to the buffer. On macOS-aarch64 this transparently
    /// toggles the calling thread into writable mode.
    pub fn write(&mut self, bytes: &[u8]) {
        assert!(self.written + bytes.len() <= self.size, "exec mem overflow");
        with_writable(|| {
            // SAFETY: bounds checked above; both pointers are valid for
            // the duration of the copy.
            unsafe {
                ptr::copy_nonoverlapping(bytes.as_ptr(), self.ptr.add(self.written), bytes.len());
            }
        });
        self.written += bytes.len();
    }

    /// Mark the buffer executable + flush the i-cache. Must be called
    /// after the last `write` and before any execution.
    pub fn finalize(&mut self) {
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

    pub fn is_empty(&self) -> bool {
        self.written == 0
    }

    /// Capacity in bytes.
    pub fn capacity(&self) -> usize {
        self.size
    }

    /// Raw pointer to the start of the buffer.
    pub fn as_ptr(&self) -> *const u8 {
        self.ptr
    }

    /// Patch an 8-byte word inside a finalized executable mapping —
    /// used by block linking to update pool entries that the JIT
    /// reads from a literal pool. The toggle to writable mode is
    /// per-thread on Apple Silicon (`pthread_jit_write_protect_np`);
    /// on Linux and other Unix targets this temporarily flips the
    /// mapping from RX to RW and back to RX with `mprotect`, preserving
    /// W^X.
    ///
    /// # Safety
    /// Caller must ensure:
    /// - `off + 8 <= self.size`
    /// - `off` is 8-byte aligned
    /// - No other thread is executing the LDR that reads this word
    ///   without separate synchronization. In single-threaded use, the
    ///   `dsb ish` barrier issued here makes the write visible before
    ///   any subsequent code that runs on this thread.
    #[allow(clippy::cast_ptr_alignment)] // off asserted 8-byte aligned
    pub unsafe fn patch_u64(&self, off: usize, value: u64) {
        debug_assert!(off + 8 <= self.size);
        debug_assert!(off & 7 == 0, "pool entry must be 8-byte aligned");
        // SAFETY: caller-provided `off` is 8-byte aligned (asserted)
        // and within bounds; the underlying mapping is page-aligned so
        // ptr + off satisfies u64 alignment.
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
        // Data-sync barrier so the new value is observable before any
        // subsequent LDR completes. Pool entries are data, fetched by
        // a normal load — no instruction-cache flush needed.
        #[cfg(target_arch = "aarch64")]
        unsafe {
            core::arch::asm!("dsb ish", options(nostack, preserves_flags));
        }
    }

    /// Cast the start of the buffer to a function pointer with the given
    /// signature.
    ///
    /// # Safety
    /// The caller must ensure the buffer holds valid machine code
    /// matching the declared function signature, and that `finalize`
    /// has been called.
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
