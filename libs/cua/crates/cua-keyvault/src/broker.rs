// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The broker: every Keyvault operation, with its authorization.
//!
//! The IPC server calls exactly one broker method per request, passing the
//! kernel-verified [`CallerIdentity`] of the connection. Capture (reading a
//! host app) and delivery (uploading to a Space) are behind [`Backend`] so
//! the daemon supplies the real ones and tests supply fakes; OS user
//! presence (Touch ID or the login password) is behind [`UserPresence`].
//!
//! Authorization summary (design.md 5.4):
//!
//! | Operation | Who |
//! |-----------|-----|
//! | status, request_access, await_decision, teleport (token or rule), release own | any verified caller |
//! | list, describe, audit, grants, rules, pending, disable, revoke, deny, lock, delete, verify passphrase | first party |
//! | init, import, approve, add rule, widen policy, enable, unlock (presence policy), interactive teleport | first party + user presence |

use cua_home::site::host_in_site;
use cua_telemetry::events::{KeyvaultAction, KeyvaultMethod};
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use zeroize::Zeroize;

use crate::audit::{AuditEntry, AuditEvent, Verification};
use crate::caller::CallerIdentity;
use crate::capability::{Action, Capability, Caveat, VerifyContext};
use crate::confusable::{display_safe, display_site};
use crate::crypto::{self, SecretKey};
use crate::model::{
    DEFAULT_GRANT_SECS, DEFAULT_RULE_SECS, Delivery, Grant, ItemKind, ItemMeta, ItemPayload,
    ItemPolicy, MAX_TTL_SECS, PayloadEntry, RuleCaller, Settings, UnattendedRule, UnlockPolicy,
};
use crate::policy::{self, Authority};
use crate::protector::{
    PassphraseProtector, Protector, ProtectorKind, RecoveryKey, RecoveryProtector,
};
use crate::store::{UpsertOutcome, Vault};
use crate::{Error, Result};

/// Pending consent requests per caller (per budget bucket).
pub const MAX_PENDING_PER_CALLER: usize = 3;
/// Access requests per caller (per budget bucket) per minute.
pub const MAX_REQUESTS_PER_MINUTE: usize = 10;
/// Pending consent requests across every caller: an absolute ceiling on how
/// many prompts can be queued at once, so a burst is bounded even if it comes
/// from several distinct verified identities (red-team F9, D1).
pub const MAX_PENDING_GLOBAL: usize = 8;
/// Access requests across every caller per minute: a global consent-prompt
/// rate limit on top of the per-caller one (red-team F9, D1).
pub const MAX_REQUESTS_PER_MINUTE_GLOBAL: usize = 30;
/// The single shared budget bucket every unsigned, ad hoc, `Unknown` or
/// otherwise unverified caller draws from, so spawning many copies of itself at
/// many paths (each a distinct fingerprint) cannot multiply its prompt
/// allowance (red-team F9).
pub const UNTRUSTED_BUDGET: &str = "untrusted:shared";
/// Pending requests expire after this long.
pub const PENDING_TTL_MS: u64 = 10 * 60 * 1000;

/// The rate/pending budget bucket a caller draws from. Team-signed,
/// OS-verified callers (and first parties) each get their own bucket, keyed by
/// their stable fingerprint. Every unverified caller shares one bucket, so it
/// cannot manufacture fresh budgets by relaunching at new paths (red-team F9).
fn budget_key(caller: &CallerIdentity) -> String {
    if caller.first_party || caller.is_verified() {
        caller.fingerprint()
    } else {
        UNTRUSTED_BUDGET.to_string()
    }
}

/// OS user presence: Touch ID, Apple Watch or the login password on macOS.
/// Blocking; the broker calls it on a blocking thread.
pub trait UserPresence: Send + Sync {
    /// Asks the user to confirm `reason`. `Ok` only when they did.
    fn confirm(&self, reason: &str) -> Result<()>;
}

/// A presence gate for tests: always yes or always no, recording reasons.
#[derive(Default)]
pub struct FakePresence {
    /// Answer.
    pub allow: std::sync::atomic::AtomicBool,
    /// Reasons asked, in order.
    pub asked: std::sync::Mutex<Vec<String>>,
}

impl FakePresence {
    /// A gate that answers `allow`.
    pub fn new(allow: bool) -> Self {
        Self {
            allow: std::sync::atomic::AtomicBool::new(allow),
            asked: Default::default(),
        }
    }

    /// Changes the answer.
    pub fn set(&self, allow: bool) {
        self.allow.store(allow, std::sync::atomic::Ordering::SeqCst);
    }
}

impl UserPresence for FakePresence {
    fn confirm(&self, reason: &str) -> Result<()> {
        self.asked.lock().unwrap().push(reason.to_string());
        if self.allow.load(std::sync::atomic::Ordering::SeqCst) {
            Ok(())
        } else {
            Err(Error::PresenceFailed("declined (test)".into()))
        }
    }
}

/// Which vault items (or items to import) a request is about.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Selector {
    /// An existing item.
    Item {
        /// Item id.
        id: String,
    },
    /// Every cookie, storage value and file one site of an app holds
    /// (`app`: `chrome`, `firefox`).
    Site {
        /// Provider id.
        app: String,
        /// Registrable domain (`github.com`).
        site: String,
    },
    /// Everything an app holds that can be delivered (`slack`, `discord`,
    /// `chrome`): its cookies, storage values and files, never passwords.
    App {
        /// Provider id.
        app: String,
    },
    /// The saved password for a site (any browser), used to sign in with
    /// [`Broker::login`]; never delivered.
    Login {
        /// Registrable domain (`github.com`) or a host under it.
        site: String,
    },
}

impl Selector {
    fn matches(&self, item: &ItemMeta) -> bool {
        match self {
            Selector::Item { id } => &item.id == id,
            Selector::Site { app, site } => {
                item.kind.deliverable()
                    && &item.provider_id == app
                    && item
                        .domain
                        .as_deref()
                        .is_some_and(|d| host_in_site(&crate::record::host_of(d), site))
            }
            Selector::App { app } => item.kind.deliverable() && &item.provider_id == app,
            Selector::Login { site } => {
                item.kind == ItemKind::Password
                    && item.domain.as_deref().is_some_and(|d| {
                        let h = crate::record::host_of(d);
                        host_in_site(&h, site) || host_in_site(site, &h)
                    })
            }
        }
    }
}

/// Cookie minimization at capture time.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CookieFilter {
    /// Keep only session cookies (drop every persistent cookie).
    #[serde(default)]
    pub session_only: bool,
    /// Drop persistent cookies that expire more than 30 days out (long-lived
    /// refresh tokens), keeping short sessions.
    #[serde(default)]
    pub drop_long_lived: bool,
}

/// One site to import.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SiteChoice {
    /// Registrable domain.
    pub site: String,
    /// Also carry the site's localStorage / IndexedDB origins.
    #[serde(default)]
    pub include_storage: bool,
    /// Also carry the site's saved passwords (a separate item; needs
    /// `confirm_passwords`).
    #[serde(default)]
    pub include_passwords: bool,
}

/// What to import from a host app.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportSpec {
    /// Provider id (`chrome`, `firefox`, `slack`).
    pub app: String,
    /// Browser profile (name or path); `None` is the default profile.
    #[serde(default)]
    pub profile: Option<String>,
    /// Sites (browsers). Empty with `whole_app: false` imports nothing.
    #[serde(default)]
    pub sites: Vec<SiteChoice>,
    /// The whole app session (Electron apps and CLIs).
    #[serde(default)]
    pub whole_app: bool,
    /// Cookie minimization.
    #[serde(default)]
    pub cookies: CookieFilter,
    /// The user confirmed moving saved passwords (second confirmation).
    #[serde(default)]
    pub confirm_passwords: bool,
    /// An explicit bundle-relative path selection for `whole_app` (any
    /// provider, not only a browser): the same `rel_path`s a manifest's
    /// items carry and a direct (non-Keyvault) teleport's consent screen
    /// already lets a caller pick. `None` keeps the existing default (a
    /// browser's login-only selection, or everything the provider offers);
    /// `Some` is used exactly as given and must name something: an empty
    /// selection is refused before the user is asked. Lets a caller that already
    /// computed its own selection -- [`Broker::import_and_teleport`], used
    /// by `Space::teleport` and `cua teleport push` -- route through the
    /// same capture the Keyvault's own import uses, instead of a second,
    /// independent selection mechanism.
    #[serde(default)]
    pub paths: Option<Vec<String>>,
    /// The registrable domains whose cookies, storage values and passwords
    /// to keep, the review sheet's per-domain choice. `None` keeps
    /// everything the capture read (or what `sites` names); `Some` keeps
    /// only these, even if empty.
    #[serde(default)]
    pub domains: Option<Vec<String>>,
    /// Also read the browser's saved passwords for `domains` (every site when
    /// `None`) and deliver them. Only the review's explicit choice sets this;
    /// it needs `confirm_passwords`, and the passwords are re-encrypted for
    /// the destination browser's own key.
    #[serde(default)]
    pub passwords: bool,
    /// The registrable domains whose saved passwords to read (the review's
    /// own per-site choice of passwords); `None`: those of `domains`. An
    /// empty choice reads none, never every site.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub password_domains: Option<Vec<String>>,
}

/// One domain a browser holds secrets for, as the inventory shows it:
/// counts only, never values.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DomainInventory {
    /// Registrable domain (`github.com`).
    pub domain: String,
    /// Cookies.
    #[serde(default)]
    pub cookies: u32,
    /// Cookies without an expiry (they die with the browser session).
    #[serde(default)]
    pub session_cookies: u32,
    /// localStorage values.
    #[serde(default)]
    pub local_storage: u32,
    /// Saved passwords.
    #[serde(default)]
    pub passwords: u32,
    /// Looks like it keeps a sign-in (a session or auth cookie): what a
    /// minimal teleport carries.
    #[serde(default)]
    pub signin: bool,
    /// An identity provider (its session unlocks other apps).
    #[serde(default)]
    pub identity_provider: bool,
    /// Cookies this build cannot read (Chrome's app-bound encryption): listed
    /// so a review can grey them out and say why, never sent.
    #[serde(default)]
    pub unavailable: u32,
    /// Why they cannot be read (empty when none).
    #[serde(default)]
    pub unavailable_reason: String,
}

/// Whether the OS lets Cua do one thing a teleport needs.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Access {
    /// Allowed, or not needed.
    Granted,
    /// The OS refused it.
    Denied,
    /// Only known by trying (macOS decides Automation on first use).
    #[default]
    Unknown,
}

/// One check of a [`Readiness`]: the state and a sentence a person can act on
/// (empty when there is nothing to do).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadinessCheck {
    /// The state.
    #[serde(default)]
    pub state: Access,
    /// What it means and what to do, in plain words.
    #[serde(default)]
    pub say: String,
}

/// A browser profile, for the picker.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BrowserProfile {
    /// Directory name (`Default`, `Profile 1`): what `profile` takes.
    pub dir: String,
    /// The name the person gave it, or the directory name.
    pub name: String,
    /// The account signed in to it, when the browser knows.
    #[serde(default)]
    pub account: Option<String>,
    /// The browser used it last.
    #[serde(default)]
    pub last_used: bool,
}

/// Whether a teleport of an app can work now, checked without reading any
/// secret and without asking for presence: what the OS allows, and which
/// profiles exist. The checks run in the daemon, the process that reads the
/// app, because OS permissions belong to it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Readiness {
    /// Provider id.
    pub provider_id: String,
    /// App display name.
    pub app_display: String,
    /// The profile checked: the one asked for, else the last used.
    #[serde(default)]
    pub profile: Option<String>,
    /// The profile a teleport reads when none is named.
    #[serde(default)]
    pub default_profile: Option<String>,
    /// Every profile, `Default` first (empty for an app without profiles).
    #[serde(default)]
    pub profiles: Vec<BrowserProfile>,
    /// Reading the app's files (Full Disk Access on macOS).
    #[serde(default)]
    pub files: ReadinessCheck,
    /// Reading the app's open tabs (Automation on macOS).
    #[serde(default)]
    pub tabs: ReadinessCheck,
    /// The checked profile has no sign-in data (empty or wrong profile).
    #[serde(default)]
    pub profile_empty: bool,
}

/// What a host app offers.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Inventory {
    /// Provider id.
    pub provider_id: String,
    /// App display name.
    pub app_display: String,
    /// Profile read.
    #[serde(default)]
    pub profile: Option<String>,
    /// Domains with secrets, with counts. Empty for an app that is not a
    /// browser. Nothing is selected by default.
    #[serde(default)]
    pub domains: Vec<DomainInventory>,
    /// Notes.
    #[serde(default)]
    pub notes: Vec<String>,
}

/// A captured item, ready to store.
#[derive(Clone, Debug)]
pub struct Captured {
    /// Metadata (`id`, `rev`, digest and timestamps are assigned by the
    /// store).
    pub meta: ItemMeta,
    /// Payload.
    pub payload: ItemPayload,
}

/// A completed delivery.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeliveryOutcome {
    /// Receiver import id.
    pub import_id: String,
    /// What the receiver imported.
    #[serde(default)]
    pub imported: Vec<String>,
    /// What it skipped.
    #[serde(default)]
    pub skipped: Vec<String>,
    /// Whether the app was launched.
    #[serde(default)]
    pub launched: bool,
}

/// Where a direct teleport ([`Broker::import_and_teleport_with_progress`])
/// is, so the UI can say what is happening (and why macOS asks for the
/// Keychain) instead of showing a bare progress bar. Never carries a value.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "stage", rename_all = "snake_case")]
pub enum TeleportStage {
    /// Reading the app's sign-in on this machine (the OS may ask for
    /// Keychain access).
    Reading,
    /// Sealing what was read into the vault (the review's "Save to
    /// Keyvault").
    Saving,
    /// Packing the bundle for the Space.
    Packing,
    /// Uploading it: bytes the Space has of the total.
    Uploading {
        /// Bytes sent.
        done: u64,
        /// Bytes in all.
        total: u64,
    },
    /// The Space is importing it.
    Importing,
}

/// Receives [`TeleportStage`]s (from any task).
pub type StageSink = Arc<dyn Fn(TeleportStage) + Send + Sync>;

/// A Space the broker acts on: the name it was asked for and the instance id
/// that name resolved to when the action was authorized.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Target {
    /// The name (or canonical id) the caller used.
    pub name: String,
    /// Its instance id ([`Backend::resolve_target`]).
    pub id: String,
}

/// How a Space ended ([`Broker::retire_target`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TargetEnd {
    /// It was deleted, with every copy in it.
    Deleted,
    /// It is about to be forgotten, but runs on and still answers: its
    /// copies are wiped first.
    Forgotten,
    /// It can't be reached any more, and copies may remain in it.
    Unreachable,
}

/// What the user chose for one delivery, beyond what it carries. The default
/// is the strict choice, and the one a request that says nothing gets.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DeliveryOptions {
    /// Ask the Space to close a running instance of the app before importing.
    pub close_running_app: bool,
    /// The user saw that this Space cannot take a sealed delivery, so the Cua
    /// relay could read it, and accepted that for this delivery alone.
    /// Without it an unsealed delivery over the relay is refused
    /// ([`Backend::deliver`]). Only a first-party request without a token may
    /// set it, and it always asks for user presence: a grant or a rule never
    /// carries it.
    pub relay_plaintext_ack: bool,
}

/// Capture and delivery, supplied by the daemon (and by fakes in tests).
#[async_trait::async_trait]
pub trait Backend: Send + Sync {
    /// Resolves a target Space name to its instance id: random, made for
    /// this one Space and never used again, so a Space renamed or made again
    /// under the name has another. Grants, rules and deliveries are bound to
    /// it, and every use resolves the name again and compares, so a name
    /// that now is a different Space fails closed (red-team F1). Fails when
    /// the target does not resolve to a Space the operator controls. The
    /// broker refuses an answer that is only a name or an address
    /// ([`crate::model::is_instance_id`]).
    fn resolve_target(&self, name: &str) -> Result<String>;
    /// The provider id the items of `app` carry (Microsoft Edge's are
    /// `chrome`).
    fn provider_id(&self, app: &str) -> String {
        app.to_string()
    }
    /// Lists what `app` offers (read-only; never values). Blocking.
    fn inventory(&self, app: &str, profile: Option<&str>) -> Result<Inventory>;
    /// Whether a teleport of `app` can work now: OS permissions and profiles,
    /// looked at only (no value is read). Blocking. The default knows
    /// nothing, which reads as "nothing to report".
    fn readiness(&self, app: &str, profile: Option<&str>) -> Result<Readiness> {
        Ok(Readiness {
            provider_id: app.to_string(),
            profile: profile.map(str::to_string),
            ..Default::default()
        })
    }
    /// Captures the chosen items. Blocking. Called only after user presence.
    fn capture(&self, spec: &ImportSpec) -> Result<Vec<Captured>>;
    /// Builds one bundle from the entries a codec made of same-provider
    /// records and imports it into `target`; the receiver wipes it on its
    /// own at `expires_ms`. `scope` is `tabs` or `full`. Must refuse when
    /// the Space it reaches is not `target.id`, and must refuse to send over
    /// the Cua relay what it could not seal to the Space: only the backend
    /// sees the connection, so the broker cannot check this itself.
    async fn deliver(
        &self,
        target: &Target,
        provider_id: &str,
        scope: &str,
        entries: Vec<PayloadEntry>,
        expires_ms: u64,
    ) -> Result<DeliveryOutcome>;
    /// [`Self::deliver`], telling `stage` when it packs, uploads (with
    /// bytes) and the Space imports. The default reports nothing.
    async fn deliver_with_progress(
        &self,
        target: &Target,
        provider_id: &str,
        scope: &str,
        entries: Vec<PayloadEntry>,
        expires_ms: u64,
        stage: StageSink,
    ) -> Result<DeliveryOutcome> {
        let _ = stage;
        self.deliver(target, provider_id, scope, entries, expires_ms)
            .await
    }
    /// [`Self::deliver_with_progress`], also asking the receiver to launch the
    /// imported app in the Space's logged-in GUI session (`launch`). The
    /// default ignores `launch` (a backend that cannot launch reports
    /// `launched: false` in its [`DeliveryOutcome`]).
    #[allow(clippy::too_many_arguments)]
    async fn deliver_launching(
        &self,
        target: &Target,
        provider_id: &str,
        scope: &str,
        entries: Vec<PayloadEntry>,
        expires_ms: u64,
        stage: StageSink,
        launch: bool,
    ) -> Result<DeliveryOutcome> {
        let _ = launch;
        self.deliver_with_progress(target, provider_id, scope, entries, expires_ms, stage)
            .await
    }
    /// The delivery the broker makes: launching the app or not, with the
    /// user's [`DeliveryOptions`]. An unsealed delivery over the relay may go
    /// out only with [`DeliveryOptions::relay_plaintext_ack`]. The default is
    /// for a backend without these options: it delivers as if none were set,
    /// so it still refuses that delivery.
    #[allow(clippy::too_many_arguments)]
    async fn deliver_with_options(
        &self,
        target: &Target,
        provider_id: &str,
        scope: &str,
        entries: Vec<PayloadEntry>,
        expires_ms: u64,
        stage: StageSink,
        launch: bool,
        options: DeliveryOptions,
    ) -> Result<DeliveryOutcome> {
        let _ = options;
        if launch {
            self.deliver_launching(
                target,
                provider_id,
                scope,
                entries,
                expires_ms,
                stage,
                launch,
            )
            .await
        } else {
            self.deliver_with_progress(target, provider_id, scope, entries, expires_ms, stage)
                .await
        }
    }
    /// Wipes an earlier import from the Space whose instance id is
    /// `target_id`, whatever it is called now; `NotFound` when that Space is
    /// gone. `None` (a delivery from before ids were kept) goes by the name
    /// `target`.
    async fn wipe(
        &self,
        target: &str,
        target_id: Option<&str>,
        import_id: &str,
    ) -> Result<Vec<String>>;
    /// Tells the UI a consent request is waiting (open the Keyvault page).
    fn notify_consent(&self, _pending: &PendingView) {}
    /// The icons of `sites` from the source app's own local store, as
    /// `(site, png)`. Never from the network. Blocking. The default has none.
    fn favicons(
        &self,
        _app: &str,
        _profile: Option<&str>,
        _sites: &[String],
    ) -> Result<Vec<(String, Vec<u8>)>> {
        Ok(Vec::new())
    }
    /// Reads a browser profile's saved passwords, one
    /// [`ItemKind::SitePasswords`] item per site whose payload holds only
    /// [`crate::model::LOGINS_ENTRY`]. Blocking. Called only after user
    /// presence.
    fn capture_passwords(&self, _spec: &PasswordImportSpec) -> Result<Vec<Captured>> {
        Err(Error::Unsupported(
            "this Keyvault cannot import saved passwords".into(),
        ))
    }
    /// Signs in to `fill.url` in `target`'s browser with the saved login:
    /// types the username and password into the page's login form through
    /// the Space's cua-driver and submits it. Must refuse when the page's
    /// origin is not `fill.origin` or the Space it reaches is not
    /// `target.id`, and must never echo the password.
    async fn fill_login(&self, _target: &Target, _fill: &LoginFill) -> Result<LoginFilled> {
        Err(Error::Unsupported(
            "this Keyvault cannot sign in to sites in a Space".into(),
        ))
    }
    /// The user removed or deleted `space` (its id; `instance` is the
    /// instance id it had, if any): forgets the key it was recognised by.
    fn space_removed(&self, _space: &str, _instance: Option<&str>) {}
}

/// Saved passwords to import from a browser profile.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PasswordImportSpec {
    /// Browser provider id (`chrome`).
    pub app: String,
    /// Profile name or path; `None`: the default profile.
    #[serde(default)]
    pub profile: Option<String>,
    /// Only these sites (registrable domains); empty: every saved site.
    #[serde(default)]
    pub sites: Vec<String>,
}

/// Which browser tab of the target Space to sign in (cua-driver browser
/// ids, from the caller's own `get_browser_state`). All optional: without a
/// tab the Keyvault opens its own browser in the Space.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BrowserRef {
    /// cua-driver lifecycle session label.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
    /// cua-driver browser target id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_id: Option<String>,
    /// cua-driver tab id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tab_id: Option<String>,
}

/// What the backend fills. `Debug` never prints the password; the password
/// is wiped on drop.
#[derive(Clone)]
pub struct LoginFill {
    /// The page to sign in on.
    pub url: String,
    /// The origin the saved login belongs to; the page must be on it.
    pub origin: String,
    /// Username.
    pub username: String,
    /// Password.
    pub password: zeroize::Zeroizing<String>,
    /// The tab to fill, when the caller named one.
    pub browser: BrowserRef,
}

