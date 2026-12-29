// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The Cua Keyvault, hosted in the daemon's own hardened process.
//!
//! The daemon is the one owner of teleport (design.md section 0). This module
//! wires the merged [`cua_keyvault`] broker into the running daemon:
//!
//! - [`DaemonBackend`] is the broker's capture and delivery [`Backend`]. It
//!   reads host apps through the `cua-teleport` providers and delivers over
//!   the daemon's already authenticated spacesd channel
//!   (`TeleportService.ImportSession` with a TTL, and `WipeImport` on
//!   release). It resolves a target Space name to its instance id
//!   ([`cua_spaces::instance`]) so a grant binds to that one Space, not to
//!   its name or address (red-team F1).
//! - [`KeyvaultRetirement`] closes what is bound to a Space that ends.
//! - [`Keyvault`] holds the [`Broker`] and serves `$CUA_HOME/keyvault.sock`
//!   for external first-party clients (the SDK and the CLI).
//! - [`McpSessionBroker`] adapts the in-process broker to the
//!   [`cua_spaces::teleport_broker::SessionBroker`] seam the daemon-hosted
//!   `teleport_app` MCP tool calls. The MCP caller is an unverified third
//!   party: it always needs a live consent (Touch ID) or a matching
//!   unattended rule, and the broker (never the tool) performs the delivery.
//!
//! Nothing here mints its own approval or ever returns raw secret values.

use std::io::Cursor;
use std::sync::{Arc, Mutex};

use crate::daemon::site_login::{SpaceDriver, fill_with_driver};
use crate::teleport::{AppSessions, TeleportScope};
use base64::Engine as _;
use cua_keyvault::broker::{
    AccessRequest, Backend, Broker, BrokerConfig, Captured, CookieFilter, DeliveryOptions,
    DeliveryOutcome, DomainInventory, ImportSpec, Inventory, LoginFill, LoginFilled,
    PasswordImportSpec, Readiness, Selector, Target, TargetEnd, TeleportRequest, TeleportStage,
    UserPresence,
};
use cua_keyvault::caller::{CallerIdentity, Signing};
use cua_keyvault::model::{ItemKind, LoginRecord, PayloadEntry};
use cua_keyvault::record::{self, CookieRecord, ExportOptions};
use cua_keyvault::{Error as KvError, Result as KvResult};
use cua_machine_seal::PinStore;
use cua_spaces::instance::{SpaceEnd, SpaceRetirement};
use cua_spaces::{SpaceId, Spaces};
use cua_spacesd_client::pb;
use cua_teleport::bundle::{BundleReader, BundleWriter};
use cua_teleport::{BundleSource, SendOptions, TransferScope};
use cua_teleport_bundle::cookies::CookieItem;
use sha2::{Digest, Sha256};

/// Base64 for [`PayloadEntry`] bytes (values stay sealed in the vault; only
/// their base64 form crosses the in-process Backend boundary).
const B64: base64::engine::general_purpose::GeneralPurpose =
    base64::engine::general_purpose::STANDARD;

fn backend_err(context: &str, e: impl std::fmt::Display) -> KvError {
    let m = e.to_string();
    // A macOS privacy refusal is said in plain words (what to turn on), not
    // as "export session: Operation not permitted (os error 1)".
    if let Some(say) = cua_teleport::privacy::plain_words(&m) {
        return KvError::Backend(say);
    }
    KvError::Backend(format!("{context}: {m}"))
}

fn scope_str(scope: TransferScope) -> &'static str {
    match scope {
        TransferScope::TabsOnly => "tabs",
        TransferScope::FullProfile => "full",
    }
}

fn scope_of(s: &str) -> TransferScope {
    match s {
        "tabs" => TransferScope::TabsOnly,
        _ => TransferScope::FullProfile,
    }
}

/// The broker's capture and delivery backend, backed by the daemon's Spaces
/// registry and teleport providers.
pub struct DaemonBackend {
    spaces: Spaces,
    sessions: Arc<AppSessions>,
    /// The host the saved-password reader acts on (the Keychain or
    /// libsecret read, the home directory): the real host in production, a
    /// `FakeHost` in tests.
    host: Arc<dyn cua_teleport::HostEffects>,
    /// Decrypt saved passwords with this platform's scheme (default: this
    /// machine's).
    platform: cua_teleport::Platform,
    /// Builds the providers for a capture of a named browser profile
    /// (`--profile "Profile 1"`); tests swap in hermetic ones.
    profiled: ProfiledSessions,
    /// The sealed-delivery key of each Space a sign-in went to, by
    /// [`pin_name`]. Opened on first use and kept, so two sign-ins never
    /// overwrite each other's pin.
    seal_pins: Mutex<Option<Arc<PinStore>>>,
}

/// What a Space's sealing key is pinned under. A Space in this computer's own
/// records goes by its instance id: its name is free again once it is deleted,
/// whichever program does that. Any other goes by its id, never by its
/// instance id: that one ends when the relay stops listing the Space, so a
/// relay could list it again with a key of its own and have that trusted.
fn pin_name(space: &SpaceId, instance: Option<&str>) -> Option<String> {
    match space {
        SpaceId::Local { .. } => instance.map(|i| format!("local-instance:{i}")),
        _ => Some(space.to_string()),
    }
}

/// Providers acting on a host with one browser profile selected.
pub type ProfiledSessions =
    Arc<dyn Fn(Arc<dyn cua_teleport::HostEffects>, &str) -> AppSessions + Send + Sync>;

impl DaemonBackend {
    /// A backend over the daemon's Spaces registry and teleport providers.
    pub fn new(spaces: Spaces, sessions: Arc<AppSessions>) -> Self {
        Self {
            spaces,
            sessions,
            host: cua_teleport::default_host(),
            platform: cua_teleport::Platform::current(),
            profiled: Arc::new(|host, profile| {
                AppSessions::from_registry(
                    cua_teleport::ExportRegistry::with_builtin_host_and_chrome_profile(
                        host,
                        Some(profile.to_string()),
                    ),
                )
            }),
            seal_pins: Mutex::new(None),
        }
    }

    /// The pinned keys. Without them a changed key would go unnoticed, so a
    /// store that cannot be read refuses the sign-in.
    fn seal_pins(&self) -> KvResult<Arc<PinStore>> {
        let mut slot = self.seal_pins.lock().expect("seal pins");
        if let Some(pins) = slot.as_ref() {
            return Ok(pins.clone());
        }
        let path = self.spaces.home_dir().join("site-login-seal-pins");
        let pins =
            PinStore::open(path).map_err(|e| backend_err("read the pinned Space keys", e))?;
        Ok(slot.insert(Arc::new(pins)).clone())
    }

    /// Uses `build` for the providers of a named browser profile instead of
    /// the built-in ones.
    pub fn with_profiled_sessions(mut self, build: ProfiledSessions) -> Self {
        self.profiled = build;
        self
    }

    /// Reads saved passwords through `host` instead of the real machine.
    pub fn with_host(mut self, host: Arc<dyn cua_teleport::HostEffects>) -> Self {
        self.host = host;
        self
    }

    /// Decrypts saved passwords with `platform`'s scheme.
    pub fn with_platform(mut self, platform: cua_teleport::Platform) -> Self {
        self.platform = platform;
        self
    }

    /// The name a provider shows (`Google Chrome`), falling back to its id.
    fn app_display(&self, app: &str) -> String {
        self.sessions
            .catalog()
            .into_iter()
            .find(|p| p.id == app)
            .map(|p| p.display_name)
            .unwrap_or_else(|| app.to_string())
    }

    fn password_reader(&self, profile: Option<String>) -> cua_teleport::passwords::ChromePasswords {
        cua_teleport::passwords::ChromePasswords::new(self.host.clone())
            .with_platform(self.platform)
            .with_profile(profile)
    }

    fn cookie_reader(
        &self,
        profile: Option<String>,
    ) -> cua_teleport::browser_cookies::ChromeCookies {
        cua_teleport::browser_cookies::ChromeCookies::new(self.host.clone())
            .with_platform(self.platform)
            .with_profile(profile)
    }

