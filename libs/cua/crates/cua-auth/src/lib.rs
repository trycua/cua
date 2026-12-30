//! Sign in to Cua, and the one credential store every cua client shares.
//!
//! - **Login**: browser sign-in with OAuth authorization code + PKCE and a
//!   `127.0.0.1` loopback redirect (RFC 8252), or the device authorization
//!   grant (RFC 8628) for machines without a local browser. Browser sign-in
//!   first checks that the identity provider accepts the loopback redirect
//!   for the client and falls back to the device flow when it does not, so
//!   it works before and after that client change lands.
//! - **Store**: the OS credential vault on Windows and on macOS for builds
//!   signed by Cua (service `ai.cua.session`, `ai.cua.session.staging` for
//!   `CUA_ENV=staging`; the Local channel's own, `ai.cua.session.local`
//!   and `ai.cua.session.local.staging`, see `CuaChannel::keychain_service`,
//!   so a locally built Cua Spaces never shares a sign-in with the released
//!   one; account `cua-cli`), a 0600
//!   `~/.cua/credentials.json` elsewhere (Linux, and unsigned or ad-hoc
//!   macOS builds, which macOS treats as a new app on every rebuild so
//!   "Always Allow" never sticks) or with `CUA_CREDENTIAL_STORE=file`.
//!   On Windows, when Credential Manager refuses a write (for example Win32
//!   error 8, `ERROR_NOT_ENOUGH_MEMORY`), writes transparently fall back to
//!   current-user Windows DPAPI blobs (`CryptProtectData` with
//!   `CRYPTPROTECT_UI_FORBIDDEN`) under `<cua_home>/dpapi/` — never plaintext.
//!   `CUA_CREDENTIAL_STORE=dpapi` selects that Windows DPAPI store directly.
//!   `CUA_CREDENTIAL_STORE=keychain` forces the vault. The cua CLI, the SDK
//!   (`Cua.auth()`), `cua daemon` and the Spaces app all use it; the Spaces
//!   app's former `~/.cua/spaces-session.json` is migrated on first use.
//!   Named secrets (the client device key) stay one per machine across
//!   builds: a Cua-signed build moves a file-backed build's copy into the
//!   vault, and an unsigned macOS build reads the vault's copy when it has
//!   none (never writing it back to a file).
//!   A process without a terminal (an agent, a script, a service) never
//!   waits on a macOS keychain prompt: see [`KEYCHAIN_NONINTERACTIVE_ENV`].
//!   Items that older builds stored under the service `run.cua.ai`
//!   (`staging.run.cua.ai`) move to the current service on first read, and
//!   sign-out removes both: see `legacy_vault`. The Local channel has no
//!   legacy items and skips that move.
//! - **Session**: a refreshing access token. Every call reads the store, so
//!   a sign-out or a token another process rotated is seen at once instead
//!   of being refreshed twice. Every change to the stored session (sign-in,
//!   sign-out, a refresh's save, an import) holds one cross-process lock
//!   ([`StoreLock`]), never across the network; a refresh saves its tokens
//!   only over the session it refreshed, so a sign-out or an account switch
//!   made meanwhile stands.
//!
//! Configuration: `CUA_ENV` (`prod` or `staging`: the default issuer, the
//! vault service and the cua home, so each environment keeps its own
//! session; `CUA_CHANNEL=local` keeps Local's apart from Stable's),
//! `CUA_OIDC_ISSUER` (wins over `CUA_ENV`), `CUA_OIDC_CLIENT_ID`; test hooks
//! `CUA_OIDC_POLL_UNIT_MS`, `CUA_OIDC_REDIRECT_PORT`,
//! `CUA_OIDC_LOGIN_TIMEOUT_SECS`.

use serde::{Deserialize, Serialize};
use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard},
    time::Duration,
};

/// The production OIDC issuer (`CUA_OIDC_ISSUER` and `CUA_ENV` change it).
pub const DEFAULT_OIDC_ISSUER: &str = "https://auth.cua.ai/realms/cyclops-cs";
/// Public OAuth client of the cua CLI and apps (`CUA_OIDC_CLIENT_ID`).
pub const DEFAULT_CLIENT_ID: &str = "cua-cli";
/// `organization:*` lists every organization (team) the user belongs to in
/// the token. Keycloak's plain `organization` scope leaves the claim empty
/// once a user is in two or more, so the clients saw no team at all.
const DEFAULT_SCOPE: &str = "openid profile offline_access organization:*";
const DEVICE_GRANT: &str = "urn:ietf:params:oauth:grant-type:device_code";
/// Refresh this long before expiry.
const REFRESH_SKEW_SECS: i64 = 60;
/// Longest lifetime an access token is taken to have (a year); a date further
/// off than a calendar holds cannot be stored.
const MAX_EXPIRES_IN_SECS: i64 = 365 * 24 * 3600;
/// Largest answer read from the identity provider.
const MAX_ANSWER_BYTES: usize = 1024 * 1024;
/// The OS vault service of the session and the named secrets, from the
/// channel and `CUA_ENV` (`CuaChannel::keychain_service`): `ai.cua.session`
/// for Stable in production, `.staging` on staging, and `ai.cua.session.local`
/// (`.staging`) for the Local channel. One per (channel, environment), so
/// neither two environments nor a Local build and the released app share a
/// session.
#[cfg(any(target_os = "macos", target_os = "windows"))]
fn keyring_service() -> &'static str {
    cua_home::channel::CuaChannel::current_keychain_service()
}
/// The service older builds used (`run.cua.ai`, `staging.run.cua.ai`): read
/// once to move its items to [`keyring_service`], and cleared on sign-out.
/// `None` for the Local channel: it has no legacy items, so it never reads,
/// moves or deletes anything under a name the released app owns.
#[cfg(any(target_os = "macos", target_os = "windows"))]
fn legacy_keyring_service() -> Option<&'static str> {
    cua_home::channel::CuaChannel::current_legacy_keychain_service()
}
#[cfg(any(target_os = "macos", target_os = "windows"))]
const KEYRING_ACCOUNT: &str = "cua-cli";
/// The Spaces app's former session file under `~/.cua`.
pub const LEGACY_SPACES_SESSION: &str = "spaces-session.json";

/// Errors.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Error {
    /// No stored session.
    #[error("not logged in; run 'cua auth login'")]
    NotLoggedIn,
    /// The identity provider refused (expired or revoked session, denied
    /// sign-in, bad grant).
    #[error("{0}")]
    Unauthenticated(String),
    /// Network or protocol failure.
    #[error("{0}")]
    Http(String),
    /// The user did not finish in time.
    #[error("{0}")]
    Timeout(String),
    /// The requested flow is not available.
    #[error("{0}")]
    Unsupported(String),
    /// Bad input.
    #[error("{0}")]
    InvalidArgument(String),
    /// The credential store failed.
    #[error("credential store: {0}")]
    Store(String),
}

/// Result alias.
pub type Result<T, E = Error> = std::result::Result<T, E>;

mod callback_page;
#[allow(dead_code)]
mod chunked;
pub mod http;
#[allow(dead_code)]
mod legacy_vault;
#[cfg(target_os = "macos")]
mod macos_keychain;
#[allow(dead_code)]
mod windows_dpapi;

use callback_page::Outcome;
pub use callback_page::ReturnTo;

/// What to do when the login keychain cannot be used without a prompt this
/// session cannot show (an SSH session).
pub const KEYCHAIN_LOCKED_HINT: &str = "the macOS login keychain cannot be used from this session \
     without a prompt (it is locked, or this cua is not yet allowed to read the Cua sign-in \
     item, and an SSH session cannot show the dialog). Run `security unlock-keychain` first \
     (and approve the Cua item once at the console if it still asks), or sign in with \
     CUA_CREDENTIAL_STORE=file (and keep it set for later commands) to store the session in \
     ~/.cua/credentials.json";

fn http_err(e: impl std::fmt::Display) -> Error {
    Error::Http(e.to_string())
}

/// How an error starts when the identity provider could not be reached at
/// all (no network, DNS, refused, timed out). The Spaces app core reads it
/// to say "can't reach Cua" instead of showing the transport's words.
pub const UNREACHABLE: &str = "could not reach the sign-in service";

/// How an error starts when the person declined the sign-in in the browser
/// (`access_denied`).
pub const LOGIN_DECLINED: &str = "sign-in was declined in the browser";

/// How an error starts when a started sign-in was stopped before it
/// finished ([`LoginCanceller::cancel`]): another attempt finished first, or
/// the caller stopped waiting. Its loopback listener is closed by then.
pub const LOGIN_STOPPED: &str = "sign-in was stopped before it finished";

fn stopped() -> Error {
    Error::Timeout(format!("{LOGIN_STOPPED}; start it again"))
}

/// A request that failed before any answer: [`UNREACHABLE`] for transport
/// failures, the error's own words otherwise.
fn net_err(e: reqwest::Error) -> Error {
    if e.is_connect() || e.is_timeout() || e.is_request() {
        Error::Http(format!("{UNREACHABLE}: {e}"))
    } else {
        Error::Http(e.to_string())
    }
}

/// A non-200 answer from the token or device endpoint: the provider's own
/// trouble (5xx) is [`Error::Http`], a refusal [`Error::Unauthenticated`].
fn token_refusal(status: u16, v: &serde_json::Value, fallback: &str) -> Error {
    if status >= 500 {
        Error::Http(format!(
            "the sign-in service answered HTTP {status}: {}",
            describe(v, fallback)
        ))
    } else {
        Error::Unauthenticated(describe(v, fallback))
    }
}

fn store_err(e: impl std::fmt::Display) -> Error {
    Error::Store(e.to_string())
}

// ------------------------------------------------------------ credentials

/// Tokens issued to the public client. The JSON shape is shared with the
/// former Python CLI, so an existing keychain entry keeps working.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Credentials {
    /// Access token.
    pub access_token: String,
    /// Refresh token.
    #[serde(default)]
    pub refresh_token: Option<String>,
    /// RFC 3339 expiry of the access token.
    pub expires_at: String,
    /// Token type.
    #[serde(default = "bearer")]
    pub token_type: String,
    /// Granted scope.
    #[serde(default)]
    pub scope: Option<String>,
    /// ID token, when issued.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id_token: Option<String>,
}

impl std::fmt::Debug for Credentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Credentials")
            .field("access_token", &"<redacted>")
            .field(
                "refresh_token",
                &self.refresh_token.as_ref().map(|_| "<redacted>"),
            )
            .field("expires_at", &self.expires_at)
            .field("token_type", &self.token_type)
            .field("scope", &self.scope)
            .field("id_token", &self.id_token.as_ref().map(|_| "<redacted>"))
            .finish()
    }
}

fn bearer() -> String {
    "Bearer".into()
}

/// Who is signed in (from unverified token claims; display only).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Identity {
    /// `preferred_username`.
    pub username: Option<String>,
    /// `email`.
    pub email: Option<String>,
    /// `name`.
    pub name: Option<String>,
    /// `sub`.
    pub subject: Option<String>,
}

impl Identity {
    /// One display string: email, else username, else subject.
    pub fn display(&self) -> Option<String> {
        self.email
            .clone()
            .or_else(|| self.username.clone())
            .or_else(|| self.subject.clone())
    }
}

impl Credentials {
    /// Expiry.
    pub fn expires(&self) -> Result<chrono::DateTime<chrono::Utc>> {
        chrono::DateTime::parse_from_rfc3339(&self.expires_at)
            .map(|d| d.with_timezone(&chrono::Utc))
            .map_err(|_| damaged_session())
    }

    /// Whether the access token is expired or within the refresh skew.
    pub fn needs_refresh(&self) -> bool {
        self.expires()
            .map(|e| e <= chrono::Utc::now() + chrono::Duration::seconds(REFRESH_SKEW_SECS))
            .unwrap_or(true)
    }

    /// From an OAuth token endpoint response.
    pub fn from_token_response(v: &serde_json::Value) -> Result<Self> {
        // Not a refusal: the session a refresh was for may still be good.
        let access = v["access_token"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| Error::Http("the identity provider returned no access token".into()))?;
        let expires_in = v["expires_in"]
            .as_i64()
            .unwrap_or(300)
            .clamp(0, MAX_EXPIRES_IN_SECS);
        let s = |k: &str| v[k].as_str().filter(|s| !s.is_empty()).map(str::to_string);
        Ok(Self {
            access_token: access.into(),
            refresh_token: s("refresh_token"),
            expires_at: (chrono::Utc::now() + chrono::Duration::seconds(expires_in)).to_rfc3339(),
            token_type: s("token_type").unwrap_or_else(bearer),
            scope: s("scope"),
            id_token: s("id_token"),
        })
    }

    /// The signed-in identity (ID token claims, else access token claims).
    pub fn identity(&self) -> Identity {
        let claims = self
            .id_token
            .as_deref()
            .and_then(jwt_claims)
            .or_else(|| jwt_claims(&self.access_token))
            .unwrap_or_default();
        let s = |k: &str| {
            claims[k]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        };
        Identity {
            username: s("preferred_username"),
            email: s("email"),
            name: s("name"),
            subject: s("sub"),
        }
    }
}

/// A stable, non-secret name for the sign-in `c` belongs to: a hash of the
/// provider's session id (`sid`), which every refresh keeps, else of the
/// account. `None` when the tokens carry neither.
fn session_id(c: &Credentials) -> Option<String> {
    use sha2::Digest;
    let claims: Vec<serde_json::Value> = [
        c.id_token.as_deref(),
        Some(c.access_token.as_str()),
        c.refresh_token.as_deref(),
    ]
    .into_iter()
    .flatten()
    .filter_map(jwt_claims)
    .collect();
    ["sid", "session_state", "sub"].iter().find_map(|k| {
        let v = claims
            .iter()
            .find_map(|c| c[*k].as_str().filter(|v| !v.is_empty()))?;
        // `sid` and its older name `session_state` hold the same id.
        let kind = if *k == "sub" { "sub" } else { "sid" };
        Some(b64url(&sha2::Sha256::digest(format!("{kind}:{v}"))))
    })
}

/// Unverified JWT claims (informational only).
pub fn jwt_claims(token: &str) -> Option<serde_json::Value> {
    use base64::Engine;
    let payload = token.split('.').nth(1)?;
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload.trim_end_matches('='))
        .ok()?;
    serde_json::from_slice(&bytes).ok()
}

// ------------------------------------------------------------------ store

/// `~/.cua` (or `$CUA_HOME`).
pub fn cua_home() -> PathBuf {
    cua_home::cua_home()
}

/// Where credentials live.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Store {
    /// A 0600 JSON file (plaintext JSON; no DPAPI encryption on Windows).
    File(PathBuf),
    /// The OS credential vault (macOS Keychain; Windows Credential Manager
    /// with automatic current-user Windows DPAPI fallback when Credential
    /// Manager refuses a write).
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    Keyring,
    /// Current-user Windows DPAPI-protected blobs under this directory
    /// (`CUA_CREDENTIAL_STORE=dpapi`). Never writes plaintext and never calls
    /// Windows Credential Manager.
    #[cfg(target_os = "windows")]
    Dpapi(PathBuf),
    /// A stand-in for the OS credential vault in tests
    /// (`CUA_CREDENTIAL_STORE=test-keychain:<dir>`): a file under `<dir>`
    /// that behaves like the vault (its session marker says `keychain`) and
    /// counts every read in `<dir>/reads`.
    TestKeychain(PathBuf),
}

/// Under the cua home: the sign-ins the OS credential vault already took in,
/// passed over or signed out of ([`KnownSessions`]; no token).
pub const FILE_IMPORT_MARKER: &str = "keychain-import.json";

/// The session marker file under the cua home: a non-secret record that a
/// session is stored, so callers that must not touch the OS credential
/// vault implicitly (the default sandbox listing) know whether it holds one.
pub const SESSION_MARKER: &str = "session.json";

/// What the session marker says (no token material).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionMarker {
    /// `keychain` (the OS credential vault) or `file`.
    pub store: String,
    /// The signed-in account (email or username), when known.
    #[serde(default)]
    pub account: Option<String>,
    /// When the stored access token expires (a refresh token may outlive it).
    pub expires_at: String,
}

/// The session marker, when one is written.
pub fn read_session_marker() -> Option<SessionMarker> {
    let raw = std::fs::read_to_string(Store::from_env().marker_path()).ok()?;
    serde_json::from_str(&raw).ok()
}

/// Whether a signed-in session may be stored, decided WITHOUT reading the
/// OS credential vault: the file store's file exists, or the session
/// marker says the vault holds one. `CUA_FLEET_SESSION=0` says no. Implicit
/// callers check this before reading the session; explicit ones read it
/// (and a successful read writes the marker for sessions stored before the
/// marker existed).
pub fn may_have_session() -> bool {
    if std::env::var("CUA_FLEET_SESSION").is_ok_and(|v| {
        matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "0" | "false" | "off" | "no"
        )
    }) {
        return false;
    }
    let store = Store::from_env();
    if let Store::File(p) = &store
        && p.is_file()
    {
        return true;
    }
    #[cfg(target_os = "windows")]
    match &store {
        Store::Dpapi(d)
            if windows_dpapi::item_path(d, keyring_service(), KEYRING_ACCOUNT).is_file() =>
        {
            return true;
        }
        Store::Keyring
            if windows_dpapi::item_path(&dpapi_dir(), keyring_service(), KEYRING_ACCOUNT)
                .is_file() =>
        {
            return true;
        }
        _ => {}
    }
    read_session_marker().is_some_and(|m| store.matches_marker(&m.store))
        || (store.imports_file_session() && store.has_file_session_to_import(&cua_home()))
}

/// Cua's Apple Developer team (the one `cua_keyvault::caller::CUA_TEAM_ID`
/// names).
pub const CUA_TEAM_ID: &str = "YCK386LBJ7";

/// Whether this process is signed with Cua's Developer ID. Only then does
/// the default store use the macOS keychain: the keychain remembers "Always
/// Allow" by code signature, and an unsigned or ad-hoc build (every
/// development build) has a new one on each rebuild, so macOS would ask again
/// for every build.
#[cfg(target_os = "macos")]
pub fn signed_by_cua() -> bool {
    use security_framework::os::macos::code_signing::{Flags, SecCode, SecRequirement};
    static SIGNED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *SIGNED.get_or_init(|| {
        let Ok(requirement) =
            format!("anchor apple generic and certificate leaf[subject.OU] = \"{CUA_TEAM_ID}\"")
                .parse::<SecRequirement>()
        else {
            return false;
        };
        SecCode::for_self(Flags::NONE)
            .and_then(|code| code.check_validity(Flags::NONE, &requirement))
            .is_ok()
    })
}

/// Whether `CUA_CREDENTIAL_STORE` asks for the direct Windows DPAPI store.
/// Never on the Local channel (see `CuaChannel::uses_login_keychain`).
fn wants_dpapi(setting: &str, channel: cua_home::channel::CuaChannel) -> bool {
    channel.uses_login_keychain()
        && cfg!(target_os = "windows")
        && setting.trim().eq_ignore_ascii_case("dpapi")
}

/// Whether the default store is the OS vault, from the `CUA_CREDENTIAL_STORE`
/// setting, the channel and whether this build is signed by Cua. Never on the
/// Local channel (not even when the setting asks for it): see
/// `CuaChannel::uses_login_keychain`.
fn wants_vault(setting: &str, channel: cua_home::channel::CuaChannel, signed: bool) -> bool {
    if !channel.uses_login_keychain() {
        return false;
    }
    match setting.trim().to_ascii_lowercase().as_str() {
        "file" | "dpapi" => false,
        "keychain" | "keyring" => cfg!(any(target_os = "macos", target_os = "windows")),
        _ => cfg!(target_os = "windows") || (cfg!(target_os = "macos") && signed),
    }
}

impl Store {
    /// `CUA_CREDENTIAL_STORE` (`file` | `keychain` | `dpapi` on Windows) or
    /// the default: the OS vault on Windows (Credential Manager with automatic
    /// Windows DPAPI fallback) and for Cua-signed macOS builds, else the file.
    pub fn from_env() -> Self {
        let setting = std::env::var("CUA_CREDENTIAL_STORE").unwrap_or_default();
        if let Some(dir) = setting.strip_prefix("test-keychain:") {
            return Store::TestKeychain(PathBuf::from(dir));
        }
        let channel = cua_home::channel::CuaChannel::current();
        if wants_dpapi(&setting, channel) {
            #[cfg(target_os = "windows")]
            return Store::Dpapi(dpapi_dir());
        }
        #[cfg(target_os = "macos")]
        let signed = signed_by_cua();
        #[cfg(not(target_os = "macos"))]
        let signed = false;
        if wants_vault(&setting, channel, signed) {
            #[cfg(any(target_os = "macos", target_os = "windows"))]
            return Store::Keyring;
        }
        Store::File(cua_home().join("credentials.json"))
    }