impl std::fmt::Debug for LoginFill {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LoginFill")
            .field("url", &self.url)
            .field("origin", &self.origin)
            .field("username", &crate::model::mask_username(&self.username))
            .field("password", &"<redacted>")
            .field("browser", &self.browser)
            .finish()
    }
}

/// What a fill did (never the password).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoginFilled {
    /// The form was submitted.
    pub submitted: bool,
    /// The tab's URL after the fill.
    #[serde(default)]
    pub page_url: String,
    /// The browser tab it filled (so the caller can keep using it).
    #[serde(default)]
    pub browser: BrowserRef,
}

/// A site-login request.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoginRequest {
    /// Capability token (third parties); `None` uses a rule or, for first
    /// parties, interactive presence.
    #[serde(default)]
    pub token: Option<String>,
    /// The page to sign in on (`https://github.com/login`).
    pub url: String,
    /// Target Space.
    pub target: String,
    /// Which saved username, when the site has several.
    #[serde(default)]
    pub username: Option<String>,
    /// The named agent asking (audit wording only).
    #[serde(default)]
    pub agent: Option<String>,
    /// The tab to fill.
    #[serde(default)]
    pub browser: BrowserRef,
}

impl std::fmt::Debug for LoginRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LoginRequest")
            .field("token", &self.token.as_ref().map(|_| "<redacted>"))
            .field("url", &self.url)
            .field("target", &self.target)
            .field("username", &self.username)
            .field("agent", &self.agent)
            .field("browser", &self.browser)
            .finish()
    }
}

/// What a site login did.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoginOutcome {
    /// Site (registrable domain) of the saved login.
    pub site: String,
    /// The origin signed in to.
    pub origin: String,
    /// The username, masked (`a***@example.test`).
    pub username_hint: String,
    /// The vault item used.
    pub item: String,
    /// How it was authorized.
    pub authority: String,
    /// The fill.
    pub filled: LoginFilled,
}

pub use cua_home::site::origin_of;

/// The host of an origin (`https://a.b:8443` -> `a.b`).
pub fn origin_host(origin: &str) -> String {
    let authority = origin.split_once("://").map(|x| x.1).unwrap_or(origin);
    if let Some(rest) = authority.strip_prefix('[') {
        return rest.split(']').next().unwrap_or_default().to_string();
    }
    authority.split(':').next().unwrap_or_default().to_string()
}

/// A request for access, from any caller.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccessRequest {
    /// What.
    pub selectors: Vec<Selector>,
    /// Where (Space names).
    pub targets: Vec<String>,
    /// Actions (default: teleport). `login` stands alone: such a request
    /// selects saved logins ([`Selector::Login`] or [`Selector::Item`]) and
    /// carries no other action.
    #[serde(default)]
    pub actions: Vec<Action>,
    /// Requested lifetime (default 15 minutes).
    #[serde(default)]
    pub duration_secs: Option<u64>,
    /// Requested uses (default 1).
    #[serde(default)]
    pub uses: Option<u32>,
    /// Why (free text from the app; shown as unverified).
    #[serde(default)]
    pub reason: String,
    /// The app's claimed name (shown as unverified).
    #[serde(default)]
    pub claimed_name: Option<String>,
    /// The named agent this request is for (`ada`), shown in the consent
    /// text. Claimed by the caller, so it narrows the wording, never the
    /// authority: the grant is still bound to the verified caller.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    /// For a whole-app (`Selector::App`) request: the exact bundle-relative
    /// manifest paths the requester selected (the same `rel_path`s
    /// [`ImportSpec::paths`] takes). The request is then for THOSE parts of
    /// the app and nothing else: it never resolves to the items the vault
    /// already holds for the app (they are not keyed by manifest path), so
    /// approval always captures exactly these paths, and the grant covers
    /// only what that capture produced. `None` keeps the whole-app request.
    /// Only a single `Selector::App` may carry it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paths: Option<Vec<String>>,
}

/// Most manifest paths one request may name.
const MAX_REQUEST_PATHS: usize = 256;
/// Longest manifest path a request may name, in bytes.
const MAX_REQUEST_PATH_LEN: usize = 1024;

/// Checks the `paths` a request carries: they narrow exactly one whole-app
/// selector, are plain non-empty relative names, and are bounded.
fn validate_request_paths(req: &AccessRequest) -> Result<()> {
    let Some(paths) = &req.paths else {
        return Ok(());
    };
    if paths.is_empty() {
        return Err(Error::Invalid(
            "an empty path selection is ambiguous: name the parts to send".into(),
        ));
    }
    if paths.len() > MAX_REQUEST_PATHS {
        return Err(Error::Invalid("request too large".into()));
    }
    if !matches!(req.selectors.as_slice(), [Selector::App { .. }]) {
        return Err(Error::Invalid(
            "a path selection narrows exactly one whole-app selector".into(),
        ));
    }
    for p in paths {
        if p.trim().is_empty() || p.len() > MAX_REQUEST_PATH_LEN || p.chars().any(char::is_control)
        {
            return Err(Error::Invalid("a selected path is not valid".into()));
        }
    }
    Ok(())
}

/// Longest name a request may carry (its claimed name, its agent, an app, a
/// site or an item id), in bytes. A host name is at most 253.
const MAX_REQUEST_NAME_LEN: usize = 256;

/// Bounds the names a request carries: they reach the consent prompt and the
/// audit log.
fn validate_request_names(req: &AccessRequest) -> Result<()> {
    let selected = req.selectors.iter().flat_map(|s| match s {
        Selector::Item { id } => [Some(id), None],
        Selector::Site { app, site } => [Some(app), Some(site)],
        Selector::App { app } => [Some(app), None],
        Selector::Login { site } => [Some(site), None],
    });
    let mut names = selected
        .flatten()
        .chain(&req.claimed_name)
        .chain(&req.agent);
    if names.any(|n| n.len() > MAX_REQUEST_NAME_LEN) || req.actions.len() > 8 {
        return Err(Error::Invalid("request too large".into()));
    }
    Ok(())
}

/// Keeps a sign-in request to signing in. Every consent surface describes a
/// request with the `login` action as "sign in to <site>", so an approval must
/// never cover a delivery or an import as well: those are asked for on their
/// own.
fn validate_request_purpose(req: &AccessRequest) -> Result<()> {
    if !req.actions.contains(&Action::Login) {
        return Ok(());
    }
    let only_login = req.actions.iter().all(|a| *a == Action::Login);
    let only_saved = req
        .selectors
        .iter()
        .all(|s| matches!(s, Selector::Login { .. } | Selector::Item { .. }));
    if only_login && only_saved {
        Ok(())
    } else {
        Err(Error::Invalid(
            "ask to sign in separately: a sign-in request names saved logins and no other action"
                .into(),
        ))
    }
}

/// A pending request, as the consent UI sees it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingView {
    /// Request id.
    pub id: String,
    /// Verified caller.
    pub caller: CallerIdentity,
    /// Its fingerprint.
    pub caller_fp: String,
    /// One-line verified identity.
    pub caller_display: String,
    /// The request.
    pub request: AccessRequest,
    /// Existing items it resolves to.
    pub items: Vec<ItemMeta>,
    /// Selectors with no item yet (approval imports them).
    pub needs_import: Vec<Selector>,
    /// Created, Unix ms.
    pub created_ms: u64,
}

/// How the user narrows a request when approving.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApproveOptions {
    /// Keep only these item ids.
    #[serde(default)]
    pub items: Option<Vec<String>>,
    /// Keep only these targets.
    #[serde(default)]
    pub targets: Option<Vec<String>>,
    /// Lifetime.
    #[serde(default)]
    pub duration_secs: Option<u64>,
    /// Uses (`0`: unlimited until expiry).
    #[serde(default)]
    pub uses: Option<u32>,
    /// Import missing site selectors with these options.
    #[serde(default)]
    pub cookies: CookieFilter,
    /// Include storage for imported sites.
    #[serde(default)]
    pub include_storage: bool,
    /// For a whole-app (`Selector::App`) request: the exact bundle-relative
    /// paths to capture, same meaning as [`ImportSpec::paths`]. This is the
    /// approver's OWN choice, set when a human reviews and widens or narrows
    /// what an agent's `teleport_app` request asked for. `None` keeps what
    /// the request itself named ([`AccessRequest::paths`], the selection the
    /// requester made, which the daemon validated), and failing that the
    /// existing default (a provider's login-only selection). An empty
    /// selection is refused, as it is in a request.
    #[serde(default)]
    pub paths: Option<Vec<String>>,
}

/// The answer to a request.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum Decision {
    /// Waiting for the user.
    Pending,
    /// Allowed.
    Granted {
        /// The capability token (bound to the requesting caller).
        token: String,
        /// Grant id.
        grant_id: String,
        /// Items covered.
        items: Vec<String>,
        /// Targets covered.
        targets: Vec<String>,
        /// Expiry, Unix ms.
        not_after_ms: u64,
    },
    /// Declined (or expired).
    Denied {
        /// Why.
        reason: String,
    },
}

/// Whether the caller already confirmed user presence for the WHOLE call
/// this `teleport_inner` is part of (see [`Broker::import_and_teleport`]),
/// so an `Authority::Interactive` delivery must not ask a second time. The
/// public [`Broker::teleport`] always passes [`Self::NotConfirmed`].
#[derive(Clone, Debug, PartialEq, Eq)]
enum PresenceAlready {
    /// Confirmed for the Space with this instance id, with these items named
    /// as brought again. Another Space is refused, and more items ask.
    Confirmed {
        target_id: String,
        carried: BTreeSet<String>,
    },
    NotConfirmed,
}

/// The items a delivery of one provider ships.
struct Shipment {
    provider: String,
    scope: String,
    entries: Vec<PayloadEntry>,
    /// The ones asked for.
    requested: Vec<String>,
    /// The ones an earlier delivery left in the same Space, brought again
    /// because the new import replaces that one.
    carried: Vec<String>,
    /// The payload revision of each item it ships.
    revs: BTreeMap<String, u64>,
    /// The deliveries it replaces.
    superseded: Vec<Delivery>,
}

/// The live deliveries of `provider` in the Space `target_id`: what a new one
/// replaces. One bound to another Space, or to none, is not among them.
fn live_in<'a>(
    meta: &'a crate::model::Meta,
    target_id: &'a str,
    provider: &'a str,
    now: u64,
) -> impl Iterator<Item = &'a Delivery> {
    meta.deliveries.iter().filter(move |d| {
        d.live(now) && d.provider_id == provider && d.target_id.as_deref() == Some(target_id)
    })
}

/// Whether `it` may be brought again to `target`. An allowed name means the
/// Space it was when the user allowed it, so a name that is another Space now
/// allows nothing here, and a renamed Space keeps what it was allowed.
fn may_return_to(it: &ItemMeta, target: &Target) -> bool {
    let allowed = &it.policy.allowed_targets;
    allowed.is_empty()
        || allowed.iter().any(|t| match it.target_ids.get(t) {
            Some(id) => *id == target.id,
            None => *t == target.name,
        })
}

/// What a new delivery of `provider` to `target` has to bring again besides
/// `requested`: the items the ones it replaces hold, that are still in the
/// vault, may still go to this Space, and can be delivered.
///
/// `covered` is set when nobody is asked (a grant or a rule): it says which
/// items that authorization names. Any other item comes along only as the
/// very copy the Space already has, and never one that always asks.
fn carried_items(
    meta: &crate::model::Meta,
    target: &Target,
    provider: &str,
    requested: &[String],
    passwords_ok: bool,
    covered: Option<&dyn Fn(&String) -> bool>,
    now: u64,
) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for d in live_in(meta, &target.id, provider, now) {
        for i in &d.items {
            let Some(it) = meta.items.get(i) else {
                continue;
            };
            let unasked = covered.is_none_or(|covered| {
                covered(i)
                    || (!it.locked() && !it.identity_provider && d.revs.get(i) == Some(&it.rev))
            });
            if unasked
                && may_return_to(it, target)
                && (it.kind.deliverable() || passwords_ok)
                && !requested.contains(i)
                && !out.contains(i)
            {
                out.push(i.clone());
            }
        }
    }
    out
}

/// How a prompt names the items a delivery brings again (empty: none).
fn describe_carried(meta: &crate::model::Meta, carried: &[String]) -> String {
    const SHOWN: usize = 10;
    if carried.is_empty() {
        return String::new();
    }
    let labels = prompt_labels(carried.iter().filter_map(|i| meta.items.get(i)), SHOWN);
    format!(", again with what is already there: {labels}")
}

/// Longest item name a prompt shows, in characters.
const PROMPT_LABEL_CHARS: usize = 120;

/// An item's name for the system prompt. Sites choose their cookie names and
/// storage keys, so it is escaped (it cannot add lines or reorder the text)
/// and cut to a length that leaves the rest of the prompt readable.
fn prompt_label(item: &ItemMeta) -> String {
    prompt_text(&item.label())
}

/// Text somebody else wrote, escaped and cut for the system prompt.
fn prompt_text(s: &str) -> String {
    let safe = display_safe(s);
    if safe.chars().count() <= PROMPT_LABEL_CHARS {
        return safe;
    }
    let cut: String = safe.chars().take(PROMPT_LABEL_CHARS).collect();
    format!("{cut}...")
}

/// The names of `items` for the system prompt: the first `shown`, then how
/// many more there are.
fn prompt_labels<'a>(items: impl Iterator<Item = &'a ItemMeta>, shown: usize) -> String {
    let mut labels = Vec::new();
    let mut more = 0usize;
    for it in items {
        if labels.len() < shown {
            labels.push(prompt_label(it));
        } else {
            more += 1;
        }
    }
    if more > 0 {
        labels.push(format!("{more} more"));
    }
    labels.join(", ")
}

/// What a prompt adds when the user accepted an unsealed relay delivery.
fn describe_relay(options: DeliveryOptions) -> &'static str {
    if options.relay_plaintext_ack {
        ", not sealed: the Cua relay could read it"
    } else {
        ""
    }
}

/// A teleport request.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TeleportRequest {
    /// Capability token (third parties); `None` uses a rule or, for first
    /// parties, interactive presence.
    #[serde(default)]
    pub token: Option<String>,
    /// Item ids.
    pub items: Vec<String>,
    /// Target Space.
    pub target: String,
    /// Launch the delivered app in the Space once it is imported (the
    /// teleport's `launch_after`); a backend that cannot launch ignores it.
    #[serde(default)]
    pub launch: bool,
    /// Deliver the saved passwords among `items` too. Only the Cua app's own
    /// interactive request may set this (the user ticked them in the review);
    /// a token or a rule never delivers a password, whatever it names.
    #[serde(default)]
    pub include_passwords: bool,
}

impl std::fmt::Debug for TeleportRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TeleportRequest")
            .field("token", &self.token.as_ref().map(|_| "<redacted>"))
            .field("items", &self.items)
            .field("target", &self.target)
            .field("launch", &self.launch)
            .field("include_passwords", &self.include_passwords)
            .finish()
    }
}

/// What a teleport did.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TeleportOutcome {
    /// One delivery per provider.
    pub deliveries: Vec<DeliveryOutcome>,
    /// Item ids delivered: the ones asked for, then the ones already in the
    /// Space that came along because this delivery replaces theirs.
    pub items: Vec<String>,
    /// How it was authorized.
    pub authority: String,
    /// When the target wipes the copy (`0`: only when wiped).
    pub expires_ms: u64,
}

/// The [`ImportSpec::password_domains`] filter is honored: a capture
/// reads only the saved passwords of those sites. A daemon that does not
/// list it ignores the field and reads the passwords of `domains`, so a
/// caller must not send a narrower choice of passwords to one.
pub const FEATURE_PASSWORD_DOMAINS: &str = "password_domains";

/// What this daemon supports beyond the original protocol
/// ([`Status::features`]).
pub const FEATURES: &[&str] = &[FEATURE_PASSWORD_DOMAINS];

/// Vault status (safe for any caller).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Status {
    /// Keyvault version.
    pub version: String,
    /// A vault exists.
    pub initialized: bool,
    /// It is unlocked.
    pub unlocked: bool,
    /// The kill switch is on.
    pub disabled: bool,
    /// The caller is first party.
    pub caller_first_party: bool,
    /// The caller as the vault sees it.
    pub caller_display: String,
    /// Items (first party only; `0` otherwise).
    pub items: usize,
    /// Pending requests (first party only).
    pub pending: usize,
    /// Unlock policy (first party only).
    #[serde(default)]
    pub unlock_policy: Option<UnlockPolicy>,
    /// Delivered copies wipe themselves after their TTL (first party only;
    /// off by default).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_wipe: Option<bool>,
    /// This daemon can create the OS key store protector (the macOS Keychain
    /// or Windows Credential Manager): the platform has one, this daemon may
    /// use it, and (macOS) it is the signed Cua daemon. False for a debug
    /// daemon serving a test identity, which never touches the login
    /// keychain. Setup offers a passphrase instead.
    #[serde(default)]
    pub os_protector_available: bool,
    /// A passphrase protector can always be created.
    #[serde(default)]
    pub passphrase_available: bool,
    /// The protectors that can unlock this vault now (first party only):
    /// the enrolled ones, minus the OS key store when this daemon cannot use
    /// it. Empty when there is no vault.
    #[serde(default)]
    pub unlock_protectors: Vec<ProtectorKind>,
    /// The browse window is open until this time, Unix ms (first party
    /// only): item names are visible until then.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub browse_until_ms: Option<u64>,
    /// "Never ask again" on the unlock prompt is on (first party only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skip_unlock_prompt: Option<bool>,
    /// Set when an earlier preview's vault was found and set aside, so a
    /// new one is created (one line for the UI).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reset_notice: Option<String>,
    /// What this daemon supports beyond the original protocol
    /// ([`FEATURES`]); empty from a daemon that predates the list.
    #[serde(default)]
    pub features: Vec<String>,
}

/// Creating a vault. Its `Debug` never prints the passphrase, and the
/// passphrase is zeroized on drop.
#[derive(Clone, Default, Serialize, Deserialize)]
pub struct InitRequest {
    /// Enroll the OS protector (Keychain / Credential Manager).
    #[serde(default)]
    pub os_protector: bool,
    /// Enroll a passphrase protector.
    #[serde(default)]
    pub passphrase: Option<String>,
    /// Create a recovery key (shown once).
    #[serde(default)]
    pub recovery_key: bool,
}

impl std::fmt::Debug for InitRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InitRequest")
            .field("os_protector", &self.os_protector)
            .field(
                "passphrase",
                &self.passphrase.as_ref().map(|_| "<redacted>"),
            )
            .field("recovery_key", &self.recovery_key)
            .finish()
    }
}

impl Drop for InitRequest {
    fn drop(&mut self) {
        if let Some(p) = self.passphrase.as_mut() {
            p.zeroize();
        }
    }
}

/// Unlocking with a credential (OS protector when both are `None`). Its
/// `Debug` is redacted and both credentials are zeroized on drop.
#[derive(Clone, Default, Serialize, Deserialize)]
pub struct UnlockRequest {
    /// Passphrase.
    #[serde(default)]
    pub passphrase: Option<String>,
    /// Recovery key.
    #[serde(default)]
    pub recovery_key: Option<String>,
}

impl std::fmt::Debug for UnlockRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("UnlockRequest(<redacted>)")
    }
}

impl Drop for UnlockRequest {
    fn drop(&mut self) {
        if let Some(p) = self.passphrase.as_mut() {
            p.zeroize();
        }
        if let Some(r) = self.recovery_key.as_mut() {
            r.zeroize();
        }
    }
}

/// A rule as the user writes it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuleSpec {
    /// Items.
    pub items: Vec<String>,
    /// Targets (`*`: any).
    pub targets: Vec<String>,
    /// Caller fingerprints (from grants, pending requests or `status`).
    pub callers: Vec<RuleCaller>,
    /// Lifetime (default 7 days, max 90).
    #[serde(default)]
    pub duration_secs: Option<u64>,
    /// Note.
    #[serde(default)]
    pub note: String,
}

/// A site's icon (`png`: base64).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SiteIcon {
    /// The site.
    pub site: String,
    /// PNG, base64.
    pub png: String,
}

/// The most items one save, delete or lock call takes.
pub const MAX_ITEMS_PER_SAVE: usize = 100_000;

/// A checked capture, ready to be saved.
struct Prepared {
    batch: Vec<(ItemMeta, ItemPayload)>,
    icons: Vec<(String, String)>,
}

/// What storing a capture did.
struct Stored {
    items: Vec<ItemMeta>,
    /// Ids of the items that did not exist before.
    created: Vec<String>,
    report: ImportReport,
}

/// What saving into the vault did, in counts (the vault upserts by key:
/// saving the same app again updates its items and never duplicates them).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportReport {
    /// Items saved or refreshed.
    pub saved: usize,
    /// New items.
    pub created: usize,
    /// Existing items whose value changed.
    pub updated: usize,
    /// Existing items saved again with the same value.
    pub unchanged: usize,
}

/// The most items one [`Broker::list_items`] page returns. A page of items
/// with long names holds fewer, so that it fits [`MAX_LIST_BYTES`].
pub const MAX_PAGE: usize = 1000;

/// The most JSON one listing returns, leaving room in a frame
/// ([`crate::ipc::MAX_FRAME`]) for what wraps it.
const MAX_LIST_BYTES: usize = crate::ipc::MAX_FRAME / 4 * 3;

/// One page of items.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ItemPage {
    /// The page.
    pub items: Vec<ItemMeta>,
    /// Items in the vault.
    pub total: usize,
    /// The browse window is open: domains and keys are present.
    pub names_visible: bool,
}

/// What [`Broker::set_locked`] changed.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LockOutcome {
    /// Items whose lock changed.
    pub changed: Vec<String>,
    /// Identity provider items asked to unlock: they always ask.
    pub skipped: Vec<String>,
}

/// Checking the passphrase ([`Broker::verify_passphrase`]). Its `Debug` is
/// redacted and the passphrase is zeroized on drop.
#[derive(Clone, Serialize, Deserialize)]
pub struct VerifyPassphraseRequest {
    /// Passphrase.
    pub passphrase: String,
}

impl std::fmt::Debug for VerifyPassphraseRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("VerifyPassphraseRequest(<redacted>)")
    }
}

impl Drop for VerifyPassphraseRequest {
    fn drop(&mut self) {
        self.passphrase.zeroize();
    }
}

