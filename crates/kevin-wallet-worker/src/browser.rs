// SPDX-License-Identifier: AGPL-3.0-or-later

//! Browser-only Rust/WASM boundary. No plaintext is sent to JavaScript after it
//! enters `encrypt_for_recipient`; the mutable Rust buffer is always zeroized.

use cellmembrane_types::wallet_envelope::{NuclearEnvelopeMetadata, RecipientKeyAttestation};
use js_sys::{Function, JSON, Promise, Reflect, Uint8Array};
use wasm_bindgen::{JsCast, JsValue, prelude::wasm_bindgen};
use wasm_bindgen_futures::JsFuture;
use web_sys::Response;
use zeroize::Zeroize;

use crate::{encrypt_wallet, verify_recipient_attestation};

/// Invoke `navigator.credentials.get()` with caller-created WebAuthn options.
/// Options must contain a server-issued challenge and RP ID.
#[wasm_bindgen]
pub async fn request_passkey(options_json: String) -> Result<JsValue, JsValue> {
    let window = web_sys::window().ok_or_else(|| JsValue::from_str("window unavailable"))?;
    let credentials = window.navigator().credentials();
    let get =
        Reflect::get(credentials.as_ref(), &JsValue::from_str("get"))?.dyn_into::<Function>()?;
    let options = JSON::parse(&options_json)?;
    let promise = get
        .call1(credentials.as_ref(), &options)?
        .dyn_into::<Promise>()?;
    JsFuture::from(promise).await
}

/// Fetch and cryptographically verify a BearDog-signed recipient attestation.
#[wasm_bindgen]
pub async fn fetch_verified_recipient(
    url: String,
    beardog_public_key: Uint8Array,
    now: u64,
) -> Result<String, JsValue> {
    let key: [u8; 32] = beardog_public_key
        .to_vec()
        .try_into()
        .map_err(|_| JsValue::from_str("invalid BearDog key"))?;
    let response = JsFuture::from(
        web_sys::window()
            .ok_or_else(|| JsValue::from_str("window unavailable"))?
            .fetch_with_str(&url),
    )
    .await?
    .dyn_into::<Response>()?;
    if !response.ok() {
        return Err(JsValue::from_str("recipient fetch failed"));
    }
    let text = JsFuture::from(response.text()?)
        .await?
        .as_string()
        .ok_or_else(|| JsValue::from_str("recipient response invalid"))?;
    let attestation: RecipientKeyAttestation =
        serde_json::from_str(&text).map_err(|_| JsValue::from_str("recipient response invalid"))?;
    verify_recipient_attestation(&attestation, now, &key)
        .map_err(|_| JsValue::from_str("recipient verification failed"))?;
    serde_json::to_string(&attestation).map_err(|_| JsValue::from_str("recipient response invalid"))
}

/// Locally encrypt explicit provider/handle metadata and wallet bytes. This API
/// never offers plaintext transport, clipboard, analytics, or script fallback.
#[wasm_bindgen]
pub fn encrypt_for_recipient(
    mut plaintext: Vec<u8>,
    metadata_json: String,
    attestation_json: String,
    beardog_public_key: Uint8Array,
    now: u64,
) -> Result<String, JsValue> {
    let result = (|| {
        let metadata: NuclearEnvelopeMetadata = serde_json::from_str(&metadata_json)
            .map_err(|_| JsValue::from_str("metadata invalid"))?;
        if metadata.provider.is_empty() || metadata.capability_handle.is_empty() {
            return Err(JsValue::from_str("provider and handle required"));
        }
        let attestation: RecipientKeyAttestation = serde_json::from_str(&attestation_json)
            .map_err(|_| JsValue::from_str("attestation invalid"))?;
        let key: [u8; 32] = beardog_public_key
            .to_vec()
            .try_into()
            .map_err(|_| JsValue::from_str("invalid BearDog key"))?;
        let envelope = encrypt_wallet(&mut plaintext, metadata, &attestation, &key, now)
            .map_err(|_| JsValue::from_str("encryption failed"))?;
        serde_json::to_string(&envelope).map_err(|_| JsValue::from_str("encoding failed"))
    })();
    plaintext.zeroize();
    result
}
