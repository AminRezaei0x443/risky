//! Guest memory and loader contracts.
//!
//! [`GuestMemory`] provides checked data accesses and instruction fetches.
//! [`LoaderMemory`] adds mapping and initialization operations used when loading
//! an executable. Implementations report access failures through [`MemFault`].

/// Permission bits.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct Perm(pub u8);

impl Perm {
    pub const R: Perm = Perm(0b001);
    pub const W: Perm = Perm(0b010);
    pub const X: Perm = Perm(0b100);
    pub const RW: Perm = Perm(0b011);
    pub const RX: Perm = Perm(0b101);
    pub const RWX: Perm = Perm(0b111);
    pub const NONE: Perm = Perm(0);

    #[inline]
    pub const fn contains(self, other: Perm) -> bool {
        (self.0 & other.0) == other.0
    }
}

/// Memory access fault. The interpreter promotes these into [`crate::Trap`]
/// values with PC attached.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum MemFault {
    OutOfBounds { addr: u64, len: u64 },
    PermissionDenied { addr: u64, want: Perm, have: Perm },
    Misaligned { addr: u64, len: u64 },
}

/// The interpreter speaks this trait. v0 backends: `ContigArena` and
/// `SparsePages` (in `risky-memory`).
///
/// Integer reads/writes are little-endian (RISC-V). Misaligned access is a
/// backend decision; both v0 backends reject it as `Misaligned`.
pub trait GuestMemory {
    /// Read a byte. Requires `R` permission.
    fn read_u8(&self, addr: u64) -> Result<u8, MemFault>;
    fn read_u16(&self, addr: u64) -> Result<u16, MemFault>;
    fn read_u32(&self, addr: u64) -> Result<u32, MemFault>;
    fn read_u64(&self, addr: u64) -> Result<u64, MemFault>;

    fn write_u8(&mut self, addr: u64, val: u8) -> Result<(), MemFault>;
    fn write_u16(&mut self, addr: u64, val: u16) -> Result<(), MemFault>;
    fn write_u32(&mut self, addr: u64, val: u32) -> Result<(), MemFault>;
    fn write_u64(&mut self, addr: u64, val: u64) -> Result<(), MemFault>;

    /// Instruction fetch — 16-bit half. Requires `X` permission. RVC sets
    /// `IALIGN=16` so all instruction addresses must be 2-byte aligned.
    fn fetch_u16(&self, addr: u64) -> Result<u16, MemFault>;

    /// Instruction fetch — 32-bit word. Requires `X` permission. With C
    /// enabled the address need only be 2-byte aligned; backends may split
    /// the read into two halves if the word spans a region/page boundary.
    fn fetch_u32(&self, addr: u64) -> Result<u32, MemFault>;

    /// Read `dst.len()` bytes starting at `addr` into `dst`. Requires `R`
    /// permission on every covered address. Default impl is a byte loop;
    /// backends should override with a vectorized path.
    fn read_bytes(&self, addr: u64, dst: &mut [u8]) -> Result<(), MemFault> {
        for (i, slot) in dst.iter_mut().enumerate() {
            *slot = self.read_u8(addr.wrapping_add(i as u64))?;
        }
        Ok(())
    }

    /// Write `src` starting at `addr`. Requires `W` permission on every
    /// covered address. Default impl is a byte loop.
    fn write_bytes(&mut self, addr: u64, src: &[u8]) -> Result<(), MemFault> {
        for (i, &b) in src.iter().enumerate() {
            self.write_u8(addr.wrapping_add(i as u64), b)?;
        }
        Ok(())
    }
}

/// Admin operations a memory backend must support to be usable by the
/// ELF loader and runtime. Separate from [`GuestMemory`] so embedders can
/// implement read-only memory windows or other narrow surfaces without
/// being forced to support arbitrary mapping.
pub trait LoaderMemory: GuestMemory {
    /// Reserve `len` bytes at `addr` with the given permissions. Backend
    /// chooses page alignment policy.
    fn map(&mut self, addr: u64, len: usize, perm: Perm) -> Result<(), MemFault>;

    /// Change permissions on already-mapped memory in `[addr, addr+len)`.
    fn protect(&mut self, addr: u64, len: usize, perm: Perm) -> Result<(), MemFault>;

    /// Bulk write that bypasses guest permission checks. Used by the
    /// loader to populate `.text` after mapping pages as `R|X`. The range
    /// must already be mapped; missing pages fault.
    fn write_bytes_unchecked(&mut self, addr: u64, src: &[u8]) -> Result<(), MemFault>;
}