    /// Whether this store keeps secrets encrypted by the operating system
    /// (macOS Keychain, Windows Credential Manager / Windows DPAPI, or the
    /// test keychain stand-in), as opposed to a plaintext file.
    pub fn is_os_protected(&self) -> bool {
        !matches!(self, Store::File(_))
    }

    /// `keychain` (the OS credential vault, or its test stand-in), `dpapi`
    /// (direct Windows DPAPI store), or `file`.
    pub fn kind(&self) -> &'static str {
        match self {
            Store::File(_) => "file",
            #[cfg(any(target_os = "macos", target_os = "windows"))]
            Store::Keyring => "keychain",
            #[cfg(target_os = "windows")]
            Store::Dpapi(_) => "dpapi",
            Store::TestKeychain(_) => "keychain",
        }
    }

    /// Whether a session marker with `store == marker_store` belongs to a
    /// session this store can read. On Windows, `Store::Keyring` also reads
    /// sessions stored under `<cua_home>/dpapi/` (written via `dpapi` or
    /// automatic fallback).
    fn matches_marker(&self, marker_store: &str) -> bool {
        #[cfg(target_os = "windows")]
        if matches!(self, Store::Keyring) && marker_store == "dpapi" {
            return true;
        }
        marker_store == self.kind()
    }

    /// Where this store's session marker lives: next to a credentials file or
    /// DPAPI store directory, else under the cua home.
    pub fn marker_path(&self) -> PathBuf {
        match self {
            Store::File(p) => p
                .parent()
                .map(|d| d.join(SESSION_MARKER))
                .unwrap_or_else(|| cua_home().join(SESSION_MARKER)),
            #[cfg(any(target_os = "macos", target_os = "windows"))]
            Store::Keyring => cua_home().join(SESSION_MARKER),
            #[cfg(target_os = "windows")]
            Store::Dpapi(d) => d
                .parent()
                .map(|p| p.join(SESSION_MARKER))
                .unwrap_or_else(|| cua_home().join(SESSION_MARKER)),
            Store::TestKeychain(_) => cua_home().join(SESSION_MARKER),
        }
    }

    /// Writes the session marker for `c` (best effort: a marker that
    /// cannot be written only means the default listing skips the cloud).
    ///
    /// A credentials file is found by itself, so its store leaves the marker
    /// of a vault session, which nothing else shows, alone.
    fn mark(&self, c: &Credentials) {
        if !self.is_os_protected() && self.others_marker() {
            return;
        }
        let id = c.identity();
        let marker = SessionMarker {
            store: self.kind().into(),
            account: id.email.or(id.username),
            expires_at: c.expires_at.clone(),
        };
        if let Ok(raw) = serde_json::to_vec(&marker) {
            let _ = write_private(&self.marker_path(), &raw);
        }
    }

    /// Removes the session marker, unless another store's session wrote it.
    fn unmark(&self) {
        if !self.others_marker() {
            let _ = std::fs::remove_file(self.marker_path());
        }
    }

    fn read_marker(&self) -> Option<SessionMarker> {
        let raw = std::fs::read(self.marker_path()).ok()?;
        serde_json::from_slice(&raw).ok()
    }

    /// Whether the marker there is of a session this store cannot read: the
    /// file store and the vault of one home share the marker's path.
    fn others_marker(&self) -> bool {
        self.read_marker()
            .is_some_and(|m| !self.matches_marker(&m.store))
    }

    /// The lock file `kind` (`refresh` or `store`) shared by the processes
    /// using this store (no token material).
    fn lock_path(&self, kind: &str) -> PathBuf {
        match self {
            Store::File(p) => {
                let name = p
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "credentials".into());
                p.with_file_name(format!(".{name}.{kind}.lock"))
            }
            Store::TestKeychain(d) => d.join(format!("{kind}.lock")),
            #[cfg(any(target_os = "macos", target_os = "windows"))]
            Store::Keyring => cua_home().join(format!("auth-{kind}.lock")),
            #[cfg(target_os = "windows")]
            Store::Dpapi(d) => d
                .parent()
                .map(|p| p.join(format!("auth-{kind}.lock")))
                .unwrap_or_else(|| cua_home().join(format!("auth-{kind}.lock"))),
        }
    }

    /// Takes the lock that every change to the stored session holds. Blocks
    /// while another process (or task) changes it. Not reentrant: methods
    /// that take a `&StoreLock` run under one the caller holds.
    fn lock(&self) -> Result<StoreLock> {
        FileLock::acquire(&self.lock_path("store"), STORE_LOCK_WAIT)?
            .map(StoreLock)
            .ok_or_else(|| {
                Error::Store("another Cua process is changing the stored session; try again".into())
            })
    }

    /// Human description.
    pub fn describe(&self) -> String {
        match self {
            Store::File(p) => format!("file {}", p.display()),
            Store::TestKeychain(d) => format!("test keychain {}", d.display()),
            #[cfg(target_os = "macos")]
            Store::Keyring => format!(
                "OS credential vault (service {}, account {KEYRING_ACCOUNT})",
                keyring_service()
            ),
            #[cfg(target_os = "windows")]
            Store::Keyring => {
                if windows_vault().has_fallback_entry(keyring_service(), KEYRING_ACCOUNT) {
                    format!(
                        "OS credential vault (Windows DPAPI fallback {}, service {}, account {KEYRING_ACCOUNT})",
                        dpapi_dir().display(),
                        keyring_service()
                    )
                } else {
                    format!(
                        "OS credential vault (service {}, account {KEYRING_ACCOUNT})",
                        keyring_service()
                    )
                }
            }
            #[cfg(target_os = "windows")]
            Store::Dpapi(d) => format!("Windows DPAPI store ({})", d.display()),
        }
    }

    /// Checks, before an interactive sign-in, that the session can be
    /// saved here without a prompt this process cannot show: on macOS, from
    /// an SSH session (no window server access) the login keychain must be
    /// unlocked and an existing Cua item readable. Failing here, before the
    /// browser or device code is shown, beats failing after the user
    /// approved the sign-in. Other stores and console sessions always pass.
    pub fn check_writable(&self) -> Result<()> {
        #[cfg(target_os = "macos")]
        if matches!(self, Store::Keyring) {
            let no_window_server = !macos_keychain::has_graphic_access();
            if no_window_server || keychain_noninteractive() {
                if macos_keychain::default_keychain_unlocked() == Some(false) {
                    return Err(Error::Store(KEYCHAIN_LOCKED_HINT.into()));
                }
                // No prompt can appear here (an SSH session cannot show one;
                // a non-interactive process does not wait for one): a read
                // that needs one fails.
                if let Err(e) = vault_get(keyring_entry()?) {
                    if no_window_server && interaction_not_allowed(&e) {
                        return Err(Error::Store(KEYCHAIN_LOCKED_HINT.into()));
                    }
                    if is_prompt_refusal(&e) {
                        return Err(vault_err(e));
                    }
                }
            }
        }
        Ok(())
    }

    /// Whether this process can read the Cua items in the macOS keychain
    /// (the session and the named secrets) without a prompt, for callers
    /// that must never wait on a hidden keychain dialog (the Spaces app asks
    /// before it starts anything that reads the session). With `prompt`,
    /// macOS asks for each item that needs it. Either way, a Cua-signed
    /// build recreates each item it read that lacks the Cua access list, so
    /// later Cua builds read it without a prompt. Other stores: `NotUsed`.
    pub fn check_keychain(&self, prompt: bool) -> KeychainCheck {
        #[cfg(not(target_os = "macos"))]
        let _ = prompt;
        match self {
            #[cfg(target_os = "macos")]
            Store::Keyring => {
                let wanted = is_cua_account;
                // Moving or recreating the session item writes it again.
                let _held = match self.lock() {
                    Ok(held) => held,
                    Err(e) => {
                        let failed = macos_keychain::ItemState::Failed(e.to_string());
                        return KeychainCheck::from_items(
                            vec![(KEYRING_ACCOUNT.into(), failed)],
                            || false,
                        );
                    }
                };
                // Items still under the legacy service name move first (a
                // read that needs a prompt is not asked unless `prompt`).
                let moved = legacy_keyring_service()
                    .map(|legacy| {
                        macos_keychain::migrate_legacy(
                            macos_keychain::Keychain::Default,
                            legacy,
                            keyring_service(),
                            &wanted,
                            prompt,
                            signed_by_cua(),
                        )
                    })
                    .unwrap_or_default();
                let items = macos_keychain::check_items(
                    macos_keychain::Keychain::Default,
                    keyring_service(),
                    &wanted,
                    prompt,
                    signed_by_cua(),
                );
                let items = merge_moved(items, moved);
                KeychainCheck::from_items(items, || {
                    macos_keychain::default_keychain_unlocked() == Some(false)
                })
            }
            _ => KeychainCheck {
                state: KeychainState::NotUsed,
                items: vec![],
            },
        }
    }

    /// Starts over when the keychain cannot be read ("Sign in again"):
    /// removes the stored session without reading it, and every other Cua
    /// item this process cannot read without a prompt (a secret this build
    /// can never use without one), under the current service name and under
    /// the legacy one. Then checks again, without a prompt.
    pub fn forget_keychain(&self) -> Result<KeychainCheck> {
        let cleared = self.clear();
        #[cfg(target_os = "macos")]
        if matches!(self, Store::Keyring) {
            for service in std::iter::once(keyring_service()).chain(legacy_keyring_service()) {
                // Not `check_keychain`: that would move a readable legacy
                // item over, and this is a sign-out.
                let items = macos_keychain::check_items(
                    macos_keychain::Keychain::Default,
                    service,
                    &is_cua_account,
                    false,
                    false,
                );
                for (account, state) in items {
                    if state == macos_keychain::ItemState::NeedsAccess
                        && let Ok(entry) = keyring::Entry::new(service, &account)
                    {
                        let _ = vault_delete(entry);
                    }
                }
            }
        }
        // What the first try could not remove, the loop above may have.
        if cleared.is_err() {
            self.clear()?;
        }
        Ok(self.check_keychain(false))
    }

    /// Loads credentials (`None` when there are none). A Cua-signed macOS
    /// build that finds a newer session left by an unsigned build of this
    /// machine (`~/.cua/credentials.json`) imports it first
    /// ([`Store::load_in`]).
    pub fn load(&self) -> Result<Option<Credentials>> {
        self.load_in(self.import_home().as_deref())
    }

    /// The cua home whose file session this store takes in, if it does.
    fn import_home(&self) -> Option<PathBuf> {
        self.imports_file_session().then(cua_home)
    }

    /// Whether this store takes in the session an unsigned build kept in a
    /// file: only the default store of a Cua-signed macOS build (the
    /// keychain because of its signature, not `CUA_CREDENTIAL_STORE`),
    /// outside tests.
    fn imports_file_session(&self) -> bool {
        #[cfg(target_os = "macos")]
        {
            matches!(self, Store::Keyring)
                && std::env::var("CUA_CREDENTIAL_STORE")
                    .ok()
                    .is_none_or(|v| v.trim().is_empty())
                && !cua_home::is_test_process()
                && signed_by_cua()
        }
        #[cfg(not(target_os = "macos"))]
        {
            false
        }
    }

    /// The stored session, after taking in the one an unsigned or ad hoc
    /// build of cua left in `<import_home>/credentials.json` (such builds use
    /// the file store) when it is newer or there is none, so moving from an
    /// ad hoc build to a Developer ID one keeps you signed in. The file stays
    /// (unsigned `cua` CLIs on this machine still use it).
    ///
    /// Each sign-in in the file is considered once, by its [`session_id`]
    /// ([`KnownSessions`]). After that it only follows its own refreshes:
    /// it is never imported over another account's session, nor after a
    /// sign-out, however often the unsigned build refreshes it.
    fn load_in(&self, import_home: Option<&Path>) -> Result<Option<Credentials>> {
        let stored = self.load_stored(None)?;
        let Some(home) = import_home else {
            return Ok(stored);
        };
        if FileImport::plan(home, stored.as_ref()).is_none() {
            return Ok(stored);
        }
        let held = match self.lock() {
            Ok(held) => held,
            Err(e) => {
                tracing::warn!("could not import the sign-in from an unsigned build: {e}");
                return Ok(stored);
            }
        };
        // Again under the lock: a sign-out or sign-in may have come first.
        let stored = self.load_stored(Some(&held))?;
        let Some(import) = FileImport::plan(home, stored.as_ref()) else {
            return Ok(stored);
        };
        if import.take {
            if let Err(e) = self.save_held(&held, &import.file) {
                tracing::warn!("could not import the sign-in from an unsigned build: {e}");
                return Ok(stored);
            }
            tracing::info!(
                "imported the sign-in from an unsigned build ({}; the file stays)",
                home.join("credentials.json").display()
            );
        }
        // Signing out records it too, so a failure here loses nothing yet.
        if let Err(e) = KnownSessions::add(home, [import.id]) {
            tracing::warn!("could not record the sign-in from an unsigned build: {e}");
        }
        Ok(if import.take {
            Some(import.file)
        } else {
            stored
        })
    }

    /// Whether the unsigned build's file under `home` holds a sign-in that
    /// was not considered yet. Reads no vault (for [`may_have_session`]).
    fn has_file_session_to_import(&self, home: &Path) -> bool {
        FileImport::plan(home, None).is_some_and(|i| i.take)
    }

    /// The stored session, as it is. Reading the vault can also write it (an
    /// item moved from the legacy service, or given the Cua access list);
    /// that happens only under the lock, taken here unless `held`.
    fn load_stored(&self, held: Option<&StoreLock>) -> Result<Option<Credentials>> {
        let raw = match self {
            Store::File(p) => match read_optional_bytes(p)?.map(String::from_utf8) {
                Some(Ok(s)) => Some(s),
                Some(Err(e)) => {
                    keep_damaged(p, e.as_bytes());
                    return Err(damaged_session());
                }
                None => None,
            },
            #[cfg(target_os = "macos")]
            Store::Keyring => match vault_get(keyring_entry()?) {
                Ok(s) => {
                    if held.is_some() {
                        adopt_read(KEYRING_ACCOUNT, &s);
                    } else if adoption_due(KEYRING_ACCOUNT) {
                        return self.load_stored(Some(&self.lock()?));
                    }
                    Some(s)
                }
                Err(keyring::Error::NoEntry) => {
                    if held.is_none() {
                        return self.load_stored(Some(&self.lock()?));
                    }
                    // A recreate interrupted before its rename left the
                    // session under its staging name: take it back.
                    if macos_keychain::recover_staged(
                        macos_keychain::Keychain::Default,
                        keyring_service(),
                        KEYRING_ACCOUNT,
                    ) {
                        return self.load_stored(held);
                    }
                    // Not under the current service name: an older build may
                    // have stored it under the legacy one.
                    move_legacy_item(KEYRING_ACCOUNT)?
                }
                Err(e) => return Err(vault_err(e)),
            },
            #[cfg(target_os = "windows")]
            Store::Keyring => {
                // A session is several entries there: read while another
                // process writes it, it would be part old and part new.
                if held.is_none() {
                    return self.load_stored(Some(&self.lock()?));
                }
                match windows_vault().read(keyring_service(), KEYRING_ACCOUNT)? {
                    Some(s) => Some(s),
                    None => move_legacy_item(KEYRING_ACCOUNT)?,
                }
            }
            #[cfg(target_os = "windows")]
            Store::Dpapi(d) => {
                windows_dpapi::DpapiStore::new(d.clone(), windows_dpapi::SystemDpapi)
                    .read(keyring_service(), KEYRING_ACCOUNT)
                    .map_err(Error::Store)?
            }
            Store::TestKeychain(d) => {
                let reads = d.join("reads");
                let n: u64 = std::fs::read_to_string(&reads)
                    .ok()
                    .and_then(|s| s.trim().parse().ok())
                    .unwrap_or(0);
                std::fs::create_dir_all(d).map_err(store_err)?;
                std::fs::write(&reads, (n + 1).to_string()).map_err(store_err)?;
                read_optional(&d.join("vault.json"))?
            }
        };
        // Only a vault read writes.
        let _ = held;
        let Some(raw) = raw else {
            // Nothing stored: a stale marker (a session removed by another
            // client) goes too.
            self.unmark();
            return Ok(None);
        };
        let c: Credentials = match serde_json::from_str(&raw) {
            Ok(c) => c,
            Err(_) => {
                // Cut short or garbage: signing in again writes a good file over
                // it, so the damaged one is kept beside it (owner-only, like the
                // original) rather than lost. Not for the keychain: nothing of
                // it is copied out.
                if let Store::File(p) = self {
                    keep_damaged(p, raw.as_bytes());
                }
                return Err(damaged_session());
            }
        };
        c.expires()?;
        // Sessions stored before the marker existed get one on first read, and
        // so does a vault session whose marker another store replaced.
        if self.read_marker().is_none() || (self.is_os_protected() && self.others_marker()) {
            self.mark(&c);
        }
        Ok(Some(c))
    }

    /// Saves credentials.
    pub fn save(&self, c: &Credentials) -> Result<()> {
        self.save_held(&self.lock()?, c)
    }

    fn save_held(&self, _held: &StoreLock, c: &Credentials) -> Result<()> {
        let raw = serde_json::to_string(c).map_err(store_err)?;
        match self {
            Store::File(p) => write_private(p, raw.as_bytes()).map_err(store_err)?,
            #[cfg(target_os = "macos")]
            Store::Keyring => vault_set(KEYRING_ACCOUNT, &raw)?,
            #[cfg(target_os = "windows")]
            Store::Keyring => windows_vault().write(keyring_service(), KEYRING_ACCOUNT, &raw)?,
            #[cfg(target_os = "windows")]
            Store::Dpapi(d) => {
                windows_dpapi::DpapiStore::new(d.clone(), windows_dpapi::SystemDpapi)
                    .write(keyring_service(), KEYRING_ACCOUNT, &raw)
                    .map_err(Error::Store)?;
            }
            Store::TestKeychain(d) => {
                write_private(&d.join("vault.json"), raw.as_bytes()).map_err(store_err)?
            }
        }
        self.mark(c);
        Ok(())
    }

    /// Removes credentials; returns whether any existed. An error means they
    /// may still be stored.
    pub fn clear(&self) -> Result<bool> {
        self.remove_held(&self.lock()?, self.import_home().as_deref(), None)
    }

    /// Signs out locally: removes the session, and records it (`import_home`)
    /// so that an unsigned build's copy is not imported again. Returns
    /// whether one existed, and its credentials when they could be read. A
    /// session that cannot be read is still removed; when it cannot be
    /// removed either, that is an error and never "not signed in".
    fn sign_out_held(
        &self,
        held: &StoreLock,
        import_home: Option<&Path>,
    ) -> Result<(bool, Option<Credentials>)> {
        let read = self.load_stored(Some(held));
        let known = read.as_ref().ok().and_then(Option::as_ref);
        let existed = self.remove_held(held, import_home, known)?;
        match read {
            Ok(c) => Ok((existed || c.is_some(), c)),
            Err(e @ Error::Store(_)) if !existed => Err(e),
            Err(_) => Ok((true, None)),
        }
    }

    /// Removes the session. `known`: what it holds, when it was read.
    fn remove_held(
        &self,
        _held: &StoreLock,
        import_home: Option<&Path>,
        known: Option<&Credentials>,
    ) -> Result<bool> {
        if let Some(home) = import_home {
            // Before the removal: once the store is empty, only this record
            // keeps the unsigned build's session from coming back.
            let file = FileImport::read(home).map(|(_, id)| id);
            KnownSessions::add(home, known.and_then(session_id).into_iter().chain(file))?;
        }
        // Also before: a former session file still waiting to be moved here
        // would sign the user in again at the next start.
        remove_optional(&self.marker_path().with_file_name(LEGACY_SPACES_SESSION))?;
        let existed = self.remove_stored()?;
        self.unmark();
        Ok(existed)
    }

    fn remove_stored(&self) -> Result<bool> {
        match self {
            Store::File(p) => {
                let existed = remove_optional(p)?;
                // Signing out leaves no token behind in a damaged copy.
                remove_optional(&damaged_path(p))?;
                Ok(existed)
            }
            #[cfg(target_os = "macos")]
            Store::Keyring => {
                // First, while the item itself still says a session is
                // stored: the next read would take a staged copy back.
                let staged = drop_staged_copies(KEYRING_ACCOUNT)?;
                let existed = match vault_delete(keyring_entry()?) {
                    Ok(()) => true,
                    Err(keyring::Error::NoEntry) => false,
                    Err(e) => return Err(vault_err(e)),
                };
                // Signing out removes the item an older build left too: the
                // next read would move it back.
                Ok(drop_legacy_item(KEYRING_ACCOUNT)? || existed || staged)
            }
            #[cfg(target_os = "windows")]
            Store::Keyring => {
                let existed = windows_vault().delete(keyring_service(), KEYRING_ACCOUNT)?;
                // Signing out removes the item an older build left too: the
                // next read would move it back.
                Ok(drop_legacy_item(KEYRING_ACCOUNT)? || existed)
            }
            #[cfg(target_os = "windows")]
            Store::Dpapi(d) => {
                windows_dpapi::DpapiStore::new(d.clone(), windows_dpapi::SystemDpapi)
                    .delete(keyring_service(), KEYRING_ACCOUNT)
                    .map_err(Error::Store)
            }
            Store::TestKeychain(d) => remove_optional(&d.join("vault.json")),
        }
    }

    /// Where a named secret lives in a file-backed store: next to the
    /// credentials file.
    fn secret_path(&self, name: &str) -> Result<PathBuf> {
        if name.is_empty() || !name.bytes().all(|b| b.is_ascii_lowercase() || b == b'-') {
            return Err(Error::InvalidArgument(format!("secret name {name:?}")));
        }
        Ok(match self {
            Store::File(p) => p
                .parent()
                .map(|d| d.join(name))
                .unwrap_or_else(|| cua_home().join(name)),
            Store::TestKeychain(d) => d.join(name),
            #[cfg(any(target_os = "macos", target_os = "windows"))]
            Store::Keyring => cua_home().join(name),
            #[cfg(target_os = "windows")]
            Store::Dpapi(d) => d.join(name),
        })
    }

    /// Where a vault-backed store finds a named secret that a file-backed
    /// build of cua kept: `<cua_home>/<name>` (an unsigned or ad-hoc build
    /// on this machine uses the file store). `None` for the file store, and
    /// in a test process for the user's real cua home (a test never reads
    /// or moves the user's secrets).
    fn file_secret_to_migrate(&self, name: &str, home: &Path) -> Option<PathBuf> {
        match self {
            Store::File(_) => None,
            _ => {
                let path = home.join(name);
                // Never the store's own copy (a test vault inside the home).
                if self.secret_path(name).ok()? == path {
                    return None;
                }
                cua_home::guard_write(&path).ok()?;
                Some(path)
            }
        }
    }

    /// Whether this file store reads a named secret it lacks from the OS
    /// credential vault: only the default store of the user's real cua home
    /// (`~/.cua/credentials.json`, no `CUA_CREDENTIAL_STORE`, no temporary
    /// `CUA_HOME`) of an unsigned macOS build, outside tests.
    /// A Cua-signed build of the same cua moved the secret there; reading it
    /// back (macOS may ask once) keeps this device one device across builds,
    /// and it is never copied back into a file.
    fn reads_vault_fallback(&self) -> bool {
        let Store::File(path) = self else {
            return false;
        };
        vault_fallback_applies(
            path,
            &cua_home().join("credentials.json"),
            std::env::var("CUA_CREDENTIAL_STORE").ok().as_deref(),
            cua_home::is_test_process(),
            cua_home::is_under_real_home(path),
            cua_home::channel::CuaChannel::current(),
        ) && cfg!(target_os = "macos")
    }

    /// The store's own copy of the named secret. As in
    /// [`Store::load_stored`], a read that also writes the vault, or that
    /// could see half of a write, happens only under the lock, taken here
    /// unless `held`.
    fn read_secret_text(&self, name: &str, held: Option<&StoreLock>) -> Result<Option<String>> {
        let path = self.secret_path(name)?;
        match self {
            #[cfg(target_os = "macos")]
            Store::Keyring => {
                let account = format!("{KEYRING_ACCOUNT}.{name}");
                let read = || vault_get(VaultEntry::new(keyring_service(), &account)?);
                let found = if held.is_some() {
                    macos_keychain::read_recovering(
                        macos_keychain::Keychain::Default,
                        keyring_service(),
                        &account,
                        read,
                    )
                } else {
                    read()
                };
                match found {
                    Ok(s) => {
                        if held.is_some() {
                            adopt_read(&account, &s);
                        } else if adoption_due(&account) {
                            return self.read_secret_text(name, Some(&self.lock()?));
                        }
                        Ok(Some(s))
                    }
                    Err(keyring::Error::NoEntry) => {
                        if held.is_none() {
                            return self.read_secret_text(name, Some(&self.lock()?));
                        }
                        move_legacy_item(&account)
                    }
                    Err(e) => Err(vault_err(e)),
                }
            }
            #[cfg(target_os = "windows")]
            Store::Keyring => {
                // Several entries there, like the session.
                if held.is_none() {
                    return self.read_secret_text(name, Some(&self.lock()?));
                }
                let account = format!("{KEYRING_ACCOUNT}.{name}");
                match windows_vault().read(keyring_service(), &account)? {
                    Some(s) => Ok(Some(s)),
                    None => move_legacy_item(&account),
                }
            }
            #[cfg(target_os = "windows")]
            Store::Dpapi(d) => {
                windows_dpapi::DpapiStore::new(d.clone(), windows_dpapi::SystemDpapi)
                    .read(keyring_service(), &format!("{KEYRING_ACCOUNT}.{name}"))
                    .map_err(Error::Store)
            }
            _ => {
                // Only a vault read writes.
                let _ = held;
                read_optional(&path)
            }
        }
    }

    /// Reads the named secret from the OS credential vault for an unsigned
    /// build (see [`Store::reads_vault_fallback`]). A refusal (the user
    /// denied the keychain prompt) reads as nothing.
    fn read_vault_fallback(&self, name: &str) -> Option<String> {
        vault_fallback_when(self.reads_vault_fallback(), || {
            self.read_vault_fallback_now(name)
        })
    }

    fn read_vault_fallback_now(&self, name: &str) -> Option<String> {
        #[cfg(target_os = "macos")]
        {
            // A signed build that has not run since the service was renamed
            // has not moved the secret yet: it is still there under the
            // legacy name. This build only reads it, as it always does.
            vault_get(secret_entry(name).ok()?).ok().or_else(|| {
                let account = format!("{KEYRING_ACCOUNT}.{name}");
                let legacy = legacy_keyring_service()?;
                vault_get(VaultEntry::new(legacy, &account).ok()?).ok()
            })
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = name;
            None
        }
    }

    /// Loads the named secret (for example the client device key) from the
    /// same vault as the session: the OS credential vault, or a 0600 file
    /// next to the credentials file.
    ///
    /// Builds of cua that differ only in signing keep one secret: a vault
    /// store that lacks it moves in the file a file-backed build left in
    /// the cua home (and deletes the file), and the default file store of
    /// an unsigned macOS build that lacks it reads the vault's copy.
    pub fn load_secret(&self, name: &str) -> Result<Option<Vec<u8>>> {
        self.load_secret_in(name, &cua_home())
    }

    /// [`Store::load_secret`] with the cua home given.
    fn load_secret_in(&self, name: &str, home: &Path) -> Result<Option<Vec<u8>>> {
        let mut text = self.read_secret_text(name, None)?;
        if text.is_none() {
            text = match self.file_secret_to_migrate(name, home) {
                Some(legacy) => self.migrate_secret(name, &legacy)?,
                None => self.read_vault_fallback(name),
            };
        }
        text.map(|t| decode_secret(name, &t)).transpose()
    }

    /// The secret a file-backed build left at `legacy`, moved into this
    /// vault store, which had none a moment ago. Another process may be
    /// moving it at the same time: it is in the vault before the file goes,
    /// so the vault is looked at again (under the store lock) before the
    /// secret counts as missing. A caller that is told there is none makes
    /// a new one over it.
    fn migrate_secret(&self, name: &str, legacy: &Path) -> Result<Option<String>> {
        if read_optional(legacy)?.is_none() {
            return self.read_secret_text(name, None);
        }
        let held = self.lock()?;
        match self.read_secret_text(name, Some(&held))? {
            Some(text) => Ok(Some(text)),
            None => self.move_into_vault(&held, name, legacy),
        }
    }

    /// Moves the secret at `legacy` into this vault store, returning it.
    fn move_into_vault(
        &self,
        held: &StoreLock,
        name: &str,
        legacy: &Path,
    ) -> Result<Option<String>> {
        let Some(text) = read_optional(legacy)? else {
            return Ok(None);
        };
        // Only a readable secret moves; a broken file stays for inspection.
        decode_secret(name, &text)?;
        self.write_secret_text(held, name, text.trim())?;
        std::fs::remove_file(legacy).map_err(store_err)?;
        Ok(Some(text))
    }

    /// Another copy of the named secret this machine keeps apart from the
    /// store's own: the file a file-backed build left (for a vault store),
    /// or the vault's copy (for an unsigned macOS build's default file
    /// store). `None` when there is none or it is the one
    /// [`Store::load_secret`] returns anyway.
    pub fn load_alternate_secret(&self, name: &str) -> Result<Option<Vec<u8>>> {
        self.load_alternate_secret_in(name, &cua_home())
    }

    fn load_alternate_secret_in(&self, name: &str, home: &Path) -> Result<Option<Vec<u8>>> {
        let text = if let Some(legacy) = self.file_secret_to_migrate(name, home) {
            read_optional(&legacy)?
        } else if self.read_secret_text(name, None)?.is_some() {
            self.read_vault_fallback(name)
        } else {
            None
        };
        Ok(text.and_then(|t| decode_secret(name, &t).ok()))
    }

    /// Makes the alternate copy (see [`Store::load_alternate_secret`]) the
    /// named secret, dropping the store's own: a vault store moves the file
    /// in; a file store deletes its file so reads fall through to the
    /// vault's copy. Nothing ever moves from the vault into a file.
    pub fn adopt_alternate_secret(&self, name: &str) -> Result<()> {
        self.adopt_alternate_secret_in(name, &cua_home())
    }

    fn adopt_alternate_secret_in(&self, name: &str, home: &Path) -> Result<()> {
        if let Some(legacy) = self.file_secret_to_migrate(name, home) {
            if read_optional(&legacy)?.is_some() {
                // Replaces the store's own only once the file's is read and
                // written: a failure must not leave the store without one.
                let held = self.lock()?;
                self.move_into_vault(&held, name, &legacy)?;
            }
            return Ok(());
        }
        if self.reads_vault_fallback() && self.read_vault_fallback(name).is_some() {
            self.clear_secret(name)?;
        }
        Ok(())
    }

    /// Deletes the file copy of the named secret a file-backed build left
    /// (vault stores only; an unsigned build never deletes the vault's
    /// copy).
    pub fn drop_alternate_secret(&self, name: &str) -> Result<()> {
        if let Some(legacy) = self.file_secret_to_migrate(name, &cua_home()) {
            match std::fs::remove_file(&legacy) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(store_err(e)),
            }
        }
        Ok(())
    }

    fn write_secret_text(&self, _held: &StoreLock, name: &str, text: &str) -> Result<()> {
        let path = self.secret_path(name)?;
        match self {
            #[cfg(target_os = "macos")]
            Store::Keyring => vault_set(&format!("{KEYRING_ACCOUNT}.{name}"), text),
            #[cfg(target_os = "windows")]
            Store::Keyring => windows_vault().write(
                keyring_service(),
                &format!("{KEYRING_ACCOUNT}.{name}"),
                text,
            ),
            #[cfg(target_os = "windows")]
            Store::Dpapi(d) => {
                windows_dpapi::DpapiStore::new(d.clone(), windows_dpapi::SystemDpapi)
                    .write(
                        keyring_service(),
                        &format!("{KEYRING_ACCOUNT}.{name}"),
                        text,
                    )
                    .map_err(Error::Store)
            }
            _ => write_private(&path, text.as_bytes()).map_err(store_err),
        }
    }

    /// Saves the named secret (see [`Store::load_secret`]).
    pub fn save_secret(&self, name: &str, data: &[u8]) -> Result<()> {
        use base64::Engine as _;
        self.write_secret_text(
            &self.lock()?,
            name,
            &base64::engine::general_purpose::STANDARD.encode(data),
        )
    }

    /// Removes the named secret; returns whether it existed. A vault store
    /// also removes the file a file-backed build left, which the next
    /// [`Store::load_secret`] would move back in. (An unsigned build's file
    /// store removes only its file, never the vault's copy.)
    pub fn clear_secret(&self, name: &str) -> Result<bool> {
        self.clear_secret_in(name, &cua_home())
    }

    fn clear_secret_in(&self, name: &str, home: &Path) -> Result<bool> {
        let path = self.secret_path(name)?;
        let _held = self.lock()?;
        let left = match self.file_secret_to_migrate(name, home) {
            Some(file) => remove_optional(&file)?,
            None => false,
        };
        let existed = match self {
            #[cfg(target_os = "macos")]
            Store::Keyring => {
                let account = format!("{KEYRING_ACCOUNT}.{name}");
                // First, as in `remove_stored`.
                let staged = drop_staged_copies(&account)?;
                let existed = match vault_delete(secret_entry(name)?) {
                    Ok(()) => true,
                    Err(keyring::Error::NoEntry) => false,
                    Err(e) => return Err(store_err(e)),
                };
                drop_legacy_item(&account)? || existed || staged
            }
            #[cfg(target_os = "windows")]
            Store::Keyring => {
                let account = format!("{KEYRING_ACCOUNT}.{name}");
                let existed = windows_vault().delete(keyring_service(), &account)?;
                drop_legacy_item(&account)? || existed
            }
            #[cfg(target_os = "windows")]
            Store::Dpapi(d) => {
                windows_dpapi::DpapiStore::new(d.clone(), windows_dpapi::SystemDpapi)
                    .delete(keyring_service(), &format!("{KEYRING_ACCOUNT}.{name}"))
                    .map_err(Error::Store)?
            }
            _ => remove_optional(&path)?,
        };
        Ok(existed || left)
    }

    /// Moves the Spaces app's former `<cua_home>/spaces-session.json` into
    /// this store when the store is empty, then deletes the old file.
    /// Returns whether a session was migrated.
    pub fn migrate_legacy(&self, cua_home: &Path) -> Result<bool> {
        let legacy = cua_home.join(LEGACY_SPACES_SESSION);
        if !legacy.exists() {
            return Ok(false);
        }
        // Taken in first, if there is one: an unsigned build's newer session.
        let _ = self.load();
        let held = self.lock()?;
        // Read under the lock: another process may have migrated the file
        // while this one waited, and the user signed out since.
        let Ok(raw) = std::fs::read_to_string(&legacy) else {
            return Ok(false);
        };
        let stored = match self.load_stored(Some(&held)) {
            Ok(c) => c,
            // Unreadable is not empty: keep both for the next try.
            Err(e @ Error::Store(_)) => return Err(e),
            Err(_) => None,
        };
        if stored.is_some() {
            // The shared store wins; the old file is obsolete.
            let _ = std::fs::remove_file(&legacy);
            return Ok(false);
        }
        #[derive(Deserialize)]
        struct Legacy {
            access_token: String,
            #[serde(default)]
            refresh_token: Option<String>,
            #[serde(default)]
            id_token: Option<String>,
            expires_at: i64,
        }
        let migrated = match serde_json::from_str::<Legacy>(&raw) {
            Ok(l) => {
                let expires = chrono::DateTime::from_timestamp(l.expires_at, 0)
                    .unwrap_or_else(chrono::Utc::now);
                let c = Credentials {
                    access_token: l.access_token,
                    refresh_token: l.refresh_token,
                    expires_at: expires.to_rfc3339(),
                    token_type: bearer(),
                    scope: None,
                    id_token: l.id_token,
                };
                self.save_held(&held, &c)?;
                true
            }
            Err(_) => false,
        };
        let _ = std::fs::remove_file(&legacy);
        Ok(migrated)
    }
}

