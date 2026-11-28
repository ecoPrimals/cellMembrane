// SPDX-License-Identifier: AGPL-3.0-or-later

//! riboCipher — Transport Signal Standard implementation for cellMembrane.
//!
//! Models the biological signal peptide system: connections declare their
//! intended protocol via an intentional signal envelope before any payload.
//! The accept loop reads the signal and routes deterministically.
//!
//! # Wire Format
//!
//! Tier 1 (Clear): `[0xEC][protocol_type: u8]` — 2 bytes, local UDS
//! Tier 2 (Mito):  `[0xED][hmac_tag: [u8; 4]]` — 5 bytes, cross-gate WAN
//! Tier 3 (Nuclear): `[0xEE][strict sealed-envelope JSON]` — privileged
//!
//! cellMembrane uses Tier 1 (Clear) for all local UDS IPC, since all
//! connections are same-gate trusted paths over Unix domain sockets.

#![allow(clippy::trivially_copy_pass_by_ref)]

use cellmembrane_types::wallet_envelope::{
    DELIVERY_RECEIPT_SCHEMA, DeliveryReceipt, MAX_WALLET_PAYLOAD_BYTES, NuclearEnvelope,
    NuclearEnvelopeMetadata, RecipientKeyAttestation, WALLET_ENVELOPE_VERSION,
    WalletEnvelopeValidationError,
};
use chacha20poly1305::{
    ChaCha20Poly1305, Key, KeyInit, Nonce,
    aead::{Aead, Payload},
};
use ed25519_dalek::{Signature, Verifier, VerifyingKey};
use hmac::{Hmac, KeyInit as HmacKeyInit, Mac};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    sync::{Mutex, MutexGuard},
};
use thiserror::Error;
use x25519_dalek::{PublicKey, StaticSecret};
use zeroize::{Zeroize, Zeroizing};

const NUCLEAR_HKDF_SALT: &[u8] = b"cellmembrane-ribocipher-nuclear-v1";
const NUCLEAR_HKDF_INFO: &[u8] = b"wallet-envelope/chacha20poly1305";
const MAX_NUCLEAR_WIRE_BYTES: usize = 300_000;

/// Fail-closed nuclear envelope error.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum NuclearEnvelopeError {
    /// Nuclear traffic cannot be represented as a clear prefix.
    #[error("nuclear tier requires a sealed envelope")]
    CleartextForbidden,
    /// Randomness was unavailable.
    #[error("secure randomness unavailable")]
    RandomnessUnavailable,
    /// A strict wire or metadata validation failed.
    #[error("invalid nuclear envelope")]
    InvalidEnvelope,
    /// `BearDog` did not sign the recipient-key statement.
    #[error("invalid BearDog recipient-key signature")]
    InvalidAttestation,
    /// Envelope recipient metadata does not match the attested key.
    #[error("recipient key mismatch")]
    RecipientMismatch,
    /// Recipient key epoch moved backwards.
    #[error("recipient key rollback")]
    RecipientKeyRollback,
    /// Envelope ID or nonce was already accepted.
    #[error("nuclear envelope replay")]
    Replay,
    /// Replay protection could not safely reserve or commit a claim.
    #[error("nuclear replay ledger unavailable")]
    ReplayLedgerUnavailable,
    /// Ciphertext authentication failed.
    #[error("nuclear envelope authentication failed")]
    AuthenticationFailed,
    /// Strict encoding or decoding failed.
    #[error("malformed nuclear envelope encoding")]
    MalformedEncoding,
}

impl From<WalletEnvelopeValidationError> for NuclearEnvelopeError {
    fn from(_: WalletEnvelopeValidationError) -> Self {
        Self::InvalidEnvelope
    }
}

/// Recipient X25519 private key.
///
/// The bytes are zeroized on drop and this type intentionally has no `Debug`,
/// serialization, cloning, or raw-secret accessor.
pub struct RecipientSecretKey(Zeroizing<[u8; 32]>);

impl RecipientSecretKey {
    /// Generate a recipient key using the operating system CSPRNG.
    pub fn generate() -> Result<Self, NuclearEnvelopeError> {
        let mut bytes = Zeroizing::new([0_u8; 32]);
        getrandom::fill(bytes.as_mut()).map_err(|_| NuclearEnvelopeError::RandomnessUnavailable)?;
        Ok(Self(bytes))
    }

    /// Construct from bytes already protected by a zeroizing owner.
    #[must_use]
    pub const fn from_bytes(bytes: Zeroizing<[u8; 32]>) -> Self {
        Self(bytes)
    }

    /// Return the corresponding public key.
    #[must_use]
    pub fn public_key(&self) -> [u8; 32] {
        PublicKey::from(&StaticSecret::from(*self.0)).to_bytes()
    }
}

/// Atomic replay claim persisted by a receiver.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct NuclearReplayClaim {
    /// Globally unique envelope identifier.
    pub envelope_id: [u8; 16],
    /// AEAD nonce, unique within a recipient epoch.
    pub nonce: [u8; 12],
    /// Recipient key epoch.
    pub recipient_key_epoch: u64,
}

impl From<&NuclearEnvelopeMetadata> for NuclearReplayClaim {
    fn from(metadata: &NuclearEnvelopeMetadata) -> Self {
        Self {
            envelope_id: metadata.envelope_id,
            nonce: metadata.nonce,
            recipient_key_epoch: metadata.recipient_key_epoch,
        }
    }
}

/// Replay-ledger operation failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum ReplayLedgerError {
    /// An envelope identifier or epoch-scoped nonce is already claimed.
    #[error("replay claim already exists")]
    Replay,
    /// The claim uses an epoch older than one already committed.
    #[error("recipient key epoch moved backwards")]
    RecipientKeyRollback,
    /// The bounded ledger has no safe capacity for another claim.
    #[error("replay ledger capacity exhausted")]
    CapacityExhausted,
    /// The ledger backend is unavailable or inconsistent.
    #[error("replay ledger unavailable")]
    Unavailable,
}

/// A pending replay claim.
///
/// Implementations must release the reservation on `abort`; RAII-backed
/// implementations should also abort when dropped.
pub trait ReplayReservation {
    /// Atomically make this authenticated claim durable.
    fn commit(self) -> Result<(), ReplayLedgerError>;

    /// Release this unauthenticated claim.
    fn abort(self);
}

/// Backend-independent atomic replay ledger.
///
/// A durable Librarian implementation can map a reservation to a transaction
/// or lease while retaining the same reserve/authenticate/commit protocol.
pub trait ReplayLedger {
    /// Reservation type tied to this ledger borrow.
    type Reservation<'a>: ReplayReservation
    where
        Self: 'a;

