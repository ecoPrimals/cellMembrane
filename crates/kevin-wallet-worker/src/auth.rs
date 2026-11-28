// SPDX-License-Identifier: AGPL-3.0-or-later

use std::collections::BTreeMap;

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use p256::ecdsa::{Signature, VerifyingKey, signature::Verifier};
use rsa::{BigUint, RsaPublicKey, pkcs1v15::VerifyingKey as RsaVerifyingKey};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;
use url::Url;

/// Authentication validation failure. Details are intentionally safe to log.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum AuthError {
    /// Input encoding or required field is invalid.
    #[error("invalid authentication input")]
    InvalidInput,
    /// Challenge is missing, expired, or was already consumed.
    #[error("invalid authentication challenge")]
    InvalidChallenge,
    /// The asserted relying-party boundary differs from configuration.
    #[error("authentication boundary mismatch")]
    BoundaryMismatch,
    /// User presence and verification were not both asserted.
    #[error("user verification required")]
    UserVerificationRequired,
    /// A cryptographic signature did not validate.
    #[error("authentication signature invalid")]
    InvalidSignature,
    /// Authenticator counter moved backwards or failed to advance.
    #[error("authenticator clone counter invalid")]
    CloneCounter,
    /// An assertion is stale.
    #[error("authentication assertion is stale")]
    Stale,
    /// MFA context is absent.
    #[error("MFA context required")]
    MfaRequired,
    /// Two distinct owner credentials are required.
    #[error("two distinct owner passkeys required")]
    DistinctOwnersRequired,
}

/// A registered owner's ES256 WebAuthn credential.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OwnerPasskey {
    /// Stable credential ID.
    pub credential_id: Vec<u8>,
    /// Uncompressed SEC1 P-256 public key.
    pub public_key_sec1: Vec<u8>,
    /// Last accepted authenticator signature counter.
    pub sign_count: u32,
}

/// Browser WebAuthn assertion fields.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PasskeyAssertion {
    /// Credential ID selected by the authenticator.
    pub credential_id: Vec<u8>,
    /// UTF-8 `clientDataJSON` bytes.
    pub client_data_json: Vec<u8>,
    /// Raw authenticator data.
    pub authenticator_data: Vec<u8>,
    /// ASN.1 DER encoded ES256 signature.
    pub signature: Vec<u8>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ClientData {
    #[serde(rename = "type")]
    ceremony_type: String,
    challenge: String,
    origin: String,
    #[serde(rename = "crossOrigin", default)]
    cross_origin: bool,
}

/// Successful passkey validation with the new counter to persist atomically.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PasskeyValidation {
    /// Credential ID that authenticated.
    pub credential_id: Vec<u8>,
    /// Counter from the accepted authenticator data.
    pub new_sign_count: u32,
}

/// Validate a WebAuthn assertion cryptographically and at the exact RP boundary.
///
/// The caller must consume the challenge before committing authorization and
/// atomically persist `new_sign_count` with the protected operation.
///
/// # Errors
///
/// Returns [`AuthError`] for any parse, boundary, flag, counter, or signature
/// failure.
pub fn validate_passkey(
    assertion: &PasskeyAssertion,
    owner: &OwnerPasskey,
    expected_challenge: &[u8],
    exact_origin: &str,
    rp_id: &str,
) -> Result<PasskeyValidation, AuthError> {
    if assertion.credential_id != owner.credential_id || assertion.authenticator_data.len() < 37 {
        return Err(AuthError::InvalidInput);
    }
    let client: ClientData =
        serde_json::from_slice(&assertion.client_data_json).map_err(|_| AuthError::InvalidInput)?;
    let challenge = URL_SAFE_NO_PAD
        .decode(client.challenge)
        .map_err(|_| AuthError::InvalidInput)?;
    if client.ceremony_type != "webauthn.get"
        || client.cross_origin
        || client.origin != exact_origin
        || challenge != expected_challenge
    {
        return Err(AuthError::BoundaryMismatch);
    }

    let expected_rp_hash = Sha256::digest(rp_id.as_bytes());
    if assertion.authenticator_data[..32] != expected_rp_hash[..] {
        return Err(AuthError::BoundaryMismatch);
    }
    let flags = assertion.authenticator_data[32];
    if flags & 0x01 == 0 || flags & 0x04 == 0 {
        return Err(AuthError::UserVerificationRequired);
    }
    let new_count = u32::from_be_bytes(
        assertion.authenticator_data[33..37]
            .try_into()
            .map_err(|_| AuthError::InvalidInput)?,
    );
    if (owner.sign_count != 0 || new_count != 0) && new_count <= owner.sign_count {
        return Err(AuthError::CloneCounter);
    }

    let key = VerifyingKey::from_sec1_bytes(&owner.public_key_sec1)
        .map_err(|_| AuthError::InvalidInput)?;
    let signature =
        Signature::from_der(&assertion.signature).map_err(|_| AuthError::InvalidSignature)?;
    let client_hash = Sha256::digest(&assertion.client_data_json);
    let mut signed = Vec::with_capacity(assertion.authenticator_data.len() + client_hash.len());
    signed.extend_from_slice(&assertion.authenticator_data);
    signed.extend_from_slice(&client_hash);
    key.verify(&signed, &signature)
        .map_err(|_| AuthError::InvalidSignature)?;
    Ok(PasskeyValidation {
        credential_id: assertion.credential_id.clone(),
        new_sign_count: new_count,
    })
}

