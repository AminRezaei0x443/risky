//! Guest memory and loader contracts.
//!
//! [`GuestMemory`] provides permission-checked data accesses and instruction
//! fetches. [`LoaderMemory`] adds the mapping and initialization operations
//! used when loading an executable. Implementations report failures as
//! [`MemFault`] values, which the interpreter converts into
//! [`Trap`](crate::Trap)s.

/// Access permissions as a bit set: read is bit 0, write is bit 1, and
/// execute is bit 2. Other bits have no meaning in this crate.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct Perm(pub u8);

impl Perm {
    /// Read.
    pub const R: Perm = Perm(0b001);
    /// Write.
    pub const W: Perm = Perm(0b010);
    /// Execute (instruction fetch).
    pub const X: Perm = Perm(0b100);
    /// Read and write.
    pub const RW: Perm = Perm(0b011);
    /// Read and execute.
    pub const RX: Perm = Perm(0b101);
    /// Read, write, and execute.
    pub const RWX: Perm = Perm(0b111);
    /// No access.
    pub const NONE: Perm = Perm(0);

    /// Return `true` if every bit set in `other` is also set in `self`.
    /// `p.contains(Perm::NONE)` is `true` for every `p`.
    #[inline]
    pub const fn contains(self, other: Perm) -> bool {
        (self.0 & other.0) == other.0
    }
}

/// Reason a [`GuestMemory`] or [`LoaderMemory`] operation failed.
///
/// The interpreter does not use the field values. It converts
/// [`Misaligned`](Self::Misaligned) into
/// [`Trap::MisalignedLoad`](crate::Trap::MisalignedLoad) or
/// [`Trap::MisalignedStore`](crate::Trap::MisalignedStore), any other data
/// fault into [`Trap::LoadFault`](crate::Trap::LoadFault) or
/// [`Trap::StoreFault`](crate::Trap::StoreFault), and any fetch fault into
/// [`Trap::InstructionFault`](crate::Trap::InstructionFault).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum MemFault {
    /// The range is outside the memory the implementation can address, or
    /// `addr + len` overflows.
    OutOfBounds {
        /// Start address of the range.
        addr: u64,
        /// Length of the range in bytes.
        len: u64,
    },
    /// The range is not accessible with the required permission.
    /// Implementations may also report unmapped addresses this way, with
    /// `have` equal to [`Perm::NONE`].
    PermissionDenied {
        /// Address at which the check failed.
        addr: u64,
        /// Permission the operation required.
        want: Perm,
        /// Permission found at `addr`.
        have: Perm,
    },
    /// The implementation does not support an access of `len` bytes at `addr`
    /// with this alignment.
    Misaligned {
        /// Start address of the access.
        addr: u64,
        /// Length of the access in bytes.
        len: u64,
    },
}