    /// The Space a target name is right now (sync: the registry read needs
    /// no network). Its id is still only a name or an address: what a grant
    /// is bound to is [`Self::instance_id`].
    fn space_id(&self, name: &str) -> KvResult<SpaceId> {
        let parse = |id: &str| SpaceId::parse(id).map_err(|e| backend_err("read Space id", e));
        let list = self
            .spaces
            .list()
            .map_err(|e| backend_err("list Spaces", e))?;
        // An exact canonical-id match wins.
        if let Some(s) = list.iter().find(|s| s.id == name) {
            return parse(&s.id);
        }
        let mut by_name = list.iter().filter(|s| s.name == name);
        match (by_name.next(), by_name.next()) {
            (Some(one), None) => parse(&one.id),
            (None, _) => Err(KvError::NotFound(format!("Space {name:?}"))),
            (Some(_), Some(_)) => Err(KvError::Invalid(format!(
                "the Space name {name:?} is ambiguous; use its id"
            ))),
        }
    }

    /// The Space's instance id: random, and never another Space's. There is
    /// no fallback to its name or address.
    fn instance_id(&self, id: &SpaceId) -> KvResult<String> {
        self.spaces.instance_id(id).map_err(|e| match e {
            cua_spaces::Error::NotFound(s) => KvError::NotFound(format!("Space {s:?}")),
            e => backend_err("identify the Space", e),
        })
    }

    /// Connects to the Space `target` was authorized for. Its name is
    /// resolved again, before and after connecting: a Space deleted and made
    /// again (or added again at its address) meanwhile is refused.
    async fn open_target(&self, target: &Target) -> KvResult<cua_spaces::Space> {
        let id = self.space_id(&target.name)?;
        self.expect_instance(&id, target)?;
        let space = self.connect(&id).await?;
        self.expect_instance(&id, target)?;
        Ok(space)
    }

    fn expect_instance(&self, id: &SpaceId, target: &Target) -> KvResult<()> {
        if self.instance_id(id)? == target.id {
            return Ok(());
        }
        Err(KvError::Forbidden(format!(
            "target {:?} now is a different Space; refusing (rebinding)",
            target.name
        )))
    }

    async fn connect(&self, id: &SpaceId) -> KvResult<cua_spaces::Space> {
        self.spaces
            .space(&id.to_string())
            .await
            .map_err(|e| backend_err("open Space", e))
    }

    /// Exports `app`'s selection into vault payload entries: `override_paths`
    /// exactly (any provider, e.g. a direct teleport's own consent-screen
    /// selection routed through [`Backend::capture`] via
    /// [`cua_keyvault::broker::ImportSpec::paths`]) when given (an empty one
    /// exports nothing), else the login-only default. An app that marks
    /// nothing as its default is refused: what it offers beyond that is the
    /// user's to pick, item by item. The provider filters at the source;
    /// values never leave sealed form.
    fn export_entries(
        &self,
        app: &str,
        profile: Option<&str>,
        override_paths: Option<&[String]>,
    ) -> KvResult<(String, String, Vec<PayloadEntry>)> {
        // An explicit browser profile (`--profile "Profile 1"`) is read by a
        // provider set up for it; without one, the daemon's own providers.
        let named;
        let sessions: &AppSessions = match profile.map(str::trim).filter(|p| !p.is_empty()) {
            Some(p) => {
                named = (self.profiled)(self.host.clone(), p);
                &named
            }
            None => &self.sessions,
        };
        let manifest = sessions
            .manifest(app, TeleportScope::Full)
            .map_err(|e| backend_err("read manifest", e))?;
        let paths: Vec<String> = match override_paths {
            Some([]) => {
                let scope = scope_str(TransferScope::FullProfile).to_string();
                return Ok((scope, manifest.display_name, vec![]));
            }
            Some(p) => p.to_vec(),
            // The smallest teleport that still leaves an in-Space agent signed
            // in; never the whole profile by default (design 5.7).
            None => manifest
                .login_only_selection()
                .into_iter()
                .map(|i| i.relative_path)
                .collect(),
        };
        if paths.is_empty() {
            return Err(KvError::Invalid(format!(
                "{} marks nothing to import by default; pick the items to import",
                manifest.display_name
            )));
        }
        let approval = manifest
            .approving("vault-import", &paths, true)
            .map_err(|e| backend_err("mint approval", e))?;
        let mut buf: Vec<u8> = Vec::new();
        sessions
            .export(&approval, &mut buf)
            .map_err(|e| backend_err("export session", e))?;
        let reader =
            BundleReader::open(Cursor::new(buf)).map_err(|e| backend_err("open bundle", e))?;
        let scope = scope_str(reader.header().scope).to_string();
        let display = manifest.display_name.clone();
        let entries = reader
            .read_all()
            .map_err(|e| backend_err("read bundle", e))?
            .into_iter()
            .map(|e| PayloadEntry {
                rel_path: e.rel_path,
                mode: e.mode,
                data: B64.encode(&e.bytes),
            })
            .collect();
        Ok((scope, display, entries))
    }
}

/// The inventory row of `site`, created on first use.
fn site_entry(
    domains: &mut std::collections::BTreeMap<String, DomainInventory>,
    site: String,
) -> &mut DomainInventory {
    domains
        .entry(site.clone())
        .or_insert_with(|| DomainInventory {
            domain: site.clone(),
            identity_provider: cua_keyvault::model::is_identity_provider(&site),
            ..Default::default()
        })
}

impl DaemonBackend {
    /// Firefox's sites with counts from its plaintext stores: cookies by host,
    /// localStorage by origin, saved logins by hostname. Nothing is decrypted.
    fn firefox_inventory(
        &self,
        domains: &mut std::collections::BTreeMap<String, DomainInventory>,
        notes: &mut Vec<String>,
    ) {
        use cua_teleport::firefox_store as ff;
        let Some(home) = self.host.home_dir() else {
            return;
        };
        let root = ff::app_data_dir(&home, self.platform);
        let Some(profile) = ff::default_profile(&root) else {
            notes.push("no Firefox profile was found".into());
            return;
        };
        match ff::read_cookies(&profile.dir) {
            Ok(cookies) => {
                for c in cookies {
                    let d = site_entry(domains, record::site_of(&c.host_key));
                    d.cookies += 1;
                    if c.expires_utc == 0 {
                        d.session_cookies += 1;
                    }
                    d.signin |= record::looks_like_signin(&c.name);
                }
            }
            Err(e) => notes.push(format!("Firefox cookies were not listed: {e}")),
        }
        match ff::read_local_storage(&profile.dir) {
            Ok(items) => {
                for i in items {
                    site_entry(domains, record::site_of(&i.origin)).local_storage += 1;
                }
            }
            Err(e) => notes.push(format!("Firefox localStorage was not listed: {e}")),
        }
        for host in ff::login_hosts(&profile.dir) {
            site_entry(domains, record::site_of(&host)).passwords += 1;
        }
    }

    /// The decrypted saved logins of `sites` (every site when empty).
    fn site_logins_for(
        &self,
        app: &str,
        profile: Option<String>,
        sites: &[String],
    ) -> KvResult<Vec<LoginRecord>> {
        if app != "chrome" {
            return Err(KvError::Unsupported(format!(
                "saved passwords from {app} are not read yet"
            )));
        }
        Ok(self
            .password_reader(profile)
            .read(sites)
            .map_err(|e| backend_err("read saved passwords", e))?
            .into_iter()
            .map(|l| LoginRecord {
                origin: l.origin.clone(),
                username: l.username.clone(),
                password: l.password.to_string(),
            })
            .collect())
    }

    /// The decrypted saved logins of one site.
    fn site_logins(
        &self,
        app: &str,
        profile: Option<String>,
        site: &str,
    ) -> KvResult<Vec<LoginRecord>> {
        if app != "chrome" {
            return Err(KvError::Unsupported(format!(
                "saved passwords from {app} are not read yet"
            )));
        }
        Ok(self
            .password_reader(profile)
            .read(&[site.to_string()])
            .map_err(|e| backend_err("read saved passwords", e))?
            .into_iter()
            .map(|l| LoginRecord {
                origin: l.origin.clone(),
                username: l.username.clone(),
                password: l.password.to_string(),
            })
            .collect())
    }

    /// The decrypted cookies of one site, minimized per `filter`. `None`
    /// (never an empty `Ok(vec![])` for a read that simply found nothing to
    /// keep) only when the app's cookies are not readable yet.
    fn site_cookies(
        &self,
        app: &str,
        profile: Option<String>,
        site: &str,
        filter: &CookieFilter,
    ) -> KvResult<Vec<CookieItem>> {
        if app != "chrome" {
            return Err(KvError::Unsupported(format!(
                "cookies from {app} are not read yet"
            )));
        }
        let cookies = self
            .cookie_reader(profile)
            .read(&[site.to_string()])
            .map_err(|e| backend_err("read cookies", e))?;
        // 30 days, in Chrome's own `*_utc` unit (microseconds since
        // 1601-01-01 UTC): the same "long-lived" cutoff a browser's own
        // "clear cookies older than" setting uses.
        const THIRTY_DAYS_CHROME_MICROS: i64 = 30 * 24 * 60 * 60 * 1_000_000;
        let now = chrome_epoch_now_micros();
        Ok(cookies
            .into_iter()
            .filter(|c| {
                let is_session = c.expires_utc == 0;
                if filter.session_only && !is_session {
                    return false;
                }
                if filter.drop_long_lived
                    && !is_session
                    && c.expires_utc > now + THIRTY_DAYS_CHROME_MICROS
                {
                    return false;
                }
                true
            })
            .map(cua_teleport::browser_cookies::DecryptedCookie::into_item)
            .collect())
    }
}

