# Kevin encrypted-wallet edge

Rust security core plus opt-in Cloudflare Worker/Durable Object and browser WASM
adapters. The mailbox accepts only `NuclearEnvelope` ciphertext. It does not
receive wallet plaintext.

## Trust and authorization

- Routine submit requires a cryptographically verified, fresh Okta MFA ID token
  and one registered owner WebAuthn assertion.
- Enrollment, owner replacement, and recipient-key rotation require assertions
  from both distinct registered owner credentials.
- WebAuthn checks exact origin/RP ID, challenge, UP+UV flags, ES256 signature,
  and monotonic counters. Challenges and OIDC state are one-time values.
- Okta uses authorization code + S256 PKCE. The edge must exchange the code
  directly with the exact configured issuer, then verify the ID-token RS256
  signature from a pinned/fresh JWK set and exact issuer, sole audience, nonce,
  token age, and MFA context. A decoded token is never authorization.
- Steam OpenID is optional continuity/risk input only. Post the complete signed
  response to Steam with `openid.mode=check_authentication`, then require exact
  claimed ID, identity, `return_to`, and realm. It grants no authority.
- `SUBMISSIONS_ENABLED=false` is the staging default. It blocks submission and
  does not erase queued ciphertext.

The Worker adapter additionally requires a private edge secret and an
authorization grant. Those are defense-in-depth routing controls, not user
authentication. Do not enable submissions until the deployment integration
mints grants only after the core Okta + passkey checks and atomically persists
challenge consumption and passkey counters in the Durable Object.

## Required Cloudflare secrets

Set values with `wrangler secret put NAME`; never place values in this file,
`wrangler.toml`, source, logs, or CI output.

- `MAILBOX_EDGE_SECRET`
- `AUTHORIZED_SUBMISSION_GRANT`
- `OKTA_ISSUER`
- `OKTA_CLIENT_ID`
- `OKTA_CLIENT_SECRET`
- `OKTA_REDIRECT_URI`
- `OKTA_REQUIRED_ACR`
- `OKTA_JWKS_JSON`
- `OWNER_PASSKEYS_JSON` (exactly two credential IDs, ES256 public keys, counters)
- `BEARDOG_ED25519_PUBLIC_KEY`
- `STEAM_CLAIMED_ID`, `STEAM_RETURN_TO`, and `STEAM_REALM` if continuity checks
  are enabled
- `RATE_LIMIT_HMAC_KEY`

No Steam API key is required for OpenID `check_authentication`.

## Build and deploy

```text
cargo fmt --all -- --check
cargo test -p kevin-wallet-worker
cargo clippy -p kevin-wallet-worker --all-targets -- -D warnings
rustup target add wasm32-unknown-unknown
cargo check -p kevin-wallet-worker --target wasm32-unknown-unknown --features browser
cargo check -p kevin-wallet-worker --target wasm32-unknown-unknown --features cloudflare
cd crates/kevin-wallet-worker
npx wrangler secret put MAILBOX_EDGE_SECRET
# repeat for each required secret
npx wrangler deploy --env staging
```

There is deliberately no production route. Before adding one, complete the
deployment-specific Okta token-exchange endpoint, persist ceremony state and
counter updates transactionally, implement recipient claim/ack authentication,
exercise alarm-driven expiry in Miniflare/staging, and rotate all staging
secrets. Until then submission remains disabled; this is a deployment blocker,
not a security feature.

## Browser constraints

The `browser` feature exports WebAuthn invocation, attestation fetch/verification,
and local X25519/HKDF-SHA256/ChaCha20-Poly1305 encryption. Provider and opaque
capability handle are explicit authenticated inputs. Plaintext buffers and
derived keys are zeroized. The static application must contain no clipboard
path, analytics, third-party script, or plaintext fallback.
