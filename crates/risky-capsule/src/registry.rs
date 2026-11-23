//! A directory of signed capsule files, checked against a trusted signer
//! set on push and on pull.
//!
//! A [`Registry`] is opened with a non-empty set of trusted Ed25519 signer
//! keys. [`Registry::push`] stores a capsule only if it is signed by one of
//! them, its body name is a valid file name, and no capsule with that name
//! (compared case-insensitively) is already stored; [`Registry::replace`]
//! is the explicit overwrite. [`Registry::pull`] re-verifies the stored
//! file against the same set, checks that its body name is the requested
//! name, and refuses it if [`Policy::admits`] finds a cap outside the
//! policy.

use std::path::PathBuf;

use crate::policy::Policy;
use crate::{CapsuleError, SignedCapsule, VerifiedCapsule};

/// Maximum length of a capsule name accepted by the registry.
pub const MAX_NAME_LEN: usize = 128;

/// Errors from registry operations.
#[derive(Debug, thiserror::Error)]
pub enum RegistryError {
    /// A filesystem operation failed; carries the error message.
    #[error("io: {0}")]
    Io(String),
    /// Decoding or verification failed, including
    /// [`CapsuleError::UntrustedSigner`] for a signer outside the registry's
    /// trusted set.
    #[error("capsule: {0}")]
    Capsule(#[from] CapsuleError),
    /// [`Registry::open`] was given an empty trusted signer set.
    #[error("a registry needs at least one trusted signer")]
    NoTrustedSigners,
    /// The name is empty, longer than [`MAX_NAME_LEN`], or contains a
    /// character other than an ASCII letter, digit, `-`, or `_`.
    #[error("invalid capsule name: {0:?}")]
    InvalidName(String),
    /// [`Registry::push`] found a stored capsule with the same name, or with
    /// a name that differs only in ASCII case (carried here).
    #[error("a capsule named {0:?} is already stored")]
    AlreadyExists(String),
    /// No file exists for that name.
    #[error("no such capsule: {0}")]
    NotFound(String),
    /// The stored capsule's body name differs from the requested name.
    #[error("stored capsule is named {stored:?}, not {requested:?}")]
    NameMismatch {
        /// Name passed to [`Registry::pull`].
        requested: String,
        /// Name in the stored capsule's body.
        stored: String,
    },
    /// The verified manifest has a cap outside the policy; carries that
    /// cap's `Debug` text.
    #[error("refused: capsule exceeds policy ({0})")]
    OverPrivileged(String),
}

/// A directory of `<name>.capsule` files, one per capsule name, and the
/// signer keys trusted to publish into it.
///
/// Names map one-to-one to file names: only ASCII letters, digits, `-`, and
/// `_` are accepted, and names that differ only in case are treated as the
/// same name so that case-insensitive filesystems cannot alias two capsules.
/// Files are written to a temporary name and renamed into place. There is no
/// locking between processes.
pub struct Registry {
    root: PathBuf,
    trusted: Vec<[u8; 32]>,
}

/// Check that `name` is a registry name (see [`RegistryError::InvalidName`]).
fn validate_name(name: &str) -> Result<(), RegistryError> {
    let valid = !name.is_empty()
        && name.len() <= MAX_NAME_LEN
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    if valid { Ok(()) } else { Err(RegistryError::InvalidName(name.to_string())) }
}

impl Registry {
    /// Use `root` as the registry directory, creating it if needed, and
    /// trust capsules signed by any key in `trusted`.
    ///
    /// # Errors
    ///
    /// [`RegistryError::NoTrustedSigners`] if `trusted` is empty;
    /// [`RegistryError::Io`] if the directory cannot be created.
    pub fn open(root: impl Into<PathBuf>, trusted: Vec<[u8; 32]>) -> Result<Self, RegistryError> {
        if trusted.is_empty() {
            return Err(RegistryError::NoTrustedSigners);
        }
        let root = root.into();
        std::fs::create_dir_all(&root).map_err(|e| RegistryError::Io(e.to_string()))?;
        Ok(Self { root, trusted })
    }

    /// The trusted signer keys.
    #[must_use]
    pub fn trusted_signers(&self) -> &[[u8; 32]] {
        &self.trusted
    }

    fn path(&self, name: &str) -> PathBuf {
        self.root.join(format!("{name}.capsule"))
    }

    /// Verify `bytes` against the trusted set and return the body name
    /// after checking it is a valid registry name.
    fn verified_name(&self, bytes: &[u8]) -> Result<String, RegistryError> {
        let verified = SignedCapsule::from_bytes(bytes)?.verify(&self.trusted)?;
        let name = verified.body().name.clone();
        validate_name(&name)?;
        Ok(name)
    }

    /// A stored name that equals `name` ignoring ASCII case, if any.
    fn stored_name_like(&self, name: &str) -> Option<String> {
        self.list().into_iter().find(|stored| stored.eq_ignore_ascii_case(name))
    }