/// Microseconds since the Windows/Chrome epoch (1601-01-01 UTC) for the
/// current time, the unit every Chrome `*_utc` cookie column uses.
fn chrome_epoch_now_micros() -> i64 {
    const UNIX_TO_CHROME_EPOCH_MICROS: i64 = 11_644_473_600_000_000;
    let unix_micros = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_micros() as i64)
        .unwrap_or(0);
    unix_micros + UNIX_TO_CHROME_EPOCH_MICROS
}

/// Whether a cookie survives the capture's minimization.
fn keep_cookie(c: &CookieRecord, filter: &CookieFilter) -> bool {
    // 30 days, in Chrome's own `*_utc` unit (microseconds since
    // 1601-01-01 UTC): the same "long-lived" cutoff a browser's own "clear
    // cookies older than" setting uses.
    const THIRTY_DAYS_CHROME_MICROS: i64 = 30 * 24 * 60 * 60 * 1_000_000;
    let is_session = c.expires_utc == 0;
    if filter.session_only && !is_session {
        return false;
    }
    if filter.drop_long_lived
        && !is_session
        && c.expires_utc > chrome_epoch_now_micros() + THIRTY_DAYS_CHROME_MICROS
    {
        return false;
    }
    true
}

/// A cookie row the reader decrypted, as the vault's `cookie@1` record.
fn cookie_record_of(c: &CookieItem) -> CookieRecord {
    CookieRecord {
        creation_utc: c.extra.creation_utc,
        expires_utc: c.expires_utc,
        has_cross_site_ancestor: c.extra.has_cross_site_ancestor,
        host_key: c.host_key.clone(),
        http_only: c.is_httponly,
        last_access_utc: c.extra.last_access_utc,
        last_update_utc: c.extra.last_update_utc,
        name: c.name.clone(),
        partition_key: c.extra.partition_key.clone().filter(|k| !k.is_empty()),
        path: c.path.clone(),
        priority: c.extra.priority,
        same_site: c.samesite,
        secure: c.is_secure,
        source_port: c.extra.source_port,
        source_scheme: c.extra.source_scheme,
        source_type: c.extra.source_type,
        value: c.value.clone(),
    }
}

/// Whether a record's domain belongs to one of the chosen sites.
fn in_sites(domain: &str, sites: &[String]) -> bool {
    let site = record::site_of(domain);
    sites.iter().any(|s| record::site_of(s) == site)
}

#[async_trait::async_trait]
impl Backend for DaemonBackend {
    fn resolve_target(&self, name: &str) -> KvResult<String> {
        self.instance_id(&self.space_id(name)?)
    }

    fn provider_id(&self, app: &str) -> String {
        self.sessions
            .provider_id(app)
            .unwrap_or_else(|| app.to_string())
    }

    fn favicons(
        &self,
        app: &str,
        profile: Option<&str>,
        sites: &[String],
    ) -> KvResult<Vec<(String, Vec<u8>)>> {
        if app != "chrome" {
            return Ok(Vec::new());
        }
        let dir = self
            .cookie_reader(profile.map(str::to_string))
            .profile_dir()
            .map_err(|e| backend_err("find the browser profile", e))?;
        let db = cua_teleport::favicons::favicons_db(&dir);
        Ok(cua_teleport::favicons::read_favicons(&db, sites)
            .map_err(|e| backend_err("read favicons", e))?
            .into_iter()
            .map(|f| (f.site, f.png))
            .collect())
    }

    fn inventory(&self, app: &str, profile: Option<&str>) -> KvResult<Inventory> {
        let manifest = self
            .sessions
            .manifest(app, TeleportScope::Full)
            .map_err(|e| backend_err("read manifest", e))?;
        // A browser's domains with counts, from the plaintext columns of its
        // cookie store: nothing is decrypted, so no Keychain prompt.
        let mut domains: std::collections::BTreeMap<String, DomainInventory> = Default::default();
        let mut notes = manifest.notes.clone();
        if app == "chrome" {
            match self.cookie_reader(profile.map(str::to_string)).host_rows() {
                Ok(rows) => {
                    for r in rows {
                        let site = record::site_of(&r.host_key);
                        let d = domains
                            .entry(site.clone())
                            .or_insert_with(|| DomainInventory {
                                domain: site.clone(),
                                identity_provider: cua_keyvault::model::is_identity_provider(&site),
                                ..Default::default()
                            });
                        if r.app_bound {
                            d.unavailable += 1;
                            d.unavailable_reason =
                                cua_teleport::browser_cookies::APP_BOUND_REASON.into();
                            continue;
                        }
                        d.cookies += 1;
                        if r.expires_utc == 0 {
                            d.session_cookies += 1;
                        }
                        d.signin |= record::looks_like_signin(&r.name);
                    }
                }
                Err(e) => notes.push(format!("cookies were not listed: {e}")),
            }
            // Saved passwords per site, counted from the plaintext columns
            // (nothing is decrypted); app-bound ones are listed as unreadable.
            match self
                .password_reader(profile.map(str::to_string))
                .count_by_site()
            {
                Ok(counts) => {
                    for (site, (ok, bound)) in counts {
                        let d = domains
                            .entry(site.clone())
                            .or_insert_with(|| DomainInventory {
                                domain: site.clone(),
                                identity_provider: cua_keyvault::model::is_identity_provider(&site),
                                ..Default::default()
                            });
                        d.passwords += ok;
                        if bound > 0 {
                            d.unavailable += bound;
                            d.unavailable_reason =
                                cua_teleport::browser_cookies::APP_BOUND_REASON.into();
                        }
                    }
                }
                Err(e) => notes.push(format!("saved passwords were not listed: {e}")),
            }
            // localStorage values per site, counted from a private copy of the
            // browser's store (no value is decoded).
            let reader = self.cookie_reader(profile.map(str::to_string));
            if let Ok(dir) = reader.profile_dir() {
                match cua_chromium_storage::count_by_origin(&cua_chromium_storage::store_dir(&dir))
                {
                    Ok(counts) => {
                        for (origin, n) in counts {
                            let site = record::site_of(&origin);
                            if site.is_empty() {
                                continue;
                            }
                            let d =
                                domains
                                    .entry(site.clone())
                                    .or_insert_with(|| DomainInventory {
                                        domain: site.clone(),
                                        identity_provider:
                                            cua_keyvault::model::is_identity_provider(&site),
                                        ..Default::default()
                                    });
                            d.local_storage += n;
                        }
                    }
                    Err(e) => notes.push(format!("localStorage was not listed: {e}")),
                }
            }
        }
        if app == "firefox" {
            self.firefox_inventory(&mut domains, &mut notes);
        }
        Ok(Inventory {
            provider_id: manifest.app.clone(),
            app_display: manifest.display_name.clone(),
            profile: profile.map(str::to_string),
            domains: domains.into_values().collect(),
            notes,
        })
    }

