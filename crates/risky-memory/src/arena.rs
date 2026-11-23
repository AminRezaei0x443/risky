//! Contiguous-arena memory backend.
//!
//! Guest addresses are absolute. A single `Vec<u8>` backs a configurable
//! window `[base, base + size)`; addresses outside fault as
//! [`MemFault::OutOfBounds`]. Permissions are tracked per region in a sorted
//! vector keyed by start address.

use core::cell::Cell;
use risky_core::{GuestMemory, LoaderMemory, MemFault, Perm};

/// One contiguous region with a single permission set.
#[derive(Clone, Debug)]
struct Region {
    start: u64,
    end: u64, // exclusive
    perm: Perm,
}

/// Captured guest bytes and memory regions.
///
/// A valid snapshot describes sorted, non-overlapping regions inside
/// its backing byte allocation.
#[derive(Clone, Debug)]
pub struct ArenaSnapshot {
    pub base: u64,
    pub bytes: Vec<u8>,
    /// (start, end, perm) for each mapped region, in sorted order.
    pub regions: Vec<(u64, u64, Perm)>,
}

impl ArenaSnapshot {
    fn valid_layout(&self) -> bool {
        let Some(arena_end) = self.base.checked_add(self.bytes.len() as u64) else {
            return false;
        };
        let mut previous_start = self.base;
        let mut previous_end = self.base;
        for &(start, end, _) in &self.regions {
            if start < previous_start || end < start || end > arena_end {
                return false;
            }
            if start < end {
                if start < previous_end {
                    return false;
                }
                previous_end = end;
            }
            previous_start = start;
        }
        true
    }
}

/// Contiguous-arena guest memory.
#[derive(Debug)]
pub struct ContigArena {
    base: u64,
    bytes: Vec<u8>,
    regions: Vec<Region>,
    /// Index of the most recently matched region, or `u32::MAX` if no
    /// successful lookup is cached. Tried first on every access — most
    /// hot loops touch one or two regions, so this turns the per-access
    /// scan into a single compare on the steady state. Invalidated by
    /// `map` / `protect` / `unmap`.
    last_region: Cell<u32>,
    /// JIT inline-load/store fast path — describes the *largest contiguous*
    /// `RW` mapped region. The aarch64 JIT loads these fields per access:
    /// if `addr ∈ [jit_fast_base, jit_fast_base + jit_fast_size)` it
    /// emits an inline `LDR/STR` against `jit_data_ptr + (addr - base)`
    /// directly. Otherwise it falls back to a helper call (which
    /// re-validates and reports precise faults). `jit_fast_size == 0`
    /// disables the fast path (no RW region or no mappings yet).
    pub jit_fast_base: u64,
    pub jit_fast_size: u64,
    /// Host pointer to the start of the fast region — that is,
    /// `bytes.as_mut_ptr() + (jit_fast_base - base)`. The JIT does
    /// `LDR/STR Xt, [jit_fast_host_ptr, off]` where
    /// `off = addr - jit_fast_base` (verified to be in
    /// `[0, jit_fast_size)`). Recomputed alongside `jit_fast_base`/
    /// `jit_fast_size` whenever the region table changes.
    pub jit_fast_host_ptr: *mut u8,
    /// JIT inline-LOAD fast path — describes the *largest contiguous*
    /// R-readable mapped region (any region whose perm includes `R`,
    /// including RX `.text`+`.rodata`, RW heap/stack, etc.).
    /// Covers more of the address space than `jit_fast_base` (which
    /// is RW-only) so loads from read-only data like a SHA-256 K[]
    /// table can hit the inline path instead of dispatching the
    /// helper. Stores still use `jit_fast_base`.
    pub jit_load_base: u64,
    /// Length of the load-region cache; 0 = invalid.
    pub jit_load_size: u64,
    /// Host pointer for the start of the load-region cache.
    pub jit_load_host_ptr: *mut u8,
}

