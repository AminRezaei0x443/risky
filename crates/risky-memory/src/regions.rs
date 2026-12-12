//! The guest memory map, verified in Lean.
//!
//! [`RegionTable`] holds the mapped regions of a [`ContigArena`](crate::ContigArena)
//! window and makes every decision about them: which region contains an
//! address, whether an access is allowed, mapping, permission changes, and
//! the spans native engines access without a check. Its fields are private,
//! so every table is built and changed by the functions below. The theorems
//! in `tools/lean/Risky/Regions/` are proved about these functions as
//! Aeneas translates them to Lean (see `tools/lean/README.md`): every
//! function preserves the table's well-formedness (regions inside the
//! window, sorted by start, non-empty regions disjoint), and each operation
//! meets its specification.
//!
//! The code stays inside the Rust subset Aeneas translates: no closures,
//! iterators, interior mutability, or raw pointers. Permissions are the bits
//! of [`Perm`](risky_core::Perm): read 1, write 2, execute 4.

// The proofs are stated about `Vec` (`&Vec`, not slices), and the hot lookup
// is forced inline: without it, interpreter benchmarks lose up to a third.
#![allow(clippy::ptr_arg, clippy::type_complexity, clippy::inline_always, clippy::single_match)]

/// One region `[start, end)` with permission bits `perm`.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct Region {
    pub(crate) start: u64,
    pub(crate) end: u64,
    pub(crate) perm: u8,
}

/// The index and value of the region containing `addr`, trying `hint`
/// first.
#[inline(always)]
fn find(rs: &Vec<Region>, addr: u64, hint: usize) -> Option<(usize, Region)> {
    if hint < rs.len() {
        let r = rs[hint];
        if r.start <= addr && addr < r.end {
            return Some((hint, r));
        }
    }
    let mut i: usize = 0;
    while i < rs.len() {
        let r = rs[i];
        if r.start <= addr && addr < r.end {
            return Some((i, r));
        }
        i += 1;
    }
    None
}

/// Why a guest access was refused.
pub(crate) enum AccessError {
    /// `addr + len` overflows.
    Overflow,
    /// Denied; `have` is the permission of the region containing `addr`,
    /// or 0 if it is unmapped.
    Denied { have: u8 },
}

/// Check a guest access of `len >= 1` bytes. On success, returns the byte
/// offset of `addr` in the window and the index of its region.
#[inline(always)]
fn check_access(
    rs: &Vec<Region>,
    base: u64,
    addr: u64,
    len: u64,
    want: u8,
    hint: usize,
) -> Result<(usize, usize), AccessError> {
    if addr > u64::MAX - len {
        return Err(AccessError::Overflow);
    }
    let end = addr + len;
    match find(rs, addr, hint) {
        None => Err(AccessError::Denied { have: 0 }),
        Some((i, r)) => {
            if end > r.end || r.perm & want != want {
                Err(AccessError::Denied { have: r.perm })
            } else {
                Ok(((addr - base) as usize, i))
            }
        }
    }
}

/// Whether one region contains all of `[addr, addr + len)` and grants X.
fn is_executable(rs: &Vec<Region>, addr: u64, len: u64) -> bool {
    if addr > u64::MAX - len {
        return false;
    }
    let end = addr + len;
    let mut i: usize = 0;
    while i < rs.len() {
        let r = rs[i];
        if r.start <= addr && end <= r.end && r.perm & 4 == 4 {
            return true;
        }
        i += 1;
    }
    false
}

/// `Ok` if every byte of `[addr, end)` is mapped; otherwise the first
/// unmapped byte. Requires `addr < end`.
fn check_covered(rs: &Vec<Region>, addr: u64, end: u64) -> Result<(), u64> {
    let mut cur = addr;
    let mut i: usize = 0;
    while i < rs.len() {
        let r = rs[i];
        if r.end <= cur || r.start == r.end {
            i += 1;
            continue;
        }
        if r.start > cur {
            return Err(cur);
        }
        cur = r.end;
        if cur >= end {
            return Ok(());
        }
        i += 1;
    }
    Err(cur)
}