    fn readiness(&self, app: &str, profile: Option<&str>) -> KvResult<Readiness> {
        use cua_keyvault::broker::{Access, BrowserProfile, ReadinessCheck};
        use cua_teleport::privacy as px;
        let mut out = Readiness {
            provider_id: self
                .sessions
                .provider_id(app)
                .unwrap_or_else(|| app.to_string()),
            app_display: self.app_display(app),
            profile: profile.map(str::to_string),
            ..Default::default()
        };
        // Only a Chromium-family browser has profiles and a cookie store to
        // look at; the other apps have nothing to report here.
        if app != "chrome" && app != "edge" && app != "chromium" {
            out.files.state = Access::Granted;
            out.tabs.state = Access::Granted;
            return Ok(out);
        }
        let named = profile.map(str::trim).filter(|p| !p.is_empty());
        let default_dir = self
            .cookie_reader(None)
            .profile_dir()
            .map_err(|e| backend_err("find the browser profile", e))?;
        let root = px::user_data_dir_of(&default_dir);
        let profiles = root
            .as_deref()
            .map(px::browser_profiles)
            .unwrap_or_default();
        out.default_profile = default_dir
            .file_name()
            .map(|n| n.to_string_lossy().into_owned());
        // The profile to check: the one named, else the last used.
        let checked = named
            .map(str::to_string)
            .or_else(|| profiles.iter().find(|p| p.last_used).map(|p| p.dir.clone()))
            .or_else(|| out.default_profile.clone());
        out.profile = checked.clone();
        out.profiles = profiles
            .iter()
            .map(|p| BrowserProfile {
                dir: p.dir.clone(),
                name: p.name.clone(),
                account: p.account.clone(),
                last_used: p.last_used,
            })
            .collect();
        let dir = self
            .cookie_reader(checked.clone())
            .profile_dir()
            .map_err(|e| backend_err("find the browser profile", e))?;
        match px::probe_profile(&dir) {
            px::Probe::Readable => out.files.state = Access::Granted,
            px::Probe::Denied => {
                out.files = ReadinessCheck {
                    state: Access::Denied,
                    say: px::FULL_DISK_ACCESS_SAY.into(),
                };
            }
            px::Probe::Missing => {
                out.profile_empty = true;
                out.files = ReadinessCheck {
                    state: Access::Granted,
                    say: px::missing_profile_say(
                        checked.as_deref().unwrap_or("Default"),
                        &profiles,
                    ),
                };
            }
            px::Probe::Other(e) => {
                out.files = ReadinessCheck {
                    state: Access::Unknown,
                    say: format!("The browser's files could not be checked: {e}"),
                };
            }
        }
        // Open tabs are read by asking the running browser, which macOS only
        // decides the first time it is asked: it cannot be checked without
        // that prompt, so it is reported as unknown, with the step to take.
        out.tabs = ReadinessCheck {
            state: Access::Unknown,
            say: if cfg!(target_os = "macos") {
                px::AUTOMATION_SAY.into()
            } else {
                String::new()
            },
        };
        if !cfg!(target_os = "macos") {
            out.tabs.state = Access::Granted;
        }
        Ok(out)
    }

    fn capture(&self, spec: &ImportSpec) -> KvResult<Vec<Captured>> {
        let source = spec.profile.clone().unwrap_or_else(|| "default".into());
        let mut out: Vec<Captured> = Vec::new();
        let mut display = self.app_display(&spec.app);
        // Items carry the provider's id (`chrome` for a Microsoft Edge capture):
        // the Space imports them through that provider.
        let provider_id = self
            .sessions
            .provider_id(&spec.app)
            .unwrap_or_else(|| spec.app.clone());
        let keep = |out: &mut Vec<Captured>, display: &str, scope: &str, n: record::NewRecord| {
            let (meta, payload) = n.into_item(&provider_id, display, &source, scope);
            out.push(Captured { meta, payload });
        };
        // Sites named one by one (the MCP import path): their cookies, and
        // on request their saved passwords.
        for s in &spec.sites {
            if spec.domains.as_ref().is_some_and(|d| !in_sites(&s.site, d)) {
                continue;
            }
            for c in self
                .site_cookies(&spec.app, spec.profile.clone(), &s.site, &spec.cookies)?
                .iter()
            {
                keep(
                    &mut out,
                    &display,
                    "full",
                    record::cookie_record(&cookie_record_of(c))?,
                );
            }
            if s.include_passwords && spec.confirm_passwords {
                for l in self.site_logins(&spec.app, spec.profile.clone(), &s.site)? {
                    keep(&mut out, &display, "full", record::password_record(&l)?);
                }
            }
        }
        // The app itself: what the provider exports (a browser's selection
        // or an app's files), turned into records by the app's codec. A
        // consent-gated file is only exported when the user picked it.
        if spec.whole_app {
            let (scope, name, entries) =
                self.export_entries(&spec.app, spec.profile.as_deref(), spec.paths.as_deref())?;
            display = name;
            let exported = record::codec_for(&provider_id).export(
                entries,
                &ExportOptions {
                    opted_in: spec.paths.clone().unwrap_or_default(),
                },
            )?;
            // Saved passwords: only when the review ticked them. Read with the
            // source's key here, never written to disk; the receiver
            // re-encrypts them under its own.
            if spec.passwords && spec.confirm_passwords {
                // The review's choice of passwords, else those of the
                // chosen sites. A choice of no site reads none: to the
                // reader an empty list is every site.
                let sites = spec.password_domains.as_ref().or(spec.domains.as_ref());
                if sites.is_none_or(|s| !s.is_empty()) {
                    let sites = sites.map(Vec::as_slice).unwrap_or_default();
                    for l in self.site_logins_for(&spec.app, spec.profile.clone(), sites)? {
                        keep(&mut out, &display, &scope, record::password_record(&l)?);
                    }
                }
            }
            for n in exported.records {
                let pass = match n.kind {
                    ItemKind::Cookie => {
                        let c: CookieRecord = serde_json::from_str(&n.record)?;
                        keep_cookie(&c, &spec.cookies)
                            && spec
                                .domains
                                .as_ref()
                                .is_none_or(|d| in_sites(&c.host_key, d))
                    }
                    ItemKind::LocalStorage => spec
                        .domains
                        .as_ref()
                        .is_none_or(|d| n.domain.as_deref().is_some_and(|o| in_sites(o, d))),
                    _ => true,
                };
                if pass {
                    keep(&mut out, &display, &scope, n);
                }
            }
        }
        Ok(out)
    }

    fn capture_passwords(&self, spec: &PasswordImportSpec) -> KvResult<Vec<Captured>> {
        if spec.app != "chrome" {
            return Err(KvError::Unsupported(format!(
                "importing saved passwords from {} is not supported yet (chrome is)",
                spec.app
            )));
        }
        let logins = self
            .password_reader(spec.profile.clone())
            .read(&spec.sites)
            .map_err(|e| backend_err("read saved passwords", e))?;
        let display = self.app_display(&spec.app);
        let source = spec.profile.clone().unwrap_or_else(|| "default".into());
        let mut out = Vec::new();
        for l in logins {
            let n = record::password_record(&LoginRecord {
                origin: l.origin.clone(),
                username: l.username.clone(),
                password: l.password.to_string(),
            })?;
            let (meta, payload) = n.into_item(&spec.app, &display, &source, "full");
            out.push(Captured { meta, payload });
        }
        Ok(out)
    }

    async fn fill_login(&self, target: &Target, fill: &LoginFill) -> KvResult<LoginFilled> {
        let space = self.open_target(target).await?;
        let driver = SpaceDriver {
            space: &space,
            pin: pin_name(space.id(), Some(&target.id))
                .ok_or_else(|| KvError::Backend("the Space has no id to pin".into()))?,
            pins: self.seal_pins()?,
        };
        fill_with_driver(&driver, fill).await
    }

    fn space_removed(&self, space: &str, instance: Option<&str>) {
        let Some(name) = SpaceId::parse(space)
            .ok()
            .and_then(|id| pin_name(&id, instance))
        else {
            return;
        };
        let done = self
            .seal_pins()
            .and_then(|pins| pins.unpin(&name).map_err(|e| backend_err("unpin", e)));
        if let Err(e) = done {
            tracing::warn!(space, error = %e, "keyvault: a removed Space's sealing key is still pinned");
        }
    }

    async fn deliver(
        &self,
        target: &Target,
        provider_id: &str,
        scope: &str,
        entries: Vec<PayloadEntry>,
        expires_ms: u64,
    ) -> KvResult<DeliveryOutcome> {
        self.deliver_with_options(
            target,
            provider_id,
            scope,
            entries,
            expires_ms,
            Arc::new(|_| {}),
            false,
            DeliveryOptions::default(),
        )
        .await
    }