// SAFETY: `jit_data_ptr` points into `bytes` (which is owned by `self`)
// and never aliases. The lifetime of the pointer is tied to `self`, so
// sending the arena to another thread is equivalent to sending the Vec.
unsafe impl Send for ContigArena {}

/// `(start, size)` of the largest contiguous span matching some perm
/// predicate within the region list. Used as both return values from
/// [`scan_fast_regions`] — one for the RW span (STORE cache) and one
/// for the R-readable span (LOAD cache).
type FastRegion = Option<(u64, u64)>;

/// Scan the sorted region list once and return both the largest
/// contiguous RW run (for the STORE inline-probe cache) and the
/// largest contiguous R-readable run (for the LOAD inline-probe).
/// Adjacent regions matching the predicate count as one span.
fn scan_fast_regions(regions: &[Region]) -> (FastRegion, FastRegion) {
    fn scan(regions: &[Region], take: impl Fn(Perm) -> bool) -> Option<(u64, u64)> {
        let mut best: Option<(u64, u64)> = None;
        let mut cur: Option<(u64, u64)> = None;
        for r in regions {
            if take(r.perm) {
                match cur {
                    Some((start, end)) if end == r.start => cur = Some((start, r.end)),
                    _ => {
                        if let Some((s, e)) = cur
                            && best.is_none_or(|(_, span)| e - s > span)
                        {
                            best = Some((s, e - s));
                        }
                        cur = Some((r.start, r.end));
                    }
                }
            } else if let Some((s, e)) = cur.take()
                && best.is_none_or(|(_, span)| e - s > span)
            {
                best = Some((s, e - s));
            }
        }
        if let Some((s, e)) = cur
            && best.is_none_or(|(_, span)| e - s > span)
        {
            best = Some((s, e - s));
        }
        best
    }
    let rw = scan(regions, |p| p.contains(Perm::R) && p.contains(Perm::W));
    let r = scan(regions, |p| p.contains(Perm::R));
    (rw, r)
}

impl ContigArena {
    /// Create an empty arena with `size` bytes spanning `[base, base+size)`.
    /// No regions are mapped initially.
    ///
    /// # Panics
    ///
    /// Panics if the exclusive end of the arena does not fit in a guest address.
    pub fn new(base: u64, size: usize) -> Self {
        assert!(base.checked_add(size as u64).is_some(), "arena address range overflows");
        let bytes = vec![0u8; size];
        // Empty mappings disable the native access caches.
        Self {
            base,
            bytes,
            regions: Vec::new(),
            last_region: Cell::new(u32::MAX),
            jit_fast_base: 0,
            jit_fast_size: 0,
            jit_fast_host_ptr: core::ptr::null_mut(),
            jit_load_base: 0,
            jit_load_size: 0,
            jit_load_host_ptr: core::ptr::null_mut(),
        }
    }

    #[inline]
    fn invalidate_cache(&mut self) {
        self.last_region.set(u32::MAX);
        self.recompute_jit_fast_region();
    }

    /// Recompute the JIT inline-access fast region — picks the largest
    /// contiguous RW region. Called whenever the region table changes.
    /// If no RW region exists, sets size=0 (disabling the fast path).
    fn recompute_jit_fast_region(&mut self) {
        // Compute both the STORE region (largest contiguous RW span,
        // legacy `jit_fast_*`) and the LOAD region (largest contiguous
        // R-readable span — includes RW *and* R/RX regions, so e.g.
        // `.rodata` adjacent to `.data` joins into one big load span).
        // The JIT uses jit_load_* for inline LDR probes; jit_fast_*
        // remains the STR-only probe so we don't bypass the W-perm.
        let (best_rw, best_r) = scan_fast_regions(&self.regions);

        if let Some((start, span)) = best_rw {
            self.jit_fast_base = start;
            self.jit_fast_size = span;
            // SAFETY: the region table is validated by mapping and snapshot
            // constructors. The start lies within the byte allocation.
            let off = (start - self.base) as usize;
            self.jit_fast_host_ptr = unsafe { self.bytes.as_mut_ptr().add(off) };
        } else {
            self.jit_fast_base = 0;
            self.jit_fast_size = 0;
            self.jit_fast_host_ptr = core::ptr::null_mut();
        }
        if let Some((start, span)) = best_r {
            self.jit_load_base = start;
            self.jit_load_size = span;
            let off = (start - self.base) as usize;
            // SAFETY: the validated region starts inside the allocation.
            self.jit_load_host_ptr = unsafe { self.bytes.as_mut_ptr().add(off) };
        } else {
            self.jit_load_base = 0;
            self.jit_load_size = 0;
            self.jit_load_host_ptr = core::ptr::null_mut();
        }
    }