    /// Reserve a claim until `expires_at`, rejecting conflicts atomically.
    fn reserve(
        &self,
        claim: NuclearReplayClaim,
        expires_at: u64,
        now: u64,
    ) -> Result<Self::Reservation<'_>, ReplayLedgerError>;
}

#[derive(Default)]
struct InMemoryReplayState {
    pending: HashMap<NuclearReplayClaim, u64>,
    committed: HashMap<NuclearReplayClaim, u64>,
    highest_recipient_epoch: u64,
}

impl InMemoryReplayState {
    fn prune_expired(&mut self, now: u64) {
        self.pending.retain(|_, expires_at| *expires_at > now);
        self.committed.retain(|_, expires_at| *expires_at > now);
    }

    fn conflicts(&self, candidate: NuclearReplayClaim) -> bool {
        self.pending
            .keys()
            .chain(self.committed.keys())
            .any(|existing| {
                existing.envelope_id == candidate.envelope_id
                    || (existing.recipient_key_epoch == candidate.recipient_key_epoch
                        && existing.nonce == candidate.nonce)
            })
    }
}

/// Bounded, expiry-pruned replay ledger intended for tests and local use.
pub struct InMemoryReplayLedger {
    state: Mutex<InMemoryReplayState>,
    capacity: usize,
}

impl Default for InMemoryReplayLedger {
    fn default() -> Self {
        Self::new(4_096)
    }
}

impl InMemoryReplayLedger {
    /// Construct a fail-closed ledger with a maximum active claim count.
    #[must_use]
    pub fn new(capacity: usize) -> Self {
        Self {
            state: Mutex::new(InMemoryReplayState::default()),
            capacity,
        }
    }

    fn lock(&self) -> Result<MutexGuard<'_, InMemoryReplayState>, ReplayLedgerError> {
        self.state
            .lock()
            .map_err(|_| ReplayLedgerError::Unavailable)
    }
}

/// RAII reservation from [`InMemoryReplayLedger`].
pub struct InMemoryReplayReservation<'a> {
    ledger: &'a InMemoryReplayLedger,
    claim: NuclearReplayClaim,
    finished: bool,
}

impl ReplayReservation for InMemoryReplayReservation<'_> {
    fn commit(mut self) -> Result<(), ReplayLedgerError> {
        let mut state = self.ledger.lock()?;
        let expires_at = state
            .pending
            .remove(&self.claim)
            .ok_or(ReplayLedgerError::Unavailable)?;
        if self.claim.recipient_key_epoch < state.highest_recipient_epoch {
            drop(state);
            self.finished = true;
            return Err(ReplayLedgerError::RecipientKeyRollback);
        }
        state.committed.insert(self.claim, expires_at);
        state.highest_recipient_epoch = state
            .highest_recipient_epoch
            .max(self.claim.recipient_key_epoch);
        drop(state);
        self.finished = true;
        Ok(())
    }

    fn abort(mut self) {
        if let Ok(mut state) = self.ledger.lock() {
            state.pending.remove(&self.claim);
            drop(state);
        }
        self.finished = true;
    }
}

impl Drop for InMemoryReplayReservation<'_> {
    fn drop(&mut self) {
        if !self.finished {
            if let Ok(mut state) = self.ledger.lock() {
                state.pending.remove(&self.claim);
            }
        }
    }
}

impl ReplayLedger for InMemoryReplayLedger {
    type Reservation<'a> = InMemoryReplayReservation<'a>;

    fn reserve(
        &self,
        claim: NuclearReplayClaim,
        expires_at: u64,
        now: u64,
    ) -> Result<Self::Reservation<'_>, ReplayLedgerError> {
        let mut state = self.lock()?;
        state.prune_expired(now);
        if state.conflicts(claim) {
            return Err(ReplayLedgerError::Replay);
        }
        if claim.recipient_key_epoch < state.highest_recipient_epoch {
            return Err(ReplayLedgerError::RecipientKeyRollback);
        }
        if state.pending.len().saturating_add(state.committed.len()) >= self.capacity {
            return Err(ReplayLedgerError::CapacityExhausted);
        }
        state.pending.insert(claim, expires_at);
        drop(state);
        Ok(InMemoryReplayReservation {
            ledger: self,
            claim,
            finished: false,
        })
    }
}

/// Successfully opened plaintext and its secret-free delivery receipt.
pub struct OpenedNuclearEnvelope {
    plaintext: Zeroizing<Vec<u8>>,
    receipt: DeliveryReceipt,
}

impl OpenedNuclearEnvelope {
    /// Borrow the zeroizing plaintext.
    #[must_use]
    pub fn plaintext(&self) -> &[u8] {
        &self.plaintext
    }

    /// Borrow the secret-free receipt.
    #[must_use]
    pub const fn receipt(&self) -> &DeliveryReceipt {
        &self.receipt
    }
}

/// Verify a BearDog-signed recipient key statement.
pub fn verify_recipient_key_attestation(
    attestation: &RecipientKeyAttestation,
    beardog_key: &VerifyingKey,
    now: u64,
) -> Result<(), NuclearEnvelopeError> {
    attestation.validate(now)?;
    let signature_bytes: [u8; 64] = attestation
        .beardog_signature
        .as_slice()
        .try_into()
        .map_err(|_| NuclearEnvelopeError::InvalidAttestation)?;
    let signature = Signature::from_bytes(&signature_bytes);
    let signing_bytes = attestation.signing_bytes();
    beardog_key
        .verify(&signing_bytes, &signature)
        .map_err(|_| NuclearEnvelopeError::InvalidAttestation)
}