    /// Packs, uploads (with bytes) and imports, telling `stage` each step.
    /// The receiver launches the app afterwards (`launch`) and reports
    /// whether it did. `options` reach the upload as the user chose them: it
    /// seals to the Space when it can, and refuses an unsealed relay
    /// delivery the user did not accept.
    #[allow(clippy::too_many_arguments)]
    async fn deliver_with_options(
        &self,
        target: &Target,
        provider_id: &str,
        scope: &str,
        entries: Vec<PayloadEntry>,
        expires_ms: u64,
        stage: cua_keyvault::broker::StageSink,
        launch: bool,
        options: DeliveryOptions,
    ) -> KvResult<DeliveryOutcome> {
        let space = self.open_target(target).await?;
        stage(TeleportStage::Packing);
        let spacesd = space
            .spacesd()
            .map_err(|e| backend_err("spacesd channel", e))?;
        let scope = scope_of(scope);
        // Reassemble one SessionBundle in memory from the codec's entries.
        let mut writer = BundleWriter::new(Vec::new(), provider_id, provider_id, scope);
        for e in &entries {
            let bytes = cua_keyvault::Zeroizing::new(
                B64.decode(&e.data)
                    .map_err(|err| backend_err("decode payload", err))?,
            );
            writer
                .add_bytes(&e.rel_path, e.mode, &bytes)
                .map_err(|err| backend_err("pack bundle", err))?;
        }
        let bytes = writer
            .finish()
            .map_err(|e| backend_err("finish bundle", e))?;
        let sha = hex::encode(Sha256::digest(&bytes));
        let import_id = format!("cua-kv-{:016x}", rand::random::<u64>());
        // `sent == total` once the last chunk (the import) is on its way.
        let progress: cua_teleport::Progress = {
            let stage = stage.clone();
            Arc::new(move |done, total| {
                stage(if total > 0 && done >= total {
                    TeleportStage::Importing
                } else {
                    TeleportStage::Uploading { done, total }
                })
            })
        };
        // The env token / gateway bearer authenticate this channel and are never
        // exposed to the MCP caller; the guest wipes on its own at expiry.
        let result = cua_teleport::upload_bundle(
            spacesd,
            &import_id,
            provider_id,
            scope,
            BundleSource::Bytes(&bytes),
            &sha,
            &SendOptions {
                launch_after: launch,
                close_running_app: options.close_running_app,
                relay_plaintext_ack: options.relay_plaintext_ack,
                expires_at_ms: expires_ms,
                // Every delivery through here was authorized by the broker.
                broker_grant: Some("keyvault".into()),
                progress: Some(progress),
                ..Default::default()
            },
        )
        .await
        .map_err(|e| backend_err("import session", e))?;
        Ok(DeliveryOutcome {
            import_id,
            imported: result.imported,
            skipped: result.skipped,
            launched: result.launched,
        })
    }

    async fn wipe(
        &self,
        target: &str,
        target_id: Option<&str>,
        import_id: &str,
    ) -> KvResult<Vec<String>> {
        // A Space that no longer exists, or one that no longer knows the
        // import, holds nothing to wipe: report that as NotFound so the
        // broker can finish deleting the item (see `wipe_where`).
        let id = match target_id {
            Some(instance) => self
                .spaces
                .space_of_instance(instance)
                .ok_or_else(|| KvError::NotFound(format!("Space {target:?}")))?,
            None => self.space_id(target)?,
        };
        let space = self.connect(&id).await?;
        // Checked again, as `open_target` does: another Space may have taken
        // the name or address meanwhile, and this copy is not in it.
        if let Some(instance) = target_id
            && self.instance_id(&id)? != instance
        {
            return Err(KvError::NotFound(format!("Space {target:?}")));
        }
        let resp = space
            .spacesd()
            .map_err(|e| backend_err("spacesd channel", e))?
            .teleport()
            .wipe_import(pb::WipeImportRequest {
                import_id: import_id.to_string(),
                all: false,
            })
            .await
            .map_err(|e| {
                // gRPC NOT_FOUND (5): the target no longer knows the import.
                if e.code() as i32 == 5 {
                    KvError::NotFound(format!("import {import_id:?} on {target}"))
                } else {
                    backend_err("wipe import", e)
                }
            })?
            .into_inner();
        Ok(resp.removed_paths)
    }

    fn notify_consent(&self, pending: &cua_keyvault::broker::PendingView) {
        // The Cua Spaces app opens `cua://keyvault/consent/<id>`; a headless
        // daemon logs it so the user can find the request when they open Cua.
        tracing::info!(
            request = %pending.id,
            caller = %pending.caller_display,
            "keyvault: a consent request is waiting for the user"
        );
    }
}

/// Closes the Keyvault state of a Space that ends: its grants and unattended
/// rules stop and its deliveries are closed.
pub struct KeyvaultRetirement(pub Arc<Broker>);

#[async_trait::async_trait]
impl SpaceRetirement for KeyvaultRetirement {
    async fn retire(&self, space: &str, instance: &str, end: SpaceEnd) {
        let target = Target {
            name: space.to_string(),
            id: instance.to_string(),
        };
        let end = match end {
            SpaceEnd::Deleted => TargetEnd::Deleted,
            SpaceEnd::Forgotten => TargetEnd::Forgotten,
            SpaceEnd::Unreachable => TargetEnd::Unreachable,
        };
        self.0.retire_target(target, end).await;
    }

    fn removed(&self, space: &str, instance: Option<&str>) {
        self.0.space_removed(space, instance);
    }
}

/// The daemon's OS user-presence gate: LocalAuthentication (Touch ID, Apple
/// Watch or the login password) via the teleport biometric helper. It is
/// constructed only in production; tests inject a fake gate.
pub struct OsPresence;

impl UserPresence for OsPresence {
    fn confirm(&self, reason: &str) -> KvResult<()> {
        cua_teleport::biometric::authorize_sensitive_export(reason)
            .map_err(|e| KvError::PresenceFailed(e.to_string()))
    }
}

/// Confirms `share_space` with the same user presence the Keyvault asks
/// for: an agent on `cua.sock` can ask to share a Space, only the user can
/// allow it.
pub struct PresenceConsent(pub Arc<dyn UserPresence>);

impl cua_spaces::share::ShareConsent for PresenceConsent {
    fn confirm(&self, reason: &str) -> std::result::Result<(), String> {
        self.0.confirm(reason).map_err(|e| e.to_string())
    }
}

/// A synthetic identity for the daemon-hosted automation surface (the MCP
/// `teleport_app` tool on `cua.sock`). It is deliberately an **unverified
/// third party**: `first_party = false` and unsigned, so it can never
/// self-approve. Its fingerprint is stable across the request and the retry
/// (design 5.5: the request id binds to the caller fingerprint), so a
/// stateless MCP retry collects the token the user approved.
pub fn automation_caller() -> CallerIdentity {
    CallerIdentity {
        pid: 0,
        uid: 0,
        path: Some("cua.daemon.mcp".into()),
        signing: Signing::Unsigned,
        first_party: false,
        os_verified: false,
        launched_by: None,
        verified_name: Some("Cua daemon automation (MCP)".into()),
    }
}

/// The Keyvault as hosted by the daemon: the in-process broker. Serving the
/// socket for external clients is [`serve_socket`], spawned from the async
/// daemon start so this can be built in a synchronous context.
pub struct Keyvault {
    broker: Arc<Broker>,
}

impl Keyvault {
    /// Builds the broker over `dir` with the given backend and presence gate.
    /// It opens (but does not unlock) any existing vault. `os_protector`
    /// enrolls the platform key store so the vault can auto-unlock for
    /// unattended rules.
    pub fn new(
        dir: std::path::PathBuf,
        backend: Arc<dyn Backend>,
        presence: Arc<dyn UserPresence>,
        os_protector: bool,
    ) -> KvResult<Self> {
        let broker = Arc::new(Broker::new(
            BrokerConfig {
                dir,
                keychain_path: None,
                os_protector,
            },
            backend,
            presence,
        )?);
        Ok(Self { broker })
    }

    /// The in-process broker handle for the MCP tools.
    pub fn broker(&self) -> Arc<Broker> {
        self.broker.clone()
    }

    /// The MCP `teleport_app` session-broker adapter (an unverified
    /// third-party caller, so a delivery always needs consent or a rule).
    pub fn session_broker(&self) -> Arc<dyn SessionBroker> {
        Arc::new(McpSessionBroker {
            broker: self.broker.clone(),
        })
    }

    /// What closes the Keyvault state of a Space that ends
    /// ([`Spaces::set_space_retirement`]).
    pub fn retirement(&self) -> Arc<dyn SpaceRetirement> {
        Arc::new(KeyvaultRetirement(self.broker.clone()))
    }

    /// The MCP `request_site_login` adapter (the same unverified caller, so
    /// every sign-in needs the user's approval or a rule they wrote).
    pub fn site_login_broker(&self) -> Arc<dyn cua_spaces::site_login::SiteLoginBroker> {
        Arc::new(McpSiteLoginBroker {
            broker: self.broker.clone(),
        })
    }
}

/// Debug builds only: a macOS code requirement (csreq syntax) that counts as
/// first party instead of Cua's production requirement, for tests and
/// captures that sign binaries with a throwaway identity in a temp keychain
/// (design 5.3, "Test identities"). A release daemon ignores it.
pub const TEST_REQUIREMENT_ENV: &str = "CUA_KEYVAULT_TEST_REQUIREMENT";

