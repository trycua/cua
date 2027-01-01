// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Account-token validation: OIDC access tokens (JWT) from the user's
//! cua.ai login, checked against the issuer's JWKS, the configured
//! audience(s) and expiry.

use std::sync::RwLock;
use std::time::{Duration, Instant};

use jsonwebtoken::jwk::{AlgorithmParameters, JwkSet};
use jsonwebtoken::{Algorithm, DecodingKey, Validation};

use crate::auth_log::Reason;
use crate::connector::{ConnectorClient, CLIENT_CLAIM, CONNECTOR_PARTY};

/// Default audience relay account tokens must carry.
pub const DEFAULT_AUDIENCE: &str = "cua-relay";

/// `amr` (Authentication Methods References, RFC 8176) values that count as
/// a second factor when no realm-specific list is configured.
pub const DEFAULT_MFA_AMR_VALUES: &[&str] = &["otp", "totp", "hwk", "webauthn", "u2f", "mfa", "sc"];

/// Issuer settings.
#[derive(Debug, Clone)]
pub struct OidcConfig {
    /// Expected `iss` (also the discovery base).
    pub issuer: String,
    /// JWKS URL; discovered from `<issuer>/.well-known/openid-configuration`
    /// when unset.
    pub jwks_url: Option<String>,
    /// Accepted audiences (any of them).
    pub audiences: Vec<String>,
    /// Claim naming the account (default `sub`).
    pub account_claim: String,
    /// `acr` values that count as multi-factor authentication, per the
    /// issuer's own ACR-to-LoA mapping (Keycloak: Realm settings > Login >
    /// "ACR to Level of Authentication (LoA) Mapping", with a step-up
    /// authentication flow requiring OTP/WebAuthn at that level). Empty
    /// (the default) disables the `acr` check: configure this to whatever
    /// your realm's mapping actually emits, or rely on `amr` instead.
    pub mfa_acr_values: Vec<String>,
    /// `amr` values that count as multi-factor (RFC 8176), checked in
    /// addition to `mfa_acr_values`. Defaults to [`DEFAULT_MFA_AMR_VALUES`].
    pub mfa_amr_values: Vec<String>,
    /// OAuth clients (`azp`) whose tokens are accepted. Empty (the default)
    /// accepts any client of the issuer, as before; set it to pin the relay
    /// to the clients it is meant for (the CLI, the apps and the phone app).
    pub authorized_parties: Vec<String>,
    /// Refuse a token whose `nbf` (not before) is still in the future. Off
    /// by default (as before); the relay turns it on with phone support.
    pub validate_nbf: bool,
}

impl OidcConfig {
    /// Settings for `issuer` with the default audience and account claim.
    pub fn new(issuer: impl Into<String>) -> Self {
        Self {
            issuer: issuer.into(),
            jwks_url: None,
            audiences: vec![DEFAULT_AUDIENCE.into()],
            account_claim: "sub".into(),
            mfa_acr_values: Vec::new(),
            mfa_amr_values: DEFAULT_MFA_AMR_VALUES
                .iter()
                .map(|s| s.to_string())
                .collect(),
            authorized_parties: Vec::new(),
            validate_nbf: false,
        }
    }
}

/// An authenticated account user.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Identity {
    /// User id (`sub`).
    pub user: String,
    /// Account id (the configured account claim; `sub` by default).
    pub account: String,
    /// Email, only when the issuer marked it verified (`email_verified`):
    /// allowlists match on it, so an unverified address is never used.
    pub email: Option<String>,
    /// Display name (`name` or `preferred_username`), if present.
    pub name: Option<String>,
    /// When the user last signed in interactively (`auth_time`), if the
    /// issuer says. Refreshing a session keeps it, so it tells a fresh
    /// sign-in from a long-lived session (device bootstrap).
    pub auth_time: Option<u64>,
    /// When the token was issued (`iat`), if the issuer says: tells a token
    /// from before an account's erasure ([`crate::grants`]) from a later one.
    pub issued_at: Option<u64>,
    /// Whether this token's authentication context proves a second factor
    /// (`acr` in [`OidcConfig::mfa_acr_values`], or `amr` intersecting
    /// [`OidcConfig::mfa_amr_values`]). Used to enroll a brand-new device on
    /// an account that already has a strong enrolled device (S4) without
    /// needing an approval.
    pub mfa: bool,
    /// Keycloak Organizations the user is in (the `organization` claim),
    /// with the role their org group gives. Empty when the token has none.
    pub orgs: Vec<OrgClaim>,
    /// The OAuth client the token was issued to (`azp`), when the issuer says. Never a client-supplied value: it is read from
    /// the signed token.
    pub azp: Option<String>,
}

/// One entry of the `organization` claim.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrgClaim {
    /// The organization's alias (the claim's key).
    pub alias: String,
    /// The organization's id, when the mapper includes it.
    pub id: Option<String>,
    /// `owner`, `admin` or `member` (from the `/owner` and `/admin` org
    /// groups; no group is a member).
    pub role: &'static str,
}

impl OrgClaim {
    /// The id the Spaces API knows the organization by: its id, else its
    /// alias.
    pub fn key(&self) -> &str {
        self.id.as_deref().unwrap_or(&self.alias)
    }
}