/// Broker configuration.
#[derive(Clone, Debug)]
pub struct BrokerConfig {
    /// Vault directory.
    pub dir: PathBuf,
    /// Explicit keychain for the OS protector (tests); `None`: default.
    pub keychain_path: Option<PathBuf>,
    /// Whether this platform has an OS protector the broker may use.
    pub os_protector: bool,
}

/// What the approver settled on, before anything is saved.
struct Approval {
    targets: Vec<String>,
    target_ids: BTreeMap<String, String>,
    secs: u64,
    uses: Option<u32>,
    /// Grant only these items ([`ApproveOptions::items`]).
    keep: Option<Vec<String>>,
}

struct Pending {
    view: PendingView,
    /// The budget bucket this request was charged to (red-team F9).
    budget: String,
}

/// An answer waiting for its requester.
struct Decided {
    /// Fingerprint of the requester, the only one who may collect it.
    owner: String,
    decision: Decision,
    /// Forgotten after this time, Unix ms.
    until_ms: u64,
}

#[derive(Default)]
struct State {
    vault: Option<Vault>,
    pending: BTreeMap<String, Pending>,
    /// Answers nobody has collected yet.
    decided: HashMap<String, Decided>,
    nonces: HashMap<String, u64>,
    requests: HashMap<String, VecDeque<u64>>,
    /// Consent-request timestamps across every caller (global rate limit).
    global_requests: VecDeque<u64>,
    presence_until_ms: u64,
    /// The browse window: until this time the first-party list returns item
    /// names (domains and keys), opened with user presence. Closed, it
    /// returns the app, type and lock state only.
    browse_until_ms: u64,
    /// Callers verified during this run (rules may name them).
    seen: HashMap<String, CallerIdentity>,
    /// Spaces that ended while the vault was locked
    /// ([`Broker::retire_target`]): closed at the next unlock.
    retired: Vec<(Target, TargetEnd)>,
    /// Copies that arrived in a Space after the vault was locked and could
    /// not be wiped again: recorded at the next unlock.
    unrecorded: Vec<Delivery>,
    /// Teleports between their authorization and the record of what arrived.
    /// One that ends, or whose caller gives up, drops out by itself.
    in_flight: Vec<std::sync::Weak<InFlight>>,
}

/// A teleport on its way: no delivery is recorded yet, so a wipe cannot find
/// its copies. What takes them back is noted here, and the teleport wipes them
/// itself once they arrive.
struct InFlight {
    items: BTreeSet<String>,
    withdrawn: std::sync::OnceLock<Withdrawal>,
}

/// Why a teleport on its way must not stay in the Space.
enum Withdrawal {
    /// The kill switch was turned on (it may be off again by now).
    Disabled,
    /// This item was deleted.
    Deleted(String),
}

impl Withdrawal {
    fn error(&self) -> Error {
        match self {
            Self::Disabled => Error::Disabled,
            Self::Deleted(id) => Error::NotFound(format!("item {id}")),
        }
    }
}

/// The broker.
pub struct Broker {
    cfg: BrokerConfig,
    backend: Arc<dyn Backend>,
    presence: Arc<dyn UserPresence>,
    /// Capability root: random per run, so tokens die with the process.
    root: SecretKey,
    state: tokio::sync::Mutex<State>,
    decided: tokio::sync::Notify,
    /// Where teleport and consent counts go (the process-wide client
    /// unless replaced with [`Broker::with_telemetry`]).
    telemetry: cua_telemetry::Telemetry,
    /// Why this daemon cannot create the OS key store protector (`None`: it
    /// can). Computed once: the daemon's own signature does not change.
    os_enroll_block: std::sync::OnceLock<Option<String>>,
    /// See [`Status::reset_notice`].
    reset_notice: Option<String>,
}

fn uid() -> Result<String> {
    crypto::random_id()
}

/// The anti-rollback generation anchor for this platform (red-team F5). On
/// macOS with the OS protector it is a dedicated login-keychain item, kept
/// outside the vault directory so a directory restore cannot roll it back.
/// Otherwise it is a file sibling to the vault directory: a weaker portable
/// floor that still catches partial restores.
fn generation_anchor(cfg: &BrokerConfig) -> Box<dyn crate::rollback::GenerationAnchor> {
    #[cfg(target_os = "macos")]
    if cfg.os_protector {
        return Box::new(crate::macos::KeychainGenerationAnchor::new(
            cfg.keychain_path.clone(),
        ));
    }
    let path = cfg
        .dir
        .parent()
        .map(|p| p.join("keyvault.generation"))
        .unwrap_or_else(|| cfg.dir.with_extension("generation"));
    Box::new(crate::rollback::FileGenerationAnchor::new(path))
}

fn ev(kind: &str, caller: &CallerIdentity, decision: &str) -> AuditEvent {
    AuditEvent {
        kind: kind.into(),
        actor: caller.display(),
        caller_fp: caller.fingerprint(),
        item: None,
        target: None,
        decision: decision.into(),
        detail: String::new(),
    }
}

/// An event the Keyvault itself causes (no caller asked).
fn own_ev(kind: &str, target: &Target, detail: String) -> AuditEvent {
    AuditEvent {
        kind: kind.into(),
        actor: "Cua Keyvault".into(),
        caller_fp: String::new(),
        item: None,
        target: Some(target.name.clone()),
        decision: "ok".into(),
        detail,
    }
}

/// How long wiping a Space that is about to be forgotten may take.
const RETIRE_WIPE: std::time::Duration = std::time::Duration::from_secs(10);

const REBOUND_RULE: &str =
    "the rule's target identity changed since it was authored; refusing (rebinding)";

/// `grant`, when its own record is still bound to this very Space.
fn bound_grant(meta: &crate::model::Meta, grant: String, target: &Target) -> Result<String> {
    let bound = meta
        .grants
        .iter()
        .find(|g| g.id == grant)
        .and_then(|g| g.target_ids.get(&target.name))
        == Some(&target.id);
    if bound {
        Ok(grant)
    } else {
        Err(Error::Forbidden(
            "the grant's target identity changed since it was approved; refusing (rebinding)"
                .into(),
        ))
    }
}

impl Broker {
    /// A broker over `cfg.dir`. Opens (but does not unlock) an existing vault.
    pub fn new(
        cfg: BrokerConfig,
        backend: Arc<dyn Backend>,
        presence: Arc<dyn UserPresence>,
    ) -> Result<Self> {
        let mut reset_notice = None;
        let vault = if Vault::exists(&cfg.dir) {
            match Vault::open(&cfg.dir) {
                Ok(v) => Some(v.with_anchor(generation_anchor(&cfg))?),
                // A vault from an earlier preview (whole-app items) is not
                // migrated. It is set aside, not deleted, and a new one is
                // set up.
                Err(Error::OldFormat(f)) => {
                    let name = cfg
                        .dir
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_else(|| "keyvault".into());
                    let aside = cfg.dir.with_file_name(format!("{name}.preview-v{f}"));
                    let aside = if aside.exists() {
                        cfg.dir
                            .with_file_name(format!("{name}.preview-v{f}-{}", crate::now_ms()))
                    } else {
                        aside
                    };
                    std::fs::rename(&cfg.dir, &aside).map_err(|_| Error::OldFormat(f))?;
                    reset_notice = Some(format!(
                        "An earlier preview's Keyvault was set aside at {}. Set up a new one.",
                        aside.display()
                    ));
                    None
                }
                Err(e) => return Err(e),
            }
        } else {
            None
        };
        Ok(Self {
            reset_notice,
            cfg,
            backend,
            presence,
            root: SecretKey::generate()?,
            state: tokio::sync::Mutex::new(State {
                vault,
                ..Default::default()
            }),
            decided: tokio::sync::Notify::new(),
            telemetry: cua_telemetry::global().clone(),
            os_enroll_block: std::sync::OnceLock::new(),
        })
    }

    /// Records telemetry through `t` instead of the process-wide client
    /// (tests, embedders with their own client).
    pub fn with_telemetry(mut self, t: cua_telemetry::Telemetry) -> Self {
        self.telemetry = t;
        self
    }

    /// Resolves a target name to the Space it is now, refusing an identity
    /// another Space could have later (red-team F1).
    fn resolve(&self, name: &str) -> Result<Target> {
        let id = self.backend.resolve_target(name)?;
        if !crate::model::is_instance_id(name, &id) {
            return Err(Error::Invalid(format!(
                "target {name:?} did not resolve to a Space identity"
            )));
        }
        Ok(Target {
            name: name.to_string(),
            id,
        })
    }

    /// [`Self::resolve`] for every name, failing closed if any does not.
    fn resolve_target_ids(&self, names: &[String]) -> Result<BTreeMap<String, String>> {
        names
            .iter()
            .map(|n| Ok((n.clone(), self.resolve(n)?.id)))
            .collect()
    }

