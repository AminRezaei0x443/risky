//! Sparse guest memory with copy-on-write page sharing.
//!
//! [`SparsePages`] stores guest memory as [`PAGE_SIZE`]-byte pages keyed by
//! page number (`addr >> PAGE_BITS`), each with its own [`Perm`] set. Any
//! 64-bit guest address can be mapped, and host memory is allocated only for
//! mapped pages. Accesses to unmapped pages fault with
//! [`MemFault::PermissionDenied`] and `have: Perm::NONE`.
//!
//! [`SparsePages::cow_clone`] creates a copy that shares every page buffer
//! with the original. The first write to a shared page, from either copy,
//! copies that page before writing.
//!
//! Compared with [`crate::ContigArena`], every access performs a page lookup
//! and accesses that cross a page boundary are split per page.

use core::cell::Cell;
use risky_core::{GuestMemory, LoaderMemory, MemFault, Perm};
use std::collections::BTreeMap;
use std::sync::Arc;

/// log2 of [`PAGE_SIZE`].
pub const PAGE_BITS: u32 = 12;
/// Page size in bytes (4 KiB). Mapping, unmapping, and permissions apply to
/// whole pages.
pub const PAGE_SIZE: u64 = 1 << PAGE_BITS;
const PAGE_MASK: u64 = PAGE_SIZE - 1;

#[derive(Clone, Debug)]
struct Page {
    perm: Perm,
    dirty: bool,
    /// Value of `SparsePages::generation` when this page was last mapped or
    /// had its permissions changed.
    generation: u32,
    /// `Arc` so cloning a `SparsePages` (e.g. instantiating another
    /// instance of the same module) shares the page byte buffer copy-on-write.
    /// The first write to a shared page copies it via `Arc::make_mut`.
    data: Arc<[u8; PAGE_SIZE as usize]>,
}

impl Page {
    fn fresh(perm: Perm) -> Self {
        Self {
            perm,
            dirty: false,
            generation: 0,
            data: Arc::new([0u8; PAGE_SIZE as usize]),
        }
    }

    /// CoW-aware mutable access to the page bytes. If the buffer is shared,
    /// `make_mut` copies it first (this is the copy-on-write fault). Returns
    /// whether the buffer was relocated, so the caller can invalidate the JIT
    /// page-host cache (its pointer would otherwise be stale).
    fn data_mut(&mut self) -> (&mut [u8; PAGE_SIZE as usize], bool) {
        let before = Arc::as_ptr(&self.data).cast::<u8>();
        let data = Arc::make_mut(&mut self.data);
        let relocated = data.as_ptr() != before;
        (data, relocated)
    }
}

/// Page-granular guest memory with copy-on-write cloning.
///
/// # Guest access checks
///
/// The [`GuestMemory`] methods check, in this order:
///
/// 1. Alignment. 2-, 4-, and 8-byte data accesses must be naturally aligned.
///    `fetch_u16` and `fetch_u32` need only 2-byte alignment (RVC). Failure
///    returns [`MemFault::Misaligned`].
/// 2. Mapping and permission, per page touched. Each page must be mapped and
///    grant `R` (reads), `W` (writes), or `X` (fetches). Failure returns
///    [`MemFault::PermissionDenied`] with the first failing address in that
///    page. A `fetch_u32` at the last two bytes of a page reads from two
///    pages; aligned data accesses never cross a page.
///
/// Writes check every touched page before writing, so a rejected access does
/// not modify memory.
///
/// # Mapping
///
/// [`map`](Self::map), [`unmap`](Self::unmap), and
/// [`protect`](Self::protect) round the range outward to whole pages: every
/// page that overlaps `[addr, addr + len)` is affected.
///
/// # Host-side methods
///
/// [`write_bytes_unchecked`](Self::write_bytes_unchecked) (also the
/// [`LoaderMemory`] impl) ignores permissions but still requires mapped
/// pages. It is for loaders and must not be called with guest-chosen ranges
/// on the guest's behalf.
///
/// # Native-engine fields
///
/// The public `jit_page_*` fields form a one-page cache that native engines
/// read at fixed offsets to access a page without a call. The backend
/// maintains them. Safe code can assign them, but an engine that trusts
/// modified values can access arbitrary host memory, so treat them as
/// read-only.
///
/// # Example
///
/// ```
/// use risky_memory::{GuestMemory, MemFault, Perm, SparsePages};
///
/// let mut base = SparsePages::new();
/// // Rounded out to the two pages 0x7fff_0000_0000..0x7fff_0000_2000.
/// base.map(0x7fff_0000_0000, 0x1001, Perm::RW)?;
/// base.write_u64(0x7fff_0000_0000, 1)?;
///
/// let mut child = base.cow_clone();
/// assert_eq!(child.shared_pages(), 2);
///
/// // The child's write copies only the page it touches.
/// child.write_u64(0x7fff_0000_0000, 2)?;
/// assert_eq!(base.read_u64(0x7fff_0000_0000)?, 1);
/// assert_eq!(child.read_u64(0x7fff_0000_0000)?, 2);
/// assert_eq!(child.shared_pages(), 1);
///
/// // Unmapped pages fault.
/// assert!(matches!(
///     base.read_u8(0x1000),
///     Err(MemFault::PermissionDenied { have: Perm::NONE, .. })
/// ));
/// # Ok::<(), MemFault>(())
/// ```
#[derive(Debug)]
pub struct SparsePages {
    /// page_number -> Page. Page number = guest_addr >> PAGE_BITS.
    pages: BTreeMap<u64, Page>,
    /// Page number of the last successful lookup, or `NO_PAGE`. A `Cell` so
    /// `&self` lookups can update it.
    last_page: Cell<u64>,
    /// Mutation counter bumped on every `map`, `protect`, and `unmap`.
    generation: u32,
    /// The same, without wrapping: [`GuestMemory::perm_generation`].
    perm_generation: u64,