/// Why `map` refused a range.
pub(crate) enum MapError {
    OutOfBounds,
    Overlap { have: u8 },
}

/// Add `[addr, addr + len)` with `perm`, keeping the table sorted.
fn map_region(
    rs: &mut Vec<Region>,
    base: u64,
    limit: u64,
    addr: u64,
    len: u64,
    perm: u8,
) -> Result<(), MapError> {
    if addr > u64::MAX - len {
        return Err(MapError::OutOfBounds);
    }
    let end = addr + len;
    if addr < base || end > limit {
        return Err(MapError::OutOfBounds);
    }
    let mut i: usize = 0;
    let mut pos: usize = 0;
    while i < rs.len() {
        let r = rs[i];
        if addr < r.end && r.start < end {
            return Err(MapError::Overlap { have: r.perm });
        }
        if r.start <= addr {
            pos = i + 1;
        }
        i += 1;
    }
    // `insert` at `len` appends. Aeneas's model of `Vec::insert` rejects
    // that index (Rust accepts it), so appending is written as `push`.
    if pos == rs.len() {
        rs.push(Region { start: addr, end, perm });
    } else {
        rs.insert(pos, Region { start: addr, end, perm });
    }
    Ok(())
}

/// Append `r` to `out`, merging it into the last region when they are
/// adjacent with equal permissions. Empty regions are dropped.
fn push_merge(out: &mut Vec<Region>, r: Region) {
    if r.start == r.end {
        return;
    }
    let n = out.len();
    if n > 0 && out[n - 1].end == r.start && out[n - 1].perm == r.perm {
        let last = out[n - 1];
        out[n - 1] = Region { start: last.start, end: r.end, perm: r.perm };
    } else {
        out.push(r);
    }
}

/// Most regions a table holds after `protect_range`.
pub(crate) const MAX_REGIONS: usize = 65_536;

/// Why `protect_range` refused a range.
pub(crate) enum ProtectError {
    /// `addr + len` overflows.
    Overflow,
    /// The byte at `at` is unmapped.
    Unmapped { at: u64 },
    /// The result would need more than `MAX_REGIONS` regions.
    TooMany,
}

/// Give every byte of `[addr, addr + len)` the permission `perm`, as
/// `mprotect` does, splitting and merging regions.
fn protect_range_regions(rs: &mut Vec<Region>, addr: u64, len: u64, perm: u8) -> Result<(), ProtectError> {
    if len == 0 {
        return Ok(());
    }
    if addr > u64::MAX - len {
        return Err(ProtectError::Overflow);
    }
    let end = addr + len;
    match check_covered(rs, addr, end) {
        Err(at) => return Err(ProtectError::Unmapped { at }),
        Ok(()) => {}
    }
    let mut out: Vec<Region> = Vec::new();
    let mut i: usize = 0;
    while i < rs.len() {
        let r = rs[i];
        if r.start == r.end {
            i += 1;
            continue;
        }
        if r.end <= addr || r.start >= end || r.perm == perm {
            push_merge(&mut out, r);
        } else {
            if r.start < addr {
                push_merge(&mut out, Region { start: r.start, end: addr, perm: r.perm });
            }
            let mid_start = if r.start > addr { r.start } else { addr };
            let mid_end = if r.end < end { r.end } else { end };
            push_merge(&mut out, Region { start: mid_start, end: mid_end, perm });
            if r.end > end {
                push_merge(&mut out, Region { start: end, end: r.end, perm: r.perm });
            }
        }
        i += 1;
    }
    if out.len() > MAX_REGIONS {
        return Err(ProtectError::TooMany);
    }
    *rs = out;
    Ok(())
}