/// Require successful assertions from both registered, distinct owner passkeys.
///
/// # Errors
///
/// Fails unless exactly two different registered credentials validated.
pub fn require_distinct_owner_passkeys(
    validations: &[PasskeyValidation],
    registered: &[OwnerPasskey; 2],
) -> Result<(), AuthError> {
    if registered[0].credential_id == registered[1].credential_id
        || validations.len() != 2
        || validations[0].credential_id == validations[1].credential_id
        || !validations.iter().all(|v| {
            registered
                .iter()
                .any(|owner| owner.credential_id == v.credential_id)
        })
    {
        return Err(AuthError::DistinctOwnersRequired);
    }
    Ok(())
}

#[derive(Debug, Clone)]
struct Challenge {
    value: Vec<u8>,
    expires_at: u64,
}

/// One-time ceremony state store. Durable Object storage must persist this
/// structure (or equivalent keys) to prevent replay across isolates.
#[derive(Debug, Clone, Default)]
pub struct CeremonyStore {
    challenges: BTreeMap<String, Challenge>,
}

impl CeremonyStore {
    /// Issue or replace a named short-lived challenge.
    pub fn issue(&mut self, id: String, value: Vec<u8>, expires_at: u64) {
        self.challenges.insert(id, Challenge { value, expires_at });
    }

    /// Atomically remove and return a challenge once.
    ///
    /// # Errors
    ///
    /// Fails if absent or expired. Expired values are still deleted.
    pub fn consume(&mut self, id: &str, now: u64) -> Result<Vec<u8>, AuthError> {
        let challenge = self
            .challenges
            .remove(id)
            .ok_or(AuthError::InvalidChallenge)?;
        if challenge.expires_at <= now {
            return Err(AuthError::InvalidChallenge);
        }
        Ok(challenge.value)
    }
}

#[derive(Debug, Clone)]
struct OidcFlow {
    nonce: String,
    pkce_challenge: String,
    redirect_uri: String,
    expires_at: u64,
}

/// One-time OIDC authorization-code ceremony state. The browser retains the
/// verifier; the edge retains only its S256 challenge.
#[derive(Debug, Clone, Default)]
pub struct OidcFlowStore {
    flows: BTreeMap<String, OidcFlow>,
}

impl OidcFlowStore {
    /// Issue a state/nonce/PKCE binding.
    pub fn issue(
        &mut self,
        state: String,
        nonce: String,
        pkce_challenge: String,
        redirect_uri: String,
        expires_at: u64,
    ) {
        self.flows.insert(
            state,
            OidcFlow {
                nonce,
                pkce_challenge,
                redirect_uri,
                expires_at,
            },
        );
    }

