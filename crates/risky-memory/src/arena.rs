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

use crate::regions::{AccessError, MapError, ProtectError, Region, RegionTable};
use core::cell::Cell;
use risky_core::{GuestMemory, LoaderMemory, MemFault, Perm};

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
    fn region_vec(&self) -> Vec<Region> {
        self.regions.iter().map(|&(start, end, perm)| Region { start, end, perm: perm.0 }).collect()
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
/// # Verification
///
/// The region table and every check made against it are verified in Lean
/// (module `regions`, translated by Aeneas): the table stays well formed, an access
/// succeeds exactly when one mapped region contains it with the required
/// permission, `protect_range` gives exactly the bytes of its range the new
/// permission, every change to the table changes
/// [`perm_generation`](GuestMemory::perm_generation), and every byte of the
/// native-engine spans is mapped with the permission its span promises.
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
    bytes: Vec<u8>,
    /// The window, its mapped regions, and the permission generation.
    table: RegionTable,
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
pub const MAX_REGIONS: usize = crate::regions::MAX_REGIONS;

// SAFETY: `jit_fast_host_ptr` and `jit_load_host_ptr` are null or point into
// the heap buffer of `bytes`, which `self` owns and never resizes. Moving the
// arena does not move that buffer, so sending the arena to another thread is
// equivalent to sending the Vec.
unsafe impl Send for ContigArena {}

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
        let table = RegionTable::new(base, size).expect("arena address range overflows");
        let bytes = vec![0u8; size];
        // Empty mappings disable the native access caches.
        Self {
            bytes,
            table,
            last_region: Cell::new(u32::MAX),
            jit_fast_base: 0,
            jit_fast_size: 0,
            jit_fast_host_ptr: core::ptr::null_mut(),
            jit_load_base: 0,
            jit_load_size: 0,
            jit_load_host_ptr: core::ptr::null_mut(),
        }
    }

    /// Called after every change to the region table (which also changes
    /// its generation).
    #[inline]
    fn invalidate_cache(&mut self) {
        self.last_region.set(u32::MAX);
        self.recompute_jit_fast_region();
    }

    /// Whether every instruction fetch inside `[addr, addr + len)`
    /// succeeds; see [`GuestMemory::is_executable`]. A fetch is served only
    /// from a single region, so the range must lie inside one region with
    /// [`Perm::X`]: an instruction crossing into an adjacent region faults
    /// even if both are executable.
    #[must_use]
    pub fn is_executable(&self, addr: u64, len: u64) -> bool {
        self.table.is_executable(addr, len)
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
        let (best_rw, best_r) = self.table.windows();
        let base = self.table.base();

        if let Some((start, span)) = best_rw {
            self.jit_fast_base = start;
            self.jit_fast_size = span;
            // SAFETY: `windows` proves `base <= start` and
            // `start + span <= limit`, and `limit - base` is the length of
            // `bytes`, so the offset is at most the allocation's length.
            let off = (start - base) as usize;
            self.jit_fast_host_ptr = unsafe { self.bytes.as_mut_ptr().add(off) };
        } else {
            self.jit_fast_base = 0;
            self.jit_fast_size = 0;
            self.jit_fast_host_ptr = core::ptr::null_mut();
        }
        if let Some((start, span)) = best_r {
            self.jit_load_base = start;
            self.jit_load_size = span;
            let off = (start - base) as usize;
            // SAFETY: as above.
            self.jit_load_host_ptr = unsafe { self.bytes.as_mut_ptr().add(off) };
        } else {
            self.jit_load_base = 0;
            self.jit_load_size = 0;
            self.jit_load_host_ptr = core::ptr::null_mut();
        }
    }

    /// Lowest guest address in the window.
    pub fn base(&self) -> u64 {
        self.table.base()
    }

    /// Exclusive end of the window: `base() + size()`.
    pub fn end(&self) -> u64 {
        self.table.limit()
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
        match self.table.map(addr, len as u64, perm.0) {
            Ok(()) => {
                self.invalidate_cache();
                Ok(())
            }
            Err(MapError::OutOfBounds) => Err(MemFault::OutOfBounds { addr, len: len as u64 }),
            Err(MapError::Overlap { have }) => Err(MemFault::PermissionDenied {
                addr,
                want: perm,
                have: Perm(have),
            }),
        }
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
        if self.table.protect(addr, len as u64, perm.0) {
            self.invalidate_cache();
            Ok(())
        } else {
            Err(MemFault::OutOfBounds { addr, len: len as u64 })
        }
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
        match self.table.protect_range(addr, len, perm.0) {
            Ok(()) => {
                self.invalidate_cache();
                Ok(())
            }
            Err(ProtectError::Overflow | ProtectError::TooMany) => Err(MemFault::OutOfBounds { addr, len }),
            Err(ProtectError::Unmapped { at }) => Err(MemFault::PermissionDenied {
                addr: at,
                want: perm,
                have: Perm::NONE,
            }),
        }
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
        match self.table.covered_offset(addr, len) {
            Ok(off) => {
                self.bytes[off..off + len as usize].fill(0);
                Ok(())
            }
            Err(ProtectError::Overflow | ProtectError::TooMany) => Err(MemFault::OutOfBounds { addr, len }),
            Err(ProtectError::Unmapped { at }) => Err(MemFault::PermissionDenied {
                addr: at,
                want: Perm::W,
                have: Perm::NONE,
            }),
        }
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
        let table = RegionTable::from_layout(snap.base, snap.bytes.len(), snap.region_vec(), 0)
            .expect("invalid arena snapshot layout");
        let mut s = Self {
            bytes: snap.bytes.clone(),
            table,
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
            base: self.table.base(),
            bytes: self.bytes.clone(),
            regions: self.table.regions().iter().map(|r| (r.start, r.end, Perm(r.perm))).collect(),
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
        let rejected = MemFault::OutOfBounds {
            addr: snap.base,
            len: snap.bytes.len() as u64,
        };
        if snap.base != self.table.base() || snap.bytes.len() != self.bytes.len() {
            return Err(rejected);
        }
        if !self.table.replace(snap.region_vec()) {
            return Err(rejected);
        }
        self.bytes.copy_from_slice(&snap.bytes);
        self.invalidate_cache();
        Ok(())
    }

    // ---- internal helpers

    #[inline]
    fn offset_of(&self, addr: u64, len: u64) -> Result<usize, MemFault> {
        self.table.window_offset(addr, len).ok_or(MemFault::OutOfBounds { addr, len })
    }

    #[inline]
    fn check_access(&self, addr: u64, len: u64, want: Perm) -> Result<usize, MemFault> {
        // The last matched region is tried first: most hot loops touch one
        // or two regions, so this is usually a single compare.
        match self.table.check_access(addr, len, want.0, self.last_region.get() as usize) {
            Ok((off, idx)) => {
                if idx as u32 != self.last_region.get() {
                    self.last_region.set(idx as u32);
                }
                Ok(off)
            }
            Err(AccessError::Overflow) => Err(MemFault::OutOfBounds { addr, len }),
            Err(AccessError::Denied { have }) => Err(MemFault::PermissionDenied {
                addr,
                want,
                have: Perm(have),
            }),
        }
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
        self.table.generation()
    }

    fn is_executable(&self, addr: u64, len: u64) -> bool {
        ContigArena::is_executable(self, addr, len)
    }

    fn zero_range(&mut self, addr: u64, len: u64) -> Result<(), MemFault> {
        ContigArena::zero_range(self, addr, len)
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

impl core::fmt::Debug for Region {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "{:#x}..{:#x} {:03b}", self.start, self.end, self.perm)
    }
}

