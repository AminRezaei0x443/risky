//! Signed capsule packages: a guest payload together with its declared
//! capability manifest, resource envelope, and provenance, signed with
//! Ed25519.
//!
//! **Status:** experimental. The container format ([`FORMAT_VERSION`]) and
//! the capability grammar ([`GRAMMAR_VERSION`]) may change incompatibly.
//!
//! # Contents
//!
//! - This module: the wire-stable grammar ([`CapSpec`], [`ManifestSpec`]) and
//!   the container types [`Capsule`] (unsigned), [`SignedCapsule`] (decoded,
//!   not yet verified), and [`VerifiedCapsule`].
//! - [`policy`]: host grant ceilings, effective-grant computation, and
//!   manifest diffs.
//! - [`registry`]: a directory of capsule files, checked against a trusted
//!   signer set on push and pull and against a policy on pull.
//! - [`broker`]: a host-side model of egress authorization and credential
//!   injection.
//! - [`authoring`]: the JSON tool manifest accepted by the `capsule build`
//!   commands.
//!
//! This crate does not depend on `risky-runtime` and enforces nothing at run
//! time. `risky-gateway` converts a manifest into runtime capabilities; what
//! the runtime then enforces is described in the `risky-runtime` docs.
//!
//! # Trust model
//!
//! [`SignedCapsule::from_bytes`] only decodes; the payload is not reachable
//! from a `SignedCapsule`. [`SignedCapsule::verify`] checks, in order, the
//! manifest grammar version and size, the payload hash, membership of the
//! signer in the caller's trusted set, and the Ed25519 signature over the
//! canonical body bytes, and only then returns a [`VerifiedCapsule`], the type
//! that exposes the payload.
//!
//! A valid signature shows that the holder of the signing key produced this
//! body and payload. It says nothing about what the payload does. **Calling
//! `verify` with an empty trusted set accepts any correctly signed capsule,
//! including one self-signed by an attacker**; pass the keys you trust
//! whenever the signer matters.
//!
//! # Canonical bytes
//!
//! The signature covers the `postcard` encoding of [`CapsuleBody`], which
//! includes the SHA-256 of the payload. [`Capsule::new`] sorts the manifest's
//! caps by their encoding, so declaration order does not change the bytes.
//! [`SignedCapsule::content_hash`] is the SHA-256 of those bytes; it does not
//! cover the signer key or signature.
//!
//! ```
//! use risky_capsule::{
//!     Capsule, CapSpec, Envelope, ExecutionProfile, ManifestSpec, PayloadKind, Provenance,
//!     SignedCapsule, signing_key_from_seed,
//! };
//!
//! // Use a secret, random seed in practice: it is the signing key.
//! let key = signing_key_from_seed(&[7; 32]);
//! let capsule = Capsule::new(
//!     "echo",
//!     ExecutionProfile::Mcp,
//!     PayloadKind::Elf,
//!     b"\x7fELF...".to_vec(),
//!     ManifestSpec::new(vec![CapSpec::Cycles { max: 1_000_000 }]),
//!     Envelope { fuel: 1_000_000, mem_bytes: 64 << 20, wall_ms: 1_000 },
//!     Provenance::default(),
//! )?;
//! let bytes = capsule.sign(&key).to_bytes();
//!
//! let trusted = [key.verifying_key().to_bytes()];
//! let verified = SignedCapsule::from_bytes(&bytes)?.verify(&trusted)?;
//! assert_eq!(verified.body().name, "echo");
//! assert_eq!(verified.payload(), b"\x7fELF...");
//! # Ok::<(), risky_capsule::CapsuleError>(())
//! ```

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};

pub mod authoring;
pub mod broker;
pub mod policy;
pub mod registry;

/// Magic prefix of a `.capsule` file.
pub const CAPSULE_MAGIC: &[u8; 8] = b"RISKYCAP";
/// Container format version that this build writes and accepts.
/// [`SignedCapsule::from_bytes`] rejects any other version.
pub const FORMAT_VERSION: u16 = 2;
/// Capability-grammar version that this build writes and accepts
/// ([`ManifestSpec::grammar_version`]).
pub const GRAMMAR_VERSION: u16 = 1;
/// Maximum number of caps [`ManifestSpec::validate`] accepts.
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
    /// The container body is not a valid `postcard` encoding.
    #[error("decode error: {0}")]
    Decode(String),
    /// Manifest declares more caps than [`MAX_CAPS`].
    #[error("manifest too large: {0} caps (max {1})")]
    TooManyCaps(usize, usize),
    /// The payload's SHA-256 differs from `payload_sha256` in the body.
    #[error("payload hash mismatch")]
    PayloadHash,
    /// The signer key is not a valid Ed25519 point, the signature is not
    /// 64 bytes, or strict Ed25519 verification of the canonical body fails.
    #[error("signature invalid")]
    BadSignature,
    /// The trusted set passed to `verify` is non-empty and does not contain
    /// the signer's key.
    #[error("untrusted signer")]
    UntrustedSigner,
}