    /// Consume callback state exactly once and verify redirect URI plus the
    /// browser's PKCE verifier against the retained S256 challenge.
    ///
    /// # Errors
    ///
    /// Fails for missing/expired/replayed state or any redirect/PKCE mismatch.
    pub fn consume_callback(
        &mut self,
        state: &str,
        redirect_uri: &str,
        pkce_verifier: &str,
        now: u64,
    ) -> Result<String, AuthError> {
        let flow = self
            .flows
            .remove(state)
            .ok_or(AuthError::InvalidChallenge)?;
        let derived = URL_SAFE_NO_PAD.encode(Sha256::digest(pkce_verifier.as_bytes()));
        if flow.expires_at <= now
            || flow.redirect_uri != redirect_uri
            || flow.pkce_challenge != derived
        {
            return Err(AuthError::BoundaryMismatch);
        }
        Ok(flow.nonce)
    }
}

/// Exact Okta tenant/application boundary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OidcConfig {
    /// Exact issuer URL.
    pub issuer: String,
    /// Exact client ID/audience.
    pub audience: String,
    /// Exact authorization-code redirect URI.
    pub redirect_uri: String,
    /// Maximum token age in seconds.
    pub max_token_age_secs: u64,
    /// Accepted MFA ACR value.
    pub required_acr: String,
}

/// RSA JWK used for an Okta `RS256` ID token.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RsaJwk {
    /// JWK key ID.
    pub kid: String,
    /// Algorithm, which must be `RS256`.
    pub alg: String,
    /// Base64url RSA modulus.
    pub n: String,
    /// Base64url RSA exponent.
    pub e: String,
}

#[derive(Deserialize)]
struct JwtHeader {
    alg: String,
    kid: String,
    #[serde(default)]
    typ: Option<String>,
}

#[derive(Deserialize)]
struct Claims {
    iss: String,
    aud: Audience,
    exp: u64,
    iat: u64,
    auth_time: u64,
    nonce: String,
    acr: String,
    #[serde(default)]
    amr: Vec<String>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Audience {
    One(String),
    Many(Vec<String>),
}

/// Validated OIDC facts safe for the authorization layer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OidcValidation {
    /// Token authentication time.
    pub authenticated_at: u64,
    /// Whether required MFA context was cryptographically covered.
    pub mfa: bool,
}

/// Verify an Okta ID token's RS256 signature and all authorization boundary
/// claims. Decoded-but-unverified tokens are never returned.
///
/// # Errors
///
/// Fails for unsupported algorithms, unknown keys, invalid signatures, stale
/// tokens, or any issuer/audience/nonce/MFA mismatch.
pub fn validate_oidc_jwt(
    token: &str,
    jwks: &[RsaJwk],
    config: &OidcConfig,
    expected_nonce: &str,
    now: u64,
) -> Result<OidcValidation, AuthError> {
    let mut pieces = token.split('.');
    let header_part = pieces.next().ok_or(AuthError::InvalidInput)?;
    let claims_part = pieces.next().ok_or(AuthError::InvalidInput)?;
    let signature_part = pieces.next().ok_or(AuthError::InvalidInput)?;
    if pieces.next().is_some() {
        return Err(AuthError::InvalidInput);
    }
    let header: JwtHeader = decode_json_part(header_part)?;
    if header.alg != "RS256" || header.typ.as_deref().is_some_and(|typ| typ != "JWT") {
        return Err(AuthError::InvalidInput);
    }
    let jwk = jwks
        .iter()
        .find(|key| key.kid == header.kid && key.alg == "RS256")
        .ok_or(AuthError::InvalidSignature)?;
    let n = BigUint::from_bytes_be(&decode_b64(&jwk.n)?);
    let e = BigUint::from_bytes_be(&decode_b64(&jwk.e)?);
    let rsa = RsaPublicKey::new(n, e).map_err(|_| AuthError::InvalidInput)?;
    let verifier = RsaVerifyingKey::<Sha256>::new(rsa);
    let signature = rsa::pkcs1v15::Signature::try_from(decode_b64(signature_part)?.as_slice())
        .map_err(|_| AuthError::InvalidSignature)?;
    let signed = format!("{header_part}.{claims_part}");
    verifier
        .verify(signed.as_bytes(), &signature)
        .map_err(|_| AuthError::InvalidSignature)?;

    let claims: Claims = decode_json_part(claims_part)?;
    let audience_matches = match claims.aud {
        Audience::One(aud) => aud == config.audience,
        Audience::Many(aud) => aud.len() == 1 && aud[0] == config.audience,
    };
    if claims.iss != config.issuer || !audience_matches || claims.nonce != expected_nonce {
        return Err(AuthError::BoundaryMismatch);
    }
    if claims.exp <= now
        || claims.iat > now.saturating_add(30)
        || claims.auth_time > now
        || now.saturating_sub(claims.auth_time) > config.max_token_age_secs
    {
        return Err(AuthError::Stale);
    }
    let mfa = claims.acr == config.required_acr
        && claims
            .amr
            .iter()
            .any(|method| matches!(method.as_str(), "mfa" | "otp" | "hwk"));
    if !mfa {
        return Err(AuthError::MfaRequired);
    }
    Ok(OidcValidation {
        authenticated_at: claims.auth_time,
        mfa,
    })
}