/// The sign-ins ([`session_id`]) of the unsigned build's file store that the
/// vault already considered, or that were signed out of
/// (`<home>/`[`FILE_IMPORT_MARKER`]).
#[derive(Default, Serialize, Deserialize)]
struct KnownSessions {
    sessions: Vec<String>,
}

impl KnownSessions {
    /// `Ok(None)`: a record of an earlier release, which names no sign-in
    /// (only an expiry), or a damaged one. The session in the file may be one
    /// it was written for, so the reader counts that session as known.
    fn read(home: &Path) -> Result<Option<Self>> {
        Ok(match read_optional_bytes(&home.join(FILE_IMPORT_MARKER))? {
            None => Some(Self::default()),
            Some(raw) => serde_json::from_slice(&raw).ok(),
        })
    }

    fn add(home: &Path, ids: impl IntoIterator<Item = String>) -> Result<()> {
        let read = Self::read(home)?;
        let mut changed = read.is_none();
        let mut known = read.unwrap_or_default();
        for id in ids {
            if !known.sessions.contains(&id) {
                known.sessions.push(id);
                changed = true;
            }
        }
        if changed {
            let raw = serde_json::to_vec(&known).map_err(store_err)?;
            write_private(&home.join(FILE_IMPORT_MARKER), &raw).map_err(store_err)?;
        }
        Ok(())
    }
}

/// What to do with the session in the unsigned build's file store.
struct FileImport {
    file: Credentials,
    id: String,
    /// Import it; otherwise only record that it was considered.
    take: bool,
}

impl FileImport {
    /// The file's session, when it is whole and names its sign-in. One that
    /// does not could never be told from a session already signed out of.
    fn read(home: &Path) -> Option<(Credentials, String)> {
        let raw = std::fs::read_to_string(home.join("credentials.json")).ok()?;
        let file: Credentials = serde_json::from_str(&raw).ok()?;
        file.expires().ok()?;
        let id = session_id(&file)?;
        Some((file, id))
    }

    /// `None`: nothing to do, given what the vault holds (`stored`).
    fn plan(home: &Path, stored: Option<&Credentials>) -> Option<Self> {
        let (file, id) = Self::read(home)?;
        let file_expires = file.expires().ok()?;
        let recorded = match KnownSessions::read(home) {
            Ok(Some(known)) => Some(known.sessions.contains(&id)),
            Ok(None) => None,
            Err(e) => {
                tracing::warn!("not importing the sign-in from an unsigned build: {e}");
                return None;
            }
        };
        let known = recorded.unwrap_or(true);
        let same = stored.and_then(session_id).as_ref() == Some(&id);
        let newer = stored.is_none_or(|k| k.expires().map_or(true, |e| e < file_expires));
        let take = newer && (same || !known);
        (take || recorded != Some(true)).then_some(Self { file, id, take })
    }
}

/// After a read of the vault item `account`: a Cua-signed build gives an
/// item that lacks the Cua access list that list (best effort; see
/// `macos_keychain::adopt`).
#[cfg(target_os = "macos")]
fn adopt_read(account: &str, text: &str) {
    if signed_by_cua() {
        let _ = macos_keychain::adopt(
            macos_keychain::Keychain::Default,
            keyring_service(),
            account,
            text.as_bytes(),
            true,
            true,
        );
    }
}

/// Whether [`adopt_read`] has something to do for `account`.
#[cfg(target_os = "macos")]
fn adoption_due(account: &str) -> bool {
    signed_by_cua()
        && macos_keychain::adoption_due(
            macos_keychain::Keychain::Default,
            keyring_service(),
            account,
        )
}

/// Whether a vault account is a Cua item: the session or one of its named
/// secrets (`cua-cli`, `cua-cli.<name>`).
#[cfg(target_os = "macos")]
fn is_cua_account(account: &str) -> bool {
    account == KEYRING_ACCOUNT
        || account
            .strip_prefix(KEYRING_ACCOUNT)
            .is_some_and(|r| r.starts_with('.'))
}

/// The check of the current service's items together with what became of the
/// items moved from the legacy service ([`macos_keychain::migrate_legacy`]).
/// An item moved just now is read as the new item (and says so); one that
/// could not move is listed as the old item it is, so the check says the
/// keychain needs access, and the Spaces app offers to allow it.
#[cfg(target_os = "macos")]
fn merge_moved(
    mut items: Vec<(String, macos_keychain::ItemState)>,
    moved: Vec<(String, macos_keychain::ItemState)>,
) -> Vec<(String, macos_keychain::ItemState)> {
    use macos_keychain::ItemState;
    for (account, state) in moved {
        match items.iter_mut().find(|(a, _)| *a == account) {
            Some((_, found)) => {
                if state == (ItemState::Ready { recreated: true }) {
                    *found = state;
                }
            }
            None => items.push((account, state)),
        }
    }
    items.sort_by(|a, b| a.0.cmp(&b.0));
    items
}

/// What [`Store::check_keychain`] found.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum KeychainState {
    /// The store is not the macOS keychain (a file, or another OS).
    NotUsed,
    /// Every Cua item can be read without a prompt (or there is none).
    Ready,
    /// Reading needs a macOS prompt: this build is not trusted by an item
    /// yet (an item another build wrote).
    NeedsAccess,
    /// Reading needs a macOS prompt: the login keychain is locked.
    Locked,
    /// The user denied the prompt.
    Denied,
    /// The keychain failed otherwise.
    Failed,
}

/// One Cua item in [`KeychainCheck`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct KeychainItemCheck {
    /// The item's account (`cua-cli`, `cua-cli.<secret>`).
    pub account: String,
    /// `ready`, `needs_access`, `denied` or `failed`.
    pub state: KeychainState,
    /// It was recreated with the Cua access list just now.
    pub recreated: bool,
    /// Why it failed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// The Cua items in the macOS keychain, and whether they can be read.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct KeychainCheck {
    /// The worst of the items' states (`not_used` for other stores).
    pub state: KeychainState,
    pub items: Vec<KeychainItemCheck>,
}

