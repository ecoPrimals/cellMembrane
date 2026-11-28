// SPDX-License-Identifier: AGPL-3.0-or-later

use std::collections::{BTreeMap, VecDeque};

use cellmembrane_types::wallet_envelope::NuclearEnvelope;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::auth::{OidcValidation, PasskeyValidation};

/// Mailbox operation failure. Variants contain no request bodies or identity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum MailboxError {
    /// New submissions are disabled.
    #[error("submissions disabled")]
    SubmissionsDisabled,
    /// Required authorization evidence is absent or stale.
    #[error("authorization denied")]
    Unauthorized,
    /// Request or ciphertext exceeds the configured bound.
    #[error("payload too large")]
    PayloadTooLarge,
    /// Payload could not be decoded or validated.
    #[error("malformed payload")]
    MalformedPayload,
    /// Submission rate was exceeded.
    #[error("rate limited")]
    RateLimited,
    /// Envelope already exists.
    #[error("duplicate envelope")]
    Duplicate,
    /// Queue is empty.
    #[error("queue empty")]
    Empty,
    /// Claim token does not own the active delivery lease.
    #[error("claim conflict")]
    ClaimConflict,
}

/// Runtime mailbox policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MailboxConfig {
    /// Maximum queued envelopes.
    pub max_queue_depth: usize,
    /// Maximum authorization age.
    pub max_auth_age_secs: u64,
    /// Delivery claim lease duration.
    pub claim_lease_secs: u64,
    /// Kill switch. This blocks only submission; existing queue entries remain.
    pub submissions_enabled: bool,
}

/// Evidence required for routine submission.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthorizationEvidence {
    /// Cryptographically validated fresh Okta assertion.
    pub okta: OidcValidation,
    /// Cryptographically validated registered passkey assertion.
    pub passkey: PasskeyValidation,
}

impl AuthorizationEvidence {
    fn is_fresh(&self, now: u64, max_age: u64) -> bool {
        self.okta.mfa
            && self.okta.authenticated_at <= now
            && now.saturating_sub(self.okta.authenticated_at) <= max_age
            && !self.passkey.credential_id.is_empty()
    }
}

#[derive(Clone)]
struct Entry {
    envelope: NuclearEnvelope,
    claim: Option<ClaimLease>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ClaimLease {
    token: [u8; 16],
    expires_at: u64,
}

/// Claimed ciphertext and opaque token required for acknowledgement.
#[derive(Clone)]
pub struct QueueClaim {
    /// Ciphertext envelope. No plaintext enters the mailbox.
    pub envelope: NuclearEnvelope,
    /// Opaque acknowledgement token.
    pub ack_token: [u8; 16],
}

/// In-memory model of Durable Object mailbox semantics.
///
/// The Worker adapter serializes equivalent transitions through one Durable
/// Object, whose single-threaded event loop and transactional storage provide
/// the same compare-and-delete boundary.
#[derive(Clone)]
pub struct Mailbox {
    config: MailboxConfig,
    queue: VecDeque<[u8; 16]>,
    entries: BTreeMap<[u8; 16], Entry>,
}

impl Mailbox {
    /// Construct an empty mailbox.
    #[must_use]
    pub const fn new(config: MailboxConfig) -> Self {
        Self {
            config,
            queue: VecDeque::new(),
            entries: BTreeMap::new(),
        }
    }

    /// Change submission state without deleting queued ciphertext.
    pub const fn set_submissions_enabled(&mut self, enabled: bool) {
        self.config.submissions_enabled = enabled;
    }

    /// Number of queued ciphertext envelopes.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether no ciphertext is queued.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Submit validated ciphertext with fresh Okta MFA and one passkey.
    ///
    /// # Errors
    ///
    /// Fails closed for kill switch, stale authorization, invalid envelope,
    /// duplicate ID, or queue pressure.
    pub fn submit(
        &mut self,
        envelope: NuclearEnvelope,
        evidence: &AuthorizationEvidence,
        now: u64,
    ) -> Result<(), MailboxError> {
        if !self.config.submissions_enabled {
            return Err(MailboxError::SubmissionsDisabled);
        }
        if !evidence.is_fresh(now, self.config.max_auth_age_secs) {
            return Err(MailboxError::Unauthorized);
        }
        envelope
            .validate(now)
            .map_err(|_| MailboxError::MalformedPayload)?;
        if self.entries.len() >= self.config.max_queue_depth {
            return Err(MailboxError::RateLimited);
        }
        let id = envelope.metadata.envelope_id;
        if self.entries.contains_key(&id) {
            return Err(MailboxError::Duplicate);
        }
        self.entries.insert(
            id,
            Entry {
                envelope,
                claim: None,
            },
        );
        self.queue.push_back(id);
        Ok(())
    }