    // ---- JIT inline page-walk cache.
    //
    // The JIT-emitted code reads these three fields through the
    // arena pointer (x22) on every memory access. On a hit (`addr >>
    // 12 == jit_page_num` AND the requested perm bit is set AND the
    // access doesn't straddle the page boundary) the JIT bypasses
    // the helper and does an inline load/store at
    // `jit_page_host + (addr & 0xFFF)`.
    //
    // The helper (jit_load/store/lr/sc/amo_*_sparse) updates these
    // after a successful access, so subsequent accesses to the same
    // page short-circuit. `map/protect/unmap` reset
    // `jit_page_num` to `NO_PAGE` so stale snapshots can't survive
    // a page-table mutation.
    //
    /// Page number (`addr >> PAGE_BITS`) described by
    /// [`jit_page_host`](Self::jit_page_host) and
    /// [`jit_page_perm`](Self::jit_page_perm), or `u64::MAX` when the cache
    /// is empty.
    ///
    /// Set after each successful checked data read or write (not after
    /// fetches) to the page containing the access's first byte. Cleared by
    /// [`map`](Self::map), [`unmap`](Self::unmap), and
    /// [`protect`](Self::protect), and when a copy-on-write copy moves the
    /// cached page's buffer. `Cell<u64>` has the same layout as `u64`.
    pub jit_page_num: Cell<u64>,
    /// Host address of the cached page's [`PAGE_SIZE`]-byte buffer, or null.
    /// Native engines access guest address `addr` at
    /// `jit_page_host + (addr & (PAGE_SIZE - 1))` when
    /// `addr >> PAGE_BITS == jit_page_num` and the access stays in the page.
    pub jit_page_host: Cell<*const u8>,
    /// [`Perm`] bits of the cached page, or 0 when the cache is empty. `W` is
    /// cleared if the page buffer was shared with a
    /// [`cow_clone`](Self::cow_clone) copy when the cache was filled, so that
    /// inline stores go through the checked path that copies the page.
    pub jit_page_perm: Cell<u8>,
}

const NO_PAGE: u64 = u64::MAX;

impl SparsePages {
    /// Create an empty address space with no pages mapped.
    pub fn new() -> Self {
        Self {
            pages: BTreeMap::new(),
            last_page: Cell::new(NO_PAGE),
            generation: 0,
            perm_generation: 0,
            jit_page_num: Cell::new(NO_PAGE),
            jit_page_host: Cell::new(core::ptr::null()),
            jit_page_perm: Cell::new(0),
        }
    }

    /// Return a copy that shares every page buffer with `self`.
    ///
    /// No page bytes are copied. The page table and permissions are copied
    /// and are independent afterwards. The first write to a shared page
    /// through either copy (a checked guest write or
    /// [`write_bytes_unchecked`](Self::write_bytes_unchecked)) copies that
    /// one page and writes to the copy, so neither copy observes the other's
    /// writes. Both copies leave this call with an empty native-engine page
    /// cache: the source's cache may record write permission for a page that
    /// is now shared, and native stores trust that cache without checking
    /// the page's owner count.
    #[must_use]
    pub fn cow_clone(&self) -> Self {
        self.invalidate_jit_page_cache();
        Self {
            pages: self.pages.clone(), // clones the map; each Page clones its Arc (shares bytes)
            last_page: Cell::new(NO_PAGE),
            generation: self.generation,
            perm_generation: self.perm_generation,
            jit_page_num: Cell::new(NO_PAGE),
            jit_page_host: Cell::new(core::ptr::null()),
            jit_page_perm: Cell::new(0),
        }
    }

    /// Whether every page overlapping `[addr, addr + len)` is mapped with
    /// [`Perm::X`]; see [`GuestMemory::is_executable`].
    #[must_use]
    pub fn is_executable(&self, addr: u64, len: u64) -> bool {
        if len == 0 {
            return true;
        }
        let Some(end) = addr.checked_add(len) else { return false };
        let (first, last) = (addr >> PAGE_BITS, (end - 1) >> PAGE_BITS);
        // The table holds only mapped pages, so a range with more pages than
        // the table cannot be fully mapped.
        if last - first >= self.pages.len() as u64 {
            return false;
        }
        (first..=last).all(|pn| self.pages.get(&pn).is_some_and(|p| p.perm.contains(Perm::X)))
    }