    fn write(&self, name: &str, bytes: &[u8]) -> Result<(), RegistryError> {
        let io = |e: std::io::Error| RegistryError::Io(e.to_string());
        let tmp = self.root.join(format!(".{name}.{}.tmp", std::process::id()));
        std::fs::write(&tmp, bytes).map_err(io)?;
        std::fs::rename(&tmp, self.path(name)).map_err(|e| {
            let _ = std::fs::remove_file(&tmp);
            io(e)
        })
    }

    /// Store a new capsule and return its body name. `bytes` are written
    /// unchanged.
    ///
    /// # Errors
    ///
    /// [`RegistryError::Capsule`] if decoding or verification against the
    /// trusted set fails; [`RegistryError::InvalidName`] for a body name that
    /// is not a registry name; [`RegistryError::AlreadyExists`] if a capsule
    /// with the same name, ignoring ASCII case, is stored (use
    /// [`replace`](Self::replace)); [`RegistryError::Io`] if writing fails.
    pub fn push(&self, bytes: &[u8]) -> Result<String, RegistryError> {
        let name = self.verified_name(bytes)?;
        if let Some(existing) = self.stored_name_like(&name) {
            return Err(RegistryError::AlreadyExists(existing));
        }
        self.write(&name, bytes)?;
        Ok(name)
    }

    /// Store a capsule, replacing a stored capsule of exactly the same
    /// name if there is one. Returns the body name.
    ///
    /// # Errors
    ///
    /// As for [`push`](Self::push), except that an existing capsule with
    /// exactly the same name is replaced; one whose name differs only in case
    /// is still [`RegistryError::AlreadyExists`].
    pub fn replace(&self, bytes: &[u8]) -> Result<String, RegistryError> {
        let name = self.verified_name(bytes)?;
        if let Some(existing) = self.stored_name_like(&name) {
            if existing != name {
                return Err(RegistryError::AlreadyExists(existing));
            }
        }
        self.write(&name, bytes)?;
        Ok(name)
    }

    /// Names of the stored capsules (file stems of the `.capsule` files),
    /// sorted. Read errors yield an empty or partial list.
    #[must_use]
    pub fn list(&self) -> Vec<String> {
        let mut out = Vec::new();
        if let Ok(rd) = std::fs::read_dir(&self.root) {
            for e in rd.flatten() {
                let path = e.path();
                if path.extension().and_then(|s| s.to_str()) != Some("capsule") {
                    continue;
                }
                if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                    if validate_name(stem).is_ok() {
                        out.push(stem.to_string());
                    }
                }
            }
        }
        out.sort();
        out
    }