    /// The ids of those `names` that are a Space now. A name that is none
    /// yet stays unpinned, and an item allowed there asks.
    fn pins<'a>(&self, names: impl Iterator<Item = &'a String>) -> BTreeMap<String, String> {
        names
            .collect::<BTreeSet<_>>()
            .into_iter()
            .filter_map(|n| Some((n.clone(), self.resolve(n).ok()?.id)))
            .collect()
    }

    /// Checks that `target` is still the Space the user was asked about, and
    /// audits a refusal as `kind` when it is not.
    async fn still(&self, caller: &CallerIdentity, target: &Target, kind: &str) -> Result<()> {
        if self.resolve(&target.name).is_ok_and(|t| t == *target) {
            return Ok(());
        }
        let mut st = self.state.lock().await;
        let mut e = ev(kind, caller, "deny");
        e.target = Some(target.name.clone());
        e.detail = "the Space changed while the user was asked (rebinding)".into();
        Self::audit(&mut st, e);
        Err(Error::Forbidden(format!(
            "{} is not the Space it was when you were asked; refusing (rebinding)",
            target.name
        )))
    }

    /// Why this daemon cannot use the OS key store at all (`None`: it can).
    /// Pure configuration, no OS call: a daemon configured without it (a
    /// debug daemon serving a test identity, a test fixture) or a platform
    /// without one.
    fn os_use_block(&self) -> Option<String> {
        if !self.cfg.os_protector {
            return Some(
                "this Cua daemon does not use the OS key store (a development daemon with a \
                 test identity never touches the login keychain)"
                    .into(),
            );
        }
        if cfg!(not(any(
            target_os = "macos",
            target_os = "windows",
            target_os = "linux"
        ))) {
            return Some("this platform has no OS key store protector".into());
        }
        None
    }

    /// Why this daemon cannot create a new OS key store protector (`None`: it
    /// can). On macOS only the signed Cua daemon may create one (red-team
    /// F2); on Linux a desktop with no Secret Service on the session bus has
    /// none to use. Checked here, before any presence prompt, rather than
    /// discovered after the user confirmed.
    fn os_enroll_block(&self) -> Option<String> {
        if let Some(why) = self.os_use_block() {
            return Some(why);
        }
        self.os_enroll_block
            .get_or_init(|| {
                #[cfg(target_os = "macos")]
                {
                    crate::protector::require_signed_os_protector(&crate::macos::self_signing())
                        .err()
                        .map(|_| {
                            "only the signed Cua daemon can create the OS key store protector"
                                .into()
                        })
                }
                #[cfg(target_os = "linux")]
                {
                    crate::protector::secret_service_available().err()
                }
                #[cfg(not(any(target_os = "macos", target_os = "linux")))]
                {
                    None
                }
            })
            .clone()
    }

    fn os_unavailable(why: String) -> Error {
        Error::Unsupported(format!(
            "{why}; use a passphrase (in Cua, or `cua keyvault init --passphrase`)"
        ))
    }

    fn os_protector(&self) -> Result<Box<dyn Protector>> {
        if let Some(why) = self.os_use_block() {
            return Err(Self::os_unavailable(why));
        }
        crate::protector::os_protector(self.cfg.keychain_path.clone())
    }

    async fn confirm(&self, reason: String) -> Result<()> {
        let p = self.presence.clone();
        tokio::task::spawn_blocking(move || p.confirm(&reason))
            .await
            .map_err(|e| Error::Backend(format!("presence prompt task: {e}")))?
    }

    fn audit(st: &mut State, event: AuditEvent) {
        if let Some(v) = st.vault.as_mut()
            && let Err(e) = v.audit(event)
        {
            tracing::warn!(error = %e, "keyvault audit append failed");
        }
    }

    /// Appends an audit event that must land: an access the log cannot
    /// record does not happen, so no delivery is ever invisible to the user.
    fn audit_required(st: &mut State, event: AuditEvent) -> Result<()> {
        let v = st
            .vault
            .as_mut()
            .ok_or_else(|| Error::NoVault("the Keyvault is not set up".into()))?;
        v.audit(event).map(|_| ()).map_err(|e| {
            tracing::warn!(error = %e, "keyvault audit append failed; refusing");
            Error::Corrupt(format!(
                "the Keyvault could not record this access in its audit log, so it was refused: {e}"
            ))
        })
    }

    fn vault_mut(st: &mut State) -> Result<&mut Vault> {
        let v = st
            .vault
            .as_mut()
            .ok_or_else(|| Error::NoVault("the Keyvault is not set up".into()))?;
        if !v.is_unlocked() {
            return Err(Error::Locked);
        }
        Ok(v)
    }

    fn settings(st: &State) -> Result<Settings> {
        Ok(st
            .vault
            .as_ref()
            .ok_or_else(|| Error::NoVault("the Keyvault is not set up".into()))?
            .meta()?
            .settings
            .clone())
    }

    /// Whether the `presence` unlock policy holds the vault back now: nobody
    /// confirmed presence lately, so nothing is used unattended.
    fn presence_soft_locked(st: &State, now: u64) -> Result<bool> {
        Ok(Self::settings(st)?.unlock_policy == UnlockPolicy::Presence
            && now >= st.presence_until_ms)
    }

    /// Under the `presence` unlock policy, first-party access to vault
    /// contents needs a recent presence confirmation.
    async fn ensure_session(&self, caller: &CallerIdentity) -> Result<()> {
        let (policy, until, minutes) = {
            let st = self.state.lock().await;
            let s = Self::settings(&st)?;
            (s.unlock_policy, st.presence_until_ms, s.auto_lock_minutes)
        };
        if policy == UnlockPolicy::Auto || crate::now_ms() < until {
            return Ok(());
        }
        self.confirm(format!("Unlock the Cua Keyvault for {}", caller.display()))
            .await?;
        let mut st = self.state.lock().await;
        st.presence_until_ms = crate::now_ms() + u64::from(minutes.max(1)) * 60_000;
        Ok(())
    }

    // ------------------------------------------------------------------
    // Lifecycle
    // ------------------------------------------------------------------

    /// Status, for any verified caller.
    pub async fn status(&self, caller: &CallerIdentity) -> Status {
        let st = self.state.lock().await;
        let (initialized, unlocked) = match &st.vault {
            Some(v) => (true, v.is_unlocked()),
            None => (false, false),
        };
        let meta = st.vault.as_ref().and_then(|v| v.meta().ok());
        let disabled = meta.map(|m| m.settings.disabled).unwrap_or(false);
        let fp = caller.first_party;
        Status {
            version: env!("CARGO_PKG_VERSION").into(),
            initialized,
            unlocked,
            disabled,
            caller_first_party: fp,
            caller_display: caller.display(),
            items: if fp {
                meta.map(|m| m.items.len()).unwrap_or(0)
            } else {
                0
            },
            pending: if fp { st.pending.len() } else { 0 },
            unlock_policy: if fp {
                meta.map(|m| m.settings.unlock_policy)
            } else {
                None
            },
            auto_wipe: if fp {
                meta.map(|m| m.settings.auto_wipe)
            } else {
                None
            },
            os_protector_available: self.os_enroll_block().is_none(),
            passphrase_available: true,
            browse_until_ms: if fp && crate::now_ms() < st.browse_until_ms {
                Some(st.browse_until_ms)
            } else {
                None
            },
            skip_unlock_prompt: if fp {
                meta.map(|m| m.settings.skip_unlock_prompt)
            } else {
                None
            },
            reset_notice: self.reset_notice.clone(),
            unlock_protectors: match (&st.vault, fp) {
                (Some(v), true) => {
                    let os_ok = self.os_use_block().is_none();
                    let mut kinds: Vec<ProtectorKind> = Vec::new();
                    for r in &v.header().protectors {
                        if (os_ok || !r.kind.unattended()) && !kinds.contains(&r.kind) {
                            kinds.push(r.kind);
                        }
                    }
                    kinds
                }
                _ => Vec::new(),
            },
            features: FEATURES.iter().map(|f| f.to_string()).collect(),
        }
    }

    /// Creates the vault (first party + presence). Returns the recovery key
    /// to show once.
    pub async fn init(&self, caller: &CallerIdentity, req: InitRequest) -> Result<Option<String>> {
        let method = if req.os_protector {
            KeyvaultMethod::OsKeyStore
        } else if req.passphrase.is_some() {
            KeyvaultMethod::Passphrase
        } else {
            KeyvaultMethod::RecoveryKey
        };
        let r = self.init_inner(caller, req).await;
        self.record_action(KeyvaultAction::Setup, method, &r);
        r
    }

    async fn init_inner(
        &self,
        caller: &CallerIdentity,
        mut req: InitRequest,
    ) -> Result<Option<String>> {
        policy::require_first_party(caller, "creating the Keyvault")?;
        if self.state.lock().await.vault.is_some() {
            return Err(Error::Invalid("the Keyvault already exists".into()));
        }
        // Everything that can refuse the request is checked before the
        // presence prompt, so an unusable choice fails fast and the user is
        // never asked for Touch ID for a setup that cannot happen.
        if !req.os_protector && req.passphrase.is_none() && !req.recovery_key {
            return Err(Error::Invalid(
                "choose at least one protector (OS key store or passphrase)".into(),
            ));
        }
        if req.os_protector
            && let Some(why) = self.os_enroll_block()
        {
            return Err(Self::os_unavailable(why));
        }
        if let Some(p) = &req.passphrase {
            crate::protector::check_new_passphrase(p)?;
        }
        self.confirm(format!("Create the Cua Keyvault ({})", caller.display()))
            .await?;
        let mut boxes: Vec<Box<dyn Protector>> = Vec::new();
        if req.os_protector {
            boxes.push(self.os_protector()?);
        }
        if let Some(p) = req.passphrase.take() {
            boxes.push(Box::new(PassphraseProtector::new(p)));
        }
        let recovery = if req.recovery_key {
            let k = RecoveryKey::generate()?;
            boxes.push(Box::new(RecoveryProtector(k.clone())));
            Some(k)
        } else {
            None
        };
        let refs: Vec<&dyn Protector> = boxes.iter().map(|b| b.as_ref()).collect();
        // Looked at again under the lock that also creates it: two setups may
        // both have been confirmed.
        let mut st = self.state.lock().await;
        if st.vault.is_some() {
            return Err(Error::Invalid("the Keyvault already exists".into()));
        }
        let vault = Vault::create_anchored(&self.cfg.dir, &refs, generation_anchor(&self.cfg))?;
        st.vault = Some(vault);
        let mut e = ev("vault.create", caller, "ok");
        e.detail = format!("protectors={}", refs.len());
        Self::audit(&mut st, e);
        Ok(recovery.map(|k| k.reveal().to_string()))
    }

    /// Unlocks with the OS protector (no credential) or a passphrase or
    /// recovery key. First party. `Ok` on an already unlocked vault without
    /// looking at the credential, so it does not prove who is asking: use
    /// [`Self::verify_passphrase`] for that.
    pub async fn unlock(&self, caller: &CallerIdentity, req: UnlockRequest) -> Result<()> {
        let method = match (&req.passphrase, &req.recovery_key) {
            (Some(_), _) => KeyvaultMethod::Passphrase,
            (None, Some(_)) => KeyvaultMethod::RecoveryKey,
            (None, None) => KeyvaultMethod::OsKeyStore,
        };
        let r = self.unlock_inner(caller, req).await;
        self.record_action(KeyvaultAction::Unlock, method, &r);
        r
    }

    async fn unlock_inner(&self, caller: &CallerIdentity, req: UnlockRequest) -> Result<()> {
        policy::require_first_party(caller, "unlocking the Keyvault")?;
        let protector: Box<dyn Protector> = match (&req.passphrase, &req.recovery_key) {
            (Some(p), _) => Box::new(PassphraseProtector::new(p.clone())),
            (None, Some(r)) => Box::new(RecoveryProtector(RecoveryKey::parse(r)?)),
            (None, None) => self.os_protector()?,
        };
        drop(req);
        let mut st = self.state.lock().await;
        let v = st
            .vault
            .as_mut()
            .ok_or_else(|| Error::NoVault("the Keyvault is not set up".into()))?;
        if v.is_unlocked() {
            return Ok(());
        }
        if !v
            .header()
            .protectors
            .iter()
            .any(|r| r.kind == protector.kind())
        {
            return Err(Error::Unsupported(match protector.kind() {
                ProtectorKind::Passphrase => {
                    "this Keyvault has no passphrase; unlock it with the OS key store".into()
                }
                ProtectorKind::Recovery => "this Keyvault has no recovery key".into(),
                _ => "this Keyvault has no OS key store protector; unlock it with its passphrase"
                    .into(),
            }));
        }
        match v.unlock(protector.as_ref()) {
            Ok(()) => {
                let now = crate::now_ms();
                let _ = v.update_meta(|m| {
                    policy::prune(m, now);
                    Ok(())
                });
                let mut e = ev("vault.unlock", caller, "ok");
                e.detail = format!("{:?}", protector.kind());
                Self::audit(&mut st, e);
                Self::record_late(&mut st);
                Self::close_retired(&mut st);
                Ok(())
            }
            Err(err) => {
                let mut e = ev("vault.unlock", caller, "deny");
                e.detail = format!("{:?}", protector.kind());
                Self::audit(&mut st, e);
                Err(err)
            }
        }
    }

    /// Checks the passphrase against the vault's own key material, whether
    /// the vault is locked or not, and leaves it as it was. This is how an
    /// app asks for the owner's passphrase. First party; audited.
    pub async fn verify_passphrase(
        &self,
        caller: &CallerIdentity,
        req: VerifyPassphraseRequest,
    ) -> Result<()> {
        policy::require_first_party(caller, "checking the Keyvault passphrase")?;
        let protector = PassphraseProtector::new(req.passphrase.clone());
        drop(req);
        // Held through the key derivation, as in `unlock`, so guesses run one
        // at a time.
        let mut st = self.state.lock().await;
        let v = st
            .vault
            .as_ref()
            .ok_or_else(|| Error::NoVault("the Keyvault is not set up".into()))?;
        if !v
            .header()
            .protectors
            .iter()
            .any(|r| r.kind == ProtectorKind::Passphrase)
        {
            return Err(Error::Unsupported("this Keyvault has no passphrase".into()));
        }
        let r = v.verify(&protector);
        let decision = if r.is_ok() { "ok" } else { "deny" };
        Self::audit(&mut st, ev("vault.verify_passphrase", caller, decision));
        r
    }

    /// Unlocks with the OS protector at daemon start, when there is one.
    pub async fn auto_unlock(&self) -> Result<bool> {
        let mut st = self.state.lock().await;
        let Some(v) = st.vault.as_mut() else {
            return Ok(false);
        };
        if v.is_unlocked() {
            return Ok(true);
        }
        let has_os = v.header().protectors.iter().any(|r| r.kind.unattended());
        if !has_os || !self.cfg.os_protector {
            return Ok(false);
        }
        let p = self.os_protector()?;
        v.unlock(p.as_ref())?;
        Self::record_late(&mut st);
        Self::close_retired(&mut st);
        Ok(true)
    }

    /// Locks (first party).
    pub async fn lock(&self, caller: &CallerIdentity) -> Result<()> {
        let r = self.lock_inner(caller).await;
        self.record_action(KeyvaultAction::Lock, KeyvaultMethod::None, &r);
        r
    }

    /// `cua_keyvault_action`: the action, how it was unlocked and whether it
    /// worked. Nothing about the vault's contents.
    fn record_action<T>(&self, a: KeyvaultAction, m: KeyvaultMethod, r: &Result<T>) {
        self.telemetry
            .capture(cua_telemetry::events::keyvault_action(
                a,
                m,
                if r.is_ok() {
                    cua_telemetry::Outcome::Ok
                } else {
                    cua_telemetry::Outcome::Error
                },
            ));
    }

    async fn lock_inner(&self, caller: &CallerIdentity) -> Result<()> {
        policy::require_first_party(caller, "locking the Keyvault")?;
        let mut st = self.state.lock().await;
        Self::audit(&mut st, ev("vault.lock", caller, "ok"));
        if let Some(v) = st.vault.as_mut() {
            v.lock();
        }
        st.presence_until_ms = 0;
        st.browse_until_ms = 0;
        Ok(())
    }

    /// The kill switch. Disabling is always allowed for first parties,
    /// revokes every outstanding token and wipes every live delivery;
    /// enabling needs user presence.
    pub async fn set_disabled(&self, caller: &CallerIdentity, disabled: bool) -> Result<()> {
        policy::require_first_party(caller, "the global disable switch")?;
        if !disabled {
            self.confirm(format!(
                "Turn the Cua Keyvault back on ({})",
                caller.display()
            ))
            .await?;
        }
        let mut st = self.state.lock().await;
        let v = Self::vault_mut(&mut st)?;
        v.update_meta(|m| {
            m.settings.disabled = disabled;
            if disabled {
                m.epoch += 1;
            }
            Ok(())
        })?;
        if disabled {
            for (id, p) in std::mem::take(&mut st.pending) {
                let reason = Error::Disabled.to_string();
                st.decide(&id, &p.view.caller_fp, Decision::Denied { reason });
            }
            self.decided.notify_waiters();
            st.withdraw_in_flight(|_| Some(Withdrawal::Disabled));
        }
        Self::audit(
            &mut st,
            ev(
                if disabled {
                    "vault.disable"
                } else {
                    "vault.enable"
                },
                caller,
                "ok",
            ),
        );
        drop(st);
        if disabled {
            // Stop sharing now: wipe every live copy in every Space, not only
            // future teleports. Best effort (each wipe and failure is
            // audited); a copy that cannot be wiped still expires by its TTL.
            let _ = self.wipe_where(caller, |_| true).await;
        }
        Ok(())
    }

    /// Changes settings other than the kill switch (first party; moving to
    /// the weaker `auto` unlock policy needs presence).
    pub async fn set_unlock_policy(
        &self,
        caller: &CallerIdentity,
        unlock_policy: UnlockPolicy,
        auto_lock_minutes: Option<u32>,
    ) -> Result<()> {
        policy::require_first_party(caller, "changing Keyvault settings")?;
        if unlock_policy == UnlockPolicy::Auto {
            self.confirm("Let the Cua Keyvault unlock automatically".into())
                .await?;
        }
        let mut st = self.state.lock().await;
        let v = Self::vault_mut(&mut st)?;
        v.update_meta(|m| {
            m.settings.unlock_policy = unlock_policy;
            if let Some(n) = auto_lock_minutes {
                m.settings.auto_lock_minutes = n.clamp(1, 24 * 60);
            }
            Ok(())
        })?;
        st.presence_until_ms = 0;
        Self::audit(&mut st, ev("settings.update", caller, "ok"));
        Ok(())
    }

    /// Auto-wipe (first party): on, copies delivered from now on wipe
    /// themselves after their item's TTL; off, they stay until wiped.
    /// Turning it off keeps copies longer, so it needs presence. Copies
    /// already delivered keep the expiry they were delivered with.
    pub async fn set_auto_wipe(&self, caller: &CallerIdentity, on: bool) -> Result<()> {
        policy::require_first_party(caller, "changing Keyvault settings")?;
        let current = {
            let st = self.state.lock().await;
            Self::settings(&st)?.auto_wipe
        };
        if current == on {
            return Ok(());
        }
        if !on {
            self.confirm("Keep Keyvault access in Spaces until you wipe it".into())
                .await?;
        }
        let mut st = self.state.lock().await;
        let v = Self::vault_mut(&mut st)?;
        v.update_meta(|m| {
            m.settings.auto_wipe = on;
            Ok(())
        })?;
        let mut e = ev("settings.update", caller, "ok");
        e.detail = format!("auto_wipe={on}");
        Self::audit(&mut st, e);
        Ok(())
    }

    // ------------------------------------------------------------------
    // Items
    // ------------------------------------------------------------------

    /// How long a browse window stays open once the user confirmed presence.
    pub const BROWSE_WINDOW_MS: u64 = 5 * 60_000;

    /// Opens the browse window (first party + user presence): for a few
    /// minutes [`Broker::list_items`] returns item names (domains and
    /// keys) as well as apps, types and lock states. Returns when the
    /// window closes, Unix ms. Names are a sensitive map of the user's
    /// logged-in life, so the bulk list never has them without this
    /// (red-team F17). Values are never returned, here or anywhere.
    pub async fn browse(&self, caller: &CallerIdentity) -> Result<u64> {
        policy::require_first_party(caller, "browsing the Keyvault")?;
        self.ensure_session(caller).await?;
        {
            let mut st = self.state.lock().await;
            Self::vault_mut(&mut st)?;
        }
        self.confirm(format!(
            "Show what the Cua Keyvault holds ({})",
            caller.display()
        ))
        .await?;
        let until = crate::now_ms() + Self::BROWSE_WINDOW_MS;
        let mut st = self.state.lock().await;
        Self::vault_mut(&mut st)?;
        st.browse_until_ms = until;
        Self::audit(&mut st, ev("vault.browse", caller, "ok"));
        Ok(until)
    }

    /// Closes the browse window now.
    pub async fn end_browse(&self, caller: &CallerIdentity) -> Result<()> {
        policy::require_first_party(caller, "browsing the Keyvault")?;
        self.state.lock().await.browse_until_ms = 0;
        Ok(())
    }

    /// Opens the browse window unless it is already open.
    async fn ensure_browsing(&self, caller: &CallerIdentity) -> Result<()> {
        let open = crate::now_ms() < self.state.lock().await.browse_until_ms;
        if open {
            return Ok(());
        }
        self.browse(caller).await.map(|_| ())
    }

    /// One page of the vault's items (first party), ordered by app, domain
    /// and key. Inside the browse window ([`Broker::browse`]) they carry
    /// their domains and keys; outside it they carry only the app, type,
    /// lock state and timestamps, so an injected or confused-deputy
    /// first-party client cannot harvest the user's logged-in map without
    /// presence (red-team F17). Never payloads.
    pub async fn list_items(
        &self,
        caller: &CallerIdentity,
        offset: usize,
        limit: usize,
    ) -> Result<ItemPage> {
        policy::require_first_party(caller, "listing Keyvault items")?;
        self.ensure_session(caller).await?;
        let mut st = self.state.lock().await;
        let names = crate::now_ms() < st.browse_until_ms;
        let meta = Self::vault_mut(&mut st)?.meta()?;
        let mut all: Vec<&ItemMeta> = meta.items.values().collect();
        all.sort_by(|a, b| {
            (&a.provider_id, &a.domain, a.kind, &a.key, &a.id).cmp(&(
                &b.provider_id,
                &b.domain,
                b.kind,
                &b.key,
                &b.id,
            ))
        });
        let total = all.len();
        let mut items: Vec<ItemMeta> = Vec::new();
        let mut bytes = 0;
        for i in all.into_iter().skip(offset).take(limit.clamp(1, MAX_PAGE)) {
            let i = if names { i.clone() } else { i.redacted() };
            bytes += serde_json::to_vec(&i)?.len() + 1;
            // Never empty before the end: callers page by what they got.
            if bytes > MAX_LIST_BYTES && !items.is_empty() {
                break;
            }
            items.push(i);
        }
        Ok(ItemPage {
            items,
            total,
            names_visible: names,
        })
    }

    /// What a host app offers, per domain, with counts (first party; needs
    /// the browse window, so it asks for presence when that is closed).
    /// Reads metadata only, never values.
    pub async fn inventory(
        &self,
        caller: &CallerIdentity,
        app: &str,
        profile: Option<&str>,
    ) -> Result<Inventory> {
        policy::require_first_party(caller, "reading host apps")?;
        self.ensure_browsing(caller).await?;
        let b = self.backend.clone();
        let (app, profile) = (app.to_string(), profile.map(str::to_string));
        tokio::task::spawn_blocking(move || b.inventory(&app, profile.as_deref()))
            .await
            .map_err(|e| Error::Backend(e.to_string()))?
    }

    /// Whether a teleport of `app` can work now (first party; no presence,
    /// no secret is read): the OS permissions and the profiles to choose from.
    pub async fn readiness(
        &self,
        caller: &CallerIdentity,
        app: &str,
        profile: Option<&str>,
    ) -> Result<Readiness> {
        policy::require_first_party(caller, "checking a host app")?;
        let b = self.backend.clone();
        let (app, profile) = (app.to_string(), profile.map(str::to_string));
        tokio::task::spawn_blocking(move || b.readiness(&app, profile.as_deref()))
            .await
            .map_err(|e| Error::Backend(e.to_string()))?
    }

    /// Imports sites or an app session into the vault (first party +
    /// presence). Each site becomes its own item.
    pub async fn import(&self, caller: &CallerIdentity, spec: ImportSpec) -> Result<ImportReport> {
        let r = self.import_inner(caller, spec).await;
        self.record_action(KeyvaultAction::Import, KeyvaultMethod::None, &r);
        r
    }

    async fn import_inner(
        &self,
        caller: &CallerIdentity,
        spec: ImportSpec,
    ) -> Result<ImportReport> {
        policy::require_first_party(caller, "importing into the Keyvault")?;
        {
            let st = self.state.lock().await;
            if Self::settings(&st)?.disabled {
                return Err(Error::Disabled);
            }
        }
        let spec = checked_selection(spec)?;
        let reason = import_reason(&spec, caller);
        self.confirm(reason).await?;
        let captured = self.capture_confirmed(spec).await?;
        Ok(self.store_captured(caller, captured).await?.report)
    }

    /// The capture half of an import (after presence): reads the selection
    /// on a blocking thread. Saves nothing.
    async fn capture_confirmed(&self, spec: ImportSpec) -> Result<Vec<Captured>> {
        let spec = checked_selection(spec)?;
        let b = self.backend.clone();
        tokio::task::spawn_blocking(move || b.capture(&spec))
            .await
            .map_err(|e| Error::Backend(e.to_string()))?
    }

    /// Captures `spec` and immediately delivers every resulting item to
    /// `target`, as ONE first-party action behind a SINGLE presence
    /// confirmation covering both halves. This is what a direct (non-MCP)
    /// teleport -- `Space::teleport`, `cua teleport push`, the Tauri and
    /// SwiftUI apps -- uses instead of exporting and uploading a bundle on
    /// its own: the capture, the audited authorization and the delivery all
    /// happen inside the Keyvault, so a direct teleport gets the same audit
    /// trail, kill switch and auto-wipe setting a Keyvault-saved session
    /// already has.
    ///
    /// `save`: when `false` (the common case -- "teleport this app", not
    /// "save this session"), every item this call captured is forgotten
    /// from the vault once delivery completes: crypto-shredded like
    /// [`Self::delete_item`], but WITHOUT wiping the delivery just made --
    /// "don't save" means "don't keep this for later reuse", not "undo what
    /// was just sent". The capture, the delivery and the forgetting are all
    /// still in the audit log. `save: true` is the review sheet's "Save to
    /// Keyvault" (or `cua keyvault import-session`): the item stays, so the
    /// user can later grant an agent access to it.
    ///
    /// Fails closed: a caller that is not first party, or a disabled vault,
    /// never reaches the backend at all (same as [`Self::import`] and
    /// [`Self::teleport`] individually).
    pub async fn import_and_teleport(
        &self,
        caller: &CallerIdentity,
        spec: ImportSpec,
        target: String,
        save: bool,
    ) -> Result<TeleportOutcome> {
        self.import_and_teleport_with_progress(caller, spec, target, save, None)
            .await
    }

    /// [`Self::import_and_teleport`], telling `stage` where it is: reading
    /// (when the OS may ask for Keychain access), saving (`save` only),
    /// packing, uploading and importing.
    pub async fn import_and_teleport_with_progress(
        &self,
        caller: &CallerIdentity,
        spec: ImportSpec,
        target: String,
        save: bool,
        stage: Option<StageSink>,
    ) -> Result<TeleportOutcome> {
        self.import_and_teleport_launching(caller, spec, target, save, true, stage)
            .await
    }

    /// [`Self::import_and_teleport_with_progress`] with an explicit `launch`:
    /// whether the Space opens the app after importing it (the default for a
    /// teleport; `cua teleport push --no-launch` turns it off).
    pub async fn import_and_teleport_launching(
        &self,
        caller: &CallerIdentity,
        spec: ImportSpec,
        target: String,
        save: bool,
        launch: bool,
        stage: Option<StageSink>,
    ) -> Result<TeleportOutcome> {
        self.import_and_teleport_with_options(
            caller,
            spec,
            target,
            save,
            launch,
            DeliveryOptions::default(),
            stage,
        )
        .await
    }

    /// [`Self::import_and_teleport_launching`] with the user's
    /// [`DeliveryOptions`]. The one presence prompt names an accepted
    /// unsealed relay delivery.
    #[allow(clippy::too_many_arguments)]
    pub async fn import_and_teleport_with_options(
        &self,
        caller: &CallerIdentity,
        spec: ImportSpec,
        target: String,
        save: bool,
        launch: bool,
        options: DeliveryOptions,
        stage: Option<StageSink>,
    ) -> Result<TeleportOutcome> {
        let tell = |s: TeleportStage| {
            if let Some(f) = &stage {
                f(s);
            }
        };
        policy::require_first_party(caller, "teleporting from this computer")?;
        {
            let st = self.state.lock().await;
            if Self::settings(&st)?.disabled {
                return Err(Error::Disabled);
            }
        }
        validate_target(&target)?;
        let spec = checked_selection(spec)?;
        let with_passwords = spec.passwords;
        let bound = self.resolve(&target)?;
        let provider = self.backend.provider_id(&spec.app);
        // What comes along from an earlier teleport of the app is part of
        // what the user is asked.
        let (carried, again) = {
            let mut st = self.state.lock().await;
            let meta = Self::vault_mut(&mut st)?.meta()?;
            let now = crate::now_ms();
            let carried = carried_items(meta, &bound, &provider, &[], with_passwords, None, now);
            let again = describe_carried(meta, &carried);
            (carried, again)
        };
        let reason = format!(
            "Teleport {} to {} [{}]{again}{} ({})",
            describe_spec(&spec),
            target,
            short_id(&bound.id),
            describe_relay(options),
            caller.display()
        );
        self.confirm(reason).await?;
        self.still(caller, &bound, "teleport.deny").await?;
        tell(TeleportStage::Reading);
        let captured = self.capture_confirmed(spec).await?;
        if save {
            tell(TeleportStage::Saving);
        }
        let stored = self.store_captured(caller, captured).await?;
        let items = stored.items;
        let item_ids: Vec<String> = items.iter().map(|m| m.id.clone()).collect();
        if item_ids.is_empty() {
            return Err(Error::Invalid(
                "nothing was captured to teleport (empty selection)".into(),
            ));
        }
        let started = std::time::Instant::now();
        let app = items
            .first()
            .map(|m| m.provider_id.clone())
            .unwrap_or_default();
        let n = item_ids.len() as u64;
        let req = TeleportRequest {
            token: None,
            items: item_ids.clone(),
            target: target.clone(),
            include_passwords: with_passwords,
            launch: false,
        };
        let result = self
            .teleport_inner(
                caller,
                req,
                PresenceAlready::Confirmed {
                    target_id: bound.id,
                    carried: carried.into_iter().collect(),
                },
                stage.clone(),
                launch,
                options,
            )
            .await;
        crate::telemetry::teleport(&self.telemetry, caller, &app, started, &result, n);
        if !save && !stored.created.is_empty() {
            // Only what this call added is forgotten; an item that was
            // already saved stays (and holds the value just read).
            if let Err(e) = self.forget_items(caller, &stored.created).await {
                tracing::warn!(
                    error = %e,
                    "keyvault: could not forget unsaved items after teleport"
                );
            }
        }
        result
    }

    /// Crypto-shreds these vault records (like [`Self::delete_items`]) but
    /// never wipes a delivery they already made: used only by
    /// [`Self::import_and_teleport`]'s `save: false`, where the point is to
    /// forget the vault copy while leaving what was just delivered in place.
    async fn forget_items(&self, caller: &CallerIdentity, ids: &[String]) -> Result<()> {
        policy::require_first_party(caller, "forgetting unsaved Keyvault items")?;
        let mut st = self.state.lock().await;
        Self::vault_mut(&mut st)?.delete_items(ids)?;
        let mut e = ev("item.delete", caller, "ok");
        e.detail = format!(
            "not saved (import_and_teleport save=false) count={}",
            ids.len()
        );
        Self::audit(&mut st, e);
        Ok(())
    }

    /// Imports a browser's saved passwords into the vault, one
    /// [`ItemKind::SitePasswords`] item per site (first party + presence).
    /// The passwords stay sealed: they are used through [`Broker::login`]
    /// and never delivered.
    pub async fn import_passwords(
        &self,
        caller: &CallerIdentity,
        spec: PasswordImportSpec,
    ) -> Result<ImportReport> {
        let r = self.import_passwords_inner(caller, spec).await;
        self.record_action(KeyvaultAction::Import, KeyvaultMethod::None, &r);
        r
    }

    async fn import_passwords_inner(
        &self,
        caller: &CallerIdentity,
        spec: PasswordImportSpec,
    ) -> Result<ImportReport> {
        policy::require_first_party(caller, "importing saved passwords")?;
        if spec.app.trim().is_empty() {
            return Err(Error::Invalid("name the browser to import from".into()));
        }
        {
            let st = self.state.lock().await;
            if Self::settings(&st)?.disabled {
                return Err(Error::Disabled);
            }
        }
        let what = if spec.sites.is_empty() {
            "every saved password".to_string()
        } else {
            let sites: Vec<String> = spec.sites.iter().map(|s| display_site(s)).collect();
            format!("the saved passwords for {}", sites.join(", "))
        };
        self.confirm(format!(
            "Import {what} from {} into the Cua Keyvault ({})",
            display_safe(&spec.app),
            caller.display()
        ))
        .await?;
        let b = self.backend.clone();
        let spec2 = spec.clone();
        let captured = tokio::task::spawn_blocking(move || b.capture_passwords(&spec2))
            .await
            .map_err(|e| Error::Backend(e.to_string()))??;
        Ok(self.store_captured(caller, captured).await?.report)
    }

    async fn store_captured(
        &self,
        caller: &CallerIdentity,
        captured: Vec<Captured>,
    ) -> Result<Stored> {
        let prepared = self.prepare_captured(captured).await?;
        let mut st = self.state.lock().await;
        Self::store_prepared(&mut st, caller, prepared)
    }

    /// The half of saving a capture that may wait: checks the items and reads
    /// their site icons. Saves nothing.
    async fn prepare_captured(&self, captured: Vec<Captured>) -> Result<Prepared> {
        if captured.len() > MAX_ITEMS_PER_SAVE {
            return Err(Error::Invalid(format!(
                "{} items in one save; the limit is {MAX_ITEMS_PER_SAVE}",
                captured.len()
            )));
        }
        let mut batch = Vec::with_capacity(captured.len());
        for c in captured {
            let mut m = c.meta;
            if m.key.is_empty() {
                return Err(Error::Invalid("an item needs a key".into()));
            }
            if !m.kind.keyed_by_path() && m.domain.as_deref().is_none_or(str::is_empty) {
                return Err(Error::Invalid(format!(
                    "a {} item needs a domain",
                    m.kind.label().to_lowercase()
                )));
            }
            if m.kind.keyed_by_path() {
                m.domain = None;
            }
            m.identity_provider = m
                .domain
                .as_deref()
                .is_some_and(crate::model::is_identity_provider);
            if m.identity_provider {
                m.policy.ttl_secs = m.policy.ttl_secs.min(crate::model::IDP_TTL_SECS);
                m.policy.unattended = false;
            }
            batch.push((m, c.payload));
        }
        // Site icons, from the browser's own local store (never the network).
        let icons = self.capture_favicons(&batch).await;
        Ok(Prepared { batch, icons })
    }

    /// The half that saves, without waiting, so a caller can make it one step
    /// with what the items are for.
    fn store_prepared(
        st: &mut State,
        caller: &CallerIdentity,
        Prepared { batch, icons }: Prepared,
    ) -> Result<Stored> {
        // The kill switch may have been turned on while the user was asked
        // or the app was read.
        if Self::settings(st)?.disabled {
            return Err(Error::Disabled);
        }
        let v = Self::vault_mut(st)?;
        // Saving the same app again upserts by key: same item, same lock.
        let saved = v.upsert_items(batch)?;
        if let Err(e) = v.set_favicons(icons) {
            tracing::warn!(error = %e, "keyvault: could not keep site icons");
        }
        let meta = v.meta()?;
        let items: Vec<ItemMeta> = saved.iter().map(|u| meta.items[&u.id].clone()).collect();
        let count = |o: UpsertOutcome| saved.iter().filter(|u| u.outcome == o).count();
        let created: Vec<String> = saved
            .iter()
            .filter(|u| u.outcome == UpsertOutcome::Created)
            .map(|u| u.id.clone())
            .collect();
        let mut e = ev("item.import", caller, "ok");
        e.detail = format!(
            "items={} created={} updated={} unchanged={}",
            saved.len(),
            created.len(),
            count(UpsertOutcome::Updated),
            count(UpsertOutcome::Unchanged)
        );
        Self::audit(st, e);
        let report = ImportReport {
            saved: saved.len(),
            created: created.len(),
            updated: count(UpsertOutcome::Updated),
            unchanged: count(UpsertOutcome::Unchanged),
        };
        Ok(Stored {
            items,
            created,
            report,
        })
    }

    /// Icons for the sites of what is about to be saved. Best effort: a
    /// missing or unreadable store means the globe stands in.
    async fn capture_favicons(&self, batch: &[(ItemMeta, ItemPayload)]) -> Vec<(String, String)> {
        use base64::Engine as _;
        let Some((first, _)) = batch.first() else {
            return Vec::new();
        };
        let (app, source) = (first.provider_id.clone(), first.source.clone());
        let mut sites: Vec<String> = batch
            .iter()
            .filter(|(m, _)| m.provider_id == app)
            .filter_map(|(m, _)| m.domain.as_deref().map(crate::record::site_of))
            .filter(|s| !s.is_empty())
            .collect();
        sites.sort();
        sites.dedup();
        if sites.is_empty() {
            return Vec::new();
        }
        let b = self.backend.clone();
        let profile = (!source.is_empty() && source != "default").then_some(source);
        let r =
            tokio::task::spawn_blocking(move || b.favicons(&app, profile.as_deref(), &sites)).await;
        match r {
            Ok(Ok(v)) => v
                .into_iter()
                .map(|(s, png)| (s, base64::engine::general_purpose::STANDARD.encode(png)))
                .collect(),
            _ => Vec::new(),
        }
    }

    /// Site icons for the list (first party; needs the browse window, since
    /// the sites are names). `png` is base64. Icons past
    /// [`MAX_LIST_BYTES`] are left out: the globe stands in for them.
    pub async fn list_favicons(&self, caller: &CallerIdentity) -> Result<Vec<SiteIcon>> {
        policy::require_first_party(caller, "listing site icons")?;
        let mut st = self.state.lock().await;
        let open = crate::now_ms() < st.browse_until_ms;
        let meta = Self::vault_mut(&mut st)?.meta()?;
        if !open {
            return Ok(Vec::new());
        }
        let mut bytes = 0;
        let mut icons = Vec::new();
        for (site, png) in &meta.favicons {
            let icon = SiteIcon {
                site: site.clone(),
                png: png.clone(),
            };
            let size = serde_json::to_vec(&icon)?.len() + 1;
            if bytes + size <= MAX_LIST_BYTES {
                bytes += size;
                icons.push(icon);
            }
        }
        Ok(icons)
    }

    /// Deletes items (first party) and wipes every live copy of them in
    /// every Space, then shreds the vault records. Nothing is deleted when
    /// any id is unknown. Returns the wiped import ids.
    pub async fn delete_items(
        &self,
        caller: &CallerIdentity,
        ids: Vec<String>,
    ) -> Result<Vec<String>> {
        policy::require_first_party(caller, "deleting Keyvault items")?;
        if ids.is_empty() || ids.len() > MAX_ITEMS_PER_SAVE {
            return Err(Error::Invalid("name the items to delete".into()));
        }
        {
            let mut st = self.state.lock().await;
            let meta = Self::vault_mut(&mut st)?.meta()?;
            if let Some(missing) = ids.iter().find(|i| !meta.items.contains_key(*i)) {
                return Err(Error::NotFound(format!("item {missing}")));
            }
        }
        let mut wiped = self
            .wipe_where(caller, |d| d.items.iter().any(|i| ids.contains(i)))
            .await?;
        let mut st = self.state.lock().await;
        let v = Self::vault_mut(&mut st)?;
        // An error may come after the items left the index.
        let removed = v.delete_items(&ids);
        let meta = v.meta()?;
        let gone: BTreeSet<&String> = ids
            .iter()
            .filter(|i| !meta.items.contains_key(*i))
            .collect();
        // Recorded while the copies above were being wiped.
        let arrived_since = meta
            .deliveries
            .iter()
            .any(|d| !d.wiped && d.items.iter().any(|i| gone.contains(i)));
        st.withdraw_in_flight(|f| {
            let deleted = f.items.iter().find(|i| gone.contains(i))?;
            Some(Withdrawal::Deleted(deleted.clone()))
        });
        if arrived_since {
            drop(st);
            wiped.extend(
                self.wipe_where(caller, |d| d.items.iter().any(|i| gone.contains(i)))
                    .await?,
            );
            st = self.state.lock().await;
        }
        let removed = removed?;
        let mut e = ev("item.delete", caller, "ok");
        if let [only] = removed.as_slice() {
            e.item = Some(only.id.clone());
        }
        e.detail = format!("count={} wiped={}", removed.len(), wiped.len());
        Self::audit(&mut st, e);
        Ok(wiped)
    }

    /// Locks or unlocks items (first party). Locked is the default: every
    /// use needs the user's approval. Unlocked allows unattended access:
    /// any agent with access to the Cua Spaces MCP may have the item
    /// written into the user's connected Spaces without asking each time.
    /// The secrets are never sent to the agent, only delivered into Spaces.
    ///
    /// Unlocking widens access, so it asks for user presence ONCE for the
    /// whole batch. Locking narrows it and does not; it also revokes the
    /// unattended grants still alive for those items. An identity provider
    /// item always asks and is reported in [`LockOutcome::skipped`].
    pub async fn set_locked(
        &self,
        caller: &CallerIdentity,
        ids: Vec<String>,
        locked: bool,
    ) -> Result<LockOutcome> {
        policy::require_first_party(caller, "locking Keyvault items")?;
        if ids.is_empty() || ids.len() > MAX_ITEMS_PER_SAVE {
            return Err(Error::Invalid("name the items to lock or unlock".into()));
        }
        let mut seen = std::collections::HashSet::new();
        let ids: Vec<String> = ids.into_iter().filter(|i| seen.insert(i.clone())).collect();
        let (changed, skipped, allowed) = {
            let mut st = self.state.lock().await;
            if !locked && Self::settings(&st)?.disabled {
                return Err(Error::Disabled);
            }
            let meta = Self::vault_mut(&mut st)?.meta()?;
            let mut changed = Vec::new();
            let mut skipped = Vec::new();
            for id in &ids {
                let it = meta
                    .items
                    .get(id)
                    .ok_or_else(|| Error::NotFound(format!("item {id}")))?;
                if locked {
                    if !it.locked() {
                        changed.push(id.clone());
                    }
                } else if it.identity_provider {
                    skipped.push(id.clone());
                } else if it.locked() {
                    changed.push(id.clone());
                }
            }
            let allowed: BTreeSet<String> = changed
                .iter()
                .flat_map(|id| meta.items[id].policy.allowed_targets.clone())
                .collect();
            (changed, skipped, allowed)
        };
        if changed.is_empty() {
            return Ok(LockOutcome { changed, skipped });
        }
        // Unlocked for a named Space means the one it is now.
        let pins = if locked {
            BTreeMap::new()
        } else {
            self.pins(allowed.iter())
        };
        if !locked {
            self.confirm(format!(
                "Allow unattended access to {} Keyvault item{}: any agent with the Cua Spaces MCP may write {} into your connected Spaces ({})",
                changed.len(),
                if changed.len() == 1 { "" } else { "s" },
                if changed.len() == 1 { "it" } else { "them" },
                caller.display()
            ))
            .await?;
        }
        let mut st = self.state.lock().await;
        let v = Self::vault_mut(&mut st)?;
        v.update_meta(|m| {
            for id in &changed {
                let it = m
                    .items
                    .get_mut(id)
                    .ok_or_else(|| Error::NotFound(format!("item {id}")))?;
                it.policy.unattended = !locked;
                it.target_ids = pins
                    .iter()
                    .filter(|(t, _)| it.policy.allowed_targets.contains(t))
                    .map(|(t, id)| (t.clone(), id.clone()))
                    .collect();
            }
            if locked {
                m.withdraw_unattended(|i| changed.iter().any(|c| c == i));
            }
            Ok(())
        })?;
        let mut e = ev(
            if locked { "item.lock" } else { "item.unlock" },
            caller,
            "ok",
        );
        e.detail = format!("count={}", changed.len());
        Self::audit(&mut st, e);
        Ok(LockOutcome { changed, skipped })
    }

    /// "Never ask again" on the unlock prompt (first party): the app skips
    /// its explanation of what unlocking allows. It never skips the
    /// presence check [`Broker::set_locked`] asks for, and turning it off
    /// again (Settings) restores the prompt. Nothing is widened by it.
    pub async fn set_skip_unlock_prompt(&self, caller: &CallerIdentity, on: bool) -> Result<()> {
        policy::require_first_party(caller, "changing Keyvault settings")?;
        let mut st = self.state.lock().await;
        let v = Self::vault_mut(&mut st)?;
        v.update_meta(|m| {
            m.settings.skip_unlock_prompt = on;
            Ok(())
        })?;
        let mut e = ev("settings.update", caller, "ok");
        e.detail = format!("skip_unlock_prompt={on}");
        Self::audit(&mut st, e);
        Ok(())
    }

    /// Sets an item's policy (first party; widening needs presence).
    pub async fn set_item_policy(
        &self,
        caller: &CallerIdentity,
        id: &str,
        mut new: ItemPolicy,
    ) -> Result<ItemMeta> {
        policy::require_first_party(caller, "changing item policies")?;
        new.ttl_secs = new.ttl_secs.clamp(60, MAX_TTL_SECS);
        // Unlocked for a named Space means the one it is now.
        let pins = if new.unattended {
            self.pins(new.allowed_targets.iter())
        } else {
            BTreeMap::new()
        };
        let (old, old_pins, label, idp) = {
            let mut st = self.state.lock().await;
            let it = Self::vault_mut(&mut st)?
                .meta()?
                .items
                .get(id)
                .ok_or_else(|| Error::NotFound(format!("item {id}")))?;
            (
                it.policy.clone(),
                it.target_ids.clone(),
                prompt_label(it),
                it.identity_provider,
            )
        };
        if idp && new.unattended {
            return Err(Error::Forbidden(
                "identity provider sessions always ask; they cannot be unlocked".into(),
            ));
        }
        let rebound = pins.iter().any(|(t, id)| old_pins.get(t) != Some(id));
        if old.widened_by(&new) || rebound {
            self.confirm(format!("Widen the Keyvault policy for {label}"))
                .await?;
        }
        let mut st = self.state.lock().await;
        let v = Self::vault_mut(&mut st)?;
        let out = v.update_meta(|m| {
            let it = m
                .items
                .get_mut(id)
                .ok_or_else(|| Error::NotFound(format!("item {id}")))?;
            // What the user confirmed (or did not have to) was measured
            // against the policy as it was then.
            let changed = it.policy != old || it.target_ids != old_pins;
            if changed && it.policy.widened_by(&new) {
                return Err(Error::Forbidden(
                    "the item's policy changed meanwhile; look at it and try again".into(),
                ));
            }
            it.policy = new.clone();
            it.target_ids = pins.clone();
            if !new.unattended {
                m.withdraw_unattended(|i| i == id);
            }
            Ok(m.items[id].clone())
        })?;
        let mut e = ev("item.policy", caller, "ok");
        e.item = Some(id.into());
        Self::audit(&mut st, e);
        Ok(out)
    }

    // ------------------------------------------------------------------
    // Consent
    // ------------------------------------------------------------------

    /// Asks for access (any verified caller). Returns the request id.
    pub async fn request_access(
        &self,
        caller: &CallerIdentity,
        req: AccessRequest,
    ) -> Result<PendingView> {
        let r = self.request_access_inner(caller, req).await;
        if r.is_ok() {
            crate::telemetry::consent(
                &self.telemetry,
                cua_telemetry::events::ConsentDecision::Requested,
            );
        }
        r
    }

    async fn request_access_inner(
        &self,
        caller: &CallerIdentity,
        mut req: AccessRequest,
    ) -> Result<PendingView> {
        if req.selectors.is_empty() || req.targets.is_empty() {
            return Err(Error::Invalid(
                "name at least one item or site and one target".into(),
            ));
        }
        if req.selectors.len() > 32 || req.targets.len() > 8 || req.reason.len() > 500 {
            return Err(Error::Invalid("request too large".into()));
        }
        validate_request_names(&req)?;
        validate_request_paths(&req)?;
        for t in &req.targets {
            validate_target(t)?;
        }
        if req.actions.is_empty() {
            req.actions = vec![Action::Teleport];
        }
        validate_request_purpose(&req)?;
        let fp = caller.fingerprint();
        let budget = budget_key(caller);
        let now = crate::now_ms();
        // Before the state lock: resolving reads (and may write) files. Only
        // an answer without a prompt needs it, so a failure counts there.
        let target_ids = self.resolve_target_ids(&req.targets);
        let mut st = self.state.lock().await;
        if Self::settings(&st)?.disabled {
            return Err(Error::Disabled);
        }
        let presence_soft_locked = Self::presence_soft_locked(&st, now)?;
        // Expire stale requests.
        let before = st.pending.len();
        st.pending
            .retain(|_, p| now.saturating_sub(p.view.created_ms) < PENDING_TTL_MS);
        crate::telemetry::expired(&self.telemetry, before - st.pending.len());
        // Global consent-prompt rate limit (across every caller): bounds the
        // total prompt volume even when several distinct identities each stay
        // under their own budget (red-team F9).
        while st
            .global_requests
            .front()
            .is_some_and(|t| now.saturating_sub(*t) > 60_000)
        {
            st.global_requests.pop_front();
        }
        if st.global_requests.len() >= MAX_REQUESTS_PER_MINUTE_GLOBAL {
            return Err(Error::RateLimited(
                "too many consent requests right now; try again in a minute".into(),
            ));
        }
        // Budgets nobody drew on for a minute are full again.
        st.requests
            .retain(|_, w| w.back().is_some_and(|t| now.saturating_sub(*t) <= 60_000));
        // Per-budget rate limit. Every unverified caller shares one budget
        // bucket, so relaunching at new paths cannot mint fresh allowances.
        let window = st.requests.entry(budget.clone()).or_default();
        while window
            .front()
            .is_some_and(|t| now.saturating_sub(*t) > 60_000)
        {
            window.pop_front();
        }
        if window.len() >= MAX_REQUESTS_PER_MINUTE {
            return Err(Error::RateLimited(
                "too many access requests; try again in a minute".into(),
            ));
        }
        // Global pending ceiling.
        if st.pending.len() >= MAX_PENDING_GLOBAL {
            return Err(Error::RateLimited(
                "too many consent requests are already waiting for the user".into(),
            ));
        }
        if st.pending.values().filter(|p| p.budget == budget).count() >= MAX_PENDING_PER_CALLER {
            return Err(Error::RateLimited(
                "this app already has requests waiting for the user".into(),
            ));
        }
        st.requests
            .entry(budget.clone())
            .or_default()
            .push_back(now);
        st.global_requests.push_back(now);
        let v = Self::vault_mut(&mut st)?;
        let meta = v.meta()?;
        let mut items: Vec<ItemMeta> = Vec::new();
        let mut needs_import = Vec::new();
        for s in &req.selectors {
            // A path selection never resolves to what the vault already
            // holds for the app: those items are not keyed by manifest path,
            // so the whole stored session would be granted. It is imported
            // on approval instead, exactly as selected.
            if req.paths.is_some() {
                needs_import.push(s.clone());
                continue;
            }
            let found: Vec<&ItemMeta> = meta.items.values().filter(|i| s.matches(i)).collect();
            if found.is_empty() {
                match s {
                    Selector::Item { id } => return Err(Error::NotFound(format!("item {id}"))),
                    Selector::Login { site } => {
                        return Err(Error::NotFound(format!(
                            "no saved password for {site} in the Keyvault (import it in Cua first)"
                        )));
                    }
                    other => needs_import.push(other.clone()),
                }
            }
            for f in found {
                if !items.iter().any(|i| i.id == f.id) {
                    items.push(f.clone());
                }
            }
        }
        let view = PendingView {
            id: uid()?,
            caller_fp: fp,
            caller_display: caller.display(),
            caller: caller.clone(),
            request: req,
            items,
            needs_import,
            created_ms: now,
        };
        // Every item is unlocked (and the `presence` policy, if on, was
        // satisfied lately): the user already allowed unattended access
        // (with presence) when they unlocked it, so this is answered
        // without a prompt. The caller still never sees a value: it gets a
        // capability token for a delivery INTO the Space.
        if !presence_soft_locked
            && view.needs_import.is_empty()
            && view.items.iter().all(|i| !i.locked())
        {
            let target_ids = target_ids?;
            if policy::unattended_eligible(
                &view.items,
                &view.request.targets,
                &target_ids,
                &view.request.actions,
            ) {
                return self.auto_grant(st, view, target_ids);
            }
        }
        st.pending.insert(
            view.id.clone(),
            Pending {
                view: view.clone(),
                budget,
            },
        );
        let login = view.request.actions.contains(&Action::Login);
        let mut e = ev(
            if login {
                "login.request"
            } else {
                "consent.request"
            },
            caller,
            "pending",
        );
        e.target = view.request.targets.first().cloned();
        e.detail = match (&view.request.agent, login) {
            (Some(a), true) => format!("request={} agent={a}", view.id),
            _ => format!("request={}", view.id),
        };
        Self::audit(&mut st, e);
        drop(st);
        // The first-party consent UI gets the full view (with cookie names and
        // domains) via notify_consent / list_pending.
        self.backend.notify_consent(&view);
        // The requesting caller may be an unverified third party; do not hand it
        // the exact cookie names and domains of the user's existing items
        // (red-team F17). It only needs the request id and its own selection.
        let mut caller_view = view;
        caller_view.items = caller_view.items.iter().map(|i| i.redacted()).collect();
        Ok(caller_view)
    }

    /// Answers an unattended-eligible request (see
    /// [`policy::unattended_eligible`]): mints the grant the user would
    /// have approved, short and single-use unless the request asked
    /// otherwise, and audits it as unattended.
    fn auto_grant(
        &self,
        mut st: tokio::sync::MutexGuard<'_, State>,
        view: PendingView,
        target_ids: BTreeMap<String, String>,
    ) -> Result<PendingView> {
        let targets = view.request.targets.clone();
        let now = crate::now_ms();
        let secs =
            policy::clamp_grant_secs(view.request.duration_secs.unwrap_or(DEFAULT_GRANT_SECS));
        let uses = match view.request.uses {
            Some(0) => None,
            Some(n) => Some(n.min(1000)),
            None => Some(1),
        };
        let item_ids: Vec<String> = view.items.iter().map(|i| i.id.clone()).collect();
        let grant = Grant {
            id: uid()?,
            request_id: view.id.clone(),
            caller_fp: view.caller_fp.clone(),
            caller_display: view.caller_display.clone(),
            items: item_ids.clone(),
            targets: targets.clone(),
            target_ids,
            actions: view.request.actions.clone(),
            created_ms: now,
            not_after_ms: now + secs * 1000,
            uses_left: uses,
            revoked: false,
            agent: view.request.agent.clone(),
            unattended: true,
        };
        let v = Self::vault_mut(&mut st)?;
        let epoch = v.update_meta(|m| {
            // The daemon can stay unlocked for months, so the unlock alone
            // does not keep this list short.
            policy::prune(m, now);
            m.grants.push(grant.clone());
            Ok(m.epoch)
        })?;
        let token = self.mint(&grant, epoch)?;
        st.decide(
            &view.id,
            &view.caller_fp,
            Decision::Granted {
                token: token.encode(),
                grant_id: grant.id.clone(),
                items: item_ids,
                targets,
                not_after_ms: grant.not_after_ms,
            },
        );
        let mut e = ev("consent.allow", &view.caller, "allow");
        e.target = view.request.targets.first().cloned();
        e.detail = format!(
            "request={} grant={} requester={} secs={secs} unattended (items unlocked) items={}",
            view.id,
            grant.id,
            view.caller_fp,
            view.items.len()
        );
        Self::audit(&mut st, e);
        drop(st);
        self.decided.notify_waiters();
        crate::telemetry::consent(
            &self.telemetry,
            cua_telemetry::events::ConsentDecision::Approved,
        );
        let mut caller_view = view;
        caller_view.items = caller_view.items.iter().map(|i| i.redacted()).collect();
        Ok(caller_view)
    }

    /// Waits up to `timeout` for the user's answer to the caller's own
    /// request. A granted token is handed over once.
    pub async fn await_decision(
        &self,
        caller: &CallerIdentity,
        request_id: &str,
        timeout: Duration,
    ) -> Result<Decision> {
        let fp = caller.fingerprint();
        let deadline = tokio::time::Instant::now() + timeout.min(Duration::from_secs(120));
        // Bounded: each pass either returns or waits for a notification or
        // the deadline.
        for _ in 0..10_000 {
            // Registered before looking, or an answer that lands between the
            // look and the wait would go unnoticed until the deadline.
            let notified = self.decided.notified();
            {
                let mut st = self.state.lock().await;
                if let Some(d) = st.decided.get(request_id) {
                    if d.owner != fp {
                        return Err(Error::Forbidden("not your request".into()));
                    }
                    let d = st.decided.remove(request_id).expect("present");
                    return Ok(d.decision);
                }
                match st.pending.get(request_id) {
                    Some(p) if p.view.caller_fp != fp => {
                        return Err(Error::Forbidden("not your request".into()));
                    }
                    Some(p)
                        if crate::now_ms().saturating_sub(p.view.created_ms) >= PENDING_TTL_MS =>
                    {
                        st.pending.remove(request_id);
                        return Ok(Decision::Denied {
                            reason: "the request expired".into(),
                        });
                    }
                    Some(_) => {}
                    None => return Err(Error::NotFound(format!("request {request_id}"))),
                }
            }
            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                return Ok(Decision::Pending);
            }
        }
        Ok(Decision::Pending)
    }

    /// Pending requests (first party: the consent UI).
    pub async fn list_pending(&self, caller: &CallerIdentity) -> Result<Vec<PendingView>> {
        policy::require_first_party(caller, "listing consent requests")?;
        let now = crate::now_ms();
        let mut st = self.state.lock().await;
        let before = st.pending.len();
        st.pending
            .retain(|_, p| now.saturating_sub(p.view.created_ms) < PENDING_TTL_MS);
        crate::telemetry::expired(&self.telemetry, before - st.pending.len());
        Ok(st.pending.values().map(|p| p.view.clone()).collect())
    }

    /// Declines a request (first party; no presence needed).
    pub async fn deny(&self, caller: &CallerIdentity, request_id: &str) -> Result<()> {
        let r = self.deny_inner(caller, request_id).await;
        if r.is_ok() {
            crate::telemetry::consent(
                &self.telemetry,
                cua_telemetry::events::ConsentDecision::Denied,
            );
        }
        r
    }

    async fn deny_inner(&self, caller: &CallerIdentity, request_id: &str) -> Result<()> {
        policy::require_first_party(caller, "answering consent requests")?;
        let mut st = self.state.lock().await;
        let p = st
            .pending
            .remove(request_id)
            .ok_or_else(|| Error::NotFound(format!("request {request_id}")))?;
        st.decide(
            request_id,
            &p.view.caller_fp,
            Decision::Denied {
                reason: "the user declined".into(),
            },
        );
        let login = p.view.request.actions.contains(&Action::Login);
        let mut e = ev(
            if login {
                "login.denied"
            } else {
                "consent.deny"
            },
            caller,
            "deny",
        );
        e.target = p.view.request.targets.first().cloned();
        e.detail = format!("request={request_id} requester={}", p.view.caller_fp);
        Self::audit(&mut st, e);
        drop(st);
        self.decided.notify_waiters();
        Ok(())
    }

    /// Approves a request (first party + user presence), optionally
    /// narrowed, importing missing sites first. Mints the requester's token.
    pub async fn approve(
        &self,
        caller: &CallerIdentity,
        request_id: &str,
        opts: ApproveOptions,
    ) -> Result<Grant> {
        let r = self.approve_inner(caller, request_id, opts).await;
        if r.is_ok() {
            crate::telemetry::consent(
                &self.telemetry,
                cua_telemetry::events::ConsentDecision::Approved,
            );
        }
        r
    }

    async fn approve_inner(
        &self,
        caller: &CallerIdentity,
        request_id: &str,
        opts: ApproveOptions,
    ) -> Result<Grant> {
        policy::require_first_party(caller, "approving consent requests")?;
        let view = {
            let st = self.state.lock().await;
            if Self::settings(&st)?.disabled {
                return Err(Error::Disabled);
            }
            st.pending
                .get(request_id)
                .map(|p| p.view.clone())
                .ok_or_else(|| Error::NotFound(format!("request {request_id}")))?
        };
        let targets: Vec<String> = match &opts.targets {
            Some(t) => view
                .request
                .targets
                .iter()
                .filter(|x| t.contains(x))
                .cloned()
                .collect(),
            None => view.request.targets.clone(),
        };
        if targets.is_empty() {
            return Err(Error::Invalid("no target left after narrowing".into()));
        }
        // Red-team F1: pin every approved target to the immutable id it
        // resolves to right now. Delivery re-resolves and refuses a changed id.
        let target_ids = self.resolve_target_ids(&targets)?;
        let secs = policy::clamp_grant_secs(
            opts.duration_secs
                .or(view.request.duration_secs)
                .unwrap_or(DEFAULT_GRANT_SECS),
        );
        let uses = match opts.uses.or(view.request.uses) {
            Some(0) => None,
            Some(n) => Some(n.min(1000)),
            None => Some(1),
        };
        // Checked before the user is asked, like the request's own selection.
        let paths = opts.paths.as_deref().or(view.request.paths.as_deref());
        let specs = imports_for(&view.needs_import, &opts, view.request.paths.as_deref())
            .into_iter()
            .map(checked_selection)
            .collect::<Result<Vec<_>>>()?;
        let what = describe_selection(&view, paths);
        let reason = if view.request.actions.contains(&Action::Login) {
            let who = match &view.request.agent {
                Some(a) => format!("agent {} ({})", display_safe(a), view.caller_display),
                None => view.caller_display.clone(),
            };
            let mut sites: Vec<String> = view
                .items
                .iter()
                .filter_map(|i| i.domain.as_deref().map(crate::record::site_of))
                .collect();
            sites.sort();
            sites.dedup();
            format!(
                "Allow {who} to sign in to {} in {} ({})",
                if sites.is_empty() {
                    what.clone()
                } else {
                    sites.join(", ")
                },
                describe_targets(&targets, &target_ids),
                match uses {
                    Some(1) => "once".to_string(),
                    Some(n) => format!("{n} times"),
                    None => format!("for {}", human_secs(secs)),
                }
            )
        } else {
            format!(
                "Allow {} to teleport {} to {} for {}",
                view.caller_display,
                what,
                describe_targets(&targets, &target_ids),
                human_secs(secs)
            )
        };
        self.confirm(reason).await?;

        // Read what the request named but the vault does not hold yet. Reading
        // can take long and the request can be denied meanwhile, so nothing is
        // saved until the request is known to be still open, under the lock
        // that also grants it.
        let mut imports = Vec::new();
        for spec in specs {
            let captured = self.capture_confirmed(spec).await?;
            imports.push(self.prepare_captured(captured).await?);
        }
        let mut st = self.state.lock().await;
        if !st.pending.contains_key(request_id) {
            return Err(Error::NotFound(format!(
                "request {request_id} (already answered)"
            )));
        }
        let before: BTreeSet<String> = Self::vault_mut(&mut st)?
            .meta()?
            .items
            .keys()
            .cloned()
            .collect();
        let approval = Approval {
            targets,
            target_ids,
            secs,
            uses,
            keep: opts.items,
        };
        match self.store_and_grant(&mut st, caller, &view, imports, approval) {
            Ok(grant) => {
                drop(st);
                self.decided.notify_waiters();
                Ok(grant)
            }
            Err(e) => {
                Self::roll_back_imports(&mut st, caller, &before, request_id);
                Err(e)
            }
        }
    }

    /// Saves what an approval imports and grants it. Never waits, so nothing
    /// can answer the request between the two; on an error the caller rolls
    /// the saved items back.
    fn store_and_grant(
        &self,
        st: &mut State,
        caller: &CallerIdentity,
        view: &PendingView,
        imports: Vec<Prepared>,
        approval: Approval,
    ) -> Result<Grant> {
        let Approval {
            targets,
            target_ids,
            secs,
            uses,
            keep,
        } = approval;
        let request_id = view.id.as_str();
        let mut item_ids: Vec<String> = view.items.iter().map(|i| i.id.clone()).collect();
        for prepared in imports {
            for it in Self::store_prepared(st, caller, prepared)?.items {
                if !item_ids.contains(&it.id) {
                    item_ids.push(it.id);
                }
            }
        }
        if let Some(keep) = &keep {
            item_ids.retain(|i| keep.contains(i));
        }
        if item_ids.is_empty() {
            return Err(Error::Invalid("no items left to grant".into()));
        }
        let now = crate::now_ms();
        st.pending.remove(request_id);
        let v = Self::vault_mut(st)?;
        {
            let meta = v.meta()?;
            for i in &item_ids {
                let it = meta
                    .items
                    .get(i)
                    .ok_or_else(|| Error::NotFound(format!("item {i}")))?;
                for t in &targets {
                    if !it.policy.allows_target(t) {
                        return Err(Error::Forbidden(format!(
                            "item {} may not go to {t} (its policy)",
                            it.label()
                        )));
                    }
                }
            }
        }
        let grant = Grant {
            id: uid()?,
            request_id: request_id.into(),
            caller_fp: view.caller_fp.clone(),
            caller_display: view.caller_display.clone(),
            items: item_ids.clone(),
            targets: targets.clone(),
            target_ids,
            actions: view.request.actions.clone(),
            created_ms: now,
            not_after_ms: now + secs * 1000,
            uses_left: uses,
            revoked: false,
            agent: view.request.agent.clone(),
            unattended: false,
        };
        // Saving the grant is the last step that can fail.
        let token = self.mint(&grant, v.meta()?.epoch)?;
        v.update_meta(|m| {
            policy::prune(m, now);
            m.grants.push(grant.clone());
            Ok(())
        })?;
        st.decide(
            request_id,
            &view.caller_fp,
            Decision::Granted {
                token: token.encode(),
                grant_id: grant.id.clone(),
                items: item_ids,
                targets,
                not_after_ms: grant.not_after_ms,
            },
        );
        let mut e = ev("consent.allow", caller, "allow");
        e.detail = format!(
            "request={request_id} grant={} requester={} secs={secs}",
            grant.id, view.caller_fp
        );
        Self::audit(st, e);
        Ok(grant)
    }

    /// Shreds the items a failed approval saved: every item that is not in
    /// `before`. That also covers a save that failed after it was committed.
    fn roll_back_imports(
        st: &mut State,
        caller: &CallerIdentity,
        before: &BTreeSet<String>,
        request_id: &str,
    ) {
        let undone = Self::vault_mut(st).and_then(|v| {
            let new: Vec<String> = v
                .meta()?
                .items
                .keys()
                .filter(|id| !before.contains(*id))
                .cloned()
                .collect();
            if !new.is_empty() {
                v.delete_items(&new)?;
            }
            Ok(new.len())
        });
        let mut e = match undone {
            Ok(0) => return,
            Ok(n) => {
                let mut e = ev("item.delete", caller, "ok");
                e.detail = format!("approval failed; imports rolled back count={n}");
                e
            }
            Err(error) => {
                tracing::warn!(%error, "keyvault: could not roll back a failed approval's imports");
                let mut e = ev("item.delete", caller, "error");
                e.detail = "approval failed; its imports could not be rolled back".into();
                e
            }
        };
        e.detail.push_str(&format!(" request={request_id}"));
        Self::audit(st, e);
    }

    fn mint(&self, grant: &Grant, epoch: u64) -> Result<Capability> {
        let actions: BTreeSet<Action> = grant.actions.iter().copied().collect();
        Ok(Capability::mint(
            &self.root,
            &uid()?,
            &[
                Caveat::Grant(grant.id.clone()),
                Caveat::Caller(grant.caller_fp.clone()),
                Caveat::Actions(actions),
                Caveat::Items(grant.items.iter().cloned().collect()),
                Caveat::Targets(grant.targets.iter().cloned().collect()),
                // Bind the token to the immutable ids the grant was pinned to
                // (red-team F1). Delivery resolves the name and it must match.
                Caveat::TargetIds(grant.target_ids.values().cloned().collect()),
                Caveat::NotAfter(grant.not_after_ms / 1000),
                Caveat::Epoch(epoch),
            ],
        ))
    }

    /// Grants (first party).
    pub async fn list_grants(&self, caller: &CallerIdentity) -> Result<Vec<Grant>> {
        policy::require_first_party(caller, "listing grants")?;
        let mut st = self.state.lock().await;
        Ok(Self::vault_mut(&mut st)?.meta()?.grants.clone())
    }

    /// Revokes a grant, or every grant with `"*"` (first party). Revoking
    /// all also bumps the epoch, killing every outstanding token.
    pub async fn revoke_grant(&self, caller: &CallerIdentity, id: &str) -> Result<usize> {
        policy::require_first_party(caller, "revoking grants")?;
        let mut st = self.state.lock().await;
        let v = Self::vault_mut(&mut st)?;
        let n = v.update_meta(|m| {
            let mut n = 0;
            for g in &mut m.grants {
                if (id == "*" || g.id == id) && !g.revoked {
                    g.revoked = true;
                    n += 1;
                }
            }
            if id == "*" {
                m.epoch += 1;
            }
            Ok(n)
        })?;
        if n == 0 && id != "*" {
            return Err(Error::NotFound(format!("grant {id}")));
        }
        let mut e = ev("grant.revoke", caller, "ok");
        e.detail = format!("grant={id} count={n}");
        Self::audit(&mut st, e);
        Ok(n)
    }

    // ------------------------------------------------------------------
    // Rules
    // ------------------------------------------------------------------

    /// Rules (first party).
    pub async fn list_rules(&self, caller: &CallerIdentity) -> Result<Vec<UnattendedRule>> {
        policy::require_first_party(caller, "listing rules")?;
        let mut st = self.state.lock().await;
        Ok(Self::vault_mut(&mut st)?.meta()?.rules.clone())
    }

    /// Adds an unattended rule (first party + presence). Callers must be
    /// team-signed identities the vault has seen verified: a fingerprint
    /// from a grant or a pending request.
    pub async fn add_rule(
        &self,
        caller: &CallerIdentity,
        spec: RuleSpec,
    ) -> Result<UnattendedRule> {
        policy::require_first_party(caller, "adding unattended rules")?;
        for t in &spec.targets {
            if t != "*" {
                validate_target(t)?;
            }
        }
        let now = crate::now_ms();
        // Red-team F1: pin each concretely-named target to its immutable id
        // now. `*` cannot be pinned and stays an explicit "any Space" opt-in.
        let concrete: Vec<String> = spec.targets.iter().filter(|t| *t != "*").cloned().collect();
        let target_ids = self.resolve_target_ids(&concrete)?;
        let mut rule = UnattendedRule {
            id: uid()?,
            items: spec.items.clone(),
            targets: spec.targets.clone(),
            target_ids,
            callers: spec.callers.clone(),
            created_ms: now,
            not_after_ms: now.saturating_add(
                spec.duration_secs
                    .unwrap_or(DEFAULT_RULE_SECS)
                    .saturating_mul(1000),
            ),
            enabled: true,
            note: spec.note.clone(),
        };
        {
            let mut st = self.state.lock().await;
            let known = self.known_rule_callers(&mut st)?;
            let meta = Self::vault_mut(&mut st)?.meta()?.clone();
            policy::validate_rule(&mut rule, &meta, now)?;
            for c in &mut rule.callers {
                match known.get(&c.fp) {
                    Some(id) if policy::rule_eligible(id) => c.display = id.display(),
                    Some(_) => {
                        return Err(Error::Forbidden(format!(
                            "{} is not team-signed; unattended rules need a signed app",
                            c.fp
                        )));
                    }
                    None => {
                        return Err(Error::Invalid(format!(
                            "unknown caller {}: it must have asked the Keyvault before (see grants or pending)",
                            c.fp
                        )));
                    }
                }
            }
        }
        let who: Vec<String> = rule.callers.iter().map(|c| c.display.clone()).collect();
        self.confirm(format!(
            "Let {} teleport {} item(s) to {} without asking, for {}",
            who.join(", "),
            rule.items.len(),
            describe_targets(&rule.targets, &rule.target_ids),
            human_secs((rule.not_after_ms - now) / 1000)
        ))
        .await?;
        let mut st = self.state.lock().await;
        let v = Self::vault_mut(&mut st)?;
        v.update_meta(|m| {
            // An item may have been locked, narrowed or deleted while the
            // user was asked.
            policy::validate_rule(&mut rule, m, now)?;
            m.rules.push(rule.clone());
            Ok(())
        })?;
        let mut e = ev("rule.add", caller, "ok");
        e.detail = format!("rule={}", rule.id);
        Self::audit(&mut st, e);
        Ok(rule)
    }

    /// Callers the vault has verified in this run or recorded in grants.
    fn known_rule_callers(&self, st: &mut State) -> Result<HashMap<String, CallerIdentity>> {
        let mut out = HashMap::new();
        for p in st.pending.values() {
            out.insert(p.view.caller_fp.clone(), p.view.caller.clone());
        }
        // Grants store the display only; rebuild a signed identity marker
        // from the pending/seen cache when available.
        for (fp, id) in st.seen_callers() {
            out.entry(fp).or_insert(id);
        }
        Ok(out)
    }

    /// Removes (or disables) a rule (first party).
    pub async fn remove_rule(&self, caller: &CallerIdentity, id: &str) -> Result<()> {
        policy::require_first_party(caller, "removing rules")?;
        let mut st = self.state.lock().await;
        let v = Self::vault_mut(&mut st)?;
        v.update_meta(|m| {
            let before = m.rules.len();
            m.rules.retain(|r| r.id != id);
            if before == m.rules.len() {
                return Err(Error::NotFound(format!("rule {id}")));
            }
            Ok(())
        })?;
        let mut e = ev("rule.remove", caller, "ok");
        e.detail = format!("rule={id}");
        Self::audit(&mut st, e);
        Ok(())
    }

    // ------------------------------------------------------------------
    // Teleport and release
    // ------------------------------------------------------------------

    /// Delivers items into a target, authorized by a token, a rule, or (for
    /// first parties) user presence right now.
    pub async fn teleport(
        &self,
        caller: &CallerIdentity,
        req: TeleportRequest,
    ) -> Result<TeleportOutcome> {
        self.teleport_with_options(caller, req, DeliveryOptions::default())
            .await
    }

    /// [`Self::teleport`] with the user's [`DeliveryOptions`].
    pub async fn teleport_with_options(
        &self,
        caller: &CallerIdentity,
        req: TeleportRequest,
        options: DeliveryOptions,
    ) -> Result<TeleportOutcome> {
        let started = std::time::Instant::now();
        let items = req.items.len() as u64;
        // The provider (a public catalog id such as `chrome`) of the first
        // item, read without changing anything; `other` when unknown.
        let app = {
            let st = self.state.lock().await;
            st.vault
                .as_ref()
                .filter(|v| v.is_unlocked())
                .and_then(|v| v.meta().ok())
                .and_then(|m| {
                    req.items
                        .first()
                        .and_then(|i| m.items.get(i))
                        .map(|it| it.provider_id.clone())
                })
                .unwrap_or_default()
        };
        let launch = req.launch;
        let r = self
            .teleport_inner(
                caller,
                req,
                PresenceAlready::NotConfirmed,
                None,
                launch,
                options,
            )
            .await;
        crate::telemetry::teleport(&self.telemetry, caller, &app, started, &r, items);
        r
    }

    async fn teleport_inner(
        &self,
        caller: &CallerIdentity,
        req: TeleportRequest,
        presence: PresenceAlready,
        stage: Option<StageSink>,
        launch: bool,
        options: DeliveryOptions,
    ) -> Result<TeleportOutcome> {
        validate_target(&req.target)?;
        if req.items.is_empty() {
            return Err(Error::Invalid("no items".into()));
        }
        let fp = caller.fingerprint();
        let now = crate::now_ms();
        // Red-team F1: resolve the requested name to its immutable id now, so
        // authorization and delivery both act on the id the user approved, not
        // a name an attacker may have re-pointed to their own Space.
        let target = self.resolve(&req.target)?;
        if let PresenceAlready::Confirmed { target_id, .. } = &presence
            && *target_id != target.id
        {
            let mut st = self.state.lock().await;
            let mut e = ev("teleport.deny", caller, "deny");
            e.target = Some(req.target.clone());
            e.detail = "the Space changed after the user was asked (rebinding)".into();
            Self::audit(&mut st, e);
            return Err(Error::Forbidden(format!(
                "{} is not the Space it was when you were asked; refusing (rebinding)",
                req.target
            )));
        }
        // Phase 1 (locked): authorize and read payloads.
        let (authority, shipments, reason, expires_ms) = {
            let mut st = self.state.lock().await;
            let disabled = Self::settings(&st)?.disabled;
            if disabled {
                let mut e = ev("teleport.deny", caller, "deny");
                e.target = Some(req.target.clone());
                e.detail = "kill switch".into();
                Self::audit(&mut st, e);
                return Err(Error::Disabled);
            }
            if options.relay_plaintext_ack && (!caller.first_party || req.token.is_some()) {
                let mut e = ev("teleport.deny", caller, "deny");
                e.target = Some(req.target.clone());
                e.detail = "relay_plaintext_ack without the user".into();
                Self::audit(&mut st, e);
                return Err(Error::Forbidden(
                    "only the user, in Cua, can accept a delivery the relay could read".into(),
                ));
            }
            let presence_soft_locked = Self::presence_soft_locked(&st, now)?;
            let v = Self::vault_mut(&mut st)?;
            let meta = v.meta()?.clone();
            for i in &req.items {
                let it = meta
                    .items
                    .get(i)
                    .ok_or_else(|| Error::NotFound(format!("item {i}")))?;
                if !it.policy.allows_target(&req.target) {
                    return Err(Error::Forbidden(format!(
                        "item {i} may not go to {} (its policy)",
                        req.target
                    )));
                }
            }
            let authority = if let Some(tok) = &req.token {
                let cap = Capability::decode(tok)?;
                let grants = meta.grants.clone();
                let live = move |g: &str| grants.iter().any(|x| x.id == g && x.is_live(now));
                let mut grant = None;
                // Record single-use nonces once every item in this batch passes,
                // so a multi-item delivery acts as one use and a rejected item
                // does not consume the token's nonce.
                let mut batch_nonces = BTreeSet::new();
                for i in &req.items {
                    let verified = {
                        let existing = &st.nonces;
                        let mut item_nonces = BTreeSet::new();
                        let mut consume = |n: &str| {
                            if existing.contains_key(n) || !item_nonces.insert(n.to_string()) {
                                return false;
                            }
                            batch_nonces.insert(n.to_string());
                            true
                        };
                        let mut ctx = VerifyContext {
                            now: now / 1000,
                            caller: &fp,
                            action: Action::Teleport,
                            item: i,
                            target: Some(&req.target),
                            target_id: Some(&target.id),
                            epoch: meta.epoch,
                            grant_is_live: &live,
                            consume_nonce: &mut consume,
                        };
                        cap.verify(&self.root, &mut ctx)
                    };
                    match verified.and_then(|g| bound_grant(&meta, g, &target)) {
                        Ok(g) => grant = Some(g),
                        Err(err) => {
                            let mut e = ev("teleport.deny", caller, "deny");
                            e.item = Some(i.clone());
                            e.target = Some(req.target.clone());
                            e.detail = err.to_string();
                            Self::audit(&mut st, e);
                            return Err(err);
                        }
                    }
                }
                let grant = grant.expect("items is non-empty");
                if presence_soft_locked && meta.granted_unattended(&grant) {
                    return Err(Error::Locked);
                }
                for n in batch_nonces {
                    st.nonces.insert(n, now);
                }
                Authority::Grant(grant)
            } else if options.relay_plaintext_ack {
                // The user's own answer (first party, checked above): a rule
                // that also matches must not skip the prompt.
                Authority::Interactive
            } else if let Some(rule_id) = req
                .items
                .iter()
                .map(|i| {
                    policy::matching_rule(&meta, &fp, i, &req.target, &target.id, now)
                        .map(|r| r.id.clone())
                })
                .collect::<Option<Vec<_>>>()
                .and_then(|ids| ids.into_iter().next())
            {
                if presence_soft_locked {
                    return Err(Error::Locked);
                }
                Authority::Rule(rule_id)
            } else if caller.first_party {
                Authority::Interactive
            } else if req
                .items
                .iter()
                .all(|i| meta.rules.iter().any(|r| r.names(&fp, i, &req.target, now)))
            {
                // Red-team F1: a rule for a named target covers the Space it
                // was written for, not the one that has the name now.
                let mut e = ev("teleport.deny", caller, "deny");
                e.target = Some(req.target.clone());
                e.detail = "rule target identity changed (rebinding)".into();
                Self::audit(&mut st, e);
                return Err(Error::Forbidden(REBOUND_RULE.into()));
            } else {
                let mut e = ev("teleport.deny", caller, "deny");
                e.target = Some(req.target.clone());
                e.detail = "no token or rule".into();
                Self::audit(&mut st, e);
                return Err(Error::Forbidden(
                    "request access first (the user approves it in Cua)".into(),
                ));
            };
            let v = Self::vault_mut(&mut st)?;
            if let Authority::Grant(g) = &authority {
                v.update_meta(|m| {
                    if let Some(gr) = m.grants.iter_mut().find(|x| &x.id == g)
                        && let Some(n) = gr.uses_left.as_mut()
                    {
                        *n = n.saturating_sub(1);
                    }
                    Ok(())
                })?;
            }
            // Group by provider. The receiver keeps one import per provider,
            // so a new one replaces the live ones of the same Space and
            // brings their items again.
            let passwords_ok =
                req.include_passwords && authority == Authority::Interactive && caller.first_party;
            let mut asked: BTreeMap<&str, Vec<String>> = BTreeMap::new();
            for i in &req.items {
                let it = &meta.items[i];
                let ids = asked.entry(it.provider_id.as_str()).or_default();
                // Saved passwords stay sealed: the site-login fill reads
                // them, and a delivery carries them only when the user
                // ticked them in the review (interactive, first party).
                if (it.kind.deliverable() || passwords_ok) && !ids.contains(i) {
                    ids.push(i.clone());
                }
            }
            let covered = |i: &String| match &authority {
                Authority::Interactive => true,
                Authority::Grant(g) => meta
                    .grants
                    .iter()
                    .any(|x| &x.id == g && x.items.contains(i)),
                Authority::Rule(_) => {
                    policy::matching_rule(&meta, &fp, i, &req.target, &target.id, now).is_some()
                }
            };
            let mut shipments = Vec::new();
            for (provider, requested) in asked {
                if requested.is_empty() {
                    continue;
                }
                let carried = carried_items(
                    &meta,
                    &target,
                    provider,
                    &requested,
                    passwords_ok,
                    (authority != Authority::Interactive).then_some(&covered),
                    now,
                );
                let mut payloads = Vec::new();
                for i in requested.iter().chain(&carried) {
                    // A big file's bytes live in a blob; put them back.
                    payloads.push(v.inline_blobs(&v.read_payload(i)?)?);
                }
                // Items are one secret apiece: the provider's codec
                // reassembles them into the entries the receiver installs
                // (and re-encrypts for its own machine).
                shipments.push(Shipment {
                    provider: provider.to_string(),
                    scope: payloads[0].scope.clone(),
                    entries: crate::record::codec_for(provider).import(&payloads)?,
                    revs: requested
                        .iter()
                        .chain(&carried)
                        .map(|i| (i.clone(), meta.items[i].rev))
                        .collect(),
                    requested,
                    carried,
                    superseded: live_in(&meta, &target.id, provider, now).cloned().collect(),
                });
            }
            if shipments.is_empty() {
                return Err(Error::Invalid(
                    "these items hold only saved passwords, which sign in through site login \
                     and are never delivered"
                        .into(),
                ));
            }
            let shipped = || {
                shipments
                    .iter()
                    .flat_map(|s| s.requested.iter().chain(&s.carried))
            };
            let ttl = shipped()
                .map(|i| meta.items[i].policy.ttl_secs)
                .min()
                .unwrap_or(crate::model::DEFAULT_TTL_SECS);
            // Auto-wipe off (the default): the copy stays until it is wiped.
            let mut expires_ms = crate::model::delivery_expiry(meta.settings.auto_wipe, now, ttl);
            // Bringing an item again does not extend its stay unless this
            // authorization covers it too.
            for s in &shipments {
                for d in &s.superseded {
                    if d.expires_ms != crate::model::NO_EXPIRY
                        && s.carried.iter().any(|i| d.items.contains(i) && !covered(i))
                        && (expires_ms == crate::model::NO_EXPIRY || d.expires_ms < expires_ms)
                    {
                        expires_ms = d.expires_ms;
                    }
                }
            }
            let carried: Vec<String> = shipments.iter().flat_map(|s| s.carried.clone()).collect();
            let asks = authority == Authority::Interactive
                && match &presence {
                    PresenceAlready::NotConfirmed => true,
                    PresenceAlready::Confirmed { carried: shown, .. } => {
                        carried.iter().any(|i| !shown.contains(i))
                    }
                };
            let reason = asks.then(|| {
                let requested = shipments.iter().flat_map(|s| &s.requested);
                format!(
                    "Teleport {} to {} [{}]{}{} ({})",
                    prompt_labels(requested.map(|i| &meta.items[i]), 10),
                    req.target,
                    short_id(&target.id),
                    describe_carried(&meta, &carried),
                    describe_relay(options),
                    caller.display()
                )
            });
            (authority, shipments, reason, expires_ms)
        };
        if let Some(reason) = reason {
            self.confirm(reason).await?;
            self.still(caller, &target, "teleport.deny").await?;
        }
        let flight = Arc::new(InFlight {
            items: shipments
                .iter()
                .flat_map(|s| s.revs.keys().cloned())
                .collect(),
            withdrawn: std::sync::OnceLock::new(),
        });
        // Record the authorization before anything leaves the vault, and
        // refuse when the log cannot take it (grants, rules and interactive
        // alike), so no delivery is ever missing from the audit log.
        {
            let requested: usize = shipments.iter().map(|s| s.requested.len()).sum();
            let carried: usize = shipments.iter().map(|s| s.carried.len()).sum();
            // In the Space now, and gone from it with the import this replaces.
            let left_out = shipments
                .iter()
                .flat_map(|s| {
                    let old = s.superseded.iter().flat_map(|d| &d.items);
                    old.filter(|i| !s.revs.contains_key(*i))
                })
                .collect::<BTreeSet<_>>()
                .len();
            let mut st = self.state.lock().await;
            // The kill switch or a policy may have changed while the user was
            // asked.
            if let Some(err) = Self::withdrawn(&mut st, &shipments, &target)? {
                let mut e = ev("teleport.deny", caller, "deny");
                e.target = Some(req.target.clone());
                e.detail = format!("withdrawn before delivery: {err}");
                Self::audit(&mut st, e);
                return Err(err);
            }
            let mut e = ev("teleport.authorize", caller, "allow");
            e.target = Some(req.target.clone());
            e.detail = format!("{} items={requested}", authority.describe());
            if carried > 0 {
                e.detail.push_str(&format!(" carried={carried}"));
            }
            if left_out > 0 {
                e.detail.push_str(&format!(" left_out={left_out}"));
            }
            if req.include_passwords {
                e.detail.push_str(" INCLUDING SAVED PASSWORDS");
            }
            if options.relay_plaintext_ack {
                e.detail.push_str(" RELAY COULD READ IT (accepted)");
            }
            Self::audit_required(&mut st, e)?;
            // Under the same lock as the check above: from here on, whoever
            // withdraws an item finds this teleport.
            st.in_flight.retain(|f| f.strong_count() > 0);
            st.in_flight.push(Arc::downgrade(&flight));
        }
        // Phase 2 (unlocked): supersede, deliver.
        let mut outcome = TeleportOutcome {
            authority: authority.describe(),
            expires_ms,
            ..Default::default()
        };
        let mut delivered: Vec<(Shipment, DeliveryOutcome)> = Vec::new();
        let mut failed = None;
        for mut s in shipments {
            if flight.withdrawn.get().is_some() {
                break;
            }
            for d in &s.superseded {
                // Best effort: a failed wipe of the superseded import still
                // leaves its own TTL to clean up.
                let _ = self
                    .backend
                    .wipe(&d.target, d.target_id.as_deref(), &d.import_id)
                    .await;
            }
            let entries = std::mem::take(&mut s.entries);
            let res = self
                .backend
                .deliver_with_options(
                    &target,
                    &s.provider,
                    &s.scope,
                    entries,
                    expires_ms,
                    stage.clone().unwrap_or_else(|| Arc::new(|_| {})),
                    launch,
                    options,
                )
                .await;
            match res {
                Ok(o) => {
                    outcome.deliveries.push(o.clone());
                    delivered.push((s, o));
                }
                Err(err) => {
                    let mut st = self.state.lock().await;
                    let mut e = ev("teleport.deliver", caller, "error");
                    e.target = Some(req.target.clone());
                    e.detail = format!("{} {err}", authority.describe());
                    Self::audit(&mut st, e);
                    failed = Some(err);
                    break;
                }
            }
        }
        if delivered.is_empty()
            && let Some(err) = failed
        {
            return Err(err);
        }
        // Phase 3 (locked): record every item that arrived (also when a later
        // provider failed); if the kill switch flipped meanwhile, wipe.
        let requested = delivered.iter().flat_map(|(s, _)| &s.requested);
        let carried = delivered.iter().flat_map(|(s, _)| &s.carried);
        outcome.items = requested.clone().chain(carried.clone()).cloned().collect();
        let event = |i: &String, note: &str| {
            let mut e = ev("teleport.deliver", caller, "allow");
            e.item = Some(i.clone());
            e.target = Some(req.target.clone());
            e.detail = format!("{}{note}", authority.describe());
            e
        };
        let events = requested
            .map(|i| event(i, ""))
            .chain(carried.map(|i| event(i, " carried (already in this Space)")));
        let arrived: Vec<Delivery> = delivered
            .iter()
            .map(|(s, o)| Delivery {
                import_id: o.import_id.clone(),
                target: req.target.clone(),
                target_id: Some(target.id.clone()),
                provider_id: s.provider.clone(),
                items: s.requested.iter().chain(&s.carried).cloned().collect(),
                revs: s.revs.clone(),
                caller_fp: fp.clone(),
                delivered_ms: now,
                expires_ms,
                wiped: false,
            })
            .collect();
        let mut st = self.state.lock().await;
        if st.vault.as_ref().is_some_and(|v| !v.is_unlocked()) {
            drop(st);
            self.take_back(caller, arrived).await;
            return Err(Error::Locked);
        }
        let disabled_now = Self::settings(&st).map(|s| s.disabled).unwrap_or(true);
        let imports: BTreeSet<String> = arrived.iter().map(|d| d.import_id.clone()).collect();
        let v = Self::vault_mut(&mut st)?;
        let recorded = v.record_delivery(events, |m| {
            for (s, _) in &delivered {
                for d in &mut m.deliveries {
                    if s.superseded.iter().any(|x| x.import_id == d.import_id) {
                        d.wiped = true;
                    }
                }
            }
            m.deliveries.extend(arrived);
        });
        drop(st);
        if disabled_now {
            let _ = self
                .wipe_where(caller, |d| d.target_id.as_deref() == Some(&target.id))
                .await;
            return Err(Error::Disabled);
        }
        if let Some(why) = flight.withdrawn.get() {
            self.wipe_where(caller, |d| {
                d.target_id.as_deref() == Some(&target.id) && imports.contains(&d.import_id)
            })
            .await?;
            return Err(why.error());
        }
        recorded?;
        match failed {
            Some(err) => Err(err),
            None => Ok(outcome),
        }
    }

    /// The vault was locked while these copies were on their way, so its index
    /// cannot record them: they are wiped again. One that cannot be wiped is
    /// kept for the next unlock to record, so the user can still see it.
    async fn take_back(&self, caller: &CallerIdentity, arrived: Vec<Delivery>) {
        for d in arrived {
            let wipe = self
                .backend
                .wipe(&d.target, d.target_id.as_deref(), &d.import_id);
            let wiped = matches!(wipe.await, Ok(_) | Err(Error::NotFound(_)));
            let mut st = self.state.lock().await;
            let mut e = ev("target.wipe", caller, if wiped { "ok" } else { "error" });
            e.target = Some(d.target.clone());
            e.detail = format!("import={} locked during the delivery", d.import_id);
            Self::audit(&mut st, e);
            if !wiped {
                st.unrecorded.push(d);
                // Unlocked again already: there is no next unlock to wait for.
                Self::record_late(&mut st);
            }
        }
    }

    /// Records the copies [`Self::take_back`] had to leave in a Space.
    fn record_late(st: &mut State) {
        let late = std::mem::take(&mut st.unrecorded);
        if late.is_empty() {
            return;
        }
        let recorded = Self::vault_mut(st).and_then(|v| {
            v.update_meta(|m| {
                m.deliveries.extend(late.iter().cloned());
                Ok(())
            })
        });
        if let Err(e) = recorded {
            if !matches!(e, Error::Locked) {
                tracing::warn!(error = %e, "keyvault: a delivery was not recorded yet");
            }
            st.unrecorded = late;
        }
    }

    /// Why `shipments` may not leave for `target` any more: the vault was
    /// turned off, or an item was deleted or its policy narrowed since they
    /// were put together.
    fn withdrawn(st: &mut State, shipments: &[Shipment], target: &Target) -> Result<Option<Error>> {
        if Self::settings(st)?.disabled {
            return Ok(Some(Error::Disabled));
        }
        let meta = Self::vault_mut(st)?.meta()?;
        let refused = |i: &String, ok: &dyn Fn(&ItemMeta) -> bool| match meta.items.get(i) {
            Some(it) if ok(it) => None,
            Some(_) => Some(Error::Forbidden(format!(
                "item {i} may not go to {} (its policy)",
                target.name
            ))),
            None => Some(Error::NotFound(format!("item {i}"))),
        };
        Ok(shipments.iter().find_map(|s| {
            let asked = |it: &ItemMeta| it.policy.allows_target(&target.name);
            let again = |it: &ItemMeta| may_return_to(it, target);
            let mut requested = s.requested.iter();
            requested
                .find_map(|i| refused(i, &asked))
                .or_else(|| s.carried.iter().find_map(|i| refused(i, &again)))
        }))
    }

    /// Signs in to a site in a target Space with a saved password. The
    /// Keyvault picks the saved login for the page's exact origin and has
    /// the backend fill and submit the form through the Space's cua-driver;
    /// the password leaves the daemon only sealed to that Space's own key, and
    /// never appears in a result, error or audit entry.
    ///
    /// Authorization is the same as teleport's, with the `login` action:
    /// a third party needs a capability token from an approved request
    /// (one use by default) or a user-authored unattended rule; a first
    /// party confirms with user presence each time.
    pub async fn login(&self, caller: &CallerIdentity, req: LoginRequest) -> Result<LoginOutcome> {
        validate_target(&req.target)?;
        let origin = origin_of(&req.url).ok_or_else(|| {
            Error::Invalid(format!(
                "{:?} is not an http(s) page to sign in on",
                req.url
            ))
        })?;
        let host = origin_host(&origin);
        let fp = caller.fingerprint();
        let now = crate::now_ms();
        let target = self.resolve(&req.target)?;
        let denied = |st: &mut State, detail: String| {
            let mut e = ev("login.denied", caller, "deny");
            e.target = Some(req.target.clone());
            e.detail = detail;
            Self::audit(st, e);
        };
        let ask_first = || {
            Error::Forbidden("request access first (the user approves each sign-in in Cua)".into())
        };
        // Phase 1 (locked): find the item, authorize, pick the login.
        let (authority, item_id, site, login, approved_agent) = {
            let mut st = self.state.lock().await;
            if Self::settings(&st)?.disabled {
                denied(&mut st, format!("origin={origin} kill switch"));
                return Err(Error::Disabled);
            }
            let presence_soft_locked = Self::presence_soft_locked(&st, now)?;
            let v = Self::vault_mut(&mut st)?;
            let meta = v.meta()?.clone();
            let cap = req.token.as_deref().map(Capability::decode).transpose()?;
            // One password per item (keyed by origin + username): the ones
            // saved for exactly this origin, for this user when asked, and
            // allowed in this Space.
            let mut candidates: Vec<&ItemMeta> = meta
                .items
                .values()
                .filter(|i| {
                    i.kind == ItemKind::Password
                        && i.domain
                            .as_deref()
                            .is_some_and(|d| d.eq_ignore_ascii_case(&origin))
                        && i.policy.allows_target(&req.target)
                        && req
                            .username
                            .as_deref()
                            .is_none_or(|u| u.eq_ignore_ascii_case(&i.key))
                })
                .collect();
            candidates.sort_by(|a, b| a.key.cmp(&b.key));
            // Which sites the user has passwords for is not for an app the
            // user never let sign in anywhere: it gets one answer, whether
            // there is a password or not.
            let trusted = caller.first_party
                || meta.grants.iter().any(|g| {
                    g.caller_fp == fp && g.is_live(now) && g.actions.contains(&Action::Login)
                })
                || meta
                    .rules
                    .iter()
                    .any(|r| r.callers.iter().any(|c| c.fp == fp));
            if candidates.is_empty() {
                denied(&mut st, format!("origin={origin} no saved password"));
                if !trusted {
                    return Err(ask_first());
                }
                return Err(Error::NotFound(format!(
                    "no saved password for {host} may be used in {} (import it in Cua first)",
                    req.target
                )));
            }
            // Authorize against the first candidate the caller may use.
            let mut chosen: Option<(Authority, String)> = None;
            let mut last_err: Option<Error> = None;
            for it in &candidates {
                if let Some(cap) = &cap {
                    let grants = meta.grants.clone();
                    let live = move |g: &str| grants.iter().any(|x| x.id == g && x.is_live(now));
                    // Kept once the sign-in may go ahead, so a refused one
                    // does not use up the token.
                    let mut used = BTreeSet::new();
                    let mut consume =
                        |n: &str| !st.nonces.contains_key(n) && used.insert(n.to_string());
                    let mut ctx = VerifyContext {
                        now: now / 1000,
                        caller: &fp,
                        action: Action::Login,
                        item: &it.id,
                        target: Some(&req.target),
                        target_id: Some(&target.id),
                        epoch: meta.epoch,
                        grant_is_live: &live,
                        consume_nonce: &mut consume,
                    };
                    let verified = cap.verify(&self.root, &mut ctx);
                    match verified.and_then(|g| bound_grant(&meta, g, &target)) {
                        Ok(g) => {
                            if presence_soft_locked && meta.granted_unattended(&g) {
                                return Err(Error::Locked);
                            }
                            st.nonces.extend(used.into_iter().map(|n| (n, now)));
                            chosen = Some((Authority::Grant(g), it.id.clone()));
                            break;
                        }
                        Err(e) => last_err = Some(e),
                    }
                } else if let Some(rule) =
                    policy::matching_rule(&meta, &fp, &it.id, &req.target, &target.id, now)
                {
                    if presence_soft_locked {
                        return Err(Error::Locked);
                    }
                    chosen = Some((Authority::Rule(rule.id.clone()), it.id.clone()));
                    break;
                } else if caller.first_party {
                    chosen = Some((Authority::Interactive, it.id.clone()));
                    break;
                } else if meta
                    .rules
                    .iter()
                    .any(|r| r.names(&fp, &it.id, &req.target, now))
                {
                    last_err = Some(Error::Forbidden(REBOUND_RULE.into()));
                }
            }
            let Some((authority, item_id)) = chosen else {
                let err = last_err.unwrap_or_else(ask_first);
                denied(&mut st, format!("origin={origin} {err}"));
                return Err(if trusted { err } else { ask_first() });
            };
            let v = Self::vault_mut(&mut st)?;
            let saved = v.read_payload(&item_id)?.login()?;
            let pick = Some(&saved).filter(|l| {
                l.origin == origin
                    && req
                        .username
                        .as_deref()
                        .is_none_or(|u| u.eq_ignore_ascii_case(&l.username))
            });
            let Some(login) = pick.cloned() else {
                drop(saved);
                denied(
                    &mut st,
                    format!("origin={origin} no saved login for this origin"),
                );
                return Err(Error::NotFound(format!(
                    "no saved login for {origin}{}",
                    req.username
                        .as_deref()
                        .map(|u| format!(" and user {}", crate::model::mask_username(u)))
                        .unwrap_or_default()
                )));
            };
            drop(saved);
            if let Authority::Grant(g) = &authority {
                let v = Self::vault_mut(&mut st)?;
                v.update_meta(|m| {
                    if let Some(gr) = m.grants.iter_mut().find(|x| &x.id == g)
                        && let Some(n) = gr.uses_left.as_mut()
                    {
                        *n = n.saturating_sub(1);
                    }
                    Ok(())
                })?;
            }
            let site = meta.items[&item_id]
                .domain
                .as_deref()
                .map(crate::record::site_of)
                .unwrap_or_default();
            // The agent the user approved (the grant's) names the use; a
            // caller cannot relabel an approved sign-in as another agent's.
            let approved_agent = match &authority {
                Authority::Grant(g) => meta
                    .grants
                    .iter()
                    .find(|x| &x.id == g)
                    .and_then(|x| x.agent.clone()),
                _ => None,
            };
            (authority, item_id, site, login, approved_agent)
        };
        let hint = crate::model::mask_username(&login.username);
        if authority == Authority::Interactive {
            self.confirm(format!(
                "Sign in to {} as {} in {} [{}] ({})",
                display_site(&site),
                prompt_text(&hint),
                req.target,
                short_id(&target.id),
                caller.display()
            ))
            .await?;
            self.still(caller, &target, "login.denied").await?;
        }
        let agent = approved_agent
            .as_deref()
            .or(req.agent.as_deref())
            .map(|a| format!(" agent={a}"))
            .unwrap_or_default();
        {
            let mut st = self.state.lock().await;
            // The kill switch, the lock or the item's policy may have changed
            // while the user was asked.
            let withdrawn = if Self::settings(&st)?.disabled {
                Some(Error::Disabled)
            } else {
                match Self::vault_mut(&mut st)?.meta()?.items.get(&item_id) {
                    Some(it) if it.policy.allows_target(&req.target) => None,
                    Some(_) => Some(Error::Forbidden(format!(
                        "item {item_id} may not go to {} (its policy)",
                        req.target
                    ))),
                    None => Some(Error::NotFound(format!("item {item_id}"))),
                }
            };
            if let Some(err) = withdrawn {
                denied(
                    &mut st,
                    format!("origin={origin} withdrawn before the sign-in: {err}"),
                );
                return Err(err);
            }
            let mut e = ev("login.authorize", caller, "allow");
            e.item = Some(item_id.clone());
            e.target = Some(req.target.clone());
            e.detail = format!(
                "{} origin={origin} user={hint}{agent}",
                authority.describe()
            );
            Self::audit_required(&mut st, e)?;
        }
        let fill = LoginFill {
            url: req.url.clone(),
            origin: origin.clone(),
            username: login.username.clone(),
            password: zeroize::Zeroizing::new(login.password.clone()),
            browser: req.browser.clone(),
        };
        drop(login);
        let res = self.backend.fill_login(&target, &fill).await;
        drop(fill);
        let mut st = self.state.lock().await;
        match res {
            Ok(filled) => {
                let mut e = ev("login.fill", caller, "allow");
                e.item = Some(item_id.clone());
                e.target = Some(req.target.clone());
                e.detail = format!(
                    "{} origin={origin} user={hint} submitted={}{agent}",
                    authority.describe(),
                    filled.submitted
                );
                Self::audit(&mut st, e);
                Ok(LoginOutcome {
                    site,
                    origin,
                    username_hint: hint,
                    item: item_id,
                    authority: authority.describe(),
                    filled,
                })
            }
            Err(err) => {
                let mut e = ev("login.fill", caller, "error");
                e.item = Some(item_id);
                e.target = Some(req.target.clone());
                e.detail = format!("{} origin={origin} {err}{agent}", authority.describe());
                Self::audit(&mut st, e);
                Err(err)
            }
        }
    }

    /// Wipes live deliveries to `target` (all of them for first parties;
    /// only the caller's own for third parties).
    pub async fn release(&self, caller: &CallerIdentity, target: &str) -> Result<Vec<String>> {
        let fp = caller.fingerprint();
        let first = caller.first_party;
        // Also what was delivered to it under an earlier name.
        let id = self.resolve(target).ok().map(|t| t.id);
        self.wipe_where(caller, |d| {
            (d.target == target || id.is_some() && d.target_id == id)
                && (first || d.caller_fp == fp)
        })
        .await
    }

    /// The user removed or deleted a Space: see [`Backend::space_removed`].
    /// Only the daemon calls this.
    pub fn space_removed(&self, space: &str, instance: Option<&str>) {
        self.backend.space_removed(space, instance);
    }

    /// Closes what is bound to a Space that ended: its grants and unattended
    /// rules stop, unlocked items are no longer allowed there, and its
    /// deliveries are closed (after a wipe, when it still answers). Only the
    /// daemon calls this; no caller can. While the vault is locked it waits
    /// for the unlock. Nothing relies on it to keep the next Space of the
    /// same name out: that one has another id.
    pub async fn retire_target(&self, target: Target, end: TargetEnd) {
        let live = {
            let mut st = self.state.lock().await;
            match st.vault.as_ref().map(Vault::is_unlocked) {
                None => return,
                Some(false) => {
                    st.retired.push((target, end));
                    return;
                }
                Some(true) => {}
            }
            match Self::revoke_target(&mut st, &target) {
                Ok(live) => live,
                Err(e) => {
                    tracing::warn!(error = %e, "keyvault: an ended Space's access was not closed");
                    return;
                }
            }
        };
        let mut wiped = BTreeSet::new();
        if end == TargetEnd::Forgotten && !live.is_empty() {
            let wipes = async {
                for d in &live {
                    let r = self
                        .backend
                        .wipe(&d.target, d.target_id.as_deref(), &d.import_id)
                        .await;
                    if matches!(r, Ok(_) | Err(Error::NotFound(_))) {
                        wiped.insert(d.import_id.clone());
                    }
                }
            };
            let _ = tokio::time::timeout(RETIRE_WIPE, wipes).await;
        }
        let mut st = self.state.lock().await;
        Self::close_deliveries(&mut st, &target, end, &wiped);
    }

    /// Revokes everything that lets something into `target`; returns its
    /// live deliveries.
    fn revoke_target(st: &mut State, target: &Target) -> Result<Vec<Delivery>> {
        let id = &target.id;
        let (grants, rules, live) = Self::vault_mut(st)?.update_meta(|m| {
            let (mut grants, mut rules) = (0, 0);
            for g in m.grants.iter_mut().filter(|g| !g.revoked) {
                let pinned = g.target_ids.values().filter(|p| *p == id).count();
                if pinned == 0 {
                    continue;
                }
                grants += 1;
                if pinned == g.target_ids.len() {
                    g.revoked = true;
                } else {
                    let ids = &g.target_ids;
                    g.targets.retain(|t| ids.get(t) != Some(id));
                    g.target_ids.retain(|_, p| p != id);
                }
            }
            for r in &mut m.rules {
                let ids = &r.target_ids;
                if ids.values().any(|p| p == id) {
                    rules += 1;
                    r.targets.retain(|t| ids.get(t) != Some(id));
                    r.target_ids.retain(|_, p| p != id);
                }
            }
            m.rules.retain(|r| !r.targets.is_empty());
            for it in m.items.values_mut() {
                it.target_ids.retain(|_, p| p != id);
            }
            let live: Vec<Delivery> = m
                .deliveries
                .iter()
                .filter(|d| !d.wiped && d.target_id.as_ref() == Some(id))
                .cloned()
                .collect();
            Ok((grants, rules, live))
        })?;
        if grants + rules > 0 {
            let detail = format!("the Space ended: grants={grants} rules={rules}");
            Self::audit(st, own_ev("target.revoke", target, detail));
        }
        Ok(live)
    }

    /// Closes the deliveries of a Space that ended. The audit log says what
    /// became of each copy.
    fn close_deliveries(st: &mut State, target: &Target, end: TargetEnd, wiped: &BTreeSet<String>) {
        let closed = Self::vault_mut(st).and_then(|v| {
            v.update_meta(|m| {
                let mut closed = Vec::new();
                for d in &mut m.deliveries {
                    if !d.wiped && d.target_id.as_ref() == Some(&target.id) {
                        d.wiped = true;
                        closed.push(d.import_id.clone());
                    }
                }
                Ok(closed)
            })
        });
        match closed {
            Ok(closed) => {
                for import in closed {
                    let what = if end == TargetEnd::Deleted {
                        "deleted with the Space"
                    } else if wiped.contains(&import) {
                        "wiped before the Space was forgotten"
                    } else {
                        "closed without a wipe: the Space can't be reached, and the copy may \
                         still be in it"
                    };
                    let detail = format!("import={import} {what}");
                    Self::audit(st, own_ev("target.close", target, detail));
                }
            }
            // Locked again meanwhile: the next unlock closes them.
            Err(Error::Locked) => st.retired.push((target.clone(), end)),
            Err(e) => {
                tracing::warn!(error = %e, "keyvault: an ended Space's deliveries were not closed")
            }
        }
    }

    /// Closes the Spaces that ended while the vault was locked. One that was
    /// only forgotten is out of reach by now, so nothing is wiped.
    fn close_retired(st: &mut State) {
        for (target, end) in std::mem::take(&mut st.retired) {
            if let Err(e) = Self::revoke_target(st, &target) {
                tracing::warn!(error = %e, "keyvault: an ended Space's access was not closed");
                continue;
            }
            Self::close_deliveries(st, &target, end, &BTreeSet::new());
        }
    }

    async fn wipe_where(
        &self,
        caller: &CallerIdentity,
        pred: impl Fn(&Delivery) -> bool,
    ) -> Result<Vec<String>> {
        let live: Vec<Delivery> = {
            let mut st = self.state.lock().await;
            let v = Self::vault_mut(&mut st)?;
            v.meta()?
                .deliveries
                .iter()
                .filter(|d| !d.wiped && pred(d))
                .cloned()
                .collect()
        };
        let mut wiped_ids = Vec::new();
        let mut gone_ids: Vec<String> = Vec::new();
        let mut errors = Vec::new();
        for d in &live {
            let wipe = self
                .backend
                .wipe(&d.target, d.target_id.as_deref(), &d.import_id);
            match wipe.await {
                Ok(_) => wiped_ids.push(d.import_id.clone()),
                // The Space or the import is gone (the user removed the
                // Space, or the target's own expiry already wiped it): the
                // copy no longer exists, so the delivery counts as wiped
                // and must not block deleting the item.
                Err(Error::NotFound(_)) => {
                    gone_ids.push(d.import_id.clone());
                    wiped_ids.push(d.import_id.clone());
                }
                Err(e) => errors.push(format!("{}: {e}", d.target)),
            }
        }
        let mut st = self.state.lock().await;
        let v = Self::vault_mut(&mut st)?;
        v.update_meta(|m| {
            for d in &mut m.deliveries {
                if wiped_ids.contains(&d.import_id) {
                    d.wiped = true;
                }
            }
            Ok(())
        })?;
        for d in live.iter().filter(|d| wiped_ids.contains(&d.import_id)) {
            let mut e = ev("target.wipe", caller, "ok");
            e.target = Some(d.target.clone());
            e.detail = if gone_ids.contains(&d.import_id) {
                format!(
                    "import={} already gone (target or import missing)",
                    d.import_id
                )
            } else {
                format!("import={}", d.import_id)
            };
            Self::audit(&mut st, e);
        }
        if !errors.is_empty() {
            let mut e = ev("target.wipe", caller, "error");
            e.detail = errors.join("; ");
            Self::audit(&mut st, e);
            return Err(Error::Backend(format!(
                "could not wipe every delivery (the target's own expiry still applies): {}",
                errors.join("; ")
            )));
        }
        Ok(wiped_ids)
    }

    /// Live deliveries (first party).
    pub async fn list_deliveries(&self, caller: &CallerIdentity) -> Result<Vec<Delivery>> {
        policy::require_first_party(caller, "listing deliveries")?;
        let mut st = self.state.lock().await;
        Ok(Self::vault_mut(&mut st)?.meta()?.deliveries.clone())
    }

    // ------------------------------------------------------------------
    // Audit
    // ------------------------------------------------------------------

    /// Recent audit entries (first party).
    pub async fn audit_tail(
        &self,
        caller: &CallerIdentity,
        limit: usize,
    ) -> Result<Vec<AuditEntry>> {
        policy::require_first_party(caller, "reading the audit log")?;
        let st = self.state.lock().await;
        st.vault
            .as_ref()
            .ok_or_else(|| Error::NoVault("the Keyvault is not set up".into()))?
            .audit_tail(limit.min(10_000))
    }

    /// Verifies the audit chain (first party).
    pub async fn verify_audit(&self, caller: &CallerIdentity) -> Result<Verification> {
        policy::require_first_party(caller, "verifying the audit log")?;
        let mut st = self.state.lock().await;
        Self::vault_mut(&mut st)?.verify_audit()
    }

    /// Records a refused connection (called by the IPC server).
    pub async fn record_rejected(&self, detail: &str) {
        let mut st = self.state.lock().await;
        let e = AuditEvent {
            kind: "caller.reject".into(),
            actor: String::new(),
            caller_fp: String::new(),
            item: None,
            target: None,
            decision: "deny".into(),
            detail: detail.chars().take(200).collect(),
        };
        Self::audit(&mut st, e);
    }

    /// Remembers a verified caller (so rules can name it later).
    pub async fn remember_caller(&self, caller: &CallerIdentity) {
        let mut st = self.state.lock().await;
        st.remember(caller);
    }
}

