// SPDX-License-Identifier: AGPL-3.0-or-later

//! Cloudflare adapter. The edge has no live route in `wrangler.toml`.
//! Authorization endpoints remain fail-closed until deployment secrets exist.

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use rand_core::{OsRng, RngCore};
use serde::{Deserialize, Serialize};
use worker::*;

use crate::{MAX_HTTP_BODY_BYTES, RedactedEvent};

const MAILBOX_NAME: &str = "kevin-wallet";

#[event(fetch)]
pub async fn main(req: Request, env: Env, _ctx: Context) -> Result<Response> {
    console_error_panic_hook::set_once();
    let path = req.path();
    if path == "/healthz" && req.method() == Method::Get {
        return Response::ok("ok").map(|response| response.with_headers(security_headers()));
    }

    // The mailbox is reachable only after the outer Worker has checked a
    // deployment secret. This is not user authorization: submit additionally
    // requires an authorization grant minted after core Okta + passkey checks.
    let expected = env.secret("MAILBOX_EDGE_SECRET")?.to_string();
    let supplied = req
        .headers()
        .get("x-mailbox-edge-secret")?
        .unwrap_or_default();
    if !constant_time_eq(expected.as_bytes(), supplied.as_bytes()) {
        return Response::error("not found", 404);
    }
    if req.method() == Method::Post && path == "/mailbox/submit" {
        if env
            .var("SUBMISSIONS_ENABLED")
            .map_or(true, |value| value.to_string() != "true")
        {
            return Response::error("submissions disabled", 503);
        }
        let expected_grant = env.secret("AUTHORIZED_SUBMISSION_GRANT")?.to_string();
        let grant = req
            .headers()
            .get("x-wallet-authorization-grant")?
            .unwrap_or_default();
        if !constant_time_eq(expected_grant.as_bytes(), grant.as_bytes()) {
            console_log!(
                "{}",
                serde_json::to_string(&RedactedEvent::new("submit_rejected", 401, 0))
                    .unwrap_or_default()
            );
            return Response::error("unauthorized", 401);
        }
    }
    if req
        .headers()
        .get("content-length")?
        .and_then(|value| value.parse::<usize>().ok())
        .is_some_and(|length| length > MAX_HTTP_BODY_BYTES)
    {
        return Response::error("payload too large", 413);
    }

    let namespace = env.durable_object("WALLET_MAILBOX")?;
    let stub = namespace.id_from_name(MAILBOX_NAME)?.get_stub()?;
    let mut response = stub.fetch_with_request(req).await?;
    response.headers_mut().set("cache-control", "no-store")?;
    for (name, value) in security_header_pairs() {
        response.headers_mut().set(name, value)?;
    }
    Ok(response)
}

fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    left.iter()
        .zip(right)
        .fold(0_u8, |difference, (a, b)| difference | (a ^ b))
        == 0
}

fn security_header_pairs() -> [(&'static str, &'static str); 7] {
    [
        (
            "content-security-policy",
            "default-src 'none'; frame-ancestors 'none'",
        ),
        ("referrer-policy", "no-referrer"),
        ("x-content-type-options", "nosniff"),
        ("x-frame-options", "DENY"),
        (
            "permissions-policy",
            "camera=(), microphone=(), geolocation=()",
        ),
        ("cross-origin-opener-policy", "same-origin"),
        ("cross-origin-resource-policy", "same-origin"),
    ]
}

fn security_headers() -> Headers {
    let headers = Headers::new();
    for (name, value) in security_header_pairs() {
        let _ = headers.set(name, value);
    }
    headers
}

/// Durable, ciphertext-only mailbox. Durable Objects serialize requests, so a
/// claim write and acknowledgement compare/delete cannot race.
#[durable_object]
pub struct WalletMailbox {
    state: State,
}

#[derive(Serialize, Deserialize)]
struct StoredClaim {
    token: String,
    expires_at: u64,
}

#[derive(Serialize, Deserialize)]
struct RateWindow {
    minute: u64,
    count: u32,
}

impl DurableObject for WalletMailbox {
    fn new(state: State, _env: Env) -> Self {
        Self { state }
    }

