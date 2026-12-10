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
//!   of being refreshed twice.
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
    sync::Arc,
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

/// Whether `e` is [`UNREACHABLE`] (worth another poll).
fn is_unreachable(e: &Error) -> bool {
    matches!(e, Error::Http(m) if m.starts_with(UNREACHABLE))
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
            .map_err(|_| {
                Error::Unauthenticated("stored Cua credentials are invalid; log in again".into())
            })
    }

    /// Whether the access token is expired or within the refresh skew.
    pub fn needs_refresh(&self) -> bool {
        self.expires()
            .map(|e| e <= chrono::Utc::now() + chrono::Duration::seconds(REFRESH_SKEW_SECS))
            .unwrap_or(true)
    }

    /// From an OAuth token endpoint response.
    pub fn from_token_response(v: &serde_json::Value) -> Result<Self> {
        let access = v["access_token"].as_str().ok_or_else(|| {
            Error::Unauthenticated("the identity provider returned no access token".into())
        })?;
        let expires_in = v["expires_in"].as_i64().unwrap_or(300).max(0);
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

/// Under the cua home: which file session ([`Store::import_file_session_in`])
/// was imported into the OS credential vault (its `expires_at`; no token).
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
    fn mark(&self, c: &Credentials) {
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

    fn unmark(&self) {
        let _ = std::fs::remove_file(self.marker_path());
    }

    /// The lock file that serialises token refreshes across processes using
    /// this store (no token material).
    fn refresh_lock_path(&self) -> PathBuf {
        match self {
            Store::File(p) => {
                let name = p
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "credentials".into());
                p.with_file_name(format!(".{name}.refresh.lock"))
            }
            Store::TestKeychain(d) => d.join("refresh.lock"),
            #[cfg(any(target_os = "macos", target_os = "windows"))]
            Store::Keyring => cua_home().join("auth-refresh.lock"),
            #[cfg(target_os = "windows")]
            Store::Dpapi(d) => d
                .parent()
                .map(|p| p.join("auth-refresh.lock"))
                .unwrap_or_else(|| cua_home().join("auth-refresh.lock")),
        }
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
        self.clear()?;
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
        Ok(self.check_keychain(false))
    }

    /// Loads credentials (`None` when there are none). A Cua-signed macOS
    /// build that finds a newer session left by an unsigned build of this
    /// machine (`~/.cua/credentials.json`) imports it first
    /// ([`Store::import_file_session_in`]).
    pub fn load(&self) -> Result<Option<Credentials>> {
        let stored = self.load_stored()?;
        if self.imports_file_session()
            && let Some(c) = self.import_file_session_in(&cua_home(), stored.as_ref())
        {
            return Ok(Some(c));
        }
        Ok(stored)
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

    /// Imports the session an unsigned or ad hoc build of cua left in
    /// `<home>/credentials.json` (such builds use the file store) when it is
    /// newer than `stored` (or there is none), so moving from an ad hoc
    /// build to a Developer ID one keeps you signed in. The file stays
    /// (unsigned `cua` CLIs on this machine still use it). Each file session
    /// is imported once ([`FILE_IMPORT_MARKER`]): signing out of the vault
    /// is not undone by the same file. Returns the imported session.
    fn import_file_session_in(
        &self,
        home: &Path,
        stored: Option<&Credentials>,
    ) -> Option<Credentials> {
        let file = Self::file_session_to_import(home)?;
        let file_expires = file.expires().ok()?;
        let marker = home.join(FILE_IMPORT_MARKER);
        if let Some(k) = stored
            && k.expires().is_ok_and(|e| e >= file_expires)
        {
            return None;
        }
        if let Err(e) = self.save(&file) {
            tracing::warn!("could not import the sign-in from an unsigned build: {e}");
            return None;
        }
        let _ = write_private(
            &marker,
            serde_json::json!({ "expires_at": file.expires_at })
                .to_string()
                .as_bytes(),
        );
        tracing::info!(
            "imported the sign-in from an unsigned build ({}; the file stays)",
            home.join("credentials.json").display()
        );
        Some(file)
    }

    /// The unsigned build's file session under `home`, unless that one was
    /// imported already. Reads no vault (for [`may_have_session`]).
    fn file_session_to_import(home: &Path) -> Option<Credentials> {
        let raw = std::fs::read_to_string(home.join("credentials.json")).ok()?;
        let file: Credentials = serde_json::from_str(&raw).ok()?;
        file.expires().ok()?;
        let imported: Option<String> = std::fs::read_to_string(home.join(FILE_IMPORT_MARKER))
            .ok()
            .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
            .and_then(|v| v["expires_at"].as_str().map(str::to_string));
        (imported.as_deref() != Some(file.expires_at.as_str())).then_some(file)
    }

    fn has_file_session_to_import(&self, home: &Path) -> bool {
        Self::file_session_to_import(home).is_some()
    }

    /// The stored session, as it is.
    fn load_stored(&self) -> Result<Option<Credentials>> {
        let raw = match self {
            Store::File(p) => match std::fs::read_to_string(p) {
                Ok(s) => Some(s),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
                Err(e) => return Err(store_err(e)),
            },
            #[cfg(target_os = "macos")]
            Store::Keyring => match vault_get(keyring_entry()?) {
                Ok(s) => {
                    adopt_read(KEYRING_ACCOUNT, &s);
                    Some(s)
                }
                Err(keyring::Error::NoEntry) => {
                    // A recreate interrupted before its rename left the
                    // session under its staging name: take it back.
                    if macos_keychain::recover_staged(
                        macos_keychain::Keychain::Default,
                        keyring_service(),
                        KEYRING_ACCOUNT,
                    ) {
                        return self.load_stored();
                    }
                    // Not under the current service name: an older build may
                    // have stored it under the legacy one.
                    move_legacy_item(KEYRING_ACCOUNT)?
                }
                Err(e) => return Err(vault_err(e)),
            },
            #[cfg(target_os = "windows")]
            Store::Keyring => match windows_vault().read(keyring_service(), KEYRING_ACCOUNT)? {
                Some(s) => Some(s),
                None => move_legacy_item(KEYRING_ACCOUNT)?,
            },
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
                std::fs::read_to_string(d.join("vault.json")).ok()
            }
        };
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
                return Err(Error::Unauthenticated(
                    "stored Cua credentials are invalid; log in again".into(),
                ));
            }
        };
        c.expires()?;
        // Sessions stored before the marker existed get one on first read.
        if !self.marker_path().is_file() {
            self.mark(&c);
        }
        Ok(Some(c))
    }

    /// Saves credentials.
    pub fn save(&self, c: &Credentials) -> Result<()> {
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

    /// Removes credentials; returns whether any existed.
    pub fn clear(&self) -> Result<bool> {
        self.unmark();
        match self {
            Store::File(p) => match std::fs::remove_file(p) {
                Ok(()) => Ok(true),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
                Err(e) => Err(store_err(e)),
            },
            #[cfg(target_os = "macos")]
            Store::Keyring => {
                let existed = match vault_delete(keyring_entry()?) {
                    Ok(()) => true,
                    Err(keyring::Error::NoEntry) => false,
                    Err(e) => return Err(store_err(e)),
                };
                // Signing out removes the item an older build left too.
                Ok(drop_legacy_item(KEYRING_ACCOUNT) || existed)
            }
            #[cfg(target_os = "windows")]
            Store::Keyring => {
                let existed = windows_vault().delete(keyring_service(), KEYRING_ACCOUNT)?;
                // Signing out removes the item an older build left too.
                Ok(drop_legacy_item(KEYRING_ACCOUNT) || existed)
            }
            #[cfg(target_os = "windows")]
            Store::Dpapi(d) => {
                windows_dpapi::DpapiStore::new(d.clone(), windows_dpapi::SystemDpapi)
                    .delete(keyring_service(), KEYRING_ACCOUNT)
                    .map_err(Error::Store)
            }
            Store::TestKeychain(d) => match std::fs::remove_file(d.join("vault.json")) {
                Ok(()) => Ok(true),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
                Err(e) => Err(store_err(e)),
            },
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

    fn read_secret_text(&self, name: &str) -> Result<Option<String>> {
        let path = self.secret_path(name)?;
        match self {
            #[cfg(target_os = "macos")]
            Store::Keyring => match vault_get(secret_entry(name)?) {
                Ok(s) => {
                    adopt_read(&format!("{KEYRING_ACCOUNT}.{name}"), &s);
                    Ok(Some(s))
                }
                Err(keyring::Error::NoEntry) => {
                    move_legacy_item(&format!("{KEYRING_ACCOUNT}.{name}"))
                }
                Err(e) => Err(vault_err(e)),
            },
            #[cfg(target_os = "windows")]
            Store::Keyring => {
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
            _ => read_optional(&path),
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
        let mut text = self.read_secret_text(name)?;
        if text.is_none() {
            if let Some(legacy) = self.file_secret_to_migrate(name, home) {
                text = self.move_into_vault(name, &legacy)?;
            } else {
                text = self.read_vault_fallback(name);
            }
        }
        text.map(|t| decode_secret(name, &t)).transpose()
    }

    /// Moves the secret at `legacy` into this vault store, returning it.
    fn move_into_vault(&self, name: &str, legacy: &Path) -> Result<Option<String>> {
        let Some(text) = read_optional(legacy)? else {
            return Ok(None);
        };
        // Only a readable secret moves; a broken file stays for inspection.
        decode_secret(name, &text)?;
        self.write_secret_text(name, text.trim())?;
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
        } else if self.read_secret_text(name)?.is_some() {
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
                self.clear_secret(name)?;
                self.move_into_vault(name, &legacy)?;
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

    fn write_secret_text(&self, name: &str, text: &str) -> Result<()> {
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
            name,
            &base64::engine::general_purpose::STANDARD.encode(data),
        )
    }

    /// Removes the named secret; returns whether it existed. (An unsigned
    /// build's file store removes only its file, never the vault's copy.)
    pub fn clear_secret(&self, name: &str) -> Result<bool> {
        let path = self.secret_path(name)?;
        match self {
            #[cfg(target_os = "macos")]
            Store::Keyring => {
                let existed = match vault_delete(secret_entry(name)?) {
                    Ok(()) => true,
                    Err(keyring::Error::NoEntry) => false,
                    Err(e) => return Err(store_err(e)),
                };
                Ok(drop_legacy_item(&format!("{KEYRING_ACCOUNT}.{name}")) || existed)
            }
            #[cfg(target_os = "windows")]
            Store::Keyring => {
                let account = format!("{KEYRING_ACCOUNT}.{name}");
                let existed = windows_vault().delete(keyring_service(), &account)?;
                Ok(drop_legacy_item(&account) || existed)
            }
            #[cfg(target_os = "windows")]
            Store::Dpapi(d) => {
                windows_dpapi::DpapiStore::new(d.clone(), windows_dpapi::SystemDpapi)
                    .delete(keyring_service(), &format!("{KEYRING_ACCOUNT}.{name}"))
                    .map_err(Error::Store)
            }
            _ => match std::fs::remove_file(&path) {
                Ok(()) => Ok(true),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
                Err(e) => Err(store_err(e)),
            },
        }
    }

    /// Moves the Spaces app's former `<cua_home>/spaces-session.json` into
    /// this store when the store is empty, then deletes the old file.
    /// Returns whether a session was migrated.
    pub fn migrate_legacy(&self, cua_home: &Path) -> Result<bool> {
        let legacy = cua_home.join(LEGACY_SPACES_SESSION);
        let Ok(raw) = std::fs::read_to_string(&legacy) else {
            return Ok(false);
        };
        if self.load().ok().flatten().is_some() {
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
                self.save(&Credentials {
                    access_token: l.access_token,
                    refresh_token: l.refresh_token,
                    expires_at: expires.to_rfc3339(),
                    token_type: bearer(),
                    scope: None,
                    id_token: l.id_token,
                })?;
                true
            }
            Err(_) => false,
        };
        let _ = std::fs::remove_file(&legacy);
        Ok(migrated)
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
    let _quiet = macos_keychain::Quiet::new();
    guarded(&BLOCKED_UNTIL, keychain_deadline(), f, blocked)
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

/// Deletes the legacy vault item `account` if there is one this process may
/// delete without a prompt (signing out never asks for a password because of
/// an item nobody uses any more); whether it did. Sign-out calls this next to
/// deleting the current item.
#[cfg(any(target_os = "macos", target_os = "windows"))]
fn drop_legacy_item(account: &str) -> bool {
    // The Local channel has none.
    let Some(legacy) = legacy_keyring_service() else {
        return false;
    };
    #[cfg(target_os = "macos")]
    {
        let _quiet = macos_keychain::Quiet::new();
        VaultEntry::new(legacy, account).is_ok_and(|entry| vault_delete(entry).is_ok())
    }
    #[cfg(target_os = "windows")]
    {
        windows_vault().delete(legacy, account).unwrap_or(false)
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

fn read_optional(path: &Path) -> Result<Option<String>> {
    match std::fs::read_to_string(path) {
        Ok(s) => Ok(Some(s)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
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

/// Keeps a damaged credentials file as `<name>.damaged`, owner-only. Best
/// effort: a copy that cannot be written is not an error (the caller is
/// already reporting the damage).
fn keep_damaged(p: &Path, data: &[u8]) {
    let mut name = p.file_name().unwrap_or_default().to_os_string();
    name.push(".damaged");
    let _ = write_private(&p.with_file_name(name), data);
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

/// OIDC client settings.
#[derive(Clone, Debug)]
pub struct Oidc {
    /// Issuer URL (no trailing slash).
    pub issuer: String,
    /// Public client id.
    pub client_id: String,
    /// Requested scope.
    pub scope: String,
    http: reqwest::Client,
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
            // Shared: a session is read per relay call, and a client per
            // read re-read the OS roots each time (F53).
            http: http::shared(http::Shape {
                connect_timeout: Duration::from_secs(15),
                timeout: Duration::from_secs(60),
                user_agent: Some(concat!("cua-auth/", env!("CARGO_PKG_VERSION"))),
            })
            .expect("http client"),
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

    async fn form(&self, url: &str, form: &[(&str, &str)]) -> Result<(u16, serde_json::Value)> {
        let r = self
            .http
            .post(url)
            .header("accept", "application/json")
            .form(form)
            .send()
            .await
            .map_err(net_err)?;
        let status = r.status().as_u16();
        let text = r.text().await.map_err(http_err)?;
        let v = serde_json::from_str(&text)
            .unwrap_or_else(|_| serde_json::json!({ "error_description": text }));
        Ok((status, v))
    }

    /// Fetches the discovery document.
    pub async fn discover(&self) -> Result<Discovery> {
        let url = format!("{}/.well-known/openid-configuration", self.issuer);
        let r = self.http.get(&url).send().await.map_err(net_err)?;
        if !r.status().is_success() {
            return Err(Error::Http(format!(
                "OIDC discovery failed (HTTP {})",
                r.status().as_u16()
            )));
        }
        let v: serde_json::Value = r.json().await.map_err(http_err)?;
        let s = |k: &str| v[k].as_str().map(str::to_string);
        Ok(Discovery {
            token_endpoint: s("token_endpoint").ok_or_else(incomplete)?,
            authorization_endpoint: s("authorization_endpoint"),
            device_authorization_endpoint: s("device_authorization_endpoint"),
            revocation_endpoint: s("revocation_endpoint"),
        })
    }

    /// Exchanges the refresh token.
    pub async fn refresh(&self, c: &Credentials) -> Result<Credentials> {
        let Some(rt) = &c.refresh_token else {
            return Err(Error::Unauthenticated(
                "your session cannot be refreshed; run 'cua auth login' again".into(),
            ));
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
            let msg = describe(&v, "your session expired; run 'cua auth login' again");
            // Only a refusal of the grant itself (`invalid_grant`, or a 401)
            // means the session is dead. Throttling, timeouts and other 4xx
            // or 5xx answers are transient and must never sign the user out.
            let dead = status == 401 || (status == 400 && v["error"] == "invalid_grant");
            return Err(if dead {
                Error::Unauthenticated(msg)
            } else {
                Error::Http(msg)
            });
        }
        let mut n = Credentials::from_token_response(&v)?;
        if n.refresh_token.is_none() {
            n.refresh_token = c.refresh_token.clone();
        }
        if n.id_token.is_none() {
            n.id_token = c.id_token.clone();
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

fn describe(v: &serde_json::Value, fallback: &str) -> String {
    v["error_description"]
        .as_str()
        .or_else(|| v["error"].as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or(fallback)
        .to_string()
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
    let r = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(15))
        .build()
        .map_err(|e| e.to_string())?
        .get(&url)
        .send()
        .await
        .map_err(|e| format!("could not reach the identity provider: {e}"))?;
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
            interval: v["interval"].as_u64().unwrap_or(5).max(1),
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
        self.complete_with(|_| Ok(())).await
    }

    /// Waits for the user to finish, then runs `save` on the tokens before
    /// the browser's page is answered: the page says "You're signed in" only
    /// once the session is kept, and "couldn't save" when `save` fails (a
    /// locked keychain, a denied prompt), never success for a sign-in the
    /// app then reports as failed. `save`'s error is returned as is.
    pub async fn complete_with<F>(self, save: F) -> Result<Credentials>
    where
        F: FnOnce(&Credentials) -> Result<()>,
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
                let kept = creds.and_then(|c| save(&c).map(|()| c));
                let (status, outcome) = match &kept {
                    Ok(c) => ("200 OK", Outcome::SignedIn(c.identity().email)),
                    Err(_) if exchanged_ok => ("500 Internal Server Error", Outcome::NotSaved),
                    Err(_) if invalid_grant => ("400 Bad Request", Outcome::Expired),
                    Err(_) => ("502 Bad Gateway", Outcome::Failed),
                };
                respond_page(&mut browser, status, &outcome, to).await;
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
                // A network drop or the provider's own trouble (5xx) while
                // the person confirms is retried until the code expires; it
                // is the error then, never a silent "expired".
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
                        Ok((200, v)) => {
                            let c = Credentials::from_token_response(&v)?;
                            save(&c)?;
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
                            _ => {
                                return Err(token_refusal(
                                    status,
                                    &v,
                                    &format!("token request failed (HTTP {status})"),
                                ));
                            }
                        },
                        Err(e) if is_unreachable(&e) => last = Some(e),
                        Err(e) => return Err(e),
                    }
                    if tokio::time::Instant::now() >= deadline {
                        break;
                    }
                    tokio::select! {
                        biased;
                        () = cancel.cancelled() => return Err(stopped()),
                        () = tokio::time::sleep(unit * interval as u32) => {}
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

/// Serves the loopback redirect until a request carries our `state` and a
/// code (or an error). Bounded in connections and bytes. Returns the code
/// and the browser's connection, answered once the code is exchanged.
async fn await_callback(
    listener: &tokio::net::TcpListener,
    state: &str,
    to: Option<&ReturnTo>,
) -> Result<(String, tokio::net::TcpStream)> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    for _ in 0..64 {
        let (mut sock, _) = listener.accept().await.map_err(http_err)?;
        let mut buf = Vec::new();
        let mut tmp = [0u8; 2048];
        // Request line and headers only (GET has no body); 16 KiB cap.
        while !buf.windows(4).any(|w| w == b"\r\n\r\n") && buf.len() < 16 * 1024 {
            match tokio::time::timeout(Duration::from_secs(10), sock.read(&mut tmp)).await {
                Ok(Ok(0)) | Ok(Err(_)) | Err(_) => break,
                Ok(Ok(n)) => buf.extend_from_slice(&tmp[..n]),
            }
        }
        let head = String::from_utf8_lossy(&buf).to_string();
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
                .cloned()
                .unwrap_or_else(|| e.clone());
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
/// How often the background keep-alive checks the session.
const KEEP_ALIVE_INTERVAL: Duration = Duration::from_secs(120);
/// The keep-alive refreshes when the access token expires within this.
const KEEP_ALIVE_WINDOW: Duration = Duration::from_secs(300);

/// An exclusive advisory file lock held while refreshing, shared by every
/// process that uses the same store. Released on drop (or process exit).
struct RefreshLock(#[allow(dead_code)] std::fs::File);

impl RefreshLock {
    async fn acquire(store: &Store) -> Result<Self> {
        let path = store.refresh_lock_path();
        tokio::task::spawn_blocking(move || {
            cua_home::guard_write(&path).map_err(store_err)?;
            if let Some(d) = path.parent() {
                std::fs::create_dir_all(d).map_err(store_err)?;
            }
            let f = std::fs::OpenOptions::new()
                .create(true)
                .truncate(false)
                .write(true)
                .open(&path)
                .map_err(store_err)?;
            let deadline = std::time::Instant::now() + REFRESH_LOCK_WAIT;
            loop {
                match f.try_lock() {
                    Ok(()) => return Ok(Self(f)),
                    Err(std::fs::TryLockError::WouldBlock) => {
                        if std::time::Instant::now() >= deadline {
                            // Transient: the other refresh is still running.
                            return Err(Error::Http(
                                "another Cua process is refreshing the session; try again".into(),
                            ));
                        }
                        std::thread::sleep(Duration::from_millis(25));
                    }
                    Err(std::fs::TryLockError::Error(e)) => return Err(store_err(e)),
                }
            }
        })
        .await
        .map_err(store_err)?
    }
}

/// The shared, refreshing user session.
pub struct Session {
    oidc: Oidc,
    store: Store,
    cached: tokio::sync::Mutex<Option<Credentials>>,
    /// A refresh succeeded but the store refused the write: the cached copy
    /// holds the only valid (rotated) refresh token and must be saved again.
    unsaved: std::sync::atomic::AtomicBool,
}

impl Session {
    /// On `store`, using `oidc` for refresh and revocation.
    pub fn new(oidc: Oidc, store: Store) -> Self {
        Self {
            oidc,
            store,
            cached: tokio::sync::Mutex::new(None),
            unsaved: std::sync::atomic::AtomicBool::new(false),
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
        &self.store
    }

    /// The OIDC client.
    pub fn oidc(&self) -> &Oidc {
        &self.oidc
    }

    /// The stored credentials (no network).
    pub fn credentials(&self) -> Result<Option<Credentials>> {
        self.store.load()
    }

    /// Who is signed in (no network).
    pub fn identity(&self) -> Option<Identity> {
        match self.store.load() {
            Ok(c) => c.map(|c| c.identity()),
            // A store that cannot be read right now (locked keychain after
            // sleep) is not a sign-out: report the last identity seen.
            Err(_) => self
                .cached
                .try_lock()
                .ok()
                .and_then(|g| g.as_ref().map(|c| c.identity())),
        }
    }

    /// Starts a sign-in.
    pub async fn begin_login(&self, flow: Flow) -> Result<PendingLogin> {
        begin_login(&self.oidc, flow).await
    }

    /// Stores freshly issued credentials.
    pub async fn install(&self, c: Credentials) -> Result<Identity> {
        self.store.save(&c)?;
        let id = c.identity();
        *self.cached.lock().await = Some(c);
        Ok(id)
    }

    /// Waits for `login`, stores the session, and returns who signed in.
    /// The session is saved before the browser's page is answered, so a
    /// store that refuses the write (a locked keychain, a denied prompt)
    /// shows as "couldn't save" there too, never as "You're signed in".
    pub async fn finish_login(&self, login: PendingLogin) -> Result<Identity> {
        let c = login.complete_with(|c| self.store.save(c)).await?;
        let id = c.identity();
        *self.cached.lock().await = Some(c);
        Ok(id)
    }

    /// Reads the store (the source of truth: another process may have
    /// signed out, or refreshed and rotated the tokens). A store that cannot
    /// be read right now (locked keychain, I/O error) falls back to the last
    /// good copy and is never read as signed out.
    fn read_stored(&self, guard: &mut Option<Credentials>) -> Result<Credentials> {
        use std::sync::atomic::Ordering::SeqCst;
        if self.unsaved.load(SeqCst)
            && let Some(c) = guard.clone()
        {
            // The store still holds the superseded refresh token.
            if self.store.save(&c).is_ok() {
                self.unsaved.store(false, SeqCst);
            }
            return Ok(c);
        }
        match self.store.load() {
            Ok(Some(c)) => Ok(c),
            Ok(None) => {
                *guard = None;
                Err(Error::NotLoggedIn)
            }
            Err(Error::Store(e)) => guard.clone().ok_or(Error::Store(e)),
            Err(e) => Err(e),
        }
    }

    /// Saves rotated credentials, retrying; if the store keeps refusing, the
    /// cached copy is kept and saved again on the next call.
    async fn persist(&self, c: &Credentials) {
        for attempt in 0..4u64 {
            if self.store.save(c).is_ok() {
                self.unsaved
                    .store(false, std::sync::atomic::Ordering::SeqCst);
                return;
            }
            tokio::time::sleep(Duration::from_millis(100 * (attempt + 1))).await;
        }
        self.unsaved
            .store(true, std::sync::atomic::Ordering::SeqCst);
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
    pub async fn access_token(&self, force: bool) -> Result<String> {
        let mut guard = self.cached.lock().await;
        let stored = self.read_stored(&mut guard)?;
        let rotated = guard
            .as_ref()
            .is_some_and(|c| c.access_token != stored.access_token);
        if !stored.needs_refresh() && (!force || rotated) {
            let t = stored.access_token.clone();
            *guard = Some(stored);
            return Ok(t);
        }
        let _lock = RefreshLock::acquire(&self.store).await?;
        // Another process may have refreshed while we waited for the lock.
        let current = self.read_stored(&mut guard)?;
        if current.access_token != stored.access_token && !current.needs_refresh() {
            let t = current.access_token.clone();
            *guard = Some(current);
            return Ok(t);
        }
        match self.oidc.refresh(&current).await {
            Ok(n) => {
                // Persist before anything else: the old refresh token is
                // already spent.
                self.persist(&n).await;
                let t = n.access_token.clone();
                *guard = Some(n);
                Ok(t)
            }
            Err(Error::Unauthenticated(m)) => {
                // The grant is dead. Clear only a store that still holds the
                // refused session; one a sign-in just replaced is kept.
                match self.store.load() {
                    Ok(Some(now)) if now != current => {
                        if !now.needs_refresh() {
                            let t = now.access_token.clone();
                            *guard = Some(now);
                            return Ok(t);
                        }
                        *guard = None;
                        Err(Error::Unauthenticated(m))
                    }
                    Ok(Some(_)) => {
                        *guard = None;
                        // Said once, where the daemon logs: the session that
                        // disappears is one the provider refused.
                        tracing::warn!(
                            "the stored Cua session was refused when refreshing ({m}); removed it, sign in again"
                        );
                        let _ = self.store.clear();
                        Err(Error::Unauthenticated(m))
                    }
                    // Unreadable store: not proof the session is gone.
                    Err(_) => Err(Error::Http(m)),
                    Ok(None) => {
                        *guard = None;
                        Err(Error::NotLoggedIn)
                    }
                }
            }
            Err(e) => Err(e),
        }
    }

    /// Refreshes now when the access token expires within `window`, so a
    /// session that is not otherwise used stays alive. Errors are transient
    /// or already signed-out; callers ignore them.
    pub async fn refresh_if_due(&self, window: Duration) -> Result<()> {
        let due = match self.store.load() {
            Ok(Some(c)) => c.expires().map_or(true, |e| {
                e <= chrono::Utc::now() + chrono::Duration::from_std(window).unwrap_or_default()
            }),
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
        let c = self.store.load().ok().flatten()?;
        let scope = c.scope?;
        Some(scope.split_whitespace().any(|s| s == "offline_access"))
    }

    /// Revokes (best effort) and clears the session. Returns whether a
    /// session existed and whether the issuer confirmed revocation.
    pub async fn logout(&self) -> Result<(bool, bool)> {
        let c = self.store.load().ok().flatten();
        *self.cached.lock().await = None;
        let Some(c) = c else {
            let _ = self.store.clear();
            return Ok((false, false));
        };
        let revoked = self.oidc.revoke(&c).await.unwrap_or(false);
        self.store.clear()?;
        Ok((true, revoked))
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn default_scope_asks_for_every_organization() {
        let scopes: Vec<&str> = super::DEFAULT_SCOPE.split_whitespace().collect();
        assert!(scopes.contains(&"organization:*"));
        assert!(scopes.contains(&"offline_access"));
        assert_eq!(
            super::Oidc::new("https://i.example", "c").scope,
            super::DEFAULT_SCOPE
        );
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
        vault.load_stored().unwrap().map(|c| c.access_token)
    }

    /// Moving from an ad hoc build (file store) to a Developer ID one (the
    /// vault): its newer session comes in once, the file stays, and a
    /// newer vault session or a sign-out is never overwritten by it.
    #[test]
    fn a_signed_build_imports_the_newer_session_an_unsigned_one_left() {
        let home = tempfile::tempdir().unwrap();
        let vault = Store::TestKeychain(home.path().join("vault"));
        let file = home.path().join("credentials.json");
        // No file: nothing.
        assert!(vault.import_file_session_in(home.path(), None).is_none());
        assert!(!vault.has_file_session_to_import(home.path()));
        // A broken file: nothing (and it stays).
        std::fs::write(&file, "{not json").unwrap();
        assert!(vault.import_file_session_in(home.path(), None).is_none());
        // The ad hoc build's session; the vault has none.
        write_private(
            &file,
            serde_json::to_string(&session("adhoc", 1))
                .unwrap()
                .as_bytes(),
        )
        .unwrap();
        let got = vault.import_file_session_in(home.path(), None).unwrap();
        assert_eq!(got.access_token, "adhoc");
        assert_eq!(vault_token(&vault).as_deref(), Some("adhoc"));
        assert!(file.is_file(), "the file stays for unsigned CLIs");
        let marker = std::fs::read_to_string(home.path().join(FILE_IMPORT_MARKER)).unwrap();
        assert!(
            !marker.contains("adhoc"),
            "no token in the marker: {marker}"
        );
        // Signed out of the vault: the same file is not imported again.
        assert!(!vault.has_file_session_to_import(home.path()));
        assert!(vault.clear().unwrap());
        assert!(vault.import_file_session_in(home.path(), None).is_none());
        assert_eq!(vault_token(&vault), None);
        // The unsigned build signs in again (a newer file session): it comes in.
        write_private(
            &file,
            serde_json::to_string(&session("adhoc2", 2))
                .unwrap()
                .as_bytes(),
        )
        .unwrap();
        assert!(vault.import_file_session_in(home.path(), None).is_some());
        assert_eq!(vault_token(&vault).as_deref(), Some("adhoc2"));
        // A newer vault session wins over an older file one.
        let newer = session("signed", 5);
        vault.save(&newer).unwrap();
        write_private(
            &file,
            serde_json::to_string(&session("adhoc3", 3))
                .unwrap()
                .as_bytes(),
        )
        .unwrap();
        assert!(
            vault
                .import_file_session_in(home.path(), Some(&newer))
                .is_none()
        );
        assert_eq!(vault_token(&vault).as_deref(), Some("signed"));
        // Only a Cua-signed build's default store imports: never a file
        // store, a test keychain, or an override (and never in tests).
        assert!(!vault.imports_file_session());
        assert!(!Store::File(file.clone()).imports_file_session());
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
            "{",
            "{\"access_token\": \"a",
            "",
            "null",
            "[]",
            "\u{0}\u{1}garbage",
        ] {
            std::fs::write(&path, garbage).unwrap();
            let err = store.load().unwrap_err();
            assert!(
                matches!(err, Error::Unauthenticated(ref m) if m.contains("log in again")),
                "{garbage:?}: {err:?}"
            );
            let kept = d.path().join("credentials.json.damaged");
            assert_eq!(std::fs::read_to_string(&kept).unwrap(), garbage);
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

    #[cfg(any(target_os = "macos", target_os = "windows"))]
    #[test]
    fn the_session_lives_under_a_neutral_service_per_environment() {
        use cua_home::channel::CuaChannel;
        use cua_home::env::CuaEnv;
        // Stable keeps the names it always had.
        let stable = CuaChannel::Stable;
        assert_eq!(CuaEnv::Prod.keyring_service(), "ai.cua.session");
        assert_eq!(CuaEnv::Staging.keyring_service(), "ai.cua.session.staging");
        for env in [CuaEnv::Prod, CuaEnv::Staging] {
            assert_eq!(stable.keychain_service(env), env.keyring_service());
            // The names older builds used are only ever read to move an item.
            assert_eq!(
                stable.legacy_keychain_service(env),
                Some(env.legacy_keyring_service())
            );
            assert_ne!(env.keyring_service(), env.legacy_keyring_service());
        }
        assert_eq!(CuaEnv::Prod.legacy_keyring_service(), "run.cua.ai");
        assert_eq!(
            CuaEnv::Staging.legacy_keyring_service(),
            "staging.run.cua.ai"
        );
    }

    /// The Local channel has its own services, and no legacy one to move
    /// from or to delete: it never touches a name Stable owns.
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    #[test]
    fn the_local_channel_has_its_own_services_and_no_legacy_one() {
        use cua_home::channel::CuaChannel;
        use cua_home::env::CuaEnv;
        let local = CuaChannel::Local;
        assert_eq!(local.keychain_service(CuaEnv::Prod), "ai.cua.session.local");
        assert_eq!(
            local.keychain_service(CuaEnv::Staging),
            "ai.cua.session.local.staging"
        );
        for env in [CuaEnv::Prod, CuaEnv::Staging] {
            assert_eq!(local.legacy_keychain_service(env), None);
            let owned_by_stable = [
                CuaChannel::Stable.keychain_service(env),
                env.legacy_keyring_service(),
            ];
            assert!(!owned_by_stable.contains(&local.keychain_service(env)));
        }
        // This test process is Stable, so the glue reads Stable's names.
        if std::env::var_os("CUA_CHANNEL").is_none() && CuaChannel::build_default().is_none() {
            assert_eq!(keyring_service(), CuaEnv::current().keyring_service());
            assert_eq!(
                legacy_keyring_service(),
                Some(CuaEnv::current().legacy_keyring_service())
            );
        }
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