/// Seal wallet plaintext to an attested recipient using ephemeral X25519.
pub fn seal_nuclear_envelope(
    mut metadata: NuclearEnvelopeMetadata,
    plaintext: &[u8],
    attestation: &RecipientKeyAttestation,
    beardog_key: &VerifyingKey,
    now: u64,
) -> Result<NuclearEnvelope, NuclearEnvelopeError> {
    verify_recipient_key_attestation(attestation, beardog_key, now)?;
    metadata.validate(now)?;
    if plaintext.len() > MAX_WALLET_PAYLOAD_BYTES {
        return Err(NuclearEnvelopeError::InvalidEnvelope);
    }
    if metadata.recipient_key_id != attestation.key_id
        || metadata.recipient_key_epoch != attestation.key_epoch
    {
        return Err(NuclearEnvelopeError::RecipientMismatch);
    }
    getrandom::fill(&mut metadata.envelope_id)
        .map_err(|_| NuclearEnvelopeError::RandomnessUnavailable)?;
    getrandom::fill(&mut metadata.nonce)
        .map_err(|_| NuclearEnvelopeError::RandomnessUnavailable)?;

    let mut ephemeral_bytes = Zeroizing::new([0_u8; 32]);
    getrandom::fill(ephemeral_bytes.as_mut())
        .map_err(|_| NuclearEnvelopeError::RandomnessUnavailable)?;
    let ephemeral_secret = StaticSecret::from(*ephemeral_bytes);
    let ephemeral_public_key = PublicKey::from(&ephemeral_secret).to_bytes();
    let recipient_public = PublicKey::from(attestation.public_key);
    let shared = ephemeral_secret.diffie_hellman(&recipient_public);
    if !shared.was_contributory() {
        return Err(NuclearEnvelopeError::InvalidAttestation);
    }
    let key = derive_nuclear_key(shared.as_bytes(), &metadata, &ephemeral_public_key);
    let aad = nuclear_aad(&metadata, &ephemeral_public_key);
    let ciphertext = ChaCha20Poly1305::new(Key::from_slice(&key[..]))
        .encrypt(
            Nonce::from_slice(&metadata.nonce),
            Payload {
                msg: plaintext,
                aad: &aad,
            },
        )
        .map_err(|_| NuclearEnvelopeError::AuthenticationFailed)?;

    Ok(NuclearEnvelope {
        metadata,
        ephemeral_public_key,
        ciphertext,
    })
}

/// Open and authenticate a nuclear wallet envelope.
pub fn open_nuclear_envelope<L: ReplayLedger + ?Sized>(
    envelope: &NuclearEnvelope,
    recipient_secret: &RecipientSecretKey,
    attestation: &RecipientKeyAttestation,
    beardog_key: &VerifyingKey,
    replay: &L,
    now: u64,
) -> Result<OpenedNuclearEnvelope, NuclearEnvelopeError> {
    envelope.validate(now)?;
    verify_recipient_key_attestation(attestation, beardog_key, now)?;
    if envelope.metadata.recipient_key_id != attestation.key_id
        || envelope.metadata.recipient_key_epoch != attestation.key_epoch
        || recipient_secret.public_key() != attestation.public_key
    {
        return Err(NuclearEnvelopeError::RecipientMismatch);
    }
    let reservation = replay
        .reserve(
            NuclearReplayClaim::from(&envelope.metadata),
            envelope.metadata.expires_at,
            now,
        )
        .map_err(map_replay_error)?;

    let recipient = StaticSecret::from(*recipient_secret.0);
    let ephemeral_public = PublicKey::from(envelope.ephemeral_public_key);
    let shared = recipient.diffie_hellman(&ephemeral_public);
    if !shared.was_contributory() {
        return Err(NuclearEnvelopeError::InvalidEnvelope);
    }
    let key = derive_nuclear_key(
        shared.as_bytes(),
        &envelope.metadata,
        &envelope.ephemeral_public_key,
    );
    let aad = nuclear_aad(&envelope.metadata, &envelope.ephemeral_public_key);
    let plaintext = ChaCha20Poly1305::new(Key::from_slice(&key[..]))
        .decrypt(
            Nonce::from_slice(&envelope.metadata.nonce),
            Payload {
                msg: &envelope.ciphertext,
                aad: &aad,
            },
        )
        .map(Zeroizing::new)
        .map_err(|_| NuclearEnvelopeError::AuthenticationFailed)?;

    reservation.commit().map_err(map_replay_error)?;
    let receipt = DeliveryReceipt {
        schema: DELIVERY_RECEIPT_SCHEMA.into(),
        version: WALLET_ENVELOPE_VERSION,
        envelope_id: envelope.metadata.envelope_id,
        nonce: envelope.metadata.nonce,
        recipient_key_id: envelope.metadata.recipient_key_id.clone(),
        recipient_key_epoch: envelope.metadata.recipient_key_epoch,
        received_at: now,
        ciphertext_sha256: Sha256::digest(&envelope.ciphertext).into(),
    };
    Ok(OpenedNuclearEnvelope { plaintext, receipt })
}

const fn map_replay_error(error: ReplayLedgerError) -> NuclearEnvelopeError {
    match error {
        ReplayLedgerError::Replay => NuclearEnvelopeError::Replay,
        ReplayLedgerError::RecipientKeyRollback => NuclearEnvelopeError::RecipientKeyRollback,
        ReplayLedgerError::CapacityExhausted | ReplayLedgerError::Unavailable => {
            NuclearEnvelopeError::ReplayLedgerUnavailable
        }
    }
}

/// Encode a strict envelope for transport after the nuclear tier byte.
pub fn encode_nuclear_envelope(
    envelope: &NuclearEnvelope,
) -> Result<Vec<u8>, NuclearEnvelopeError> {
    let encoded =
        serde_json::to_vec(envelope).map_err(|_| NuclearEnvelopeError::MalformedEncoding)?;
    if encoded.len() > MAX_NUCLEAR_WIRE_BYTES {
        return Err(NuclearEnvelopeError::InvalidEnvelope);
    }
    Ok(encoded)
}

/// Decode and validate an untrusted nuclear envelope.
pub fn decode_nuclear_envelope(
    encoded: &[u8],
    now: u64,
) -> Result<NuclearEnvelope, NuclearEnvelopeError> {
    if encoded.len() > MAX_NUCLEAR_WIRE_BYTES {
        return Err(NuclearEnvelopeError::InvalidEnvelope);
    }
    let envelope: NuclearEnvelope =
        serde_json::from_slice(encoded).map_err(|_| NuclearEnvelopeError::MalformedEncoding)?;
    envelope.validate(now)?;
    Ok(envelope)
}

fn nuclear_aad(metadata: &NuclearEnvelopeMetadata, ephemeral_public_key: &[u8; 32]) -> Vec<u8> {
    let mut aad = metadata.authenticated_bytes();
    aad.extend_from_slice(ephemeral_public_key);
    aad
}