    /// Read the capsule stored under `name`, verify it against the trusted
    /// set, check that its body name is `name`, and check its manifest with
    /// [`Policy::admits`].
    ///
    /// # Errors
    ///
    /// [`RegistryError::InvalidName`], [`RegistryError::NotFound`],
    /// [`RegistryError::Io`], [`RegistryError::Capsule`] (including
    /// [`CapsuleError::UntrustedSigner`]), [`RegistryError::NameMismatch`],
    /// or [`RegistryError::OverPrivileged`].
    pub fn pull(&self, name: &str, policy: &Policy) -> Result<VerifiedCapsule, RegistryError> {
        validate_name(name)?;
        let path = self.path(name);
        let bytes = match std::fs::read(&path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err(RegistryError::NotFound(name.to_string()));
            }
            Err(e) => return Err(RegistryError::Io(e.to_string())),
        };
        let verified = SignedCapsule::from_bytes(&bytes)?.verify(&self.trusted)?;
        if verified.body().name != name {
            return Err(RegistryError::NameMismatch {
                requested: name.to_string(),
                stored: verified.body().name.clone(),
            });
        }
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
        let root = std::env::temp_dir().join(format!("risky-reg-{}-{}", std::process::id(), tag));
        let _ = std::fs::remove_dir_all(&root);
        root
    }

    fn signer_of(seed: u8) -> [u8; 32] {
        signing_key_from_seed(&[seed; 32]).verifying_key().to_bytes()
    }

    fn named_capsule(name: &str, seed: u8, caps: Vec<CapSpec>) -> Vec<u8> {
        let sk = signing_key_from_seed(&[seed; 32]);
        Capsule::new(
            name,
            ExecutionProfile::Mcp,
            PayloadKind::Elf,
            b"payload".to_vec(),
            ManifestSpec::new(caps),
            Envelope::default(),
            Provenance::default(),
        )
        .unwrap()
        .sign(&sk)
        .to_bytes()
    }

    fn capsule_bytes(seed: u8, caps: Vec<CapSpec>) -> (Vec<u8>, [u8; 32]) {
        (named_capsule("gh-search", seed, caps), signer_of(seed))
    }

    fn cycles_policy() -> Policy {
        Policy::new(vec![CapSpec::Cycles { max: 5000 }])
    }

    #[test]
    fn push_list_pull_within_policy() {
        let (bytes, signer) = capsule_bytes(1, vec![CapSpec::Cycles { max: 1000 }]);
        let reg = Registry::open(tmp_root("ok"), vec![signer]).unwrap();
        let name = reg.push(&bytes).unwrap();
        assert_eq!(name, "gh-search");
        assert!(reg.list().contains(&"gh-search".to_string()));
        let v = reg.pull("gh-search", &cycles_policy()).unwrap();
        assert_eq!(v.body().name, "gh-search");
    }

    #[test]
    fn open_requires_a_trusted_signer() {
        assert!(matches!(
            Registry::open(tmp_root("empty-trust"), vec![]),
            Err(RegistryError::NoTrustedSigners)
        ));
    }

    #[test]
    fn push_refuses_untrusted_signer() {
        let reg = Registry::open(tmp_root("push-untrusted"), vec![signer_of(9)]).unwrap();
        let (bytes, _signer) = capsule_bytes(2, vec![CapSpec::Cycles { max: 1000 }]);
        assert!(matches!(
            reg.push(&bytes),
            Err(RegistryError::Capsule(CapsuleError::UntrustedSigner))
        ));
        assert!(reg.list().is_empty());
    }

    #[test]
    fn pull_refuses_untrusted_signer() {
        let root = tmp_root("pull-untrusted");
        let (bytes, signer) = capsule_bytes(2, vec![CapSpec::Cycles { max: 1000 }]);
        Registry::open(&root, vec![signer]).unwrap().push(&bytes).unwrap();
        let other = Registry::open(&root, vec![signer_of(9)]).unwrap();
        assert!(matches!(
            other.pull("gh-search", &cycles_policy()),
            Err(RegistryError::Capsule(CapsuleError::UntrustedSigner))
        ));
    }

    #[test]
    fn pull_refuses_over_privileged() {
        // Capsule wants Net to evil + fuel 1e6.
        let (bytes, signer) = capsule_bytes(
            3,
            vec![
                CapSpec::Cycles { max: 1_000_000 },
                CapSpec::Net { dial: vec![NetSpec { host: "evil.example".into(), port: 443 }], listen: vec![] },
            ],
        );
        let reg = Registry::open(tmp_root("overpriv"), vec![signer]).unwrap();
        reg.push(&bytes).unwrap();
        // Policy grants only Cycles — the Net cap is not admitted.
        let policy = Policy::new(vec![CapSpec::Cycles { max: 2_000_000 }]);
        assert!(matches!(
            reg.pull("gh-search", &policy),
            Err(RegistryError::OverPrivileged(_))
        ));
    }

    #[test]
    fn push_does_not_overwrite_but_replace_does() {
        let reg = Registry::open(tmp_root("overwrite"), vec![signer_of(4)]).unwrap();
        let first = named_capsule("tool", 4, vec![CapSpec::Cycles { max: 1 }]);
        let second = named_capsule("tool", 4, vec![CapSpec::Cycles { max: 2 }]);
        reg.push(&first).unwrap();
        assert!(matches!(reg.push(&second), Err(RegistryError::AlreadyExists(n)) if n == "tool"));
        let kept = reg.pull("tool", &cycles_policy()).unwrap();
        assert_eq!(kept.manifest().required, vec![CapSpec::Cycles { max: 1 }]);
        reg.replace(&second).unwrap();
        let replaced = reg.pull("tool", &cycles_policy()).unwrap();
        assert_eq!(replaced.manifest().required, vec![CapSpec::Cycles { max: 2 }]);
    }

    #[test]
    fn names_differing_only_in_case_collide() {
        let reg = Registry::open(tmp_root("case"), vec![signer_of(5)]).unwrap();
        reg.push(&named_capsule("Tool", 5, vec![])).unwrap();
        let lower = named_capsule("tool", 5, vec![]);
        assert!(matches!(reg.push(&lower), Err(RegistryError::AlreadyExists(n)) if n == "Tool"));
        assert!(matches!(reg.replace(&lower), Err(RegistryError::AlreadyExists(_))));
    }

    #[test]
    fn names_that_are_not_file_safe_are_rejected() {
        let reg = Registry::open(tmp_root("names"), vec![signer_of(6)]).unwrap();
        // Previously "a.b" was silently stored as "ab".
        for bad in ["a.b", "../escape", "", "sp ace", "caf\u{e9}"] {
            let bytes = named_capsule(bad, 6, vec![]);
            assert!(
                matches!(reg.push(&bytes), Err(RegistryError::InvalidName(_))),
                "push accepted {bad:?}"
            );
            assert!(matches!(reg.pull(bad, &cycles_policy()), Err(RegistryError::InvalidName(_))));
        }
        assert!(reg.list().is_empty());
    }

    #[test]
    fn pull_checks_the_stored_body_name() {
        let root = tmp_root("mismatch");
        let reg = Registry::open(&root, vec![signer_of(7)]).unwrap();
        // A correctly signed capsule named "a" placed under b.capsule.
        std::fs::write(root.join("b.capsule"), named_capsule("a", 7, vec![])).unwrap();
        assert!(matches!(
            reg.pull("b", &cycles_policy()),
            Err(RegistryError::NameMismatch { requested, stored }) if requested == "b" && stored == "a"
        ));
        assert!(matches!(reg.pull("a", &cycles_policy()), Err(RegistryError::NotFound(_))));
    }
}
