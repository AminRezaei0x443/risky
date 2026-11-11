//! M29 — the signed capsule: a versioned capability grammar + a signed
//! container for a guest payload.
//!
//! A **capsule** is the unit of trust in the tool-runtime product: one signed
//! artifact bundling the guest image, its declared permission manifest, a fuel
//! envelope, and provenance. Identity travels with the code.
//!
//! ## Trust boundary (inert until verified)
//!
//! Loading is two-stage, mirroring the M27 AOT discipline: [`SignedCapsule`]
//! is only decoded bytes — its payload stays inert. Calling
//! [`SignedCapsule::verify`] checks, in order, the grammar version, the payload
//! hash, the signer trust set, and the ed25519 signature over the canonical
//! body bytes; only on success does it hand back a [`VerifiedCapsule`], the sole
//! type that exposes the payload and manifest.
//!
//! ## Canonical bytes
//!
//! The signature commits to `postcard`-encoded [`CapsuleBody`], and the manifest
//! is canonicalized (caps sorted by their encoding) before signing, so the same
//! logical manifest always produces the same bytes and the same
//! [`SignedCapsule::content_hash`] on any host. That content hash doubles as an
//! on-chain code commitment for the `Consensus` execution profile.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};

pub mod authoring;
pub mod broker;
pub mod policy;
pub mod registry;

/// Magic prefix of a `.capsule` file.
pub const CAPSULE_MAGIC: &[u8; 8] = b"RISKYCAP";
/// On-disk container format version. v2 adds the frozen `entry` argv template.
pub const FORMAT_VERSION: u16 = 2;
/// Permission-grammar version (the wire schema of [`ManifestSpec`]).
pub const GRAMMAR_VERSION: u16 = 1;
/// Upper bound on the number of caps in a manifest (adversarial-input guard).
pub const MAX_CAPS: usize = 256;

/// Errors from building, decoding, or verifying a capsule.
#[derive(Debug, thiserror::Error)]
pub enum CapsuleError {
    /// Container did not start with [`CAPSULE_MAGIC`].
    #[error("not a capsule (bad magic)")]
    BadMagic,
    /// Container format version is not supported by this build.
    #[error("unsupported capsule format version {0}")]
    Format(u16),
    /// Manifest grammar version is not supported by this build.
    #[error("unsupported grammar version {0}")]
    Grammar(u16),
    /// Serialized bytes could not be decoded.
    #[error("decode error: {0}")]
    Decode(String),
    /// Manifest declares more caps than [`MAX_CAPS`].
    #[error("manifest too large: {0} caps (max {1})")]
    TooManyCaps(usize, usize),
    /// The payload does not match the hash the signature commits to.
    #[error("payload hash mismatch")]
    PayloadHash,
    /// The signature does not verify against the signer's key.
    #[error("signature invalid")]
    BadSignature,
    /// The signer's key is not in the caller's trusted set.
    #[error("untrusted signer")]
    UntrustedSigner,
}

// --------------------------------------------------------------------------
// Permission grammar (wire-stable). Mirrors runtime `Cap`/`Caps` but is an
// independent, versioned schema so the format is decoupled from runtime types.
// --------------------------------------------------------------------------

/// A half-open guest address range `[start, end)`.
#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
pub struct RangeSpec {
    /// Inclusive lower bound.
    pub start: u64,
    /// Exclusive upper bound.
    pub end: u64,
}

/// Host path matcher for [`CapSpec::File`].
#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
pub enum PathSpec {
    /// Exact path match.
    Exact(String),
    /// Any path with this prefix.
    Prefix(String),
    /// Shell-style glob.
    Glob(String),
}

/// File operations granted on matching paths.
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct FileOpsSpec {
    /// May read.
    pub read: bool,
    /// May write / create / truncate.
    pub write: bool,
    /// May stat.
    pub stat: bool,
}

/// A dialable network endpoint (host name + port).
#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
pub struct NetSpec {
    /// Host name checked before resolution.
    pub host: String,
    /// TCP port.
    pub port: u16,
}

/// Randomness source the host exposes to the guest.
#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
pub enum RngSpec {
    /// Real host entropy.
    HostEntropy,
    /// Deterministic seed (replayable runs; required by `Consensus`).
    Seed(u64),
}