/// The trust policy for `debug_build` given the env override. Pure, so a test
/// can assert that a release build never honours the override.
pub fn trust_policy_for(
    debug_build: bool,
    test_requirement: Option<String>,
) -> cua_keyvault::TrustPolicy {
    match test_requirement.filter(|r| debug_build && !r.trim().is_empty()) {
        Some(req) => cua_keyvault::TrustPolicy::for_tests(req),
        None => cua_keyvault::TrustPolicy::production(),
    }
}

/// The trust policy this daemon serves the socket with.
pub fn trust_policy() -> cua_keyvault::TrustPolicy {
    trust_policy_for(
        cfg!(debug_assertions),
        std::env::var(TEST_REQUIREMENT_ENV).ok(),
    )
}

/// Whether this daemon runs with a test identity. Such a daemon never enrolls
/// or reads the OS key store (the login keychain): its vault is
/// passphrase-only with a file generation anchor.
pub fn test_identity_active() -> bool {
    trust_policy().is_test_policy
}

/// Serves `path` (`$CUA_HOME/keyvault.sock`) for external first-party clients
/// (the SDK and the CLI), verifying every peer's signature. Returns once the
/// listener stops. Spawn this from the async daemon start.
pub async fn serve_socket(broker: Arc<Broker>, path: std::path::PathBuf) {
    let policy = trust_policy();
    if policy.is_test_policy {
        tracing::warn!(
            requirement = %policy.macos_requirement,
            "keyvault: debug build serving with a TEST first-party requirement"
        );
    }
    // Under the `auto` unlock policy the OS protector opens the vault at
    // daemon start (design 5.2); a vault without one stays locked until a
    // first party unlocks it.
    match broker.auto_unlock().await {
        Ok(true) => tracing::info!("keyvault: unlocked with the OS key store"),
        Ok(false) => {}
        Err(e) => tracing::warn!(error = %e, "keyvault: stays locked"),
    }
    // A daemon this one replaced may still hold the socket for a moment
    // while it exits (a stale file is replaced at once): retry, bounded.
    #[cfg(unix)]
    {
        let listener = bind_socket_with_reclaim(
            &path,
            40,
            std::time::Duration::from_millis(250),
            |p| async move {
                let me = std::process::id();
                tokio::task::spawn_blocking(move || {
                    reclaim_socket_owner(&p, me, std::time::Duration::from_secs(3))
                })
                .await
                .unwrap_or(SocketReclaim::NoListener)
            },
        )
        .await;
        if let Ok(listener) = listener {
            cua_keyvault::ipc::serve(listener, broker, policy).await;
        }
    }
    // Windows serves a named pipe in its place, open to this account only,
    // and identifies every client by its process and Authenticode signature.
    #[cfg(windows)]
    {
        match cua_keyvault::ipc::bind_pipe(&path) {
            Ok(listener) => cua_keyvault::ipc::serve_pipe(listener, broker, policy).await,
            Err(e) => tracing::warn!(error = %e, "keyvault: pipe not served"),
        }
    }
    // On other OSes only the in-process broker (the app and the daemon's MCP
    // tools) reaches the vault.
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (broker, policy);
        tracing::info!(path = %path.display(), "keyvault: no external socket on this OS");
    }
}

#[cfg(unix)]
fn is_retryable_bind_error(err: &KvError) -> bool {
    if cua_keyvault::ipc::is_busy_error(err) {
        return true;
    }
    matches!(
        err,
        KvError::Io(io)
            if matches!(
                io.kind(),
                std::io::ErrorKind::AddrInUse
                    | std::io::ErrorKind::AlreadyExists
                    | std::io::ErrorKind::WouldBlock
                    | std::io::ErrorKind::Interrupted
                    // Transient `ENOENT` can occur when a concurrent starter
                    // unlinks or replaces the socket or parent directory
                    // between `bind`, `fchmodat`, and `renameat`.
                    | std::io::ErrorKind::NotFound
            )
    )
}

#[cfg(unix)]
async fn bind_socket_with_reclaim<F, Fut>(
    path: &std::path::Path,
    max_busy_tries: u32,
    retry_delay: std::time::Duration,
    mut reclaim: F,
) -> KvResult<tokio::net::UnixListener>
where
    F: FnMut(std::path::PathBuf) -> Fut,
    Fut: std::future::Future<Output = SocketReclaim>,
{
    let mut tries = 0u32;
    let mut reclaimed = false;
    loop {
        match cua_keyvault::ipc::bind(path).await {
            Ok(l) => return Ok(l),
            Err(e) if !is_retryable_bind_error(&e) => {
                tracing::warn!(
                    error = %e,
                    path = %path.display(),
                    "keyvault: socket bind failed with non-retryable error; socket not served"
                );
                return Err(e);
            }
            Err(e) if !reclaimed && tries < max_busy_tries => {
                tries += 1;
                tracing::debug!(error = %e, "keyvault: socket busy, retrying");
                tokio::time::sleep(retry_delay).await;
            }
            // Still held after retrying: by a daemon this one replaced that
            // never exited (it outlived an app update, #4950). Only end it
            // after confirming this process actually owns this home's
            // `daemon.json` (and no other pid holds `daemon.lock`), so a
            // superseded orphan can never kill the active daemon.
            Err(e) if !reclaimed => {
                reclaimed = true;
                tries = 0;
                match reclaim(path.to_path_buf()).await {
                    SocketReclaim::Ended(pid) => tracing::warn!(
                        pid,
                        "keyvault: ended an old cua daemon that still held the socket"
                    ),
                    SocketReclaim::NotOwner { owner } => {
                        tracing::warn!(
                            ?owner,
                            error = %e,
                            path = %path.display(),
                            "keyvault: refusing to reclaim socket; this daemon is not the active owner"
                        );
                        return Err(e);
                    }
                    SocketReclaim::NotEnded(pid) => {
                        tracing::warn!(
                            pid,
                            error = %e,
                            path = %path.display(),
                            "keyvault: could not end the process holding the socket; socket not served"
                        );
                        return Err(e);
                    }
                    SocketReclaim::NoListener => {
                        // The previous daemon may have exited between `bind`
                        // and `reclaim_socket_owner` (or still be finishing
                        // kernel socket teardown): wait `retry_delay` and
                        // retry once cleanly, returning the retry error.
                        tracing::debug!(
                            error = %e,
                            path = %path.display(),
                            delay_ms = retry_delay.as_millis() as u64,
                            "keyvault: previous listener gone before reclaim; retrying bind once"
                        );
                        if !retry_delay.is_zero() {
                            tokio::time::sleep(retry_delay).await;
                        }
                        match cua_keyvault::ipc::bind(path).await {
                            Ok(l) => return Ok(l),
                            Err(retry_err) => {
                                tracing::warn!(
                                    initial_error = %e,
                                    error = %retry_err,
                                    path = %path.display(),
                                    "keyvault: socket not served after no-listener reclaim retry"
                                );
                                return Err(retry_err);
                            }
                        }
                    }
                }
            }
            // After confirming the old daemon exited, allow a brief window
            // for the kernel to release its Unix socket before giving up.
            Err(e) if tries < 8 => {
                tries += 1;
                tracing::debug!(error = %e, "keyvault: waiting for released socket");
                tokio::time::sleep(retry_delay).await;
            }
            Err(e) => {
                tracing::warn!(error = %e, path = %path.display(), "keyvault: socket not served");
                return Err(e);
            }
        }
    }
}

#[cfg(unix)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SocketReclaim {
    Ended(u32),
    NotOwner { owner: Option<u32> },
    NotEnded(u32),
    NoListener,
}

#[cfg(unix)]
fn reclaim_socket_owner(
    path: &std::path::Path,
    me: u32,
    grace: std::time::Duration,
) -> SocketReclaim {
    let Some(dir) = path.parent() else {
        return SocketReclaim::NotOwner { owner: None };
    };
    let owner = cua_daemon::Discovery::read(&dir.join("daemon.json")).map(|d| d.pid);
    if owner != Some(me) {
        return SocketReclaim::NotOwner { owner };
    }
    if let Some(held) = cua_daemon::InstanceLock::holder(&dir.join("daemon.lock"))
        && held.pid != Some(me)
    {
        return SocketReclaim::NotOwner { owner: held.pid };
    }
    let Some(pid) = cua_daemon::socket_listener_pid(path) else {
        return SocketReclaim::NoListener;
    };
    if pid == me {
        return SocketReclaim::NotEnded(pid);
    }
    if cua_daemon::terminate_daemon(pid, grace) && !cua_daemon::pid_alive(pid) {
        SocketReclaim::Ended(pid)
    } else {
        SocketReclaim::NotEnded(pid)
    }
}

