//! M30 — host policy engine + capability drift.
//!
//! A capsule *declares* a [`ManifestSpec`]; the host *decides* a [`Policy`]
//! (its grant ceiling). The effective grant is `manifest ∩ policy`: the host
//! can only ever **narrow**, never widen. [`Policy::restrict`] computes it, and
//! the whole thing rests on [`subsumes`], the capability-subsumption relation
//! (the capsule-grammar analogue of the runtime's M13.8 scope checks).
//!
//! [`manifest_diff`] reports capability drift between two capsule versions — the
//! review artifact that gates an upgrade.

use crate::{CapSpec, FileOpsSpec, ManifestSpec, NetSpec, PathSpec, RangeSpec, RngSpec};

// -------------------------------------------------------------------------
// Subsumption primitives (sound, not necessarily complete — when coverage
// can't be proven we DON'T grant).
// -------------------------------------------------------------------------

/// Does policy path `sup` cover requested path `sub`?
#[must_use]
pub fn path_covers(sup: &PathSpec, sub: &PathSpec) -> bool {
    match (sup, sub) {
        (PathSpec::Exact(a), PathSpec::Exact(b)) => a == b,
        (PathSpec::Prefix(a), PathSpec::Exact(b)) => b.starts_with(a),
        (PathSpec::Prefix(a), PathSpec::Prefix(b)) => b.starts_with(a),
        (PathSpec::Prefix(a), PathSpec::Glob(b)) => b.starts_with(a),
        (PathSpec::Glob(a), PathSpec::Glob(b)) => a == b,
        _ => false,
    }
}

/// Are file ops `sub` a subset of `sup`?
#[must_use]
pub fn ops_subset(sup: FileOpsSpec, sub: FileOpsSpec) -> bool {
    (!sub.read || sup.read) && (!sub.write || sup.write) && (!sub.stat || sup.stat)
}

fn ops_intersect(a: FileOpsSpec, b: FileOpsSpec) -> FileOpsSpec {
    FileOpsSpec { read: a.read && b.read, write: a.write && b.write, stat: a.stat && b.stat }
}

fn ops_any(o: FileOpsSpec) -> bool {
    o.read || o.write || o.stat
}

/// Does range `sup` contain range `sub`? An empty `sub` is trivially contained.
#[must_use]
pub fn range_contains(sup: &RangeSpec, sub: &RangeSpec) -> bool {
    sub.start >= sub.end || (sub.start >= sup.start && sub.end <= sup.end)
}

fn range_intersect(a: &RangeSpec, b: &RangeSpec) -> RangeSpec {
    RangeSpec { start: a.start.max(b.start), end: a.end.min(b.end) }
}

fn range_empty(r: &RangeSpec) -> bool {
    r.start >= r.end
}

fn net_covers(sup: &NetSpec, sub: &NetSpec) -> bool {
    (sup.host == "*" || sup.host == sub.host) && (sup.port == 0 || sup.port == sub.port)
}

/// Treat `0` as "unlimited"; the tighter of two cycle budgets.
fn cycles_min(a: u64, b: u64) -> u64 {
    let am = if a == 0 { u64::MAX } else { a };
    let bm = if b == 0 { u64::MAX } else { b };
    let m = am.min(bm);
    if m == u64::MAX { 0 } else { m }
}

fn cycles_le(sub: u64, sup: u64) -> bool {
    // With 0 = unlimited: sup unlimited covers anything; sub unlimited only
    // covered by sup unlimited.
    match (sub, sup) {
        (_, 0) => true,
        (0, _) => false,
        (a, b) => a <= b,
    }
}

/// Does `sup` grant everything `sub` grants (same cap kind)? Returns `false`
/// for mismatched kinds.
#[must_use]
pub fn subsumes(sup: &CapSpec, sub: &CapSpec) -> bool {
    match (sup, sub) {
        (CapSpec::Mem { read: sr, write: sw }, CapSpec::Mem { read: br, write: bw }) => {
            range_contains(sr, br) && range_contains(sw, bw)
        }
        (CapSpec::File { paths: sp, ops: so }, CapSpec::File { paths: bp, ops: bo }) => {
            ops_subset(*so, *bo) && bp.iter().all(|p| sp.iter().any(|q| path_covers(q, p)))
        }
        (
            CapSpec::Net { dial: sd, listen: sl },
            CapSpec::Net { dial: bd, listen: bl },
        ) => {
            bd.iter().all(|d| sd.iter().any(|s| net_covers(s, d)))
                && bl.iter().all(|p| sl.contains(p))
        }
        (CapSpec::Spawn { children: sc }, CapSpec::Spawn { children: bc }) => {
            bc.iter().all(|c| sc.contains(c))
        }
        (CapSpec::Time { resolution_ns: s }, CapSpec::Time { resolution_ns: b }) => b >= s,
        (CapSpec::Rng { source: s }, CapSpec::Rng { source: b }) => match s {
            RngSpec::HostEntropy => true,
            RngSpec::Seed(x) => matches!(b, RngSpec::Seed(y) if y == x),
        },
        (CapSpec::Cycles { max: s }, CapSpec::Cycles { max: b }) => cycles_le(*b, *s),
        _ => false,
    }
}