// --------------------------------------------------------------------------
// Capability grammar. Mirrors runtime `Cap`/`Caps` but is an independent,
// versioned schema so the format is decoupled from runtime types.
// --------------------------------------------------------------------------

/// A half-open guest address range `[start, end)`.
#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
pub struct RangeSpec {
    /// Inclusive lower bound.
    pub start: u64,
    /// Exclusive upper bound.
    pub end: u64,
}

/// Path pattern for [`CapSpec::File`], over paths as the guest names them.
///
/// `risky-gateway` maps these one-to-one to `risky_runtime::PathPattern`;
/// the runtime matches them against normalized guest paths.
/// [`policy::path_covers`] defines coverage between patterns.
#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
pub enum PathSpec {
    /// Exactly this path string.
    Exact(String),
    /// Any path string starting with this one.
    Prefix(String),
    /// Shell-style glob (`*`, `?`).
    Glob(String),
}

/// File operations on matching paths. `risky-runtime` checks them when a
/// path is opened, unlinked, or stat'ed; see `risky_runtime::FileOps`.
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct FileOpsSpec {
    /// Read file contents.
    pub read: bool,
    /// Write, create, or truncate files.
    pub write: bool,
    /// Query metadata.
    pub stat: bool,
}

/// A network endpoint: host name and port.
///
/// In [`policy`] and [`broker`], a `host` of `"*"` matches any host and a
/// `port` of 0 matches any port. `risky-gateway` maps a `NetSpec` to a
/// literal `risky_runtime::NetTarget::Host`, where neither is a wildcard.
#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
pub struct NetSpec {
    /// Host name as the guest requests it, or `"*"`.
    pub host: String,
    /// Port, or 0 for any.
    pub port: u16,
}

/// Declared randomness source.
#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
pub enum RngSpec {
    /// Host entropy.
    HostEntropy,
    /// A deterministic stream from this seed.
    Seed(u64),
}

/// One capability a capsule declares it requires, or (in a
/// [`policy::Policy`]) one the host is willing to grant.
///
/// The variants mirror `risky_runtime::Cap`. Declaring a capability does not
/// enforce anything; see the crate docs.
#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
pub enum CapSpec {
    /// Readable and writable guest address ranges.
    Mem {
        /// Readable range.
        read: RangeSpec,
        /// Writable range.
        write: RangeSpec,
    },
    /// Files matching `paths`, with operations `ops`.
    File {
        /// Path matchers.
        paths: Vec<PathSpec>,
        /// Allowed operations.
        ops: FileOpsSpec,
    },
    /// Endpoints to dial and ports to listen on.
    Net {
        /// Endpoints the guest may dial.
        dial: Vec<NetSpec>,
        /// Host ports the guest may bind.
        listen: Vec<u16>,
    },
    /// Allowlist of child module hashes. `risky-gateway` drops this kind
    /// when converting to runtime caps.
    Spawn {
        /// Allowed child module hashes.
        children: Vec<[u8; 32]>,
    },
    /// Clock access at the given resolution.
    Time {
        /// Nanosecond granularity.
        resolution_ns: u64,
    },
    /// Randomness source.
    Rng {
        /// Source.
        source: RngSpec,
    },
    /// Retired-instruction budget (`0` = unlimited). `risky-gateway` uses
    /// the first `Cycles` cap of the effective manifest as the runtime's
    /// instruction limit.
    Cycles {
        /// Max retired instructions.
        max: u64,
    },
}

/// A list of capabilities with its grammar version: the manifest a capsule
/// declares, or an effective grant computed by [`policy::Policy::restrict`].
#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
pub struct ManifestSpec {
    /// Grammar version this manifest was written against.
    pub grammar_version: u16,
    /// The caps. [`Capsule::new`] stores them canonicalized.
    pub required: Vec<CapSpec>,
}

