//! Host policy over capsule manifests.
//!
//! A capsule declares a [`ManifestSpec`]; the host holds a [`Policy`], a list
//! of the most it is willing to grant. [`Policy::admits`] reports the first
//! declared cap that no policy cap [`subsumes`]. [`Policy::restrict`] computes
//! an effective grant that narrows each declared cap to what the policy
//! allows. [`manifest_diff`] lists caps added or removed between two
//! manifests, for reviewing an upgrade.
//!
//! The coverage rules are conservative: when coverage cannot be established
//! cheaply, the answer is "not covered".
//!
//! ```
//! use risky_capsule::policy::Policy;
//! use risky_capsule::{CapSpec, FileOpsSpec, ManifestSpec, PathSpec};
//!
//! let policy = Policy::new(vec![
//!     CapSpec::File {
//!         paths: vec![PathSpec::Prefix("/data/".into())],
//!         ops: FileOpsSpec { read: true, write: false, stat: true },
//!     },
//!     CapSpec::Cycles { max: 1_000_000 },
//! ]);
//! let manifest = ManifestSpec::new(vec![
//!     CapSpec::File {
//!         paths: vec![PathSpec::Exact("/data/in.txt".into())],
//!         ops: FileOpsSpec { read: true, write: true, stat: false },
//!     },
//!     CapSpec::Cycles { max: 0 }, // unlimited
//! ]);
//!
//! // Write access and an unlimited budget exceed the policy.
//! assert!(policy.admits(&manifest).is_some());
//!
//! // `restrict` narrows instead: read-only, and the policy's budget.
//! let effective = policy.restrict(&manifest);
//! assert!(effective.required.contains(&CapSpec::Cycles { max: 1_000_000 }));
//! assert!(effective.required.contains(&CapSpec::File {
//!     paths: vec![PathSpec::Exact("/data/in.txt".into())],
//!     ops: FileOpsSpec { read: true, write: false, stat: false },
//! }));
//! ```

use crate::{CapSpec, FileOpsSpec, ManifestSpec, NetSpec, PathSpec, RangeSpec, RngSpec};

// -------------------------------------------------------------------------
// Subsumption primitives (sound, not necessarily complete — when coverage
// can't be proven we DON'T grant).
// -------------------------------------------------------------------------

/// Whether pattern `sup` matches every path that `sub` can match.
///
/// `Exact` covers an equal `Exact`; `Prefix(a)` covers `Exact(b)` and
/// `Prefix(b)` when the string `b` starts with `a`, and covers `Glob(b)`
/// when the literal text of `b` before its first `*` or `?` starts with `a`
/// (every path the glob matches begins with that text); `Glob` covers only
/// an identical `Glob`. Everything else is not covered.
///
/// ```
/// use risky_capsule::PathSpec::{Glob, Prefix};
/// use risky_capsule::policy::path_covers;
///
/// assert!(path_covers(&Prefix("/data/".into()), &Glob("/data/*.csv".into())));
/// // `*` in a prefix is a literal character: "/data*" does not cover a glob
/// // that matches "/database".
/// assert!(!path_covers(&Prefix("/data*".into()), &Glob("/data*".into())));
/// ```
#[must_use]
pub fn path_covers(sup: &PathSpec, sub: &PathSpec) -> bool {
    match (sup, sub) {
        (PathSpec::Exact(a), PathSpec::Exact(b)) => a == b,
        (PathSpec::Prefix(a), PathSpec::Exact(b)) => b.starts_with(a),
        (PathSpec::Prefix(a), PathSpec::Prefix(b)) => b.starts_with(a),
        (PathSpec::Prefix(a), PathSpec::Glob(b)) => glob_literal_prefix(b).starts_with(a.as_str()),
        (PathSpec::Glob(a), PathSpec::Glob(b)) => a == b,
        _ => false,
    }
}

/// The text of `glob` before its first `*` or `?`.
fn glob_literal_prefix(glob: &str) -> &str {
    glob.find(['*', '?']).map_or(glob, |end| &glob[..end])
}

/// Whether every flag set in `sub` is also set in `sup`.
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

/// Whether `sup` contains `sub`. An empty `sub` (`start >= end`) is
/// contained in anything.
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