/// Reads the `organization` claim: an object of alias -> `{id, groups}`
/// (the Organization Group Membership mapper) or a plain list of aliases.
pub fn org_claims(claims: &serde_json::Value) -> Vec<OrgClaim> {
    let role = |groups: Option<&serde_json::Value>| {
        let groups: Vec<&str> = groups
            .and_then(|g| g.as_array())
            .map(|a| a.iter().filter_map(|g| g.as_str()).collect())
            .unwrap_or_default();
        let has = |name: &str| {
            groups
                .iter()
                .any(|g| g.trim_start_matches('/').eq_ignore_ascii_case(name))
        };
        if has("owner") {
            "owner"
        } else if has("admin") {
            "admin"
        } else {
            "member"
        }
    };
    let mut out = match claims.get("organization") {
        Some(serde_json::Value::Object(map)) => map
            .iter()
            .filter(|(alias, _)| !alias.is_empty())
            .map(|(alias, v)| OrgClaim {
                alias: alias.clone(),
                id: v
                    .get("id")
                    .and_then(|i| i.as_str())
                    .filter(|i| !i.is_empty())
                    .map(str::to_owned),
                role: role(v.get("groups")),
            })
            .collect(),
        Some(serde_json::Value::Array(list)) => list
            .iter()
            .filter_map(|a| a.as_str())
            .filter(|a| !a.is_empty())
            .map(|alias| OrgClaim {
                alias: alias.to_owned(),
                id: None,
                role: "member",
            })
            .collect(),
        _ => Vec::new(),
    };
    out.truncate(64);
    out
}

/// Minimum time between two JWKS fetch attempts, whether the last one
/// worked or not. A failing issuer is therefore asked about twice a minute,
/// never once per request.
const REFRESH_COOLDOWN: Duration = Duration::from_secs(30);
/// The background refresher renews the keys this often. Requests never wait
/// for it: they validate against the keys already held (CUA-2323).
const REFRESH_EVERY: Duration = Duration::from_secs(600);
/// How often the background refresher checks whether a renewal is due.
const REFRESH_TICK: Duration = Duration::from_secs(15);
/// Most a request waits for a JWKS fetch (only when there are no keys at all
/// or its key id is unknown); also the budget of one whole fetch.
const FETCH_BUDGET: Duration = Duration::from_secs(6);

struct Keys {
    set: Option<JwkSet>,
    fetched: Option<Instant>,
    /// Start of the last fetch attempt, successful or not.
    attempted: Option<Instant>,
}

/// Why the keys are being fetched.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Why {
    /// No keys held yet (first request after a start).
    Missing,
    /// A token names a key id that is not held.
    Unknown,
    /// The background renewal.
    Scheduled,
}

/// Validates account tokens.
pub struct OidcValidator {
    config: OidcConfig,
    http: reqwest::Client,
    keys: RwLock<Keys>,
    fetch: tokio::sync::Mutex<()>,
}

impl std::fmt::Debug for OidcValidator {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OidcValidator")
            .field("issuer", &self.config.issuer)
            .finish()
    }
}

impl OidcValidator {
    /// A validator that fetches keys from the issuer.
    pub fn new(config: OidcConfig) -> Self {
        Self {
            config,
            http: reqwest::Client::builder()
                .connect_timeout(Duration::from_secs(2))
                .timeout(Duration::from_secs(5))
                .build()
                .expect("http client"),
            keys: RwLock::new(Keys {
                set: None,
                fetched: None,
                attempted: None,
            }),
            fetch: tokio::sync::Mutex::new(()),
        }
    }

    /// A validator with fixed keys (tests, air-gapped relays).
    pub fn with_jwks(config: OidcConfig, jwks: JwkSet) -> Self {
        let v = Self::new(config);
        *v.keys.write().expect("keys") = Keys {
            set: Some(jwks),
            fetched: Some(Instant::now() + Duration::from_secs(10 * 365 * 86400)),
            // Fixed keys are never fetched, not even for an unknown key id.
            attempted: Some(Instant::now() + Duration::from_secs(10 * 365 * 86400)),
        };
        v
    }

    /// The issuer settings.
    pub fn config(&self) -> &OidcConfig {
        &self.config
    }

    /// Starts the background renewal of the signing keys. Requests only
    /// ever read the keys already held, so a slow or unreachable issuer
    /// costs them nothing (CUA-2323).
    pub fn spawn_refresher(self: &std::sync::Arc<Self>) {
        let me = std::sync::Arc::downgrade(self);
        tokio::spawn(async move {
            loop {
                let Some(v) = me.upgrade() else { return };
                let _ = v.refresh(Why::Scheduled).await;
                drop(v);
                tokio::time::sleep(REFRESH_TICK).await;
            }
        });
    }

    /// Whether a fetch for `why` is wanted now. `Err` when there is nothing
    /// to serve from and a recent attempt failed.
    fn wanted(&self, why: Why) -> Result<bool, String> {
        let keys = self.keys.read().expect("keys");
        let now = Instant::now();
        if let Some(at) = keys.attempted {
            if now.saturating_duration_since(at) < REFRESH_COOLDOWN {
                return match (why, keys.set.is_some()) {
                    (Why::Missing, false) => {
                        Err("signing keys unavailable (fetch failed recently)".into())
                    }
                    _ => Ok(false),
                };
            }
        }
        Ok(match why {
            Why::Missing => keys.set.is_none(),
            Why::Unknown => true,
            Why::Scheduled => keys
                .fetched
                .is_none_or(|f| now.saturating_duration_since(f) >= REFRESH_EVERY),
        })
    }

    async fn refresh(&self, why: Why) -> Result<(), String> {
        if !self.wanted(why)? {
            return Ok(());
        }
        let _guard = tokio::time::timeout(FETCH_BUDGET, self.fetch.lock())
            .await
            .map_err(|_| "signing keys: a refresh is already running".to_owned())?;
        // Another caller may have fetched while this one waited.
        if !self.wanted(why)? {
            return Ok(());
        }
        self.keys.write().expect("keys").attempted = Some(Instant::now());
        let fetched = tokio::time::timeout(FETCH_BUDGET, self.fetch_keys())
            .await
            .unwrap_or_else(|_| Err(format!("timed out after {}s", FETCH_BUDGET.as_secs())));
        match fetched {
            Ok(set) => {
                let mut keys = self.keys.write().expect("keys");
                keys.set = Some(set);
                keys.fetched = Some(Instant::now());
                Ok(())
            }
            Err(e) => {
                tracing::warn!(
                    issuer = %self.config.issuer,
                    error = %e,
                    "signing keys not refreshed; keeping the keys held"
                );
                Err(e)
            }
        }
    }