impl ManifestSpec {
    /// A manifest requiring `required`, tagged with the current grammar version.
    #[must_use]
    pub fn new(required: Vec<CapSpec>) -> Self {
        Self { grammar_version: GRAMMAR_VERSION, required }
    }

    /// A manifest declaring no capabilities.
    #[must_use]
    pub fn empty() -> Self {
        Self::new(Vec::new())
    }

    /// Check the grammar version and the number of caps.
    ///
    /// # Errors
    ///
    /// [`CapsuleError::Grammar`] if `grammar_version` is not
    /// [`GRAMMAR_VERSION`]; [`CapsuleError::TooManyCaps`] if there are more
    /// than [`MAX_CAPS`] caps.
    pub fn validate(&self) -> Result<(), CapsuleError> {
        if self.grammar_version != GRAMMAR_VERSION {
            return Err(CapsuleError::Grammar(self.grammar_version));
        }
        if self.required.len() > MAX_CAPS {
            return Err(CapsuleError::TooManyCaps(self.required.len(), MAX_CAPS));
        }
        Ok(())
    }

    /// Sort the caps by their `postcard` encoding, so manifests that differ
    /// only in order encode identically. Duplicates are kept, and caps that
    /// are equivalent but written differently (for example the same paths in
    /// another order) still encode differently.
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

/// The execution semantics the capsule's author intends. Signed metadata
/// only: nothing in this workspace enforces it, and `risky-gateway` ignores
/// it.
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
pub enum ExecutionProfile {
    /// An MCP tool, which may use host entropy and the wall clock.
    Mcp,
    /// A deterministic run, intended to use only seeded randomness and no
    /// host clock.
    Consensus,
}

/// Declared format of the payload. `risky-gateway` ignores this and
/// always parses the payload as an ELF.
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
pub enum PayloadKind {
    /// An RV64 ELF executable.
    Elf,
    /// An ahead-of-time compiled image. Nothing in this workspace loads
    /// this kind.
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

/// Builder-supplied provenance. Covered by the signature but not verified:
/// every field is the signer's claim.
#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug, Default)]
pub struct Provenance {
    /// Claimed SHA-256 of the source archive.
    pub source_sha256: [u8; 32],
    /// Free-form builder identity.
    pub builder: String,
    /// Claimed reproducibility of the build.
    pub reproducible: bool,
    /// Claimed bill of materials.
    pub sbom: Vec<SbomEntry>,
}

/// Declared resource needs for one invocation. Signed metadata; how it is
/// applied is up to the host. The `risky-gateway` CLI uses `mem_bytes` for
/// registered tools; `fuel` and `wall_ms` are not applied by the gateway.
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Envelope {
    /// Retired-instruction budget (`0` = unlimited).
    pub fuel: u64,
    /// Guest memory size in bytes (`0` = unspecified).
    pub mem_bytes: u64,
    /// Wall-clock budget in milliseconds (`0` = unlimited).
    pub wall_ms: u64,
}

/// The signed part of a capsule. The signature covers its canonical
/// encoding ([`canonical_body_bytes`]); the payload is covered through
/// `payload_sha256`.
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
    /// SHA-256 of the payload bytes.
    pub payload_sha256: [u8; 32],
    /// Declared capability manifest, canonicalized.
    pub manifest: ManifestSpec,
    /// Declared resource envelope.
    pub envelope: Envelope,
    /// Provenance.
    pub provenance: Provenance,
    /// Signed argv for starting the payload, for example
    /// `["python3", "-S", "-c", "<source>"]` for an interpreter with frozen
    /// tool source. Empty means the host chooses the argv. `risky-gateway`
    /// runs a non-empty entry as-is and does not append the caller's
    /// script.
    pub entry: Vec<String>,
}

/// An unsigned capsule. Build with [`Capsule::new`], then
/// [`sign`](Capsule::sign).
#[derive(Clone, Debug)]
pub struct Capsule {
    body: CapsuleBody,
    payload: Vec<u8>,
}

impl Capsule {
    /// Assemble a capsule with [`FORMAT_VERSION`] and an empty `entry`.
    /// The manifest is validated and canonicalized and the payload hash is
    /// computed.
    ///
    /// # Errors
    ///
    /// As for [`ManifestSpec::validate`].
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