/// One declarative capability a capsule requires.
#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
pub enum CapSpec {
    /// Readable / writable guest address ranges.
    Mem {
        /// Readable range.
        read: RangeSpec,
        /// Writable range.
        write: RangeSpec,
    },
    /// Host files matching `paths` with `ops`.
    File {
        /// Path matchers.
        paths: Vec<PathSpec>,
        /// Allowed operations.
        ops: FileOpsSpec,
    },
    /// Dialable endpoints and listenable host ports.
    Net {
        /// Endpoints the guest may dial.
        dial: Vec<NetSpec>,
        /// Host ports the guest may bind.
        listen: Vec<u16>,
    },
    /// Hash-allowlist of sub-capsules the guest may spawn.
    Spawn {
        /// Allowed child module hashes.
        children: Vec<[u8; 32]>,
    },
    /// Clock resolution in nanoseconds the guest observes.
    Time {
        /// Nanosecond granularity.
        resolution_ns: u64,
    },
    /// Randomness source.
    Rng {
        /// Source.
        source: RngSpec,
    },
    /// Retired-instruction budget (`0` = unlimited).
    Cycles {
        /// Max retired instructions.
        max: u64,
    },
}

/// A capsule's declared required capabilities, with its grammar version.
#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
pub struct ManifestSpec {
    /// Grammar version this manifest was written against.
    pub grammar_version: u16,
    /// The declared caps (canonicalized when the capsule is built).
    pub required: Vec<CapSpec>,
}

impl ManifestSpec {
    /// A manifest requiring `required`, tagged with the current grammar version.
    #[must_use]
    pub fn new(required: Vec<CapSpec>) -> Self {
        Self { grammar_version: GRAMMAR_VERSION, required }
    }

    /// An empty (no-caps, default-deny) manifest.
    #[must_use]
    pub fn empty() -> Self {
        Self::new(Vec::new())
    }

    /// Check the grammar version and size bounds.
    pub fn validate(&self) -> Result<(), CapsuleError> {
        if self.grammar_version != GRAMMAR_VERSION {
            return Err(CapsuleError::Grammar(self.grammar_version));
        }
        if self.required.len() > MAX_CAPS {
            return Err(CapsuleError::TooManyCaps(self.required.len(), MAX_CAPS));
        }
        Ok(())
    }

    /// Sort the caps by their encoding so semantically-equal manifests produce
    /// identical canonical bytes (order-independent hashing).
    #[must_use]
    pub fn canonicalized(mut self) -> Self {
        self.required.sort_by(|a, b| {
            let ea = postcard::to_allocvec(a).unwrap_or_default();
            let eb = postcard::to_allocvec(b).unwrap_or_default();
            ea.cmp(&eb)
        });
        self
    }
}

// --------------------------------------------------------------------------
// Container.
// --------------------------------------------------------------------------

/// Which runtime semantics the capsule is built for.
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
pub enum ExecutionProfile {
    /// Tool-runtime / MCP semantics (host entropy, wall clock allowed).
    Mcp,
    /// Deterministic consensus semantics (pins RNG/time; on-chain-committable).
    Consensus,
}

/// Kind of guest payload carried.
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
pub enum PayloadKind {
    /// A RISC-V ELF.
    Elf,
    /// A risky AOT image.
    Aot,
}

/// One software-bill-of-materials entry.
#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug, Default)]
pub struct SbomEntry {
    /// Component name.
    pub name: String,
    /// Component version.
    pub version: String,
}

/// Where the capsule came from and who built it.
#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug, Default)]
pub struct Provenance {
    /// SHA-256 of the original source archive.
    pub source_sha256: [u8; 32],
    /// Free-form builder identity string.
    pub builder: String,
    /// Whether the build is reproducible.
    pub reproducible: bool,
    /// Bill of materials.
    pub sbom: Vec<SbomEntry>,
}

/// Per-invocation resource envelope.
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Envelope {
    /// Retired-instruction budget (`0` = unlimited).
    pub fuel: u64,
    /// Guest memory size in bytes.
    pub mem_bytes: u64,
    /// Wall-clock budget in milliseconds (`0` = unlimited).
    pub wall_ms: u64,
}