impl State {
    /// Keeps the answer to `request_id` for `owner`, and forgets the ones
    /// nobody collected in time: a token once its grant is over, a refusal
    /// after as long as a request may wait.
    fn decide(&mut self, request_id: &str, owner: &str, decision: Decision) {
        let now = crate::now_ms();
        self.decided.retain(|_, d| now < d.until_ms);
        let until_ms = match &decision {
            Decision::Granted { not_after_ms, .. } => *not_after_ms,
            Decision::Pending | Decision::Denied { .. } => now + PENDING_TTL_MS,
        };
        self.decided.insert(
            request_id.into(),
            Decided {
                owner: owner.into(),
                decision,
                until_ms,
            },
        );
    }

    /// Has each teleport on its way take its copies back when `why` gives a
    /// reason to.
    fn withdraw_in_flight(&self, why: impl Fn(&InFlight) -> Option<Withdrawal>) {
        for flight in self.in_flight.iter().filter_map(std::sync::Weak::upgrade) {
            if let Some(why) = why(&flight) {
                // The first reason stands.
                let _ = flight.withdrawn.set(why);
            }
        }
    }

    fn remember(&mut self, caller: &CallerIdentity) {
        if self.seen.len() > 256 {
            self.seen.clear();
        }
        self.seen.insert(caller.fingerprint(), caller.clone());
    }