    pub fn base(&self) -> u64 {
        self.base
    }

    pub fn end(&self) -> u64 {
        self.base + self.bytes.len() as u64
    }

    pub fn size(&self) -> usize {
        self.bytes.len()
    }

    /// Map a region with the given permissions. Overlapping a previously
    /// mapped region is rejected. Returns `Err` if the range is out of
    /// arena bounds.
    pub fn map(&mut self, addr: u64, len: usize, perm: Perm) -> Result<(), MemFault> {
        let end = addr.checked_add(len as u64).ok_or(MemFault::OutOfBounds {
            addr,
            len: len as u64,
        })?;
        if addr < self.base || end > self.end() {
            return Err(MemFault::OutOfBounds { addr, len: len as u64 });
        }
        for r in &self.regions {
            let overlap = addr < r.end && r.start < end;
            if overlap {
                return Err(MemFault::PermissionDenied {
                    addr,
                    want: perm,
                    have: r.perm,
                });
            }
        }
        self.regions.push(Region { start: addr, end, perm });
        self.regions.sort_by_key(|r| r.start);
        self.invalidate_cache();
        Ok(())
    }

    /// Change permissions on a previously mapped exact range. Keeps this
    /// strict — partial overlap is rejected.
    pub fn protect(&mut self, addr: u64, len: usize, perm: Perm) -> Result<(), MemFault> {
        let end = addr.wrapping_add(len as u64);
        for r in &mut self.regions {
            if r.start == addr && r.end == end {
                r.perm = perm;
                self.invalidate_cache();
                return Ok(());
            }
        }
        Err(MemFault::OutOfBounds { addr, len: len as u64 })
    }

    /// Direct host-side write into a mapped region (e.g. for loaders that
    /// populate `.text` before the guest runs). Bypasses guest permission
    /// checks but still bounds-checks against the arena.
    pub fn write_bytes_unchecked(&mut self, addr: u64, src: &[u8]) -> Result<(), MemFault> {
        let off = self.offset_of(addr, src.len() as u64)?;
        self.bytes[off..off + src.len()].copy_from_slice(src);
        Ok(())
    }

    /// Direct host-side read from the arena. Bypasses guest permission
    /// checks.
    pub fn read_bytes_unchecked(&self, addr: u64, len: usize) -> Result<&[u8], MemFault> {
        let off = self.offset_of(addr, len as u64)?;
        Ok(&self.bytes[off..off + len])
    }

    /// Bytes mutable slice for the whole arena (host-side use only).
    pub fn as_mut_slice(&mut self) -> &mut [u8] {
        &mut self.bytes
    }

    /// Build a fresh arena from a snapshot without zeroing the allocation first.
    ///
    /// # Panics
    ///
    /// Panics if the snapshot's addresses or region table are invalid.
    pub fn from_snapshot(snap: &ArenaSnapshot) -> Self {
        assert!(snap.valid_layout(), "invalid arena snapshot layout");
        let bytes = snap.bytes.clone();
        let mut s = Self {
            base: snap.base,
            bytes,
            regions: snap.regions.iter()
                .map(|(s, e, p)| Region { start: *s, end: *e, perm: *p })
                .collect(),
            last_region: Cell::new(u32::MAX),
            jit_fast_base: 0,
            jit_fast_size: 0,
            jit_fast_host_ptr: core::ptr::null_mut(),
            jit_load_base: 0,
            jit_load_size: 0,
            jit_load_host_ptr: core::ptr::null_mut(),
        };
        s.recompute_jit_fast_region();
        s
    }