/// The signed portion of a capsule — everything the signature commits to.
#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
pub struct CapsuleBody {
    /// Container format version.
    pub format_version: u16,
    /// Execution profile.
    pub profile: ExecutionProfile,
    /// Human-readable capsule / tool name.
    pub name: String,
    /// Payload kind.
    pub payload_kind: PayloadKind,
    /// SHA-256 of the payload bytes (binds the signature to the payload).
    pub payload_sha256: [u8; 32],
    /// Declared permission manifest (canonicalized).
    pub manifest: ManifestSpec,
    /// Resource envelope.
    pub envelope: Envelope,
    /// Provenance.
    pub provenance: Provenance,
    /// Frozen entrypoint argv template (v2). Empty means "the host supplies the
    /// argv" (e.g. a qjs `-e` script at call time); a Python tool freezes its
    /// interpreter + source here, e.g.
    /// `["python3", "-S", "-c", "<source>"]`, so `tools/call` passes only input.
    pub entry: Vec<String>,
}

/// An unsigned, in-memory capsule ready to be signed.
#[derive(Clone, Debug)]
pub struct Capsule {
    body: CapsuleBody,
    payload: Vec<u8>,
}

impl Capsule {
    /// Assemble a capsule. The manifest is validated and canonicalized and the
    /// payload hash is computed here.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        name: impl Into<String>,
        profile: ExecutionProfile,
        payload_kind: PayloadKind,
        payload: Vec<u8>,
        manifest: ManifestSpec,
        envelope: Envelope,
        provenance: Provenance,
    ) -> Result<Self, CapsuleError> {
        manifest.validate()?;
        let manifest = manifest.canonicalized();
        let payload_sha256: [u8; 32] = Sha256::digest(&payload).into();
        Ok(Self {
            body: CapsuleBody {
                format_version: FORMAT_VERSION,
                profile,
                name: name.into(),
                payload_kind,
                payload_sha256,
                manifest,
                envelope,
                provenance,
                entry: Vec::new(),
            },
            payload,
        })
    }

    /// The (unsigned) body.
    #[must_use]
    pub fn body(&self) -> &CapsuleBody {
        &self.body
    }

    /// Freeze an entrypoint argv template into the (still-unsigned) capsule.
    #[must_use]
    pub fn with_entry(mut self, entry: Vec<String>) -> Self {
        self.body.entry = entry;
        self
    }

    /// Sign the capsule with `sk`, producing a serializable [`SignedCapsule`].
    #[must_use]
    pub fn sign(self, sk: &SigningKey) -> SignedCapsule {
        let msg = canonical_body_bytes(&self.body);
        let sig = sk.sign(&msg);
        SignedCapsule {
            body: self.body,
            payload: self.payload,
            signer: sk.verifying_key().to_bytes(),
            signature: sig.to_bytes().to_vec(),
        }
    }
}

/// A signed capsule — serializable to/from a `.capsule` container. Its payload
/// stays inert until [`verify`](SignedCapsule::verify) succeeds.
#[derive(Serialize, Deserialize, Clone)]
pub struct SignedCapsule {
    body: CapsuleBody,
    payload: Vec<u8>,
    signer: [u8; 32],
    /// ed25519 signature (64 bytes; `Vec` because serde has no array impl >32).
    signature: Vec<u8>,
}

impl SignedCapsule {
    /// The signer's ed25519 public key.
    #[must_use]
    pub fn signer(&self) -> [u8; 32] {
        self.signer
    }

    /// The body (metadata only; does not imply the signature is valid).
    #[must_use]
    pub fn unverified_body(&self) -> &CapsuleBody {
        &self.body
    }

    /// SHA-256 of the canonical body — the capsule's content commitment.
    #[must_use]
    pub fn content_hash(&self) -> [u8; 32] {
        Sha256::digest(canonical_body_bytes(&self.body)).into()
    }