fn derive_nuclear_key(
    shared_secret: &[u8; 32],
    metadata: &NuclearEnvelopeMetadata,
    ephemeral_public_key: &[u8; 32],
) -> Zeroizing<[u8; 32]> {
    let mut salt = Vec::with_capacity(
        NUCLEAR_HKDF_SALT.len() + metadata.envelope_id.len() + metadata.nonce.len(),
    );
    salt.extend_from_slice(NUCLEAR_HKDF_SALT);
    salt.extend_from_slice(&metadata.envelope_id);
    salt.extend_from_slice(&metadata.nonce);
    let mut info = Vec::with_capacity(NUCLEAR_HKDF_INFO.len() + ephemeral_public_key.len());
    info.extend_from_slice(NUCLEAR_HKDF_INFO);
    info.extend_from_slice(ephemeral_public_key);
    let prk = Zeroizing::new(crate::crypto::hmac_sha256(&salt, shared_secret));
    let mut expand = <Hmac<Sha256> as HmacKeyInit>::new_from_slice(&prk[..])
        .expect("HMAC-SHA256 accepts any key length");
    expand.update(&info);
    expand.update(&[1]);
    let mut expanded: [u8; 32] = expand.finalize().into_bytes().into();
    let key = Zeroizing::new(expanded);
    expanded.zeroize();
    key
}

/// Signal tier prefix bytes.
pub mod signal {
    /// Clear signal — local same-gate IPC where the wire is trusted.
    pub const CLEAR: u8 = 0xEC;

    /// Mito-obfuscated — cross-gate WAN connections (family seed HMAC).
    #[allow(
        dead_code,
        reason = "Tier 2 wire protocol — activated when cross-gate WAN transport ships"
    )]
    pub const MITO: u8 = 0xED;

    /// Nuclear-sealed — privileged protocol negotiation.
    #[allow(
        dead_code,
        reason = "Tier 3 wire protocol — activated for privileged negotiation"
    )]
    pub const NUCLEAR: u8 = 0xEE;

    /// All signal tier prefixes, ordered by tier.
    #[allow(
        dead_code,
        reason = "wire protocol spec — used when multi-tier routing ships"
    )]
    pub const ALL: [u8; 3] = [CLEAR, MITO, NUCLEAR];
}

/// Protocol type identifiers (second byte after the signal prefix).
///
/// These constants define the wire protocol registry. Only `NDJSON_JSONRPC`
/// and `BTSP_JSON_LINE` are currently active; others are reserved for future
/// transport modes.
#[allow(
    dead_code,
    reason = "wire protocol spec — constants activated as transports ship"
)]
pub mod protocol {
    /// Lightweight health probe.
    pub const PROBE: u8 = 0x00;

    /// NDJSON JSON-RPC — standard ecosystem IPC.
    pub const NDJSON_JSONRPC: u8 = 0x01;

    /// BTSP Binary — length-prefixed binary handshake.
    pub const BTSP_BINARY: u8 = 0x02;

    /// BTSP JSON-line — JSON-line `ClientHello` handshake.
    pub const BTSP_JSON_LINE: u8 = 0x03;

    /// HTTP/1.1 — axum/hyper over UDS.
    pub const HTTP: u8 = 0x04;

    /// Encrypted Resume — post-BTSP session resume.
    pub const ENCRYPTED_RESUME: u8 = 0x05;

    /// Dark Forest Beacon — birdsong beacon packet.
    pub const DARK_FOREST_BEACON: u8 = 0x06;

    /// Mesh Relay — songBird relay-routed frame.
    pub const MESH_RELAY: u8 = 0x07;

    /// All protocol type identifiers, ordered by value.
    pub const ALL: [u8; 8] = [
        PROBE,
        NDJSON_JSONRPC,
        BTSP_BINARY,
        BTSP_JSON_LINE,
        HTTP,
        ENCRYPTED_RESUME,
        DARK_FOREST_BEACON,
        MESH_RELAY,
    ];
}

/// Clear signal prefix for NDJSON JSON-RPC over UDS.
///
/// This is the standard prefix cellMembrane prepends to all outbound
/// UDS JSON-RPC connections: `[0xEC, 0x01]`.
pub const CLEAR_JSONRPC_SIGNAL: [u8; 2] = [signal::CLEAR, protocol::NDJSON_JSONRPC];

/// Configuration for riboCipher transport behavior.
///
/// Maps to `[transport.ribocipher]` in `membrane.toml`.
#[derive(Debug, Clone)]
#[allow(
    dead_code,
    reason = "signal_tier and mito_key used by Tier 2/3 transport (not yet active)"
)]
pub struct RiboCipherConfig {
    /// Signal tier for outbound connections ("clear", "mito", "nuclear").
    pub signal_tier: SignalTier,
    /// Policy for inbound connections without a riboCipher signal.
    pub unsignalled_policy: UnsignalledPolicy,
    /// Derived mito key (32 bytes from HKDF), if family seed is available.
    mito_key: Option<[u8; 32]>,
}

/// Signal tier for outbound connections.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(
    dead_code,
    reason = "Mito/Nuclear variants activated when cross-gate transport ships"
)]
pub enum SignalTier {
    /// Tier 1: clear signal, suitable for local UDS.
    Clear,
    /// Tier 2: mito-obfuscated, suitable for cross-gate WAN.
    Mito,
    /// Tier 3: nuclear-sealed, privileged.
    Nuclear,
}

/// Policy for unsignalled (legacy) inbound connections.
///
/// `Warn` was removed in Wave 116 (2 waves past its Wave 114 deadline).
/// Legacy TOML configs with `unsignalled_policy = "warn"` are silently
/// promoted to `Reject`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnsignalledPolicy {
    /// Log error, fall through to legacy peek logic (probe/transition only).
    Error,
    /// Reject with JSON-RPC error -32002 (default since Wave 113).
    Reject,
}

impl Default for RiboCipherConfig {
    fn default() -> Self {
        Self {
            signal_tier: SignalTier::Clear,
            unsignalled_policy: UnsignalledPolicy::Reject,
            mito_key: None,
        }
    }
}