/// Whether `sup` grants everything `sub` does. `false` for different kinds.
///
/// - `Mem`: both ranges contained ([`range_contains`]).
/// - `File`: `sub`'s ops are a subset of `sup`'s and each `sub` path is
///   covered by some `sup` path ([`path_covers`]).
/// - `Net`: each `sub` dial target is matched by some `sup` target (`"*"`
///   host and port 0 are wildcards in `sup`), and each `sub` listen port is
///   in `sup`.
/// - `Spawn`: each `sub` hash is in `sup`.
/// - `Time`: `sub`'s resolution is at least as coarse as `sup`'s.
/// - `Rng`: `HostEntropy` covers any source; `Seed(x)` covers only `Seed(x)`.
/// - `Cycles`: `sup` is unlimited (0), or both are finite and `sub <= sup`.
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

/// The caps a host is willing to grant. An empty policy admits only an
/// empty manifest.
#[derive(Clone, Debug, Default)]
pub struct Policy {
    /// Upper bounds, in the manifest grammar.
    pub allowed: Vec<CapSpec>,
}

impl Policy {
    /// A policy with these upper bounds.
    #[must_use]
    pub fn new(allowed: Vec<CapSpec>) -> Self {
        Self { allowed }
    }

    /// The first cap of `manifest` that no allowed cap [`subsumes`], or
    /// `None` if every cap is covered. Used by
    /// [`Registry::pull`](crate::registry::Registry::pull). The manifest's
    /// grammar version is not checked.
    #[must_use]
    pub fn admits(&self, manifest: &ManifestSpec) -> Option<CapSpec> {
        manifest
            .required
            .iter()
            .find(|req| !self.allowed.iter().any(|p| subsumes(p, req)))
            .cloned()
    }

    /// The effective grant for `manifest` under this policy.
    ///
    /// Each manifest cap is intersected with **every** policy cap of the
    /// same kind, and each non-empty intersection is kept, so one declared cap
    /// can yield several effective caps. Declared caps with no same-kind
    /// policy cap, or only empty intersections, are dropped. Per kind:
    ///
    /// - `Mem`: range intersections; kept unless both are empty.
    /// - `File`: the declared paths covered by some policy path, with the
    ///   intersection of the ops; kept if a path remains and an op is set.
    /// - `Net`: the declared dial targets and listen ports the policy covers.
    /// - `Spawn`: the declared hashes in the policy's allowlist.
    /// - `Time`: the coarser of the two resolutions.
    /// - `Rng`: a policy `Seed` replaces the declared source; a policy
    ///   `HostEntropy` keeps it.
    /// - `Cycles`: the smaller budget, with 0 as unlimited.
    ///
    /// Every effective cap is subsumed by the policy cap it came from. It is
    /// also subsumed by the declared cap, except for `Rng` when a policy
    /// seed replaces a different declared seed. The result is canonicalized
    /// and tagged with the current grammar version.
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

/// Caps added and removed between two manifests ([`manifest_diff`]).
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct ManifestDiff {
    /// Caps in the new manifest that are not identical to a cap in the old
    /// one.
    pub added: Vec<CapSpec>,
    /// Caps in the old manifest that are not identical to a cap in the new
    /// one.
    pub removed: Vec<CapSpec>,
}

impl ManifestDiff {
    /// Whether `added` is non-empty. A changed cap (for example a larger
    /// `Cycles` budget) counts as added even if it is narrower; use
    /// [`subsumes`] to compare individual caps.
    #[must_use]
    pub fn widened(&self) -> bool {
        !self.added.is_empty()
    }
}

/// Diff two manifests by exact equality of caps, after canonicalizing both.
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
    fn prefix_with_metacharacters_does_not_cover_glob() {
        // Prefix is literal, so "/a*" only covers strings starting with the
        // three characters `/a*`. The glob "/a*" also matches "/abc".
        let pre = PathSpec::Prefix("/a*".into());
        assert!(!path_covers(&pre, &PathSpec::Glob("/a*".into())));
        assert!(!path_covers(&PathSpec::Prefix("/a?".into()), &PathSpec::Glob("/a?/x".into())));
        // Coverage still holds when the glob's literal head is inside the prefix.
        assert!(path_covers(&PathSpec::Prefix("/data/".into()), &PathSpec::Glob("/data/x/*.csv".into())));
        assert!(!path_covers(&PathSpec::Prefix("/data/x".into()), &PathSpec::Glob("/data/*".into())));
        // A file cap whose glob is not provably inside the policy is not admitted.
        let policy = Policy::new(vec![file(vec![pre], true, false)]);
        let manifest = ManifestSpec::new(vec![file(vec![PathSpec::Glob("/a*".into())], true, false)]);
        assert!(policy.admits(&manifest).is_some());
        assert!(policy.restrict(&manifest).required.is_empty());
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