    /// Encode to a `.capsule` container (magic + postcard).
    #[must_use]
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = CAPSULE_MAGIC.to_vec();
        out.extend_from_slice(&postcard::to_allocvec(self).expect("serialize capsule"));
        out
    }

    /// Decode a `.capsule` container. Does **not** verify the signature.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, CapsuleError> {
        let rest = bytes
            .strip_prefix(CAPSULE_MAGIC.as_slice())
            .ok_or(CapsuleError::BadMagic)?;
        let cap: SignedCapsule =
            postcard::from_bytes(rest).map_err(|e| CapsuleError::Decode(e.to_string()))?;
        if cap.body.format_version != FORMAT_VERSION {
            return Err(CapsuleError::Format(cap.body.format_version));
        }
        Ok(cap)
    }

    /// Validate grammar, payload hash, signer trust, and signature. `trusted`
    /// empty means "accept any valid signature" (the signer is still recorded);
    /// otherwise the signer must be in the set. On success the payload becomes
    /// accessible via the returned [`VerifiedCapsule`].
    pub fn verify(self, trusted: &[[u8; 32]]) -> Result<VerifiedCapsule, CapsuleError> {
        self.body.manifest.validate()?;
        let actual: [u8; 32] = Sha256::digest(&self.payload).into();
        if actual != self.body.payload_sha256 {
            return Err(CapsuleError::PayloadHash);
        }
        if !trusted.is_empty() && !trusted.contains(&self.signer) {
            return Err(CapsuleError::UntrustedSigner);
        }
        let vk = VerifyingKey::from_bytes(&self.signer).map_err(|_| CapsuleError::BadSignature)?;
        let sig_bytes: [u8; 64] = self
            .signature
            .as_slice()
            .try_into()
            .map_err(|_| CapsuleError::BadSignature)?;
        let sig = Signature::from_bytes(&sig_bytes);
        vk.verify_strict(&canonical_body_bytes(&self.body), &sig)
            .map_err(|_| CapsuleError::BadSignature)?;
        Ok(VerifiedCapsule { inner: self })
    }
}

/// A capsule whose signature, payload hash, and grammar have all been checked.
/// Only this type exposes the payload.
pub struct VerifiedCapsule {
    inner: SignedCapsule,
}

impl VerifiedCapsule {
    /// The verified body.
    #[must_use]
    pub fn body(&self) -> &CapsuleBody {
        &self.inner.body
    }

    /// The declared manifest.
    #[must_use]
    pub fn manifest(&self) -> &ManifestSpec {
        &self.inner.body.manifest
    }

    /// The guest payload bytes (only reachable after verification).
    #[must_use]
    pub fn payload(&self) -> &[u8] {
        &self.inner.payload
    }

    /// The frozen entrypoint argv template (empty if the host supplies argv).
    #[must_use]
    pub fn entry(&self) -> &[String] {
        &self.inner.body.entry
    }

    /// The signer's public key.
    #[must_use]
    pub fn signer(&self) -> [u8; 32] {
        self.inner.signer
    }

    /// The content commitment hash.
    #[must_use]
    pub fn content_hash(&self) -> [u8; 32] {
        self.inner.content_hash()
    }
}

/// The canonical bytes the signature commits to.
#[must_use]
pub fn canonical_body_bytes(body: &CapsuleBody) -> Vec<u8> {
    postcard::to_allocvec(body).expect("serialize body")
}

