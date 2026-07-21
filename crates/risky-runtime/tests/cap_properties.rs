//! M22 assurance groundwork: capability-logic soundness as randomized
//! property tests. These are the concrete first artifacts of the
//! formal-verification track — each is a property a later Kani/creusot
//! proof would discharge exhaustively; here we check it against a large
//! random sample so a regression is caught today.

use risky_runtime::{Cap, Caps, FileOps, Manifest, PathPattern};

// Small deterministic PRNG (no dev-dep).
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn pick<'a>(&mut self, xs: &'a [&'a str]) -> &'a str {
        xs[(self.next() % xs.len() as u64) as usize]
    }
}

const SEGMENTS: &[&str] = &["", "a", "bb", "ccc", "safe", "tmp", "etc", "log", "x.json", "y.txt"];

fn random_path(r: &mut Rng) -> String {
    let n = 1 + (r.next() % 4);
    let mut p = String::new();
    for _ in 0..n {
        p.push('/');
        p.push_str(r.pick(SEGMENTS));
    }
    p
}

fn random_pattern(r: &mut Rng) -> PathPattern {
    let base = random_path(r);
    match r.next() % 3 {
        0 => PathPattern::Exact(base),
        1 => PathPattern::Prefix(base),
        _ => PathPattern::Glob(format!("{base}/*")),
    }
}

/// SOUNDNESS OF `PathPattern::covers`: if a grant pattern `g` claims to
/// cover a required pattern `r`, then every concrete path that `r`
/// matches must also be matched by `g`. (Coverage is allowed to be
/// conservative — return false when it can't prove — but must never
/// claim coverage it doesn't have. A false "covers" is a sandbox
/// escape: the manifest check would pass a plugin whose actual grant
/// doesn't include a path it will open.)
#[test]
fn path_pattern_covers_is_sound() {
    let mut r = Rng(0x51ED_C0DE_1234_5678);
    let mut checked_true = 0u64;
    for _ in 0..200_000 {
        let g = random_pattern(&mut r);
        let req = random_pattern(&mut r);
        if !g.covers(&req) {
            continue; // conservative false is always allowed
        }
        checked_true += 1;
        // g claims to cover req: probe with many concrete paths.
        for _ in 0..12 {
            let p = random_path(&mut r);
            if req.matches(&p) {
                assert!(
                    g.matches(&p),
                    "UNSOUND: {g:?} claims to cover {req:?} but does not match {p:?} that {req:?} matches"
                );
            }
        }
        // And probe with paths derived from the pattern's own literal,
        // which are the ones most likely to expose a gap.
        if let PathPattern::Exact(s) | PathPattern::Prefix(s) = &req {
            let probe = format!("{s}/deep/leaf");
            if req.matches(&probe) {
                assert!(g.matches(&probe), "UNSOUND on derived probe: {g:?} vs {req:?} @ {probe:?}");
            }
        }
    }
    assert!(checked_true > 1000, "sample too weak: only {checked_true} covers==true cases");
}

/// SOUNDNESS OF `FileOps::covers`: a grant's ops must include every op
/// the requirement asks for.
#[test]
fn file_ops_covers_is_sound() {
    for gbits in 0u8..8 {
        for rbits in 0u8..8 {
            let g = FileOps { read: gbits & 1 != 0, write: gbits & 2 != 0, stat: gbits & 4 != 0 };
            let req = FileOps { read: rbits & 1 != 0, write: rbits & 2 != 0, stat: rbits & 4 != 0 };
            let covers = g.covers(req);
            let truth = (!req.read || g.read) && (!req.write || g.write) && (!req.stat || g.stat);
            assert_eq!(covers, truth, "FileOps::covers wrong for g={g:?} req={req:?}");
        }
    }
}

/// SOUNDNESS OF `Manifest::validate` for File caps: if validation
/// passes, then every required path is openable under the granted
/// caps (`Caps::allows_file_path` returns true for a witness path the
/// requirement matches). Ties the manifest layer to the runtime gate.
#[test]
fn manifest_file_validation_implies_runtime_allows() {
    let mut r = Rng(0xA11CE_BEEF_u64 << 8 | 3);
    let mut passing = 0u64;
    for _ in 0..50_000 {
        let req_pat = random_pattern(&mut r);
        let req_ops = FileOps { read: true, write: false, stat: true };
        let manifest = Manifest::empty().requires(Cap::File {
            paths: vec![req_pat.clone()],
            ops: req_ops,
        });

        // Random grant set (0..3 File caps).
        let mut caps = Caps::empty();
        for _ in 0..(r.next() % 4) {
            caps = caps.grant(Cap::File {
                paths: vec![random_pattern(&mut r)],
                ops: FileOps::ALL,
            });
        }

        if manifest.validate(&caps).is_err() {
            continue;
        }
        passing += 1;
        // Validation passed → a witness path the requirement matches
        // must be allowed by the runtime gate. Find one by probing.
        for _ in 0..16 {
            let p = random_path(&mut r);
            if req_pat.matches(&p) {
                assert!(
                    caps.allows_file_path(&p),
                    "UNSOUND: manifest validated but runtime gate denies witness {p:?} (req {req_pat:?})"
                );
            }
        }
    }
    assert!(passing > 200, "sample too weak: only {passing} validating cases");
}
