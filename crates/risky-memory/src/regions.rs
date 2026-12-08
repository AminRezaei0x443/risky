//! The guest memory map, verified with [Verus](https://verus-lang.github.io/verus/guide/).
//!
//! [`RegionTable`] holds the mapped regions of a [`ContigArena`](crate::ContigArena)
//! window and makes every decision about them: which region contains an
//! address, whether an access is allowed, mapping, permission changes, and
//! the spans native engines access without a check. Its well-formedness
//! (regions inside the window, sorted by start, non-empty regions disjoint)
//! is a type invariant, so code outside this module can neither build nor
//! produce an invalid table. Each operation's specification is proved
//! against the code below; run `cargo verus verify -p risky-memory` (see
//! `tools/verus/README.md`). In a normal build the specifications and
//! proofs are erased and only the executable code remains.
//!
//! Permissions are the bits of [`Perm`](risky_core::Perm): read 1, write 2,
//! execute 4.
#![allow(unreachable_pub, unused_parens, clippy::all, clippy::pedantic)]

use vstd::prelude::*;

verus! {

/// Permission bits: read 1, write 2, execute 4.
pub open spec fn has_perm(have: u8, want: u8) -> bool {
    have & want == want
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Region {
    pub start: u64,
    pub end: u64,
    pub perm: u8,
}

pub open spec fn in_region(r: Region, a: int) -> bool {
    r.start <= a < r.end
}

pub open spec fn mapped(rs: Seq<Region>, a: int) -> bool {
    exists|i: int| 0 <= i < rs.len() && in_region(#[trigger] rs[i], a)
}

/// Regions lie in `[base, limit)`, are sorted by start, and non-empty
/// regions do not overlap.
pub open spec fn wf_regions(rs: Seq<Region>, base: u64, limit: u64) -> bool {
    &&& base <= limit
    &&& forall|i: int| 0 <= i < rs.len() ==> base <= #[trigger] rs[i].start <= rs[i].end <= limit
    &&& forall|i: int, j: int| 0 <= i < j < rs.len() ==> (#[trigger] rs[i]).start <= (#[trigger] rs[j]).start
    &&& forall|i: int, j: int|
        0 <= i < j < rs.len() && (#[trigger] rs[i]).start < rs[i].end && (#[trigger] rs[j]).start < rs[j].end
            ==> rs[i].end <= rs[j].start
}

/// At most one region contains any address.
pub proof fn lemma_unique(rs: Seq<Region>, base: u64, limit: u64, a: int, i: int, j: int)
    requires
        wf_regions(rs, base, limit),
        0 <= i < rs.len(),
        0 <= j < rs.len(),
        in_region(rs[i], a),
        in_region(rs[j], a),
    ensures
        i == j,
{
    if i < j {
        assert(rs[i].end <= rs[j].start);
    } else if j < i {
        assert(rs[j].end <= rs[i].start);
    }
}

/// The index and value of the region containing `addr`, trying `hint`
/// first.
#[inline(always)]
pub fn find(rs: &Vec<Region>, Ghost(base): Ghost<u64>, Ghost(limit): Ghost<u64>, addr: u64, hint: usize) -> (res: Option<(usize, Region)>)
    requires
        wf_regions(rs@, base, limit),
    ensures
        match res {
            Some((i, r)) => i < rs.len() && r == rs@[i as int] && in_region(r, addr as int),
            None => !mapped(rs@, addr as int),
        },
{
    if hint < rs.len() {
        let r = rs[hint];
        if r.start <= addr && addr < r.end {
            return Some((hint, r));
        }
    }
    let mut i: usize = 0;
    while i < rs.len()
        invariant
            i <= rs.len(),
            forall|k: int| 0 <= k < i ==> !in_region(#[trigger] rs@[k], addr as int),
        decreases rs.len() - i,
    {
        let r = rs[i];
        if r.start <= addr && addr < r.end {
            return Some((i, r));
        }
        i += 1;
    }
    None
}

pub enum AccessError {
    /// `addr + len` overflows.
    Overflow,
    /// Denied; `have` is the permission of the region containing `addr`,
    /// or 0 if it is unmapped.
    Denied { have: u8 },
}

/// Whether one region contains all of `[addr, addr + len)` and grants `want`.
pub open spec fn accessible(rs: Seq<Region>, addr: int, len: int, want: u8) -> bool {
    exists|i: int|
        0 <= i < rs.len() && (#[trigger] rs[i]).start <= addr && addr + len <= rs[i].end && has_perm(
            rs[i].perm,
            want,
        )
}

/// Check a guest access of `len >= 1` bytes. On success, returns the byte
/// offset of `addr` in the window and the index of its region.
#[inline(always)]
pub fn check_access(rs: &Vec<Region>, base: u64, Ghost(limit): Ghost<u64>, addr: u64, len: u64, want: u8, hint: usize)
    -> (res: Result<(usize, usize), AccessError>)
    requires
        wf_regions(rs@, base, limit),
        len >= 1,
        limit - base <= usize::MAX,
    ensures
        match res {
            Ok((off, idx)) => {
                &&& accessible(rs@, addr as int, len as int, want)
                &&& off == addr - base
                &&& off + len <= limit - base
                &&& idx < rs.len()
                &&& in_region(rs@[idx as int], addr as int)
            },
            Err(AccessError::Overflow) => addr + len > u64::MAX,
            Err(AccessError::Denied { have }) => {
                &&& addr + len <= u64::MAX
                &&& !accessible(rs@, addr as int, len as int, want)
                &&& have as int == if mapped(rs@, addr as int) { pa(rs@, addr as int) } else { 0 }
            },
        },
{
    if addr > u64::MAX - len {
        return Err(AccessError::Overflow);
    }
    let end = addr + len;
    match find(rs, Ghost(base), Ghost(limit), addr, hint) {
        None => {
            proof {
                lemma_pa_unmapped(rs@, addr as int);
                assert forall|i: int|
                    0 <= i < rs.len() && (#[trigger] rs@[i]).start <= addr && addr + len <= rs@[i].end
                        implies false by {
                    assert(in_region(rs@[i], addr as int));
                }
            }
            Err(AccessError::Denied { have: 0 })
        },
        Some((i, r)) => {
            if end > r.end || r.perm & want != want {
                proof {
                    lemma_pa_at(rs@, base, limit, addr as int, i as int);
                    assert forall|j: int|
                        0 <= j < rs.len() && (#[trigger] rs@[j]).start <= addr && addr + len <= rs@[j].end
                            && has_perm(rs@[j].perm, want) implies false by {
                        lemma_unique(rs@, base, limit, addr as int, i as int, j);
                    }
                }
                Err(AccessError::Denied { have: r.perm })
            } else {
                assert(r.perm & want == want);
                Ok(((addr - base) as usize, i))
            }
        },
    }
}

/// Whether one region contains all of `[addr, addr + len)` and grants X.
pub fn is_executable(rs: &Vec<Region>, Ghost(base): Ghost<u64>, Ghost(limit): Ghost<u64>, addr: u64, len: u64) -> (res: bool)
    requires
        wf_regions(rs@, base, limit),
    ensures
        res == (addr + len <= u64::MAX && accessible(rs@, addr as int, len as int, 4)),
{
    if addr > u64::MAX - len {
        return false;
    }
    let end = addr + len;
    let mut i: usize = 0;
    while i < rs.len()
        invariant
            i <= rs.len(),
            end == addr + len,
            forall|k: int|
                0 <= k < i ==> !((#[trigger] rs@[k]).start <= addr && addr + len <= rs@[k].end && has_perm(
                    rs@[k].perm,
                    4,
                )),
        decreases rs.len() - i,
    {
        let r = rs[i];
        if r.start <= addr && end <= r.end && r.perm & 4 == 4 {
            return true;
        }
        i += 1;
    }
    false
}

/// The permission of the region containing `a`, or -1 if `a` is unmapped.
pub open spec fn pa(rs: Seq<Region>, a: int) -> int {
    if mapped(rs, a) {
        rs[choose|i: int| 0 <= i < rs.len() && in_region(#[trigger] rs[i], a)].perm as int
    } else {
        -1
    }
}

pub proof fn lemma_pa_at(rs: Seq<Region>, base: u64, limit: u64, a: int, i: int)
    requires
        wf_regions(rs, base, limit),
        0 <= i < rs.len(),
        in_region(rs[i], a),
    ensures
        pa(rs, a) == rs[i].perm as int,
{
    let j = choose|j: int| 0 <= j < rs.len() && in_region(#[trigger] rs[j], a);
    lemma_unique(rs, base, limit, a, i, j);
}

pub proof fn lemma_pa_unmapped(rs: Seq<Region>, a: int)
    requires
        !mapped(rs, a),
    ensures
        pa(rs, a) == -1,
{
}

/// `Ok` if every byte of `[addr, end)` is mapped; otherwise the first
/// unmapped byte.
pub fn check_covered(rs: &Vec<Region>, Ghost(base): Ghost<u64>, Ghost(limit): Ghost<u64>, addr: u64, end: u64) -> (res: Result<(), u64>)
    requires
        wf_regions(rs@, base, limit),
        addr < end,
    ensures
        match res {
            Ok(()) => forall|a: int| addr <= a < end ==> mapped(rs@, a),
            Err(cur) => {
                &&& addr <= cur < end
                &&& !mapped(rs@, cur as int)
                &&& forall|a: int| addr <= a < cur ==> mapped(rs@, a)
            },
        },
{
    let mut cur = addr;
    let mut i: usize = 0;
    while i < rs.len()
        invariant
            i <= rs.len(),
            wf_regions(rs@, base, limit),
            addr <= cur < end,
            forall|a: int| addr <= a < cur ==> mapped(rs@, a),
            forall|k: int| 0 <= k < i ==> (#[trigger] rs@[k]).start == rs@[k].end || rs@[k].end <= cur,
        decreases rs.len() - i,
    {
        let r = rs[i];
        if r.end <= cur || r.start == r.end {
            i += 1;
            continue;
        }
        if r.start > cur {
            proof {
                assert forall|k: int| 0 <= k < rs.len() implies !in_region(#[trigger] rs@[k], cur as int) by {
                    if k >= i {
                        assert(rs@[i as int].start <= rs@[k].start);
                    }
                }
            }
            return Err(cur);
        }
        let ghost old_cur = cur;
        cur = r.end;
        proof {
            assert forall|a: int| addr <= a < cur implies mapped(rs@, a) by {
                if a >= old_cur {
                    assert(in_region(rs@[i as int], a));
                }
            }
        }
        if cur >= end {
            return Ok(());
        }
        i += 1;
    }
    proof {
        assert forall|k: int| 0 <= k < rs.len() implies !in_region(#[trigger] rs@[k], cur as int) by {}
    }
    Err(cur)
}

pub enum MapError {
    OutOfBounds,
    Overlap { have: u8 },
}

/// Add `[addr, addr + len)` with `perm`, keeping the table sorted.
pub fn map_region(rs: &mut Vec<Region>, base: u64, limit: u64, addr: u64, len: u64, perm: u8) -> (res: Result<(), MapError>)
    requires
        wf_regions(old(rs)@, base, limit),
    ensures
        wf_regions(final(rs)@, base, limit),
        match res {
            Ok(()) => {
                &&& base <= addr && addr + len <= limit
                &&& forall|a: int| #[trigger] pa(final(rs)@, a) == if addr <= a < addr + len { perm as int } else { pa(old(rs)@, a) }
            },
            Err(_) => final(rs)@ == old(rs)@,
        },
{
    if addr > u64::MAX - len {
        return Err(MapError::OutOfBounds);
    }
    let end = addr + len;
    if addr < base || end > limit {
        return Err(MapError::OutOfBounds);
    }
    let mut i: usize = 0;
    let mut pos: usize = 0;
    while i < rs.len()
        invariant
            i <= rs.len(),
            pos <= i,
            end == addr + len,
            wf_regions(rs@, base, limit),
            forall|k: int| 0 <= k < i ==> (#[trigger] rs@[k]).end <= addr || end <= rs@[k].start,
            forall|k: int| 0 <= k < pos ==> (#[trigger] rs@[k]).start <= addr,
            forall|k: int| pos <= k < i ==> (#[trigger] rs@[k]).start > addr,
        decreases rs.len() - i,
    {
        let r = rs[i];
        if addr < r.end && r.start < end {
            return Err(MapError::Overlap { have: r.perm });
        }
        if r.start <= addr {
            pos = i + 1;
        }
        i += 1;
    }
    let ghost old_rs = rs@;
    let new_r = Region { start: addr, end, perm };
    rs.insert(pos, new_r);
    proof {
        assert(rs@ == old_rs.insert(pos as int, new_r));
        assert forall|a: int| #[trigger] pa(rs@, a) == if addr <= a < end { perm as int } else { pa(old_rs, a) } by {
            if addr <= a < end {
                lemma_pa_at(rs@, base, limit, a, pos as int);
            } else if mapped(old_rs, a) {
                let k = choose|k: int| 0 <= k < old_rs.len() && in_region(#[trigger] old_rs[k], a);
                lemma_pa_at(old_rs, base, limit, a, k);
                let k2 = if k < pos { k } else { k + 1 };
                assert(rs@[k2] == old_rs[k]);
                lemma_pa_at(rs@, base, limit, a, k2);
            } else {
                assert forall|k: int| 0 <= k < rs@.len() implies !in_region(#[trigger] rs@[k], a) by {
                    if k < pos {
                        assert(rs@[k] == old_rs[k]);
                    } else if k > pos {
                        assert(rs@[k] == old_rs[k - 1]);
                    }
                }
            }
        }
    }
    Ok(())
}

pub open spec fn nonempty_all(rs: Seq<Region>) -> bool {
    forall|j: int| 0 <= j < rs.len() ==> (#[trigger] rs[j]).start < rs[j].end
}

/// Append `r` to `out`, merging it into the last region when they are
/// adjacent with equal permissions. Empty regions are dropped.
fn push_merge(out: &mut Vec<Region>, Ghost(base): Ghost<u64>, Ghost(limit): Ghost<u64>, r: Region)
    requires
        wf_regions(old(out)@, base, limit),
        nonempty_all(old(out)@),
        base <= r.start <= r.end <= limit,
        forall|j: int| 0 <= j < old(out)@.len() ==> (#[trigger] old(out)@[j]).end <= r.start,
    ensures
        wf_regions(final(out)@, base, limit),
        nonempty_all(final(out)@),
        forall|j: int| 0 <= j < final(out)@.len() ==> (#[trigger] final(out)@[j]).end <= r.end || (r.start == r.end && final(out)@[j].end <= r.start),
        forall|a: int| #[trigger] pa(final(out)@, a) == if in_region(r, a) { r.perm as int } else { pa(old(out)@, a) },
{
    if r.start == r.end {
        proof {
            assert forall|a: int| #[trigger] pa(out@, a) == if in_region(r, a) { r.perm as int } else { pa(old(out)@, a) } by {}
        }
        return;
    }
    let n = out.len();
    let ghost o = out@;
    if n > 0 && out[n - 1].end == r.start && out[n - 1].perm == r.perm {
        let last = out[n - 1];
        let merged = Region { start: last.start, end: r.end, perm: r.perm };
        out.set(n - 1, merged);
        proof {
            assert(out@ == o.update(n - 1, merged));
            assert forall|a: int| #[trigger] pa(out@, a) == if in_region(r, a) { r.perm as int } else { pa(o, a) } by {
                if in_region(merged, a) {
                    lemma_pa_at(out@, base, limit, a, n - 1);
                    if !in_region(r, a) {
                        lemma_pa_at(o, base, limit, a, n - 1);
                    }
                } else if mapped(o, a) {
                    let k = choose|k: int| 0 <= k < o.len() && in_region(#[trigger] o[k], a);
                    lemma_pa_at(o, base, limit, a, k);
                    assert(k != n - 1);
                    lemma_pa_at(out@, base, limit, a, k);
                } else {
                    assert forall|k: int| 0 <= k < out@.len() implies !in_region(#[trigger] out@[k], a) by {
                        if k != n - 1 {
                            assert(out@[k] == o[k]);
                        }
                    }
                }
            }
        }
    } else {
        out.push(r);
        proof {
            assert(out@ == o.push(r));
            assert forall|a: int| #[trigger] pa(out@, a) == if in_region(r, a) { r.perm as int } else { pa(o, a) } by {
                if in_region(r, a) {
                    lemma_pa_at(out@, base, limit, a, n as int);
                } else if mapped(o, a) {
                    let k = choose|k: int| 0 <= k < o.len() && in_region(#[trigger] o[k], a);
                    lemma_pa_at(o, base, limit, a, k);
                    lemma_pa_at(out@, base, limit, a, k);
                } else {
                    assert forall|k: int| 0 <= k < out@.len() implies !in_region(#[trigger] out@[k], a) by {
                        if k < n {
                            assert(out@[k] == o[k]);
                        }
                    }
                }
            }
        }
    }
}

pub const MAX_REGIONS: usize = 65_536;

/// `a + b` modulo 2^64.
pub open spec fn wrapped_add(a: u64, b: u64) -> u64 {
    if a + b > u64::MAX { (a + b - 0x1_0000_0000_0000_0000) as u64 } else { (a + b) as u64 }
}

pub enum ProtectError {
    /// `addr + len` overflows.
    Overflow,
    /// The byte at `at` is unmapped.
    Unmapped { at: u64 },
    /// The result would need more than `MAX_REGIONS` regions.
    TooMany,
}

/// Whether one of the first `i` regions contains `a`.
pub open spec fn mapped_prefix(rs: Seq<Region>, i: int, a: int) -> bool {
    exists|k: int| 0 <= k < i && in_region(#[trigger] rs[k], a)
}

/// The permission `protect_range` gives `a`.
pub open spec fn protected(rs: Seq<Region>, addr: int, end: int, perm: u8, a: int) -> int {
    if addr <= a < end && pa(rs, a) != -1 { perm as int } else { pa(rs, a) }
}

/// Give every byte of `[addr, addr + len)` the permission `perm`, as
/// `mprotect` does, splitting and merging regions.
pub fn protect_range_regions(rs: &mut Vec<Region>, Ghost(base): Ghost<u64>, Ghost(limit): Ghost<u64>, addr: u64, len: u64, perm: u8)
    -> (res: Result<(), ProtectError>)
    requires
        wf_regions(old(rs)@, base, limit),
    ensures
        wf_regions(final(rs)@, base, limit),
        match res {
            Ok(()) => {
                &&& forall|a: int| addr <= a < addr + len ==> mapped(old(rs)@, a)
                &&& forall|a: int| #[trigger] pa(final(rs)@, a) == if addr <= a < addr + len { perm as int } else { pa(old(rs)@, a) }
            },
            Err(ProtectError::Overflow) => final(rs)@ == old(rs)@ && addr + len > u64::MAX,
            Err(ProtectError::Unmapped { at }) => {
                &&& final(rs)@ == old(rs)@
                &&& addr <= at < addr + len
                &&& !mapped(old(rs)@, at as int)
            },
            Err(ProtectError::TooMany) => final(rs)@ == old(rs)@,
        },
{
    if len == 0 {
        return Ok(());
    }
    if addr > u64::MAX - len {
        return Err(ProtectError::Overflow);
    }
    let end = addr + len;
    match check_covered(rs, Ghost(base), Ghost(limit), addr, end) {
        Err(at) => return Err(ProtectError::Unmapped { at }),
        Ok(()) => {},
    }
    let mut out: Vec<Region> = Vec::new();
    let mut i: usize = 0;
    while i < rs.len()
        invariant
            i <= rs.len(),
            end == addr + len,
            wf_regions(rs@, base, limit),
            wf_regions(out@, base, limit),
            nonempty_all(out@),
            forall|j: int, k: int|
                0 <= j < out@.len() && i <= k < rs@.len() && rs@[k].start < rs@[k].end
                    ==> (#[trigger] out@[j]).end <= (#[trigger] rs@[k]).start,
            forall|a: int| #[trigger] pa(out@, a) == if mapped_prefix(rs@, i as int, a) {
                protected(rs@, addr as int, end as int, perm, a)
            } else {
                -1
            },
        decreases rs.len() - i,
    {
        let r = rs[i];
        let ghost o = out@;
        if r.start == r.end {
            proof {
                assert forall|a: int| #[trigger] mapped_prefix(rs@, i + 1, a) == mapped_prefix(rs@, i as int, a) by {
                    if mapped_prefix(rs@, i + 1, a) {
                        let k = choose|k: int| 0 <= k < i + 1 && in_region(#[trigger] rs@[k], a);
                        if k == i { assert(false); }
                    }
                }
            }
            i += 1;
            continue;
        }
        if r.end <= addr || r.start >= end || r.perm == perm {
            push_merge(&mut out, Ghost(base), Ghost(limit), r);
        } else {
            if r.start < addr {
                push_merge(&mut out, Ghost(base), Ghost(limit), Region { start: r.start, end: addr, perm: r.perm });
            }
            let mid_start = if r.start > addr { r.start } else { addr };
            let mid_end = if r.end < end { r.end } else { end };
            push_merge(&mut out, Ghost(base), Ghost(limit), Region { start: mid_start, end: mid_end, perm });
            if r.end > end {
                push_merge(&mut out, Ghost(base), Ghost(limit), Region { start: end, end: r.end, perm: r.perm });
            }
        }
        proof {
            assert forall|a: int| #[trigger] pa(out@, a) == if mapped_prefix(rs@, i + 1, a) {
                protected(rs@, addr as int, end as int, perm, a)
            } else {
                -1
            } by {
                if in_region(r, a) {
                    lemma_pa_at(rs@, base, limit, a, i as int);
                    assert(mapped_prefix(rs@, i + 1, a));
                } else {
                    assert(mapped_prefix(rs@, i + 1, a) == mapped_prefix(rs@, i as int, a)) by {
                        if mapped_prefix(rs@, i + 1, a) {
                            let k = choose|k: int| 0 <= k < i + 1 && in_region(#[trigger] rs@[k], a);
                            assert(k != i);
                        }
                    }
                }
            }
            assert forall|j: int, k: int|
                0 <= j < out@.len() && i + 1 <= k < rs@.len() && rs@[k].start < rs@[k].end
                    implies (#[trigger] out@[j]).end <= (#[trigger] rs@[k]).start by {
                assert(rs@[i as int].end <= rs@[k].start);
            }
        }
        i += 1;
    }
    if out.len() > MAX_REGIONS {
        return Err(ProtectError::TooMany);
    }
    proof {
        assert forall|a: int| #[trigger] pa(out@, a) == if addr <= a < end { perm as int } else { pa(rs@, a) } by {
            if mapped(rs@, a) {
                let k = choose|k: int| 0 <= k < rs@.len() && in_region(#[trigger] rs@[k], a);
                assert(mapped_prefix(rs@, rs@.len() as int, a));
                lemma_pa_at(rs@, base, limit, a, k);
            } else {
                assert(!mapped_prefix(rs@, rs@.len() as int, a));
            }
        }
    }
    *rs = out;
    Ok(())
}

/// Some region contains `a` and grants `want`.
pub open spec fn granted(rs: Seq<Region>, a: int, want: u8) -> bool {
    exists|i: int| 0 <= i < rs.len() && in_region(#[trigger] rs[i], a) && has_perm(rs[i].perm, want)
}

/// Every byte of `[s, e)` is inside the window and granted `want`.
pub open spec fn window_ok(rs: Seq<Region>, base: u64, limit: u64, s: int, e: int, want: u8) -> bool {
    &&& base <= s <= e <= limit
    &&& forall|a: int| s <= a < e ==> #[trigger] granted(rs, a, want)
}

/// The longest run of adjacent regions that all grant `want` (the first on
/// ties), as `(start, length)`.
pub fn scan_window(rs: &Vec<Region>, Ghost(base): Ghost<u64>, Ghost(limit): Ghost<u64>, want: u8) -> (res: Option<(u64, u64)>)
    requires
        wf_regions(rs@, base, limit),
    ensures
        match res {
            Some((s, span)) => window_ok(rs@, base, limit, s as int, s + span, want),
            None => true,
        },
{
    let mut best: Option<(u64, u64)> = None;
    let mut cur: Option<(u64, u64)> = None;
    let mut i: usize = 0;
    while i < rs.len()
        invariant
            i <= rs.len(),
            wf_regions(rs@, base, limit),
            match best {
                Some((s, span)) => window_ok(rs@, base, limit, s as int, s + span, want),
                None => true,
            },
            match cur {
                Some((s, e)) => window_ok(rs@, base, limit, s as int, e as int, want),
                None => true,
            },
        decreases rs.len() - i,
    {
        let r = rs[i];
        if r.perm & want == want {
            proof {
                assert forall|a: int| r.start <= a < r.end implies #[trigger] granted(rs@, a, want) by {
                    assert(in_region(rs@[i as int], a));
                }
            }
            match cur {
                Some((s, e)) => {
                    if e == r.start {
                        cur = Some((s, r.end));
                    } else {
                        best = better(best, s, e);
                        cur = Some((r.start, r.end));
                    }
                },
                None => {
                    cur = Some((r.start, r.end));
                },
            }
        } else {
            match cur {
                Some((s, e)) => {
                    best = better(best, s, e);
                    cur = None;
                },
                None => {},
            }
        }
        i += 1;
    }
    match cur {
        Some((s, e)) => better(best, s, e),
        None => best,
    }
}

/// `best`, or the run `[s, e)` if it is longer.
fn better(best: Option<(u64, u64)>, s: u64, e: u64) -> (res: Option<(u64, u64)>)
    requires
        s <= e,
    ensures
        res == best || res == Some((s, (e - s) as u64)),
{
    match best {
        Some((_, span)) => if e - s > span { Some((s, e - s)) } else { best },
        None => Some((s, e - s)),
    }
}

/// Whether `rs` is a valid table for the window `[base, base + size)`;
/// the check snapshots get.
pub fn valid_layout(rs: &Vec<Region>, base: u64, size: u64) -> (res: bool)
    ensures
        res ==> base + size <= u64::MAX && wf_regions(rs@, base, (base + size) as u64),
{
    if base > u64::MAX - size {
        return false;
    }
    let limit = base + size;
    let mut previous_start = base;
    let mut previous_end = base;
    let mut i: usize = 0;
    while i < rs.len()
        invariant
            i <= rs.len(),
            limit == base + size,
            base <= previous_start,
            base <= previous_end,
            wf_regions(rs@.take(i as int), base, limit),
            forall|k: int| 0 <= k < i ==> (#[trigger] rs@[k]).start <= previous_start,
            forall|k: int| 0 <= k < i && rs@[k].start < rs@[k].end ==> (#[trigger] rs@[k]).end <= previous_end,
        decreases rs.len() - i,
    {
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
        proof {
            let t = rs@.take(i + 1);
            assert forall|k: int| 0 <= k < i + 1 implies base <= #[trigger] t[k].start <= t[k].end <= limit by {}
            assert forall|j: int, k: int| 0 <= j < k < i + 1 implies (#[trigger] t[j]).start <= (#[trigger] t[k]).start by {}
            assert forall|j: int, k: int|
                0 <= j < k < i + 1 && (#[trigger] t[j]).start < t[j].end && (#[trigger] t[k]).start < t[k].end
                    implies t[j].end <= t[k].start by {}
        }
        i += 1;
    }
    proof {
        assert(rs@.take(rs@.len() as int) == rs@);
    }
    true
}

/// The guest memory map: regions in the window `[base, limit)`. The type
/// invariant (well-formedness) holds for every value, so code outside this
/// module cannot construct or produce an invalid table.
pub struct RegionTable {
    base: u64,
    limit: u64,
    regions: Vec<Region>,
    generation: u64,
}

impl RegionTable {
    #[verifier::type_invariant]
    spec fn inv(&self) -> bool {
        &&& wf_regions(self.regions@, self.base, self.limit)
        &&& self.limit - self.base <= usize::MAX
    }

    pub closed spec fn rs(&self) -> Seq<Region> {
        self.regions@
    }

    pub closed spec fn lo(&self) -> u64 {
        self.base
    }

    pub closed spec fn hi(&self) -> u64 {
        self.limit
    }

    pub closed spec fn generation_spec(&self) -> u64 {
        self.generation
    }

    /// An empty table for `[base, base + size)`, or `None` if that overflows.
    pub fn new(base: u64, size: usize) -> (res: Option<Self>)
        ensures
            match res {
                Some(t) => t.lo() == base && t.hi() == base + size && t.rs().len() == 0 && t.generation_spec() == 0,
                None => base + size > u64::MAX,
            },
    {
        if base > u64::MAX - size as u64 {
            return None;
        }
        Some(RegionTable { base, limit: base + size as u64, regions: Vec::new(), generation: 0 })
    }

    /// A table with `regions` for `[base, base + size)` if they form a valid
    /// layout (see `valid_layout`).
    pub fn from_layout(base: u64, size: usize, regions: Vec<Region>, generation: u64) -> (res: Option<Self>)
        ensures
            match res {
                Some(t) => t.lo() == base && t.hi() == base + size && t.rs() == regions@ && t.generation_spec() == generation,
                None => true,
            },
    {
        if !valid_layout(&regions, base, size as u64) {
            return None;
        }
        Some(RegionTable { base, limit: base + size as u64, regions, generation })
    }

    #[inline]
    pub fn base(&self) -> (r: u64)
        ensures r == self.lo(),
    {
        self.base
    }

    #[inline]
    pub fn limit(&self) -> (r: u64)
        ensures r == self.hi(),
    {
        self.limit
    }

    #[inline]
    pub fn generation(&self) -> (r: u64)
        ensures r == self.generation_spec(),
    {
        self.generation
    }

    #[inline]
    pub fn regions(&self) -> (r: &Vec<Region>)
        ensures r@ == self.rs(),
    {
        &self.regions
    }

    /// Check a guest access; see `check_access`. A zero-length access is
    /// always denied.
    #[inline(always)]
    pub fn check_access(&self, addr: u64, len: u64, want: u8, hint: usize) -> (res: Result<(usize, usize), AccessError>)
        ensures
            match res {
                Ok((off, idx)) => {
                    &&& accessible(self.rs(), addr as int, len as int, want)
                    &&& off == addr - self.lo()
                    &&& off + len <= self.hi() - self.lo()
                    &&& idx < self.rs().len()
                    &&& in_region(self.rs()[idx as int], addr as int)
                },
                Err(AccessError::Overflow) => addr + len > u64::MAX,
                Err(AccessError::Denied { have }) => len == 0 || {
                    &&& addr + len <= u64::MAX
                    &&& !accessible(self.rs(), addr as int, len as int, want)
                    &&& have as int == if mapped(self.rs(), addr as int) { pa(self.rs(), addr as int) } else { 0 }
                },
            },
    {
        proof { use_type_invariant(self); }
        if len == 0 {
            return Err(AccessError::Denied { have: 0 });
        }
        check_access(&self.regions, self.base, Ghost(self.limit), addr, len, want, hint)
    }

    pub fn is_executable(&self, addr: u64, len: u64) -> (res: bool)
        ensures
            res == (addr + len <= u64::MAX && accessible(self.rs(), addr as int, len as int, 4)),
    {
        proof { use_type_invariant(self); }
        is_executable(&self.regions, Ghost(self.base), Ghost(self.limit), addr, len)
    }

    /// The window offset of `[addr, addr + len)` if every byte of it is
    /// mapped; otherwise the first unmapped byte.
    pub fn covered_offset(&self, addr: u64, len: u64) -> (res: Result<usize, ProtectError>)
        ensures
            match res {
                Ok(off) => {
                    &&& off == addr - self.lo()
                    &&& off + len <= self.hi() - self.lo()
                    &&& forall|a: int| addr <= a < addr + len ==> mapped(self.rs(), a)
                },
                Err(ProtectError::Overflow) => addr + len > u64::MAX || (len == 0 && (addr < self.lo() || addr > self.hi())),
                Err(ProtectError::Unmapped { at }) => addr <= at < addr + len && !mapped(self.rs(), at as int),
                Err(ProtectError::TooMany) => false,
            },
    {
        proof { use_type_invariant(self); }
        if addr > u64::MAX - len {
            return Err(ProtectError::Overflow);
        }
        if len == 0 {
            if addr < self.base || addr > self.limit {
                return Err(ProtectError::Overflow);
            }
            return Ok((addr - self.base) as usize);
        }
        match check_covered(&self.regions, Ghost(self.base), Ghost(self.limit), addr, addr + len) {
            Err(at) => Err(ProtectError::Unmapped { at }),
            Ok(()) => {
                proof {
                    assert(mapped(self.regions@, addr as int));
                    assert(mapped(self.regions@, addr + len - 1));
                }
                Ok((addr - self.base) as usize)
            },
        }
    }

    /// The window offset of `[addr, addr + len)`, ignoring the map, or
    /// `None` if the range leaves the window or overflows.
    #[inline]
    pub fn window_offset(&self, addr: u64, len: u64) -> (res: Option<usize>)
        ensures
            match res {
                Some(off) => off == addr - self.lo() && self.lo() <= addr && addr + len <= self.hi(),
                None => addr + len > u64::MAX || addr < self.lo() || addr + len > self.hi(),
            },
    {
        proof { use_type_invariant(self); }
        if addr > u64::MAX - len || addr < self.base || addr + len > self.limit {
            return None;
        }
        Some((addr - self.base) as usize)
    }

    pub fn map(&mut self, addr: u64, len: u64, perm: u8) -> (res: Result<(), MapError>)
        ensures
            final(self).lo() == old(self).lo() && final(self).hi() == old(self).hi(),
            match res {
                Ok(()) => {
                    &&& final(self).generation_spec() != old(self).generation_spec()
                    &&& forall|a: int| #[trigger] pa(final(self).rs(), a) == if addr <= a < addr + len { perm as int } else { pa(old(self).rs(), a) }
                },
                Err(_) => final(self).rs() == old(self).rs() && final(self).generation_spec() == old(self).generation_spec(),
            },
    {
        proof { use_type_invariant(&*self); }
        let mut rs = self.regions.clone();
        proof { assert(rs@ == self.regions@); }
        let r = map_region(&mut rs, self.base, self.limit, addr, len, perm);
        if r.is_ok() {
            *self = RegionTable { base: self.base, limit: self.limit, regions: rs, generation: self.generation.wrapping_add(1) };
        }
        r
    }

    /// Set the permissions of the region with exactly these bounds.
    pub fn protect(&mut self, addr: u64, len: u64, perm: u8) -> (res: bool)
        ensures
            final(self).lo() == old(self).lo() && final(self).hi() == old(self).hi(),
            res ==> final(self).generation_spec() != old(self).generation_spec() && exists|i: int|
                0 <= i < old(self).rs().len() && (#[trigger] old(self).rs()[i]).start == addr
                    && old(self).rs()[i].end == wrapped_add(addr, len)
                    && final(self).rs() == old(self).rs().update(i, Region { perm, ..old(self).rs()[i] }),
            !res ==> final(self).rs() == old(self).rs() && final(self).generation_spec() == old(self).generation_spec(),
    {
        proof { use_type_invariant(&*self); }
        // `addr + len` modulo 2^64, as `wrapping_add` computes it.
        let end = if addr > u64::MAX - len { len - (u64::MAX - addr) - 1 } else { addr + len };
        assert(end == wrapped_add(addr, len));
        let mut i: usize = 0;
        while i < self.regions.len()
            invariant
                i <= self.regions@.len(),
                self.regions@ == old(self).regions@,
                wf_regions(self.regions@, self.base, self.limit),
                self.limit - self.base <= usize::MAX,
                end == wrapped_add(addr, len),
                self.generation == old(self).generation,
                self.base == old(self).base,
                self.limit == old(self).limit,
            decreases self.regions@.len() - i,
        {
            let r = self.regions[i];
            if r.start == addr && r.end == end {
                let ghost before = self.regions@;
                let mut rs = self.regions.clone();
                rs.set(i, Region { start: r.start, end: r.end, perm });
                proof {
                    assert(rs@ == before.update(i as int, Region { perm, ..before[i as int] }));
                    assert forall|j: int, k: int| 0 <= j < k < rs@.len() && (#[trigger] rs@[j]).start < rs@[j].end && (#[trigger] rs@[k]).start < rs@[k].end implies rs@[j].end <= rs@[k].start by {
                        assert(before[j].start == rs@[j].start && before[j].end == rs@[j].end);
                        assert(before[k].start == rs@[k].start && before[k].end == rs@[k].end);
                    }
                    assert forall|j: int, k: int| 0 <= j < k < rs@.len() implies (#[trigger] rs@[j]).start <= (#[trigger] rs@[k]).start by {
                        assert(before[j].start == rs@[j].start && before[k].start == rs@[k].start);
                    }
                    assert forall|j: int| 0 <= j < rs@.len() implies self.base <= #[trigger] rs@[j].start <= rs@[j].end <= self.limit by {
                        assert(before[j].start == rs@[j].start && before[j].end == rs@[j].end);
                    }
                }
                *self = RegionTable { base: self.base, limit: self.limit, regions: rs, generation: self.generation.wrapping_add(1) };
                proof {
                    assert(old(self).rs()[i as int].start == addr);
                    assert(old(self).rs()[i as int].end == end);
                    assert(self.rs() == old(self).rs().update(i as int, Region { perm, ..old(self).rs()[i as int] }));
                }
                return true;
            }
            i += 1;
        }
        false
    }

    pub fn protect_range(&mut self, addr: u64, len: u64, perm: u8) -> (res: Result<(), ProtectError>)
        ensures
            final(self).lo() == old(self).lo() && final(self).hi() == old(self).hi(),
            match res {
                Ok(()) => {
                    &&& len > 0 ==> final(self).generation_spec() != old(self).generation_spec()
                    &&& forall|a: int| addr <= a < addr + len ==> mapped(old(self).rs(), a)
                    &&& forall|a: int| #[trigger] pa(final(self).rs(), a) == if addr <= a < addr + len { perm as int } else { pa(old(self).rs(), a) }
                },
                Err(ProtectError::Overflow) => final(self).rs() == old(self).rs() && final(self).generation_spec() == old(self).generation_spec() && addr + len > u64::MAX,
                Err(ProtectError::Unmapped { at }) => {
                    &&& final(self).rs() == old(self).rs() && final(self).generation_spec() == old(self).generation_spec()
                    &&& addr <= at < addr + len
                    &&& !mapped(old(self).rs(), at as int)
                },
                Err(ProtectError::TooMany) => final(self).rs() == old(self).rs() && final(self).generation_spec() == old(self).generation_spec(),
            },
    {
        proof { use_type_invariant(&*self); }
        let mut rs = self.regions.clone();
        proof { assert(rs@ == self.regions@); }
        let r = protect_range_regions(&mut rs, Ghost(self.base), Ghost(self.limit), addr, len, perm);
        if r.is_ok() && len > 0 {
            *self = RegionTable { base: self.base, limit: self.limit, regions: rs, generation: self.generation.wrapping_add(1) };
        }
        r
    }

    /// The JIT windows: the longest run of adjacent regions granting read
    /// and write (stores), and granting read (loads).
    pub fn windows(&self) -> (res: (Option<(u64, u64)>, Option<(u64, u64)>))
        ensures
            match res.0 {
                Some((s, span)) => window_ok(self.rs(), self.lo(), self.hi(), s as int, s + span, 3),
                None => true,
            },
            match res.1 {
                Some((s, span)) => window_ok(self.rs(), self.lo(), self.hi(), s as int, s + span, 1),
                None => true,
            },
    {
        proof { use_type_invariant(self); }
        (
            scan_window(&self.regions, Ghost(self.base), Ghost(self.limit), 3),
            scan_window(&self.regions, Ghost(self.base), Ghost(self.limit), 1),
        )
    }

    /// Replace the regions with `regions` if they form a valid layout for
    /// this window, bumping the generation.
    pub fn replace(&mut self, regions: Vec<Region>) -> (res: bool)
        ensures
            final(self).lo() == old(self).lo() && final(self).hi() == old(self).hi(),
            res ==> final(self).rs() == regions@ && final(self).generation_spec() != old(self).generation_spec(),
            !res ==> final(self).rs() == old(self).rs() && final(self).generation_spec() == old(self).generation_spec(),
    {
        proof { use_type_invariant(&*self); }
        if !valid_layout(&regions, self.base, (self.limit - self.base) as u64) {
            return false;
        }
        *self = RegionTable { base: self.base, limit: self.limit, regions, generation: self.generation.wrapping_add(1) };
        true
    }
}

} // verus!

impl core::fmt::Debug for Region {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "{:#x}..{:#x} {:03b}", self.start, self.end, self.perm)
    }
}

impl core::fmt::Debug for RegionTable {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("RegionTable")
            .field("base", &self.base)
            .field("limit", &self.limit)
            .field("regions", &self.regions)
            .field("generation", &self.generation)
            .finish()
    }
}