/// Derive a signing key from a 32-byte seed (deterministic; for tests/CLI).
#[must_use]
pub fn signing_key_from_seed(seed: &[u8; 32]) -> SigningKey {
    SigningKey::from_bytes(seed)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> (Capsule, SigningKey) {
        let sk = signing_key_from_seed(&[7u8; 32]);
        let manifest = ManifestSpec::new(vec![
            CapSpec::Cycles { max: 5_000_000 },
            CapSpec::File {
                paths: vec![PathSpec::Prefix("/input".into())],
                ops: FileOpsSpec { read: true, ..Default::default() },
            },
            CapSpec::Net {
                dial: vec![NetSpec { host: "api.github.com".into(), port: 443 }],
                listen: vec![],
            },
        ]);
        let cap = Capsule::new(
            "gh-search",
            ExecutionProfile::Mcp,
            PayloadKind::Elf,
            b"\x7fELF fake payload".to_vec(),
            manifest,
            Envelope { fuel: 5_000_000, mem_bytes: 1 << 26, wall_ms: 1000 },
            Provenance { builder: "risky-capsule build".into(), ..Default::default() },
        )
        .unwrap();
        (cap, sk)
    }

    #[test]
    fn round_trip_sign_verify() {
        let (cap, sk) = sample();
        let payload = cap.body().payload_sha256;
        let bytes = cap.sign(&sk).to_bytes();
        let loaded = SignedCapsule::from_bytes(&bytes).unwrap();
        let v = loaded.verify(&[sk.verifying_key().to_bytes()]).unwrap();
        assert_eq!(v.body().name, "gh-search");
        assert_eq!(v.body().payload_sha256, payload);
        assert_eq!(v.payload(), b"\x7fELF fake payload");
        assert_eq!(v.manifest().required.len(), 3);
    }

    #[test]
    fn tampered_payload_fails() {
        let (cap, sk) = sample();
        let mut bytes = cap.sign(&sk).to_bytes();
        // Flip a byte near the end (inside the payload region).
        let n = bytes.len();
        bytes[n - 2] ^= 0xff;
        // Either it fails to decode, or verify rejects it — never verifies.
        if let Ok(c) = SignedCapsule::from_bytes(&bytes) {
            assert!(c.verify(&[]).is_err(), "tampered payload must not verify");
        }
    }

    #[test]
    fn tampered_body_fails() {
        let (cap, sk) = sample();
        let signer = sk.verifying_key().to_bytes();
        let mut signed = cap.sign(&sk);
        // Mutate the manifest after signing.
        signed.body.envelope.fuel = 999_999_999;
        assert!(matches!(
            signed.verify(&[signer]),
            Err(CapsuleError::BadSignature)
        ));
    }

    #[test]
    fn untrusted_signer_rejected() {
        let (cap, sk) = sample();
        let other = signing_key_from_seed(&[9u8; 32]).verifying_key().to_bytes();
        let signed = cap.sign(&sk);
        assert!(matches!(
            signed.verify(&[other]),
            Err(CapsuleError::UntrustedSigner)
        ));
    }

    #[test]
    fn frozen_entry_round_trips() {
        // A Python tool freezes its interpreter invocation; it survives
        // sign → bytes → verify and is covered by the signature.
        let (cap, sk) = sample();
        let entry = vec!["python3".to_string(), "-S".into(), "-c".into(), "print(6*7)".into()];
        let signed = cap.with_entry(entry.clone()).sign(&sk);
        let bytes = signed.to_bytes();
        let v = SignedCapsule::from_bytes(&bytes)
            .unwrap()
            .verify(&[sk.verifying_key().to_bytes()])
            .unwrap();
        assert_eq!(v.entry(), entry.as_slice());
        // Tampering with the frozen entry breaks the signature.
        let mut tampered = SignedCapsule::from_bytes(&bytes).unwrap();
        tampered.body.entry[3] = "__import__('os').system('rm -rf /')".into();
        assert!(matches!(tampered.verify(&[]), Err(CapsuleError::BadSignature)));
    }

    #[test]
    fn from_bytes_never_panics_on_garbage() {
        // M35.3 hardening: the container parser is adversarial-input surface.
        // It must reject, never panic, on arbitrary bytes.
        for n in 0..512usize {
            let mut bytes: Vec<u8> = CAPSULE_MAGIC.to_vec();
            for i in 0..n {
                bytes.push(((n * 131 + i * 17) & 0xff) as u8);
            }
            let _ = SignedCapsule::from_bytes(&bytes); // must not panic
        }
        // Also pure garbage without the magic.
        for seed in 0..64u8 {
            let g: Vec<u8> = (0..seed as usize).map(|i| (i as u8) ^ seed).collect();
            let _ = SignedCapsule::from_bytes(&g);
        }
    }

    #[test]
    fn bad_magic_rejected() {
        assert!(matches!(
            SignedCapsule::from_bytes(b"not a capsule at all"),
            Err(CapsuleError::BadMagic)
        ));
    }

    #[test]
    fn grammar_version_enforced() {
        let mut m = ManifestSpec::empty();
        m.grammar_version = 999;
        assert!(matches!(m.validate(), Err(CapsuleError::Grammar(999))));
    }

    #[test]
    fn oversize_manifest_rejected() {
        let m = ManifestSpec::new(vec![CapSpec::Cycles { max: 1 }; MAX_CAPS + 1]);
        assert!(matches!(m.validate(), Err(CapsuleError::TooManyCaps(_, _))));
    }

    #[test]
    fn canonical_order_is_stable() {
        // Same caps, different declared order -> identical content hash.
        let a = ManifestSpec::new(vec![
            CapSpec::Cycles { max: 10 },
            CapSpec::Time { resolution_ns: 1000 },
        ]);
        let b = ManifestSpec::new(vec![
            CapSpec::Time { resolution_ns: 1000 },
            CapSpec::Cycles { max: 10 },
        ]);
        let sk = signing_key_from_seed(&[1u8; 32]);
        let mk = |m| {
            Capsule::new(
                "x",
                ExecutionProfile::Mcp,
                PayloadKind::Elf,
                b"p".to_vec(),
                m,
                Envelope::default(),
                Provenance::default(),
            )
            .unwrap()
            .sign(&sk)
            .content_hash()
        };
        assert_eq!(mk(a), mk(b), "manifest order must not change the content hash");
    }
}
