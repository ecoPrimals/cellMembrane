// SPDX-License-Identifier: AGPL-3.0-or-later

//! Strict, secret-free wire types for nuclear wallet delivery.

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Nuclear wallet envelope schema identifier.
pub const NUCLEAR_ENVELOPE_SCHEMA: &str = "cellmembrane.wallet-envelope";
/// `MitoBeacon` recipient-key statement schema identifier.
pub const RECIPIENT_KEY_SCHEMA: &str = "cellmembrane.recipient-key";
/// `MitoBeacon` delivery receipt schema identifier.
pub const DELIVERY_RECEIPT_SCHEMA: &str = "cellmembrane.delivery-receipt";
/// Current schema version.
pub const WALLET_ENVELOPE_VERSION: u16 = 1;
/// Maximum plaintext wallet payload.
pub const MAX_WALLET_PAYLOAD_BYTES: usize = 65_536;
/// Maximum capability-handle length.
pub const MAX_CAPABILITY_HANDLE_BYTES: usize = 128;
/// Maximum provider label length.
pub const MAX_PROVIDER_BYTES: usize = 64;
/// Maximum recipient key identifier length.
pub const MAX_KEY_ID_BYTES: usize = 64;
/// Maximum accepted lifetime for an envelope.
pub const MAX_ENVELOPE_LIFETIME_SECS: u64 = 300;
/// Maximum accepted lifetime for a recipient-key attestation.
pub const MAX_RECIPIENT_KEY_ATTESTATION_LIFETIME_SECS: u64 = 86_400;
/// Maximum accepted clock lead.
pub const MAX_FUTURE_SKEW_SECS: u64 = 30;

/// Validation failure for a wallet envelope wire type.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum WalletEnvelopeValidationError {
    /// Schema or version is unsupported.
    #[error("unsupported wallet envelope schema")]
    UnsupportedSchema,
    /// A bounded field is empty or too large.
    #[error("wallet envelope field length is invalid")]
    InvalidFieldLength,
    /// The payload exceeds the protocol maximum.
    #[error("wallet envelope payload is too large")]
    PayloadTooLarge,
    /// A timestamp range is invalid.
    #[error("wallet envelope timestamp range is invalid")]
    InvalidTimeRange,
    /// A timestamp is too far in the future.
    #[error("wallet envelope timestamp is in the future")]
    FutureTimestamp,
    /// The object is expired.
    #[error("wallet envelope object is expired")]
    Expired,
    /// A key epoch is invalid.
    #[error("recipient key epoch is invalid")]
    InvalidKeyEpoch,
    /// A key is cryptographically invalid.
    #[error("recipient public key is invalid")]
    InvalidPublicKey,
}

/// Metadata authenticated as AEAD associated data.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NuclearEnvelopeMetadata {
    /// Schema identifier.
    pub schema: String,
    /// Schema version.
    pub version: u16,
    /// Globally unique envelope identifier.
    pub envelope_id: [u8; 16],
    /// Recipient key identifier.
    pub recipient_key_id: String,
    /// Monotonically increasing recipient key epoch.
    pub recipient_key_epoch: u64,
    /// Opaque capability handle; never an address or identity.
    pub capability_handle: String,
    /// Provider class label.
    pub provider: String,
    /// Unix creation timestamp.
    pub created_at: u64,
    /// Unix expiration timestamp.
    pub expires_at: u64,
    /// One-time ChaCha20-Poly1305 nonce.
    pub nonce: [u8; 12],
}

impl NuclearEnvelopeMetadata {
    /// Validate bounded fields and timestamps against `now`.
    ///
    /// # Errors
    ///
    /// Returns an error when a field, schema, epoch, or timestamp is invalid.
    pub fn validate(&self, now: u64) -> Result<(), WalletEnvelopeValidationError> {
        validate_schema(&self.schema, self.version, NUCLEAR_ENVELOPE_SCHEMA)?;
        validate_text(&self.recipient_key_id, MAX_KEY_ID_BYTES)?;
        validate_text(&self.capability_handle, MAX_CAPABILITY_HANDLE_BYTES)?;
        validate_text(&self.provider, MAX_PROVIDER_BYTES)?;
        validate_epoch(self.recipient_key_epoch)?;
        validate_times(
            self.created_at,
            self.expires_at,
            now,
            MAX_ENVELOPE_LIFETIME_SECS,
        )
    }

