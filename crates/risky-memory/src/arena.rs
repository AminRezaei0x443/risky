//! Contiguous guest memory backend.
//!
//! [`ContigArena`] backs the guest address window `[base, base + size)` with
//! one host allocation of `size` bytes, zeroed at creation. Guest addresses are
//! absolute: guest address `a` is byte `a - base` of the allocation. Mapped
//! regions, each with one [`Perm`] set, are kept in a table sorted by start
//! address.
//!
//! Guest accesses through [`GuestMemory`] succeed only inside a mapped region
//! that grants the required permission. Unmapped addresses, including
//! addresses outside the window, fault with [`MemFault::PermissionDenied`]
//! and `have: Perm::NONE`. [`MemFault::OutOfBounds`] is reported for address
//! arithmetic that overflows `u64`, and by the mapping and host-side methods
//! for ranges outside the window.

use core::cell::Cell;
use risky_core::{GuestMemory, LoaderMemory, MemFault, Perm};

/// One contiguous region with a single permission set.
#[derive(Clone, Copy, Debug)]
struct Region {
    start: u64,
    end: u64, // exclusive
    perm: Perm,
}

/// Copy of a [`ContigArena`]'s bytes and region table.
///
/// Produced by [`ContigArena::snapshot`] and consumed by
/// [`ContigArena::from_snapshot`] and [`ContigArena::restore_from`]. The
/// fields are public, so a snapshot can also be built or edited by hand. Both
/// consumers check that the layout is valid:
///
/// - every region satisfies `base <= start <= end <= base + bytes.len()`;
/// - regions are in ascending order of `start`;
/// - non-empty regions do not overlap.
///
/// Native-engine cache fields are not stored; they are recomputed on restore.
#[derive(Clone, Debug)]
pub struct ArenaSnapshot {
    /// Guest address of `bytes[0]`.
    pub base: u64,
    /// Contents of the whole window, including bytes outside mapped regions.
    pub bytes: Vec<u8>,
    /// `(start, end, perm)` for each mapped region, with `end` exclusive, in
    /// ascending order of `start`.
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

/// Guest memory backed by one contiguous host allocation.
///
/// # Guest access checks
///
/// The [`GuestMemory`] methods check, in this order:
///
/// 1. Alignment. 2-, 4-, and 8-byte data accesses must be naturally aligned.
///    `fetch_u16` and `fetch_u32` need only 2-byte alignment (RVC). Failure
///    returns [`MemFault::Misaligned`].
/// 2. Mapping and permission. The whole access must lie inside the one mapped
///    region that contains `addr`, and that region must grant `R` (reads),
///    `W` (writes), or `X` (fetches). Failure returns
///    [`MemFault::PermissionDenied`]. An access that would continue into an
///    adjacent region is denied even if both regions grant the permission.
///
/// A rejected access does not modify memory.
///
/// Mapping and permission changes do not touch the bytes. Bytes are zero when
/// the arena is created and keep any later contents, so re-used or
/// host-written bytes are visible once their range is mapped.
///
/// # Host-side methods
///
/// [`write_bytes_unchecked`](Self::write_bytes_unchecked),
/// [`read_bytes_unchecked`](Self::read_bytes_unchecked),
/// [`as_mut_slice`](Self::as_mut_slice), and the
/// [`LoaderMemory::write_bytes_unchecked`] impl check only that the range is
/// inside the window. They ignore the region table and permissions, so they
/// can read or write unmapped bytes and read-only or execute-only regions.
/// They exist for loaders and embedders and must not be called with
/// guest-chosen ranges on the guest's behalf.
///
/// # Native-engine fields
///
/// The public `jit_*` fields let native engines read access bounds at fixed
/// offsets and access the allocation without a call. The arena recomputes
/// them whenever the region table changes. Safe code can assign them, but an
/// engine that trusts modified values can access host memory outside the
/// arena, so treat them as read-only.
///
/// # Example
///
/// ```
/// use risky_memory::{ContigArena, GuestMemory, MemFault, Perm};
///
/// let mut mem = ContigArena::new(0x1_0000, 0x2000);
/// mem.map(0x1_0000, 0x1000, Perm::RW)?;
/// mem.map(0x1_1000, 0x1000, Perm::R)?;
///
/// mem.write_u32(0x1_0000, 0xdead_beef)?;
/// assert_eq!(mem.read_u32(0x1_0000)?, 0xdead_beef);
///
/// // A write to the read-only region is rejected and changes nothing.
/// assert!(matches!(
///     mem.write_u8(0x1_1000, 1),
///     Err(MemFault::PermissionDenied { want: Perm::W, have: Perm::R, .. })
/// ));
/// assert_eq!(mem.read_u8(0x1_1000)?, 0);
///
/// // Data accesses must be naturally aligned.
/// assert!(matches!(mem.read_u32(0x1_0002), Err(MemFault::Misaligned { .. })));
///
/// // Addresses outside every mapped region are denied.
/// assert!(matches!(
///     mem.read_u8(0x5_0000),
///     Err(MemFault::PermissionDenied { have: Perm::NONE, .. })
/// ));
///
/// // The loader-side write ignores permissions.
/// mem.write_bytes_unchecked(0x1_1000, &[7])?;
/// assert_eq!(mem.read_u8(0x1_1000)?, 7);
/// # Ok::<(), MemFault>(())
/// ```
#[derive(Debug)]
pub struct ContigArena {
    base: u64,
    bytes: Vec<u8>,
    regions: Vec<Region>,
    /// Changes with every region-table change; see
    /// [`GuestMemory::perm_generation`].
    perm_generation: u64,
    /// Index of the most recently matched region, or `u32::MAX` if no
    /// successful lookup is cached. Tried first on every access — most
    /// hot loops touch one or two regions, so this turns the per-access
    /// scan into a single compare on the steady state. Invalidated by
    /// `map`, `protect`, and snapshot restore.
    last_region: Cell<u32>,
    /// Start address of the longest run of adjacent mapped regions that all
    /// grant both `R` and `W` (the first such run on ties), or 0 if there is
    /// none. Native engines perform stores whose whole access lies in
    /// `[jit_fast_base, jit_fast_base + jit_fast_size)` inline and send other
    /// stores to a checked helper. See "Native-engine fields" above.
    pub jit_fast_base: u64,
    /// Length in bytes of the span starting at
    /// [`jit_fast_base`](Self::jit_fast_base). 0 disables the inline path.
    pub jit_fast_size: u64,
    /// Host address of guest byte [`jit_fast_base`](Self::jit_fast_base)
    /// inside the arena allocation, or null when
    /// [`jit_fast_size`](Self::jit_fast_size) is 0.
    pub jit_fast_host_ptr: *mut u8,
    /// Start address of the longest run of adjacent mapped regions that all
    /// grant `R` (the first such run on ties), or 0 if there is none. Native
    /// engines perform loads inside this span inline. The span can include
    /// read-only and read-execute regions, so it is never used for stores.
    pub jit_load_base: u64,
    /// Length in bytes of the span starting at
    /// [`jit_load_base`](Self::jit_load_base). 0 disables the inline path.
    pub jit_load_size: u64,
    /// Host address of guest byte [`jit_load_base`](Self::jit_load_base)
    /// inside the arena allocation, or null when
    /// [`jit_load_size`](Self::jit_load_size) is 0.
    pub jit_load_host_ptr: *mut u8,
}

/// Most regions a [`ContigArena`] holds after
/// [`protect_range`](ContigArena::protect_range): Linux's default
/// `vm.max_map_count` is close to this.
pub const MAX_REGIONS: usize = 65_536;

// SAFETY: `jit_fast_host_ptr` and `jit_load_host_ptr` are null or point into
// the heap buffer of `bytes`, which `self` owns and never resizes. Moving the
// arena does not move that buffer, so sending the arena to another thread is
// equivalent to sending the Vec.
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
    /// Create an arena for the window `[base, base + size)`.
    ///
    /// Allocates `size` zeroed bytes immediately. No regions are mapped, so
    /// every guest access faults until [`map`](Self::map) is called.
    ///
    /// # Panics
    ///
    /// Panics if `base + size` overflows `u64`.
    pub fn new(base: u64, size: usize) -> Self {
        assert!(base.checked_add(size as u64).is_some(), "arena address range overflows");
        let bytes = vec![0u8; size];
        // Empty mappings disable the native access caches.
        Self {
            base,
            bytes,
            regions: Vec::new(),
            perm_generation: 0,
            last_region: Cell::new(u32::MAX),
            jit_fast_base: 0,
            jit_fast_size: 0,
            jit_fast_host_ptr: core::ptr::null_mut(),
            jit_load_base: 0,
            jit_load_size: 0,
            jit_load_host_ptr: core::ptr::null_mut(),
        }
    }