fn decode_json_part<T: for<'de> Deserialize<'de>>(part: &str) -> Result<T, AuthError> {
    serde_json::from_slice(&decode_b64(part)?).map_err(|_| AuthError::InvalidInput)
}

fn decode_b64(value: &str) -> Result<Vec<u8>, AuthError> {
    URL_SAFE_NO_PAD
        .decode(value)
        .map_err(|_| AuthError::InvalidInput)
}

/// Configured Steam continuity binding. It has no authorization semantics.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SteamBinding {
    /// Exact bound Steam claimed ID.
    pub claimed_id: String,
    /// Exact callback URL.
    pub return_to: String,
    /// Exact realm.
    pub realm: String,
}

/// Fields from a Steam `OpenID` response after the adapter posts the complete
/// signed response to Steam's `check_authentication` endpoint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SteamResponse {
    /// Claimed identifier.
    pub claimed_id: String,
    /// Identity identifier.
    pub identity: String,
    /// Callback URL.
    pub return_to: String,
    /// Realm.
    pub realm: String,
    /// Whether Steam's endpoint returned `is_valid:true`.
    pub steam_verified: bool,
}

/// Validate Steam only as a bound continuity/risk signal.
///
/// A successful result must never be treated as submit, enrollment, recovery,
/// replacement, or rotation authority.
///
/// # Errors
///
/// Fails for endpoint verification failure or any exact binding mismatch.
pub fn validate_steam_response(
    response: &SteamResponse,
    binding: &SteamBinding,
) -> Result<(), AuthError> {
    let expected_identity = binding.claimed_id.as_str();
    if !response.steam_verified
        || response.claimed_id != binding.claimed_id
        || response.identity != expected_identity
        || response.return_to != binding.return_to
        || response.realm != binding.realm
    {
        return Err(AuthError::BoundaryMismatch);
    }
    let claimed = Url::parse(&response.claimed_id).map_err(|_| AuthError::InvalidInput)?;
    if claimed.scheme() != "https"
        || claimed.host_str() != Some("steamcommunity.com")
        || !claimed.path().starts_with("/openid/id/")
    {
        return Err(AuthError::BoundaryMismatch);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use p256::ecdsa::{SigningKey, signature::Signer};

    fn assertion(counter: u32, challenge: &[u8], signing: &SigningKey) -> PasskeyAssertion {
        let client = serde_json::json!({
            "type": "webauthn.get",
            "challenge": URL_SAFE_NO_PAD.encode(challenge),
            "origin": "https://wallet.example",
            "crossOrigin": false
        });
        let client_data_json = serde_json::to_vec(&client).unwrap();
        let mut authenticator_data = Sha256::digest(b"wallet.example").to_vec();
        authenticator_data.push(0x05);
        authenticator_data.extend_from_slice(&counter.to_be_bytes());
        let mut signed = authenticator_data.clone();
        signed.extend_from_slice(&Sha256::digest(&client_data_json));
        let signature: Signature = signing.sign(&signed);
        PasskeyAssertion {
            credential_id: vec![1],
            client_data_json,
            authenticator_data,
            signature: signature.to_der().as_bytes().to_vec(),
        }
    }

    #[test]
    fn counter_and_signature_are_enforced() {
        let signing = SigningKey::from_bytes((&[9_u8; 32]).into()).unwrap();
        let owner = OwnerPasskey {
            credential_id: vec![1],
            public_key_sec1: signing
                .verifying_key()
                .to_encoded_point(false)
                .as_bytes()
                .to_vec(),
            sign_count: 7,
        };
        assert_eq!(
            validate_passkey(
                &assertion(8, b"challenge", &signing),
                &owner,
                b"challenge",
                "https://wallet.example",
                "wallet.example"
            )
            .unwrap()
            .new_sign_count,
            8
        );
        assert_eq!(
            validate_passkey(
                &assertion(7, b"challenge", &signing),
                &owner,
                b"challenge",
                "https://wallet.example",
                "wallet.example"
            ),
            Err(AuthError::CloneCounter)
        );
    }

    #[test]
    fn challenge_is_consumed_once() {
        let mut store = CeremonyStore::default();
        store.issue("id".into(), vec![4], 20);
        assert_eq!(store.consume("id", 10), Ok(vec![4]));
        assert_eq!(store.consume("id", 10), Err(AuthError::InvalidChallenge));
    }

    #[test]
    fn oidc_state_pkce_and_redirect_are_one_time() {
        let verifier = "a-very-long-high-entropy-pkce-verifier-value";
        let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
        let mut store = OidcFlowStore::default();
        store.issue(
            "state".into(),
            "nonce".into(),
            challenge,
            "https://wallet.example/callback".into(),
            20,
        );
        assert_eq!(
            store.consume_callback("state", "https://wallet.example/callback", verifier, 10),
            Ok("nonce".into())
        );
        assert_eq!(
            store.consume_callback("state", "https://wallet.example/callback", verifier, 10),
            Err(AuthError::InvalidChallenge)
        );
    }

    #[test]
    fn dual_passkeys_must_be_distinct_and_registered() {
        let owners = [
            OwnerPasskey {
                credential_id: vec![1],
                public_key_sec1: vec![],
                sign_count: 0,
            },
            OwnerPasskey {
                credential_id: vec![2],
                public_key_sec1: vec![],
                sign_count: 0,
            },
        ];
        let good = [
            PasskeyValidation {
                credential_id: vec![1],
                new_sign_count: 1,
            },
            PasskeyValidation {
                credential_id: vec![2],
                new_sign_count: 1,
            },
        ];
        assert_eq!(require_distinct_owner_passkeys(&good, &owners), Ok(()));
        let duplicated = [good[0].clone(), good[0].clone()];
        assert_eq!(
            require_distinct_owner_passkeys(&duplicated, &owners),
            Err(AuthError::DistinctOwnersRequired)
        );
    }

    #[test]
    fn steam_substitution_is_rejected() {
        let binding = SteamBinding {
            claimed_id: "https://steamcommunity.com/openid/id/123".into(),
            return_to: "https://wallet.example/steam/callback".into(),
            realm: "https://wallet.example/".into(),
        };
        let response = SteamResponse {
            claimed_id: "https://steamcommunity.com/openid/id/999".into(),
            identity: "https://steamcommunity.com/openid/id/999".into(),
            return_to: binding.return_to.clone(),
            realm: binding.realm.clone(),
            steam_verified: true,
        };
        assert_eq!(
            validate_steam_response(&response, &binding),
            Err(AuthError::BoundaryMismatch)
        );
    }

    #[test]
    fn decoded_but_unverified_okta_token_is_rejected() {
        let header = URL_SAFE_NO_PAD.encode(br#"{"alg":"none","kid":"x"}"#);
        let claims = URL_SAFE_NO_PAD.encode(br#"{"iss":"x"}"#);
        let token = format!("{header}.{claims}.");
        let config = OidcConfig {
            issuer: "https://example.okta.com/oauth2/default".into(),
            audience: "wallet".into(),
            redirect_uri: "https://wallet.example/callback".into(),
            max_token_age_secs: 300,
            required_acr: "urn:okta:loa:2fa:any".into(),
        };
        assert_eq!(
            validate_oidc_jwt(&token, &[], &config, "nonce", 100),
            Err(AuthError::InvalidInput)
        );
    }
}