/// State of [`scan_window`]: the run being extended (`cur`) and the longest
/// run so far (`best`).
#[derive(Clone, Copy)]
struct Scan {
    has_best: bool,
    best_start: u64,
    best_span: u64,
    has_cur: bool,
    cur_start: u64,
    cur_end: u64,
}

/// `st` with `best` replaced by `cur` if `cur` is a longer run.
fn scan_close(st: Scan) -> Scan {
    if st.has_cur && (!st.has_best || st.cur_end - st.cur_start > st.best_span) {
        Scan { has_best: true, best_start: st.cur_start, best_span: st.cur_end - st.cur_start, ..st }
    } else {
        st
    }
}

/// `st` after region `r`.
fn scan_step(st: Scan, r: Region, want: u8) -> Scan {
    if r.perm & want == want {
        if st.has_cur && st.cur_end == r.start {
            Scan { cur_end: r.end, ..st }
        } else {
            let closed = scan_close(st);
            Scan { has_cur: true, cur_start: r.start, cur_end: r.end, ..closed }
        }
    } else {
        let closed = scan_close(st);
        Scan { has_cur: false, ..closed }
    }
}

/// The longest run of adjacent regions that all grant `want` (the first on
/// ties), as `(start, length)`.
///
/// The loop state is one `Scan` value updated by `scan_step`: Aeneas cannot
/// find a loop invariant when several `Option`s or flags change inside the
/// loop body.
fn scan_window(rs: &Vec<Region>, want: u8) -> Option<(u64, u64)> {
    let mut st = Scan { has_best: false, best_start: 0, best_span: 0, has_cur: false, cur_start: 0, cur_end: 0 };
    let mut i: usize = 0;
    while i < rs.len() {
        st = scan_step(st, rs[i], want);
        i += 1;
    }
    let st = scan_close(st);
    if st.has_best { Some((st.best_start, st.best_span)) } else { None }
}

/// Whether `rs` is a valid table for the window `[base, base + size)`.
fn valid_layout(rs: &Vec<Region>, base: u64, size: u64) -> bool {
    if base > u64::MAX - size {
        return false;
    }
    let limit = base + size;
    let mut previous_start = base;
    let mut previous_end = base;
    let mut i: usize = 0;
    while i < rs.len() {
        let r = rs[i];
        if r.start < previous_start || r.end < r.start || r.end > limit {
            return false;
        }
        if r.start < r.end {
            if r.start < previous_end {
                return false;
            }
            previous_end = r.end;
        }
        previous_start = r.start;
        i += 1;
    }
    true
}

/// The guest memory map: regions in the window `[base, limit)`.
pub(crate) struct RegionTable {
    base: u64,
    limit: u64,
    regions: Vec<Region>,
    generation: u64,
}

impl RegionTable {
    /// An empty table for `[base, base + size)`, or `None` if that overflows.
    pub(crate) fn new(base: u64, size: usize) -> Option<Self> {
        if base > u64::MAX - size as u64 {
            return None;
        }
        Some(RegionTable { base, limit: base + size as u64, regions: Vec::new(), generation: 0 })
    }

    /// A table with the regions `rs` for `[base, base + size)` if they form
    /// a valid layout.
    pub(crate) fn from_layout(base: u64, size: usize, rs: Vec<Region>, generation: u64) -> Option<Self> {
        if !valid_layout(&rs, base, size as u64) {
            return None;
        }
        Some(RegionTable { base, limit: base + size as u64, regions: rs, generation })
    }

    #[inline]
    pub(crate) fn base(&self) -> u64 {
        self.base
    }

    #[inline]
    pub(crate) fn limit(&self) -> u64 {
        self.limit
    }

    #[inline]
    pub(crate) fn generation(&self) -> u64 {
        self.generation
    }

    #[inline]
    pub(crate) fn regions(&self) -> &Vec<Region> {
        &self.regions
    }

