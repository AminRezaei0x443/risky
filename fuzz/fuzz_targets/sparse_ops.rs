#![no_main]
//! Fuzz `SparsePages` and its copy-on-write clones against a model.
//!
//! The input is a sequence of operations on two address spaces, `A` and a
//! `cow_clone` of it: map, unmap, protect (both forms), zero, typed reads
//! and writes, instruction fetches, loader writes, and re-cloning. Pages are
//! drawn from a few low pages and the top page of the address space. After
//! every operation the target checks that each space agrees with its model
//! on whether the operation succeeded, on every value read, on the set of
//! mapped pages, and on every byte of every readable page, so a write to one
//! space is never visible in the other.
use libfuzzer_sys::arbitrary::{self, Arbitrary};
use libfuzzer_sys::fuzz_target;
use risky_core::LoaderMemory;
use risky_memory::{GuestMemory, Perm, SparsePages};
use std::collections::BTreeMap;

const PAGE: u64 = 4096;
/// Page numbers the operations use: four adjacent low pages and the last
/// page of the 64-bit address space.
const PAGES: [u64; 5] = [0, 1, 2, 3, (u64::MAX >> 12)];

#[derive(Clone, Default)]
struct Model {
    pages: BTreeMap<u64, (u8, Vec<u8>)>,
}

impl Model {
    fn pages_of(addr: u64, len: u64) -> Option<std::ops::RangeInclusive<u64>> {
        let end = addr.checked_add(len)?;
        Some((addr >> 12)..=((end - 1) >> 12))
    }

    fn map(&mut self, addr: u64, len: u64, perm: u8) -> bool {
        if len == 0 {
            return true;
        }
        let Some(pages) = Self::pages_of(addr, len) else { return false };
        for pn in pages {
            self.pages.entry(pn).or_insert_with(|| (perm, vec![0; PAGE as usize])).0 = perm;
        }
        true
    }

    fn unmap(&mut self, addr: u64, len: u64) -> bool {
        if len == 0 {
            return true;
        }
        let Some(pages) = Self::pages_of(addr, len) else { return false };
        for pn in pages {
            self.pages.remove(&pn);
        }
        true
    }

    fn protect(&mut self, addr: u64, len: u64, perm: u8) -> bool {
        if len == 0 {
            return true;
        }
        let Some(pages) = Self::pages_of(addr, len) else { return false };
        if !pages.clone().all(|pn| self.pages.contains_key(&pn)) {
            return false;
        }
        for pn in pages {
            self.pages.get_mut(&pn).unwrap().0 = perm;
        }
        true
    }

    fn zero(&mut self, addr: u64, len: u64) -> bool {
        if len == 0 {
            return true;
        }
        let Some(pages) = Self::pages_of(addr, len) else { return false };
        if !pages.clone().all(|pn| self.pages.contains_key(&pn)) {
            return false;
        }
        for a in addr..addr + len {
            self.pages.get_mut(&(a >> 12)).unwrap().1[(a % PAGE) as usize] = 0;
        }
        true
    }

    /// Loader write: page by page, stopping at the first unmapped page with
    /// the earlier pages already written.
    fn write_unchecked(&mut self, addr: u64, src: &[u8]) -> bool {
        for (i, &b) in src.iter().enumerate() {
            let Some(a) = addr.checked_add(i as u64) else { return false };
            match self.pages.get_mut(&(a >> 12)) {
                Some(p) => p.1[(a % PAGE) as usize] = b,
                None => return false,
            }
        }
        true
    }

    /// Bytes of an aligned access needing `want`, or `None` if it faults.
    fn access(&self, addr: u64, width: u64, want: u8) -> Option<()> {
        if addr % width != 0 {
            return None;
        }
        let p = self.pages.get(&(addr >> 12))?;
        (p.0 & want == want).then_some(())
    }

    fn read(&self, addr: u64, width: u64) -> Option<u64> {
        self.access(addr, width, 1)?;
        let p = &self.pages[&(addr >> 12)].1;
        let off = (addr % PAGE) as usize;
        let mut b = [0u8; 8];
        b[..width as usize].copy_from_slice(&p[off..off + width as usize]);
        Some(u64::from_le_bytes(b))
    }

    fn write(&mut self, addr: u64, width: u64, value: u64) -> bool {
        if self.access(addr, width, 2).is_none() {
            return false;
        }
        let off = (addr % PAGE) as usize;
        let p = &mut self.pages.get_mut(&(addr >> 12)).unwrap().1;
        p[off..off + width as usize].copy_from_slice(&value.to_le_bytes()[..width as usize]);
        true
    }

    /// A 32-bit fetch at an even address may span two pages; each needs X.
    fn fetch_u32(&self, addr: u64) -> Option<u32> {
        let mut b = [0u8; 4];
        for (i, slot) in b.iter_mut().enumerate() {
            let a = addr.checked_add(i as u64)?;
            let p = self.pages.get(&(a >> 12))?;
            if p.0 & 4 == 0 {
                return None;
            }
            *slot = p.1[(a % PAGE) as usize];
        }
        Some(u32::from_le_bytes(b))
    }
}