    async fn fetch_keys(&self) -> Result<JwkSet, String> {
        let jwks_url = match &self.config.jwks_url {
            Some(url) => url.clone(),
            None => {
                let discovery = format!(
                    "{}/.well-known/openid-configuration",
                    self.config.issuer.trim_end_matches('/')
                );
                let doc: serde_json::Value = self
                    .http
                    .get(&discovery)
                    .send()
                    .await
                    .and_then(|r| r.error_for_status())
                    .map_err(|e| format!("OIDC discovery {discovery}: {e}"))?
                    .json()
                    .await
                    .map_err(|e| format!("OIDC discovery {discovery}: {e}"))?;
                doc["jwks_uri"]
                    .as_str()
                    .ok_or_else(|| format!("{discovery} has no jwks_uri"))?
                    .to_owned()
            }
        };
        self.http
            .get(&jwks_url)
            .send()
            .await
            .and_then(|r| r.error_for_status())
            .map_err(|e| format!("JWKS {jwks_url}: {e}"))?
            .json()
            .await
            .map_err(|e| format!("JWKS {jwks_url}: {e}"))
    }

    fn key_for(&self, kid: Option<&str>, alg: Algorithm) -> Option<DecodingKey> {
        let keys = self.keys.read().expect("keys");
        let set = keys.set.as_ref()?;
        set.keys
            .iter()
            .filter(|k| match (kid, k.common.key_id.as_deref()) {
                (Some(want), Some(have)) => want == have,
                (Some(_), None) => false,
                (None, _) => true,
            })
            .filter(|k| {
                matches!(
                    (&k.algorithm, alg),
                    (
                        AlgorithmParameters::RSA(_),
                        Algorithm::RS256
                            | Algorithm::RS384
                            | Algorithm::RS512
                            | Algorithm::PS256
                            | Algorithm::PS384
                            | Algorithm::PS512
                    ) | (
                        AlgorithmParameters::EllipticCurve(_),
                        Algorithm::ES256 | Algorithm::ES384
                    ) | (AlgorithmParameters::OctetKeyPair(_), Algorithm::EdDSA)
                )
            })
            .find_map(|k| DecodingKey::from_jwk(k).ok())
    }

    /// Validates an account token. A request handler asks
    /// `Relay::account_for_token`, which also knows about erased accounts.
    /// The remote gateway's token is not one ([`Self::validate_connector`]).
    pub async fn validate(&self, token: &str) -> Result<Identity, TokenError> {
        let checked = self.validate_inner(token).await.and_then(|(who, _)| {
            if who.azp.as_deref() == Some(CONNECTOR_PARTY) {
                return Err(unauthorized_party(crate::connector::ONLY_ITS_CALL));
            }
            Ok(who)
        });
        checked.map_err(|(reason, message)| self.refusal(token, reason, message))
    }

    /// Validates the remote gateway's token: whose it is, and which chat it is
    /// for. A request handler asks `Relay::connector_for_token`.
    pub async fn validate_connector(
        &self,
        token: &str,
    ) -> Result<(Identity, ConnectorClient), TokenError> {
        let checked = self.validate_inner(token).await.and_then(|(who, claims)| {
            // Listed by name: accepting any client does not turn this on.
            if who.azp.as_deref() != Some(CONNECTOR_PARTY)
                || !self
                    .config
                    .authorized_parties
                    .iter()
                    .any(|p| p == CONNECTOR_PARTY)
            {
                return Err(unauthorized_party(crate::connector::ONLY_FOR_CHATS));
            }
            claims
                .get(CLIENT_CLAIM)
                .and_then(|v| v.as_str())
                .and_then(ConnectorClient::parse)
                .map(|client| (who, client))
                .ok_or_else(|| unauthorized_party("this chat cannot be connected"))
        });
        checked.map_err(|(reason, message)| self.refusal(token, reason, message))
    }

    /// Why `token` is refused, with what is safe to log about it.
    pub(crate) fn refusal(&self, token: &str, reason: Reason, message: String) -> TokenError {
        let facts = crate::auth_log::TokenFacts::from_token(
            token,
            reason,
            &self.config.issuer,
            &self.config.audiences,
        );
        TokenError {
            reason,
            message,
            facts,
        }
    }

