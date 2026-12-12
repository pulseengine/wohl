//! Real Ed25519 manifest-signature backend (SWREQ-OTA-002).
//!
//! The OTA core stays crypto-free; this module is the one
//! [`SignatureVerifier`] implementation a shipping path may use. The
//! [`crate::engine::AlwaysAccept`] stub is for tests and bounded model
//! checking only.
//!
//! The signature is verified over [`OtaManifest::signed_bytes`] — the
//! canonical 44-byte little-endian header — with `verify_strict`, which
//! additionally rejects small-order verifying keys and non-canonical
//! signatures (signature malleability).

use crate::engine::{OtaManifest, SignatureVerifier};
use ed25519_dalek::{Signature, VerifyingKey};

/// Ed25519 verifier holding the update-signing public key (32 bytes,
/// typically baked into the bootloader image).
#[derive(Clone, Copy, Debug)]
pub struct Ed25519Verifier {
    verifying_key: [u8; 32],
}

impl Ed25519Verifier {
    pub const fn new(verifying_key: [u8; 32]) -> Self {
        Self { verifying_key }
    }
}

impl SignatureVerifier for Ed25519Verifier {
    /// Pure and panic-free: every failure path — a key that is not a
    /// valid curve point, a signature slice of the wrong length, or a
    /// signature that does not verify — returns `false`.
    fn verify(&self, manifest: &OtaManifest, signature: &[u8]) -> bool {
        let Ok(key) = VerifyingKey::from_bytes(&self.verifying_key) else {
            return false;
        };
        let Ok(sig_bytes) = <&[u8; 64]>::try_from(signature) else {
            return false;
        };
        let sig = Signature::from_bytes(sig_bytes);
        key.verify_strict(&manifest.signed_bytes(), &sig).is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::{
        MAX_SIG_BYTES, OtaCore, OtaError, OtaState, SIG_ALG_ED25519, Slot, TEST_TARGET,
    };
    use ed25519_dalek::{Signer, SigningKey};

    /// Deterministic test key — fixed seed, no RNG.
    fn test_key() -> SigningKey {
        SigningKey::from_bytes(&[0x42u8; 32])
    }

    fn signed_manifest(key: &SigningKey, sha256: [u8; 32]) -> OtaManifest {
        let mut m = OtaManifest {
            version: 1,
            size_bytes: 64,
            sha256,
            target: TEST_TARGET,
            sig_alg: SIG_ALG_ED25519,
            sig_len: 64,
            signature: [0u8; MAX_SIG_BYTES],
        };
        let sig = key.sign(&m.signed_bytes());
        m.signature[..64].copy_from_slice(&sig.to_bytes());
        m
    }

    fn run_update(core: &mut OtaCore, m: OtaManifest) {
        core.start_download(m).unwrap();
        core.write_chunk(64).unwrap();
        core.finish_download().unwrap();
    }

    // rivet: verifies SWREQ-OTA-002
    #[test]
    fn genuine_signature_verifies_end_to_end() {
        let key = test_key();
        let digest = [0xABu8; 32];
        let m = signed_manifest(&key, digest);
        let verifier = Ed25519Verifier::new(key.verifying_key().to_bytes());

        let mut core = OtaCore::new(Slot::A, TEST_TARGET, 0, None);
        run_update(&mut core, m);
        core.verify(&verifier, &digest).unwrap();
        assert_eq!(core.state(), OtaState::Ready { slot: Slot::B });
        core.swap().unwrap();
        assert_eq!(core.active_slot(), Slot::B);
    }

    // rivet: verifies SWREQ-OTA-002
    #[test]
    fn tampered_manifest_is_refused() {
        let key = test_key();
        let digest = [0xABu8; 32];
        let verifier = Ed25519Verifier::new(key.verifying_key().to_bytes());

        // Tamper with each signed header field after signing.
        let mut tampered_hash = signed_manifest(&key, digest);
        tampered_hash.sha256[0] ^= 0x01;
        let mut tampered_size = signed_manifest(&key, digest);
        tampered_size.size_bytes = 128;
        let mut tampered_sig = signed_manifest(&key, digest);
        tampered_sig.signature[5] ^= 0x01;

        for (m, supplied_digest) in [
            (tampered_hash, tampered_hash.sha256),
            (tampered_size, digest),
            (tampered_sig, digest),
        ] {
            let mut core = OtaCore::new(Slot::A, TEST_TARGET, 0, None);
            core.start_download(m).unwrap();
            let mut left = m.size_bytes;
            while left > 0 {
                let n = left.min(crate::engine::MAX_CHUNK_BYTES);
                core.write_chunk(n).unwrap();
                left -= n;
            }
            core.finish_download().unwrap();
            assert_eq!(
                core.verify(&verifier, &supplied_digest),
                Err(OtaError::BadSignature)
            );
            assert_eq!(core.state(), OtaState::Idle);
        }

        // Wrong key refuses a genuine signature.
        let other = SigningKey::from_bytes(&[0x43u8; 32]);
        let wrong_verifier = Ed25519Verifier::new(other.verifying_key().to_bytes());
        let m = signed_manifest(&key, digest);
        let mut core = OtaCore::new(Slot::A, TEST_TARGET, 0, None);
        run_update(&mut core, m);
        assert_eq!(
            core.verify(&wrong_verifier, &digest),
            Err(OtaError::BadSignature)
        );
        assert_eq!(core.state(), OtaState::Idle);
    }
}