impl core::fmt::Debug for RegionTable {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("RegionTable")
            .field("base", &self.base())
            .field("limit", &self.limit())
            .field("regions", self.regions())
            .field("generation", &self.generation())
            .finish()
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
                    let have = a
                        .table
                        .regions()
                        .iter()
                        .find(|r| r.start <= i as u64 && (i as u64) < r.end)
                        .map(|r| Perm(r.perm));
                    assert_eq!(have, *m, "byte {i}");
                }
                let regions = a.table.regions();
                for w in regions.windows(2) {
                    assert!(w[0].end <= w[1].start, "sorted and disjoint");
                    // `map` does not merge; `protect_range` merges the whole table.
                    let mergeable = w[0].end == w[1].start && w[0].perm == w[1].perm;
                    assert!(!(coalesced && mergeable), "coalesced: {regions:?}");
                }
                assert!(regions.iter().all(|r| r.start < r.end));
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
        assert_eq!(a.table.regions().len(), 3);
        assert!(a.write_u8(0x2000, 1).is_err());
        assert_eq!(a.read_u8(0x2000), Ok(7));
        // The native store span avoids the read-only page.
        assert_eq!((a.jit_fast_base, a.jit_fast_size), (0x3000, 0x2000));
        a.protect_range(0x2000, 0x1000, Perm::RW).unwrap();
        assert_eq!(a.table.regions().len(), 1);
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