    /// Produce the canonical authenticated binary representation.
    #[must_use]
    pub fn authenticated_bytes(&self) -> Vec<u8> {
        let mut encoded = Vec::with_capacity(256);
        append_domain(&mut encoded, b"cellmembrane.wallet-envelope.aad.v1");
        append_bytes(&mut encoded, self.schema.as_bytes());
        encoded.extend_from_slice(&self.version.to_be_bytes());
        encoded.extend_from_slice(&self.envelope_id);
        append_bytes(&mut encoded, self.recipient_key_id.as_bytes());
        encoded.extend_from_slice(&self.recipient_key_epoch.to_be_bytes());
        append_bytes(&mut encoded, self.capability_handle.as_bytes());
        append_bytes(&mut encoded, self.provider.as_bytes());
        encoded.extend_from_slice(&self.created_at.to_be_bytes());
        encoded.extend_from_slice(&self.expires_at.to_be_bytes());
        encoded.extend_from_slice(&self.nonce);
        encoded
    }
}

/// End-to-end sealed nuclear envelope.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NuclearEnvelope {
    /// Authenticated delivery metadata.
    pub metadata: NuclearEnvelopeMetadata,
    /// Per-envelope ephemeral X25519 public key.
    pub ephemeral_public_key: [u8; 32],
    /// ChaCha20-Poly1305 ciphertext followed by its authentication tag.
    pub ciphertext: Vec<u8>,
}

impl NuclearEnvelope {
    /// Validate the complete untrusted wire object.
    ///
    /// # Errors
    ///
    /// Returns an error when metadata, key material, or payload length is invalid.
    pub fn validate(&self, now: u64) -> Result<(), WalletEnvelopeValidationError> {
        self.metadata.validate(now)?;
        if self.ephemeral_public_key == [0; 32] {
            return Err(WalletEnvelopeValidationError::InvalidPublicKey);
        }
        if self.ciphertext.len() < 16
            || self.ciphertext.len() > MAX_WALLET_PAYLOAD_BYTES.saturating_add(16)
        {
            return Err(WalletEnvelopeValidationError::PayloadTooLarge);
        }
        Ok(())
    }
}

/// BearDog-signed recipient X25519 key statement carried by `MitoBeacon`.
///
/// The type deliberately contains no secret, network address, or recipient identity.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecipientKeyAttestation {
    /// Schema identifier.
    pub schema: String,
    /// Schema version.
    pub version: u16,
    /// Opaque key identifier.
    pub key_id: String,
    /// Monotonically increasing rotation epoch.
    pub key_epoch: u64,
    /// Recipient X25519 public key.
    pub public_key: [u8; 32],
    /// Unix timestamp at which this key becomes valid.
    pub valid_from: u64,
    /// Unix timestamp at which this key expires.
    pub expires_at: u64,
    /// `BearDog` Ed25519 signature over `signing_bytes()`.
    pub beardog_signature: Vec<u8>,
}

impl RecipientKeyAttestation {
    /// Validate the statement without verifying its `BearDog` signature.
    ///
    /// # Errors
    ///
    /// Returns an error when a field, key, epoch, or timestamp is invalid.
    pub fn validate(&self, now: u64) -> Result<(), WalletEnvelopeValidationError> {
        validate_schema(&self.schema, self.version, RECIPIENT_KEY_SCHEMA)?;
        validate_text(&self.key_id, MAX_KEY_ID_BYTES)?;
        validate_epoch(self.key_epoch)?;
        if self.public_key == [0; 32] {
            return Err(WalletEnvelopeValidationError::InvalidPublicKey);
        }
        if self.beardog_signature.len() != 64 {
            return Err(WalletEnvelopeValidationError::InvalidFieldLength);
        }
        validate_times(
            self.valid_from,
            self.expires_at,
            now,
            MAX_RECIPIENT_KEY_ATTESTATION_LIFETIME_SECS,
        )
    }