    /// Number of mapped pages.
    #[must_use]
    pub fn resident_pages(&self) -> usize {
        self.pages.len()
    }

    /// Number of mapped pages whose buffer is currently shared with at least
    /// one other [`SparsePages`] created by [`cow_clone`](Self::cow_clone).
    /// A page leaves this count once either side writes to it or the other
    /// side unmaps or drops it.
    #[must_use]
    pub fn shared_pages(&self) -> usize {
        self.pages
            .values()
            .filter(|p| Arc::strong_count(&p.data) > 1)
            .count()
    }

    /// Update the JIT page-walk cache to point at `pn`. Called from
    /// each successful read/write so subsequent accesses to the same
    /// page short-circuit the helper. Skipped (caller responsibility)
    /// when the page is being mutated via `map`/`unmap`/`protect`.
    ///
    /// CoW safety: the cached perm **never advertises W for a
    /// shared page**. The aarch64 inline-store fast path writes through
    /// `jit_page_host` without consulting the `Arc` refcount, so a
    /// still-shared page must fall to the store helper — whose
    /// `data_mut()` does `Arc::make_mut` (the CoW copy) and then
    /// re-refreshes this cache with the page uniquely owned, restoring
    /// the inline-store path. Inline *loads* stay enabled on shared
    /// pages (reads don't mutate).
    #[inline]
    fn refresh_jit_page_cache(&self, pn: u64) {
        if let Some(page) = self.pages.get(&pn) {
            self.jit_page_num.set(pn);
            self.jit_page_host.set(page.data.as_ptr());
            let perm = if Arc::strong_count(&page.data) > 1 {
                page.perm.0 & !Perm::W.0
            } else {
                page.perm.0
            };
            self.jit_page_perm.set(perm);
        } else {
            self.invalidate_jit_page_cache();
        }
    }

    /// Reset the JIT page-walk cache so the next access goes through
    /// the helper. Called after `map`/`unmap`/`protect` and any
    /// other mutation that could invalidate `jit_page_host`.
    #[inline]
    fn invalidate_jit_page_cache(&self) {
        self.jit_page_num.set(NO_PAGE);
        self.jit_page_host.set(core::ptr::null());
        self.jit_page_perm.set(0);
    }

    /// Number of mapped pages. Same value as
    /// [`resident_pages`](Self::resident_pages).
    pub fn page_count(&self) -> usize {
        self.pages.len()
    }

    /// Map every page that overlaps `[addr, addr + len)` with permissions
    /// `perm`.
    ///
    /// Pages that were not mapped are allocated and zero-filled. Pages that
    /// were already mapped keep their contents and get `perm`; unlike Linux
    /// `mmap(MAP_FIXED)`, they are not replaced with zero pages. `len == 0`
    /// does nothing.
    ///
    /// # Errors
    ///
    /// [`MemFault::OutOfBounds`] if `addr + len` overflows `u64`. Nothing is
    /// changed on error.
    pub fn map(&mut self, addr: u64, len: usize, perm: Perm) -> Result<(), MemFault> {
        if len == 0 {
            return Ok(());
        }
        let end = addr.checked_add(len as u64).ok_or(MemFault::OutOfBounds {
            addr,
            len: len as u64,
        })?;
        let first_page = addr >> PAGE_BITS;
        let last_page = (end - 1) >> PAGE_BITS;
        self.generation = self.generation.wrapping_add(1);
        self.perm_generation += 1;
        for pn in first_page..=last_page {
            let entry = self.pages.entry(pn).or_insert_with(|| Page::fresh(perm));
            entry.perm = perm;
            entry.generation = self.generation;
        }
        self.last_page.set(NO_PAGE);
        self.invalidate_jit_page_cache();
        Ok(())
    }

    /// Unmap every page that overlaps `[addr, addr + len)` and discard its
    /// contents in this address space. Pages in the range that are not mapped
    /// are skipped. `len == 0` does nothing.
    ///
    /// # Errors
    ///
    /// [`MemFault::OutOfBounds`] if `addr + len` overflows `u64`. Nothing is
    /// changed on error.
    pub fn unmap(&mut self, addr: u64, len: usize) -> Result<(), MemFault> {
        if len == 0 {
            return Ok(());
        }
        let end = addr.checked_add(len as u64).ok_or(MemFault::OutOfBounds {
            addr,
            len: len as u64,
        })?;
        let first_page = addr >> PAGE_BITS;
        let last_page = (end - 1) >> PAGE_BITS;
        for pn in first_page..=last_page {
            self.pages.remove(&pn);
        }
        self.generation = self.generation.wrapping_add(1);
        self.perm_generation += 1;
        self.last_page.set(NO_PAGE);
        self.invalidate_jit_page_cache();
        Ok(())
    }