    /// Called after every change to the region table.
    #[inline]
    fn invalidate_cache(&mut self) {
        self.last_region.set(u32::MAX);
        self.recompute_jit_fast_region();
        self.perm_generation = self.perm_generation.wrapping_add(1);
    }

    /// Whether every instruction fetch inside `[addr, addr + len)`
    /// succeeds; see [`GuestMemory::is_executable`]. A fetch is served only
    /// from a single region, so the range must lie inside one region with
    /// [`Perm::X`]: an instruction crossing into an adjacent region faults
    /// even if both are executable.
    #[must_use]
    pub fn is_executable(&self, addr: u64, len: u64) -> bool {
        let Some(end) = addr.checked_add(len) else { return false };
        self.regions.iter().any(|r| r.start <= addr && end <= r.end && r.perm.contains(Perm::X))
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

    /// Lowest guest address in the window.
    pub fn base(&self) -> u64 {
        self.base
    }

    /// Exclusive end of the window: `base() + size()`.
    pub fn end(&self) -> u64 {
        self.base + self.bytes.len() as u64
    }

    /// Size of the window and of the host allocation, in bytes.
    pub fn size(&self) -> usize {
        self.bytes.len()
    }

    /// Add the region `[addr, addr + len)` with permissions `perm`.
    ///
    /// There is no alignment requirement. The bytes in the range are not
    /// changed. A zero-length range is recorded but grants no access.
    ///
    /// # Errors
    ///
    /// - [`MemFault::OutOfBounds`] if `addr + len` overflows or the range is
    ///   not inside the window.
    /// - [`MemFault::PermissionDenied`] with `want: perm` and `have` set to
    ///   the existing region's permissions if the range overlaps a mapped
    ///   region. Existing regions cannot be extended or replaced.
    ///
    /// The region table is unchanged on error.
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

    /// Replace the permissions of the region that starts at `addr` and is
    /// exactly `len` bytes long. Bytes are not changed.
    ///
    /// # Errors
    ///
    /// [`MemFault::OutOfBounds`] if no region has exactly these bounds.
    /// Regions are never split or merged, so a sub-range or a range spanning
    /// several regions is rejected.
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

    /// Give every byte of `[addr, addr + len)` the permissions `perm`,
    /// splitting regions at the range's ends as needed, as `mprotect` does.
    /// Contents are not changed. `len == 0` does nothing.
    ///
    /// Afterwards adjacent regions with equal permissions are merged into
    /// one, so the region table stays small across repeated calls. A later
    /// [`protect`](Self::protect), which needs exact region bounds, must use
    /// the merged bounds.
    ///
    /// # Errors
    ///
    /// - [`MemFault::OutOfBounds`] if `addr + len` overflows, or if the
    ///   change would need more than [`MAX_REGIONS`] regions.
    /// - [`MemFault::PermissionDenied`] with `addr` set to the first unmapped
    ///   byte, `want: perm`, and `have: Perm::NONE` if any byte of the range
    ///   is unmapped.
    ///
    /// The region table is unchanged on error.
    pub fn protect_range(&mut self, addr: u64, len: u64, perm: Perm) -> Result<(), MemFault> {
        if len == 0 {
            return Ok(());
        }
        let end = addr.checked_add(len).ok_or(MemFault::OutOfBounds { addr, len })?;
        self.check_covered(addr, end, perm)?;
        let mut out: Vec<Region> = Vec::with_capacity(self.regions.len() + 2);
        let mut push = |r: Region| {
            if r.start == r.end {
                return; // an empty region grants nothing
            }
            match out.last_mut() {
                Some(last) if last.end == r.start && last.perm == r.perm => last.end = r.end,
                _ => out.push(r),
            }
        };
        for r in &self.regions {
            if r.end <= addr || r.start >= end || r.perm == perm {
                push(*r);
                continue;
            }
            if r.start < addr {
                push(Region { start: r.start, end: addr, perm: r.perm });
            }
            push(Region { start: r.start.max(addr), end: r.end.min(end), perm });
            if r.end > end {
                push(Region { start: end, end: r.end, perm: r.perm });
            }
        }
        if out.len() > MAX_REGIONS {
            return Err(MemFault::OutOfBounds { addr, len });
        }
        self.regions = out;
        self.invalidate_cache();
        Ok(())
    }

    /// Set every byte of `[addr, addr + len)` to zero, whatever its
    /// permissions. `len == 0` does nothing.
    ///
    /// # Errors
    ///
    /// [`MemFault::OutOfBounds`] if `addr + len` overflows, and
    /// [`MemFault::PermissionDenied`] with `have: Perm::NONE` at the first
    /// unmapped byte if any byte of the range is unmapped. Nothing is written
    /// on error.
    pub fn zero_range(&mut self, addr: u64, len: u64) -> Result<(), MemFault> {
        if len == 0 {
            return Ok(());
        }
        let end = addr.checked_add(len).ok_or(MemFault::OutOfBounds { addr, len })?;
        self.check_covered(addr, end, Perm::W)?;
        let off = self.offset_of(addr, len)?;
        self.bytes[off..off + len as usize].fill(0);
        Ok(())
    }

    /// `Ok` if mapped regions cover every byte of `[addr, end)`; otherwise
    /// `PermissionDenied` at the first uncovered byte, reporting `want`.
    fn check_covered(&self, addr: u64, end: u64, want: Perm) -> Result<(), MemFault> {
        let mut cur = addr;
        for r in &self.regions {
            if r.end <= cur || r.start == r.end {
                continue;
            }
            if r.start > cur {
                break;
            }
            cur = r.end;
            if cur >= end {
                return Ok(());
            }
        }
        Err(MemFault::PermissionDenied { addr: cur, want, have: Perm::NONE })
    }

    /// Host-side write of `src` at `addr` that ignores the region table and
    /// permissions.
    ///
    /// The range only has to lie inside the window, so this can write
    /// unmapped bytes and read-only or execute-only regions. Loaders use it to
    /// fill segments before the guest runs.
    ///
    /// # Errors
    ///
    /// [`MemFault::OutOfBounds`] if `addr + src.len()` overflows or the range
    /// is not inside the window. Nothing is written on error.
    pub fn write_bytes_unchecked(&mut self, addr: u64, src: &[u8]) -> Result<(), MemFault> {
        let off = self.offset_of(addr, src.len() as u64)?;
        self.bytes[off..off + src.len()].copy_from_slice(src);
        Ok(())
    }

    /// Host-side read of `len` bytes at `addr` that ignores the region table
    /// and permissions.
    ///
    /// # Errors
    ///
    /// [`MemFault::OutOfBounds`] if `addr + len` overflows or the range is
    /// not inside the window.
    pub fn read_bytes_unchecked(&self, addr: u64, len: usize) -> Result<&[u8], MemFault> {
        let off = self.offset_of(addr, len as u64)?;
        Ok(&self.bytes[off..off + len])
    }

    /// The whole window as a mutable byte slice; index 0 is guest address
    /// [`base`](Self::base).
    ///
    /// Ignores the region table and permissions. The slice length is fixed,
    /// so writing through it does not invalidate the native-engine pointers.
    pub fn as_mut_slice(&mut self) -> &mut [u8] {
        &mut self.bytes
    }

    /// Build a new arena with a copy of `snap`'s window, bytes, and regions.
    ///
    /// # Panics
    ///
    /// Panics if `snap` does not have a valid layout (see [`ArenaSnapshot`]).
    pub fn from_snapshot(snap: &ArenaSnapshot) -> Self {
        assert!(snap.valid_layout(), "invalid arena snapshot layout");
        let bytes = snap.bytes.clone();
        let mut s = Self {
            base: snap.base,
            bytes,
            regions: snap.regions.iter()
                .map(|(s, e, p)| Region { start: *s, end: *e, perm: *p })
                .collect(),
            perm_generation: 0,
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

    /// Copy the region table and all [`size`](Self::size) bytes of the
    /// window, mapped or not.
    ///
    /// Restore with [`restore_from`](Self::restore_from) or
    /// [`from_snapshot`](Self::from_snapshot).
    pub fn snapshot(&self) -> ArenaSnapshot {
        ArenaSnapshot {
            base: self.base,
            bytes: self.bytes.clone(),
            regions: self.regions.iter().map(|r| (r.start, r.end, r.perm)).collect(),
        }
    }

    /// Overwrite this arena's bytes and region table with those in `snap`.
    ///
    /// # Errors
    ///
    /// [`MemFault::OutOfBounds`] with `addr: snap.base` and
    /// `len: snap.bytes.len()` if `snap` has a different base or size or an
    /// invalid layout (see [`ArenaSnapshot`]). The arena is unchanged on
    /// error.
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
    fn protect_range(&mut self, addr: u64, len: u64, perm: Perm) -> Result<(), MemFault> {
        ContigArena::protect_range(self, addr, len, perm)
    }

    fn perm_generation(&self) -> u64 {
        self.perm_generation
    }

    fn is_executable(&self, addr: u64, len: u64) -> bool {
        ContigArena::is_executable(self, addr, len)
    }

    fn zero_range(&mut self, addr: u64, len: u64) -> Result<(), MemFault> {
        ContigArena::zero_range(self, addr, len)
    }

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

    /// `protect_range` against a per-byte model: after random maps and
    /// permission changes, every byte's permission matches, the table stays
    /// sorted, disjoint, and non-empty, and is coalesced after each
    /// `protect_range`, and the native load and
    /// store spans are runs of readable and read-write bytes.
    #[test]
    fn protect_range_matches_a_byte_model() {
        const N: usize = 64;
        let mut seed: u64 = 0x9e37_79b9_7f4a_7c15;
        let mut rnd = move |m: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % m
        };
        let rounds = if cfg!(miri) { 20 } else { 2_000 };
        for _ in 0..rounds {
            let mut a = ContigArena::new(0, N);
            let mut model: [Option<Perm>; N] = [None; N];
            for _ in 0..12 {
                let start = rnd(N as u64);
                let len = rnd(N as u64 - start) + 1;
                let perm = Perm(rnd(8) as u8);
                let (lo, hi) = (start as usize, (start + len) as usize);
                let mut coalesced = false;
                if rnd(3) == 0 {
                    let ok = a.map(start, len as usize, perm).is_ok();
                    assert_eq!(ok, model[lo..hi].iter().all(Option::is_none));
                    if ok {
                        model[lo..hi].iter_mut().for_each(|m| *m = Some(perm));
                    }
                } else {
                    let r = a.protect_range(start, len, perm);
                    if let Some(i) = model[lo..hi].iter().position(Option::is_none) {
                        assert_eq!(r, Err(MemFault::PermissionDenied { addr: (lo + i) as u64, want: perm, have: Perm::NONE }));
                    } else {
                        r.unwrap();
                        coalesced = true;
                        model[lo..hi].iter_mut().for_each(|m| *m = Some(perm));
                    }
                }
                for (i, m) in model.iter().enumerate() {
                    let have = a.region_at(i as u64).map(|r| r.perm);
                    assert_eq!(have, *m, "byte {i}");
                }
                for w in a.regions.windows(2) {
                    assert!(w[0].end <= w[1].start, "sorted and disjoint");
                    // `map` does not merge; `protect_range` merges the whole table.
                    let mergeable = w[0].end == w[1].start && w[0].perm == w[1].perm;
                    assert!(!(coalesced && mergeable), "coalesced: {:?}", a.regions);
                }
                assert!(a.regions.iter().all(|r| r.start < r.end));
                let span_ok = |base: u64, size: u64, want: Perm| {
                    (base..base + size).all(|i| model[i as usize].is_some_and(|p| p.contains(want)))
                };
                assert!(span_ok(a.jit_fast_base, a.jit_fast_size, Perm::RW));
                assert!(span_ok(a.jit_load_base, a.jit_load_size, Perm::R));
            }
        }
    }

    #[test]
    fn is_executable_follows_permission_changes() {
        let mut a = ContigArena::new(0x1000, 0x4000);
        a.map(0x1000, 0x2000, Perm::RX).unwrap();
        a.map(0x3000, 0x1000, Perm::RW).unwrap();
        let g0 = GuestMemory::perm_generation(&a);
        assert!(a.is_executable(0x1000, 0x2000));
        assert!(!a.is_executable(0x1000, 0x2001), "the third page is not executable");
        assert!(!a.is_executable(0x4000, 1), "unmapped");
        a.protect_range(0x2000, 0x1000, Perm::R).unwrap();
        assert_ne!(GuestMemory::perm_generation(&a), g0);
        assert!(a.is_executable(0x1000, 0x1000));
        assert!(!a.is_executable(0x1000, 0x2000));
        a.protect_range(0x2000, 0x1000, Perm::RX).unwrap();
        assert!(a.is_executable(0x1000, 0x2000), "regranted");
        // Executable on both sides, but split into two regions: a fetch
        // across the boundary faults, so the range is not executable.
        a.protect_range(0x2000, 0x1000, Perm::X).unwrap();
        assert!(a.fetch_u32(0x1ffe).is_err(), "a fetch is served from one region");
        assert!(!a.is_executable(0x1000, 0x2000));
        assert!(a.is_executable(0x1000, 0x1000) && a.is_executable(0x2000, 0x1000));
    }

    #[test]
    fn protect_range_splits_and_rejoins() {
        let mut a = ContigArena::new(0x1000, 0x4000);
        a.map(0x1000, 0x4000, Perm::RW).unwrap();
        a.write_u8(0x2000, 7).unwrap();
        a.protect_range(0x2000, 0x1000, Perm::R).unwrap();
        assert_eq!(a.regions.len(), 3);
        assert!(a.write_u8(0x2000, 1).is_err());
        assert_eq!(a.read_u8(0x2000), Ok(7));
        // The native store span avoids the read-only page.
        assert_eq!((a.jit_fast_base, a.jit_fast_size), (0x3000, 0x2000));
        a.protect_range(0x2000, 0x1000, Perm::RW).unwrap();
        assert_eq!(a.regions.len(), 1);
        assert_eq!((a.jit_fast_base, a.jit_fast_size), (0x1000, 0x4000));
        // Unmapped bytes are rejected and change nothing.
        let mut b = ContigArena::new(0, 0x3000);
        b.map(0, 0x1000, Perm::RW).unwrap();
        b.map(0x2000, 0x1000, Perm::RW).unwrap();
        assert_eq!(
            b.protect_range(0, 0x3000, Perm::R),
            Err(MemFault::PermissionDenied { addr: 0x1000, want: Perm::R, have: Perm::NONE })
        );
        assert_eq!(b.read_u8(0), Ok(0));
        assert!(b.write_u8(0, 1).is_ok());
    }

    #[test]
    fn zero_range_ignores_permissions_but_needs_mappings() {
        let mut a = ContigArena::new(0, 0x3000);
        a.map(0, 0x2000, Perm::RW).unwrap();
        a.write_u64(0x1ff8, u64::MAX).unwrap();
        a.protect_range(0x1000, 0x1000, Perm::NONE).unwrap();
        a.zero_range(0x1000, 0x1000).unwrap();
        a.protect_range(0x1000, 0x1000, Perm::R).unwrap();
        assert_eq!(a.read_u64(0x1ff8), Ok(0));
        assert!(matches!(a.zero_range(0x1000, 0x2000), Err(MemFault::PermissionDenied { addr: 0x2000, .. })));
    }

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