    /// Remove all expired ciphertext entries and stale queue indexes.
    pub fn expire(&mut self, now: u64) {
        self.entries
            .retain(|_, entry| entry.envelope.metadata.expires_at > now);
        self.queue.retain(|id| self.entries.contains_key(id));
    }

    /// Claim the oldest ciphertext. Active leases prevent concurrent delivery.
    ///
    /// A lost acknowledgement permits redelivery only after the claim lease.
    ///
    /// # Errors
    ///
    /// Returns empty if every live queue entry is actively leased.
    pub fn claim(&mut self, now: u64, token: [u8; 16]) -> Result<QueueClaim, MailboxError> {
        self.expire(now);
        for id in &self.queue {
            let entry = self
                .entries
                .get_mut(id)
                .ok_or(MailboxError::ClaimConflict)?;
            let available = entry.claim.is_none_or(|claim| claim.expires_at <= now);
            if available {
                entry.claim = Some(ClaimLease {
                    token,
                    expires_at: now.saturating_add(self.config.claim_lease_secs),
                });
                return Ok(QueueClaim {
                    envelope: entry.envelope.clone(),
                    ack_token: token,
                });
            }
        }
        Err(MailboxError::Empty)
    }

    /// Delete a ciphertext only when the exact active claim is acknowledged.
    ///
    /// # Errors
    ///
    /// Fails if the envelope does not exist, the token differs, or the lease
    /// expired. A failed acknowledgement never deletes another consumer's item.
    pub fn acknowledge(
        &mut self,
        envelope_id: [u8; 16],
        token: [u8; 16],
        now: u64,
    ) -> Result<(), MailboxError> {
        let entry = self
            .entries
            .get(&envelope_id)
            .ok_or(MailboxError::ClaimConflict)?;
        if entry.claim
            != Some(ClaimLease {
                token,
                expires_at: entry.claim.map_or(0, |claim| claim.expires_at),
            })
            || entry.claim.is_none_or(|claim| claim.expires_at <= now)
        {
            return Err(MailboxError::ClaimConflict);
        }
        self.entries.remove(&envelope_id);
        self.queue.retain(|id| *id != envelope_id);
        Ok(())
    }
}

/// Fixed-window submission limiter keyed by an adapter-generated, secret-keyed
/// digest. Raw IP addresses, users, tokens, and handles must not be used.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubmitRateLimit {
    limit: u32,
    window_secs: u64,
    buckets: BTreeMap<[u8; 32], (u64, u32)>,
}

impl SubmitRateLimit {
    /// Construct a limiter.
    #[must_use]
    pub const fn new(limit: u32, window_secs: u64) -> Self {
        Self {
            limit,
            window_secs,
            buckets: BTreeMap::new(),
        }
    }

    /// Consume one request from a pseudonymous bucket.
    ///
    /// # Errors
    ///
    /// Returns rate limited after the configured count in the current window.
    pub fn check(&mut self, key_digest: [u8; 32], now: u64) -> Result<(), MailboxError> {
        let window = now / self.window_secs.max(1);
        let bucket = self.buckets.entry(key_digest).or_insert((window, 0));
        if bucket.0 != window {
            *bucket = (window, 0);
        }
        if bucket.1 >= self.limit {
            return Err(MailboxError::RateLimited);
        }
        bucket.1 += 1;
        Ok(())
    }
}

/// Body-free structured event safe for operational logs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RedactedEvent {
    /// Stable event category.
    pub event: &'static str,
    /// HTTP status only.
    pub status: u16,
    /// Ciphertext byte count, rounded down to a coarse KiB bucket.
    pub size_kib_bucket: usize,
}