    /// Set permissions `perm` on every page that overlaps
    /// `[addr, addr + len)`. Contents are not changed. `len == 0` does
    /// nothing.
    ///
    /// # Errors
    ///
    /// - [`MemFault::OutOfBounds`] if `addr + len` overflows `u64`.
    /// - [`MemFault::PermissionDenied`] with `addr` set to the start of the
    ///   first unmapped page, `want: perm`, and `have: Perm::NONE` if any page
    ///   in the range is unmapped.
    ///
    /// No page is changed on error.
    pub fn protect(&mut self, addr: u64, len: usize, perm: Perm) -> Result<(), MemFault> {
        if len == 0 {
            return Ok(());
        }
        let end = addr.checked_add(len as u64).ok_or(MemFault::OutOfBounds {
            addr,
            len: len as u64,
        })?;
        let first_page = addr >> PAGE_BITS;
        let last_page = (end - 1) >> PAGE_BITS;
        // First pass: verify all pages exist.
        for pn in first_page..=last_page {
            if !self.pages.contains_key(&pn) {
                return Err(MemFault::PermissionDenied {
                    addr: pn << PAGE_BITS,
                    want: perm,
                    have: Perm::NONE,
                });
            }
        }
        self.generation = self.generation.wrapping_add(1);
        self.perm_generation += 1;
        for pn in first_page..=last_page {
            let p = self.pages.get_mut(&pn).unwrap();
            p.perm = perm;
            p.generation = self.generation;
        }
        self.last_page.set(NO_PAGE);
        self.invalidate_jit_page_cache();
        Ok(())
    }

    /// Host-side write of `src` at `addr` that ignores page permissions.
    ///
    /// Every page the range touches must be mapped. The ELF loader uses this
    /// to fill segments, including read-only and execute-only ones. Writing a
    /// shared page copies it first, as for guest writes.
    ///
    /// # Errors
    ///
    /// [`MemFault::OutOfBounds`] with the address and length of the first
    /// chunk that falls in an unmapped page. The write proceeds page by page,
    /// so bytes in earlier pages of the range are already written when this
    /// error is returned.
    pub fn write_bytes_unchecked(&mut self, addr: u64, src: &[u8]) -> Result<(), MemFault> {
        let mut p = addr;
        let mut written = 0usize;
        while written < src.len() {
            let page_num = p >> PAGE_BITS;
            let in_page = (p & PAGE_MASK) as usize;
            let remaining_in_page = PAGE_SIZE as usize - in_page;
            let chunk = remaining_in_page.min(src.len() - written);
            let page = self.pages.get_mut(&page_num).ok_or(MemFault::OutOfBounds {
                addr: p,
                len: chunk as u64,
            })?;
            let (data, relocated) = page.data_mut();
            data[in_page..in_page + chunk].copy_from_slice(&src[written..written + chunk]);
            page.dirty = true;
            if relocated {
                self.jit_page_num.set(NO_PAGE);
            }
            p += chunk as u64;
            written += chunk;
        }
        Ok(())
    }

    /// Set every byte of `[addr, addr + len)` to zero, whatever the pages'
    /// permissions. Every page the range touches must be mapped. A shared
    /// page is copied first, as for guest writes. `len == 0` does nothing.
    ///
    /// # Errors
    ///
    /// [`MemFault::OutOfBounds`] if `addr + len` overflows, and
    /// [`MemFault::PermissionDenied`] with `have: Perm::NONE` at the start of
    /// the first unmapped page. Nothing is written on error.
    pub fn zero_range(&mut self, addr: u64, len: u64) -> Result<(), MemFault> {
        if len == 0 {
            return Ok(());
        }
        let end = addr.checked_add(len).ok_or(MemFault::OutOfBounds { addr, len })?;
        let (first, last) = (addr >> PAGE_BITS, (end - 1) >> PAGE_BITS);
        for pn in first..=last {
            if !self.pages.contains_key(&pn) {
                return Err(MemFault::PermissionDenied { addr: pn << PAGE_BITS, want: Perm::W, have: Perm::NONE });
            }
        }
        const ZEROS: [u8; PAGE_SIZE as usize] = [0; PAGE_SIZE as usize];
        let mut p = addr;
        while p < end {
            let chunk = (PAGE_SIZE - (p & PAGE_MASK)).min(end - p);
            self.write_bytes_unchecked(p, &ZEROS[..chunk as usize])?;
            p += chunk;
        }
        Ok(())
    }

    // ---- internal helpers

    /// Look up a page by guest address. Uses the last-accessed cache.
    #[inline]
    fn page(&self, addr: u64) -> Option<&Page> {
        let pn = addr >> PAGE_BITS;
        let cached = self.last_page.get();
        if cached == pn {
            // Fast path: cache hit (separate hit-or-miss branch from None).
            return self.pages.get(&pn);
        }
        let p = self.pages.get(&pn);
        if p.is_some() {
            self.last_page.set(pn);
        }
        p
    }