#[derive(Arbitrary, Debug)]
struct Addr {
    page: u8,
    offset: u16,
}

impl Addr {
    fn value(&self) -> u64 {
        (PAGES[usize::from(self.page) % PAGES.len()] << 12).wrapping_add(u64::from(self.offset % PAGE as u16))
    }
}

#[derive(Arbitrary, Debug)]
enum Op {
    Map { at: Addr, pages: u8, perm: u8 },
    Unmap { at: Addr, pages: u8 },
    Protect { at: Addr, len: u16, perm: u8 },
    ProtectRange { at: Addr, len: u16, perm: u8 },
    Zero { at: Addr, len: u16 },
    Read { at: Addr, width: u8 },
    Write { at: Addr, width: u8, value: u64 },
    Fetch { at: Addr },
    Load { at: Addr, bytes: Vec<u8> },
    /// Replace `B` with a fresh clone of `A`.
    Clone,
    /// Swap which space later operations use.
    Switch,
}

fn check(mem: &SparsePages, model: &Model, which: &str) {
    assert_eq!(mem.resident_pages(), model.pages.len(), "{which}: resident pages");
    for (&pn, (perm, bytes)) in &model.pages {
        if perm & 1 == 0 {
            continue;
        }
        for (i, &b) in bytes.iter().enumerate() {
            let a = (pn << 12) + i as u64;
            assert_eq!(mem.read_u8(a), Ok(b), "{which}: byte {a:#x}");
        }
    }
}

fuzz_target!(|ops: Vec<Op>| {
    let mut spaces = [SparsePages::new(), SparsePages::new()];
    let mut models = [Model::default(), Model::default()];
    let mut cur = 0usize;
    for op in ops.iter().take(48) {
        let (mem, model) = (&mut spaces[cur], &mut models[cur]);
        match op {
            Op::Map { at, pages, perm } => {
                let len = u64::from(pages % 3) * PAGE;
                let ok = mem.map(at.value(), len as usize, Perm(perm & 7)).is_ok();
                assert_eq!(ok, model.map(at.value(), len, perm & 7), "map");
            }
            Op::Unmap { at, pages } => {
                let len = u64::from(pages % 3) * PAGE;
                let ok = mem.unmap(at.value(), len as usize).is_ok();
                assert_eq!(ok, model.unmap(at.value(), len), "unmap");
            }
            Op::Protect { at, len, perm } => {
                let ok = LoaderMemory::protect(mem, at.value(), usize::from(*len), Perm(perm & 7)).is_ok();
                assert_eq!(ok, model.protect(at.value(), u64::from(*len), perm & 7), "protect");
            }
            Op::ProtectRange { at, len, perm } => {
                let ok = mem.protect_range(at.value(), u64::from(*len), Perm(perm & 7)).is_ok();
                assert_eq!(ok, model.protect(at.value(), u64::from(*len), perm & 7), "protect_range");
            }
            Op::Zero { at, len } => {
                let ok = mem.zero_range(at.value(), u64::from(*len)).is_ok();
                assert_eq!(ok, model.zero(at.value(), u64::from(*len)), "zero_range");
            }
            Op::Read { at, width } => {
                let w = 1u64 << (width % 4);
                let a = at.value();
                let got = match w {
                    1 => mem.read_u8(a).ok().map(u64::from),
                    2 => mem.read_u16(a).ok().map(u64::from),
                    4 => mem.read_u32(a).ok().map(u64::from),
                    _ => mem.read_u64(a).ok(),
                };
                assert_eq!(got, model.read(a, w), "read{w} {a:#x}");
            }
            Op::Write { at, width, value } => {
                let w = 1u64 << (width % 4);
                let a = at.value();
                let ok = match w {
                    1 => mem.write_u8(a, *value as u8).is_ok(),
                    2 => mem.write_u16(a, *value as u16).is_ok(),
                    4 => mem.write_u32(a, *value as u32).is_ok(),
                    _ => mem.write_u64(a, *value).is_ok(),
                };
                assert_eq!(ok, model.write(a, w, *value), "write{w} {a:#x}");
            }
            Op::Fetch { at } => {
                let a = at.value() & !1;
                assert_eq!(mem.fetch_u32(a).ok(), model.fetch_u32(a), "fetch {a:#x}");
            }
            Op::Load { at, bytes } => {
                let bytes = &bytes[..bytes.len().min(2 * PAGE as usize)];
                let ok = mem.write_bytes_unchecked(at.value(), bytes).is_ok();
                assert_eq!(ok, model.write_unchecked(at.value(), bytes), "write_bytes_unchecked");
            }
            Op::Clone => {
                spaces[1] = spaces[0].cow_clone();
                models[1] = models[0].clone();
            }
            Op::Switch => cur ^= 1,
        }
        check(&spaces[0], &models[0], "A");
        check(&spaces[1], &models[1], "B");
    }
});