    /// Capture a snapshot of the arena state. The returned struct can be
    /// restored later with [`Self::restore_from`].
    pub fn snapshot(&self) -> ArenaSnapshot {
        ArenaSnapshot {
            base: self.base,
            bytes: self.bytes.clone(),
            regions: self.regions.iter().map(|r| (r.start, r.end, r.perm)).collect(),
        }
    }

    /// Restore arena state from a snapshot. The arena's `base` and total
    /// size must match — restoring across geometries returns `Err`.
    pub fn restore_from(&mut self, snap: &ArenaSnapshot) -> Result<(), MemFault> {
        if snap.base != self.base || snap.bytes.len() != self.bytes.len() || !snap.valid_layout() {
            return Err(MemFault::OutOfBounds {
                addr: snap.base,
                len: snap.bytes.len() as u64,
            });
        }
        self.bytes.copy_from_slice(&snap.bytes);
        // bytes filled in place; jit_fast_host_ptr recomputed below
        // via invalidate_cache → recompute_jit_fast_region.
        self.regions = snap
            .regions
            .iter()
            .map(|(s, e, p)| Region { start: *s, end: *e, perm: *p })
            .collect();
        self.invalidate_cache();
        Ok(())
    }

    // ---- internal helpers

    #[inline]
    fn offset_of(&self, addr: u64, len: u64) -> Result<usize, MemFault> {
        let end = addr.checked_add(len).ok_or(MemFault::OutOfBounds { addr, len })?;
        if addr < self.base || end > self.end() {
            return Err(MemFault::OutOfBounds { addr, len });
        }
        Ok((addr - self.base) as usize)
    }

    #[inline]
    fn region_at(&self, addr: u64) -> Option<&Region> {
        // Fast path: try the last-matched region first. Most hot loops
        // touch a single region per call stream, so this becomes a single
        // compare + bounds check.
        let cached = self.last_region.get();
        if (cached as usize) < self.regions.len() {
            let r = &self.regions[cached as usize];
            if addr >= r.start && addr < r.end {
                return Some(r);
            }
        }
        // Slow path: linear scan over the (small, sorted) region list.
        for (idx, r) in self.regions.iter().enumerate() {
            if addr >= r.start && addr < r.end {
                self.last_region.set(idx as u32);
                return Some(r);
            }
        }
        None
    }

    #[inline]
    fn check_access(&self, addr: u64, len: u64, want: Perm) -> Result<usize, MemFault> {
        let Some(end) = addr.checked_add(len) else {
            return Err(MemFault::OutOfBounds { addr, len });
        };
        let Some(r) = self.region_at(addr) else {
            return Err(MemFault::PermissionDenied {
                addr,
                want,
                have: Perm::NONE,
            });
        };
        if end > r.end || !r.perm.contains(want) {
            return Err(MemFault::PermissionDenied { addr, want, have: r.perm });
        }
        // We've already verified `addr >= base` (region_at saw it inside a
        // mapped region) and `end <= r.end <= arena_end`. Skip the redundant
        // bounds re-check in offset_of.
        Ok((addr - self.base) as usize)
    }
}

// ---- GuestMemory impl

impl GuestMemory for ContigArena {
    #[inline]
    fn read_u8(&self, addr: u64) -> Result<u8, MemFault> {
        let off = self.check_access(addr, 1, Perm::R)?;
        Ok(self.bytes[off])
    }

    #[inline]
    fn read_u16(&self, addr: u64) -> Result<u16, MemFault> {
        if addr & 1 != 0 {
            return Err(MemFault::Misaligned { addr, len: 2 });
        }
        let off = self.check_access(addr, 2, Perm::R)?;
        Ok(u16::from_le_bytes(self.bytes[off..off + 2].try_into().unwrap()))
    }