    /// Check one-page R or W access. Returns the page or a fault.
    #[inline]
    fn check_single_page(&self, addr: u64, len: u64, want: Perm) -> Result<&Page, MemFault> {
        let off = addr & PAGE_MASK;
        if off + len > PAGE_SIZE {
            // Cross-page access — caller must split. We return a sentinel
            // by faulting; the typed read/write methods handle the split
            // before calling us.
            return Err(MemFault::Misaligned { addr, len });
        }
        let p = self.page(addr).ok_or(MemFault::PermissionDenied {
            addr,
            want,
            have: Perm::NONE,
        })?;
        if !p.perm.contains(want) {
            return Err(MemFault::PermissionDenied { addr, want, have: p.perm });
        }
        Ok(p)
    }

    /// Read N bytes into `dst`, possibly across multiple pages.
    fn read_into(&self, addr: u64, dst: &mut [u8], want: Perm) -> Result<(), MemFault> {
        let mut p = addr;
        let mut written = 0usize;
        while written < dst.len() {
            let in_page = (p & PAGE_MASK) as usize;
            let remaining_in_page = PAGE_SIZE as usize - in_page;
            let chunk = remaining_in_page.min(dst.len() - written);
            let page = self.page(p).ok_or(MemFault::PermissionDenied {
                addr: p,
                want,
                have: Perm::NONE,
            })?;
            if !page.perm.contains(want) {
                return Err(MemFault::PermissionDenied { addr: p, want, have: page.perm });
            }
            dst[written..written + chunk].copy_from_slice(&page.data[in_page..in_page + chunk]);
            p += chunk as u64;
            written += chunk;
        }
        Ok(())
    }

    /// Write N bytes, possibly across multiple pages. Caller checks W perm.
    fn write_from(&mut self, addr: u64, src: &[u8], want: Perm) -> Result<(), MemFault> {
        // Pre-check perms across the whole range so we don't half-write.
        let mut p = addr;
        let mut left = src.len() as u64;
        while left > 0 {
            let in_page = p & PAGE_MASK;
            let remaining_in_page = PAGE_SIZE - in_page;
            let chunk = remaining_in_page.min(left);
            let page = self.pages.get(&(p >> PAGE_BITS)).ok_or(MemFault::PermissionDenied {
                addr: p,
                want,
                have: Perm::NONE,
            })?;
            if !page.perm.contains(want) {
                return Err(MemFault::PermissionDenied { addr: p, want, have: page.perm });
            }
            p += chunk;
            left -= chunk;
        }
        // Now write.
        let mut p = addr;
        let mut written = 0usize;
        while written < src.len() {
            let in_page = (p & PAGE_MASK) as usize;
            let remaining_in_page = PAGE_SIZE as usize - in_page;
            let chunk = remaining_in_page.min(src.len() - written);
            let page = self.pages.get_mut(&(p >> PAGE_BITS)).unwrap();
            let (data, relocated) = page.data_mut();
            data[in_page..in_page + chunk].copy_from_slice(&src[written..written + chunk]);
            page.dirty = true;
            if relocated {
                // CoW copied this page; the JIT page-host cache is now stale.
                self.jit_page_num.set(NO_PAGE);
            }
            p += chunk as u64;
            written += chunk;
        }
        Ok(())
    }
}

impl Default for SparsePages {
    fn default() -> Self {
        Self::new()
    }
}

// ---- GuestMemory impl

impl GuestMemory for SparsePages {
    #[inline]
    fn read_u8(&self, addr: u64) -> Result<u8, MemFault> {
        let p = self.check_single_page(addr, 1, Perm::R)?;
        let v = p.data[(addr & PAGE_MASK) as usize];
        self.refresh_jit_page_cache(addr >> PAGE_BITS);
        Ok(v)
    }

    fn read_u16(&self, addr: u64) -> Result<u16, MemFault> {
        if addr & 1 != 0 {
            return Err(MemFault::Misaligned { addr, len: 2 });
        }
        let mut buf = [0u8; 2];
        self.read_into(addr, &mut buf, Perm::R)?;
        self.refresh_jit_page_cache(addr >> PAGE_BITS);
        Ok(u16::from_le_bytes(buf))
    }

    fn read_u32(&self, addr: u64) -> Result<u32, MemFault> {
        if addr & 3 != 0 {
            return Err(MemFault::Misaligned { addr, len: 4 });
        }
        let mut buf = [0u8; 4];
        self.read_into(addr, &mut buf, Perm::R)?;
        self.refresh_jit_page_cache(addr >> PAGE_BITS);
        Ok(u32::from_le_bytes(buf))
    }

    fn read_u64(&self, addr: u64) -> Result<u64, MemFault> {
        if addr & 7 != 0 {
            return Err(MemFault::Misaligned { addr, len: 8 });
        }
        let mut buf = [0u8; 8];
        self.read_into(addr, &mut buf, Perm::R)?;
        self.refresh_jit_page_cache(addr >> PAGE_BITS);
        Ok(u64::from_le_bytes(buf))
    }

