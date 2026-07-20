//! Sparse-pages memory backend.
//!
//! 4 KiB pages indexed by page number in a `BTreeMap`. Pages are
//! allocated lazily on `map`; access to an unmapped page faults as
//! `PermissionDenied { have: Perm::NONE }`.
//!
//! Trade-offs vs [`crate::ContigArena`]:
//!
//! * `+` Supports `mmap` at arbitrary high guest addresses (no arena ceiling).
//! * `+` Cheap snapshot/reset basis (dirty bit per page; future M4 will
//!   use copy-on-write between instances).
//! * `−` Per-access lookup is `O(log N)` over the BTreeMap rather than
//!   the cache-hit `O(1)` of `ContigArena`'s region cache.
//! * `−` Cross-page accesses are split into two lookups.
//!
//! M3 ships SparsePages with full `GuestMemory` conformance and admin
//! methods (`map`/`protect`/`unmap`) matching `ContigArena`. Runtime
//! integration is M4 work (Runtime becoming generic over the backend).

use core::cell::Cell;
use risky_core::{GuestMemory, LoaderMemory, MemFault, Perm};
use std::collections::BTreeMap;
use std::sync::Arc;

pub const PAGE_BITS: u32 = 12;
pub const PAGE_SIZE: u64 = 1 << PAGE_BITS;
const PAGE_MASK: u64 = PAGE_SIZE - 1;

#[derive(Clone, Debug)]
struct Page {
    perm: Perm,
    dirty: bool,
    /// Per-page generation bumped on permission changes so the future
    /// JIT can invalidate cached code mappings.
    generation: u32,
    /// M17: `Arc` so cloning a `SparsePages` (e.g. instantiating another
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

#[derive(Debug)]
pub struct SparsePages {
    /// page_number -> Page. Page number = guest_addr >> PAGE_BITS.
    pages: BTreeMap<u64, Page>,
    /// Last-looked-up page number (with cell so &self lookups can update).
    last_page: Cell<u64>,
    /// Sentinel for "no cached page" — chosen so it never matches a real
    /// page number (since guest addresses are 64-bit but page numbers
    /// are addr >> 12, valid range is 0..2^52).
    /// Using u64::MAX as sentinel.
    /// Global mutation counter bumped on every map/protect/unmap.
    generation: u32,

    // ---- M10.6b JIT inline page-walk cache.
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
    /// Page number currently cached, or `NO_PAGE` (== u64::MAX) if
    /// the cache is empty. JIT reads this with one `ldr`.
    ///
    /// Wrapped in `Cell` because the GuestMemory `read_*` methods
    /// take `&self` — successful reads still update the cache so
    /// repeated reads to the same page short-circuit. `Cell` is
    /// `repr(transparent)`, so the JIT's raw-pointer offset reads
    /// see the same byte pattern as a plain `u64`.
    pub jit_page_num: Cell<u64>,
    /// Host pointer to the cached page's data (`Box<[u8; 4096]>`
    /// contents). Stable for the lifetime of the page (Box doesn't
    /// move). JIT does `LDR/STR Xt, [jit_page_host, offset]` where
    /// `offset = addr & 0xFFF`.
    pub jit_page_host: Cell<*const u8>,
    /// Perm bits of the cached page. R = 0b001 (`Perm::R`), W =
    /// 0b010 (`Perm::W`), X = 0b100. JIT checks the appropriate
    /// bit (R for loads, W for stores) via `tbz` and falls to the
    /// helper on mismatch.
    pub jit_page_perm: Cell<u8>,
}

const NO_PAGE: u64 = u64::MAX;

impl SparsePages {
    pub fn new() -> Self {
        Self {
            pages: BTreeMap::new(),
            last_page: Cell::new(NO_PAGE),
            generation: 0,
            jit_page_num: Cell::new(NO_PAGE),
            jit_page_host: Cell::new(core::ptr::null()),
            jit_page_perm: Cell::new(0),
        }
    }

    /// M17: copy-on-write clone. Shares every page's byte buffer with `self`
    /// via `Arc` (cheap — no page bytes copied), so instantiating many
    /// instances of one module costs ~one image, not N. The first write to a
    /// shared page copies just that page. The fresh instance starts with an
    /// empty JIT page-host cache (the shared pages may relocate under CoW).
    #[must_use]
    pub fn cow_clone(&self) -> Self {
        Self {
            pages: self.pages.clone(), // clones the map; each Page clones its Arc (shares bytes)
            last_page: Cell::new(NO_PAGE),
            generation: self.generation,
            jit_page_num: Cell::new(NO_PAGE),
            jit_page_host: Cell::new(core::ptr::null()),
            jit_page_perm: Cell::new(0),
        }
    }

    /// Number of resident (mapped) pages.
    #[must_use]
    pub fn resident_pages(&self) -> usize {
        self.pages.len()
    }

    /// M17 diagnostics: how many resident pages are still shared copy-on-write
    /// with another `SparsePages` (i.e. their byte buffer has >1 owner). After
    /// a CoW write to a page it drops out of this count.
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
    /// M17.4 CoW safety: the cached perm **never advertises W for a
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

    pub fn page_count(&self) -> usize {
        self.pages.len()
    }

    /// Map `len` bytes starting at `addr`. `addr` and `len` are
    /// page-aligned (rounded down / up respectively). Newly-mapped pages
    /// are zero-filled. Existing pages in the range have their perm
    /// overwritten (this mirrors Linux `mmap` with `MAP_FIXED`).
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
        for pn in first_page..=last_page {
            let entry = self.pages.entry(pn).or_insert_with(|| Page::fresh(perm));
            entry.perm = perm;
            entry.generation = self.generation;
        }
        self.last_page.set(NO_PAGE);
        self.invalidate_jit_page_cache();
        Ok(())
    }

    /// Remove all pages overlapping `[addr, addr+len)`.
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
        self.last_page.set(NO_PAGE);
        self.invalidate_jit_page_cache();
        Ok(())
    }

    /// Change permissions on already-mapped pages in `[addr, addr+len)`.
    /// Returns `Err(PermissionDenied)` if any page in the range is unmapped.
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
        for pn in first_page..=last_page {
            let p = self.pages.get_mut(&pn).unwrap();
            p.perm = perm;
            p.generation = self.generation;
        }
        self.last_page.set(NO_PAGE);
        self.invalidate_jit_page_cache();
        Ok(())
    }

    /// Bulk write that bypasses guest permission checks. Used by the ELF
    /// loader to populate `.text` after mapping pages as RX. The address
    /// range must already be mapped; missing pages fault.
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
        // M17.4: the aarch64 inline-store fast path writes through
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