    /// The identity a token proves, and the claims it was read from.
    async fn validate_inner(
        &self,
        token: &str,
    ) -> Result<(Identity, serde_json::Value), (Reason, String)> {
        let header = jsonwebtoken::decode_header(token)
            .map_err(|_| (Reason::Malformed, "not a JWT".to_owned()))?;
        if matches!(
            header.alg,
            Algorithm::HS256 | Algorithm::HS384 | Algorithm::HS512
        ) {
            return Err((
                Reason::UnsupportedAlgorithm,
                "symmetric JWTs are not accepted".into(),
            ));
        }
        // No fetch on the request path while keys are held: the background
        // refresher renews them. Only a first request (no keys) or an
        // unknown key id waits, for a bounded time and at most once per
        // cooldown.
        let jwks_unavailable = |e: String| {
            tracing::warn!(
                issuer = %self.config.issuer,
                error = %e,
                "OIDC signing keys unavailable"
            );
            (
                Reason::JwksUnavailable,
                "signing keys unavailable".to_owned(),
            )
        };
        self.refresh(Why::Missing).await.map_err(jwks_unavailable)?;
        let key = match self.key_for(header.kid.as_deref(), header.alg) {
            Some(key) => key,
            None => {
                self.refresh(Why::Unknown).await.map_err(jwks_unavailable)?;
                self.key_for(header.kid.as_deref(), header.alg)
                    .ok_or((Reason::UnknownSigningKey, "unknown signing key".to_owned()))?
            }
        };
        let mut validation = Validation::new(header.alg);
        validation.set_issuer(&[
            self.config.issuer.trim_end_matches('/'),
            &self.config.issuer,
        ]);
        validation.set_audience(&self.config.audiences);
        validation.set_required_spec_claims(&["exp", "iss", "aud", "sub"]);
        validation.leeway = 30;
        // A token that is not valid yet is not valid.
        validation.validate_nbf = self.config.validate_nbf;
        let data =
            jsonwebtoken::decode::<serde_json::Value>(token, &key, &validation).map_err(|e| {
                let reason = jwt_reason(e.kind());
                tracing::debug!(jwt_error = %e, "OIDC token verification failed");
                (reason, jwt_error_message(e.kind()).to_owned())
            })?;
        let claims = data.claims;
        let azp = claims
            .get("azp")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        if !self.config.authorized_parties.is_empty()
            && !azp
                .as_deref()
                .is_some_and(|a| self.config.authorized_parties.iter().any(|p| p == a))
        {
            return Err(unauthorized_party("this client may not use this relay"));
        }
        let text = |name: &str| {
            claims
                .get(name)
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        };
        let user = text("sub").ok_or((Reason::MissingClaim, "missing sub".to_owned()))?;
        let account = text(&self.config.account_claim).unwrap_or_else(|| user.clone());
        // Sharing by email grants access, so only an address the issuer
        // verified counts (some issuers encode the flag as a string).
        let email_verified = match claims.get("email_verified") {
            Some(serde_json::Value::Bool(b)) => *b,
            Some(serde_json::Value::String(s)) => s.eq_ignore_ascii_case("true"),
            _ => false,
        };
        let acr = text("acr");
        let amr: Vec<String> = claims
            .get("amr")
            .and_then(|v| v.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|x| x.as_str())
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        let mfa = acr.is_some_and(|acr| self.config.mfa_acr_values.iter().any(|v| v == &acr))
            || amr.iter().any(|m| {
                self.config
                    .mfa_amr_values
                    .iter()
                    .any(|v| v.eq_ignore_ascii_case(m))
            });
        let who = Identity {
            user,
            account,
            email: text("email")
                .filter(|_| email_verified)
                .map(|e| e.to_ascii_lowercase()),
            name: text("name").or_else(|| text("preferred_username")),
            auth_time: claims.get("auth_time").and_then(|v| v.as_u64()),
            issued_at: claims.get("iat").and_then(|v| v.as_u64()),
            mfa,
            orgs: org_claims(&claims),
            azp,
        };
        Ok((who, claims))
    }
}

fn unauthorized_party(message: &str) -> (Reason, String) {
    (Reason::UnauthorizedParty, message.to_owned())
}

/// A refused account token: the bare reason message (without a leading
/// `"account token: "` prefix; callers prepend `"invalid account token: "`)
/// and the facts the relay logs about it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TokenError {
    /// Why, as logged.
    pub reason: Reason,
    /// The caller-facing message.
    pub message: String,
    /// Safe-to-log token details.
    pub facts: crate::auth_log::TokenFacts,
}

impl TokenError {
    /// Client-facing 401 error message. Preserves explicit policy refusals
    /// (erased account, disallowed OAuth client) while collapsing internal
    /// OIDC/JWKS and JWT verification diagnostics into a fixed phrase.
    pub fn client_message(&self) -> String {
        match self.reason {
            Reason::AccountErased | Reason::UnauthorizedParty => {
                format!("invalid account token: {}", self.message)
            }
            _ => "invalid or expired account token".to_owned(),
        }
    }
}

impl std::fmt::Display for TokenError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for TokenError {}

fn jwt_reason(kind: &jsonwebtoken::errors::ErrorKind) -> Reason {
    use jsonwebtoken::errors::ErrorKind as K;
    match kind {
        K::InvalidSignature => Reason::BadSignature,
        K::ExpiredSignature => Reason::Expired,
        K::ImmatureSignature => Reason::NotYetValid,
        K::InvalidIssuer => Reason::WrongIssuer,
        K::InvalidAudience => Reason::WrongAudience,
        K::MissingRequiredClaim(_) => Reason::MissingClaim,
        K::InvalidAlgorithm | K::MissingAlgorithm => Reason::UnsupportedAlgorithm,
        _ => Reason::Malformed,
    }
}

fn jwt_error_message(kind: &jsonwebtoken::errors::ErrorKind) -> &'static str {
    use jsonwebtoken::errors::ErrorKind as K;
    match kind {
        K::InvalidSignature => "invalid signature",
        K::ExpiredSignature => "token expired",
        K::ImmatureSignature => "token not yet valid",
        K::InvalidIssuer => "invalid issuer",
        K::InvalidAudience => "invalid audience",
        K::MissingRequiredClaim(_) => "missing required claim",
        K::InvalidAlgorithm | K::MissingAlgorithm => "unsupported algorithm",
        _ => "malformed token",
    }
}

/// A fake OIDC issuer for tests: ES256 keys generated in-process.
pub mod testing {
    use super::*;
    use base64::Engine as _;
    use ring::signature::KeyPair as _;

