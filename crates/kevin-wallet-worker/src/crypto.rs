// SPDX-License-Identifier: AGPL-3.0-or-later

use cellmembrane_types::wallet_envelope::{
    MAX_WALLET_PAYLOAD_BYTES, NuclearEnvelope, NuclearEnvelopeMetadata, RecipientKeyAttestation,
};
use chacha20poly1305::{
    ChaCha20Poly1305, KeyInit,
    aead::{Aead, Payload},
};
use ed25519_dalek::{Signature, Verifier as _, VerifyingKey};
use hkdf::Hkdf;
use rand_core::{OsRng, RngCore};
use sha2::Sha256;
use thiserror::Error;
use x25519_dalek::{PublicKey, StaticSecret};
use zeroize::{Zeroize, Zeroizing};

/// Local encryption failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum CryptoError {
    /// Recipient statement or signature is invalid.
    #[error("recipient attestation invalid")]
    InvalidAttestation,
    /// Plaintext exceeds the protocol maximum.
    #[error("wallet plaintext is too large")]
    PayloadTooLarge,
    /// Key derivation or encryption failed.
    #[error("wallet encryption failed")]
    EncryptionFailed,
}

/// Validate a recipient key statement and its `BearDog` Ed25519 signature.
///
/// # Errors
///
/// Fails for an invalid statement, expiry, untrusted key, or signature.
pub fn verify_recipient_attestation(
    attestation: &RecipientKeyAttestation,
    now: u64,
    beardog_public_key: &[u8; 32],
) -> Result<(), CryptoError> {
    attestation
        .validate(now)
        .map_err(|_| CryptoError::InvalidAttestation)?;
    let key = VerifyingKey::from_bytes(beardog_public_key)
        .map_err(|_| CryptoError::InvalidAttestation)?;
    let signature = Signature::from_slice(&attestation.beardog_signature)
        .map_err(|_| CryptoError::InvalidAttestation)?;
    key.verify(&attestation.signing_bytes(), &signature)
        .map_err(|_| CryptoError::InvalidAttestation)
}

/// Encrypt wallet bytes locally using ephemeral X25519, HKDF-SHA256, and
/// ChaCha20-Poly1305. The supplied plaintext buffer is zeroized on every return.
///
/// Provider and capability handle must already be explicitly present in
/// `metadata`; they are authenticated as AEAD associated data. There is no
/// plaintext fallback.
///
/// # Errors
///
/// Fails if the recipient attestation is invalid, plaintext is too large, or
/// cryptography fails.
pub fn encrypt_wallet(
    plaintext: &mut [u8],
    mut metadata: NuclearEnvelopeMetadata,
    recipient: &RecipientKeyAttestation,
    beardog_public_key: &[u8; 32],
    now: u64,
) -> Result<NuclearEnvelope, CryptoError> {
    let result = (|| {
        if plaintext.len() > MAX_WALLET_PAYLOAD_BYTES {
            return Err(CryptoError::PayloadTooLarge);
        }
        verify_recipient_attestation(recipient, now, beardog_public_key)?;
        if metadata.recipient_key_id != recipient.key_id
            || metadata.recipient_key_epoch != recipient.key_epoch
        {
            return Err(CryptoError::InvalidAttestation);
        }
        metadata
            .validate(now)
            .map_err(|_| CryptoError::EncryptionFailed)?;

        let ephemeral_secret = StaticSecret::random_from_rng(OsRng);
        let ephemeral_public = PublicKey::from(&ephemeral_secret);
        let recipient_public = PublicKey::from(recipient.public_key);
        let shared = Zeroizing::new(
            ephemeral_secret
                .diffie_hellman(&recipient_public)
                .to_bytes(),
        );
        if shared.as_ref() == [0; 32] {
            return Err(CryptoError::InvalidAttestation);
        }

        OsRng.fill_bytes(&mut metadata.nonce);
        let aad = metadata.authenticated_bytes();
        let hkdf = Hkdf::<Sha256>::new(Some(&aad), shared.as_ref());
        let mut key = Zeroizing::new([0_u8; 32]);
        hkdf.expand(b"cellmembrane.wallet-envelope.key.v1", key.as_mut())
            .map_err(|_| CryptoError::EncryptionFailed)?;
        let cipher = ChaCha20Poly1305::new_from_slice(key.as_ref())
            .map_err(|_| CryptoError::EncryptionFailed)?;
        let ciphertext = cipher
            .encrypt(
                (&metadata.nonce).into(),
                Payload {
                    msg: plaintext,
                    aad: &aad,
                },
            )
            .map_err(|_| CryptoError::EncryptionFailed)?;
        key.zeroize();

        Ok(NuclearEnvelope {
            metadata,
            ephemeral_public_key: ephemeral_public.to_bytes(),
            ciphertext,
        })
    })();
    plaintext.zeroize();
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use cellmembrane_types::wallet_envelope::{
        NUCLEAR_ENVELOPE_SCHEMA, RECIPIENT_KEY_SCHEMA, WALLET_ENVELOPE_VERSION,
    };
    use ed25519_dalek::{Signer, SigningKey};

    #[test]
    fn invalid_beardog_signature_is_rejected_and_plaintext_zeroized() {
        let now = 1_800_000_000;
        let beardog = SigningKey::from_bytes(&[7; 32]);
        let recipient_secret = StaticSecret::from([8; 32]);
        let mut attestation = RecipientKeyAttestation {
            schema: RECIPIENT_KEY_SCHEMA.into(),
            version: WALLET_ENVELOPE_VERSION,
            key_id: "key-1".into(),
            key_epoch: 1,
            public_key: PublicKey::from(&recipient_secret).to_bytes(),
            valid_from: now,
            expires_at: now + 60,
            beardog_signature: vec![0; 64],
        };
        attestation.beardog_signature = beardog
            .sign(&attestation.signing_bytes())
            .to_bytes()
            .to_vec();
        attestation.beardog_signature[0] ^= 1;
        let metadata = NuclearEnvelopeMetadata {
            schema: NUCLEAR_ENVELOPE_SCHEMA.into(),
            version: WALLET_ENVELOPE_VERSION,
            envelope_id: [1; 16],
            recipient_key_id: "key-1".into(),
            recipient_key_epoch: 1,
            capability_handle: "explicit-handle".into(),
            provider: "explicit-provider".into(),
            created_at: now,
            expires_at: now + 60,
            nonce: [0; 12],
        };
        let mut plaintext = b"secret".to_vec();
        assert!(matches!(
            encrypt_wallet(
                &mut plaintext,
                metadata,
                &attestation,
                &beardog.verifying_key().to_bytes(),
                now,
            ),
            Err(CryptoError::InvalidAttestation)
        ));
        assert_eq!(plaintext, vec![0; 6]);
    }
}