    /// Canonical binary bytes covered by the `BearDog` signature.
    #[must_use]
    pub fn signing_bytes(&self) -> Vec<u8> {
        let mut encoded = Vec::with_capacity(160);
        append_domain(&mut encoded, b"cellmembrane.recipient-key.signature.v1");
        append_bytes(&mut encoded, self.schema.as_bytes());
        encoded.extend_from_slice(&self.version.to_be_bytes());
        append_bytes(&mut encoded, self.key_id.as_bytes());
        encoded.extend_from_slice(&self.key_epoch.to_be_bytes());
        encoded.extend_from_slice(&self.public_key);
        encoded.extend_from_slice(&self.valid_from.to_be_bytes());
        encoded.extend_from_slice(&self.expires_at.to_be_bytes());
        encoded
    }
}

/// Secret-free `MitoBeacon` delivery receipt.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeliveryReceipt {
    /// Schema identifier.
    pub schema: String,
    /// Schema version.
    pub version: u16,
    /// Delivered envelope identifier.
    pub envelope_id: [u8; 16],
    /// Delivered one-time nonce.
    pub nonce: [u8; 12],
    /// Opaque recipient key identifier.
    pub recipient_key_id: String,
    /// Recipient key epoch.
    pub recipient_key_epoch: u64,
    /// Unix receipt timestamp.
    pub received_at: u64,
    /// SHA-256 digest of the delivered ciphertext.
    pub ciphertext_sha256: [u8; 32],
}

impl DeliveryReceipt {
    /// Validate the receipt's schema and bounded fields.
    ///
    /// # Errors
    ///
    /// Returns an error when the schema, key identifier, or epoch is invalid.
    pub fn validate(&self) -> Result<(), WalletEnvelopeValidationError> {
        validate_schema(&self.schema, self.version, DELIVERY_RECEIPT_SCHEMA)?;
        validate_text(&self.recipient_key_id, MAX_KEY_ID_BYTES)?;
        validate_epoch(self.recipient_key_epoch)
    }
}

fn validate_schema(
    schema: &str,
    version: u16,
    expected: &str,
) -> Result<(), WalletEnvelopeValidationError> {
    if schema != expected || version != WALLET_ENVELOPE_VERSION {
        return Err(WalletEnvelopeValidationError::UnsupportedSchema);
    }
    Ok(())
}

fn validate_text(value: &str, max: usize) -> Result<(), WalletEnvelopeValidationError> {
    if value.is_empty()
        || value.len() > max
        || !value.bytes().all(|byte| {
            byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b':' | b'/' | b'-')
        })
    {
        return Err(WalletEnvelopeValidationError::InvalidFieldLength);
    }
    Ok(())
}

fn append_domain(encoded: &mut Vec<u8>, domain: &[u8]) {
    append_bytes(encoded, domain);
}

fn append_bytes(encoded: &mut Vec<u8>, value: &[u8]) {
    let length = u32::try_from(value.len()).expect("validated wallet fields fit in u32");
    encoded.extend_from_slice(&length.to_be_bytes());
    encoded.extend_from_slice(value);
}

const fn validate_epoch(epoch: u64) -> Result<(), WalletEnvelopeValidationError> {
    if epoch == 0 {
        return Err(WalletEnvelopeValidationError::InvalidKeyEpoch);
    }
    Ok(())
}