/// Guest memory as accessed by the interpreter.
///
/// Addresses are guest addresses; the implementation decides which ranges
/// exist. Multi-byte integers are little-endian. Each method checks the
/// permission named in its documentation for every byte it touches and returns
/// a [`MemFault`] instead of panicking when the access is not allowed.
/// Whether a misaligned data access succeeds is up to the implementation.
///
/// risky-memory provides the `ContigArena` and `SparsePages` implementations.
///
/// # Examples
///
/// A flat memory starting at guest address 0 in which every byte is readable,
/// writable, and executable:
///
/// ```
/// use risky_core::{GuestMemory, MemFault};
///
/// struct Flat(Vec<u8>);
///
/// impl Flat {
///     fn range(&self, addr: u64, len: u64) -> Result<core::ops::Range<usize>, MemFault> {
///         match addr.checked_add(len) {
///             Some(end) if end <= self.0.len() as u64 => Ok(addr as usize..end as usize),
///             _ => Err(MemFault::OutOfBounds { addr, len }),
///         }
///     }
///     fn load<const N: usize>(&self, addr: u64) -> Result<[u8; N], MemFault> {
///         let r = self.range(addr, N as u64)?;
///         Ok(self.0[r].try_into().unwrap())
///     }
///     fn store(&mut self, addr: u64, src: &[u8]) -> Result<(), MemFault> {
///         let r = self.range(addr, src.len() as u64)?;
///         self.0[r].copy_from_slice(src);
///         Ok(())
///     }
/// }
///
/// impl GuestMemory for Flat {
///     fn read_u8(&self, a: u64) -> Result<u8, MemFault> { self.load(a).map(u8::from_le_bytes) }
///     fn read_u16(&self, a: u64) -> Result<u16, MemFault> { self.load(a).map(u16::from_le_bytes) }
///     fn read_u32(&self, a: u64) -> Result<u32, MemFault> { self.load(a).map(u32::from_le_bytes) }
///     fn read_u64(&self, a: u64) -> Result<u64, MemFault> { self.load(a).map(u64::from_le_bytes) }
///     fn write_u8(&mut self, a: u64, v: u8) -> Result<(), MemFault> { self.store(a, &[v]) }
///     fn write_u16(&mut self, a: u64, v: u16) -> Result<(), MemFault> { self.store(a, &v.to_le_bytes()) }
///     fn write_u32(&mut self, a: u64, v: u32) -> Result<(), MemFault> { self.store(a, &v.to_le_bytes()) }
///     fn write_u64(&mut self, a: u64, v: u64) -> Result<(), MemFault> { self.store(a, &v.to_le_bytes()) }
///     fn fetch_u16(&self, a: u64) -> Result<u16, MemFault> { self.read_u16(a) }
///     fn fetch_u32(&self, a: u64) -> Result<u32, MemFault> { self.read_u32(a) }
/// }
///
/// let mut mem = Flat(vec![0; 64]);
/// mem.write_u32(8, 0xdead_beef).unwrap();
/// assert_eq!(mem.read_u16(10), Ok(0xdead));
/// assert_eq!(mem.read_u64(60), Err(MemFault::OutOfBounds { addr: 60, len: 8 }));
/// ```
pub trait GuestMemory {
    /// Read the byte at `addr`. Requires [`Perm::R`].
    fn read_u8(&self, addr: u64) -> Result<u8, MemFault>;
    /// Read the 16-bit value at `addr`. Requires [`Perm::R`].
    fn read_u16(&self, addr: u64) -> Result<u16, MemFault>;
    /// Read the 32-bit value at `addr`. Requires [`Perm::R`].
    fn read_u32(&self, addr: u64) -> Result<u32, MemFault>;
    /// Read the 64-bit value at `addr`. Requires [`Perm::R`].
    fn read_u64(&self, addr: u64) -> Result<u64, MemFault>;

    /// Write the byte `val` at `addr`. Requires [`Perm::W`].
    fn write_u8(&mut self, addr: u64, val: u8) -> Result<(), MemFault>;
    /// Write the 16-bit `val` at `addr`. Requires [`Perm::W`].
    fn write_u16(&mut self, addr: u64, val: u16) -> Result<(), MemFault>;
    /// Write the 32-bit `val` at `addr`. Requires [`Perm::W`].
    fn write_u32(&mut self, addr: u64, val: u32) -> Result<(), MemFault>;
    /// Write the 64-bit `val` at `addr`. Requires [`Perm::W`].
    fn write_u64(&mut self, addr: u64, val: u64) -> Result<(), MemFault>;

    /// Fetch the 16-bit instruction parcel at `addr`. Requires [`Perm::X`].
    ///
    /// [`step`](crate::step) calls this with `cpu.pc` for every instruction,
    /// then [`fetch_u32`](Self::fetch_u32) if the parcel's low two bits are
    /// `0b11`. Instructions are 2-byte aligned (IALIGN = 16), so an
    /// implementation should reject an odd `addr`.
    fn fetch_u16(&self, addr: u64) -> Result<u16, MemFault>;

    /// Fetch the 32-bit instruction word at `addr`. Requires [`Perm::X`].
    ///
    /// `addr` is 2-byte aligned but not necessarily 4-byte aligned, so the
    /// word may span two pages or regions; the implementation must assemble it
    /// across that boundary.
    fn fetch_u32(&self, addr: u64) -> Result<u32, MemFault>;

    /// Fill `dst` with the bytes starting at `addr`. Requires [`Perm::R`].
    ///
    /// The default implementation calls [`read_u8`](Self::read_u8) for each
    /// byte, with addresses wrapping at `u64::MAX`, and returns the first
    /// fault, leaving the bytes of `dst` read before it overwritten.
    /// Implementations may override it with a faster path.
    fn read_bytes(&self, addr: u64, dst: &mut [u8]) -> Result<(), MemFault> {
        for (i, slot) in dst.iter_mut().enumerate() {
            *slot = self.read_u8(addr.wrapping_add(i as u64))?;
        }
        Ok(())
    }

