//! M35 — signed capsule registry with a pull-time policy gate.
//!
//! A filesystem-backed registry stores signed capsules. `push` verifies the
//! signature before storing; `pull` re-verifies against a trusted signer set
//! **and refuses any capsule whose manifest exceeds local policy** (M30
//! [`Policy::admits`]). That is the supply-chain control point: an
//! over-privileged or untrusted capsule never reaches the runtime.

use std::path::{Path, PathBuf};

use crate::policy::Policy;
use crate::{CapsuleError, SignedCapsule, VerifiedCapsule};

/// Errors from registry operations.
#[derive(Debug, thiserror::Error)]
pub enum RegistryError {
    /// Filesystem error.
    #[error("io: {0}")]
    Io(String),
    /// The capsule bytes were malformed or the signature failed.
    #[error("capsule: {0}")]
    Capsule(#[from] CapsuleError),
    /// No capsule with that name.
    #[error("no such capsule: {0}")]
    NotFound(String),
    /// The capsule requests a capability outside local policy.
    #[error("refused: capsule exceeds policy ({0})")]
    OverPrivileged(String),
}

/// A filesystem-backed signed-capsule registry.
pub struct Registry {
    root: PathBuf,
}

impl Registry {
    /// Open (creating if needed) a registry rooted at `root`.
    pub fn open(root: impl Into<PathBuf>) -> Result<Self, RegistryError> {
        let root = root.into();
        std::fs::create_dir_all(&root).map_err(|e| RegistryError::Io(e.to_string()))?;
        Ok(Self { root })
    }

    fn path(&self, name: &str) -> PathBuf {
        // Names are capsule-body names; keep the file basename simple/safe.
        let safe: String = name.chars().filter(|c| c.is_alphanumeric() || *c == '-' || *c == '_').collect();
        self.root.join(format!("{safe}.capsule"))
    }

    /// Store a signed capsule (verifying its signature first). Returns the name
    /// it was stored under.
    pub fn push(&self, bytes: &[u8]) -> Result<String, RegistryError> {
        // Verify (any valid signer) before trusting the name in the body.
        let verified = SignedCapsule::from_bytes(bytes)?.verify(&[])?;
        let name = verified.body().name.clone();
        std::fs::write(self.path(&name), bytes).map_err(|e| RegistryError::Io(e.to_string()))?;
        Ok(name)
    }

    /// Names of stored capsules.
    #[must_use]
    pub fn list(&self) -> Vec<String> {
        let mut out = Vec::new();
        if let Ok(rd) = std::fs::read_dir(&self.root) {
            for e in rd.flatten() {
                if let Some(stem) = e.path().file_stem().and_then(|s| s.to_str()) {
                    if e.path().extension().and_then(|s| s.to_str()) == Some("capsule") {
                        out.push(stem.to_string());
                    }
                }
            }
        }
        out.sort();
        out
    }

    /// Pull a capsule: re-verify against `trusted`, then refuse it if its
    /// manifest is not fully within `policy` (the pull-time gate).
    pub fn pull(
        &self,
        name: &str,
        trusted: &[[u8; 32]],
        policy: &Policy,
    ) -> Result<VerifiedCapsule, RegistryError> {
        let path = self.path(name);
        if !Path::new(&path).exists() {
            return Err(RegistryError::NotFound(name.to_string()));
        }
        let bytes = std::fs::read(&path).map_err(|e| RegistryError::Io(e.to_string()))?;
        let verified = SignedCapsule::from_bytes(&bytes)?.verify(trusted)?;
        if let Some(bad) = policy.admits(verified.manifest()) {
            return Err(RegistryError::OverPrivileged(format!("{bad:?}")));
        }
        Ok(verified)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        Capsule, CapSpec, Envelope, ExecutionProfile, ManifestSpec, NetSpec, PayloadKind,
        Provenance, signing_key_from_seed,
    };

    fn tmp_root(tag: &str) -> PathBuf {
        std::env::temp_dir().join(format!("risky-reg-{}-{}", std::process::id(), tag))
    }

    fn capsule_bytes(seed: u8, caps: Vec<CapSpec>) -> (Vec<u8>, [u8; 32]) {
        let sk = signing_key_from_seed(&[seed; 32]);
        let bytes = Capsule::new(
            "gh-search",
            ExecutionProfile::Mcp,
            PayloadKind::Elf,
            b"payload".to_vec(),
            ManifestSpec::new(caps),
            Envelope::default(),
            Provenance::default(),
        )
        .unwrap()
        .sign(&sk)
        .to_bytes();
        (bytes, sk.verifying_key().to_bytes())
    }

    #[test]
    fn push_list_pull_within_policy() {
        let reg = Registry::open(tmp_root("ok")).unwrap();
        let (bytes, signer) = capsule_bytes(1, vec![CapSpec::Cycles { max: 1000 }]);
        let name = reg.push(&bytes).unwrap();
        assert_eq!(name, "gh-search");
        assert!(reg.list().contains(&"gh-search".to_string()));
        let policy = Policy::new(vec![CapSpec::Cycles { max: 5000 }]); // ceiling above request
        let v = reg.pull("gh-search", &[signer], &policy).unwrap();
        assert_eq!(v.body().name, "gh-search");
    }

    #[test]
    fn pull_refuses_untrusted_signer() {
        let reg = Registry::open(tmp_root("untrusted")).unwrap();
        let (bytes, _signer) = capsule_bytes(2, vec![CapSpec::Cycles { max: 1000 }]);
        reg.push(&bytes).unwrap();
        let other = signing_key_from_seed(&[9u8; 32]).verifying_key().to_bytes();
        let policy = Policy::new(vec![CapSpec::Cycles { max: 5000 }]);
        assert!(matches!(
            reg.pull("gh-search", &[other], &policy),
            Err(RegistryError::Capsule(_))
        ));
    }

    #[test]
    fn pull_refuses_over_privileged() {
        let reg = Registry::open(tmp_root("overpriv")).unwrap();
        // Capsule wants Net to evil + fuel 1e6.
        let (bytes, signer) = capsule_bytes(
            3,
            vec![
                CapSpec::Cycles { max: 1_000_000 },
                CapSpec::Net { dial: vec![NetSpec { host: "evil.example".into(), port: 443 }], listen: vec![] },
            ],
        );
        reg.push(&bytes).unwrap();
        // Policy grants only Cycles — the Net cap is not admitted.
        let policy = Policy::new(vec![CapSpec::Cycles { max: 2_000_000 }]);
        assert!(matches!(
            reg.pull("gh-search", &[signer], &policy),
            Err(RegistryError::OverPrivileged(_))
        ));
    }
}
