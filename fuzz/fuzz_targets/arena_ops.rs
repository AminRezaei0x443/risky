#![no_main]
//! Fuzz `ContigArena` against an executable model.
//!
//! The input is a sequence of 12-byte operations (map, exact-region
//! protect, range protect, zero, read, write) on a 64-byte arena, with addresses that can fall up to 8 bytes outside
//! the window. After every operation the target checks that the arena and
//! the model agree on whether the operation succeeded, on the value of every
//! read, and on every byte of the window. This covers the confinement
//! properties the verification plan names for contiguous memory: an access
//! succeeds only if it lies inside one mapped region with the needed
//! permission, a rejected write leaves memory unchanged, and a successful
//! write changes only its own bytes.
use libfuzzer_sys::fuzz_target;
use risky_memory::{ContigArena, GuestMemory, Perm};

const BASE: u64 = 0x1000;
const SIZE: usize = 64;

/// Reference semantics, written independently of the arena's code.
struct Model {
    regions: Vec<(u64, u64, u8)>,
    bytes: [u8; SIZE],
}

impl Model {
    fn map(&mut self, addr: u64, len: u64, perm: u8) -> bool {
        let Some(end) = addr.checked_add(len) else {
            return false;
        };
        if addr < BASE || end > BASE + SIZE as u64 {
            return false;
        }
        if self.regions.iter().any(|&(s, e, _)| addr < e && s < end) {
            return false;
        }
        self.regions.push((addr, end, perm));
        true
    }

    fn protect(&mut self, addr: u64, len: u64, perm: u8) -> bool {
        let end = addr.wrapping_add(len);
        match self.regions.iter_mut().find(|r| r.0 == addr && r.1 == end) {
            Some(r) => {
                r.2 = perm;
                true
            }
            None => false,
        }
    }

    /// `protect_range`: every byte of a non-empty range must be mapped; then
    /// the table becomes the maximal runs of mapped bytes with equal
    /// permissions, which is what the arena's split-and-merge produces.
    fn protect_range(&mut self, addr: u64, len: u64, perm: u8) -> bool {
        if len == 0 {
            return true;
        }
        let Some(end) = addr.checked_add(len) else {
            return false;
        };
        let mut perms = self.byte_perms();
        if !(addr..end).all(|a| a >= BASE && a < BASE + SIZE as u64 && perms[(a - BASE) as usize].is_some()) {
            return false;
        }
        for a in addr..end {
            perms[(a - BASE) as usize] = Some(perm);
        }
        self.regions.clear();
        let mut i = 0;
        while i < SIZE {
            let Some(p) = perms[i] else {
                i += 1;
                continue;
            };
            let start = i;
            while i < SIZE && perms[i] == Some(p) {
                i += 1;
            }
            self.regions.push((BASE + start as u64, BASE + i as u64, p));
        }
        true
    }

    /// `zero_range`: every byte of a non-empty range must be mapped,
    /// whatever its permissions.
    fn zero_range(&mut self, addr: u64, len: u64) -> bool {
        if len == 0 {
            return true;
        }
        let Some(end) = addr.checked_add(len) else {
            return false;
        };
        let perms = self.byte_perms();
        if !(addr..end).all(|a| a >= BASE && a < BASE + SIZE as u64 && perms[(a - BASE) as usize].is_some()) {
            return false;
        }
        self.bytes[(addr - BASE) as usize..(end - BASE) as usize].fill(0);
        true
    }

    fn byte_perms(&self) -> [Option<u8>; SIZE] {
        let mut out = [None; SIZE];
        for &(s, e, p) in &self.regions {
            for a in s..e {
                out[(a - BASE) as usize] = Some(p);
            }
        }
        out
    }

    /// Byte offset of an allowed access, following the documented rules:
    /// natural alignment, one region containing the whole range, and the
    /// requested permission bit.
    fn access(&self, addr: u64, width: u64, want: u8) -> Option<usize> {
        if addr % width != 0 {
            return None;
        }
        let end = addr.checked_add(width)?;
        let &(_, r_end, perm) = self
            .regions
            .iter()
            .find(|&&(s, e, _)| addr >= s && addr < e)?;
        (end <= r_end && perm & want == want).then(|| (addr - BASE) as usize)
    }
}

fn read(arena: &ContigArena, addr: u64, width: u64) -> Option<u64> {
    match width {
        1 => arena.read_u8(addr).ok().map(u64::from),
        2 => arena.read_u16(addr).ok().map(u64::from),
        4 => arena.read_u32(addr).ok().map(u64::from),
        _ => arena.read_u64(addr).ok(),
    }
}

fn write(arena: &mut ContigArena, addr: u64, width: u64, value: u64) -> bool {
    match width {
        1 => arena.write_u8(addr, value as u8).is_ok(),
        2 => arena.write_u16(addr, value as u16).is_ok(),
        4 => arena.write_u32(addr, value as u32).is_ok(),
        _ => arena.write_u64(addr, value).is_ok(),
    }
}

fuzz_target!(|data: &[u8]| {
    let mut arena = ContigArena::new(BASE, SIZE);
    let mut model = Model {
        regions: Vec::new(),
        bytes: [0; SIZE],
    };
    for op in data.chunks_exact(12) {
        let addr = (BASE + u64::from(op[1] % 80)).wrapping_sub(8);
        let width = 1u64 << (op[2] % 4);
        let len = u64::from(op[2] % 40);
        let perm = op[3] & 7;
        let value = u64::from_le_bytes(op[4..12].try_into().unwrap());
        match op[0] % 6 {
            0 => {
                let ok = arena.map(addr, len as usize, Perm(perm)).is_ok();
                assert_eq!(
                    ok,
                    model.map(addr, len, perm),
                    "map {addr:#x}+{len} perm {perm}"
                );
            }
            1 => {
                let ok = arena.protect(addr, len as usize, Perm(perm)).is_ok();
                assert_eq!(
                    ok,
                    model.protect(addr, len, perm),
                    "protect {addr:#x}+{len}"
                );
            }
            4 => {
                let ok = arena.protect_range(addr, len, Perm(perm)).is_ok();
                assert_eq!(ok, model.protect_range(addr, len, perm), "protect_range {addr:#x}+{len} perm {perm}");
            }
            5 => {
                let ok = arena.zero_range(addr, len).is_ok();
                assert_eq!(ok, model.zero_range(addr, len), "zero_range {addr:#x}+{len}");
            }
            2 => {
                let ok = write(&mut arena, addr, width, value);
                let expected = model.access(addr, width, Perm::W.0);
                assert_eq!(ok, expected.is_some(), "write{width} {addr:#x}");
                if let Some(off) = expected {
                    let bytes = value.to_le_bytes();
                    model.bytes[off..off + width as usize]
                        .copy_from_slice(&bytes[..width as usize]);
                }
            }
            _ => {
                let got = read(&arena, addr, width);
                let expected = model.access(addr, width, Perm::R.0).map(|off| {
                    let mut b = [0u8; 8];
                    b[..width as usize].copy_from_slice(&model.bytes[off..off + width as usize]);
                    u64::from_le_bytes(b)
                });
                assert_eq!(got, expected, "read{width} {addr:#x}");
            }
        }
        let window = arena.read_bytes_unchecked(BASE, SIZE).unwrap();
        assert_eq!(window, &model.bytes[..], "window bytes diverged");
    }
});