impl RiboCipherConfig {
    /// Load from a parsed TOML table (from `membrane.toml`).
    #[must_use]
    #[allow(
        dead_code,
        reason = "Tier 2/3 config parsing — activated when cross-gate transport ships"
    )]
    pub fn from_toml(table: &toml::Table) -> Self {
        let section = table
            .get("transport")
            .and_then(|t| t.as_table())
            .and_then(|t| t.get("ribocipher"))
            .and_then(|r| r.as_table());

        let Some(rc) = section else {
            return Self::default();
        };

        let signal_tier =
            rc.get("signal_tier")
                .and_then(|v| v.as_str())
                .map_or(SignalTier::Clear, |s| match s {
                    "mito" => SignalTier::Mito,
                    "nuclear" => SignalTier::Nuclear,
                    _ => SignalTier::Clear,
                });

        let unsignalled_policy = rc
            .get("unsignalled_policy")
            .and_then(|v| v.as_str())
            .map_or(UnsignalledPolicy::Reject, |s| match s {
                "warn" => {
                    tracing::warn!(
                        "unsignalled_policy = \"warn\" removed in Wave 116 — promoted to reject"
                    );
                    UnsignalledPolicy::Reject
                }
                "error" => UnsignalledPolicy::Error,
                _ => UnsignalledPolicy::Reject,
            });

        let mito_key = derive_mito_key_from_env();

        Self {
            signal_tier,
            unsignalled_policy,
            mito_key,
        }
    }

    /// Construct with an explicit mito key (for testing or pre-derived contexts).
    #[must_use]
    #[allow(
        dead_code,
        reason = "Tier 2 mito key injection — activated when cross-gate transport ships"
    )]
    pub const fn with_mito_key(mut self, key: [u8; 32]) -> Self {
        self.mito_key = Some(key);
        self
    }

    /// Whether legacy fallback (raw JSON without signal) should be attempted.
    ///
    /// In `Reject` mode (Wave 113+), no fallback — if the peer doesn't respond
    /// to the riboCipher signal, the connection fails immediately.
    #[must_use]
    pub const fn allows_fallback(&self) -> bool {
        matches!(self.unsignalled_policy, UnsignalledPolicy::Error)
    }

    /// JSON-RPC error code for rejected unsignalled connections.
    #[allow(
        dead_code,
        reason = "used when unsignalled rejection response is wired"
    )]
    pub const REJECT_ERROR_CODE: i32 = -32002;

    /// Policy for health probes — allows raw JSON fallback even in Wave 113+.
    ///
    /// Health probes need to detect *any* alive primal regardless of riboCipher
    /// compliance. This uses Error-level policy (signal first, raw fallback).
    #[must_use]
    pub const fn probe_policy() -> Self {
        Self {
            signal_tier: SignalTier::Clear,
            unsignalled_policy: UnsignalledPolicy::Error,
            mito_key: None,
        }
    }

    /// Returns the wire prefix bytes for the configured tier and protocol.
    #[allow(
        dead_code,
        reason = "Tier 2/3 outbound prefix — activated when cross-gate transport ships"
    )]
    pub fn outbound_prefix(&self, protocol_type: u8) -> Result<Vec<u8>, NuclearEnvelopeError> {
        match self.signal_tier {
            SignalTier::Clear => Ok(vec![signal::CLEAR, protocol_type]),
            SignalTier::Mito => Ok(self.mito_key.as_ref().map_or_else(
                || vec![signal::CLEAR, protocol_type],
                |key| {
                    let tag = mito_hmac_tag(key, protocol_type);
                    let mut prefix = Vec::with_capacity(5);
                    prefix.push(signal::MITO);
                    prefix.extend_from_slice(&tag);
                    prefix
                },
            )),
            SignalTier::Nuclear => Err(NuclearEnvelopeError::CleartextForbidden),
        }
    }

    /// Verify a mito-tier signal tag against known protocol types.
    ///
    /// Returns the protocol type if the tag matches any known type, or `None`.
    #[must_use]
    #[allow(
        dead_code,
        reason = "Tier 2 mito tag verification — activated when cross-gate transport ships"
    )]
    pub fn verify_mito_tag(&self, tag: &[u8; 4]) -> Option<u8> {
        let key = self.mito_key.as_ref()?;
        (0x00..=0x07).find(|&proto| mito_hmac_tag(key, proto) == *tag)
    }
}

// ── Key derivation (Tier 2/3 — not yet active) ────────────────────────

#[allow(
    dead_code,
    reason = "Tier 2 mito key derivation — activated when cross-gate transport ships"
)]
/// HKDF-SHA256 salt for riboCipher key derivation.
const HKDF_SALT: &[u8] = b"ribocipher-v1";

#[allow(dead_code, reason = "Tier 2 mito key derivation")]
/// HKDF info parameter for mito-tier signal key.
const HKDF_INFO_MITO: &[u8] = b"mito-signal";

/// Derive the mito key from the family seed environment variable.
///
/// Reads family seed from `MEMBRANE_FAMILY_SEED` (or legacy
/// `BEARDOG_FAMILY_SEED`/`FAMILY_SEED`). Value may be a path to a key
/// file or an inline seed. Falls back gracefully to `None` if unavailable.
#[allow(dead_code, reason = "Tier 2 mito key derivation")]
fn derive_mito_key_from_env() -> Option<[u8; 32]> {
    let seed_source = cellmembrane_types::service::resolve_family_seed_env()?;
    let seed_bytes = if std::path::Path::new(&seed_source).exists() {
        std::fs::read(&seed_source).ok()?
    } else {
        seed_source.into_bytes()
    };
    Some(crate::crypto::hkdf_sha256(
        &seed_bytes,
        HKDF_SALT,
        HKDF_INFO_MITO,
    ))
}