/// Adapts the in-process [`Broker`] to the [`cua_spaces`] MCP teleport seam.
/// The caller is the unverified automation identity, so every delivery is
/// gated on a live consent or an audited unattended rule.
pub struct McpSessionBroker {
    broker: Arc<Broker>,
}

use cua_spaces::teleport_broker::{SessionBroker, SessionBrokerError, SessionDelivery};

fn map_kv_error(e: KvError) -> SessionBrokerError {
    SessionBrokerError {
        code: cua_keyvault::ipc::error_code(&e).to_string(),
        message: e.to_string(),
    }
}

#[async_trait::async_trait]
impl SessionBroker for McpSessionBroker {
    async fn request_access(
        &self,
        app: &str,
        target: &str,
        paths: &[String],
        duration_secs: u64,
        reason: &str,
    ) -> Result<String, SessionBrokerError> {
        let caller = automation_caller();
        let pending = self
            .broker
            .request_access(
                &caller,
                AccessRequest {
                    selectors: vec![Selector::App { app: app.into() }],
                    targets: vec![target.into()],
                    duration_secs: Some(duration_secs),
                    reason: reason.into(),
                    // The caller's selection rides the request: approval
                    // captures these paths, and the grant (and so the
                    // delivery) covers only what that capture produced.
                    paths: Some(paths.to_vec()),
                    ..Default::default()
                },
            )
            .await
            .map_err(map_kv_error)?;
        Ok(pending.id)
    }

    async fn await_and_deliver(
        &self,
        app: &str,
        target: &str,
        request_id: &str,
        timeout: std::time::Duration,
    ) -> Result<SessionDelivery, SessionBrokerError> {
        use cua_keyvault::broker::Decision;
        let caller = automation_caller();
        match self
            .broker
            .await_decision(&caller, request_id, timeout)
            .await
            .map_err(map_kv_error)?
        {
            Decision::Pending => Ok(SessionDelivery::Pending),
            Decision::Denied { reason } => Ok(SessionDelivery::Denied(reason)),
            Decision::Granted { token, items, .. } => {
                // The broker performs the delivery over the daemon's
                // authenticated channel; the tool never sees raw secrets.
                let outcome = self
                    .broker
                    .teleport(
                        &caller,
                        TeleportRequest {
                            token: Some(token),
                            items,
                            target: target.into(),
                            include_passwords: false,
                            launch: false,
                        },
                    )
                    .await
                    .map_err(map_kv_error)?;
                let import_ids = outcome
                    .deliveries
                    .iter()
                    .map(|d| d.import_id.clone())
                    .collect();
                let imported = outcome
                    .deliveries
                    .iter()
                    .flat_map(|d| d.imported.iter().cloned())
                    .collect();
                Ok(SessionDelivery::Delivered {
                    app: app.into(),
                    target: target.into(),
                    items: outcome.items,
                    imported,
                    import_ids,
                    expires_ms: outcome.expires_ms,
                })
            }
        }
    }
}

/// Adapts the in-process [`Broker`] to the [`cua_spaces::site_login`] seam
/// behind `request_site_login`. The caller is the unverified automation
/// identity: every sign-in needs the user's approval (one use per approval)
/// or an unattended rule the user wrote.
pub struct McpSiteLoginBroker {
    broker: Arc<Broker>,
}

use cua_spaces::site_login::{
    BrowserTab, SiteLoginAsk, SiteLoginBroker, SiteLoginError, SiteLoginFilled, SiteLoginOutcome,
};

fn login_err(e: KvError) -> SiteLoginError {
    SiteLoginError {
        code: cua_keyvault::ipc::error_code(&e).to_string(),
        message: e.to_string(),
    }
}

fn site_of_url(url: &str) -> Result<String, SiteLoginError> {
    let origin = cua_keyvault::broker::origin_of(url).ok_or_else(|| SiteLoginError {
        code: "invalid".into(),
        message: format!("{url:?} is not an http(s) page"),
    })?;
    Ok(cua_teleport::passwords::site_for_host(
        &cua_keyvault::broker::origin_host(&origin),
    ))
}

#[async_trait::async_trait]
impl SiteLoginBroker for McpSiteLoginBroker {
    async fn request_login(&self, ask: &SiteLoginAsk) -> Result<String, SiteLoginError> {
        let site = site_of_url(&ask.url)?;
        let caller = automation_caller();
        let reason = match &ask.agent {
            Some(a) => format!("agent {a} asks to sign in to {site} in {}", ask.target),
            None => format!("sign in to {site} in {}", ask.target),
        };
        let pending = self
            .broker
            .request_access(
                &caller,
                AccessRequest {
                    selectors: vec![Selector::Login { site }],
                    targets: vec![ask.target.clone()],
                    actions: vec![cua_keyvault::Action::Login],
                    reason,
                    agent: ask.agent.clone(),
                    ..Default::default()
                },
            )
            .await
            .map_err(login_err)?;
        Ok(pending.id)
    }