const fn validate_times(
    starts: u64,
    expires: u64,
    now: u64,
    max_lifetime: u64,
) -> Result<(), WalletEnvelopeValidationError> {
    if starts >= expires || expires.saturating_sub(starts) > max_lifetime {
        return Err(WalletEnvelopeValidationError::InvalidTimeRange);
    }
    if starts > now.saturating_add(MAX_FUTURE_SKEW_SECS) {
        return Err(WalletEnvelopeValidationError::FutureTimestamp);
    }
    if expires <= now {
        return Err(WalletEnvelopeValidationError::Expired);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_fields_are_denied() {
        let json = r#"{"schema":"cellmembrane.delivery-receipt","version":1,"envelope_id":[0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0],"nonce":[0,0,0,0,0,0,0,0,0,0,0,0],"recipient_key_id":"key","recipient_key_epoch":1,"received_at":1,"ciphertext_sha256":[0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0],"identity":"forbidden"}"#;
        assert!(serde_json::from_str::<DeliveryReceipt>(json).is_err());
    }

    #[test]
    fn oversized_fields_are_denied() {
        let receipt = DeliveryReceipt {
            schema: DELIVERY_RECEIPT_SCHEMA.into(),
            version: WALLET_ENVELOPE_VERSION,
            envelope_id: [0; 16],
            nonce: [0; 12],
            recipient_key_id: "x".repeat(MAX_KEY_ID_BYTES + 1),
            recipient_key_epoch: 1,
            received_at: 1,
            ciphertext_sha256: [0; 32],
        };
        assert_eq!(
            receipt.validate(),
            Err(WalletEnvelopeValidationError::InvalidFieldLength)
        );
    }

    fn attestation(now: u64) -> RecipientKeyAttestation {
        RecipientKeyAttestation {
            schema: RECIPIENT_KEY_SCHEMA.into(),
            version: WALLET_ENVELOPE_VERSION,
            key_id: "key-1".into(),
            key_epoch: 1,
            public_key: [7; 32],
            valid_from: now,
            expires_at: now + 60,
            beardog_signature: vec![0; 64],
        }
    }

    #[test]
    fn recipient_attestation_lifetime_is_bounded() {
        let now = 1_800_000_000;
        let mut statement = attestation(now);
        statement.expires_at = now + MAX_RECIPIENT_KEY_ATTESTATION_LIFETIME_SECS;
        assert_eq!(statement.validate(now), Ok(()));
        statement.expires_at += 1;
        assert_eq!(
            statement.validate(now),
            Err(WalletEnvelopeValidationError::InvalidTimeRange)
        );
    }

    #[test]
    fn opaque_labels_use_conservative_ascii() {
        let now = 1_800_000_000;
        let mut statement = attestation(now);
        for invalid in ["has space", "snowman-\u{2603}", "../escape?", "back\\slash"] {
            statement.key_id = invalid.into();
            assert_eq!(
                statement.validate(now),
                Err(WalletEnvelopeValidationError::InvalidFieldLength)
            );
        }
        statement.key_id = "provider:key_1/v2.test".into();
        assert_eq!(statement.validate(now), Ok(()));
    }

    #[test]
    fn signed_encoding_is_binary_and_deterministic() {
        let statement = attestation(1_800_000_000);
        let first = statement.signing_bytes();
        let second = statement.signing_bytes();
        assert_eq!(first, second);
        assert_eq!(
            &first[..4],
            &u32::try_from(b"cellmembrane.recipient-key.signature.v1".len())
                .unwrap()
                .to_be_bytes()
        );
        assert!(!first.starts_with(b"{"));
        assert!(!first.windows(2).any(|window| window == b"\":"));
    }

    #[test]
    fn aad_encoding_is_binary_and_deterministic() {
        let metadata = NuclearEnvelopeMetadata {
            schema: NUCLEAR_ENVELOPE_SCHEMA.into(),
            version: WALLET_ENVELOPE_VERSION,
            envelope_id: [1; 16],
            recipient_key_id: "key-1".into(),
            recipient_key_epoch: 3,
            capability_handle: "wallet.transfer/opaque-1".into(),
            provider: "provider-1".into(),
            created_at: 1_800_000_000,
            expires_at: 1_800_000_060,
            nonce: [2; 12],
        };
        assert_eq!(
            metadata.authenticated_bytes(),
            metadata.authenticated_bytes()
        );
        assert!(!metadata.authenticated_bytes().starts_with(b"{"));
    }
}
