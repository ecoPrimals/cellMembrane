// SPDX-License-Identifier: AGPL-3.0-or-later

//! Encrypted wallet edge. The native core is deliberately independent of the
//! Cloudflare and browser adapters so authorization and queue behavior can be
//! tested without JavaScript or a network.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

mod auth;
mod authorization;
mod crypto;
mod mailbox;

pub use auth::{
    CeremonyStore, OidcConfig, OidcFlowStore, OidcValidation, OwnerPasskey, PasskeyAssertion,
    PasskeyValidation, RsaJwk, SteamBinding, SteamResponse, require_distinct_owner_passkeys,
    validate_oidc_jwt, validate_passkey, validate_steam_response,
};
pub use authorization::{
    AuthorizationState, AuthorizationStateError, CeremonyPurpose, ContinuityRisk, StoredChallenge,
    StoredOidcFlow, SubmissionGrant, ValidatedOidcSession,
};
pub use crypto::{CryptoError, encrypt_wallet, verify_recipient_attestation};
pub use mailbox::{
    AuthorizationEvidence, Mailbox, MailboxConfig, MailboxError, QueueClaim, RedactedEvent,
    SubmitRateLimit,
};

#[cfg(all(feature = "cloudflare", target_arch = "wasm32"))]
mod worker_adapter;

#[cfg(all(feature = "browser", target_arch = "wasm32"))]
mod browser;

/// Maximum accepted HTTP request body, including JSON encoding overhead.
pub const MAX_HTTP_BODY_BYTES: usize =
    cellmembrane_types::wallet_envelope::MAX_WALLET_PAYLOAD_BYTES + 16_384;

/// Reject an oversized body before attempting JSON or CBOR decoding.
///
/// # Errors
///
/// Returns [`MailboxError::PayloadTooLarge`] if the declared or actual size is
/// over the edge limit.
pub const fn bounded_body(body: &[u8]) -> Result<&[u8], MailboxError> {
    if body.len() > MAX_HTTP_BODY_BYTES {
        return Err(MailboxError::PayloadTooLarge);
    }
    Ok(body)
}

/// Parse a strict JSON wallet envelope after enforcing the body limit.
///
/// # Errors
///
/// Fails closed for an oversized body, malformed JSON, unknown fields, or an
/// invalid envelope.
pub fn parse_envelope_json(
    body: &[u8],
    now: u64,
) -> Result<cellmembrane_types::wallet_envelope::NuclearEnvelope, MailboxError> {
    let body = bounded_body(body)?;
    let envelope =
        serde_json::from_slice::<cellmembrane_types::wallet_envelope::NuclearEnvelope>(body)
            .map_err(|_| MailboxError::MalformedPayload)?;
    envelope
        .validate(now)
        .map_err(|_| MailboxError::MalformedPayload)?;
    Ok(envelope)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn malformed_and_oversized_json_fail_closed() {
        assert!(matches!(
            parse_envelope_json(b"{", 1),
            Err(MailboxError::MalformedPayload)
        ));
        assert_eq!(
            bounded_body(&vec![0; MAX_HTTP_BODY_BYTES + 1]),
            Err(MailboxError::PayloadTooLarge)
        );
    }

    #[test]
    fn malformed_cbor_is_rejected_by_bounded_decoder() {
        let body = bounded_body(&[0x9f, 0x01]).expect("small body");
        let decoded =
            serde_cbor::from_slice::<cellmembrane_types::wallet_envelope::NuclearEnvelope>(body);
        assert!(decoded.is_err());
    }
}