    async fn await_and_fill(
        &self,
        request_id: &str,
        ask: &SiteLoginAsk,
        timeout: std::time::Duration,
    ) -> Result<SiteLoginOutcome, SiteLoginError> {
        use cua_keyvault::broker::{BrowserRef, Decision, LoginRequest};
        let caller = automation_caller();
        match self
            .broker
            .await_decision(&caller, request_id, timeout)
            .await
            .map_err(login_err)?
        {
            Decision::Pending => Ok(SiteLoginOutcome::Pending),
            Decision::Denied { reason } => Ok(SiteLoginOutcome::Denied(reason)),
            Decision::Granted { token, .. } => {
                let out = self
                    .broker
                    .login(
                        &caller,
                        LoginRequest {
                            token: Some(token),
                            url: ask.url.clone(),
                            target: ask.target.clone(),
                            username: ask.username.clone(),
                            agent: ask.agent.clone(),
                            browser: BrowserRef {
                                session: ask.browser.session.clone(),
                                target_id: ask.browser.target_id.clone(),
                                tab_id: ask.browser.tab_id.clone(),
                            },
                        },
                    )
                    .await
                    .map_err(login_err)?;
                Ok(SiteLoginOutcome::Filled(SiteLoginFilled {
                    site: out.site,
                    origin: out.origin,
                    username_hint: out.username_hint,
                    submitted: out.filled.submitted,
                    page_url: out.filled.page_url,
                    browser: BrowserTab {
                        session: out.filled.browser.session,
                        target_id: out.filled.browser.target_id,
                        tab_id: out.filled.browser.tab_id,
                    },
                }))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_release_build_never_honours_the_test_requirement() {
        let req = Some("identifier \"com.example.test\"".to_string());
        assert!(!trust_policy_for(false, req.clone()).is_test_policy);
        assert_eq!(
            trust_policy_for(false, req.clone()),
            cua_keyvault::TrustPolicy::production()
        );
        let dbg = trust_policy_for(true, req);
        assert!(dbg.is_test_policy);
        assert_eq!(dbg.macos_requirement, "identifier \"com.example.test\"");
        assert!(!trust_policy_for(true, Some("  ".into())).is_test_policy);
        assert!(!trust_policy_for(true, None).is_test_policy);
    }

    #[cfg(unix)]
    fn write_discovery(dir: &std::path::Path, pid: u32) {
        cua_daemon::Discovery {
            pid,
            socket_path: Some(dir.join("cua.sock").display().to_string()),
            loopback_url: None,
            token: Some("t".into()),
            version: "0".into(),
        }
        .write(&dir.join("daemon.json"))
        .unwrap();
    }

    #[cfg(unix)]
    struct StubListener {
        pid: u32,
        stop: std::path::PathBuf,
        exited: std::sync::mpsc::Receiver<()>,
    }

    #[cfg(unix)]
    impl Drop for StubListener {
        fn drop(&mut self) {
            let _ = std::fs::write(&self.stop, b"1");
            let _ = self.exited.recv_timeout(std::time::Duration::from_secs(5));
        }
    }

    #[cfg(unix)]
    fn spawn_socket_daemon(
        dir: &std::path::Path,
        sock: &std::path::Path,
        name: &str,
    ) -> StubListener {
        use std::os::unix::fs::PermissionsExt;
        let script = dir.join(name);
        let stop = dir.join(format!("{name}.stop"));
        std::fs::write(
            &script,
            format!(
                "#!/usr/bin/env python3\nimport os, signal, socket, time\n\
                 signal.signal(signal.SIGTERM, signal.SIG_IGN)\n\
                 s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)\n\
                 s.bind({:?})\n\
                 s.listen(4)\n\
                 while not os.path.exists({:?}):\n    time.sleep(0.05)\n",
                sock.display().to_string(),
                stop.display().to_string(),
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut child = std::process::Command::new(&script)
            .args(["daemon", "start", "--foreground"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let pid = child.id();
        let (tx, exited) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = child.wait();
            let _ = tx.send(());
        });
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !cua_daemon::socket_listening(sock) && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        assert!(cua_daemon::socket_listening(sock), "stub listener started");
        StubListener { pid, stop, exited }
    }

    #[cfg(unix)]
    #[test]
    fn non_owner_never_reclaims_keyvault_socket() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("keyvault.sock");
        let stub = spawn_socket_daemon(dir.path(), &sock, "cua");
        let grace = std::time::Duration::from_millis(200);
        // Missing discovery file: refused, listener untouched.
        assert_eq!(
            reclaim_socket_owner(&sock, std::process::id(), grace),
            SocketReclaim::NotOwner { owner: None }
        );
        assert!(cua_daemon::pid_alive(stub.pid));
        // Discovery names the listener, not us: refused, listener untouched.
        write_discovery(dir.path(), stub.pid);
        assert_eq!(
            reclaim_socket_owner(&sock, std::process::id(), grace),
            SocketReclaim::NotOwner {
                owner: Some(stub.pid)
            }
        );
        assert!(cua_daemon::pid_alive(stub.pid));
        // Discovery names us, but daemon.lock is held by another pid: refused.
        write_discovery(dir.path(), std::process::id());
        let lock_path = dir.path().join("daemon.lock");
        let _lock =
            cua_daemon::InstanceLock::acquire(&lock_path, std::time::Duration::ZERO).unwrap();
        std::fs::write(&lock_path, stub.pid.to_string()).unwrap();
        assert_eq!(
            reclaim_socket_owner(&sock, std::process::id(), grace),
            SocketReclaim::NotOwner {
                owner: Some(stub.pid)
            }
        );
        assert!(cua_daemon::pid_alive(stub.pid));
        // Discovery names us, and daemon.lock is held by a concurrent starter
        // that has not written its pid yet (`held.pid == None`): refused.
        std::fs::OpenOptions::new()
            .write(true)
            .truncate(true)
            .open(&lock_path)
            .unwrap();
        assert_eq!(
            cua_daemon::InstanceLock::holder(&lock_path).and_then(|h| h.pid),
            None
        );
        assert_eq!(
            reclaim_socket_owner(&sock, std::process::id(), grace),
            SocketReclaim::NotOwner { owner: None }
        );
        assert!(cua_daemon::pid_alive(stub.pid));
        drop(stub);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn bind_retries_once_when_reclaim_reports_no_listener() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("keyvault.sock");
        // Old listener disappears right as reclaim runs (leaving a stale path):
        // bind retries once and succeeds.
        let mut old = Some(std::os::unix::net::UnixListener::bind(&sock).unwrap());
        let mut reclaim_calls = 0u32;
        let bound =
            bind_socket_with_reclaim(&sock, 0, std::time::Duration::from_millis(10), |_| {
                reclaim_calls += 1;
                drop(old.take());
                async { SocketReclaim::NoListener }
            })
            .await;
        assert_eq!(reclaim_calls, 1);
        let bound = bound.expect("single retry should bind after old exit");
        drop(bound);
        let _ = std::fs::remove_file(&sock);

        // If another listener still holds the path, wait `retry_delay`, retry
        // once, and return the underlying error instead of swallowing it.
        let _still_bound = std::os::unix::net::UnixListener::bind(&sock).unwrap();
        let mut calls2 = 0u32;
        let delay = std::time::Duration::from_millis(30);
        let started = std::time::Instant::now();
        let bound2 = bind_socket_with_reclaim(&sock, 0, delay, |_| {
            calls2 += 1;
            async { SocketReclaim::NoListener }
        })
        .await;
        assert_eq!(calls2, 1);
        assert!(
            started.elapsed() >= std::time::Duration::from_millis(20),
            "no-listener retry should wait retry_delay before retrying"
        );
        let err2 = bound2.expect_err("live listener should still prevent bind");
        assert!(
            cua_keyvault::ipc::is_busy_error(&err2),
            "expected busy error when listener stays bound, got: {err2:?}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn bind_retries_with_long_parent_and_fails_fast_on_oversized_path() {
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::fs::PermissionsExt;

        let base = tempfile::Builder::new()
            .prefix("kv")
            .tempdir_in("/tmp")
            .unwrap();
        let base_len = base.path().as_os_str().as_bytes().len();

        let max_path = cua_keyvault::ipc::MAX_UNIX_SOCKET_PATH;
        // Exercise both max-length `keyvault.sock` (direct 13-byte staging) and
        // a short filename `"s"` at the exact `sun_path` limit (fallback path)
        // on both macOS and Linux regardless of host TMPDIR length.
        let cases: &[(usize, &str)] = &[
            (max_path - "/keyvault.sock".len(), "keyvault.sock"),
            (max_path - "/s".len(), "s"),
        ];
        for (idx, &(parent_len, name)) in cases.iter().enumerate() {
            let pad = parent_len - base_len - 1;
            let prefix = format!("p{idx}");
            let parent = base
                .path()
                .join(format!("{prefix}{}", "a".repeat(pad - prefix.len())));
            assert_eq!(parent.as_os_str().as_bytes().len(), parent_len);
            std::fs::create_dir(&parent).unwrap();
            std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o700)).unwrap();
            let sock = parent.join(name);
            assert_eq!(sock.as_os_str().as_bytes().len(), max_path);

            let mut old = Some(std::os::unix::net::UnixListener::bind(&sock).unwrap());
            let mut reclaim_calls = 0u32;
            let bound =
                bind_socket_with_reclaim(&sock, 0, std::time::Duration::from_millis(10), |_| {
                    reclaim_calls += 1;
                    drop(old.take());
                    async { SocketReclaim::NoListener }
                })
                .await;
            assert_eq!(reclaim_calls, 1);
            let listener = bound.unwrap_or_else(|e| {
                panic!("retry should bind for parent_len={parent_len}, name={name}: {e:?}")
            });
            drop(listener);
            let _ = std::fs::remove_file(&sock);
            let _ = std::fs::remove_dir(&parent);
        }

        // A path beyond SUN_LEN is non-retryable: fail immediately without
        // invoking reclaim or sleeping through max_busy_tries.
        let over_parent_len = max_path + 1 - "/keyvault.sock".len();
        let over_parent = base.path().join("z".repeat(over_parent_len - base_len - 1));
        let over_sock = over_parent.join("keyvault.sock");
        assert_eq!(over_sock.as_os_str().as_bytes().len(), max_path + 1);
        let mut reclaim_calls = 0u32;
        let err =
            bind_socket_with_reclaim(&over_sock, 10, std::time::Duration::from_secs(1), |_| {
                reclaim_calls += 1;
                async { SocketReclaim::NoListener }
            })
            .await
            .expect_err("oversized socket path must fail");
        assert_eq!(reclaim_calls, 0);
        assert!(
            matches!(err, KvError::Invalid(_)),
            "expected Invalid error for oversized path, got: {err:?}"
        );
        assert!(!cua_keyvault::ipc::is_busy_error(&err));
    }

    #[cfg(unix)]
    #[test]
    fn owner_reclaims_keyvault_socket_only_from_a_cua_daemon_and_confirms_exit() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("keyvault.sock");
        write_discovery(dir.path(), std::process::id());

        // Non-daemon listener is never terminated.
        let other = spawn_socket_daemon(dir.path(), &sock, "other");
        assert_eq!(
            reclaim_socket_owner(
                &sock,
                std::process::id(),
                std::time::Duration::from_millis(200),
            ),
            SocketReclaim::NotEnded(other.pid)
        );
        assert!(cua_daemon::pid_alive(other.pid));
        drop(other);
        let _ = std::fs::remove_file(&sock);

        // Stubborn cua daemon (ignores SIGTERM) is ended and confirmed exited.
        let daemon = spawn_socket_daemon(dir.path(), &sock, "cua");
        assert_eq!(
            reclaim_socket_owner(
                &sock,
                std::process::id(),
                std::time::Duration::from_millis(500),
            ),
            SocketReclaim::Ended(daemon.pid)
        );
        assert!(!cua_daemon::pid_alive(daemon.pid));
        drop(daemon);
    }
}