    /// Signs account tokens and publishes the matching JWKS.
    pub struct FakeIssuer {
        /// Issuer URL (`iss`).
        pub issuer: String,
        /// `auth_time` claims per subject (none by default).
        auth_times: std::sync::Mutex<std::collections::HashMap<String, serde_json::Value>>,
        /// `amr` claims per subject (none by default): set to prove MFA.
        amrs: std::sync::Mutex<std::collections::HashMap<String, Vec<String>>>,
        /// `acr` claims per subject (none by default).
        acrs: std::sync::Mutex<std::collections::HashMap<String, String>>,
        /// `organization` claims per subject (none by default).
        orgs: std::sync::Mutex<std::collections::HashMap<String, serde_json::Value>>,
        /// [`CLIENT_CLAIM`]s per subject (none by default).
        clients: std::sync::Mutex<std::collections::HashMap<String, serde_json::Value>>,
        kid: String,
        encoding: jsonwebtoken::EncodingKey,
        public: Vec<u8>,
    }

    impl FakeIssuer {
        /// A new issuer called `issuer`.
        pub fn new(issuer: impl Into<String>) -> Self {
            let rng = ring::rand::SystemRandom::new();
            let alg = &ring::signature::ECDSA_P256_SHA256_FIXED_SIGNING;
            let pkcs8 = ring::signature::EcdsaKeyPair::generate_pkcs8(alg, &rng).expect("p256");
            let pair = ring::signature::EcdsaKeyPair::from_pkcs8(alg, pkcs8.as_ref(), &rng)
                .expect("p256 parse");
            Self {
                issuer: issuer.into(),
                auth_times: std::sync::Mutex::default(),
                amrs: std::sync::Mutex::default(),
                acrs: std::sync::Mutex::default(),
                orgs: std::sync::Mutex::default(),
                clients: std::sync::Mutex::default(),
                kid: format!("fake-{}", uuid::Uuid::new_v4().simple()),
                encoding: jsonwebtoken::EncodingKey::from_ec_der(pkcs8.as_ref()),
                public: pair.public_key().as_ref().to_vec(),
            }
        }

        /// Tokens for `sub` carry `auth_time` = `at` (Unix seconds) from now
        /// on: a fresh interactive sign-in when `at` is recent.
        pub fn set_auth_time(&self, sub: &str, at: i64) {
            self.set_auth_time_claim(sub, at.into());
        }

        /// [`Self::set_auth_time`] with any JSON, as an odd issuer might.
        pub fn set_auth_time_claim(&self, sub: &str, claim: serde_json::Value) {
            self.auth_times
                .lock()
                .expect("auth times")
                .insert(sub.to_owned(), claim);
        }

        fn auth_time(&self, sub: &str) -> Option<serde_json::Value> {
            self.auth_times
                .lock()
                .expect("auth times")
                .get(sub)
                .cloned()
        }

        /// Tokens for `sub` carry `amr` = `methods` from now on (e.g.
        /// `&["otp"]`), the way a step-up / conditional-OTP sign-in does.
        pub fn set_amr(&self, sub: &str, methods: &[&str]) {
            self.amrs.lock().expect("amrs").insert(
                sub.to_owned(),
                methods.iter().map(|m| m.to_string()).collect(),
            );
        }

        fn amr(&self, sub: &str) -> Option<Vec<String>> {
            self.amrs.lock().expect("amrs").get(sub).cloned()
        }

        /// Tokens for `sub` carry `acr` = `value` from now on, the way a
        /// step-up authentication flow (Keycloak ACR-to-LoA mapping) does.
        pub fn set_acr(&self, sub: &str, value: &str) {
            self.acrs
                .lock()
                .expect("acrs")
                .insert(sub.to_owned(), value.to_owned());
        }

        fn acr(&self, sub: &str) -> Option<String> {
            self.acrs.lock().expect("acrs").get(sub).cloned()
        }

        /// Tokens for `sub` carry this `organization` claim from now on
        /// (Keycloak Organizations, e.g. `{"acme": {"id": "…", "groups":
        /// ["/owner"]}}`).
        pub fn set_orgs(&self, sub: &str, organization: serde_json::Value) {
            self.orgs
                .lock()
                .expect("orgs")
                .insert(sub.to_owned(), organization);
        }

        /// Tokens for `sub` carry this [`CLIENT_CLAIM`] from now on, the way
        /// the remote gateway's do (`null` for none).
        pub fn set_client(&self, sub: &str, client: serde_json::Value) {
            self.clients
                .lock()
                .expect("clients")
                .insert(sub.to_owned(), client);
        }

        /// The issuer's JWKS as JSON.
        pub fn jwks_json(&self) -> serde_json::Value {
            let b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD;
            // Uncompressed point: 0x04 || x || y.
            serde_json::json!({"keys": [{
                "kty": "EC", "crv": "P-256", "kid": self.kid, "alg": "ES256", "use": "sig",
                "x": b64.encode(&self.public[1..33]), "y": b64.encode(&self.public[33..65]),
            }]})
        }

        /// The issuer's JWKS.
        pub fn jwks(&self) -> JwkSet {
            serde_json::from_value(self.jwks_json()).expect("jwks")
        }

        /// An access token for `sub` (audience `aud`, valid `ttl` seconds)
        /// with a verified `email`.
        pub fn token(&self, sub: &str, email: Option<&str>, aud: &str, ttl: i64) -> String {
            self.token_with(sub, email, true, aud, ttl)
        }

        /// Like [`Self::token`], issued to the OAuth client `azp`.
        pub fn token_for_client(
            &self,
            sub: &str,
            email: Option<&str>,
            aud: &str,
            ttl: i64,
            azp: &str,
        ) -> String {
            self.build(sub, email, true, aud, ttl, Some(azp), None)
        }

        /// Like [`Self::token`], not valid until `nbf_in_secs` from now.
        pub fn token_not_before(&self, sub: &str, aud: &str, ttl: i64, nbf_in_secs: i64) -> String {
            self.build(sub, None, true, aud, ttl, None, Some(nbf_in_secs))
        }