    fn seen_callers(&self) -> Vec<(String, CallerIdentity)> {
        self.seen
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect()
    }
}

/// Space names: 1 to 128 characters of `[A-Za-z0-9._:@-]`.
pub fn validate_target(t: &str) -> Result<()> {
    let ok = !t.is_empty()
        && t.len() <= 128
        && t.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b':' | b'@'));
    if ok {
        Ok(())
    } else {
        Err(Error::Invalid(format!("bad target name {t:?}")))
    }
}

/// A short, human-comparable form of an immutable target id for prompts.
fn short_id(id: &str) -> String {
    if id.len() <= 12 {
        id.to_string()
    } else {
        format!("{}…", &id[..12])
    }
}

/// Names with their pinned ids, for the consent prompt (red-team F1: the human
/// sees the immutable identity, not only the mutable name).
fn describe_targets(names: &[String], ids: &BTreeMap<String, String>) -> String {
    names
        .iter()
        .map(|n| match ids.get(n) {
            Some(id) => format!("{n} [{}]", short_id(id)),
            None => n.clone(),
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn human_secs(secs: u64) -> String {
    match secs {
        s if s < 120 => format!("{s} seconds"),
        s if s < 7200 => format!("{} minutes", s / 60),
        s if s < 172_800 => format!("{} hours", s / 3600),
        s => format!("{} days", s / 86_400),
    }
}

/// What a request selects, for the system prompt. Whatever the requester
/// wrote is escaped, so it cannot add lines to the prompt or reorder it.
/// `paths` is what a whole-app import captures: the approver's own choice,
/// else the request's.
fn describe_selection(view: &PendingView, paths: Option<&[String]>) -> String {
    let mut parts: Vec<String> = view.items.iter().map(prompt_label).collect();
    for s in &view.needs_import {
        match s {
            Selector::Site { app, site } => parts.push(format!(
                "{} ({}, import)",
                display_site(site),
                display_safe(app)
            )),
            // A path selection says which parts (the prompt is the only
            // place some platforms can show them).
            Selector::App { app } if paths.is_some() => {
                let paths = paths.unwrap_or_default();
                let shown: Vec<String> = paths.iter().take(3).map(|p| prompt_text(p)).collect();
                let more = paths.len().saturating_sub(shown.len());
                parts.push(format!(
                    "only {}: {}{} (import)",
                    display_safe(app),
                    shown.join(", "),
                    if more > 0 {
                        format!(" and {more} more")
                    } else {
                        String::new()
                    }
                ));
            }
            Selector::App { app } => {
                parts.push(format!("the whole {} session (import)", display_safe(app)))
            }
            Selector::Item { id } => parts.push(display_safe(id)),
            Selector::Login { site } => {
                parts.push(format!("the saved password for {}", display_site(site)))
            }
        }
    }
    if parts.len() > 4 {
        let n = parts.len() - 3;
        parts.truncate(3);
        parts.push(format!("{n} more"));
    }
    parts.join(", ")
}

/// What `spec` selects, for a confirmation prompt (`"the whole chrome
/// session"`, `"github.com, example.com from chrome INCLUDING SAVED
/// PASSWORDS"`). Shared by [`import_reason`] and
/// [`Broker::import_and_teleport`]'s reason so the two prompts describe a
/// spec identically.
fn describe_spec(spec: &ImportSpec) -> String {
    let what = if spec.whole_app {
        format!("the whole {} session", display_safe(&spec.app))
    } else {
        let sites: Vec<String> = spec.sites.iter().map(|s| display_site(&s.site)).collect();
        format!("{} from {}", sites.join(", "), display_safe(&spec.app))
    };
    let pw = if spec.passwords || spec.sites.iter().any(|s| s.include_passwords) {
        " INCLUDING SAVED PASSWORDS"
    } else {
        ""
    };
    format!("{what}{pw}")
}

/// Checks what `spec` selects before the user is asked about it, so the
/// prompt never names something the capture then reads differently.
fn checked_selection(mut spec: ImportSpec) -> Result<ImportSpec> {
    if (spec.passwords || spec.sites.iter().any(|s| s.include_passwords)) && !spec.confirm_passwords
    {
        return Err(Error::Invalid(
            "saved passwords need the explicit second confirmation (confirm_passwords)".into(),
        ));
    }
    if spec.sites.is_empty() && !spec.whole_app {
        return Err(Error::Invalid(
            "nothing selected: choose sites, or the whole app session".into(),
        ));
    }
    if spec.whole_app && spec.paths.as_ref().is_some_and(Vec::is_empty) {
        return Err(Error::Invalid(
            "an empty path selection is ambiguous: name the parts to send".into(),
        ));
    }
    // No site chosen for passwords is no password. A password reader takes
    // an empty list as every site.
    let chosen = spec.password_domains.as_ref().or(spec.domains.as_ref());
    if chosen.is_some_and(Vec::is_empty) {
        spec.passwords = false;
    }
    Ok(spec)
}

fn import_reason(spec: &ImportSpec, caller: &CallerIdentity) -> String {
    format!(
        "Import {} into the Cua Keyvault ({})",
        describe_spec(spec),
        caller.display()
    )
}

/// The imports approval runs for `needs`. A whole-app import captures the
/// approver's own `paths` when they set them, else exactly the `requested`
/// ones, else the provider's login-only default.
fn imports_for(
    needs: &[Selector],
    opts: &ApproveOptions,
    requested: Option<&[String]>,
) -> Vec<ImportSpec> {
    let mut by_app: BTreeMap<String, ImportSpec> = BTreeMap::new();
    for s in needs {
        match s {
            Selector::Site { app, site } => {
                let spec = by_app.entry(app.clone()).or_insert_with(|| ImportSpec {
                    app: app.clone(),
                    cookies: opts.cookies,
                    ..Default::default()
                });
                spec.sites.push(SiteChoice {
                    site: site.clone(),
                    include_storage: opts.include_storage,
                    include_passwords: false,
                });
            }
            Selector::App { app } => {
                by_app
                    .entry(format!("{app}#app"))
                    .or_insert_with(|| ImportSpec {
                        app: app.clone(),
                        whole_app: true,
                        paths: opts
                            .paths
                            .clone()
                            .or_else(|| requested.map(<[String]>::to_vec)),
                        ..Default::default()
                    });
            }
            Selector::Item { .. } | Selector::Login { .. } => {}
        }
    }
    by_app.into_values().collect()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// One cookie to import, and Spaces that take whatever is sent.
    struct OneCookie;

    #[async_trait::async_trait]
    impl Backend for OneCookie {
        fn resolve_target(&self, name: &str) -> Result<String> {
            Ok(format!("instance-of-{name}"))
        }
        fn inventory(&self, _app: &str, _profile: Option<&str>) -> Result<Inventory> {
            Ok(Inventory::default())
        }
        fn capture(&self, _spec: &ImportSpec) -> Result<Vec<Captured>> {
            let row = crate::record::cookie_record(&crate::record::CookieRecord {
                creation_utc: None,
                expires_utc: 0,
                host_key: ".example.com".into(),
                http_only: true,
                last_update_utc: None,
                name: "session".into(),
                partition_key: None,
                last_access_utc: None,
                source_type: None,
                has_cross_site_ancestor: None,
                path: "/".into(),
                priority: None,
                same_site: -1,
                secure: true,
                source_port: None,
                source_scheme: None,
                value: b"v".to_vec(),
            })?;
            let (meta, payload) = row.into_item("chrome", "Chrome", "Default", "full");
            Ok(vec![Captured { meta, payload }])
        }
        async fn deliver(
            &self,
            _target: &Target,
            _provider_id: &str,
            _scope: &str,
            _entries: Vec<PayloadEntry>,
            _expires_ms: u64,
        ) -> Result<DeliveryOutcome> {
            Ok(DeliveryOutcome::default())
        }
        async fn wipe(
            &self,
            _target: &str,
            _target_id: Option<&str>,
            _import_id: &str,
        ) -> Result<Vec<String>> {
            Ok(Vec::new())
        }
    }

    /// A broker with no vault yet, in `dir`.
    pub(crate) fn broker(dir: &std::path::Path) -> Broker {
        Broker::new(
            BrokerConfig {
                dir: dir.join("keyvault"),
                keychain_path: None,
                os_protector: false,
            },
            Arc::new(OneCookie),
            Arc::new(FakePresence::new(true)),
        )
        .unwrap()
    }

    #[tokio::test]
    async fn a_new_grant_drops_the_long_expired_ones() {
        let d = tempfile::tempdir().unwrap();
        let b = broker(d.path());
        let cua = CallerIdentity::for_tests("com.trycua.cua", true);
        let agent = CallerIdentity::for_tests("com.example.agent", false);
        b.init(
            &cua,
            InitRequest {
                passphrase: Some("correct horse battery".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let whole = ImportSpec {
            app: "chrome".into(),
            whole_app: true,
            ..Default::default()
        };
        b.import(&cua, whole).await.unwrap();
        let id = b.list_items(&cua, 0, 1).await.unwrap().items[0].id.clone();
        let ask = || AccessRequest {
            selectors: vec![Selector::Item { id: id.clone() }],
            targets: vec!["dev-1".into()],
            ..Default::default()
        };
        // Every grant so far ended two days ago; the vault stays unlocked.
        let expire = async || {
            let mut st = b.state.lock().await;
            Broker::vault_mut(&mut st)
                .unwrap()
                .update_meta(|m| {
                    for g in &mut m.grants {
                        g.not_after_ms = crate::now_ms() - 2 * 24 * 3600 * 1000;
                    }
                    Ok(())
                })
                .unwrap();
        };

        // The user approves.
        for _ in 0..2 {
            expire().await;
            let asked = b.request_access(&agent, ask()).await.unwrap();
            b.approve(&cua, &asked.id, ApproveOptions::default())
                .await
                .unwrap();
        }
        assert_eq!(b.list_grants(&cua).await.unwrap().len(), 1);

        // The item is unlocked, so nobody is asked.
        b.set_locked(&cua, vec![id.clone()], false).await.unwrap();
        for _ in 0..2 {
            expire().await;
            b.request_access(&agent, ask()).await.unwrap();
        }
        let grants = b.list_grants(&cua).await.unwrap();
        assert_eq!(grants.len(), 1);
        assert!(grants[0].unattended);
    }
}