/// The capability kind discriminant (for matching manifest caps to policy caps).
fn kind(c: &CapSpec) -> u8 {
    match c {
        CapSpec::Mem { .. } => 0,
        CapSpec::File { .. } => 1,
        CapSpec::Net { .. } => 2,
        CapSpec::Spawn { .. } => 3,
        CapSpec::Time { .. } => 4,
        CapSpec::Rng { .. } => 5,
        CapSpec::Cycles { .. } => 6,
    }
}

/// Intersect one manifest cap with one same-kind policy cap. Returns `None` if
/// the intersection grants nothing.
fn intersect(req: &CapSpec, pol: &CapSpec) -> Option<CapSpec> {
    match (req, pol) {
        (CapSpec::Mem { read: rr, write: rw }, CapSpec::Mem { read: pr, write: pw }) => {
            let read = range_intersect(rr, pr);
            let write = range_intersect(rw, pw);
            if range_empty(&read) && range_empty(&write) {
                None
            } else {
                Some(CapSpec::Mem { read, write })
            }
        }
        (CapSpec::File { paths: rp, ops: ro }, CapSpec::File { paths: pp, ops: po }) => {
            let ops = ops_intersect(*ro, *po);
            let paths: Vec<PathSpec> = rp
                .iter()
                .filter(|p| pp.iter().any(|q| path_covers(q, p)))
                .cloned()
                .collect();
            if paths.is_empty() || !ops_any(ops) {
                None
            } else {
                Some(CapSpec::File { paths, ops })
            }
        }
        (CapSpec::Net { dial: rd, listen: rl }, CapSpec::Net { dial: pd, listen: pl }) => {
            let dial: Vec<NetSpec> = rd
                .iter()
                .filter(|d| pd.iter().any(|s| net_covers(s, d)))
                .cloned()
                .collect();
            let listen: Vec<u16> = rl.iter().filter(|p| pl.contains(p)).copied().collect();
            if dial.is_empty() && listen.is_empty() {
                None
            } else {
                Some(CapSpec::Net { dial, listen })
            }
        }
        (CapSpec::Spawn { children: rc }, CapSpec::Spawn { children: pc }) => {
            let children: Vec<[u8; 32]> =
                rc.iter().filter(|c| pc.contains(c)).copied().collect();
            if children.is_empty() {
                None
            } else {
                Some(CapSpec::Spawn { children })
            }
        }
        (CapSpec::Time { resolution_ns: r }, CapSpec::Time { resolution_ns: p }) => {
            Some(CapSpec::Time { resolution_ns: (*r).max(*p) })
        }
        (CapSpec::Rng { source: r }, CapSpec::Rng { source: p }) => {
            // Policy forcing a seed wins; otherwise the request stands.
            let source = match p {
                RngSpec::Seed(s) => RngSpec::Seed(*s),
                RngSpec::HostEntropy => r.clone(),
            };
            Some(CapSpec::Rng { source })
        }
        (CapSpec::Cycles { max: r }, CapSpec::Cycles { max: p }) => {
            Some(CapSpec::Cycles { max: cycles_min(*r, *p) })
        }
        _ => None,
    }
}

/// A host grant ceiling — same grammar as a manifest.
#[derive(Clone, Debug, Default)]
pub struct Policy {
    /// The caps the host is willing to grant (upper bounds).
    pub allowed: Vec<CapSpec>,
}

impl Policy {
    /// A policy allowing `allowed`.
    #[must_use]
    pub fn new(allowed: Vec<CapSpec>) -> Self {
        Self { allowed }
    }

    /// The first manifest cap **not** fully within this policy (some allowed
    /// cap must `subsumes` it), or `None` if the whole manifest is admitted.
    /// Used by the registry's pull-time gate to refuse over-privileged capsules.
    #[must_use]
    pub fn admits(&self, manifest: &ManifestSpec) -> Option<CapSpec> {
        manifest
            .required
            .iter()
            .find(|req| !self.allowed.iter().any(|p| subsumes(p, req)))
            .cloned()
    }

    /// Compute the effective grant `manifest ∩ policy`. Each manifest cap is
    /// intersected with the best-covering same-kind policy cap; caps with no
    /// policy coverage are dropped. The result is canonicalized and is a subset
    /// of both inputs (see [`subsumes`]).
    #[must_use]
    pub fn restrict(&self, manifest: &ManifestSpec) -> ManifestSpec {
        let mut out = Vec::new();
        for req in &manifest.required {
            // Intersect with every same-kind policy cap and keep any grant.
            for pol in self.allowed.iter().filter(|p| kind(p) == kind(req)) {
                if let Some(eff) = intersect(req, pol) {
                    out.push(eff);
                }
            }
        }
        ManifestSpec::new(out).canonicalized()
    }
}