#[cfg(target_os = "macos")]
impl KeychainCheck {
    fn from_items(
        items: Vec<(String, macos_keychain::ItemState)>,
        locked: impl Fn() -> bool,
    ) -> Self {
        use macos_keychain::ItemState as S;
        let items: Vec<KeychainItemCheck> = items
            .into_iter()
            .map(|(account, s)| {
                let (state, recreated, error) = match s {
                    S::Ready { recreated } => (KeychainState::Ready, recreated, None),
                    S::NeedsAccess => (KeychainState::NeedsAccess, false, None),
                    S::Denied => (KeychainState::Denied, false, None),
                    S::Failed(e) => (KeychainState::Failed, false, Some(e)),
                };
                KeychainItemCheck {
                    account,
                    state,
                    recreated,
                    error,
                }
            })
            .collect();
        let rank = |s: KeychainState| match s {
            KeychainState::Failed => 3,
            KeychainState::Denied => 2,
            KeychainState::NeedsAccess | KeychainState::Locked => 1,
            KeychainState::Ready | KeychainState::NotUsed => 0,
        };
        let mut state = items
            .iter()
            .map(|i| i.state)
            .max_by_key(|s| rank(*s))
            .unwrap_or(KeychainState::Ready);
        if state == KeychainState::NeedsAccess && locked() {
            state = KeychainState::Locked;
        }
        Self { state, items }
    }
}

/// `CUA_KEYCHAIN_NONINTERACTIVE`: whether this process may show a keychain
/// prompt. A process that may not never waits on one: a read or write that
/// would need a prompt fails at once with [`KEYCHAIN_NEEDS_ACCESS`] instead
/// of waiting on a dialog nobody may see, and a call that macOS does not
/// answer within [`KEYCHAIN_TIMEOUT_ENV`] seconds (it is queued behind a
/// dialog that is already open) fails the same way.
///
/// `1` turns prompts off, `0` allows them. Unset, a process with a terminal
/// (a `cua` a person runs) stays interactive and one without (an agent, a
/// script, a pipe, a service) is non-interactive: nobody is there to answer
/// the dialog, and the call used to wait on it for ever. The Cua Spaces app
/// sets it for itself and the daemon it starts (the one interactive read is
/// its explicit `cua auth keychain --prompt`).
pub const KEYCHAIN_NONINTERACTIVE_ENV: &str = "CUA_KEYCHAIN_NONINTERACTIVE";

/// Seconds a non-interactive keychain call may take before it counts as
/// blocked (default 5; a call that is not blocked takes milliseconds).
pub const KEYCHAIN_TIMEOUT_ENV: &str = "CUA_KEYCHAIN_TIMEOUT_SECS";

/// Why a non-interactive keychain call failed: it needs a prompt this
/// process does not show, or macOS did not answer (a dialog is already open).
pub const KEYCHAIN_NEEDS_ACCESS: &str = "the macOS keychain needs your permission to read the Cua \
     sign-in (needs access), and this process does not wait for a prompt (it has no terminal, \
     or CUA_KEYCHAIN_NONINTERACTIVE is on). At the Mac: answer the keychain dialog if one is \
     open, or run `cua auth keychain --prompt` in a terminal (or open Cua Spaces and click \
     Allow access) and choose Always Allow. Scripts and agents can keep the session in a file \
     instead: sign in again with CUA_CREDENTIAL_STORE=file and keep it set";

/// Whether this process may not show keychain prompts
/// ([`KEYCHAIN_NONINTERACTIVE_ENV`]).
pub fn keychain_noninteractive() -> bool {
    noninteractive_from(
        std::env::var(KEYCHAIN_NONINTERACTIVE_ENV).ok().as_deref(),
        has_terminal(),
    )
}

/// The decision of [`keychain_noninteractive`]: an explicit setting wins,
/// else a process is non-interactive when it has no terminal.
fn noninteractive_from(setting: Option<&str>, has_terminal: bool) -> bool {
    match setting.map(str::trim).filter(|s| !s.is_empty()) {
        Some(v) => truthy(v),
        None => !has_terminal,
    }
}

/// Whether a person may be at this process: any of its standard streams is
/// a terminal.
fn has_terminal() -> bool {
    use std::io::IsTerminal;
    std::io::stdin().is_terminal()
        || std::io::stdout().is_terminal()
        || std::io::stderr().is_terminal()
}

fn truthy(v: &str) -> bool {
    matches!(
        v.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "on"
    )
}

/// A keychain call that did not answer in time.
#[cfg(any(target_os = "macos", test))]
#[derive(Debug)]
struct KeychainBlocked;

#[cfg(any(target_os = "macos", test))]
impl std::fmt::Display for KeychainBlocked {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the macOS keychain did not answer (a dialog may be waiting for you)")
    }
}

#[cfg(any(target_os = "macos", test))]
impl std::error::Error for KeychainBlocked {}

/// How long a non-interactive keychain call may take.
#[cfg(target_os = "macos")]
fn keychain_deadline() -> Duration {
    let secs = std::env::var(KEYCHAIN_TIMEOUT_ENV)
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|s| *s > 0)
        .unwrap_or(5);
    Duration::from_secs(secs)
}

/// Runs `f` on its own thread and gives up on it after `deadline`: the
/// keychain call it makes cannot be cancelled, so a call that never returns
/// (macOS holds it behind an open dialog) is left to end with the process.
#[cfg(any(target_os = "macos", test))]
fn run_with_deadline<T: Send + 'static>(
    deadline: Duration,
    f: impl FnOnce() -> T + Send + 'static,
) -> Result<T, KeychainBlocked> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .name("cua-keychain".into())
        .spawn(move || {
            let _ = tx.send(f());
        })
        .map_err(|_| KeychainBlocked)?;
    rx.recv_timeout(deadline).map_err(|_| KeychainBlocked)
}

/// After one blocked call, later ones fail at once for this long, so a
/// command that reads the keychain several times waits once.
#[cfg(any(target_os = "macos", test))]
const BLOCKED_COOLDOWN: Duration = Duration::from_secs(30);

/// When a blocked call's cooldown ends.
#[cfg(any(target_os = "macos", test))]
type Cooldown = std::sync::Mutex<Option<std::time::Instant>>;

#[cfg(target_os = "macos")]
static BLOCKED_UNTIL: Cooldown = std::sync::Mutex::new(None);

/// Runs `f` with a deadline unless the last call was blocked less than
/// [`BLOCKED_COOLDOWN`] ago. `blocked` is the error for a call that did not
/// answer.
#[cfg(any(target_os = "macos", test))]
fn guarded<T: Send + 'static, E: Send + 'static>(
    cooldown: &Cooldown,
    deadline: Duration,
    f: impl FnOnce() -> Result<T, E> + Send + 'static,
    blocked: impl FnOnce() -> E,
) -> Result<T, E> {
    let in_cooldown = cooldown
        .lock()
        .ok()
        .and_then(|g| *g)
        .is_some_and(|t| t > std::time::Instant::now());
    if in_cooldown {
        return Err(blocked());
    }
    match run_with_deadline(deadline, f) {
        Ok(r) => r,
        Err(KeychainBlocked) => {
            if let Ok(mut g) = cooldown.lock() {
                *g = Some(std::time::Instant::now() + BLOCKED_COOLDOWN);
            }
            Err(blocked())
        }
    }
}

/// One keychain call of a non-interactive process: prompts off and a
/// deadline, so it fails instead of waiting. An interactive process just
/// calls `f`.
#[cfg(target_os = "macos")]
fn keychain_call<T: Send + 'static, E: Send + 'static>(
    f: impl FnOnce() -> Result<T, E> + Send + 'static,
    blocked: impl FnOnce() -> E,
) -> Result<T, E> {
    if !keychain_noninteractive() {
        return f();
    }
    // Held by the call and not by this wait for it: what is left of a call
    // given up on must not prompt either.
    let quiet = move || {
        let _quiet = macos_keychain::Quiet::new();
        f()
    };
    guarded(&BLOCKED_UNTIL, keychain_deadline(), quiet, blocked)
}

#[cfg(target_os = "macos")]
fn blocked_vault_error() -> keyring::Error {
    keyring::Error::NoStorageAccess(Box::new(KeychainBlocked))
}

#[cfg(target_os = "macos")]
fn vault_get(entry: VaultEntry) -> keyring::Result<String> {
    keychain_call(move || entry.get_password(), blocked_vault_error)
}

#[cfg(target_os = "macos")]
fn vault_delete(entry: VaultEntry) -> keyring::Result<()> {
    keychain_call(move || entry.delete_credential(), blocked_vault_error)
}

/// Whether a vault failure is macOS refusing to ask (a prompt this process
/// does not show) or not answering (a dialog is already open).
#[cfg(target_os = "macos")]
fn is_prompt_refusal(e: &keyring::Error) -> bool {
    let blocked = match e {
        keyring::Error::PlatformFailure(inner) | keyring::Error::NoStorageAccess(inner) => {
            inner.downcast_ref::<KeychainBlocked>().is_some()
        }
        _ => false,
    };
    blocked || interaction_not_allowed(e) || auth_failed(e)
}

/// A vault read's failure; one that needed a prompt this process may not
/// show says so.
#[cfg(target_os = "macos")]
fn vault_err(e: keyring::Error) -> Error {
    if keychain_noninteractive() && is_prompt_refusal(&e) {
        return Error::Store(KEYCHAIN_NEEDS_ACCESS.into());
    }
    store_err(e)
}

/// `errSecAuthFailed`, which a prompt-less read of an untrusted item gives.
#[cfg(target_os = "macos")]
fn auth_failed(e: &keyring::Error) -> bool {
    match e {
        keyring::Error::PlatformFailure(inner) | keyring::Error::NoStorageAccess(inner) => inner
            .downcast_ref::<security_framework::base::Error>()
            .is_some_and(|e| e.code() == -25293),
        _ => false,
    }
}

/// Writes the OS vault item `account` (service [`keyring_service`]). On
/// macOS the item trusts every Cua executable of this machine, so the app,
/// the daemon and the CLI share it without a keychain prompt (see
/// `macos_keychain`).
#[cfg(target_os = "macos")]
fn vault_set(account: &str, text: &str) -> Result<()> {
    vault_set_in(keyring_service(), account, text)
}

/// [`vault_set`] under another service name.
#[cfg(target_os = "macos")]
fn vault_set_in(service: &str, account: &str, text: &str) -> Result<()> {
    let (service, account, text) = (
        service.to_string(),
        account.to_string(),
        text.as_bytes().to_vec(),
    );
    keychain_call(
        move || macos_keychain::set_generic_password(&service, &account, &text),
        || macos_keychain::Status(macos_keychain::ERR_SEC_INTERACTION_NOT_ALLOWED),
    )
    .map_err(|e| {
        if e.0 == macos_keychain::ERR_SEC_INTERACTION_NOT_ALLOWED && keychain_noninteractive() {
            Error::Store(KEYCHAIN_NEEDS_ACCESS.into())
        } else if e.0 == macos_keychain::ERR_SEC_INTERACTION_NOT_ALLOWED {
            Error::Store(format!("{e}: {KEYCHAIN_LOCKED_HINT}"))
        } else {
            store_err(e)
        }
    })
}

/// macOS stores each item whole.
#[cfg(target_os = "macos")]
type VaultEntry = keyring::Entry;

#[cfg(target_os = "windows")]
fn dpapi_dir() -> PathBuf {
    cua_home().join(windows_dpapi::DPAPI_DIR_NAME)
}

#[cfg(target_os = "windows")]
struct WinSlots<'a>(&'a str);

#[cfg(target_os = "windows")]
impl chunked::Slots for WinSlots<'_> {
    type Err = keyring::Error;
    fn read(&self, name: &str) -> keyring::Result<Option<String>> {
        match keyring::Entry::new(self.0, name)?.get_password() {
            Ok(s) => Ok(Some(s)),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(e) => Err(e),
        }
    }
    fn write(&self, name: &str, value: &str) -> keyring::Result<()> {
        keyring::Entry::new(self.0, name)?.set_password(value)
    }
    fn remove(&self, name: &str) -> keyring::Result<()> {
        match keyring::Entry::new(self.0, name)?.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(e) => Err(e),
        }
    }
}

/// Windows Credential Manager (chunked past the 2,560-byte entry cap) as the
/// primary tier of [`windows_vault`].
#[cfg(target_os = "windows")]
struct CredManPrimary;

#[cfg(target_os = "windows")]
impl windows_dpapi::PrimaryVault for CredManPrimary {
    type Err = keyring::Error;

    fn read(&self, service: &str, account: &str) -> keyring::Result<Option<String>> {
        chunked::get(&WinSlots(service), account)
    }

    fn write(&self, service: &str, account: &str, text: &str) -> keyring::Result<()> {
        chunked::set(&WinSlots(service), account, text)
    }

    fn delete(&self, service: &str, account: &str) -> keyring::Result<bool> {
        chunked::delete(&WinSlots(service), account)
    }

    fn win32_code(&self, err: &keyring::Error) -> Option<u32> {
        windows_dpapi::parse_win32_error_code(&err.to_string())
    }
}

/// The Windows OS-protected vault: Credential Manager with automatic fallback
/// to current-user DPAPI blobs under `<cua_home>/dpapi/` when Credential
/// Manager refuses a write (such as Win32 error 8, `ERROR_NOT_ENOUGH_MEMORY`).
#[cfg(target_os = "windows")]
fn windows_vault() -> windows_dpapi::FallbackVault<CredManPrimary, windows_dpapi::SystemDpapi> {
    windows_dpapi::FallbackVault::new(
        CredManPrimary,
        windows_dpapi::DpapiStore::new(dpapi_dir(), windows_dpapi::SystemDpapi),
    )
}

/// Whether a keychain error is macOS refusing to show a prompt
/// (`errSecInteractionNotAllowed`).
#[cfg(target_os = "macos")]
fn interaction_not_allowed(e: &keyring::Error) -> bool {
    match e {
        keyring::Error::PlatformFailure(inner) | keyring::Error::NoStorageAccess(inner) => inner
            .downcast_ref::<security_framework::base::Error>()
            .is_some_and(|e| e.code() == macos_keychain::ERR_SEC_INTERACTION_NOT_ALLOWED),
        _ => false,
    }
}

#[cfg(target_os = "macos")]
fn keyring_entry() -> Result<VaultEntry> {
    VaultEntry::new(keyring_service(), KEYRING_ACCOUNT).map_err(store_err)
}

/// The OS credential vault as a [`legacy_vault::Vault`]: every call goes
/// through the same prompt-less, deadline-bound paths as an ordinary read or
/// write.
#[cfg(any(target_os = "macos", target_os = "windows"))]
struct NativeVault;

#[cfg(target_os = "macos")]
impl legacy_vault::Vault for NativeVault {
    type Err = Error;

    fn read(&self, service: &str, account: &str) -> Result<Option<String>> {
        match vault_get(VaultEntry::new(service, account).map_err(store_err)?) {
            Ok(s) => Ok(Some(s)),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(e) => Err(vault_err(e)),
        }
    }

    fn write(&self, service: &str, account: &str, text: &str) -> Result<()> {
        vault_set_in(service, account, text)
    }

    fn delete(&self, service: &str, account: &str) -> Result<()> {
        match vault_delete(VaultEntry::new(service, account).map_err(store_err)?) {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(e) => Err(store_err(e)),
        }
    }
}

#[cfg(target_os = "windows")]
impl legacy_vault::Vault for NativeVault {
    type Err = Error;

    fn read(&self, service: &str, account: &str) -> Result<Option<String>> {
        windows_vault().read(service, account)
    }

    fn write(&self, service: &str, account: &str, text: &str) -> Result<()> {
        windows_vault().write(service, account, text)
    }

    fn delete(&self, service: &str, account: &str) -> Result<()> {
        windows_vault().delete(service, account).map(|_| ())
    }
}

/// Moves the vault item `account` from the legacy service to the current
/// one (see [`legacy_vault`]) and returns its text; `None` when there is no
/// legacy item. A legacy item that needs a prompt this process may not show
/// stays as it is and fails with the usual hint ([`KEYCHAIN_NEEDS_ACCESS`]).
#[cfg(any(target_os = "macos", target_os = "windows"))]
fn move_legacy_item(account: &str) -> Result<Option<String>> {
    // The Local channel has no legacy items: nothing to move.
    let Some(legacy) = legacy_keyring_service() else {
        return Ok(None);
    };
    // A legacy recreate interrupted before its rename left the item under its
    // staging name: take it back first.
    #[cfg(target_os = "macos")]
    let _ = macos_keychain::recover_staged(macos_keychain::Keychain::Default, legacy, account);
    match legacy_vault::move_item(&NativeVault, legacy, keyring_service(), account) {
        Ok(text) => Ok(text),
        Err(legacy_vault::Failure::Read(e) | legacy_vault::Failure::Write(e)) => Err(e),
        Err(legacy_vault::Failure::Unverified) => Err(Error::Store(
            "could not move the Cua sign-in to its new vault item; the old item was kept".into(),
        )),
    }
}

/// Deletes the staged copies of `account` that interrupted recreates left,
/// under the current and the legacy service; whether there were any. Signing
/// out and clearing a secret call this: a later read would take a copy back.
#[cfg(target_os = "macos")]
fn drop_staged_copies(account: &str) -> Result<bool> {
    let mut staged = false;
    for service in std::iter::once(keyring_service()).chain(legacy_keyring_service()) {
        let account = account.to_string();
        staged |= keychain_call(
            move || {
                macos_keychain::drop_staged(macos_keychain::Keychain::Default, service, &account)
            },
            || macos_keychain::Status(macos_keychain::ERR_SEC_INTERACTION_NOT_ALLOWED),
        )
        .map_err(store_err)?;
    }
    Ok(staged)
}

/// Deletes the legacy vault item `account` if there is one; whether there
/// was. Sign-out calls this next to deleting the current item. It never asks
/// for a password because of an item nobody uses any more: one it may not
/// delete without a prompt is an error, as the item is still there.
#[cfg(any(target_os = "macos", target_os = "windows"))]
fn drop_legacy_item(account: &str) -> Result<bool> {
    // The Local channel has none.
    let Some(legacy) = legacy_keyring_service() else {
        return Ok(false);
    };
    #[cfg(target_os = "macos")]
    {
        let _quiet = macos_keychain::Quiet::new();
        match vault_delete(VaultEntry::new(legacy, account).map_err(store_err)?) {
            Ok(()) => Ok(true),
            Err(keyring::Error::NoEntry) => Ok(false),
            Err(e) => Err(vault_err(e)),
        }
    }
    #[cfg(target_os = "windows")]
    {
        windows_vault().delete(legacy, account)
    }
}

/// Whether a file store at `path` reads missing secrets from the OS
/// credential vault: the default store of the real cua home, with no
/// `CUA_CREDENTIAL_STORE` choice, outside tests.
fn vault_fallback_applies(
    path: &Path,
    default_path: &Path,
    setting: Option<&str>,
    test_process: bool,
    under_real_home: bool,
    channel: cua_home::channel::CuaChannel,
) -> bool {
    // The Local channel never reads the login Keychain (see `wants_vault`).
    channel.uses_login_keychain()
        && !test_process
        && under_real_home
        && setting.is_none_or(|s| s.trim().is_empty())
        && path == default_path
}

/// `read` (the vault) only when the fallback `applies`; else nothing, and the
/// vault is never touched.
fn vault_fallback_when(applies: bool, read: impl FnOnce() -> Option<String>) -> Option<String> {
    if applies { read() } else { None }
}

/// The error for a stored session that cannot be parsed.
fn damaged_session() -> Error {
    Error::Unauthenticated("stored Cua credentials are invalid; log in again".into())
}

fn read_optional(path: &Path) -> Result<Option<String>> {
    read_optional_bytes(path)?
        .map(|b| String::from_utf8(b).map_err(|e| store_err(e.utf8_error())))
        .transpose()
}

fn read_optional_bytes(path: &Path) -> Result<Option<Vec<u8>>> {
    let mut f = match std::fs::File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(store_err(e)),
    };
    make_private(&f);
    let mut data = Vec::new();
    std::io::Read::read_to_end(&mut f, &mut data).map_err(store_err)?;
    Ok(Some(data))
}

/// Takes other users' access to a file of the store away, when an older
/// version, a backup or a copy left it with some. Best effort: the file may
/// be on a read-only mount.
fn make_private(f: &std::fs::File) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        if let Ok(m) = f.metadata()
            && m.is_file()
            && m.permissions().mode() & 0o077 != 0
        {
            let _ = f.set_permissions(std::fs::Permissions::from_mode(0o600));
        }
    }
    #[cfg(not(unix))]
    let _ = f;
}

/// Removes a file; whether there was one.
fn remove_optional(path: &Path) -> Result<bool> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(store_err(e)),
    }
}