    #[inline]
    fn read_u32(&self, addr: u64) -> Result<u32, MemFault> {
        if addr & 3 != 0 {
            return Err(MemFault::Misaligned { addr, len: 4 });
        }
        let off = self.check_access(addr, 4, Perm::R)?;
        Ok(u32::from_le_bytes(self.bytes[off..off + 4].try_into().unwrap()))
    }

    #[inline]
    fn read_u64(&self, addr: u64) -> Result<u64, MemFault> {
        if addr & 7 != 0 {
            return Err(MemFault::Misaligned { addr, len: 8 });
        }
        let off = self.check_access(addr, 8, Perm::R)?;
        Ok(u64::from_le_bytes(self.bytes[off..off + 8].try_into().unwrap()))
    }

    #[inline]
    fn write_u8(&mut self, addr: u64, val: u8) -> Result<(), MemFault> {
        let off = self.check_access(addr, 1, Perm::W)?;
        self.bytes[off] = val;
        Ok(())
    }

    #[inline]
    fn write_u16(&mut self, addr: u64, val: u16) -> Result<(), MemFault> {
        if addr & 1 != 0 {
            return Err(MemFault::Misaligned { addr, len: 2 });
        }
        let off = self.check_access(addr, 2, Perm::W)?;
        self.bytes[off..off + 2].copy_from_slice(&val.to_le_bytes());
        Ok(())
    }

    #[inline]
    fn write_u32(&mut self, addr: u64, val: u32) -> Result<(), MemFault> {
        if addr & 3 != 0 {
            return Err(MemFault::Misaligned { addr, len: 4 });
        }
        let off = self.check_access(addr, 4, Perm::W)?;
        self.bytes[off..off + 4].copy_from_slice(&val.to_le_bytes());
        Ok(())
    }

    #[inline]
    fn write_u64(&mut self, addr: u64, val: u64) -> Result<(), MemFault> {
        if addr & 7 != 0 {
            return Err(MemFault::Misaligned { addr, len: 8 });
        }
        let off = self.check_access(addr, 8, Perm::W)?;
        self.bytes[off..off + 8].copy_from_slice(&val.to_le_bytes());
        Ok(())
    }

    #[inline]
    fn fetch_u16(&self, addr: u64) -> Result<u16, MemFault> {
        if addr & 1 != 0 {
            return Err(MemFault::Misaligned { addr, len: 2 });
        }
        let off = self.check_access(addr, 2, Perm::X)?;
        Ok(u16::from_le_bytes(self.bytes[off..off + 2].try_into().unwrap()))
    }

    #[inline]
    fn fetch_u32(&self, addr: u64) -> Result<u32, MemFault> {
        // RVC: IALIGN=16, so 2-byte alignment is sufficient.
        if addr & 1 != 0 {
            return Err(MemFault::Misaligned { addr, len: 4 });
        }
        let off = self.check_access(addr, 4, Perm::X)?;
        Ok(u32::from_le_bytes(self.bytes[off..off + 4].try_into().unwrap()))
    }
}

impl LoaderMemory for ContigArena {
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
    fn map_then_rw() {
        let mut a = ContigArena::new(0x1000, 0x4000);
        a.map(0x1000, 0x1000, Perm::RW).unwrap();
        a.write_u32(0x1004, 0xdeadbeef).unwrap();
        assert_eq!(a.read_u32(0x1004).unwrap(), 0xdeadbeef);
    }

    #[test]
    fn unmapped_is_denied() {
        let a = ContigArena::new(0x1000, 0x4000);
        let err = a.read_u32(0x1004).unwrap_err();
        assert!(matches!(err, MemFault::PermissionDenied { .. }));
    }