    /// The body that [`sign`](Self::sign) will sign.
    #[must_use]
    pub fn body(&self) -> &CapsuleBody {
        &self.body
    }

    /// Set [`CapsuleBody::entry`].
    #[must_use]
    pub fn with_entry(mut self, entry: Vec<String>) -> Self {
        self.body.entry = entry;
        self
    }

    /// Sign the canonical body with `sk` (Ed25519, deterministic) and record
    /// `sk`'s public key as the signer.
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

/// A decoded capsule whose signature has not been checked. The payload is
/// reachable only through [`verify`](SignedCapsule::verify).
#[derive(Serialize, Deserialize, Clone)]
pub struct SignedCapsule {
    body: CapsuleBody,
    payload: Vec<u8>,
    signer: [u8; 32],
    /// ed25519 signature (64 bytes; `Vec` because serde has no array impl >32).
    signature: Vec<u8>,
}

impl SignedCapsule {
    /// The signer's Ed25519 public key, as recorded in the container. Not
    /// authenticated until `verify` succeeds.
    #[must_use]
    pub fn signer(&self) -> [u8; 32] {
        self.signer
    }

    /// The body. Not authenticated: treat every field as untrusted until
    /// `verify` succeeds.
    #[must_use]
    pub fn unverified_body(&self) -> &CapsuleBody {
        &self.body
    }

    /// SHA-256 of [`canonical_body_bytes`] of the body. Equal for the same
    /// body signed by different keys.
    #[must_use]
    pub fn content_hash(&self) -> [u8; 32] {
        Sha256::digest(canonical_body_bytes(&self.body)).into()
    }

    /// Encode as a `.capsule` file: [`CAPSULE_MAGIC`] followed by the
    /// `postcard` encoding of the signed capsule.
    #[must_use]
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = CAPSULE_MAGIC.to_vec();
        out.extend_from_slice(&postcard::to_allocvec(self).expect("serialize capsule"));
        out
    }

    /// Decode a `.capsule` file. Checks only the magic, the encoding, and
    /// the container format version; does **not** verify anything else.
    /// Bytes after the encoded capsule are ignored.
    ///
    /// # Errors
    ///
    /// [`CapsuleError::BadMagic`], [`CapsuleError::Decode`], or
    /// [`CapsuleError::Format`].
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

    /// Verify the capsule and unlock its payload.
    ///
    /// If `trusted` is non-empty, the signer must be one of its keys. If it
    /// is empty, **any** correctly signed capsule is accepted, including a
    /// self-signed one; this only checks integrity relative to the embedded
    /// key.
    ///
    /// # Errors
    ///
    /// Checked in this order: [`CapsuleError::Grammar`] or
    /// [`CapsuleError::TooManyCaps`] for the manifest,
    /// [`CapsuleError::PayloadHash`], [`CapsuleError::UntrustedSigner`], and
    /// [`CapsuleError::BadSignature`].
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

/// A capsule that passed [`SignedCapsule::verify`] against the caller's
/// trusted set. Only this type exposes the payload.
pub struct VerifiedCapsule {
    inner: SignedCapsule,
}

impl VerifiedCapsule {
    /// The body.
    #[must_use]
    pub fn body(&self) -> &CapsuleBody {
        &self.inner.body
    }

    /// The declared manifest.
    #[must_use]
    pub fn manifest(&self) -> &ManifestSpec {
        &self.inner.body.manifest
    }

    /// The payload bytes.
    #[must_use]
    pub fn payload(&self) -> &[u8] {
        &self.inner.payload
    }

    /// [`CapsuleBody::entry`].
    #[must_use]
    pub fn entry(&self) -> &[String] {
        &self.inner.body.entry
    }

    /// The signer's Ed25519 public key.
    #[must_use]
    pub fn signer(&self) -> [u8; 32] {
        self.inner.signer
    }

    /// [`SignedCapsule::content_hash`].
    #[must_use]
    pub fn content_hash(&self) -> [u8; 32] {
        self.inner.content_hash()
    }
}

/// The `postcard` encoding of `body`, which is what the signature covers.
#[must_use]
pub fn canonical_body_bytes(body: &CapsuleBody) -> Vec<u8> {
    postcard::to_allocvec(body).expect("serialize body")
}

/// The Ed25519 signing key for a 32-byte seed. The seed *is* the secret
/// key: generate it randomly and keep it private.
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
        // hardening: the container parser is adversarial-input surface.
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