fn decode_secret(name: &str, text: &str) -> Result<Vec<u8>> {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD
        .decode(text.trim())
        .map_err(|_| Error::Unauthenticated(format!("stored secret {name} is invalid")))
}

#[cfg(target_os = "macos")]
fn secret_entry(name: &str) -> Result<VaultEntry> {
    VaultEntry::new(keyring_service(), &format!("{KEYRING_ACCOUNT}.{name}")).map_err(store_err)
}

/// Where a damaged credentials file is kept.
fn damaged_path(p: &Path) -> PathBuf {
    let mut name = p.file_name().unwrap_or_default().to_os_string();
    name.push(".damaged");
    p.with_file_name(name)
}

/// Keeps a damaged credentials file as `<name>.damaged`, owner-only, until
/// the next sign-out. Best effort: a copy that cannot be written is not an
/// error (the caller is already reporting the damage).
fn keep_damaged(p: &Path, data: &[u8]) {
    let _ = write_private(&damaged_path(p), data);
}

/// Writes a file readable only by the owner (0600 on Unix), atomically.
fn write_private(p: &Path, data: &[u8]) -> std::io::Result<()> {
    // A test must never write credentials into the real ~/.cua.
    cua_home::guard_write(p)?;
    cua_home::write_private(p, data)
}

// ------------------------------------------------------------------- OIDC

/// The issuer's endpoints.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Discovery {
    /// Token endpoint.
    pub token_endpoint: String,
    /// Authorization endpoint (browser sign-in).
    pub authorization_endpoint: Option<String>,
    /// Device authorization endpoint.
    pub device_authorization_endpoint: Option<String>,
    /// Revocation endpoint.
    pub revocation_endpoint: Option<String>,
}

impl Discovery {
    /// From the discovery document `v` fetched from `issuer`.
    fn parse(issuer: &str, v: &serde_json::Value) -> Result<Self> {
        // OpenID Connect Discovery 4.3. A test issuer on this computer may be
        // reached under another name than its own.
        if issuer.starts_with("https:")
            && v["issuer"]
                .as_str()
                .is_some_and(|i| i.trim_end_matches('/') != issuer)
        {
            return Err(Error::Http(
                "the OIDC discovery document is another issuer's".into(),
            ));
        }
        let s = |k: &str| match v[k].as_str() {
            Some(u) if !is_secure_url(u) => Err(Error::Http(format!(
                "the OIDC issuer returned a {k} that is not an https URL"
            ))),
            u => Ok(u.map(str::to_string)),
        };
        Ok(Discovery {
            token_endpoint: s("token_endpoint")?.ok_or_else(incomplete)?,
            authorization_endpoint: s("authorization_endpoint")?,
            device_authorization_endpoint: s("device_authorization_endpoint")?,
            revocation_endpoint: s("revocation_endpoint")?,
        })
    }
}

/// OIDC client settings.
#[derive(Clone, Debug)]
pub struct Oidc {
    /// Issuer URL (no trailing slash).
    pub issuer: String,
    /// Public client id.
    pub client_id: String,
    /// Requested scope.
    pub scope: String,
}

fn ensure_crypto_provider() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
}

impl Oidc {
    /// Explicit issuer and client.
    pub fn new(issuer: impl Into<String>, client_id: impl Into<String>) -> Self {
        ensure_crypto_provider();
        Self {
            issuer: issuer.into().trim_end_matches('/').to_string(),
            client_id: client_id.into(),
            scope: DEFAULT_SCOPE.into(),
        }
    }

    /// From `CUA_OIDC_ISSUER` (else the `CUA_ENV` issuer) and
    /// `CUA_OIDC_CLIENT_ID` (else `cua-cli`).
    pub fn from_env() -> Self {
        let get = |k: &str, d: &str| {
            std::env::var(k)
                .ok()
                .filter(|v| !v.trim().is_empty())
                .unwrap_or_else(|| d.to_string())
        };
        Self::new(
            cua_home::env::oidc_issuer(),
            get("CUA_OIDC_CLIENT_ID", DEFAULT_CLIENT_ID),
        )
    }

    /// The shared client, asked for per request: most sessions only read the
    /// stored credentials, and a client reads the OS roots (F53).
    async fn http(&self, url: &str) -> Result<reqwest::Client> {
        let shape = http::Shape {
            connect_timeout: Duration::from_secs(15),
            timeout: Duration::from_secs(60),
            user_agent: Some(concat!("cua-auth/", env!("CARGO_PKG_VERSION"))),
        };
        http::shared_for(shape, url).await
    }

    async fn form(&self, url: &str, form: &[(&str, &str)]) -> Result<(u16, serde_json::Value)> {
        let r = self
            .http(url)
            .await?
            .post(url)
            .header("accept", "application/json")
            .form(form)
            .send()
            .await
            .map_err(net_err)?;
        let status = r.status();
        if status.is_redirection() {
            return Err(Error::Http(format!(
                "the sign-in service answered with a redirect (HTTP {}), which is not followed",
                status.as_u16()
            )));
        }
        // An answer that is not JSON is some proxy's page: its text says
        // nothing about the grant and stays out of errors and logs.
        let v = serde_json::from_slice(&answer(r).await?).unwrap_or_default();
        Ok((status.as_u16(), v))
    }

    /// Fetches the discovery document. The issuer and every endpoint it names
    /// must be HTTPS, or HTTP on this computer: tokens are sent there, or the
    /// person's browser is.
    pub async fn discover(&self) -> Result<Discovery> {
        if !is_secure_url(&self.issuer) {
            return Err(Error::InvalidArgument(
                "the OIDC issuer must be an https URL (or http on this computer)".into(),
            ));
        }
        let url = format!("{}/.well-known/openid-configuration", self.issuer);
        let r = self
            .http(&url)
            .await?
            .get(&url)
            .send()
            .await
            .map_err(net_err)?;
        if !r.status().is_success() {
            return Err(Error::Http(format!(
                "OIDC discovery failed (HTTP {})",
                r.status().as_u16()
            )));
        }
        let v: serde_json::Value = serde_json::from_slice(&answer(r).await?).map_err(http_err)?;
        Discovery::parse(&self.issuer, &v)
    }

    /// Exchanges the refresh token.
    pub async fn refresh(&self, c: &Credentials) -> Result<Credentials> {
        let Some(rt) = &c.refresh_token else {
            return Err(cannot_refresh());
        };
        let d = self.discover().await?;
        let (status, v) = self
            .form(
                &d.token_endpoint,
                &[
                    ("grant_type", "refresh_token"),
                    ("refresh_token", rt),
                    ("client_id", &self.client_id),
                ],
            )
            .await?;
        if status != 200 {
            // Only a refusal of the grant itself (`invalid_grant`) means the
            // session is dead. A 401 is about the client (RFC 6749, 5.2) or
            // from a proxy. That, throttling, timeouts and other 4xx or 5xx
            // answers say nothing about it and must never sign the user out.
            let dead = matches!(status, 400 | 401) && v["error"] == "invalid_grant";
            return Err(if dead {
                Error::Unauthenticated(describe(
                    &v,
                    "your session expired; run 'cua auth login' again",
                ))
            } else {
                Error::Http(describe(
                    &v,
                    &format!("the sign-in service answered HTTP {status}"),
                ))
            });
        }
        let mut n = Credentials::from_token_response(&v)?;
        if n.refresh_token.is_none() {
            n.refresh_token = c.refresh_token.clone();
        }
        if n.id_token.is_none() {
            n.id_token = c.id_token.clone();
        }
        if n.scope.is_none() {
            // RFC 6749, 5.1: left out when it did not change.
            n.scope = c.scope.clone();
        }
        Ok(n)
    }

    /// Revokes the session at the issuer; `Ok(false)` when unsupported.
    pub async fn revoke(&self, c: &Credentials) -> Result<bool> {
        let d = self.discover().await?;
        let Some(url) = d.revocation_endpoint else {
            return Ok(false);
        };
        let token = c.refresh_token.as_deref().unwrap_or(&c.access_token);
        let (status, _) = self
            .form(&url, &[("token", token), ("client_id", &self.client_id)])
            .await?;
        Ok((200..300).contains(&status))
    }
}

fn incomplete() -> Error {
    Error::Http("the OIDC issuer returned an incomplete discovery document".into())
}

/// Whether tokens, or the person's browser, may be sent to `url`: HTTPS, or
/// HTTP that never leaves this computer.
fn is_secure_url(url: &str) -> bool {
    url::Url::parse(url).is_ok_and(|u| {
        u.has_host() && (u.scheme() == "https" || (u.scheme() == "http" && is_local(&u)))
    })
}

/// Whether `url` is on this computer.
fn is_local(url: &url::Url) -> bool {
    match url.host() {
        Some(url::Host::Domain(d)) => d == "localhost",
        Some(url::Host::Ipv4(a)) => a.is_loopback(),
        Some(url::Host::Ipv6(a)) => a.is_loopback(),
        None => false,
    }
}

/// The body of an identity provider's answer, up to [`MAX_ANSWER_BYTES`].
async fn answer(mut r: reqwest::Response) -> Result<Vec<u8>> {
    let mut body = Vec::new();
    // A connection lost half way through an answer is as good as none.
    while let Some(chunk) = r
        .chunk()
        .await
        .map_err(|e| Error::Http(format!("{UNREACHABLE}: {e}")))?
    {
        if body.len() + chunk.len() > MAX_ANSWER_BYTES {
            return Err(Error::Http(
                "the sign-in service's answer is too large".into(),
            ));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

fn describe(v: &serde_json::Value, fallback: &str) -> String {
    v["error_description"]
        .as_str()
        .or_else(|| v["error"].as_str())
        .map(printable)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| fallback.to_string())
}

/// The provider's words as one short line for a terminal or a log.
fn printable(s: &str) -> String {
    s.chars().filter(|c| !c.is_control()).take(500).collect()
}

// ------------------------------------------------------------------ login

/// How to sign in.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Flow {
    /// Browser + PKCE when the provider accepts the loopback redirect, else
    /// the device flow.
    #[default]
    Auto,
    /// Browser + PKCE only (an error when unavailable).
    Browser,
    /// Device code.
    Device,
}

impl Flow {
    /// `auto`, `browser` (`pkce`), `device`.
    pub fn parse(s: &str) -> Result<Self> {
        match s.trim() {
            "" | "auto" => Ok(Flow::Auto),
            "browser" | "pkce" => Ok(Flow::Browser),
            "device" | "remote" => Ok(Flow::Device),
            other => Err(Error::InvalidArgument(format!(
                "unknown login flow {other:?} (auto, browser or device)"
            ))),
        }
    }
}

/// Which flow a login is using.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Method {
    /// Open `url` in a browser on this machine; the loopback redirect
    /// finishes the sign-in.
    Browser,
    /// Open `url` on any device and enter `user_code`.
    Device,
}

enum Pending {
    Pkce {
        listener: tokio::net::TcpListener,
        verifier: String,
        state: String,
        redirect: String,
    },
    Device {
        device_code: String,
        interval: u64,
        expires_in: u64,
    },
}

/// A started sign-in: show `url` (and `user_code`) to the user, then await
/// [`PendingLogin::complete`].
pub struct PendingLogin {
    /// Flow in use.
    pub method: Method,
    /// The URL to open.
    pub url: String,
    /// Device flow: the code to enter.
    pub user_code: Option<String>,
    /// Why the flow differs from the one asked for (fallback), if it does.
    pub note: Option<String>,
    /// Browser flow: where the callback page tells the person to go back to.
    /// Starts from [`ReturnTo::from_env`].
    pub return_to: Option<ReturnTo>,
    oidc: Oidc,
    token_endpoint: String,
    pending: Pending,
    cancel: LoginCanceller,
}

/// Stops a started sign-in from anywhere ([`PendingLogin::canceller`]): a
/// browser sign-in closes its loopback listener at once (no stale listener
/// keeps the port or signs in later), a device-code sign-in stops polling.
/// The wait then ends with an error that starts with [`LOGIN_STOPPED`].
#[derive(Clone, Debug, Default)]
pub struct LoginCanceller(Arc<LoginCancel>);

#[derive(Debug, Default)]
struct LoginCancel {
    stopped: std::sync::atomic::AtomicBool,
    notify: tokio::sync::Notify,
}

impl LoginCanceller {
    /// Stops the sign-in (once; later calls do nothing).
    pub fn cancel(&self) {
        self.0
            .stopped
            .store(true, std::sync::atomic::Ordering::SeqCst);
        self.0.notify.notify_waiters();
    }