    async fn fetch(&self, mut req: Request) -> Result<Response> {
        match (req.method(), req.path().as_str()) {
            (Method::Post, "/mailbox/submit") => {
                let bytes = req.bytes().await?;
                if bytes.len() > MAX_HTTP_BODY_BYTES {
                    return Response::error("payload too large", 413);
                }
                let envelope: cellmembrane_types::wallet_envelope::NuclearEnvelope =
                    serde_json::from_slice(&bytes)
                        .map_err(|_| Error::RustError("malformed envelope".into()))?;
                let now = Date::now().as_millis() / 1000;
                let minute = now / 60;
                let mut rate = self
                    .state
                    .storage()
                    .get::<RateWindow>("submit-rate")
                    .await
                    .unwrap_or(RateWindow { minute, count: 0 });
                if rate.minute != minute {
                    rate = RateWindow { minute, count: 0 };
                }
                if rate.count >= 10 {
                    return Response::error("rate limited", 429);
                }
                rate.count += 1;
                self.state.storage().put("submit-rate", rate).await?;
                envelope
                    .validate(now)
                    .map_err(|_| Error::RustError("invalid envelope".into()))?;
                let id = hex_id(&envelope.metadata.envelope_id);
                let key = format!("envelope:{id}");
                if self.state.storage().get::<String>(&key).await.is_ok() {
                    return Response::error("duplicate", 409);
                }
                let mut queue = self
                    .state
                    .storage()
                    .get::<Vec<String>>("queue")
                    .await
                    .unwrap_or_default();
                if queue.len() >= 32 {
                    return Response::error("queue full", 429);
                }
                // Only ciphertext envelope JSON is persisted. Authorization
                // artifacts and request headers are deliberately discarded.
                self.state
                    .storage()
                    .put(&key, serde_json::to_string(&envelope)?)
                    .await?;
                self.state
                    .storage()
                    .put(&format!("expiry:{id}"), envelope.metadata.expires_at)
                    .await?;
                queue.push(id);
                self.state.storage().put("queue", queue).await?;
                self.state
                    .storage()
                    .set_alarm(
                        i64::try_from(envelope.metadata.expires_at.saturating_sub(now) * 1000)
                            .unwrap_or(i64::MAX),
                    )
                    .await?;
                Response::empty().map(|response| response.with_status(202))
            }
            (Method::Get, "/mailbox/claim") => {
                let now = Date::now().as_millis() / 1000;
                let queue = self
                    .state
                    .storage()
                    .get::<Vec<String>>("queue")
                    .await
                    .unwrap_or_default();
                let mut live = Vec::with_capacity(queue.len());
                let mut selected = None;
                for id in queue {
                    let expiry = self
                        .state
                        .storage()
                        .get::<u64>(&format!("expiry:{id}"))
                        .await
                        .unwrap_or(0);
                    if expiry <= now {
                        self.delete_entry(&id).await?;
                        continue;
                    }
                    let claim_key = format!("claim:{id}");
                    let active = self
                        .state
                        .storage()
                        .get::<StoredClaim>(&claim_key)
                        .await
                        .is_ok_and(|claim| claim.expires_at > now);
                    if selected.is_none() && !active {
                        let mut random = [0_u8; 24];
                        OsRng.fill_bytes(&mut random);
                        let token = URL_SAFE_NO_PAD.encode(random);
                        self.state
                            .storage()
                            .put(
                                &claim_key,
                                StoredClaim {
                                    token: token.clone(),
                                    expires_at: now + 30,
                                },
                            )
                            .await?;
                        selected = Some((id.clone(), token));
                    }
                    live.push(id);
                }
                self.state.storage().put("queue", live).await?;
                let Some((id, token)) = selected else {
                    return Response::error("queue empty", 404);
                };
                let envelope = self
                    .state
                    .storage()
                    .get::<String>(&format!("envelope:{id}"))
                    .await?;
                let mut response = Response::ok(envelope)?;
                response.headers_mut().set("x-envelope-id", &id)?;
                response.headers_mut().set("x-ack-token", &token)?;
                Ok(response)
            }
            (Method::Delete, path) if path.starts_with("/mailbox/ack/") => {
                let id = &path["/mailbox/ack/".len()..];
                let token = req
                    .headers()
                    .get("x-ack-token")?
                    .ok_or_else(|| Error::RustError("missing acknowledgement".into()))?;
                let claim_key = format!("claim:{id}");
                let stored = self.state.storage().get::<StoredClaim>(&claim_key).await?;
                let now = Date::now().as_millis() / 1000;
                if stored.expires_at <= now
                    || !constant_time_eq(stored.token.as_bytes(), token.as_bytes())
                {
                    return Response::error("claim conflict", 409);
                }
                self.delete_entry(id).await?;
                let mut queue = self
                    .state
                    .storage()
                    .get::<Vec<String>>("queue")
                    .await
                    .unwrap_or_default();
                queue.retain(|queued| queued != id);
                self.state.storage().put("queue", queue).await?;
                Response::empty().map(|response| response.with_status(204))
            }
            _ => Response::error("not found", 404),
        }
    }

    async fn alarm(&self) -> Result<Response> {
        self.purge_expired().await?;
        Response::empty().map(|response| response.with_status(204))
    }
}

impl WalletMailbox {
    async fn delete_entry(&self, id: &str) -> Result<()> {
        self.state
            .storage()
            .delete(&format!("envelope:{id}"))
            .await?;
        self.state.storage().delete(&format!("expiry:{id}")).await?;
        self.state.storage().delete(&format!("claim:{id}")).await?;
        Ok(())
    }

    async fn purge_expired(&self) -> Result<()> {
        let now = Date::now().as_millis() / 1000;
        let queue = self
            .state
            .storage()
            .get::<Vec<String>>("queue")
            .await
            .unwrap_or_default();
        let mut live = Vec::with_capacity(queue.len());
        let mut next_expiry = None;
        for id in queue {
            let expiry = self
                .state
                .storage()
                .get::<u64>(&format!("expiry:{id}"))
                .await
                .unwrap_or(0);
            if expiry <= now {
                self.delete_entry(&id).await?;
            } else {
                next_expiry = Some(next_expiry.map_or(expiry, |next: u64| next.min(expiry)));
                live.push(id);
            }
        }
        self.state.storage().put("queue", live).await?;
        if let Some(expiry) = next_expiry {
            self.state
                .storage()
                .set_alarm(i64::try_from(expiry.saturating_sub(now) * 1000).unwrap_or(i64::MAX))
                .await?;
        }
        Ok(())
    }
}

fn hex_id(id: &[u8; 16]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut output = String::with_capacity(32);
    for byte in id {
        output.push(char::from(HEX[usize::from(byte >> 4)]));
        output.push(char::from(HEX[usize::from(byte & 0x0f)]));
    }
    output
}
