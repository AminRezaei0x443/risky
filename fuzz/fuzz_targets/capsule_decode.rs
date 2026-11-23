#![no_main]
//! Fuzz signed capsule decoding and verification.
//!
//! Capsules arrive from outside the host, so decoding and verification must
//! return a typed error rather than panic. A decoded capsule must re-encode
//! to bytes that decode to the same encoding. Verification is attempted both
//! with no trusted signers and with the capsule's own signer, which reaches
//! the manifest, payload digest, and signature checks.
use libfuzzer_sys::fuzz_target;
use risky_capsule::SignedCapsule;

fuzz_target!(|data: &[u8]| {
    let Ok(capsule) = SignedCapsule::from_bytes(data) else {
        return;
    };
    let encoded = capsule.to_bytes();
    let again = SignedCapsule::from_bytes(&encoded).expect("re-encoded capsule decodes");
    assert_eq!(again.to_bytes(), encoded, "encoding is not stable");
    let signer = capsule.signer();
    let _ = again.verify(&[]);
    let _ = capsule.verify(&[signer]);
});