    #[inline]
    fn write_u8(&mut self, addr: u64, val: u8) -> Result<(), MemFault> {
        self.write_from(addr, &[val], Perm::W)?;
        self.refresh_jit_page_cache(addr >> PAGE_BITS);
        Ok(())
    }

    fn write_u16(&mut self, addr: u64, val: u16) -> Result<(), MemFault> {
        if addr & 1 != 0 {
            return Err(MemFault::Misaligned { addr, len: 2 });
        }
        self.write_from(addr, &val.to_le_bytes(), Perm::W)?;
        self.refresh_jit_page_cache(addr >> PAGE_BITS);
        Ok(())
    }

    fn write_u32(&mut self, addr: u64, val: u32) -> Result<(), MemFault> {
        if addr & 3 != 0 {
            return Err(MemFault::Misaligned { addr, len: 4 });
        }
        self.write_from(addr, &val.to_le_bytes(), Perm::W)?;
        self.refresh_jit_page_cache(addr >> PAGE_BITS);
        Ok(())
    }

    fn write_u64(&mut self, addr: u64, val: u64) -> Result<(), MemFault> {
        if addr & 7 != 0 {
            return Err(MemFault::Misaligned { addr, len: 8 });
        }
        self.write_from(addr, &val.to_le_bytes(), Perm::W)?;
        self.refresh_jit_page_cache(addr >> PAGE_BITS);
        Ok(())
    }

    #[inline]
    fn protect_range(&mut self, addr: u64, len: u64, perm: Perm) -> Result<(), MemFault> {
        let len = usize::try_from(len).map_err(|_| MemFault::OutOfBounds { addr, len })?;
        SparsePages::protect(self, addr, len, perm)
    }

    fn perm_generation(&self) -> u64 {
        self.perm_generation
    }

    fn is_executable(&self, addr: u64, len: u64) -> bool {
        SparsePages::is_executable(self, addr, len)
    }

    fn zero_range(&mut self, addr: u64, len: u64) -> Result<(), MemFault> {
        SparsePages::zero_range(self, addr, len)
    }

    fn fetch_u16(&self, addr: u64) -> Result<u16, MemFault> {
        if addr & 1 != 0 {
            return Err(MemFault::Misaligned { addr, len: 2 });
        }
        let mut buf = [0u8; 2];
        self.read_into(addr, &mut buf, Perm::X)?;
        Ok(u16::from_le_bytes(buf))
    }

    #[inline]
    fn fetch_u32(&self, addr: u64) -> Result<u32, MemFault> {
        if addr & 1 != 0 {
            return Err(MemFault::Misaligned { addr, len: 4 });
        }
        let mut buf = [0u8; 4];
        self.read_into(addr, &mut buf, Perm::X)?;
        Ok(u32::from_le_bytes(buf))
    }
}

impl LoaderMemory for SparsePages {
    fn map(&mut self, addr: u64, len: usize, perm: Perm) -> Result<(), MemFault> {
        Self::map(self, addr, len, perm)
    }
    fn protect(&mut self, addr: u64, len: usize, perm: Perm) -> Result<(), MemFault> {
        Self::protect(self, addr, len, perm)
    }
    fn write_bytes_unchecked(&mut self, addr: u64, src: &[u8]) -> Result<(), MemFault> {
        Self::write_bytes_unchecked(self, addr, src)
    }
}

#[cfg(test)]
mod tests {

    #[test]
    fn is_executable_follows_permission_changes() {
        let mut m = SparsePages::new();
        m.map(0x1000, 0x2000, Perm::RX).unwrap();
        let g0 = m.perm_generation();
        assert!(m.is_executable(0x1000, 0x2000));
        assert!(!m.is_executable(0x1000, 0x2001), "the third page is unmapped");
        m.protect(0x2000, 0x1000, Perm::R).unwrap();
        assert_ne!(m.perm_generation(), g0);
        assert!(!m.is_executable(0x1000, 0x2000));
        m.unmap(0x2000, 0x1000).unwrap();
        assert!(!m.is_executable(0x2000, 1));
        assert!(m.is_executable(0x1000, 0x1000));
    }

    use super::*;

    #[test]
    fn map_then_rw_single_page() {
        let mut s = SparsePages::new();
        s.map(0x10_0000, 0x1000, Perm::RW).unwrap();
        s.write_u64(0x10_0008, 0xdeadbeefcafef00d).unwrap();
        assert_eq!(s.read_u64(0x10_0008).unwrap(), 0xdeadbeefcafef00d);
    }

    #[test]
    fn unmapped_is_denied() {
        let s = SparsePages::new();
        let err = s.read_u8(0x4000).unwrap_err();
        assert!(matches!(err, MemFault::PermissionDenied { .. }));
    }