    /// Whether [`cancel`](Self::cancel) was called.
    pub fn is_cancelled(&self) -> bool {
        self.0.stopped.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Resolves once cancelled (at once when it already was).
    async fn cancelled(&self) {
        loop {
            let notified = self.0.notify.notified();
            tokio::pin!(notified);
            // Registered before the check, so a cancel in between is seen.
            let _ = notified.as_mut().enable();
            if self.is_cancelled() {
                return;
            }
            notified.await;
        }
    }
}

fn b64url(bytes: &[u8]) -> String {
    use base64::Engine;
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

fn random_token(n: usize) -> String {
    use rand::RngCore;
    let mut b = vec![0u8; n];
    rand::rng().fill_bytes(&mut b);
    b64url(&b)
}

/// RFC 7636 S256 challenge for `verifier`.
pub fn pkce_challenge(verifier: &str) -> String {
    use sha2::Digest;
    b64url(&sha2::Sha256::digest(verifier.as_bytes()))
}

/// Starts a sign-in.
pub async fn begin_login(oidc: &Oidc, flow: Flow) -> Result<PendingLogin> {
    let d = oidc.discover().await?;
    if flow != Flow::Device {
        match begin_pkce(oidc, &d).await {
            Ok(p) => return Ok(p),
            Err(why) if flow == Flow::Auto => {
                let mut p = begin_device(oidc, &d).await?;
                p.note = Some(why);
                return Ok(p);
            }
            Err(why) => {
                return Err(Error::Unsupported(format!(
                    "browser sign-in is unavailable: {why}"
                )));
            }
        }
    }
    begin_device(oidc, &d).await
}

/// Browser sign-in, or `Err(reason)` when the provider will not accept it.
async fn begin_pkce(oidc: &Oidc, d: &Discovery) -> Result<PendingLogin, String> {
    let auth_ep = d
        .authorization_endpoint
        .clone()
        .ok_or("the issuer has no authorization endpoint")?;
    let port: u16 = std::env::var("CUA_OIDC_REDIRECT_PORT")
        .ok()
        .and_then(|p| p.parse().ok())
        .unwrap_or(0);
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", port))
        .await
        .map_err(|e| format!("cannot listen on 127.0.0.1 for the sign-in redirect: {e}"))?;
    let port = listener.local_addr().map_err(|e| e.to_string())?.port();
    let redirect = format!("http://127.0.0.1:{port}/callback");
    let verifier = random_token(48);
    let state = random_token(24);
    let mut url = url::Url::parse(&auth_ep).map_err(|e| format!("authorization endpoint: {e}"))?;
    url.query_pairs_mut()
        .append_pair("response_type", "code")
        .append_pair("client_id", &oidc.client_id)
        .append_pair("redirect_uri", &redirect)
        .append_pair("scope", &oidc.scope)
        .append_pair("state", &state)
        .append_pair("code_challenge", &pkce_challenge(&verifier))
        .append_pair("code_challenge_method", "S256");
    let url = url.to_string();
    // Preflight: an unregistered redirect URI gets an error page (Keycloak:
    // 400 "Invalid parameter: redirect_uri"); a valid request gets the login
    // page or a redirect.
    let shape = http::Shape {
        connect_timeout: Duration::from_secs(10),
        timeout: Duration::from_secs(15),
        user_agent: None,
    };
    let r = http::shared_for(shape, &url)
        .await
        .map_err(|e| e.to_string())?
        .get(&url)
        .send()
        .await
        // The URL has this attempt's `state` in it.
        .map_err(|e| format!("could not reach the identity provider: {}", e.without_url()))?;
    if !(r.status().is_success() || r.status().is_redirection()) {
        return Err(format!(
            "browser sign-in is not enabled for this client yet (HTTP {}); using a device code instead",
            r.status().as_u16()
        ));
    }
    Ok(PendingLogin {
        method: Method::Browser,
        url,
        user_code: None,
        note: None,
        return_to: ReturnTo::from_env(),
        oidc: oidc.clone(),
        token_endpoint: d.token_endpoint.clone(),
        pending: Pending::Pkce {
            listener,
            verifier,
            state,
            redirect,
        },
        cancel: LoginCanceller::default(),
    })
}

async fn begin_device(oidc: &Oidc, d: &Discovery) -> Result<PendingLogin> {
    let Some(device_ep) = &d.device_authorization_endpoint else {
        return Err(incomplete());
    };
    let (status, v) = oidc
        .form(
            device_ep,
            &[("client_id", &oidc.client_id), ("scope", &oidc.scope)],
        )
        .await?;
    if status != 200 {
        return Err(match token_refusal(status, &v, "refused") {
            Error::Unauthenticated(why) => {
                Error::Unauthenticated(format!("could not start the sign-in: {why}"))
            }
            other => other,
        });
    }
    let device_code = v["device_code"].as_str().unwrap_or_default().to_string();
    let user_code = v["user_code"].as_str().unwrap_or_default().to_string();
    let verify = v["verification_uri_complete"]
        .as_str()
        .or_else(|| v["verification_uri"].as_str())
        .unwrap_or_default()
        .to_string();
    if device_code.is_empty() || verify.is_empty() {
        return Err(Error::Http(
            "the identity provider returned an invalid device authorization response".into(),
        ));
    }
    // Opened in the person's browser: never a file or another app's link.
    if !is_secure_url(&verify) {
        return Err(Error::Http(
            "the identity provider returned a verification address that is not an https URL".into(),
        ));
    }
    Ok(PendingLogin {
        method: Method::Device,
        url: verify,
        user_code: (!user_code.is_empty()).then_some(user_code),
        note: None,
        return_to: ReturnTo::from_env(),
        oidc: oidc.clone(),
        token_endpoint: d.token_endpoint.clone(),
        pending: Pending::Device {
            device_code,
            interval: v["interval"].as_u64().unwrap_or(5).clamp(1, 3600),
            expires_in: v["expires_in"].as_u64().unwrap_or(600).clamp(1, 3600),
        },
        cancel: LoginCanceller::default(),
    })
}

impl PendingLogin {
    /// Stops this sign-in from another task (see [`LoginCanceller`]).
    pub fn canceller(&self) -> LoginCanceller {
        self.cancel.clone()
    }

    /// Waits for the user to finish and returns the tokens (not yet saved).
    /// Callers that keep the session use [`Session::finish_login`], which
    /// saves it before the browser page says "You're signed in".
    pub async fn complete(self) -> Result<Credentials> {
        self.complete_with(|_| async { Ok(()) }).await
    }

    /// Waits for the user to finish, then runs `save` on the tokens before
    /// the browser's page is answered: the page says "You're signed in" only
    /// once the session is kept, and "couldn't save" when `save` fails (a
    /// locked keychain, a denied prompt), never success for a sign-in the
    /// app then reports as failed. `save`'s error is returned as is.
    pub async fn complete_with<F, S>(self, save: F) -> Result<Credentials>
    where
        F: FnOnce(Credentials) -> S,
        S: Future<Output = Result<()>>,
    {
        let PendingLogin {
            oidc,
            token_endpoint,
            pending,
            cancel,
            return_to,
            ..
        } = self;
        if cancel.is_cancelled() {
            return Err(stopped());
        }
        match pending {
            Pending::Pkce {
                listener,
                verifier,
                state,
                redirect,
            } => {
                let secs = std::env::var("CUA_OIDC_LOGIN_TIMEOUT_SECS")
                    .ok()
                    .and_then(|s| s.parse::<u64>().ok())
                    .unwrap_or(600);
                let to = return_to.as_ref();
                // Stopped while waiting: the listener closes on return.
                let waited = tokio::select! {
                    biased;
                    () = cancel.cancelled() => return Err(stopped()),
                    w = tokio::time::timeout(
                        Duration::from_secs(secs),
                        await_callback(&listener, &state, to),
                    ) => w,
                };
                let (code, mut browser) = waited.map_err(|_| {
                    Error::Timeout(
                        "browser sign-in was not completed in time; try `cua auth login --remote`"
                            .into(),
                    )
                })??;
                // The code is here: nothing else may answer on this port.
                drop(listener);
                let exchanged = oidc
                    .form(
                        &token_endpoint,
                        &[
                            ("grant_type", "authorization_code"),
                            ("code", &code),
                            ("redirect_uri", &redirect),
                            ("client_id", &oidc.client_id),
                            ("code_verifier", &verifier),
                        ],
                    )
                    .await;
                // Keycloak: the code expired or was already redeemed.
                let invalid_grant =
                    matches!(&exchanged, Ok((_, v)) if v["error"] == "invalid_grant");
                let creds = match exchanged {
                    Ok((200, v)) => Credentials::from_token_response(&v),
                    Ok((status, v)) => Err(token_refusal(
                        status,
                        &v,
                        &format!("token request failed (HTTP {status})"),
                    )),
                    Err(e) => Err(e),
                };
                let exchanged_ok = creds.is_ok();
                let mut unwanted = None;
                let kept = match creds {
                    // Stopped during the exchange: another attempt won.
                    Ok(c) if cancel.is_cancelled() => {
                        unwanted = Some(c);
                        Err(stopped())
                    }
                    Ok(c) => save(c.clone()).await.map(|()| c),
                    Err(e) => Err(e),
                };
                let (status, outcome) = match &kept {
                    Ok(c) => ("200 OK", Outcome::SignedIn(c.identity().email)),
                    Err(_) if exchanged_ok => ("500 Internal Server Error", Outcome::NotSaved),
                    Err(_) if invalid_grant => ("400 Bad Request", Outcome::Expired),
                    Err(_) => ("502 Bad Gateway", Outcome::Failed),
                };
                respond_page(&mut browser, status, &outcome, to).await;
                if let Some(c) = unwanted {
                    let _ = oidc.revoke(&c).await;
                }
                kept
            }
            Pending::Device {
                device_code,
                mut interval,
                expires_in,
            } => {
                let unit = std::env::var("CUA_OIDC_POLL_UNIT_MS")
                    .ok()
                    .and_then(|s| s.parse::<u64>().ok())
                    .map(Duration::from_millis)
                    .unwrap_or(Duration::from_secs(1));
                let deadline = tokio::time::Instant::now() + unit * expires_in as u32;
                // Hard bound on iterations, independent of the clock.
                // A network drop, the provider's own trouble (5xx) or a
                // throttled or timed out request (429, 408) while the person
                // confirms is retried until the code expires; it is the error
                // then, never a silent "expired".
                let mut last: Option<Error> = None;
                for _ in 0..(expires_in / interval + 20) {
                    if cancel.is_cancelled() {
                        return Err(stopped());
                    }
                    let polled = oidc
                        .form(
                            &token_endpoint,
                            &[
                                ("grant_type", DEVICE_GRANT),
                                ("device_code", &device_code),
                                ("client_id", &oidc.client_id),
                            ],
                        )
                        .await;
                    match polled {
                        Ok((200, v)) if v["access_token"].is_string() => {
                            let c = Credentials::from_token_response(&v)?;
                            if cancel.is_cancelled() {
                                let _ = oidc.revoke(&c).await;
                                return Err(stopped());
                            }
                            save(c.clone()).await?;
                            return Ok(c);
                        }
                        Ok((status, v)) => match v["error"].as_str() {
                            Some("authorization_pending") => last = None,
                            Some("slow_down") => {
                                interval += 5;
                                last = None;
                            }
                            Some("expired_token") => {
                                return Err(Error::Timeout(
                                    "the sign-in code expired before it was confirmed (expired_token)"
                                        .into(),
                                ));
                            }
                            Some("access_denied") => {
                                return Err(Error::Unauthenticated(format!(
                                    "{LOGIN_DECLINED}: {}",
                                    describe(&v, "access_denied")
                                )));
                            }
                            _ if status >= 500 => {
                                last = Some(token_refusal(status, &v, "token request failed"));
                            }
                            // Says nothing about the code: often a proxy's
                            // page in front of the provider.
                            _ if matches!(status, 408 | 429)
                                || (status == 200 && v["error"].is_null()) =>
                            {
                                if status == 429 {
                                    interval += 5;
                                }
                                last = Some(Error::Http(describe(
                                    &v,
                                    &format!("the sign-in service answered HTTP {status}"),
                                )));
                            }
                            _ => {
                                return Err(token_refusal(
                                    status,
                                    &v,
                                    &format!("token request failed (HTTP {status})"),
                                ));
                            }
                        },
                        // No answer from the provider, or a redirect to
                        // somebody else's page.
                        Err(e @ Error::Http(_)) => last = Some(e),
                        Err(e) => return Err(e),
                    }
                    let now = tokio::time::Instant::now();
                    if now >= deadline {
                        break;
                    }
                    let next = (now + unit * interval as u32).min(deadline);
                    tokio::select! {
                        biased;
                        () = cancel.cancelled() => return Err(stopped()),
                        () = tokio::time::sleep_until(next) => {}
                    }
                }
                Err(last.unwrap_or_else(|| {
                    Error::Timeout("device authorization expired before it was completed".into())
                }))
            }
        }
    }
}

async fn respond_page(
    sock: &mut tokio::net::TcpStream,
    status: &str,
    outcome: &Outcome,
    to: Option<&ReturnTo>,
) {
    use tokio::io::AsyncWriteExt;
    let body = callback_page::render(outcome, to);
    let resp = format!(
        "HTTP/1.1 {status}\r\ncontent-type: text/html; charset=utf-8\r\ncache-control: no-store\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = sock.write_all(resp.as_bytes()).await;
    let _ = sock.shutdown().await;
}

/// Reads one request's line and headers (GET has no body): 16 KiB and ten
/// seconds at most.
async fn read_head(mut sock: tokio::net::TcpStream) -> (tokio::net::TcpStream, String) {
    use tokio::io::AsyncReadExt;
    let mut buf = Vec::new();
    let mut tmp = [0u8; 2048];
    let _ = tokio::time::timeout(Duration::from_secs(10), async {
        while !buf.windows(4).any(|w| w == b"\r\n\r\n") && buf.len() < 16 * 1024 {
            match sock.read(&mut tmp).await {
                Ok(0) | Err(_) => break,
                Ok(n) => buf.extend_from_slice(&tmp[..n]),
            }
        }
    })
    .await;
    let head = String::from_utf8_lossy(&buf).into_owned();
    (sock, head)
}

/// Most connections whose request is being read at once.
const CALLBACK_READS: usize = 16;

/// Serves the loopback redirect until a request carries our `state` and a
/// code (or an error). Bounded in connections and bytes; one that sends
/// nothing (a browser opens some ahead of need) does not hold up the others.
/// Returns the code and the browser's connection, answered once the code is
/// exchanged.
async fn await_callback(
    listener: &tokio::net::TcpListener,
    state: &str,
    to: Option<&ReturnTo>,
) -> Result<(String, tokio::net::TcpStream)> {
    use tokio::io::AsyncWriteExt;
    let mut reading = tokio::task::JoinSet::new();
    let mut requests = 0;
    while requests < 64 {
        let (mut sock, head) = tokio::select! {
            accepted = listener.accept(), if reading.len() < CALLBACK_READS => {
                reading.spawn(read_head(accepted.map_err(http_err)?.0));
                continue;
            }
            Some(read) = reading.join_next() => match read {
                Ok(read) => read,
                Err(_) => continue,
            },
        };
        requests += 1;
        let target = head
            .lines()
            .next()
            .and_then(|l| l.split_whitespace().nth(1))
            .unwrap_or("/")
            .to_string();
        let parsed = url::Url::parse(&format!("http://127.0.0.1{target}")).ok();
        let Some(u) = parsed.filter(|u| u.path() == "/callback") else {
            let _ = sock
                .write_all(b"HTTP/1.1 404 Not Found\r\ncontent-type: text/plain\r\ncontent-length: 9\r\nconnection: close\r\n\r\nnot found")
                .await;
            continue;
        };
        let q: std::collections::HashMap<String, String> = u.query_pairs().into_owned().collect();
        if q.get("state").map(String::as_str) != Some(state) {
            // An earlier attempt's tab: keep waiting for this one.
            respond_page(&mut sock, "400 Bad Request", &Outcome::Stale, to).await;
            continue;
        }
        if let Some(e) = q.get("error") {
            let msg = q
                .get("error_description")
                .map_or_else(|| printable(e), |d| printable(d));
            let outcome = if e == "access_denied" {
                Outcome::Cancelled
            } else {
                Outcome::Failed
            };
            respond_page(&mut sock, "400 Bad Request", &outcome, to).await;
            if e == "access_denied" {
                return Err(Error::Unauthenticated(format!("{LOGIN_DECLINED}: {msg}")));
            }
            return Err(Error::Unauthenticated(format!("sign-in failed: {msg}")));
        }
        let Some(code) = q.get("code").filter(|c| !c.is_empty()).cloned() else {
            respond_page(&mut sock, "400 Bad Request", &Outcome::Failed, to).await;
            continue;
        };
        return Ok((code, sock));
    }
    Err(Error::Unauthenticated(
        "too many unexpected requests on the sign-in callback".into(),
    ))
}

// ---------------------------------------------------------------- session

/// Longest a refresh waits for another process's refresh to finish.
const REFRESH_LOCK_WAIT: Duration = Duration::from_secs(100);
/// Longest a change to the stored session waits for another one, which holds
/// the lock for a few reads and writes of the store.
const STORE_LOCK_WAIT: Duration = Duration::from_secs(30);
/// How often the background keep-alive checks the session.
const KEEP_ALIVE_INTERVAL: Duration = Duration::from_secs(120);
/// The keep-alive refreshes when the access token expires within this.
const KEEP_ALIVE_WINDOW: Duration = Duration::from_secs(300);

/// An exclusive advisory file lock shared by every process that uses the same
/// store. Released on drop (or process exit).
struct FileLock(#[allow(dead_code)] std::fs::File);

impl FileLock {
    /// Blocks up to `wait`; `None` when it is still taken then.
    fn acquire(path: &Path, wait: Duration) -> Result<Option<Self>> {
        cua_home::guard_write(path).map_err(store_err)?;
        if let Some(d) = path.parent() {
            cua_home::create_private_dirs(d).map_err(store_err)?;
        }
        let mut opts = std::fs::OpenOptions::new();
        opts.create(true).truncate(false).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            opts.mode(0o600);
        }
        let f = cua_home::open_no_follow(path, &mut opts).map_err(store_err)?;
        if !f.metadata().map_err(store_err)?.is_file() {
            return Err(Error::Store(format!(
                "{} is not a regular file",
                path.display()
            )));
        }
        // Another user who can open it can take the lock and keep it, and
        // so hold up every refresh and sign-out.
        make_private(&f);
        let deadline = std::time::Instant::now() + wait;
        loop {
            match f.try_lock() {
                Ok(()) => return Ok(Some(Self(f))),
                Err(std::fs::TryLockError::WouldBlock) => {
                    if std::time::Instant::now() >= deadline {
                        return Ok(None);
                    }
                    std::thread::sleep(Duration::from_millis(25));
                }
                Err(std::fs::TryLockError::Error(e)) => return Err(store_err(e)),
            }
        }
    }
}

/// Held for every change to the stored session ([`Store::lock`]): a few reads
/// and writes of the store, never a network call, so a sign-out never waits
/// for a slow refresh.
struct StoreLock(#[allow(dead_code)] FileLock);

/// Held for a whole refresh, network included: one refresh at a time across
/// processes. Taken before [`StoreLock`], never while holding it.
struct RefreshLock(#[allow(dead_code)] FileLock);

impl RefreshLock {
    async fn acquire(store: &Store) -> Result<Self> {
        let path = store.lock_path("refresh");
        tokio::task::spawn_blocking(move || FileLock::acquire(&path, REFRESH_LOCK_WAIT))
            .await
            .map_err(store_err)??
            .map(Self)
            // Transient: the other refresh is still running.
            .ok_or_else(|| {
                Error::Http("another Cua process is refreshing the session; try again".into())
            })
    }
}

/// The last session this process saw.
#[derive(Default)]
struct Cached {
    creds: Option<Credentials>,
    /// A refresh succeeded but the store refused the write: `creds` holds the
    /// only valid (rotated) refresh token and must still replace this one,
    /// the session the store holds.
    superseded: Option<Credentials>,
    /// Changes with every sign-in, sign-out and refresh here, so that a slower
    /// read never puts back what one of them replaced.
    epoch: u64,
}

impl Cached {
    fn set(&mut self, creds: Option<Credentials>) {
        self.creds = creds;
        self.superseded = None;
        self.epoch += 1;
    }
}

/// The session to use now.
struct Current {
    creds: Credentials,
    /// What the store holds: `creds`, unless it refused to save them.
    stored: Credentials,
    /// Differs from the one this process last saw.
    rotated: bool,
    /// [`Cached::epoch`] when it was read.
    epoch: u64,
}

/// What became of a refresh's outcome.
enum Settled {
    /// Applied to the session it was for (refreshed credentials the store
    /// refuses to save are kept to be saved later).
    Applied,
    /// Dropped: that session was signed out (`None`) or replaced by this one
    /// while the refresh ran.
    Displaced(Option<Credentials>),
}

/// The store and the cached session, as the blocking half of [`Session`]
/// uses them. Lock order: [`StoreLock`], then `cached`.
#[derive(Clone)]
struct Shared {
    store: Store,
    cached: Arc<Mutex<Cached>>,
}

impl Shared {
    fn cached(&self) -> MutexGuard<'_, Cached> {
        self.cached.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Reads the store (the source of truth: another process may have
    /// signed out, or refreshed and rotated the tokens). A store that cannot
    /// be read right now (locked keychain, I/O error) falls back to the last
    /// good copy and is never read as signed out.
    fn current(&self) -> Result<Current> {
        let (epoch, unsaved) = {
            let g = self.cached();
            (g.epoch, g.superseded.clone().zip(g.creds.clone()))
        };
        if let Some((stored, creds)) = unsaved
            && self.save_refreshed(&stored, &creds).is_err()
            && self.cached().epoch == epoch
        {
            // The store still holds the superseded refresh token.
            return Ok(Current {
                creds,
                stored,
                rotated: false,
                epoch,
            });
        }
        let epoch = self.cached().epoch;
        let loaded = self.store.load();
        let mut g = self.cached();
        let (creds, rotated) = match loaded {
            Ok(Some(c)) => {
                let rotated = g
                    .creds
                    .as_ref()
                    .is_some_and(|seen| seen.access_token != c.access_token);
                if g.epoch == epoch {
                    g.creds = Some(c.clone());
                }
                (c, rotated)
            }
            Ok(None) => {
                if g.epoch == epoch {
                    g.creds = None;
                }
                return Err(Error::NotLoggedIn);
            }
            Err(Error::Store(e)) => (g.creds.clone().ok_or(Error::Store(e))?, false),
            Err(e) => return Err(e),
        };
        Ok(Current {
            stored: creds.clone(),
            creds,
            rotated,
            epoch,
        })
    }

    /// Stores a sign-in.
    fn sign_in(&self, c: Credentials) -> Result<()> {
        let held = self.store.lock()?;
        self.store.save_held(&held, &c)?;
        self.cached().set(Some(c));
        Ok(())
    }

    /// Removes the session; whether one existed, and the credentials to
    /// revoke.
    fn sign_out(&self) -> Result<(bool, Option<Credentials>)> {
        let held = self.store.lock()?;
        let (existed, stored) = self
            .store
            .sign_out_held(&held, self.store.import_home().as_deref())?;
        let mut g = self.cached();
        // The live token is the one in memory when it was refreshed but never
        // saved, or when the session removed here could not be read.
        let unsaved = g.superseded.is_some() && g.superseded == stored;
        let unread = existed && stored.is_none();
        let live = (unsaved || unread).then(|| g.creds.take()).flatten();
        g.set(None);
        Ok((existed, live.or(stored)))
    }

    /// Replaces `from` with `new`, what refreshing it gave, only if the store
    /// still holds `from`.
    fn save_refreshed(&self, from: &Credentials, new: &Credentials) -> Result<Settled> {
        let held = self.store.lock()?;
        let now = self.store.load_stored(Some(&held))?;
        if now.as_ref() != Some(from) {
            self.cached().set(now.clone());
            return Ok(Settled::Displaced(now));
        }
        self.store.save_held(&held, new)?;
        self.cached().set(Some(new.clone()));
        Ok(Settled::Applied)
    }

    /// Removes `refused`, whose grant is dead, only if the store still holds
    /// it; otherwise returns what it holds.
    fn remove_refused(&self, refused: &Credentials, why: &str) -> Result<Settled> {
        let held = self.store.lock()?;
        let now = self.store.load_stored(Some(&held))?;
        if now.as_ref() != Some(refused) {
            self.cached().set(now.clone());
            return Ok(Settled::Displaced(now));
        }
        self.cached().set(None);
        // Said once, where the daemon logs: the session that disappears is
        // one the provider refused.
        match self
            .store
            .remove_held(&held, self.store.import_home().as_deref(), now.as_ref())
        {
            Ok(_) => tracing::warn!(
                "the stored Cua session was refused when refreshing ({why}); removed it, sign in again"
            ),
            Err(e) => tracing::warn!(
                "the stored Cua session was refused when refreshing ({why}) and could not be removed ({e}); sign in again"
            ),
        }
        Ok(Settled::Applied)
    }
}

/// The error for refreshing a session that has no refresh token.
fn cannot_refresh() -> Error {
    Error::Unauthenticated("your session cannot be refreshed; run 'cua auth login' again".into())
}

/// The shared, refreshing user session.
pub struct Session {
    oidc: Oidc,
    shared: Shared,
    /// One refresh at a time in this process. Sign-in and sign-out do not
    /// wait for it.
    refreshing: Arc<tokio::sync::Mutex<()>>,
}

impl Session {
    /// On `store`, using `oidc` for refresh and revocation.
    pub fn new(oidc: Oidc, store: Store) -> Self {
        Self {
            oidc,
            shared: Shared {
                store,
                cached: Arc::default(),
            },
            refreshing: Arc::default(),
        }
    }

    /// `Oidc::from_env()` and `Store::from_env()`, after migrating the Spaces
    /// app's former session file.
    pub fn from_env() -> Self {
        let store = Store::from_env();
        let _ = store.migrate_legacy(&cua_home());
        Self::new(Oidc::from_env(), store)
    }

    /// The store.
    pub fn store(&self) -> &Store {
        &self.shared.store
    }

    /// Runs `f` where it may wait for the store. Once started it finishes,
    /// even when the caller stops waiting: a rotated token is still saved.
    async fn blocking<T: Send + 'static>(
        &self,
        f: impl FnOnce(&Shared) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let shared = self.shared.clone();
        tokio::task::spawn_blocking(move || f(&shared))
            .await
            .map_err(store_err)?
    }

    /// The OIDC client.
    pub fn oidc(&self) -> &Oidc {
        &self.oidc
    }

    /// The stored credentials (no network).
    pub fn credentials(&self) -> Result<Option<Credentials>> {
        self.shared.store.load()
    }

    /// Who is signed in (no network).
    pub fn identity(&self) -> Option<Identity> {
        match self.shared.store.load() {
            Ok(c) => c.map(|c| c.identity()),
            // A store that cannot be read right now (locked keychain after
            // sleep) is not a sign-out: report the last identity seen.
            Err(_) => self
                .shared
                .cached()
                .creds
                .as_ref()
                .map(Credentials::identity),
        }
    }

    /// Starts a sign-in.
    pub async fn begin_login(&self, flow: Flow) -> Result<PendingLogin> {
        begin_login(&self.oidc, flow).await
    }

    /// Stores freshly issued credentials.
    pub async fn install(&self, c: Credentials) -> Result<Identity> {
        let id = c.identity();
        self.blocking(move |s| s.sign_in(c)).await?;
        Ok(id)
    }

    /// Waits for `login`, stores the session, and returns who signed in.
    /// The session is saved before the browser's page is answered, so a
    /// store that refuses the write (a locked keychain, a denied prompt)
    /// shows as "couldn't save" there too, never as "You're signed in".
    pub async fn finish_login(&self, login: PendingLogin) -> Result<Identity> {
        let c = login
            .complete_with(|c| self.blocking(move |s| s.sign_in(c)))
            .await?;
        Ok(c.identity())
    }

    /// Saves what refreshing `from` gave, retrying; if the store keeps
    /// refusing, the cached copy is kept and saved again on the next call.
    /// Nothing is saved over a session that replaced `from`, or after a
    /// sign-out.
    async fn persist(&self, from: &Current, new: &Credentials) -> Settled {
        for attempt in 0..4u64 {
            let (stored, creds) = (from.stored.clone(), new.clone());
            if let Ok(r) = self
                .blocking(move |s| s.save_refreshed(&stored, &creds))
                .await
            {
                return r;
            }
            tokio::time::sleep(Duration::from_millis(100 * (attempt + 1))).await;
        }
        let mut g = self.shared.cached();
        if g.epoch != from.epoch {
            // Signed in or out here meanwhile.
            return Settled::Displaced(g.creds.clone());
        }
        g.set(Some(new.clone()));
        g.superseded = Some(from.stored.clone());
        Settled::Applied
    }

    /// The token to use when the session being refreshed was replaced by
    /// `now`, or signed out of.
    fn displaced(now: Option<Credentials>) -> Result<String> {
        match now {
            None => Err(Error::NotLoggedIn),
            Some(c) if !c.needs_refresh() => Ok(c.access_token),
            Some(_) => Err(Error::Http(
                "the signed-in session changed while it was being refreshed; try again".into(),
            )),
        }
    }

    /// A valid access token, refreshed (and persisted) when it expires
    /// within [`REFRESH_SKEW_SECS`] or `force`. `Error::NotLoggedIn` without
    /// a session. Only a refresh the provider refuses as a dead grant clears
    /// the session; network and store failures are returned as such.
    ///
    /// Refreshing is single-flight across processes: the app, the daemon and
    /// the CLI share one store, and a rotated refresh token that a second
    /// process then presents makes the provider revoke the whole session. A
    /// file lock serialises refreshes and the store is re-read under it, so
    /// the second process uses the first one's result instead.
    ///
    /// Sign-in and sign-out do not wait for a refresh. One that happens
    /// while the refresh is on the network wins: the refreshed tokens are
    /// dropped (and revoked after a sign-out), not saved over it.
    ///
    /// A refresh that started finishes even when the caller stops waiting (a
    /// timeout, a dropped request): the provider has spent the old refresh
    /// token by then, and only this answer holds the next one.
    pub async fn access_token(&self, force: bool) -> Result<String> {
        let seen = self.blocking(Shared::current).await?;
        if !seen.creds.needs_refresh() && (!force || seen.rotated) {
            return Ok(seen.creds.access_token);
        }
        let this = Self {
            oidc: self.oidc.clone(),
            shared: self.shared.clone(),
            refreshing: self.refreshing.clone(),
        };
        tokio::spawn(async move { this.refresh_from(seen).await })
            .await
            .map_err(|e| Error::Http(format!("the refresh did not finish: {e}")))?
    }

    /// Refreshes the session, unless it was since `seen`.
    async fn refresh_from(&self, seen: Current) -> Result<String> {
        let flight = self.refreshing.lock().await;
        let lock = RefreshLock::acquire(&self.shared.store).await?;
        // Another refresh may have finished while we waited for the lock.
        let current = self.blocking(Shared::current).await?;
        if current.creds.access_token != seen.creds.access_token && !current.creds.needs_refresh() {
            return Ok(current.creds.access_token);
        }
        // The provider refused nothing: this session is good until it expires.
        if current.creds.refresh_token.is_none() && !current.creds.needs_refresh() {
            return Err(cannot_refresh());
        }
        match self.oidc.refresh(&current.creds).await {
            Ok(n) => {
                // Persist before anything else: the old refresh token is
                // already spent.
                let r = self.persist(&current, &n).await;
                drop((lock, flight));
                match r {
                    Settled::Applied => Ok(n.access_token),
                    Settled::Displaced(now) => {
                        if now.is_none() {
                            // The sign-out revoked the token this replaced.
                            let _ = self.oidc.revoke(&n).await;
                        }
                        Self::displaced(now)
                    }
                }
            }
            Err(Error::Unauthenticated(m)) => {
                let (refused, why) = (current.stored, m.clone());
                match self
                    .blocking(move |s| s.remove_refused(&refused, &why))
                    .await
                {
                    Ok(Settled::Applied) => Err(Error::Unauthenticated(m)),
                    Ok(Settled::Displaced(now)) => Self::displaced(now),
                    // Unreadable store: not proof the session is gone.
                    Err(_) => Err(Error::Http(m)),
                }
            }
            Err(e) => Err(e),
        }
    }

    /// Refreshes now when the access token expires within `window`, so a
    /// session that is not otherwise used stays alive. Errors are transient
    /// or already signed-out; callers ignore them. A session without a refresh
    /// token has nothing to refresh and is good until it expires.
    pub async fn refresh_if_due(&self, window: Duration) -> Result<()> {
        let due = match self.shared.store.load() {
            Ok(Some(c)) => {
                c.refresh_token.is_some()
                    && c.expires().map_or(true, |e| {
                        e <= chrono::Utc::now()
                            + chrono::Duration::from_std(window).unwrap_or_default()
                    })
            }
            Ok(None) => return Ok(()),
            Err(_) => return Ok(()),
        };
        if due {
            self.access_token(true).await.map(|_| ())
        } else {
            Ok(())
        }
    }

    /// Keeps the session fresh in the background (proactive refresh, ahead of
    /// expiry and of the provider's idle timeout) until the session is
    /// dropped. A no-op outside a tokio runtime.
    pub fn spawn_keep_alive(self: &Arc<Self>) {
        let Ok(rt) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let weak = Arc::downgrade(self);
        rt.spawn(async move {
            loop {
                tokio::time::sleep(KEEP_ALIVE_INTERVAL).await;
                let Some(s) = weak.upgrade() else { return };
                let _ = s.refresh_if_due(KEEP_ALIVE_WINDOW).await;
            }
        });
    }

    /// Whether the stored session holds an offline refresh token (granted
    /// `offline_access`), which outlives the provider's SSO session limits.
    /// `None` when unknown (nothing stored or no scope recorded).
    pub fn is_offline(&self) -> Option<bool> {
        let c = self.shared.store.load().ok().flatten()?;
        let scope = c.scope?;
        Some(scope.split_whitespace().any(|s| s == "offline_access"))
    }

    /// Clears the session, then revokes it (best effort). Returns whether a
    /// session existed and whether the issuer confirmed revocation. An error
    /// means the session may still be stored (a locked keychain): it is
    /// never reported as "not signed in".
    ///
    /// Cleared first: a refresh in flight then finds its session gone and
    /// saves nothing, and a sign-in made during the revocation is kept.
    pub async fn logout(&self) -> Result<(bool, bool)> {
        let (existed, c) = self.blocking(Shared::sign_out).await?;
        let revoked = match c {
            Some(c) => self.oidc.revoke(&c).await.unwrap_or(false),
            None => false,
        };
        Ok((existed, revoked))
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn default_scope_asks_for_every_organization() {
        let scopes: Vec<&str> = super::DEFAULT_SCOPE.split_whitespace().collect();
        assert!(scopes.contains(&"organization:*"));
        assert!(scopes.contains(&"offline_access"));
    }

    use super::*;

    /// A cargo test binary is ad-hoc signed, like every development build:
    /// it is not Cua-signed, so it never defaults to the macOS keychain
    /// (which would prompt again for every rebuild).
    #[cfg(target_os = "macos")]
    #[test]
    fn an_unsigned_build_is_not_cua_signed() {
        assert!(!signed_by_cua());
    }

    /// The check's overall state is its worst item's; a locked keychain
    /// says so; no item is ready; other stores do not use the keychain.
    #[cfg(target_os = "macos")]
    #[test]
    fn the_keychain_check_reports_the_worst_item() {
        use macos_keychain::ItemState as S;
        let ready = || ("cua-cli".to_string(), S::Ready { recreated: true });
        let needs = || ("cua-cli.device-key".to_string(), S::NeedsAccess);
        let c = KeychainCheck::from_items(vec![ready()], || false);
        assert_eq!(c.state, KeychainState::Ready);
        assert!(c.items[0].recreated);
        let c = KeychainCheck::from_items(vec![ready(), needs()], || false);
        assert_eq!(c.state, KeychainState::NeedsAccess);
        let c = KeychainCheck::from_items(vec![ready(), needs()], || true);
        assert_eq!(c.state, KeychainState::Locked);
        let c = KeychainCheck::from_items(vec![needs(), ("cua-cli".into(), S::Denied)], || false);
        assert_eq!(c.state, KeychainState::Denied);
        assert_eq!(
            KeychainCheck::from_items(vec![], || true).state,
            KeychainState::Ready
        );
        let json =
            serde_json::to_value(KeychainCheck::from_items(vec![needs()], || false)).unwrap();
        assert_eq!(json["state"], "needs_access");
        assert_eq!(json["items"][0]["account"], "cua-cli.device-key");
        let file = Store::File(std::env::temp_dir().join("cua-no-such-credentials.json"));
        assert_eq!(file.check_keychain(false).state, KeychainState::NotUsed);
    }

    fn session(token: &str, expires_in_hours: i64) -> Credentials {
        Credentials {
            access_token: token.into(),
            refresh_token: Some(format!("{token}-refresh")),
            expires_at: (chrono::Utc::now() + chrono::Duration::hours(expires_in_hours))
                .to_rfc3339(),
            token_type: bearer(),
            scope: None,
            id_token: None,
        }
    }

    /// `{:?}` (and so any log line or error that formats the credentials)
    /// never carries a token.
    #[test]
    fn credentials_debug_redacts_every_token() {
        let mut creds = session("sekret-access-1234", 1);
        creds.refresh_token = Some("sekret-refresh-5678".into());
        creds.id_token = Some("sekret-id-9012".into());
        for out in [format!("{creds:?}"), format!("{creds:#?}")] {
            for secret in [
                "sekret-access-1234",
                "sekret-refresh-5678",
                "sekret-id-9012",
            ] {
                assert!(!out.contains(secret), "{out}");
            }
            assert!(out.contains("<redacted>"), "{out}");
            assert!(out.contains("Bearer"), "{out}");
        }
        creds.refresh_token = None;
        creds.id_token = None;
        assert!(format!("{creds:?}").contains("refresh_token: None"));
    }

    fn vault_token(vault: &Store) -> Option<String> {
        vault.load_stored(None).unwrap().map(|c| c.access_token)
    }

    /// A session of the sign-in `sid`, as the issuer names it in its tokens.
    fn login(sid: &str, token: &str, expires_in_hours: i64) -> Credentials {
        use base64::Engine;
        let claims = serde_json::json!({ "sid": sid, "sub": "user", "n": token }).to_string();
        Credentials {
            access_token: format!(
                "h.{}.s",
                base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(claims)
            ),
            ..session(token, expires_in_hours)
        }
    }

    /// The unsigned build's file store under `home` now holds `c`.
    fn unsigned_saves(home: &Path, c: &Credentials) {
        let raw = serde_json::to_string(c).unwrap();
        write_private(&home.join("credentials.json"), raw.as_bytes()).unwrap();
    }

    fn sign_out_in(vault: &Store, home: &Path) -> (bool, Option<Credentials>) {
        vault
            .sign_out_held(&vault.lock().unwrap(), Some(home))
            .unwrap()
    }

    #[test]
    fn a_session_id_survives_a_refresh_and_tells_sign_ins_apart() {
        let id = |c: &Credentials| session_id(c);
        assert!(id(&login("s1", "a", 1)).is_some());
        assert_eq!(id(&login("s1", "a", 1)), id(&login("s1", "b", 2)));
        assert_ne!(id(&login("s1", "a", 1)), id(&login("s2", "a", 1)));
        // A refresh that returns no session id keeps the ID token's.
        let refreshed = Credentials {
            id_token: Some(login("s1", "a", 1).access_token),
            ..session("opaque", 2)
        };
        assert_eq!(id(&refreshed), id(&login("s1", "a", 1)));
        assert_eq!(id(&session("opaque", 1)), None);
    }

    /// Moving from an ad hoc build (file store) to a Developer ID one (the
    /// vault): its newer session comes in once, the file stays, and a
    /// newer vault session is never overwritten by it.
    #[test]
    fn a_signed_build_imports_the_newer_session_an_unsigned_one_left() {
        let home = tempfile::tempdir().unwrap();
        let home = home.path();
        let vault = Store::TestKeychain(home.join("vault"));
        let file = home.join("credentials.json");
        // No file: nothing.
        assert_eq!(vault.load_in(Some(home)).unwrap(), None);
        assert!(!vault.has_file_session_to_import(home));
        // A broken file, or one that names no sign-in: nothing (it stays).
        std::fs::write(&file, "{not json").unwrap();
        assert_eq!(vault.load_in(Some(home)).unwrap(), None);
        unsigned_saves(home, &session("opaque", 1));
        assert_eq!(vault.load_in(Some(home)).unwrap(), None);
        // The ad hoc build's session; the vault has none.
        let adhoc = login("s1", "adhoc", 1);
        unsigned_saves(home, &adhoc);
        assert!(vault.has_file_session_to_import(home));
        assert_eq!(vault.load_in(Some(home)).unwrap(), Some(adhoc.clone()));
        assert_eq!(vault.load_stored(None).unwrap(), Some(adhoc.clone()));
        assert!(file.is_file(), "the file stays for unsigned CLIs");
        let marker = std::fs::read_to_string(home.join(FILE_IMPORT_MARKER)).unwrap();
        assert!(
            !marker.contains(&adhoc.access_token) && !marker.contains("adhoc"),
            "no token in the marker: {marker}"
        );
        assert!(!vault.has_file_session_to_import(home));
        // Still signed in to the same session: its refresh is followed.
        let refreshed = login("s1", "adhoc-refreshed", 2);
        unsigned_saves(home, &refreshed);
        assert_eq!(vault.load_in(Some(home)).unwrap(), Some(refreshed));
        // A newer vault session wins over an older new file one.
        let newer = login("s2", "signed", 5);
        vault.save(&newer).unwrap();
        unsigned_saves(home, &login("s3", "adhoc3", 3));
        assert_eq!(vault.load_in(Some(home)).unwrap(), Some(newer.clone()));
        // Only a Cua-signed build's default store imports: never a file
        // store, a test keychain, or an override (and never in tests).
        assert!(!vault.imports_file_session());
        assert!(!Store::File(file).imports_file_session());
    }

    /// Signing out of the signed build stands, however often the unsigned
    /// build refreshes the session it still has; so does switching account.
    #[test]
    fn a_signed_out_session_is_never_imported_again() {
        let home = tempfile::tempdir().unwrap();
        let home = home.path();
        let vault = Store::TestKeychain(home.join("vault"));
        unsigned_saves(home, &login("s1", "one", 1));
        assert!(vault.load_in(Some(home)).unwrap().is_some());
        let (existed, c) = sign_out_in(&vault, home);
        assert!(existed && c.is_some());
        for (n, hours) in [("two", 2), ("three", 30)] {
            unsigned_saves(home, &login("s1", n, hours));
            assert!(!vault.has_file_session_to_import(home));
            assert_eq!(vault.load_in(Some(home)).unwrap(), None);
        }
        // Signed in as someone else: the old session does not take over.
        let other = login("s2", "other", 1);
        vault.save(&other).unwrap();
        unsigned_saves(home, &login("s1", "four", 40));
        assert_eq!(vault.load_in(Some(home)).unwrap(), Some(other));
        sign_out_in(&vault, home);
        // A new sign-in in the unsigned build comes in.
        let again = login("s3", "again", 1);
        unsigned_saves(home, &again);
        assert_eq!(vault.load_in(Some(home)).unwrap(), Some(again));
    }

    /// A session the vault never imported (its own was newer) does not
    /// appear when the vault is signed out either, even if nothing read the
    /// store between the two sign-ins.
    #[test]
    fn signing_out_covers_the_session_the_unsigned_build_has() {
        let home = tempfile::tempdir().unwrap();
        let home = home.path();
        let vault = Store::TestKeychain(home.join("vault"));
        vault.save(&login("s1", "signed", 5)).unwrap();
        unsigned_saves(home, &login("s2", "adhoc", 1));
        sign_out_in(&vault, home);
        unsigned_saves(home, &login("s2", "adhoc-refreshed", 9));
        assert_eq!(vault.load_in(Some(home)).unwrap(), None);
    }

    /// The marker of earlier releases names only an expiry: the session in
    /// the file may be one signed out of, so it is not imported.
    #[test]
    fn a_marker_of_an_earlier_release_never_brings_a_session_back() {
        let home = tempfile::tempdir().unwrap();
        let home = home.path();
        let vault = Store::TestKeychain(home.join("vault"));
        std::fs::write(
            home.join(FILE_IMPORT_MARKER),
            r#"{"expires_at":"2020-01-01T00:00:00+00:00"}"#,
        )
        .unwrap();
        unsigned_saves(home, &login("s1", "refreshed-since", 1));
        assert!(!vault.has_file_session_to_import(home));
        assert_eq!(vault.load_in(Some(home)).unwrap(), None);
        unsigned_saves(home, &login("s1", "refreshed-again", 2));
        assert_eq!(vault.load_in(Some(home)).unwrap(), None);
        // The record is in the new form now: a new sign-in comes in.
        unsigned_saves(home, &login("s2", "new", 1));
        assert!(vault.load_in(Some(home)).unwrap().is_some());
    }

    /// A sign-out that cannot be recorded is not reported as done.
    #[test]
    fn a_sign_out_that_cannot_be_recorded_keeps_the_session() {
        let home = tempfile::tempdir().unwrap();
        let home = home.path();
        let vault = Store::TestKeychain(home.join("vault"));
        vault.save(&login("s1", "one", 1)).unwrap();
        std::fs::create_dir(home.join(FILE_IMPORT_MARKER)).unwrap();
        let held = vault.lock().unwrap();
        let e = vault.sign_out_held(&held, Some(home)).unwrap_err();
        drop(held);
        assert!(matches!(e, Error::Store(_)), "{e}");
        assert!(vault_token(&vault).is_some());
    }

    /// A vault that cannot be read is an error, not "nothing stored".
    #[test]
    fn a_vault_that_cannot_be_read_is_not_signed_out() {
        let home = tempfile::tempdir().unwrap();
        let vault = Store::TestKeychain(home.path().join("vault"));
        std::fs::create_dir_all(home.path().join("vault/vault.json")).unwrap();
        assert!(matches!(vault.load(), Err(Error::Store(_))));
        let held = vault.lock().unwrap();
        assert!(matches!(
            vault.sign_out_held(&held, None),
            Err(Error::Store(_))
        ));
    }

    #[test]
    fn a_process_without_a_terminal_never_waits_on_a_keychain_prompt() {
        // Unset: the terminal decides (an agent or a script has none).
        assert!(noninteractive_from(None, false));
        assert!(noninteractive_from(Some(""), false));
        assert!(noninteractive_from(Some("  "), false));
        assert!(!noninteractive_from(None, true));
        // Set: the setting decides, either way.
        assert!(noninteractive_from(Some("1"), true));
        assert!(!noninteractive_from(Some("0"), false));
        assert!(!noninteractive_from(Some("false"), false));
    }

    #[test]
    fn a_call_that_never_answers_is_given_up_on() {
        let cooldown = Cooldown::default();
        let ran = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = |ran: &std::sync::Arc<std::sync::atomic::AtomicUsize>| {
            let ran = ran.clone();
            move || {
                ran.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok::<u8, &'static str>(7)
            }
        };
        // An answer within the deadline is the call's own.
        let deadline = Duration::from_secs(5);
        assert_eq!(
            guarded(&cooldown, deadline, count(&ran), || "blocked"),
            Ok(7)
        );

        // A call macOS holds behind an open dialog fails at the deadline.
        let started = std::time::Instant::now();
        let held = guarded(
            &cooldown,
            Duration::from_millis(100),
            || {
                std::thread::sleep(Duration::from_secs(30));
                Ok::<u8, &'static str>(1)
            },
            || "blocked",
        );
        assert_eq!(held, Err("blocked"));
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "{:?}",
            started.elapsed()
        );

        // The next call does not wait again, and does not even start.
        let started = std::time::Instant::now();
        assert_eq!(
            guarded(&cooldown, deadline, count(&ran), || "blocked"),
            Err("blocked")
        );
        assert!(started.elapsed() < Duration::from_millis(500));
        assert_eq!(ran.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_blocked_keychain_call_reads_as_needing_access() {
        let blocked = blocked_vault_error();
        assert!(is_prompt_refusal(&blocked));
        assert!(!is_prompt_refusal(&keyring::Error::NoEntry));
        // The error a person sees names the way out, not a raw failure.
        for hint in ["cua auth keychain --prompt", "CUA_CREDENTIAL_STORE=file"] {
            assert!(KEYCHAIN_NEEDS_ACCESS.contains(hint), "{hint}");
        }
    }

    #[test]
    fn the_noninteractive_switch_reads_like_other_flags() {
        for on in ["1", "true", " YES ", "on"] {
            assert!(truthy(on), "{on}");
        }
        for off in ["", "0", "false", "no", "off", "2"] {
            assert!(!truthy(off), "{off}");
        }
    }

    #[test]
    fn pkce_challenge_matches_rfc7636_appendix_b() {
        assert_eq!(
            pkce_challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
        let v = random_token(48);
        assert!(v.len() >= 43 && v.len() <= 128, "{}", v.len());
    }

    #[test]
    fn credentials_round_trip_python_format() {
        let raw = r#"{"access_token":"a","refresh_token":"r","expires_at":"2026-08-12T22:36:31.604247+00:00","token_type":"Bearer","scope":null}"#;
        let c: Credentials = serde_json::from_str(raw).unwrap();
        assert!(c.expires().is_ok());
        assert_eq!(c.refresh_token.as_deref(), Some("r"));
        assert!(c.needs_refresh());
    }

    #[test]
    fn a_damaged_credentials_file_is_an_error_to_log_in_again_and_is_kept() {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("credentials.json");
        let store = Store::File(path.clone());
        for garbage in [
            &b"{"[..],
            b"{\"access_token\": \"a",
            b"",
            b"null",
            b"[]",
            b"\x00\x01garbage",
            b"{\"access_token\": \"\xff\xfe",
        ] {
            std::fs::write(&path, garbage).unwrap();
            let err = store.load().unwrap_err();
            assert!(
                matches!(err, Error::Unauthenticated(ref m) if m.contains("log in again")),
                "{garbage:?}: {err:?}"
            );
            let kept = d.path().join("credentials.json.damaged");
            assert_eq!(std::fs::read(&kept).unwrap(), garbage);
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                assert_eq!(
                    std::fs::metadata(&kept).unwrap().permissions().mode() & 0o777,
                    0o600
                );
            }
        }
        // Signing in again writes a good file over it; the copy stays.
        std::fs::remove_file(&path).unwrap();
        assert!(store.load().unwrap().is_none());
    }

    #[cfg(unix)]
    #[test]
    fn a_new_credentials_folder_is_owner_only() {
        use std::os::unix::fs::PermissionsExt as _;
        let d = tempfile::tempdir().unwrap();
        Store::File(d.path().join("new/nested/credentials.json"))
            .save(&session("a", 1))
            .unwrap();
        for made in ["new", "new/nested"] {
            let mode = std::fs::metadata(d.path().join(made))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o700, "{made}");
        }
    }

    /// A damaged record is replaced; it does not make every sign-out fail.
    #[test]
    fn a_record_of_known_sessions_that_is_not_text_counts_as_damaged() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join(FILE_IMPORT_MARKER), b"\xff\xfe\x00").unwrap();
        assert!(KnownSessions::read(d.path()).unwrap().is_none());
        KnownSessions::add(d.path(), ["one".to_string()]).unwrap();
        let known = KnownSessions::read(d.path()).unwrap().unwrap();
        assert_eq!(known.sessions, ["one"]);
    }

    /// Saved over a good session, it would lose the refresh token for nothing.
    #[test]
    fn an_empty_access_token_is_no_token() {
        let v = serde_json::json!({"access_token": "", "expires_in": 900});
        assert!(matches!(
            Credentials::from_token_response(&v),
            Err(Error::Http(_))
        ));
    }

    #[test]
    fn named_secrets_live_next_to_the_session_owner_only() {
        let d = tempfile::tempdir().unwrap();
        let store = Store::File(d.path().join("credentials.json"));
        assert_eq!(store.load_secret("device-key").unwrap(), None);
        store.save_secret("device-key", b"\x00key\xff").unwrap();
        assert_eq!(
            store.load_secret("device-key").unwrap().as_deref(),
            Some(&b"\x00key\xff"[..])
        );
        let path = d.path().join("device-key");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        // Names cannot leave the store's directory.
        assert!(store.save_secret("../x", b"x").is_err());
        assert!(store.load_secret("").is_err());
        assert!(store.clear_secret("device-key").unwrap());
        assert!(!store.clear_secret("device-key").unwrap());
        assert!(!path.exists());
        // The test keychain keeps them in its directory.
        let t = Store::TestKeychain(d.path().join("vault"));
        t.save_secret("device-key", b"k").unwrap();
        assert!(d.path().join("vault/device-key").is_file());
    }

    #[test]
    fn a_vault_store_moves_in_the_key_a_file_backed_build_left() {
        let home = tempfile::tempdir().unwrap();
        let vault = Store::TestKeychain(home.path().join("vault"));
        let file = Store::File(home.path().join("credentials.json"));
        // The unsigned build stored its device key as a file.
        file.save_secret("device-key", b"unsigned-key").unwrap();
        let legacy = home.path().join("device-key");
        assert!(legacy.is_file());
        // The signed build finds it, moves it into its vault and deletes
        // the file: one key, in the stronger store.
        assert_eq!(
            vault
                .load_secret_in("device-key", home.path())
                .unwrap()
                .as_deref(),
            Some(&b"unsigned-key"[..])
        );
        assert!(!legacy.exists());
        assert!(home.path().join("vault/device-key").is_file());
        assert_eq!(
            vault
                .load_secret_in("device-key", home.path())
                .unwrap()
                .as_deref(),
            Some(&b"unsigned-key"[..])
        );
        // Nothing left to adopt.
        assert_eq!(
            vault
                .load_alternate_secret_in("device-key", home.path())
                .unwrap(),
            None
        );
    }

    /// Processes that start together (the app, the daemon, a CLI) after a
    /// signed build replaced an unsigned one all find the one key: none is
    /// told there is none while another moves it, which would make it write
    /// a new device key over it.
    #[test]
    fn a_key_being_moved_into_the_vault_is_never_reported_missing() {
        for round in 0..20 {
            let home = tempfile::tempdir().unwrap();
            let key = format!("key-{round}").into_bytes();
            Store::File(home.path().join("credentials.json"))
                .save_secret("device-key", &key)
                .unwrap();
            let start = std::sync::Barrier::new(8);
            std::thread::scope(|s| {
                let loads: Vec<_> = (0..8)
                    .map(|_| {
                        s.spawn(|| {
                            let vault = Store::TestKeychain(home.path().join("vault"));
                            start.wait();
                            vault.load_secret_in("device-key", home.path())
                        })
                    })
                    .collect();
                for load in loads {
                    let got = load.join().unwrap();
                    assert_eq!(got.unwrap().as_deref(), Some(&key[..]), "round {round}");
                }
            });
            assert!(!home.path().join("device-key").exists());
        }
    }

    /// Removing a saved key removes the copy a file-backed build left too:
    /// the next read would move it back in, and the deleted key be in use
    /// again.
    #[test]
    fn a_cleared_secret_does_not_come_back_from_the_file_copy() {
        let home = tempfile::tempdir().unwrap();
        let vault = Store::TestKeychain(home.path().join("vault"));
        let file = Store::File(home.path().join("credentials.json"));
        vault.save_secret("agent-keys", b"new").unwrap();
        file.save_secret("agent-keys", b"old").unwrap();
        assert!(vault.clear_secret_in("agent-keys", home.path()).unwrap());
        assert_eq!(
            vault.load_secret_in("agent-keys", home.path()).unwrap(),
            None
        );
        assert!(!home.path().join("agent-keys").exists());
        // Only the file's copy is left: there was one, and it goes.
        file.save_secret("agent-keys", b"old").unwrap();
        assert!(vault.clear_secret_in("agent-keys", home.path()).unwrap());
        assert!(!vault.clear_secret_in("agent-keys", home.path()).unwrap());
    }

    /// Moving a file's secret into the vault, or giving a vault item the Cua
    /// access list, reads it and writes it again under the store lock. A save
    /// or a removal in between would be undone.
    #[test]
    fn changing_a_named_secret_waits_for_the_store() {
        let home = tempfile::tempdir().unwrap();
        let vault = Store::TestKeychain(home.path().join("vault"));
        vault.save_secret("agent-keys", b"old").unwrap();
        let changes: [fn(&Store); 2] = [
            |s| s.save_secret("agent-keys", b"new").unwrap(),
            |s| assert!(s.clear_secret("agent-keys").unwrap()),
        ];
        for (change, then) in changes.into_iter().zip([Some(&b"new"[..]), None]) {
            let held = vault.lock().unwrap();
            let before = vault.load_secret("agent-keys").unwrap();
            let waiting = {
                let store = vault.clone();
                std::thread::spawn(move || change(&store))
            };
            std::thread::sleep(Duration::from_millis(300));
            assert!(!waiting.is_finished(), "it waits for the store");
            assert_eq!(vault.load_secret("agent-keys").unwrap(), before);
            drop(held);
            waiting.join().unwrap();
            assert_eq!(vault.load_secret("agent-keys").unwrap().as_deref(), then);
        }
    }

    #[test]
    fn a_vault_store_adopts_the_files_key_only_when_asked() {
        let home = tempfile::tempdir().unwrap();
        let vault = Store::TestKeychain(home.path().join("vault"));
        let file = Store::File(home.path().join("credentials.json"));
        vault.save_secret("device-key", b"signed-key").unwrap();
        file.save_secret("device-key", b"unsigned-key").unwrap();
        // Both builds made a key: the vault's own wins on load, the file's
        // is the alternate.
        assert_eq!(
            vault
                .load_secret_in("device-key", home.path())
                .unwrap()
                .as_deref(),
            Some(&b"signed-key"[..])
        );
        assert_eq!(
            vault
                .load_alternate_secret_in("device-key", home.path())
                .unwrap()
                .as_deref(),
            Some(&b"unsigned-key"[..])
        );
        // Adopting moves the file's key in and deletes the file.
        vault
            .adopt_alternate_secret_in("device-key", home.path())
            .unwrap();
        assert_eq!(
            vault
                .load_secret_in("device-key", home.path())
                .unwrap()
                .as_deref(),
            Some(&b"unsigned-key"[..])
        );
        assert!(!home.path().join("device-key").exists());
        // A file that cannot be adopted leaves the vault's own key in place.
        std::fs::write(home.path().join("device-key"), "not base64!").unwrap();
        assert!(
            vault
                .adopt_alternate_secret_in("device-key", home.path())
                .is_err()
        );
        assert_eq!(
            vault.load_secret("device-key").unwrap().as_deref(),
            Some(&b"unsigned-key"[..])
        );
        // A broken file is left alone and not moved.
        std::fs::write(home.path().join("device-key"), "not base64!").unwrap();
        vault.clear_secret("device-key").unwrap();
        assert!(vault.load_secret_in("device-key", home.path()).is_err());
        assert!(home.path().join("device-key").exists());
        // A test vault inside the home never treats its own copy as a file
        // build's.
        let inner = Store::TestKeychain(home.path().to_path_buf());
        assert_eq!(
            inner.file_secret_to_migrate("device-key", home.path()),
            None
        );
        // A file store never migrates.
        assert_eq!(file.file_secret_to_migrate("device-key", home.path()), None);
    }

    #[test]
    fn only_the_default_file_store_outside_tests_reads_the_vault() {
        let d = Path::new("/h/.cua/credentials.json");
        use cua_home::channel::CuaChannel::{Local, Stable};
        assert!(vault_fallback_applies(d, d, None, false, true, Stable));
        assert!(vault_fallback_applies(d, d, Some(" "), false, true, Stable));
        assert!(!vault_fallback_applies(
            d,
            d,
            Some("file"),
            false,
            true,
            Stable
        ));
        assert!(!vault_fallback_applies(d, d, None, true, true, Stable));
        // A temporary CUA_HOME (a test harness, a sandbox) never does.
        assert!(!vault_fallback_applies(d, d, None, false, false, Stable));
        assert!(!vault_fallback_applies(
            Path::new("/elsewhere/credentials.json"),
            d,
            None,
            false,
            true,
            Stable
        ));
        // The Local channel never reads the login Keychain, whatever else holds.
        assert!(!vault_fallback_applies(d, d, None, false, true, Local));
        // This test process never does.
        assert!(!Store::File(cua_home().join("credentials.json")).reads_vault_fallback());
    }

    #[test]
    fn local_never_touches_the_vault_and_stable_still_does() {
        use cua_home::channel::CuaChannel::{Local, Stable};
        // The Local store is the file whatever is asked, signed or not.
        for setting in ["", "file", "keychain", "keyring", "dpapi"] {
            for signed in [false, true] {
                assert!(!wants_vault(setting, Local, signed), "{setting} {signed}");
                assert!(!wants_dpapi(setting, Local), "{setting} {signed}");
            }
        }
        // Stable is unchanged: an explicit vault, Cua-signed macOS, Windows.
        assert!(!wants_vault("file", Stable, true));
        assert!(!wants_vault("dpapi", Stable, true));
        assert_eq!(wants_dpapi("dpapi", Stable), cfg!(target_os = "windows"));
        assert_eq!(wants_dpapi(" DPAPI ", Stable), cfg!(target_os = "windows"));
        assert!(!wants_dpapi("file", Stable));
        assert!(!wants_dpapi("", Stable));
        assert_eq!(
            wants_vault("keychain", Stable, false),
            cfg!(any(target_os = "macos", target_os = "windows"))
        );
        assert_eq!(
            wants_vault("", Stable, true),
            cfg!(any(target_os = "macos", target_os = "windows"))
        );
        assert_eq!(wants_vault("", Stable, false), cfg!(target_os = "windows"));
        // The vault's copy is not read when the fallback does not apply (Local),
        // and is when it does (Stable's unsigned default store).
        let d = Path::new("/h/.cua/credentials.json");
        let touched = std::cell::Cell::new(false);
        let read = || {
            touched.set(true);
            Some("secret".to_string())
        };
        let local = vault_fallback_applies(d, d, None, false, true, Local);
        assert_eq!(vault_fallback_when(local, read), None);
        assert!(!touched.get(), "the Local channel touched the vault");
        let stable = vault_fallback_applies(d, d, None, false, true, Stable);
        assert_eq!(vault_fallback_when(stable, read).as_deref(), Some("secret"));
        assert!(touched.get());
    }

    #[test]
    fn a_discovery_document_must_be_the_issuers_own_and_name_secure_endpoints() {
        let issuer = "https://idp.test/realms/r";
        let doc = |issuer: &str, token: &str| {
            Discovery::parse(
                "https://idp.test/realms/r",
                &serde_json::json!({ "issuer": issuer, "token_endpoint": token }),
            )
        };
        assert!(doc(issuer, "https://idp.test/token").is_ok());
        assert!(doc("https://idp.test/realms/r/", "https://idp.test/token").is_ok());
        assert!(doc("https://other.test/realms/r", "https://idp.test/token").is_err());
        assert!(doc(issuer, "http://idp.test/token").is_err());
        for ok in [
            "https://idp.test/x",
            "http://127.0.0.1:8080/x",
            "http://localhost/x",
            "http://[::1]:1/x",
        ] {
            assert!(is_secure_url(ok), "{ok}");
        }
        for bad in [
            "http://idp.test/x",
            "http://localhost.idp.test/x",
            "http://127.0.0.1@idp.test/x",
            "http://10.0.0.1/x",
            "file:///etc/passwd",
            "javascript:alert(1)",
            "/token",
            "",
        ] {
            assert!(!is_secure_url(bad), "{bad}");
        }
    }

    #[test]
    fn flows_parse() {
        assert_eq!(Flow::parse("pkce").unwrap(), Flow::Browser);
        assert_eq!(Flow::parse("").unwrap(), Flow::Auto);
        assert_eq!(Flow::parse("device").unwrap(), Flow::Device);
        assert!(Flow::parse("x").is_err());
    }

    #[test]
    fn legacy_spaces_session_migrates_into_an_empty_store_once() {
        let d = tempfile::tempdir().unwrap();
        let store = Store::File(d.path().join("credentials.json"));
        std::fs::write(
            d.path().join(LEGACY_SPACES_SESSION),
            r#"{"access_token":"at","refresh_token":"rt","expires_at":4102444800,"email":"a@b.c"}"#,
        )
        .unwrap();
        assert!(store.migrate_legacy(d.path()).unwrap());
        assert!(!d.path().join(LEGACY_SPACES_SESSION).exists());
        let c = store.load().unwrap().unwrap();
        assert_eq!(c.refresh_token.as_deref(), Some("rt"));
        assert!(!c.needs_refresh());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let m = std::fs::metadata(d.path().join("credentials.json")).unwrap();
            assert_eq!(m.permissions().mode() & 0o777, 0o600);
        }
        // With a session already stored, the legacy file is just dropped.
        std::fs::write(
            d.path().join(LEGACY_SPACES_SESSION),
            r#"{"access_token":"other","expires_at":1}"#,
        )
        .unwrap();
        assert!(!store.migrate_legacy(d.path()).unwrap());
        assert_eq!(store.load().unwrap().unwrap().access_token, "at");
        assert!(!d.path().join(LEGACY_SPACES_SESSION).exists());
        assert!(!store.migrate_legacy(d.path()).unwrap());
    }

    #[test]
    fn a_legacy_session_removed_while_waiting_for_the_lock_is_not_restored() {
        let d = tempfile::tempdir().unwrap();
        let store = Store::File(d.path().join("credentials.json"));
        let legacy = d.path().join(LEGACY_SPACES_SESSION);
        std::fs::write(
            &legacy,
            r#"{"access_token":"at","refresh_token":"rt","expires_at":4102444800}"#,
        )
        .unwrap();
        // Another process holds the store: it migrated the file, and the user
        // signed out, before this one got its turn.
        let held = store.lock().unwrap();
        let waiting = {
            let (store, home) = (store.clone(), d.path().to_path_buf());
            std::thread::spawn(move || store.migrate_legacy(&home))
        };
        std::thread::sleep(std::time::Duration::from_millis(300));
        assert!(!waiting.is_finished(), "it waits for the store");
        std::fs::remove_file(&legacy).unwrap();
        drop(held);
        assert!(!waiting.join().unwrap().unwrap());
        assert!(store.load().unwrap().is_none(), "signed out stays so");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn the_check_reports_moved_items_as_the_new_ones_and_blocked_ones_as_old() {
        use macos_keychain::ItemState as S;
        let ready = |recreated| S::Ready { recreated };
        // Moved just now: the check reads the new item and says it moved.
        assert_eq!(
            merge_moved(
                vec![("cua-cli".into(), ready(false))],
                vec![("cua-cli".into(), ready(true))]
            ),
            vec![("cua-cli".into(), ready(true))]
        );
        // The new session was there already; only the device key was blocked:
        // it is listed as needing access, in account order.
        assert_eq!(
            merge_moved(
                vec![("cua-cli".into(), ready(false))],
                vec![("cua-cli.device-key".into(), S::NeedsAccess)]
            ),
            vec![
                ("cua-cli".into(), ready(false)),
                ("cua-cli.device-key".into(), S::NeedsAccess)
            ]
        );
        // Nothing moved: the check as it was.
        assert_eq!(
            merge_moved(vec![("cua-cli".into(), ready(false))], vec![]),
            vec![("cua-cli".into(), ready(false))]
        );
    }

    #[test]
    fn identity_prefers_the_id_token() {
        use base64::Engine;
        let e = |v: &str| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(v);
        let at = format!("h.{}.s", e(r#"{"preferred_username":"u"}"#));
        let it = format!("h.{}.s", e(r#"{"email":"u@x.y","sub":"s1"}"#));
        let mut c = Credentials::from_token_response(
            &serde_json::json!({"access_token": at, "expires_in": 60}),
        )
        .unwrap();
        assert_eq!(c.identity().display().as_deref(), Some("u"));
        c.id_token = Some(it);
        assert_eq!(c.identity().display().as_deref(), Some("u@x.y"));
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn windows_dpapi_store_persists_sessions_and_secrets_encrypted_at_rest() {
        let home = tempfile::tempdir().unwrap();
        let dpapi_dir = home.path().join("dpapi");
        let store = Store::Dpapi(dpapi_dir.clone());
        assert!(store.is_os_protected());
        assert_eq!(store.kind(), "dpapi");
        assert!(store.describe().contains("Windows DPAPI store"));

        // Save a full session larger than CredMan's 2,560-byte cap.
        let mut creds = session(&"a".repeat(2200), 2);
        creds.refresh_token = Some("r".repeat(1600));
        creds.id_token = Some("i".repeat(1200));
        store.save(&creds).unwrap();
        assert!(!home.path().join("credentials.json").exists());

        // Encrypted blob exists and holds zero plaintext token material.
        let blob_path = windows_dpapi::item_path(&dpapi_dir, keyring_service(), KEYRING_ACCOUNT);
        let raw = std::fs::read(&blob_path).unwrap();
        assert!(!String::from_utf8_lossy(&raw).contains(&"a".repeat(64)));
        assert!(!String::from_utf8_lossy(&raw).contains(&"r".repeat(64)));

        // Reopening with a fresh handle reads the exact session back.
        let reopened = Store::Dpapi(dpapi_dir.clone());
        assert_eq!(reopened.load().unwrap(), Some(creds));

        // Named secrets (device-key, agent-keys) round-trip encrypted too.
        reopened
            .save_secret("device-key", b"\x00win-dpapi-device-key\xff")
            .unwrap();
        assert_eq!(
            reopened.load_secret("device-key").unwrap().as_deref(),
            Some(&b"\x00win-dpapi-device-key\xff"[..])
        );
        assert!(reopened.clear_secret("device-key").unwrap());
        assert_eq!(reopened.load_secret("device-key").unwrap(), None);

        // Migrating a plaintext file secret into the DPAPI store deletes the plaintext file.
        let file = Store::File(home.path().join("credentials.json"));
        file.save_secret("device-key", b"migrated-key").unwrap();
        assert!(home.path().join("device-key").is_file());
        assert_eq!(
            reopened
                .load_secret_in("device-key", home.path())
                .unwrap()
                .as_deref(),
            Some(&b"migrated-key"[..])
        );
        assert!(!home.path().join("device-key").exists());

        // Clear removes the encrypted blob and session marker.
        assert!(reopened.clear().unwrap());
        assert!(!blob_path.exists());
        assert!(!home.path().join(SESSION_MARKER).exists());
        assert_eq!(reopened.load().unwrap(), None);
    }
}