        /// Like [`Self::token`], choosing whether the email is verified.
        pub fn token_with(
            &self,
            sub: &str,
            email: Option<&str>,
            email_verified: bool,
            aud: &str,
            ttl: i64,
        ) -> String {
            self.build(sub, email, email_verified, aud, ttl, None, None)
        }

        #[allow(clippy::too_many_arguments)]
        fn build(
            &self,
            sub: &str,
            email: Option<&str>,
            email_verified: bool,
            aud: &str,
            ttl: i64,
            azp: Option<&str>,
            nbf_in_secs: Option<i64>,
        ) -> String {
            let now = super::super::assertion::now_secs() as i64;
            let mut claims = serde_json::json!({
                "iss": self.issuer, "sub": sub, "aud": aud,
                "iat": now, "exp": now + ttl, "name": format!("User {sub}"),
            });
            if let Some(azp) = azp {
                claims["azp"] = azp.into();
            }
            if let Some(nbf) = nbf_in_secs {
                claims["nbf"] = (now + nbf).into();
            }
            if let Some(auth_time) = self.auth_time(sub) {
                claims["auth_time"] = auth_time;
            }
            if let Some(amr) = self.amr(sub) {
                claims["amr"] = amr.into();
            }
            if let Some(acr) = self.acr(sub) {
                claims["acr"] = acr.into();
            }
            if let Some(orgs) = self.orgs.lock().expect("orgs").get(sub).cloned() {
                claims["organization"] = orgs;
            }
            if let Some(client) = self.clients.lock().expect("clients").get(sub).cloned() {
                claims[CLIENT_CLAIM] = client;
            }
            if let Some(email) = email {
                claims["email"] = email.into();
                claims["email_verified"] = email_verified.into();
            }
            let mut header = jsonwebtoken::Header::new(Algorithm::ES256);
            header.kid = Some(self.kid.clone());
            jsonwebtoken::encode(&header, &claims, &self.encoding).expect("sign")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::testing::FakeIssuer;
    use super::*;

    #[test]
    fn reads_the_organization_claim() {
        let claims = serde_json::json!({"organization": {
            "aigis": {"id": "o1", "groups": ["/owner"]},
            "acme": {"id": "o2", "groups": ["/admin"]},
            "solo": {},
        }});
        let orgs = org_claims(&claims);
        let find = |a: &str| orgs.iter().find(|o| o.alias == a).cloned().unwrap();
        assert_eq!(find("aigis").role, "owner");
        assert_eq!(find("aigis").key(), "o1");
        assert_eq!(find("acme").role, "admin");
        assert_eq!(find("solo").role, "member");
        assert_eq!(find("solo").key(), "solo");
        let list = org_claims(&serde_json::json!({"organization": ["aigis"]}));
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].role, "member");
        assert!(org_claims(&serde_json::json!({})).is_empty());
    }

    #[tokio::test]
    async fn validates_issuer_audience_and_expiry() {
        let issuer = FakeIssuer::new("https://auth.example/realms/cua");
        let v = OidcValidator::with_jwks(OidcConfig::new(issuer.issuer.clone()), issuer.jwks());
        let id = v
            .validate(&issuer.token("u1", Some("Ada@Example.com"), "cua-relay", 300))
            .await
            .unwrap();
        assert_eq!(id.user, "u1");
        assert_eq!(id.account, "u1");
        assert_eq!(id.email.as_deref(), Some("ada@example.com"));
        // Wrong audience, expired, other issuer's key, garbage.
        assert!(v
            .validate(&issuer.token("u1", None, "account", 300))
            .await
            .is_err());
        assert!(v
            .validate(&issuer.token("u1", None, "cua-relay", -120))
            .await
            .is_err());
        let other = FakeIssuer::new(issuer.issuer.clone());
        assert!(v
            .validate(&other.token("u1", None, "cua-relay", 300))
            .await
            .is_err());
        assert!(v.validate("nope").await.is_err());
        // An unverified email is dropped (allowlists must not match on it).
        let unverified = v
            .validate(&issuer.token_with("u2", Some("victim@example.com"), false, "cua-relay", 300))
            .await
            .unwrap();
        assert_eq!(unverified.email, None);
        let mut wrong_iss = OidcConfig::new("https://elsewhere");
        wrong_iss.audiences = vec!["cua-relay".into()];
        let v2 = OidcValidator::with_jwks(wrong_iss, issuer.jwks());
        assert!(v2
            .validate(&issuer.token("u1", None, "cua-relay", 300))
            .await
            .is_err());
    }

    #[tokio::test]
    async fn auth_time_is_read_when_it_is_unix_seconds_and_never_refuses_a_token() {
        let issuer = FakeIssuer::new("https://auth.example/realms/cua");
        let v = OidcValidator::with_jwks(OidcConfig::new(issuer.issuer.clone()), issuer.jwks());
        let read = |claim: Option<serde_json::Value>| {
            if let Some(claim) = claim {
                issuer.set_auth_time_claim("u1", claim);
            }
            let token = issuer.token("u1", None, "cua-relay", 300);
            let v = &v;
            async move { v.validate(&token).await }
        };
        assert_eq!(read(None).await.unwrap().auth_time, None);
        let at = serde_json::json!(1_700_000_000u64);
        assert_eq!(read(Some(at)).await.unwrap().auth_time, Some(1_700_000_000));
        // Anything else is no sign-in time, so never a fresh one.
        for odd in [
            serde_json::Value::Null,
            serde_json::json!("1700000000"),
            serde_json::json!(-1),
            serde_json::json!(1.5),
            serde_json::json!(true),
        ] {
            let id = read(Some(odd.clone())).await.unwrap();
            assert_eq!(id.auth_time, None, "{odd}");
        }
    }