    #[test]
    fn cross_page_fetch_u32() {
        // fetch_u32 only requires 2-byte alignment (RVC), so it can
        // legitimately cross a page boundary.
        let mut s = SparsePages::new();
        s.map(0x1_0000, 0x2000, Perm::RX).unwrap();
        s.write_bytes_unchecked(0x1_0ffe, &[0xaa, 0xbb, 0xcc, 0xdd]).unwrap();
        assert_eq!(s.fetch_u32(0x1_0ffe).unwrap(), 0xddccbbaa);
    }

    #[test]
    fn cross_page_fetch_denied_when_second_unmapped() {
        let mut s = SparsePages::new();
        s.map(0x1_0000, 0x1000, Perm::RX).unwrap();
        // 0x1_0FFE + 4 bytes spills into the unmapped page 0x1_1000.
        let err = s.fetch_u32(0x1_0ffe).unwrap_err();
        assert!(matches!(err, MemFault::PermissionDenied { .. }));
    }

    #[test]
    fn write_bytes_unchecked_spans_pages() {
        let mut s = SparsePages::new();
        s.map(0x1_0000, 0x3000, Perm::RW).unwrap();
        // Write 0x1500 bytes starting at the end of page 0 to test
        // the multi-page bulk path used by the loader.
        let src: Vec<u8> = (0..0x1500u32).map(|i| i as u8).collect();
        s.write_bytes_unchecked(0x1_0800, &src).unwrap();
        // Spot-check across pages — src[i] = (i % 256).
        assert_eq!(s.read_u8(0x1_0800).unwrap(), 0);
        assert_eq!(s.read_u8(0x1_0fff).unwrap(), 0x7ffu32 as u8);
        assert_eq!(s.read_u8(0x1_1000).unwrap(), 0x800u32 as u8);
        assert_eq!(s.read_u8(0x1_1cff).unwrap(), 0x14ffu32 as u8);
    }

    #[test]
    fn protect_rejects_unmapped() {
        let mut s = SparsePages::new();
        s.map(0x1000, 0x1000, Perm::RW).unwrap();
        // protect a range that includes the unmapped 0x2000 page.
        let err = s.protect(0x1000, 0x2000, Perm::R).unwrap_err();
        assert!(matches!(err, MemFault::PermissionDenied { .. }));
    }

    #[test]
    fn protect_changes_perm() {
        let mut s = SparsePages::new();
        s.map(0x1000, 0x1000, Perm::RW).unwrap();
        s.write_u8(0x1000, 1).unwrap();
        s.protect(0x1000, 0x1000, Perm::R).unwrap();
        let err = s.write_u8(0x1000, 2).unwrap_err();
        assert!(matches!(err, MemFault::PermissionDenied { .. }));
        assert_eq!(s.read_u8(0x1000).unwrap(), 1);
    }

    #[test]
    fn unmap_removes_pages() {
        let mut s = SparsePages::new();
        s.map(0x1000, 0x1000, Perm::RW).unwrap();
        assert_eq!(s.page_count(), 1);
        s.unmap(0x1000, 0x1000).unwrap();
        assert_eq!(s.page_count(), 0);
        let err = s.read_u8(0x1000).unwrap_err();
        assert!(matches!(err, MemFault::PermissionDenied { .. }));
    }

    #[test]
    fn fetch_requires_x_perm() {
        let mut s = SparsePages::new();
        s.map(0x1000, 0x1000, Perm::RW).unwrap();
        let err = s.fetch_u32(0x1000).unwrap_err();
        assert!(matches!(err, MemFault::PermissionDenied { .. }));
        s.protect(0x1000, 0x1000, Perm::RX).unwrap();
        // Now write_bytes_unchecked to populate (bypasses perm check):
        s.write_bytes_unchecked(0x1000, &[0x13u8, 0x00, 0x00, 0x00]).unwrap();
        assert_eq!(s.fetch_u32(0x1000).unwrap(), 0x0000_0013); // ADDI x0, x0, 0 = NOP
    }

    #[test]
    fn misaligned_rejected() {
        let mut s = SparsePages::new();
        s.map(0x1000, 0x1000, Perm::RW).unwrap();
        assert!(matches!(s.read_u32(0x1001), Err(MemFault::Misaligned { .. })));
        assert!(matches!(s.read_u64(0x1004), Err(MemFault::Misaligned { .. })));
    }

    #[test]
    fn map_high_address() {
        // SparsePages supports addresses well beyond what ContigArena can.
        let mut s = SparsePages::new();
        let high = 0x0000_4000_0000_0000u64; // 64 TiB
        s.map(high, 0x1000, Perm::RW).unwrap();
        s.write_u64(high + 0x10, 42).unwrap();
        assert_eq!(s.read_u64(high + 0x10).unwrap(), 42);
    }