    /// Write `src` starting at `addr`. Requires [`Perm::W`].
    ///
    /// The default implementation calls [`write_u8`](Self::write_u8) for each
    /// byte, with addresses wrapping at `u64::MAX`, and returns the first
    /// fault; bytes before the faulting one have already been written.
    /// Implementations may override it with a faster path.
    fn write_bytes(&mut self, addr: u64, src: &[u8]) -> Result<(), MemFault> {
        for (i, &b) in src.iter().enumerate() {
            self.write_u8(addr.wrapping_add(i as u64), b)?;
        }
        Ok(())
    }

    /// Give every byte of `[addr, addr + len)` the permissions `perm`, as
    /// `mprotect` does. Syscall handlers call this to apply `mmap`,
    /// `munmap`, and `mprotect` requests while the guest runs.
    ///
    /// Every byte of the range must already be mapped; contents are not
    /// changed. `len == 0` does nothing.
    ///
    /// The default implementation changes nothing and returns `Ok(())`, so
    /// a memory that does not override it ignores permission changes.
    /// `ContigArena` and `SparsePages` in `risky-memory` override it.
    fn protect_range(&mut self, addr: u64, len: u64, perm: Perm) -> Result<(), MemFault> {
        let _ = (addr, len, perm);
        Ok(())
    }

    /// A number that changes whenever mappings or permissions change.
    ///
    /// Engines that run pre-decoded or compiled code do not check each
    /// fetch against page permissions. They use this to notice a change and
    /// then check with [`is_executable`](Self::is_executable) that the code
    /// is still executable. The default is a constant 0, for memories whose
    /// permissions never change.
    fn perm_generation(&self) -> u64 {
        0
    }

    /// Whether every instruction fetch inside `[addr, addr + len)`
    /// succeeds, following this memory's own fetch rules (for example, a
    /// memory that serves a fetch only from a single region must answer
    /// `false` for a range spanning two). The default is `true`, for memories
    /// that do not track permissions (see
    /// [`protect_range`](Self::protect_range)).
    fn is_executable(&self, addr: u64, len: u64) -> bool {
        let _ = (addr, len);
        true
    }

    /// Set every byte of `[addr, addr + len)` to zero whatever its
    /// permissions, as the kernel does for a fresh anonymous mapping.
    /// `len == 0` does nothing.
    ///
    /// The default implementation writes zeros with
    /// [`write_bytes`](Self::write_bytes), so it requires [`Perm::W`] and
    /// stops at the first fault. Implementations may override it with a
    /// faster path that ignores permissions but still requires the range to
    /// be mapped.
    fn zero_range(&mut self, addr: u64, len: u64) -> Result<(), MemFault> {
        const CHUNK: [u8; 256] = [0; 256];
        let mut done = 0u64;
        while done < len {
            let n = (len - done).min(CHUNK.len() as u64);
            self.write_bytes(addr.wrapping_add(done), &CHUNK[..n as usize])?;
            done += n;
        }
        Ok(())
    }
}

/// Mapping and initialization operations needed to load an executable into
/// a [`GuestMemory`].
///
/// This is separate from [`GuestMemory`] so that a memory that cannot create
/// mappings, such as a fixed read-only window, can still be executed from.
pub trait LoaderMemory: GuestMemory {
    /// Make the `len` bytes starting at `addr` accessible with `perm`. The
    /// implementation decides the required alignment (for example, page
    /// granularity) and whether a range may be mapped twice.
    fn map(&mut self, addr: u64, len: usize, perm: Perm) -> Result<(), MemFault>;

    /// Set the permissions of the already-mapped range `[addr, addr + len)`
    /// to `perm`. Contents are not changed.
    fn protect(&mut self, addr: u64, len: usize, perm: Perm) -> Result<(), MemFault>;

    /// Copy `src` to the memory starting at `addr` without checking guest
    /// permissions, for example to fill a segment already mapped [`Perm::RX`].
    /// The range must already be mapped; an unmapped byte produces an error.
    fn write_bytes_unchecked(&mut self, addr: u64, src: &[u8]) -> Result<(), MemFault>;
}