    #[tokio::test]
    async fn the_gateways_token_is_for_a_known_chat_and_never_an_account_sign_in() {
        let issuer = FakeIssuer::new("https://auth.example/realms/cua");
        let validator = |parties: &[&str]| {
            let mut config = OidcConfig::new(issuer.issuer.clone());
            config.authorized_parties = parties.iter().map(|p| p.to_string()).collect();
            OidcValidator::with_jwks(config, issuer.jwks())
        };
        let on = validator(&["cua-cli", CONNECTOR_PARTY]);
        let token = |azp: &str| issuer.token_for_client("u1", None, "cua-relay", 300, azp);
        for client in [ConnectorClient::ChatGpt, ConnectorClient::Claude] {
            issuer.set_client("u1", client.as_str().into());
            let (who, said) = on
                .validate_connector(&token(CONNECTOR_PARTY))
                .await
                .unwrap();
            assert_eq!((who.account.as_str(), said), ("u1", client));
            assert!(on.validate(&token(CONNECTOR_PARTY)).await.is_err());
            // Another client that names a chat is still an account.
            assert!(on.validate_connector(&token("cua-cli")).await.is_err());
            assert!(on.validate(&token("cua-cli")).await.is_ok());
            // Not listed by name, it is off, for a relay that takes any client too.
            for off in [validator(&[]), validator(&["cua-cli"])] {
                for refused in [
                    off.validate_connector(&token(CONNECTOR_PARTY)).await.err(),
                    off.validate(&token(CONNECTOR_PARTY)).await.err(),
                ] {
                    assert_eq!(refused.unwrap().reason, Reason::UnauthorizedParty);
                }
            }
        }
        for odd in [
            serde_json::Value::Null,
            serde_json::json!(""),
            serde_json::json!("ChatGPT"),
            serde_json::json!("gemini"),
            serde_json::json!(["claude"]),
            serde_json::json!(true),
        ] {
            issuer.set_client("u1", odd.clone());
            let refused = on
                .validate_connector(&token(CONNECTOR_PARTY))
                .await
                .unwrap_err();
            assert_eq!(refused.reason, Reason::UnauthorizedParty, "{odd}");
        }
    }

    #[tokio::test]
    async fn a_token_not_valid_yet_is_refused() {
        let issuer = FakeIssuer::new("https://auth.example/realms/cua");
        let mut config = OidcConfig::new(issuer.issuer.clone());
        config.validate_nbf = true;
        let v = OidcValidator::with_jwks(config, issuer.jwks());
        let e = v
            .validate(&issuer.token_not_before("u1", "cua-relay", 7200, 3600))
            .await
            .unwrap_err();
        assert_eq!(e.reason, Reason::NotYetValid);
        assert!(v
            .validate(&issuer.token_not_before("u1", "cua-relay", 7200, -10))
            .await
            .is_ok());
    }

    #[tokio::test]
    async fn only_the_configured_clients_may_use_the_relay() {
        let issuer = FakeIssuer::new("https://auth.example/realms/cua");
        let mut config = OidcConfig::new(issuer.issuer.clone());
        config.authorized_parties = vec!["cua-spaces-mobile".into(), "cua-cli".into()];
        let v = OidcValidator::with_jwks(config, issuer.jwks());
        let phone = v
            .validate(&issuer.token_for_client("u1", None, "cua-relay", 300, "cua-spaces-mobile"))
            .await
            .unwrap();
        assert_eq!(phone.azp.as_deref(), Some("cua-spaces-mobile"));
        // Another client of the same issuer, and a token that names none.
        for token in [
            issuer.token_for_client("u1", None, "cua-relay", 300, "some-other-app"),
            issuer.token("u1", None, "cua-relay", 300),
        ] {
            let e = v.validate(&token).await.unwrap_err();
            assert_eq!(e.reason, Reason::UnauthorizedParty);
            assert_eq!(e.message, "this client may not use this relay");
        }
        // Not set: any client, as before.
        let any = OidcValidator::with_jwks(OidcConfig::new(issuer.issuer.clone()), issuer.jwks());
        assert!(any
            .validate(&issuer.token_for_client("u1", None, "cua-relay", 300, "some-other-app"))
            .await
            .is_ok());
    }

    /// CUA-2323: with keys held, validating a token never touches the
    /// network, even when the issuer's key endpoint hangs.
    #[tokio::test]
    async fn held_keys_validate_without_asking_the_issuer() {
        let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let issuer = FakeIssuer::new("https://auth.example/realms/cua");
        let mut config = OidcConfig::new(issuer.issuer.clone());
        config.jwks_url = Some(format!("http://{}/certs", silent.local_addr().unwrap()));
        let v = OidcValidator::with_jwks(config, issuer.jwks());
        let started = Instant::now();
        for _ in 0..20 {
            v.validate(&issuer.token("u1", None, "cua-relay", 300))
                .await
                .unwrap();
        }
        assert!(started.elapsed() < Duration::from_millis(500));
    }