    #[test]
    fn rx_rejects_write() {
        let mut a = ContigArena::new(0x1000, 0x4000);
        a.map(0x1000, 0x1000, Perm::RX).unwrap();
        let err = a.write_u32(0x1004, 0).unwrap_err();
        assert!(matches!(err, MemFault::PermissionDenied { .. }));
    }

    #[test]
    fn fetch_u32_accepts_2_aligned() {
        // With RVC support, fetch_u32 only requires 2-byte alignment.
        let mut a = ContigArena::new(0x1000, 0x4000);
        a.map(0x1000, 0x1000, Perm::RX).unwrap();
        assert!(a.fetch_u32(0x1002).is_ok());
        // 1-aligned still errors.
        let err = a.fetch_u32(0x1001).unwrap_err();
        assert!(matches!(err, MemFault::Misaligned { .. }));
    }

    #[test]
    fn jit_fast_region_picks_largest_rw() {
        let mut a = ContigArena::new(0x1000, 0x20_0000);
        // .text RX, .data RW (small standalone), .bss RW (adjacent to heap),
        // heap RW (adjacent to .bss). The .bss + heap span must merge.
        a.map(0x1000, 0x1000, Perm::RX).unwrap();
        a.map(0x2000, 0x1000, Perm::RW).unwrap();   // .data — standalone (gap after)
        a.map(0x10000, 0x2000, Perm::RW).unwrap();  // .bss
        a.map(0x12000, 0x100000, Perm::RW).unwrap(); // heap (adjacent to .bss)
        // Expected: merged .bss+heap span wins (.data is isolated).
        assert_eq!(a.jit_fast_base, 0x10000);
        assert_eq!(a.jit_fast_size, 0x2000 + 0x100000);
    }

    #[test]
    fn jit_fast_region_disabled_when_no_rw() {
        let mut a = ContigArena::new(0x1000, 0x4000);
        a.map(0x1000, 0x1000, Perm::RX).unwrap();
        assert_eq!(a.jit_fast_size, 0);
    }

    #[test]
    fn out_of_bounds_high() {
        let mut a = ContigArena::new(0x1000, 0x1000);
        // map only the first half
        a.map(0x1000, 0x800, Perm::RW).unwrap();
        let err = a.read_u32(0x1800).unwrap_err();
        assert!(matches!(err, MemFault::PermissionDenied { .. }));
        let err = a.read_u32(0x2000).unwrap_err();
        assert!(matches!(err, MemFault::PermissionDenied { .. }));
    }
}

#[cfg(kani)]
mod verification {
    use super::*;

    #[kani::proof]
    #[kani::unwind(3)]
    fn checked_access_respects_mapping() {
        const SIZE: usize = 16;
        let base: u64 = kani::any();
        kani::assume(base <= u64::MAX - SIZE as u64);
        let start: u64 = kani::any();
        let end: u64 = kani::any();
        kani::assume(start < end && end <= SIZE as u64);
        let mapped = Perm(kani::any::<u8>() & 7);
        let wanted = Perm(kani::any::<u8>() & 7);
        let addr: u64 = kani::any();
        let width: u64 = kani::any();
        kani::assume(matches!(width, 1 | 2 | 4 | 8));

        let mut arena = ContigArena::new(base, SIZE);
        assert!(arena.map(base + start, (end - start) as usize, mapped).is_ok());
        if kani::any() {
            assert!(arena.region_at(base + start).is_some());
        }

        // Use a wider domain so the reference interval cannot wrap.
        let access_end = u128::from(addr) + u128::from(width);
        let expected = addr >= base + start
            && access_end <= u128::from(base + end)
            && mapped.0 & wanted.0 == wanted.0;
        let result = arena.check_access(addr, width, wanted);
        assert_eq!(result.is_ok(), expected);
        kani::cover!(result.is_ok());
        kani::cover!(result.is_err());
        if let Ok(offset) = result {
            assert_eq!(base + offset as u64, addr);
            assert!(offset + width as usize <= arena.size());
        }
    }
}
