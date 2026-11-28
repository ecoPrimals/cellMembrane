// SPDX-License-Identifier: AGPL-3.0-or-later

//! Cloudflare adapter. The edge has no live route in `wrangler.toml`.
//! Authorization endpoints remain fail-closed until deployment secrets exist.

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use rand_core::{OsRng, RngCore};
use serde::{Deserialize, Serialize};
use worker::*;

use cellmembrane_types::wallet_envelope::RecipientKeyAttestation;

use crate::{
    AuthorizationState, CeremonyPurpose, ContinuityRisk, MAX_HTTP_BODY_BYTES, OidcConfig,
    OwnerPasskey, PasskeyAssertion, RsaJwk, SteamBinding, SteamResponse, StoredChallenge,
    StoredOidcFlow, SubmissionGrant, ValidatedOidcSession, require_distinct_owner_passkeys,
    validate_oidc_jwt, validate_passkey, validate_steam_response,
};

const MAILBOX_NAME: &str = "kevin-wallet";

#[event(fetch)]
pub async fn main(req: Request, env: Env, _ctx: Context) -> Result<Response> {
    console_error_panic_hook::set_once();
    let path = req.path();
    if path == "/healthz" && req.method() == Method::Get {
        return Response::ok("ok").map(|response| response.with_headers(security_headers()));
    }
    let public_recipient = path == "/mailbox/recipient-key" && req.method() == Method::Get;

    let delivery_route = path == "/mailbox/claim"
        || (req.method() == Method::Delete && path.starts_with("/mailbox/ack/"));
    if delivery_route {
        let expected = env.secret("BEARDOG_AUTHORITY_TOKEN")?.to_string();
        let supplied = req
            .headers()
            .get("authorization")?
            .and_then(|value| value.strip_prefix("Bearer ").map(str::to_owned))
            .unwrap_or_default();
        if !constant_time_eq(expected.as_bytes(), supplied.as_bytes()) {
            return Response::error("not found", 404);
        }
    } else if !public_recipient {
        let expected = env.secret("MAILBOX_EDGE_SECRET")?.to_string();
        let supplied = req
            .headers()
            .get("x-mailbox-edge-secret")?
            .unwrap_or_default();
        if !constant_time_eq(expected.as_bytes(), supplied.as_bytes()) {
            return Response::error("not found", 404);
        }
    }
    if req.method() == Method::Post && path == "/mailbox/submit" {
        if env
            .var("SUBMISSIONS_ENABLED")
            .map_or(true, |value| value.to_string() != "true")
        {
            return Response::error("submissions disabled", 503);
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
    env: Env,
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

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StartRequest {
    session: String,
    #[serde(default)]
    pkce_challenge: String,
}

#[derive(Serialize)]
struct PasskeyStartResponse {
    challenge_id: String,
    challenge: String,
}

#[derive(Serialize)]
struct DualPasskeyStartResponse {
    ceremonies: [PasskeyStartResponse; 2],
}

#[derive(Serialize)]
struct OidcStartResponse {
    authorization_url: String,
    state: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct OidcCallbackRequest {
    session: String,
    state: String,
    code: String,
    pkce_verifier: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SubmitAuthorizationRequest {
    session: String,
    challenge_id: String,
    assertion: PasskeyAssertion,
    envelope_digest: String,
}

#[derive(Serialize)]
struct GrantResponse {
    grant: String,
    expires_at: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DualAssertionRequest {
    session: String,
    challenge_ids: [String; 2],
    assertions: [PasskeyAssertion; 2],
    #[serde(default)]
    new_credentials: Option<[OwnerPasskey; 2]>,
    #[serde(default)]
    recipient_attestation: Option<RecipientKeyAttestation>,
}

#[derive(Deserialize)]
struct TokenResponse {
    id_token: String,
}

#[derive(Deserialize)]
struct SteamCallbackRequest {
    session: String,
    #[serde(flatten)]
    fields: std::collections::BTreeMap<String, String>,
}

fn random_token(bytes: usize) -> String {
    let mut random = vec![0_u8; bytes];
    OsRng.fill_bytes(&mut random);
    URL_SAFE_NO_PAD.encode(random)
}

fn issue_challenge(
    state: &mut AuthorizationState,
    session: &str,
    purpose: CeremonyPurpose,
    now: u64,
) -> PasskeyStartResponse {
    let id = random_token(24);
    let challenge = random_token(32);
    state.challenges.insert(
        id.clone(),
        StoredChallenge {
            challenge: URL_SAFE_NO_PAD.decode(&challenge).unwrap_or_default(),
            session: session.to_owned(),
            purpose,
            expires_at: now + 300,
        },
    );
    PasskeyStartResponse {
        challenge_id: id,
        challenge,
    }
}

fn validate_owner_set(owners: &[OwnerPasskey; 2]) -> Result<()> {
    if owners[0].credential_id.is_empty()
        || owners[1].credential_id.is_empty()
        || owners[0].credential_id == owners[1].credential_id
        || p256::ecdsa::VerifyingKey::from_sec1_bytes(&owners[0].public_key_sec1).is_err()
        || p256::ecdsa::VerifyingKey::from_sec1_bytes(&owners[1].public_key_sec1).is_err()
    {
        return Err(Error::RustError("invalid owner configuration".into()));
    }
    Ok(())
}

fn beardog_public_key(env: &Env) -> Result<[u8; 32]> {
    URL_SAFE_NO_PAD
        .decode(env.secret("BEARDOG_ED25519_PUBLIC_KEY")?.to_string())
        .ok()
        .and_then(|bytes| <[u8; 32]>::try_from(bytes).ok())
        .ok_or_else(|| Error::RustError("invalid BearDog configuration".into()))
}

impl DurableObject for WalletMailbox {
    fn new(state: State, env: Env) -> Self {
        Self { state, env }
    }

    async fn fetch(&self, mut req: Request) -> Result<Response> {
        match (req.method(), req.path().as_str()) {
            (Method::Post, "/auth/passkey/start") => {
                self.start_passkey(&mut req, CeremonyPurpose::Submit, false)
                    .await
            }
            (Method::Post, "/auth/passkey/replacement/start") => {
                self.start_passkey(&mut req, CeremonyPurpose::OwnerReplacement, true)
                    .await
            }
            (Method::Post, "/auth/recipient-rotation/start") => {
                self.start_passkey(&mut req, CeremonyPurpose::RecipientRotation, true)
                    .await
            }
            (Method::Post, "/auth/oidc/start") => self.start_oidc(&mut req).await,
            (Method::Post, "/auth/oidc/callback") => self.complete_oidc(&mut req).await,
            (Method::Post, "/auth/steam/callback") => self.complete_steam(&mut req).await,
            (Method::Post, "/auth/submit/authorize") => self.authorize_submit(&mut req).await,
            (Method::Post, "/auth/passkey/replacement/complete") => {
                self.complete_dual(&mut req, CeremonyPurpose::OwnerReplacement)
                    .await
            }
            (Method::Post, "/auth/recipient-rotation/complete") => {
                self.complete_dual(&mut req, CeremonyPurpose::RecipientRotation)
                    .await
            }
            (Method::Get, "/mailbox/recipient-key") => {
                let state = self.load_authorization().await?;
                let active = state
                    .active_recipient()
                    .cloned()
                    .ok_or_else(|| Error::RustError("recipient unavailable".into()))?;
                crate::verify_recipient_attestation(
                    &active,
                    Date::now().as_millis() / 1000,
                    &beardog_public_key(&self.env)?,
                )
                .map_err(|_| Error::RustError("recipient unavailable".into()))?;
                Response::from_json(&active)
            }
            (Method::Post, "/mailbox/submit") => {
                let bytes = req.bytes().await?;
                if bytes.len() > MAX_HTTP_BODY_BYTES {
                    return Response::error("payload too large", 413);
                }
                let grant_token = req
                    .headers()
                    .get("x-wallet-authorization-grant")?
                    .unwrap_or_default();
                let session = req.headers().get("x-wallet-session")?.unwrap_or_default();
                let now = Date::now().as_millis() / 1000;
                let mut authorization = self.load_authorization().await?;
                if authorization
                    .consume_grant(&grant_token, &session, &bytes, now)
                    .is_err()
                {
                    return Response::error("unauthorized", 401);
                }
                self.save_authorization(&authorization).await?;
                let envelope: cellmembrane_types::wallet_envelope::NuclearEnvelope =
                    serde_json::from_slice(&bytes)
                        .map_err(|_| Error::RustError("malformed envelope".into()))?;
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
                        i64::try_from(envelope.metadata.expires_at.saturating_mul(1000))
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
    async fn load_authorization(&self) -> Result<AuthorizationState> {
        let mut state = self
            .state
            .storage()
            .get::<AuthorizationState>("authorization-state")
            .await
            .unwrap_or_default();
        if state.owners.is_none() {
            let owners: [OwnerPasskey; 2] =
                serde_json::from_str(&self.env.secret("OWNER_PASSKEYS_JSON")?.to_string())
                    .map_err(|_| Error::RustError("invalid owner configuration".into()))?;
            validate_owner_set(&owners)?;
            state.owners = Some(owners);
        }
        if state.active_recipient.is_none() {
            let initial: RecipientKeyAttestation = serde_json::from_str(
                &self
                    .env
                    .secret("RECIPIENT_KEY_ATTESTATION_JSON")?
                    .to_string(),
            )
            .map_err(|_| Error::RustError("invalid recipient configuration".into()))?;
            state
                .rotate_recipient(
                    initial,
                    Date::now().as_millis() / 1000,
                    &beardog_public_key(&self.env)?,
                )
                .map_err(|_| Error::RustError("invalid recipient configuration".into()))?;
            self.save_authorization(&state).await?;
        }
        Ok(state)
    }

    async fn save_authorization(&self, state: &AuthorizationState) -> Result<()> {
        self.state.storage().put("authorization-state", state).await
    }

    async fn start_passkey(
        &self,
        req: &mut Request,
        purpose: CeremonyPurpose,
        dual: bool,
    ) -> Result<Response> {
        let input: StartRequest = req
            .json()
            .await
            .map_err(|_| Error::RustError("invalid request".into()))?;
        if input.session.len() < 32 || input.session.len() > 256 {
            return Response::error("invalid request", 400);
        }
        let now = Date::now().as_millis() / 1000;
        let mut state = self.load_authorization().await?;
        state.expire(now);
        let first = issue_challenge(&mut state, &input.session, purpose, now);
        if dual {
            let second = issue_challenge(&mut state, &input.session, purpose, now);
            self.save_authorization(&state).await?;
            Response::from_json(&DualPasskeyStartResponse {
                ceremonies: [first, second],
            })
        } else {
            self.save_authorization(&state).await?;
            Response::from_json(&first)
        }
    }

    async fn start_oidc(&self, req: &mut Request) -> Result<Response> {
        let input: StartRequest = req
            .json()
            .await
            .map_err(|_| Error::RustError("invalid request".into()))?;
        if input.session.len() < 32
            || input.session.len() > 256
            || input.pkce_challenge.len() != 43
            || !input
                .pkce_challenge
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        {
            return Response::error("invalid request", 400);
        }
        let issuer = self.env.secret("OKTA_ISSUER")?.to_string();
        let client_id = self.env.secret("OKTA_CLIENT_ID")?.to_string();
        let redirect_uri = self.env.secret("OKTA_REDIRECT_URI")?.to_string();
        let state_id = random_token(32);
        let nonce = random_token(32);
        let now = Date::now().as_millis() / 1000;
        let mut authorization = self.load_authorization().await?;
        authorization.expire(now);
        authorization.oidc_flows.insert(
            state_id.clone(),
            StoredOidcFlow {
                nonce: nonce.clone(),
                pkce_challenge: input.pkce_challenge.clone(),
                redirect_uri: redirect_uri.clone(),
                session: input.session,
                expires_at: now + 300,
            },
        );
        self.save_authorization(&authorization).await?;
        let mut url = url::Url::parse(&format!("{}/v1/authorize", issuer.trim_end_matches('/')))
            .map_err(|_| Error::RustError("invalid provider configuration".into()))?;
        url.query_pairs_mut()
            .append_pair("client_id", &client_id)
            .append_pair("response_type", "code")
            .append_pair("response_mode", "query")
            .append_pair("scope", "openid")
            .append_pair("redirect_uri", &redirect_uri)
            .append_pair("state", &state_id)
            .append_pair("nonce", &nonce)
            .append_pair("code_challenge", &input.pkce_challenge)
            .append_pair("code_challenge_method", "S256");
        Response::from_json(&OidcStartResponse {
            authorization_url: url.to_string(),
            state: state_id,
        })
    }

    async fn complete_oidc(&self, req: &mut Request) -> Result<Response> {
        let input: OidcCallbackRequest = req
            .json()
            .await
            .map_err(|_| Error::RustError("invalid request".into()))?;
        let now = Date::now().as_millis() / 1000;
        let redirect_uri = self.env.secret("OKTA_REDIRECT_URI")?.to_string();
        let mut authorization = self.load_authorization().await?;
        let flow = authorization
            .consume_oidc(
                &input.state,
                &input.session,
                &redirect_uri,
                &input.pkce_verifier,
                now,
            )
            .map_err(|_| Error::RustError("authorization denied".into()))?;
        // Persist state consumption before any network operation. A failed
        // exchange burns the state rather than making it replayable.
        self.save_authorization(&authorization).await?;

        let issuer = self.env.secret("OKTA_ISSUER")?.to_string();
        let client_id = self.env.secret("OKTA_CLIENT_ID")?.to_string();
        let client_secret = self.env.secret("OKTA_CLIENT_SECRET")?.to_string();
        let token_url = format!("{}/v1/token", issuer.trim_end_matches('/'));
        let body = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("grant_type", "authorization_code")
            .append_pair("code", &input.code)
            .append_pair("redirect_uri", &redirect_uri)
            .append_pair("client_id", &client_id)
            .append_pair("client_secret", &client_secret)
            .append_pair("code_verifier", &input.pkce_verifier)
            .finish();
        let headers = Headers::new();
        headers.set("content-type", "application/x-www-form-urlencoded")?;
        headers.set("accept", "application/json")?;
        let mut init = RequestInit::new();
        init.with_method(Method::Post)
            .with_headers(headers)
            .with_body(Some(body.into()));
        let request = Request::new_with_init(&token_url, &init)?;
        let mut response = Fetch::Request(request).send().await?;
        if response.status_code() != 200 {
            return Response::error("authorization denied", 401);
        }
        let token: TokenResponse = response
            .json()
            .await
            .map_err(|_| Error::RustError("invalid provider response".into()))?;
        let jwks: Vec<RsaJwk> =
            serde_json::from_str(&self.env.secret("OKTA_JWKS_JSON")?.to_string())
                .map_err(|_| Error::RustError("invalid provider configuration".into()))?;
        let config = OidcConfig {
            issuer,
            audience: client_id,
            redirect_uri,
            max_token_age_secs: 300,
            required_acr: self.env.secret("OKTA_REQUIRED_ACR")?.to_string(),
        };
        let validated = validate_oidc_jwt(&token.id_token, &jwks, &config, &flow.nonce, now)
            .map_err(|_| Error::RustError("authorization denied".into()))?;
        let mut authorization = self.load_authorization().await?;
        authorization.oidc_sessions.insert(
            input.session,
            ValidatedOidcSession {
                authenticated_at: validated.authenticated_at,
                expires_at: now + 300,
            },
        );
        self.save_authorization(&authorization).await?;
        Response::empty().map(|response| response.with_status(204))
    }

    async fn complete_steam(&self, req: &mut Request) -> Result<Response> {
        let input: SteamCallbackRequest = req
            .json()
            .await
            .map_err(|_| Error::RustError("invalid request".into()))?;
        if input.session.len() < 32 || input.session.len() > 256 {
            return Response::error("invalid request", 400);
        }
        let mut fields = input.fields;
        fields.insert("openid.mode".into(), "check_authentication".into());
        let mut form = url::form_urlencoded::Serializer::new(String::new());
        for (name, value) in &fields {
            form.append_pair(name, value);
        }
        let headers = Headers::new();
        headers.set("content-type", "application/x-www-form-urlencoded")?;
        let mut init = RequestInit::new();
        init.with_method(Method::Post)
            .with_headers(headers)
            .with_body(Some(form.finish().into()));
        let request = Request::new_with_init("https://steamcommunity.com/openid/login", &init)?;
        let mut provider = Fetch::Request(request).send().await?;
        let verified = provider.status_code() == 200
            && provider
                .text()
                .await
                .unwrap_or_default()
                .lines()
                .any(|line| line.trim() == "is_valid:true");
        let binding = SteamBinding {
            claimed_id: self.env.secret("STEAM_CLAIMED_ID")?.to_string(),
            return_to: self.env.secret("STEAM_RETURN_TO")?.to_string(),
            realm: self.env.secret("STEAM_REALM")?.to_string(),
        };
        let response = SteamResponse {
            claimed_id: fields.get("openid.claimed_id").cloned().unwrap_or_default(),
            identity: fields.get("openid.identity").cloned().unwrap_or_default(),
            return_to: fields.get("openid.return_to").cloned().unwrap_or_default(),
            realm: fields.get("openid.realm").cloned().unwrap_or_default(),
            steam_verified: verified,
        };
        validate_steam_response(&response, &binding)
            .map_err(|_| Error::RustError("continuity check failed".into()))?;
        let now = Date::now().as_millis() / 1000;
        let mut state = self.load_authorization().await?;
        state.continuity.insert(
            input.session,
            ContinuityRisk {
                continuous: true,
                expires_at: now + 300,
            },
        );
        self.save_authorization(&state).await?;
        Response::empty().map(|response| response.with_status(204))
    }

    async fn authorize_submit(&self, req: &mut Request) -> Result<Response> {
        let input: SubmitAuthorizationRequest = req
            .json()
            .await
            .map_err(|_| Error::RustError("invalid request".into()))?;
        let digest = URL_SAFE_NO_PAD
            .decode(&input.envelope_digest)
            .ok()
            .and_then(|bytes| <[u8; 32]>::try_from(bytes).ok())
            .ok_or_else(|| Error::RustError("invalid request".into()))?;
        let now = Date::now().as_millis() / 1000;
        let mut state = self.load_authorization().await?;
        let oidc = state
            .oidc_sessions
            .remove(&input.session)
            .filter(|value| {
                value.expires_at > now && now.saturating_sub(value.authenticated_at) <= 300
            })
            .ok_or_else(|| Error::RustError("authorization denied".into()))?;
        let challenge = state
            .consume_challenge(
                &input.challenge_id,
                &input.session,
                CeremonyPurpose::Submit,
                now,
            )
            .map_err(|_| Error::RustError("authorization denied".into()))?;
        let owners = state
            .owners
            .as_mut()
            .ok_or_else(|| Error::RustError("authorization denied".into()))?;
        let owner = owners
            .iter_mut()
            .find(|owner| owner.credential_id == input.assertion.credential_id)
            .ok_or_else(|| Error::RustError("authorization denied".into()))?;
        let validation = validate_passkey(
            &input.assertion,
            owner,
            &challenge.challenge,
            &self.env.secret("WEBAUTHN_ORIGIN")?.to_string(),
            &self.env.secret("WEBAUTHN_RP_ID")?.to_string(),
        )
        .map_err(|_| Error::RustError("authorization denied".into()))?;
        owner.sign_count = validation.new_sign_count;
        let grant = random_token(32);
        let expires_at = now + 60;
        state.grants.insert(
            grant.clone(),
            SubmissionGrant {
                credential_id: validation.credential_id,
                session: input.session,
                envelope_digest: digest,
                expires_at,
            },
        );
        self.save_authorization(&state).await?;
        let _ = oidc;
        Response::from_json(&GrantResponse { grant, expires_at })
    }

    async fn complete_dual(&self, req: &mut Request, purpose: CeremonyPurpose) -> Result<Response> {
        let input: DualAssertionRequest = req
            .json()
            .await
            .map_err(|_| Error::RustError("invalid request".into()))?;
        let now = Date::now().as_millis() / 1000;
        let mut state = self.load_authorization().await?;
        let current = state
            .owners
            .clone()
            .ok_or_else(|| Error::RustError("authorization denied".into()))?;
        let mut validations = Vec::with_capacity(2);
        for index in 0..2 {
            let challenge = state
                .consume_challenge(&input.challenge_ids[index], &input.session, purpose, now)
                .map_err(|_| Error::RustError("authorization denied".into()))?;
            let owner = current
                .iter()
                .find(|owner| owner.credential_id == input.assertions[index].credential_id)
                .ok_or_else(|| Error::RustError("authorization denied".into()))?;
            validations.push(
                validate_passkey(
                    &input.assertions[index],
                    owner,
                    &challenge.challenge,
                    &self.env.secret("WEBAUTHN_ORIGIN")?.to_string(),
                    &self.env.secret("WEBAUTHN_RP_ID")?.to_string(),
                )
                .map_err(|_| Error::RustError("authorization denied".into()))?,
            );
        }
        require_distinct_owner_passkeys(&validations, &current)
            .map_err(|_| Error::RustError("authorization denied".into()))?;
        if purpose == CeremonyPurpose::OwnerReplacement {
            if input.recipient_attestation.is_some() {
                return Response::error("invalid request", 400);
            }
            let replacement = input
                .new_credentials
                .ok_or_else(|| Error::RustError("invalid request".into()))?;
            validate_owner_set(&replacement)?;
            state.owners = Some(replacement);
        } else if input.new_credentials.is_some() {
            return Response::error("invalid request", 400);
        } else {
            let owners = state
                .owners
                .as_mut()
                .ok_or_else(|| Error::RustError("authorization denied".into()))?;
            for validation in validations {
                if let Some(owner) = owners
                    .iter_mut()
                    .find(|owner| owner.credential_id == validation.credential_id)
                {
                    owner.sign_count = validation.new_sign_count;
                }
            }
            let candidate = input
                .recipient_attestation
                .ok_or_else(|| Error::RustError("invalid request".into()))?;
            state
                .rotate_recipient(candidate, now, &beardog_public_key(&self.env)?)
                .map_err(|_| Error::RustError("authorization denied".into()))?;
        }
        self.save_authorization(&state).await?;
        Response::empty().map(|response| response.with_status(204))
    }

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
                .set_alarm(i64::try_from(expiry.saturating_mul(1000)).unwrap_or(i64::MAX))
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