impl RedactedEvent {
    /// Create a redacted event without retaining a body, token, identity,
    /// provider, capability handle, credential ID, or network address.
    #[must_use]
    pub const fn new(event: &'static str, status: u16, body_len: usize) -> Self {
        Self {
            event,
            status,
            size_kib_bucket: body_len / 1024,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cellmembrane_types::wallet_envelope::{
        NUCLEAR_ENVELOPE_SCHEMA, NuclearEnvelopeMetadata, WALLET_ENVELOPE_VERSION,
    };

    fn envelope(now: u64) -> NuclearEnvelope {
        NuclearEnvelope {
            metadata: NuclearEnvelopeMetadata {
                schema: NUCLEAR_ENVELOPE_SCHEMA.into(),
                version: WALLET_ENVELOPE_VERSION,
                envelope_id: [1; 16],
                recipient_key_id: "key-1".into(),
                recipient_key_epoch: 1,
                capability_handle: "opaque-handle".into(),
                provider: "provider".into(),
                created_at: now,
                expires_at: now + 60,
                nonce: [2; 12],
            },
            ephemeral_public_key: [3; 32],
            ciphertext: vec![4; 32],
        }
    }

    fn evidence(now: u64) -> AuthorizationEvidence {
        AuthorizationEvidence {
            okta: OidcValidation {
                authenticated_at: now,
                mfa: true,
            },
            passkey: PasskeyValidation {
                credential_id: vec![1],
                new_sign_count: 1,
            },
        }
    }

    fn mailbox() -> Mailbox {
        Mailbox::new(MailboxConfig {
            max_queue_depth: 4,
            max_auth_age_secs: 300,
            claim_lease_secs: 10,
            submissions_enabled: true,
        })
    }

    #[test]
    fn claim_race_and_ack_loss_are_safe() {
        let now = 1_800_000_000;
        let mut mailbox = mailbox();
        mailbox.submit(envelope(now), &evidence(now), now).unwrap();
        let first = mailbox.claim(now, [5; 16]).unwrap();
        assert!(matches!(
            mailbox.claim(now, [6; 16]),
            Err(MailboxError::Empty)
        ));
        assert_eq!(
            mailbox.acknowledge(first.envelope.metadata.envelope_id, [6; 16], now),
            Err(MailboxError::ClaimConflict)
        );
        let retried = mailbox.claim(now + 11, [6; 16]).unwrap();
        assert_eq!(retried.envelope.metadata.envelope_id, [1; 16]);
        assert_eq!(
            mailbox.acknowledge([1; 16], retried.ack_token, now + 11),
            Ok(())
        );
        assert!(mailbox.is_empty());
    }

    #[test]
    fn kill_switch_preserves_existing_queue() {
        let now = 1_800_000_000;
        let mut mailbox = mailbox();
        mailbox.submit(envelope(now), &evidence(now), now).unwrap();
        mailbox.set_submissions_enabled(false);
        assert_eq!(
            mailbox.submit(envelope(now), &evidence(now), now),
            Err(MailboxError::SubmissionsDisabled)
        );
        assert_eq!(mailbox.len(), 1);
    }

    #[test]
    fn logs_are_body_free_and_redacted() {
        let event =
            serde_json::to_string(&RedactedEvent::new("submit_rejected", 401, 2345)).unwrap();
        assert_eq!(
            event,
            r#"{"event":"submit_rejected","status":401,"size_kib_bucket":2}"#
        );
        for forbidden in [
            "token",
            "credential",
            "provider",
            "handle",
            "ciphertext",
            "body",
        ] {
            assert!(!event.contains(forbidden));
        }
    }

    #[test]
    fn rate_limit_resets_only_on_new_window() {
        let mut limiter = SubmitRateLimit::new(2, 60);
        assert_eq!(limiter.check([1; 32], 10), Ok(()));
        assert_eq!(limiter.check([1; 32], 11), Ok(()));
        assert_eq!(limiter.check([1; 32], 12), Err(MailboxError::RateLimited));
        assert_eq!(limiter.check([1; 32], 60), Ok(()));
    }
}