    /// CUA-2323: an issuer that cannot be reached is asked about once per
    /// cooldown, not once per request.
    #[tokio::test]
    async fn a_failed_key_fetch_is_not_repeated_on_every_request() {
        let closed = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap()
        };
        let issuer = FakeIssuer::new("https://auth.example/realms/cua");
        let mut config = OidcConfig::new(issuer.issuer.clone());
        config.jwks_url = Some(format!("http://{closed}/certs"));
        let v = OidcValidator::new(config);
        let token = issuer.token("u1", None, "cua-relay", 300);
        assert!(v.validate(&token).await.is_err());
        let first = v.keys.read().unwrap().attempted.expect("attempted");
        let started = Instant::now();
        for _ in 0..20 {
            assert!(v.validate(&token).await.is_err());
        }
        assert!(started.elapsed() < Duration::from_millis(200));
        assert_eq!(v.keys.read().unwrap().attempted, Some(first));
    }

    #[tokio::test]
    async fn mfa_is_read_from_amr_and_acr() {
        let issuer = FakeIssuer::new("https://auth.example/realms/cua");
        let v = OidcValidator::with_jwks(OidcConfig::new(issuer.issuer.clone()), issuer.jwks());
        // No amr/acr at all: not MFA.
        let id = v
            .validate(&issuer.token("u1", None, "cua-relay", 300))
            .await
            .unwrap();
        assert!(!id.mfa);
        // A default amr value (e.g. Keycloak's conditional OTP) counts.
        issuer.set_amr("u1", &["otp"]);
        let id = v
            .validate(&issuer.token("u1", None, "cua-relay", 300))
            .await
            .unwrap();
        assert!(id.mfa);
        // Password-only amr does not.
        issuer.set_amr("u1", &["pwd"]);
        let id = v
            .validate(&issuer.token("u1", None, "cua-relay", 300))
            .await
            .unwrap();
        assert!(!id.mfa);
        // A configured acr value counts too, even with no amr.
        issuer.set_amr("u1", &[]);
        let mut config = OidcConfig::new(issuer.issuer.clone());
        config.mfa_acr_values = vec!["gold".into()];
        let v2 = OidcValidator::with_jwks(config.clone(), issuer.jwks());
        let id = v2
            .validate(&issuer.token("u1", None, "cua-relay", 300))
            .await
            .unwrap();
        assert!(!id.mfa, "acr claim absent from the token");
        issuer.set_acr("u1", "gold");
        let id = v2
            .validate(&issuer.token("u1", None, "cua-relay", 300))
            .await
            .unwrap();
        assert!(id.mfa);
        // An acr value not in the configured list does not count.
        issuer.set_acr("u1", "silver");
        let id = v2
            .validate(&issuer.token("u1", None, "cua-relay", 300))
            .await
            .unwrap();
        assert!(!id.mfa);
    }

    #[tokio::test]
    async fn error_messages_omit_account_token_prefix() {
        let issuer = FakeIssuer::new("https://auth.example/realms/cua");
        let mut config = OidcConfig::new(issuer.issuer.clone());
        config.authorized_parties = vec!["allowed-client".into()];
        let v = OidcValidator::with_jwks(config, issuer.jwks());

        let valid = issuer.token_for_client("u1", None, "cua-relay", 300, "allowed-client");
        let mut parts: Vec<&str> = valid.split('.').collect();
        let mut sig = parts[2].as_bytes().to_vec();
        sig[0] = if sig[0] == b'A' { b'B' } else { b'A' };
        let bad_sig_part = String::from_utf8(sig).unwrap();
        parts[2] = &bad_sig_part;
        let bad_sig = parts.join(".");

        let cases = [
            (
                v.validate("nope").await.unwrap_err(),
                Reason::Malformed,
                "not a JWT",
            ),
            (
                v.validate(&bad_sig).await.unwrap_err(),
                Reason::BadSignature,
                "invalid signature",
            ),
            (
                v.validate(&issuer.token_for_client(
                    "u1",
                    None,
                    "cua-relay",
                    -120,
                    "allowed-client",
                ))
                .await
                .unwrap_err(),
                Reason::Expired,
                "token expired",
            ),
            (
                v.validate(&issuer.token_for_client(
                    "u1",
                    None,
                    "wrong-aud",
                    300,
                    "allowed-client",
                ))
                .await
                .unwrap_err(),
                Reason::WrongAudience,
                "invalid audience",
            ),
            (
                v.validate(&issuer.token_for_client("u1", None, "cua-relay", 300, "other"))
                    .await
                    .unwrap_err(),
                Reason::UnauthorizedParty,
                "this client may not use this relay",
            ),
            (
                v.validate(&issuer.token_for_client("", None, "cua-relay", 300, "allowed-client"))
                    .await
                    .unwrap_err(),
                Reason::MissingClaim,
                "missing sub",
            ),
        ];
        for (err, reason, expected) in cases {
            assert_eq!(err.reason, reason, "{err:?}");
            assert_eq!(err.message, expected);
            assert!(
                !err.message.to_ascii_lowercase().contains("account token"),
                "unexpected prefix in {:?}",
                err.message
            );
            let client = err.client_message();
            if reason == Reason::UnauthorizedParty {
                assert_eq!(
                    client,
                    "invalid account token: this client may not use this relay"
                );
            } else {
                assert_eq!(client, "invalid or expired account token");
            }
        }
    }

    #[tokio::test]
    async fn jwks_fetch_failure_does_not_leak_internal_urls_or_reqwest_errors() {
        let closed = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap()
        };
        let secret_url = format!("http://{closed}/internal-jwks-endpoint");
        let issuer = FakeIssuer::new("https://auth.example/realms/cua");
        let mut config = OidcConfig::new(issuer.issuer.clone());
        config.jwks_url = Some(secret_url.clone());
        let v = OidcValidator::new(config);
        let token = issuer.token("u1", None, "cua-relay", 300);

        let err = v.validate(&token).await.unwrap_err();
        assert_eq!(err.reason, Reason::JwksUnavailable);
        assert_eq!(err.message, "signing keys unavailable");
        assert_eq!(err.client_message(), "invalid or expired account token");
        assert!(!err.message.contains(&secret_url), "{err:?}");
        assert!(!err.message.contains("127.0.0.1"), "{err:?}");
        assert!(!err.message.contains("http://"), "{err:?}");
    }
}