/// Compute the 4-byte HMAC tag for a mito-tier signal.
///
/// `tag = HMAC-SHA256(mito_key, [protocol_type])[0..4]`
#[allow(dead_code, reason = "Tier 2 mito tag computation")]
fn mito_hmac_tag(mito_key: &[u8; 32], protocol_type: u8) -> [u8; 4] {
    let digest = crate::crypto::hmac_sha256(mito_key, &[protocol_type]);
    let mut tag = [0u8; 4];
    tag.copy_from_slice(&digest[..4]);
    tag
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::hkdf_sha256;
    use cellmembrane_types::wallet_envelope::{NUCLEAR_ENVELOPE_SCHEMA, RECIPIENT_KEY_SCHEMA};

    #[test]
    fn clear_signal_is_two_bytes() {
        assert_eq!(CLEAR_JSONRPC_SIGNAL, [0xEC, 0x01]);
    }

    #[test]
    fn signal_bytes_avoid_json_and_http() {
        const _: () = assert!(signal::CLEAR > 0x7F, "must not be ASCII printable");
        const _: () = assert!(signal::MITO > 0x7F);
        const _: () = assert!(signal::NUCLEAR > 0x7F);
        assert_ne!(signal::CLEAR, b'{');
        assert_ne!(signal::CLEAR, b'[');
    }

    #[test]
    fn default_config_is_clear_reject() {
        let cfg = RiboCipherConfig::default();
        assert_eq!(cfg.signal_tier, SignalTier::Clear);
        assert_eq!(cfg.unsignalled_policy, UnsignalledPolicy::Reject);
    }

    #[test]
    fn from_toml_parses_section() {
        let toml_str = r#"
[transport.ribocipher]
signal_tier = "clear"
unsignalled_policy = "reject"
"#;
        let parsed: toml::Table = toml_str.parse().unwrap();
        let cfg = RiboCipherConfig::from_toml(&parsed);
        assert_eq!(cfg.signal_tier, SignalTier::Clear);
        assert_eq!(cfg.unsignalled_policy, UnsignalledPolicy::Reject);
    }

    #[test]
    fn from_toml_handles_missing_section() {
        let toml_str = r#"
[membrane]
name = "test"
"#;
        let parsed: toml::Table = toml_str.parse().unwrap();
        let cfg = RiboCipherConfig::from_toml(&parsed);
        assert_eq!(cfg.signal_tier, SignalTier::Clear);
        assert_eq!(cfg.unsignalled_policy, UnsignalledPolicy::Reject);
    }

    #[test]
    fn from_toml_explicit_warn_still_valid() {
        let toml_str = r#"
[transport.ribocipher]
signal_tier = "clear"
unsignalled_policy = "warn"
"#;
        let parsed: toml::Table = toml_str.parse().unwrap();
        let cfg = RiboCipherConfig::from_toml(&parsed);
        assert_eq!(cfg.unsignalled_policy, UnsignalledPolicy::Reject);
    }

    #[test]
    fn reject_disallows_fallback() {
        let cfg = RiboCipherConfig::default();
        assert_eq!(cfg.unsignalled_policy, UnsignalledPolicy::Reject);
        assert!(!cfg.allows_fallback());
    }

    #[test]
    fn error_allows_fallback() {
        let toml_str = r#"
[transport.ribocipher]
unsignalled_policy = "error"
"#;
        let parsed: toml::Table = toml_str.parse().unwrap();
        let cfg = RiboCipherConfig::from_toml(&parsed);
        assert!(cfg.allows_fallback());
    }

    #[test]
    fn outbound_prefix_clear() {
        let cfg = RiboCipherConfig::default();
        let prefix = cfg.outbound_prefix(protocol::NDJSON_JSONRPC).unwrap();
        assert_eq!(prefix, vec![0xEC, 0x01]);
    }

    #[test]
    fn outbound_prefix_mito_with_key() {
        let key = hkdf_sha256(b"test-family-seed", HKDF_SALT, HKDF_INFO_MITO);
        let cfg = RiboCipherConfig {
            signal_tier: SignalTier::Mito,
            unsignalled_policy: UnsignalledPolicy::Error,
            mito_key: Some(key),
        };
        let prefix = cfg.outbound_prefix(protocol::NDJSON_JSONRPC).unwrap();
        assert_eq!(prefix.len(), 5);
        assert_eq!(prefix[0], signal::MITO);
    }

    #[test]
    fn outbound_prefix_mito_without_key_falls_back() {
        let cfg = RiboCipherConfig {
            signal_tier: SignalTier::Mito,
            unsignalled_policy: UnsignalledPolicy::Error,
            mito_key: None,
        };
        let prefix = cfg.outbound_prefix(protocol::NDJSON_JSONRPC).unwrap();
        assert_eq!(prefix, vec![signal::CLEAR, protocol::NDJSON_JSONRPC]);
    }

    #[test]
    fn outbound_prefix_nuclear_never_falls_back() {
        let cfg = RiboCipherConfig {
            signal_tier: SignalTier::Nuclear,
            unsignalled_policy: UnsignalledPolicy::Error,
            mito_key: Some([7; 32]),
        };
        assert_eq!(
            cfg.outbound_prefix(protocol::NDJSON_JSONRPC),
            Err(NuclearEnvelopeError::CleartextForbidden)
        );
    }

    #[test]
    fn mito_tag_is_deterministic() {
        let key = hkdf_sha256(b"determinism-test", HKDF_SALT, HKDF_INFO_MITO);
        let tag1 = mito_hmac_tag(&key, protocol::NDJSON_JSONRPC);
        let tag2 = mito_hmac_tag(&key, protocol::NDJSON_JSONRPC);
        assert_eq!(tag1, tag2);
    }

    #[test]
    fn mito_tags_differ_by_protocol() {
        let key = hkdf_sha256(b"protocol-diff", HKDF_SALT, HKDF_INFO_MITO);
        let tag_json = mito_hmac_tag(&key, protocol::NDJSON_JSONRPC);
        let tag_http = mito_hmac_tag(&key, protocol::HTTP);
        assert_ne!(tag_json, tag_http);
    }

    #[test]
    fn verify_mito_tag_roundtrip() {
        let key = hkdf_sha256(b"verify-roundtrip", HKDF_SALT, HKDF_INFO_MITO);
        let cfg = RiboCipherConfig {
            signal_tier: SignalTier::Mito,
            unsignalled_policy: UnsignalledPolicy::Error,
            mito_key: Some(key),
        };
        let tag = mito_hmac_tag(&key, protocol::BTSP_BINARY);
        let verified = cfg.verify_mito_tag(&tag);
        assert_eq!(verified, Some(protocol::BTSP_BINARY));
    }

    #[test]
    fn verify_mito_tag_rejects_invalid() {
        let key = hkdf_sha256(b"reject-test", HKDF_SALT, HKDF_INFO_MITO);
        let cfg = RiboCipherConfig {
            signal_tier: SignalTier::Mito,
            unsignalled_policy: UnsignalledPolicy::Error,
            mito_key: Some(key),
        };
        let bad_tag = [0xFF, 0xFF, 0xFF, 0xFF];
        assert_eq!(cfg.verify_mito_tag(&bad_tag), None);
    }

    #[test]
    fn hkdf_produces_32_bytes() {
        let key = hkdf_sha256(b"input-material", b"salt", b"info");
        assert_eq!(key.len(), 32);
        assert_ne!(key, [0u8; 32]);
    }

    #[test]
    fn hkdf_different_info_different_key() {
        let k1 = hkdf_sha256(b"same-ikm", b"same-salt", b"info-a");
        let k2 = hkdf_sha256(b"same-ikm", b"same-salt", b"info-b");
        assert_ne!(k1, k2);
    }

    #[test]
    fn protocol_types_are_distinct() {
        let types = [
            protocol::PROBE,
            protocol::NDJSON_JSONRPC,
            protocol::BTSP_BINARY,
            protocol::BTSP_JSON_LINE,
            protocol::HTTP,
            protocol::ENCRYPTED_RESUME,
            protocol::DARK_FOREST_BEACON,
            protocol::MESH_RELAY,
        ];
        let mut seen = std::collections::HashSet::new();
        for t in types {
            assert!(seen.insert(t), "duplicate protocol type: {t:#x}");
        }
    }

    fn signed_attestation(
        recipient: &RecipientSecretKey,
        epoch: u64,
        signer: &ed25519_dalek::SigningKey,
        now: u64,
    ) -> RecipientKeyAttestation {
        use ed25519_dalek::Signer;

        let mut attestation = RecipientKeyAttestation {
            schema: RECIPIENT_KEY_SCHEMA.into(),
            version: WALLET_ENVELOPE_VERSION,
            key_id: format!("wallet-key-{epoch}"),
            key_epoch: epoch,
            public_key: recipient.public_key(),
            valid_from: now.saturating_sub(1),
            expires_at: now + 3_600,
            beardog_signature: vec![0; 64],
        };
        attestation.beardog_signature = signer
            .sign(&attestation.signing_bytes())
            .to_bytes()
            .to_vec();
        attestation
    }

    fn metadata(attestation: &RecipientKeyAttestation, now: u64) -> NuclearEnvelopeMetadata {
        NuclearEnvelopeMetadata {
            schema: NUCLEAR_ENVELOPE_SCHEMA.into(),
            version: WALLET_ENVELOPE_VERSION,
            envelope_id: [0; 16],
            recipient_key_id: attestation.key_id.clone(),
            recipient_key_epoch: attestation.key_epoch,
            capability_handle: "wallet.transfer/opaque-handle".into(),
            provider: "sovereign-wallet".into(),
            created_at: now,
            expires_at: now + 60,
            nonce: [0; 12],
        }
    }

    #[test]
    fn nuclear_roundtrip_and_receipt_are_secret_free() {
        let now = 1_800_000_000;
        let beardog = ed25519_dalek::SigningKey::from_bytes(&[42; 32]);
        let recipient = RecipientSecretKey::from_bytes(Zeroizing::new([7; 32]));
        let attestation = signed_attestation(&recipient, 1, &beardog, now);
        let envelope = seal_nuclear_envelope(
            metadata(&attestation, now),
            b"wallet secret material",
            &attestation,
            &beardog.verifying_key(),
            now,
        )
        .unwrap();
        let encoded = encode_nuclear_envelope(&envelope).unwrap();
        assert!(
            !encoded
                .windows(b"wallet secret material".len())
                .any(|window| window == b"wallet secret material")
        );
        let decoded = decode_nuclear_envelope(&encoded, now).unwrap();
        let opened = open_nuclear_envelope(
            &decoded,
            &recipient,
            &attestation,
            &beardog.verifying_key(),
            &InMemoryReplayLedger::default(),
            now,
        )
        .unwrap();
        assert_eq!(opened.plaintext(), b"wallet secret material");
        let receipt_json = serde_json::to_string(opened.receipt()).unwrap();
        assert!(!receipt_json.contains("secret"));
        assert!(!receipt_json.contains("address"));
        assert!(!receipt_json.contains("identity"));
    }

    #[test]
    fn nuclear_tampering_is_rejected() {
        let now = 1_800_000_000;
        let beardog = ed25519_dalek::SigningKey::from_bytes(&[41; 32]);
        let recipient = RecipientSecretKey::from_bytes(Zeroizing::new([8; 32]));
        let attestation = signed_attestation(&recipient, 1, &beardog, now);
        let envelope = seal_nuclear_envelope(
            metadata(&attestation, now),
            b"payload",
            &attestation,
            &beardog.verifying_key(),
            now,
        )
        .unwrap();
        let mut tampered = envelope.clone();
        tampered.metadata.provider = "tampered-provider".into();
        let ledger = InMemoryReplayLedger::default();
        assert!(matches!(
            open_nuclear_envelope(
                &tampered,
                &recipient,
                &attestation,
                &beardog.verifying_key(),
                &ledger,
                now,
            ),
            Err(NuclearEnvelopeError::AuthenticationFailed)
        ));
        assert_eq!(
            open_nuclear_envelope(
                &envelope,
                &recipient,
                &attestation,
                &beardog.verifying_key(),
                &ledger,
                now,
            )
            .unwrap()
            .plaintext(),
            b"payload"
        );
    }

    #[test]
    fn nuclear_replay_is_rejected() {
        let now = 1_800_000_000;
        let beardog = ed25519_dalek::SigningKey::from_bytes(&[40; 32]);
        let recipient = RecipientSecretKey::from_bytes(Zeroizing::new([9; 32]));
        let attestation = signed_attestation(&recipient, 1, &beardog, now);
        let envelope = seal_nuclear_envelope(
            metadata(&attestation, now),
            b"payload",
            &attestation,
            &beardog.verifying_key(),
            now,
        )
        .unwrap();
        let guard = InMemoryReplayLedger::default();
        open_nuclear_envelope(
            &envelope,
            &recipient,
            &attestation,
            &beardog.verifying_key(),
            &guard,
            now,
        )
        .unwrap();
        assert!(matches!(
            open_nuclear_envelope(
                &envelope,
                &recipient,
                &attestation,
                &beardog.verifying_key(),
                &guard,
                now,
            ),
            Err(NuclearEnvelopeError::Replay)
        ));
    }

    #[test]
    fn replay_reservation_blocks_duplicates_and_abort_releases() {
        let ledger = InMemoryReplayLedger::new(2);
        let claim = NuclearReplayClaim {
            envelope_id: [1; 16],
            nonce: [2; 12],
            recipient_key_epoch: 1,
        };
        let reservation = ledger.reserve(claim, 200, 100).unwrap();
        assert!(matches!(
            ledger.reserve(claim, 200, 100),
            Err(ReplayLedgerError::Replay)
        ));
        reservation.abort();
        ledger.reserve(claim, 200, 100).unwrap().commit().unwrap();
        assert!(matches!(
            ledger.reserve(claim, 200, 100),
            Err(ReplayLedgerError::Replay)
        ));
    }

    #[test]
    fn replay_ledger_prunes_expired_and_fails_closed_at_capacity() {
        let ledger = InMemoryReplayLedger::new(1);
        let first = NuclearReplayClaim {
            envelope_id: [1; 16],
            nonce: [1; 12],
            recipient_key_epoch: 1,
        };
        let second = NuclearReplayClaim {
            envelope_id: [2; 16],
            nonce: [2; 12],
            recipient_key_epoch: 1,
        };
        ledger.reserve(first, 110, 100).unwrap().commit().unwrap();
        assert!(matches!(
            ledger.reserve(second, 120, 100),
            Err(ReplayLedgerError::CapacityExhausted)
        ));
        ledger.reserve(second, 120, 110).unwrap().commit().unwrap();
    }

    #[test]
    fn low_order_x25519_recipient_is_rejected_on_seal() {
        use ed25519_dalek::Signer;

        let now = 1_800_000_000;
        let beardog = ed25519_dalek::SigningKey::from_bytes(&[37; 32]);
        let recipient = RecipientSecretKey::from_bytes(Zeroizing::new([13; 32]));
        let mut attestation = signed_attestation(&recipient, 1, &beardog, now);
        attestation.public_key = {
            let mut point = [0; 32];
            point[0] = 1;
            point
        };
        attestation.beardog_signature = beardog
            .sign(&attestation.signing_bytes())
            .to_bytes()
            .to_vec();
        assert!(matches!(
            seal_nuclear_envelope(
                metadata(&attestation, now),
                b"payload",
                &attestation,
                &beardog.verifying_key(),
                now,
            ),
            Err(NuclearEnvelopeError::InvalidAttestation)
        ));
    }

    #[test]
    fn low_order_x25519_ephemeral_is_rejected_and_claim_aborts() {
        let now = 1_800_000_000;
        let beardog = ed25519_dalek::SigningKey::from_bytes(&[36; 32]);
        let recipient = RecipientSecretKey::from_bytes(Zeroizing::new([14; 32]));
        let attestation = signed_attestation(&recipient, 1, &beardog, now);
        let envelope = seal_nuclear_envelope(
            metadata(&attestation, now),
            b"payload",
            &attestation,
            &beardog.verifying_key(),
            now,
        )
        .unwrap();
        let mut low_order = envelope.clone();
        low_order.ephemeral_public_key = [0; 32];
        low_order.ephemeral_public_key[0] = 1;
        let ledger = InMemoryReplayLedger::default();
        assert!(matches!(
            open_nuclear_envelope(
                &low_order,
                &recipient,
                &attestation,
                &beardog.verifying_key(),
                &ledger,
                now,
            ),
            Err(NuclearEnvelopeError::InvalidEnvelope)
        ));
        assert_eq!(
            open_nuclear_envelope(
                &envelope,
                &recipient,
                &attestation,
                &beardog.verifying_key(),
                &ledger,
                now,
            )
            .unwrap()
            .plaintext(),
            b"payload"
        );
    }

    #[test]
    fn nuclear_expiry_and_future_creation_are_rejected() {
        let now = 1_800_000_000;
        let beardog = ed25519_dalek::SigningKey::from_bytes(&[39; 32]);
        let recipient = RecipientSecretKey::from_bytes(Zeroizing::new([10; 32]));
        let attestation = signed_attestation(&recipient, 1, &beardog, now);
        let mut expired = metadata(&attestation, now);
        expired.created_at = now - 61;
        expired.expires_at = now;
        assert!(
            seal_nuclear_envelope(
                expired,
                b"payload",
                &attestation,
                &beardog.verifying_key(),
                now,
            )
            .is_err()
        );
        let mut future = metadata(&attestation, now);
        future.created_at = now + 31;
        future.expires_at = now + 60;
        assert!(
            seal_nuclear_envelope(
                future,
                b"payload",
                &attestation,
                &beardog.verifying_key(),
                now,
            )
            .is_err()
        );
    }

    #[test]
    fn recipient_key_rollback_is_rejected_after_rotation() {
        let now = 1_800_000_000;
        let beardog = ed25519_dalek::SigningKey::from_bytes(&[38; 32]);
        let old_recipient = RecipientSecretKey::from_bytes(Zeroizing::new([11; 32]));
        let new_recipient = RecipientSecretKey::from_bytes(Zeroizing::new([12; 32]));
        let old_attestation = signed_attestation(&old_recipient, 1, &beardog, now);
        let new_attestation = signed_attestation(&new_recipient, 2, &beardog, now);
        let new_envelope = seal_nuclear_envelope(
            metadata(&new_attestation, now),
            b"new",
            &new_attestation,
            &beardog.verifying_key(),
            now,
        )
        .unwrap();
        let old_envelope = seal_nuclear_envelope(
            metadata(&old_attestation, now),
            b"old",
            &old_attestation,
            &beardog.verifying_key(),
            now,
        )
        .unwrap();
        let guard = InMemoryReplayLedger::default();
        open_nuclear_envelope(
            &new_envelope,
            &new_recipient,
            &new_attestation,
            &beardog.verifying_key(),
            &guard,
            now,
        )
        .unwrap();
        assert!(matches!(
            open_nuclear_envelope(
                &old_envelope,
                &old_recipient,
                &old_attestation,
                &beardog.verifying_key(),
                &guard,
                now,
            ),
            Err(NuclearEnvelopeError::RecipientKeyRollback)
        ));
    }

    #[test]
    fn malformed_and_unknown_wire_fields_are_rejected() {
        assert!(matches!(
            decode_nuclear_envelope(br#"{"cleartext":"forbidden"}"#, 1_800_000_000),
            Err(NuclearEnvelopeError::MalformedEncoding)
        ));
        let oversized = vec![b'x'; MAX_NUCLEAR_WIRE_BYTES + 1];
        assert!(matches!(
            decode_nuclear_envelope(&oversized, 1_800_000_000),
            Err(NuclearEnvelopeError::InvalidEnvelope)
        ));
    }

    #[test]
    fn x25519_rfc_7748_public_key_vector() {
        let secret: [u8; 32] =
            hex::decode("77076d0a7318a57d3c16c17251b26645df4c2f87ebc0992ab177fba51db92c2a")
                .unwrap()
                .try_into()
                .unwrap();
        let expected =
            hex::decode("8520f0098930a754748b7ddcb43ef75a0dbf3a0d26381af4eba4a98eaa9b4e6a")
                .unwrap();
        assert_eq!(
            PublicKey::from(&StaticSecret::from(secret))
                .to_bytes()
                .as_slice(),
            expected
        );
    }

    #[test]
    fn chacha20_poly1305_rfc_8439_vector() {
        let key = <[u8; 32]>::try_from(
            hex::decode("808182838485868788898a8b8c8d8e8f909192939495969798999a9b9c9d9e9f")
                .unwrap(),
        )
        .unwrap();
        let nonce = <[u8; 12]>::try_from(hex::decode("070000004041424344454647").unwrap()).unwrap();
        let aad = hex::decode("50515253c0c1c2c3c4c5c6c7").unwrap();
        let plaintext = b"Ladies and Gentlemen of the class of '99: If I could offer you only one tip for the future, sunscreen would be it.";
        let encrypted = ChaCha20Poly1305::new(Key::from_slice(&key))
            .encrypt(
                Nonce::from_slice(&nonce),
                Payload {
                    msg: plaintext,
                    aad: &aad,
                },
            )
            .unwrap();
        assert_eq!(
            &encrypted[..16],
            &hex::decode("d31a8d34648e60db7b86afbc53ef7ec2").unwrap()
        );
    }
}