/// The difference between two manifests, for capability-drift review.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct ManifestDiff {
    /// Caps present in the new manifest but not the old (new permissions).
    pub added: Vec<CapSpec>,
    /// Caps present in the old manifest but not the new.
    pub removed: Vec<CapSpec>,
}

impl ManifestDiff {
    /// Whether the new manifest asks for anything the old did not.
    #[must_use]
    pub fn widened(&self) -> bool {
        !self.added.is_empty()
    }
}

/// Diff two manifests by exact cap identity (after canonicalization).
#[must_use]
pub fn manifest_diff(old: &ManifestSpec, new: &ManifestSpec) -> ManifestDiff {
    let o = old.clone().canonicalized().required;
    let n = new.clone().canonicalized().required;
    ManifestDiff {
        added: n.iter().filter(|c| !o.contains(c)).cloned().collect(),
        removed: o.iter().filter(|c| !n.contains(c)).cloned().collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(paths: Vec<PathSpec>, r: bool, w: bool) -> CapSpec {
        CapSpec::File { paths, ops: FileOpsSpec { read: r, write: w, stat: false } }
    }

    #[test]
    fn restrict_narrows_and_stays_subset() {
        // Policy: read-only under /data; dial github:443; fuel <= 1e6.
        let policy = Policy::new(vec![
            file(vec![PathSpec::Prefix("/data".into())], true, false),
            CapSpec::Net {
                dial: vec![NetSpec { host: "api.github.com".into(), port: 443 }],
                listen: vec![],
            },
            CapSpec::Cycles { max: 1_000_000 },
        ]);
        // Manifest wants read+WRITE /data/in.txt, dial github + evil, fuel 0(unlimited).
        let manifest = ManifestSpec::new(vec![
            file(vec![PathSpec::Exact("/data/in.txt".into())], true, true),
            CapSpec::Net {
                dial: vec![
                    NetSpec { host: "api.github.com".into(), port: 443 },
                    NetSpec { host: "evil.example".into(), port: 443 },
                ],
                listen: vec![],
            },
            CapSpec::Cycles { max: 0 },
        ]);
        let eff = policy.restrict(&manifest);

        // Every effective cap must be subsumed by BOTH manifest and policy.
        for e in &eff.required {
            assert!(
                manifest.required.iter().any(|m| subsumes(m, e)),
                "effective cap {e:?} not within manifest"
            );
            assert!(
                policy.allowed.iter().any(|p| subsumes(p, e)),
                "effective cap {e:?} not within policy"
            );
        }
        // The write bit was stripped, evil.example dropped, fuel capped at 1e6.
        let f = eff.required.iter().find_map(|c| match c {
            CapSpec::File { ops, .. } => Some(*ops),
            _ => None,
        });
        assert_eq!(f, Some(FileOpsSpec { read: true, write: false, stat: false }));
        let dials = eff.required.iter().find_map(|c| match c {
            CapSpec::Net { dial, .. } => Some(dial.clone()),
            _ => None,
        });
        assert_eq!(dials.map(|d| d.len()), Some(1));
        assert!(eff.required.contains(&CapSpec::Cycles { max: 1_000_000 }));
    }

    #[test]
    fn host_cannot_widen() {
        // Manifest wants a path the policy does not cover -> dropped entirely.
        let policy = Policy::new(vec![file(vec![PathSpec::Prefix("/data".into())], true, false)]);
        let manifest = ManifestSpec::new(vec![file(vec![PathSpec::Exact("/etc/passwd".into())], true, false)]);
        let eff = policy.restrict(&manifest);
        assert!(eff.required.is_empty(), "uncovered path must not be granted");
    }

    #[test]
    fn no_policy_cap_kind_drops_it() {
        // Manifest wants Net, policy grants no Net -> dropped.
        let policy = Policy::new(vec![CapSpec::Cycles { max: 10 }]);
        let manifest = ManifestSpec::new(vec![CapSpec::Net {
            dial: vec![NetSpec { host: "x".into(), port: 1 }],
            listen: vec![],
        }]);
        assert!(policy.restrict(&manifest).required.is_empty());
    }

    #[test]
    fn drift_detects_new_permissions() {
        let v1 = ManifestSpec::new(vec![CapSpec::Cycles { max: 10 }]);
        let v2 = ManifestSpec::new(vec![
            CapSpec::Cycles { max: 10 },
            CapSpec::Net { dial: vec![NetSpec { host: "api.github.com".into(), port: 443 }], listen: vec![] },
        ]);
        let d = manifest_diff(&v1, &v2);
        assert!(d.widened());
        assert_eq!(d.added.len(), 1);
        assert_eq!(d.removed.len(), 0);
    }

    #[test]
    fn subsumes_self_and_rejects_wider() {
        let c = file(vec![PathSpec::Prefix("/data".into())], true, false);
        assert!(subsumes(&c, &c));
        // read+write is NOT subsumed by read-only
        let rw = file(vec![PathSpec::Exact("/data/x".into())], true, true);
        assert!(!subsumes(&c, &rw));
    }
}