    /// Check a guest access. A zero-length access is always denied.
    #[inline(always)]
    pub(crate) fn check_access(&self, addr: u64, len: u64, want: u8, hint: usize) -> Result<(usize, usize), AccessError> {
        if len == 0 {
            return Err(AccessError::Denied { have: 0 });
        }
        check_access(&self.regions, self.base, addr, len, want, hint)
    }

    pub(crate) fn is_executable(&self, addr: u64, len: u64) -> bool {
        is_executable(&self.regions, addr, len)
    }

    /// The window offset of `[addr, addr + len)` if every byte of it is
    /// mapped; otherwise the first unmapped byte.
    pub(crate) fn covered_offset(&self, addr: u64, len: u64) -> Result<usize, ProtectError> {
        if addr > u64::MAX - len {
            return Err(ProtectError::Overflow);
        }
        if len == 0 {
            if addr < self.base || addr > self.limit {
                return Err(ProtectError::Overflow);
            }
            return Ok((addr - self.base) as usize);
        }
        match check_covered(&self.regions, addr, addr + len) {
            Err(at) => Err(ProtectError::Unmapped { at }),
            Ok(()) => Ok((addr - self.base) as usize),
        }
    }

    /// The window offset of `[addr, addr + len)`, ignoring the map, or
    /// `None` if the range leaves the window or overflows.
    #[inline]
    pub(crate) fn window_offset(&self, addr: u64, len: u64) -> Option<usize> {
        if addr > u64::MAX - len || addr < self.base || addr + len > self.limit {
            return None;
        }
        Some((addr - self.base) as usize)
    }

    pub(crate) fn map(&mut self, addr: u64, len: u64, perm: u8) -> Result<(), MapError> {
        let mut rs = self.regions.clone();
        let r = map_region(&mut rs, self.base, self.limit, addr, len, perm);
        if r.is_ok() {
            *self = RegionTable { base: self.base, limit: self.limit, regions: rs, generation: self.generation.wrapping_add(1) };
        }
        r
    }

    /// Set the permissions of the region with exactly these bounds.
    pub(crate) fn protect(&mut self, addr: u64, len: u64, perm: u8) -> bool {
        // `addr + len` modulo 2^64, as `wrapping_add` computes it.
        let end = if addr > u64::MAX - len { len - (u64::MAX - addr) - 1 } else { addr + len };
        let mut i: usize = 0;
        while i < self.regions.len() {
            let r = self.regions[i];
            if r.start == addr && r.end == end {
                let mut rs = self.regions.clone();
                rs[i] = Region { start: r.start, end: r.end, perm };
                *self = RegionTable { base: self.base, limit: self.limit, regions: rs, generation: self.generation.wrapping_add(1) };
                return true;
            }
            i += 1;
        }
        false
    }

    pub(crate) fn protect_range(&mut self, addr: u64, len: u64, perm: u8) -> Result<(), ProtectError> {
        let mut rs = self.regions.clone();
        let r = protect_range_regions(&mut rs, addr, len, perm);
        if r.is_ok() && len > 0 {
            *self = RegionTable { base: self.base, limit: self.limit, regions: rs, generation: self.generation.wrapping_add(1) };
        }
        r
    }

    /// The native-engine spans: the longest run of adjacent regions granting
    /// read and write (stores), and granting read (loads).
    pub(crate) fn windows(&self) -> (Option<(u64, u64)>, Option<(u64, u64)>) {
        (scan_window(&self.regions, 3), scan_window(&self.regions, 1))
    }

    /// Replace the regions with `rs` if they form a valid layout for this
    /// window, bumping the generation.
    pub(crate) fn replace(&mut self, rs: Vec<Region>) -> bool {
        if !valid_layout(&rs, self.base, self.limit - self.base) {
            return false;
        }
        *self = RegionTable { base: self.base, limit: self.limit, regions: rs, generation: self.generation.wrapping_add(1) };
        true
    }
}