    #[test]
    fn cow_clone_revokes_cached_store_permission_on_the_source() {
        // A store refreshes the source's native-engine cache with W for a
        // page it owns alone. After cloning, that page is shared, so the
        // cached W must be gone: AArch64 inline stores trust it.
        let mut src = SparsePages::new();
        src.map(0x1000, 0x1000, Perm::RW).unwrap();
        src.write_u64(0x1000, 1).unwrap();
        assert_eq!(src.jit_page_num.get(), 1);
        assert_ne!(src.jit_page_perm.get() & Perm::W.0, 0);

        let clone = src.cow_clone();
        assert_eq!(src.jit_page_perm.get() & Perm::W.0, 0, "source still caches W for a shared page");
        assert!(src.jit_page_host.get().is_null());

        src.write_u64(0x1000, 2).unwrap();
        assert_eq!(clone.read_u64(0x1000).unwrap(), 1);
        assert_eq!(src.read_u64(0x1000).unwrap(), 2);
    }

    #[test]
    fn cow_clone_shares_pages_until_written() {
        let mut a = SparsePages::new();
        a.map(0x1000, 0x3000, Perm::RW).unwrap(); // 3 pages
        a.write_u64(0x1000, 0xdead).unwrap();
        a.write_u64(0x2000, 0xbeef).unwrap();
        a.write_u64(0x3000, 0xcafe).unwrap();
        assert_eq!(a.resident_pages(), 3);
        assert_eq!(a.shared_pages(), 0);

        // CoW clone shares all 3 pages (no bytes copied).
        let mut b = a.cow_clone();
        assert_eq!(b.resident_pages(), 3);
        assert_eq!(a.shared_pages(), 3);
        assert_eq!(b.shared_pages(), 3);
        assert_eq!(b.read_u64(0x1000).unwrap(), 0xdead);

        // Write one page in b -> CoW copies just that page.
        b.write_u64(0x1000, 0x1234).unwrap();
        assert_eq!(b.read_u64(0x1000).unwrap(), 0x1234);
        assert_eq!(a.read_u64(0x1000).unwrap(), 0xdead, "a's page must be unaffected");
        assert_eq!(a.shared_pages(), 2);
        assert_eq!(b.shared_pages(), 2);
    }

    #[test]
    fn many_cow_clones_share_one_image() {
        let mut base = SparsePages::new();
        base.map(0, 0x10000, Perm::RW).unwrap(); // 16 pages
        for i in 0..16u64 {
            base.write_u64(i * 0x1000, i).unwrap();
        }
        // 1000 CoW clones of the same module share the same 16 page buffers.
        let clones: Vec<_> = (0..1000).map(|_| base.cow_clone()).collect();
        assert_eq!(base.shared_pages(), 16, "all pages shared across clones");
        assert_eq!(clones[500].read_u64(0).unwrap(), 0);
        assert_eq!(clones[999].read_u64(15 * 0x1000).unwrap(), 15);
        // A write in one clone doesn't disturb the others or the base.
        let mut writer = base.cow_clone();
        writer.write_u64(0, 0xffff).unwrap();
        assert_eq!(writer.read_u64(0).unwrap(), 0xffff);
        assert_eq!(base.read_u64(0).unwrap(), 0);
        assert_eq!(clones[0].read_u64(0).unwrap(), 0);
    }

    #[test]
    fn jit_cache_never_advertises_w_for_shared_pages() {
        // the aarch64 inline-store fast path writes through
        // `jit_page_host` without a CoW check, so the cached perm must
        // drop W while the page is shared — forcing the store helper,
        // which does the `make_mut` copy.
        let mut a = SparsePages::new();
        a.map(0x1000, 0x1000, Perm::RW).unwrap();
        a.write_u64(0x1000, 1).unwrap();
        // Uniquely owned: full RW advertised after a refresh.
        let _ = a.read_u64(0x1000).unwrap();
        assert_eq!(a.jit_page_perm.get() & Perm::W.0, Perm::W.0);

        // Shared with a clone: W masked on both sides after a refresh.
        let b = a.cow_clone();
        let _ = a.read_u64(0x1000).unwrap();
        assert_eq!(a.jit_page_perm.get() & Perm::W.0, 0, "shared page must not cache W");
        assert_eq!(a.jit_page_perm.get() & Perm::R.0, Perm::R.0, "inline loads stay enabled");
        let _ = b.read_u64(0x1000).unwrap();
        assert_eq!(b.jit_page_perm.get() & Perm::W.0, 0);

        // A checked write unshares the page (make_mut); W comes back.
        a.write_u64(0x1000, 2).unwrap();
        assert_eq!(a.jit_page_perm.get() & Perm::W.0, Perm::W.0, "write unshares; W restored");
        assert_eq!(b.read_u64(0x1000).unwrap(), 1, "clone kept the original bytes");

        // Dropping the last sibling restores W on the survivor too.
        let c = a.cow_clone();
        let _ = a.read_u64(0x1000).unwrap();
        assert_eq!(a.jit_page_perm.get() & Perm::W.0, 0);
        drop(c);
        let _ = a.read_u64(0x1000).unwrap();
        assert_eq!(a.jit_page_perm.get() & Perm::W.0, Perm::W.0);
    }
}
