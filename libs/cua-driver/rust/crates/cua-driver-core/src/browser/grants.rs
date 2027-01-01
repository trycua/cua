// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Revocable session approvals and OS-verified browser product grants.
//! A client can never install an operator grant or extend its lifetime.
use crate::browser::BrowserProduct;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::BTreeSet,
    sync::{Arc, LazyLock, Mutex, Weak},
    time::{Duration, Instant},
};
/// Capability for an existing profile approved by the trusted host. The
/// browser engine never retains the originating session or its grant set.
#[derive(Debug, Clone)]
pub(crate) struct HostApproval {
    revoked: tokio::sync::watch::Receiver<()>,
    expires: Instant,
}

impl HostApproval {
    pub(crate) fn new(revoked: tokio::sync::watch::Receiver<()>, expires: Instant) -> Self {
        Self { revoked, expires }
    }

    pub(super) fn valid(&self) -> bool {
        self.revoked.has_changed().is_ok() && Instant::now() < self.expires
    }
}

type GrantChangeHook = Arc<dyn Fn() + Send + Sync>;
pub struct HookRegistration {
    _hook: GrantChangeHook,
}
#[derive(Default)]
struct Grants {
    grants: GrantStore,
    hooks: Vec<Weak<dyn Fn() + Send + Sync>>,
}
impl Grants {
    fn grant_change_hooks(&mut self) -> Vec<GrantChangeHook> {
        self.hooks.retain(|h| h.strong_count() > 0);
        self.hooks.iter().filter_map(Weak::upgrade).collect()
    }
}
fn lock_grants() -> std::sync::MutexGuard<'static, Grants> {
    static GRANTS: LazyLock<Mutex<Grants>> = LazyLock::new(Default::default);
    GRANTS.lock().unwrap()
}
fn register_grant_change_hook(f: impl Fn() + Send + Sync + 'static) -> HookRegistration {
    let hook: GrantChangeHook = Arc::new(f);
    lock_grants().hooks.push(Arc::downgrade(&hook));
    HookRegistration { _hook: hook }
}
/// Shortest allowed live-grant TTL (1 second).
pub const MIN_GRANT_TTL: Duration = Duration::from_secs(1);
/// Longest allowed live-grant TTL (24 hours).
pub const MAX_GRANT_TTL: Duration = Duration::from_secs(24 * 60 * 60);

/// Browser scope covered by a runtime grant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GrantScope {
    All,
    Products(BTreeSet<BrowserProduct>),
}

/// How an active runtime grant was installed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GrantSource {
    Startup,
    Live,
}

/// One in-memory authorization grant entry. Never persisted to disk and never
/// populated from environment variables or tool arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GrantEntry {
    pub kind: &'static str,
    pub scope: GrantScope,
    pub source: GrantSource,
    pub granted_at_unix_ms: u64,
    pub expires_at: Option<Instant>,
    pub expires_at_unix_ms: Option<u64>,
}

/// Public, content-free summary of one active grant in `authorization_status`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GrantStatus {
    pub grant: String,
    pub scope: String,
    pub products: Vec<String>,
    pub source: GrantSource,
    pub granted_at_unix_ms: u64,
    pub expires_at_unix_ms: Option<u64>,
    pub expires_in_seconds: Option<u64>,
}

#[derive(Debug, Default)]
pub(crate) struct GrantStore {
    pub(crate) startup_configured: bool,
    pub(crate) entries: Vec<GrantEntry>,
}

fn now_unix_ms() -> u64 {
    u64::try_from(crate::restrictions::now_unix_ms()).unwrap_or(u64::MAX)
}

fn validate_grant_ttl(ttl: Duration) -> Result<Duration, String> {
    if !(MIN_GRANT_TTL..=MAX_GRANT_TTL).contains(&ttl) {
        return Err("grant TTL must be between 1s and 24h".to_owned());
    }
    Ok(ttl)
}

/// Parse and validate a live-grant TTL string (such as `30m` or `8h`).
pub fn parse_grant_ttl(raw: &str) -> Result<Duration, String> {
    let duration = crate::restrictions::parse_duration(raw)?;
    validate_grant_ttl(duration)
}

fn validate_products(products: &BTreeSet<BrowserProduct>) -> Result<(), String> {
    if products.is_empty() {
        return Err("browser grant scope cannot be empty".to_owned());
    }
    for product in products {
        if product.cli_name().is_none() {
            return Err(format!(
                "browser '{product:?}' does not support existing-profile grants"
            ));
        }
    }
    Ok(())
}

impl GrantEntry {
    fn is_expired(&self, now: Instant) -> bool {
        self.expires_at.is_some_and(|expires| expires <= now)
    }

    fn covers(&self, product: Option<BrowserProduct>) -> bool {
        match (&self.scope, product) {
            (GrantScope::All, _) => true,
            (GrantScope::Products(_), None) => false,
            (GrantScope::Products(set), Some(product)) => set.contains(&product),
        }
    }

    fn to_status(&self, now: Instant) -> GrantStatus {
        let (scope, products) = match &self.scope {
            GrantScope::All => ("all".to_owned(), Vec::new()),
            GrantScope::Products(set) => (
                "products".to_owned(),
                set.iter()
                    .filter_map(BrowserProduct::cli_name)
                    .map(str::to_owned)
                    .collect(),
            ),
        };
        let expires_in_seconds = self.expires_at.map(|expires| {
            let remaining = expires.saturating_duration_since(now);
            if remaining.is_zero() {
                0
            } else {
                remaining.as_secs().max(1)
            }
        });
        GrantStatus {
            grant: self.kind.to_owned(),
            scope,
            products,
            source: self.source,
            granted_at_unix_ms: self.granted_at_unix_ms,
            expires_at_unix_ms: self.expires_at_unix_ms,
            expires_in_seconds,
        }
    }
}

impl GrantStore {
    pub(crate) fn prune_expired(&mut self, now: Instant) -> bool {
        let before = self.entries.len();
        self.entries.retain(|entry| !entry.is_expired(now));
        self.entries.len() != before
    }

    pub(crate) fn configure_startup(
        &mut self,
        grants: &[String],
        now_ms: u64,
    ) -> Result<bool, String> {
        let mut normalized = BTreeSet::new();
        for grant in grants {
            normalized.insert(normalize_launch_grant(grant)?);
        }
        if self.startup_configured {
            return Err("launch grants were already configured".to_owned());
        }
        self.startup_configured = true;
        let changed = !normalized.is_empty();
        for kind in normalized {
            self.entries.push(GrantEntry {
                kind,
                scope: GrantScope::All,
                source: GrantSource::Startup,
                granted_at_unix_ms: now_ms,
                expires_at: None,
                expires_at_unix_ms: None,
            });
        }
        Ok(changed)
    }

    pub(crate) fn grant_live(
        &mut self,
        kind: &str,
        scope: GrantScope,
        ttl: Option<Duration>,
        now: Instant,
        now_ms: u64,
    ) -> Result<GrantStatus, String> {
        let canonical = normalize_launch_grant(kind)?;
        if let GrantScope::Products(ref products) = scope {
            validate_products(products)?;
        }
        let ttl = ttl.map(validate_grant_ttl).transpose()?;
        self.prune_expired(now);

        let expires_at = ttl.map(|duration| now + duration);
        let expires_at_unix_ms = ttl.map(|duration| {
            let delta = u64::try_from(duration.as_millis()).unwrap_or(u64::MAX);
            now_ms.saturating_add(delta)
        });

        match scope {
            GrantScope::All => {
                if ttl.is_none()
                    && self.entries.iter().any(|entry| {
                        entry.kind == canonical
                            && entry.source == GrantSource::Startup
                            && matches!(entry.scope, GrantScope::All)
                            && entry.expires_at.is_none()
                    })
                {
                    self.entries.retain(|entry| {
                        !(entry.kind == canonical && entry.source == GrantSource::Live)
                    });
                    let startup = self
                        .entries
                        .iter()
                        .find(|entry| {
                            entry.kind == canonical
                                && entry.source == GrantSource::Startup
                                && matches!(entry.scope, GrantScope::All)
                        })
                        .expect("startup all grant present");
                    return Ok(startup.to_status(now));
                }
                self.entries.retain(|entry| {
                    if entry.kind != canonical || entry.source != GrantSource::Live {
                        return true;
                    }
                    match (&entry.scope, expires_at) {
                        (GrantScope::All, _) => false,
                        (GrantScope::Products(_), None) => false,
                        (GrantScope::Products(_), Some(new_exp)) => {
                            entry.expires_at.is_none_or(|existing| existing > new_exp)
                        }
                    }
                });
                let entry = GrantEntry {
                    kind: canonical,
                    scope: GrantScope::All,
                    source: GrantSource::Live,
                    granted_at_unix_ms: now_ms,
                    expires_at,
                    expires_at_unix_ms,
                };
                let status = entry.to_status(now);
                self.entries.push(entry);
                Ok(status)
            }
            GrantScope::Products(new_products) => {
                for entry in &mut self.entries {
                    if entry.kind == canonical && entry.source == GrantSource::Live {
                        if let GrantScope::Products(ref mut existing) = entry.scope {
                            existing.retain(|product| !new_products.contains(product));
                        }
                    }
                }
                self.entries.retain(|entry| {
                    !matches!(&entry.scope, GrantScope::Products(existing) if existing.is_empty())
                });
                let entry = GrantEntry {
                    kind: canonical,
                    scope: GrantScope::Products(new_products),
                    source: GrantSource::Live,
                    granted_at_unix_ms: now_ms,
                    expires_at,
                    expires_at_unix_ms,
                };
                let status = entry.to_status(now);
                self.entries.push(entry);
                Ok(status)
            }
        }
    }

    pub(crate) fn revoke(
        &mut self,
        kind: &str,
        products: Option<&BTreeSet<BrowserProduct>>,
        now: Instant,
    ) -> Result<(usize, bool), String> {
        let canonical = normalize_launch_grant(kind)?;
        let pruned = self.prune_expired(now);
        match products {
            None => {
                let before = self.entries.len();
                self.entries.retain(|entry| entry.kind != canonical);
                Ok((before - self.entries.len(), pruned))
            }
            Some(target_products) => {
                validate_products(target_products)?;
                let has_all = self
                    .entries
                    .iter()
                    .any(|entry| entry.kind == canonical && matches!(entry.scope, GrantScope::All));
                if has_all {
                    let cli = launch_grant_cli_name(canonical);
                    return Err(format!(
                        "cannot revoke specific browser(s) while an 'all' {cli} grant is active; \
                         revoke the 'all' grant first (`cua-driver revoke --grant {cli}`) and \
                         re-grant specific browsers"
                    ));
                }
                let mut removed = 0_usize;
                for entry in &mut self.entries {
                    if entry.kind == canonical {
                        if let GrantScope::Products(ref mut existing) = entry.scope {
                            for product in target_products {
                                if existing.remove(product) {
                                    removed += 1;
                                }
                            }
                        }
                    }
                }
                self.entries.retain(|entry| {
                    !matches!(&entry.scope, GrantScope::Products(existing) if existing.is_empty())
                });
                Ok((removed, pruned))
            }
        }
    }

    pub(crate) fn revoke_all(&mut self, now: Instant) -> (usize, bool) {
        let pruned = self.prune_expired(now);
        let removed = self.entries.len();
        self.entries.clear();
        (removed, pruned)
    }

    pub(crate) fn has_any_active(&self, kind: &str, now: Instant) -> bool {
        self.entries.iter().any(|entry| {
            entry.kind == kind
                && !entry.is_expired(now)
                && match &entry.scope {
                    GrantScope::All => true,
                    GrantScope::Products(set) => !set.is_empty(),
                }
        })
    }

    pub(crate) fn covers_product(
        &self,
        kind: &str,
        product: Option<BrowserProduct>,
        now: Instant,
    ) -> bool {
        self.entries
            .iter()
            .any(|entry| entry.kind == kind && !entry.is_expired(now) && entry.covers(product))
    }

    pub(crate) fn active_launch_grants(&self, now: Instant) -> Vec<String> {
        let mut names = BTreeSet::new();
        for entry in &self.entries {
            if !entry.is_expired(now) && matches!(entry.scope, GrantScope::All) {
                names.insert(entry.kind.to_owned());
            }
        }
        names.into_iter().collect()
    }

    pub(crate) fn active_grants(&self, now: Instant) -> Vec<GrantStatus> {
        let mut statuses: Vec<GrantStatus> = self
            .entries
            .iter()
            .filter(|entry| !entry.is_expired(now))
            .map(|entry| entry.to_status(now))
            .collect();
        statuses.sort_by(|a, b| {
            (
                &a.grant,
                &a.scope,
                &a.products,
                a.source,
                a.granted_at_unix_ms,
            )
                .cmp(&(
                    &b.grant,
                    &b.scope,
                    &b.products,
                    b.source,
                    b.granted_at_unix_ms,
                ))
        });
        statuses
    }
}

fn with_grants<R>(f: impl FnOnce(&GrantStore, Instant) -> R) -> R {
    let now = Instant::now();
    let mut table = lock_grants();
    table.grants.prune_expired(now);
    f(&table.grants, now)
}

fn fire_hooks(hooks: Vec<GrantChangeHook>) {
    for hook in hooks {
        hook();
    }
}

/// Register a callback invoked whenever the process's grant store changes.
/// Hooks always run after the grant lock has been released.
/// Dropping the returned guard removes the callback.
pub fn register_scoped_grant_change_hook(
    hook: impl Fn() + Send + Sync + 'static,
) -> HookRegistration {
    register_grant_change_hook(hook)
}

/// Validate and canonicalize one trusted launch grant flag value.
pub fn normalize_launch_grant(grant: &str) -> Result<&'static str, String> {
    match grant.trim() {
        "existing-profile" | "existing_profile" => Ok("existing_profile"),
        "" => Err("launch grant cannot be empty".to_owned()),
        other => Err(format!("unknown launch grant '{other}'")),
    }
}

/// Format a canonical launch grant name as its CLI `--grant` value.
pub fn launch_grant_cli_name(grant: &str) -> &str {
    match grant {
        "existing_profile" => "existing-profile",
        other => other,
    }
}

/// Install startup launcher grants before the action runtime is created, and
/// before anything reads the process policy.
///
/// These grants are process-local trusted configuration. They are never read
/// from environment variables or accepted from tool arguments, and this
/// function may be called only once per process.
pub fn configure_launch_grants(grants: &[String]) -> Result<(), String> {
    for grant in grants {
        normalize_launch_grant(grant)?;
    }

    let now_ms = now_unix_ms();
    let hooks = {
        let mut table = lock_grants();
        let changed = table.grants.configure_startup(grants, now_ms)?;
        if changed {
            table.grant_change_hooks()
        } else {
            Vec::new()
        }
    };
    fire_hooks(hooks);
    Ok(())
}

/// Upsert an in-memory live grant after trusted human confirmation.
///
/// Fires registered grant-change hooks after releasing the grant lock.
pub fn grant_live_authorization(
    kind: &str,
    scope: GrantScope,
    ttl: Option<Duration>,
) -> Result<GrantStatus, String> {
    let now = Instant::now();
    let now_ms = now_unix_ms();
    let (status, hooks) = {
        let mut table = lock_grants();
        let status = table.grants.grant_live(kind, scope, ttl, now, now_ms)?;
        (status, table.grant_change_hooks())
    };
    fire_hooks(hooks);
    Ok(status)
}

/// Whether any unexpired grant (of any scope) is active for `kind`.
pub fn has_any_active_grant(kind: &str) -> bool {
    let Ok(canonical) = normalize_launch_grant(kind) else {
        return false;
    };
    with_grants(|store, now| store.has_any_active(canonical, now))
}

/// Whether an unexpired grant for `kind` covers `product`.
///
/// `None` matches only `GrantScope::All` so callers without a verified
/// browser product fail closed against scoped grants.
pub fn grant_covers_product(kind: &str, product: Option<BrowserProduct>) -> bool {
    let Ok(canonical) = normalize_launch_grant(kind) else {
        return false;
    };
    with_grants(|store, now| store.covers_product(canonical, product, now))
}

/// Revoke an active grant in whole (`products == None`) or for specific
/// browsers (`products == Some(...)`).
///
/// Revoking specific browsers while an `all` grant is active returns an error
/// instead of synthesizing a negation set.
pub fn revoke_grant(
    kind: &str,
    products: Option<&BTreeSet<BrowserProduct>>,
) -> Result<usize, String> {
    let now = Instant::now();
    let (removed, hooks) = {
        let mut table = lock_grants();
        let (removed, pruned) = table.grants.revoke(kind, products, now)?;
        let hooks = if removed > 0 || pruned {
            table.grant_change_hooks()
        } else {
            Vec::new()
        };
        (removed, hooks)
    };
    fire_hooks(hooks);
    Ok(removed)
}

/// Revoke every active grant (both startup and live). Preserves single-init
/// protection for [`configure_launch_grants`].
pub fn revoke_all_grants() -> usize {
    let now = Instant::now();
    let (removed, hooks) = {
        let mut table = lock_grants();
        let (removed, pruned) = table.grants.revoke_all(now);
        let hooks = if removed > 0 || pruned {
            table.grant_change_hooks()
        } else {
            Vec::new()
        };
        (removed, hooks)
    };
    fire_hooks(hooks);
    removed
}

/// Backward-compatible check: `true` only when an unexpired `GrantScope::All`
/// grant is active for `grant`.
pub fn launch_grant_enabled(grant: &str) -> bool {
    grant_covers_product(grant, None)
}

/// Canonical names of every grant with an active unexpired `GrantScope::All`
/// entry in this process (backward-compatible `launch_grants` status field).
pub fn active_launch_grants() -> Vec<String> {
    with_grants(|store, now| store.active_launch_grants(now))
}

/// Detailed summaries of every active unexpired grant in this process.
pub fn active_grants() -> Vec<GrantStatus> {
    with_grants(|store, now| store.active_grants(now))
}

/// Extract `active_grants` from an `authorization_status` JSON payload.
/// Returns `None` when the field is absent or malformed (for example, from an
/// older daemon).
pub fn active_grants_from_status(status: &Value) -> Option<Vec<GrantStatus>> {
    let raw = status.get("active_grants")?;
    if !raw.is_array() {
        return None;
    }
    serde_json::from_value(raw.clone()).ok()
}

/// Extract canonical active launch grants from an `authorization_status` JSON
/// payload. Returns `None` when the field is absent or malformed (for example,
/// from an older daemon) so callers can fail closed.
pub fn launch_grants_from_status(status: &Value) -> Option<BTreeSet<String>> {
    let entries = status.get("launch_grants")?.as_array()?;
    let mut grants = BTreeSet::new();
    for entry in entries {
        let raw = entry.as_str()?;
        if let Ok(canonical) = normalize_launch_grant(raw) {
            grants.insert(canonical.to_owned());
        }
    }
    Some(grants)
}

#[cfg(test)]
pub(crate) struct TestGrantRegistry {
    store: Mutex<GrantStore>,
    hooks: Mutex<Vec<std::sync::Weak<dyn Fn() + Send + Sync>>>,
}

#[cfg(test)]
pub(crate) struct TestGrantHookGuard {
    _hook: Arc<dyn Fn() + Send + Sync>,
}

#[cfg(test)]
impl TestGrantRegistry {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            store: Mutex::new(GrantStore::default()),
            hooks: Mutex::new(Vec::new()),
        })
    }

    pub(crate) fn register_hook(
        &self,
        hook: impl Fn() + Send + Sync + 'static,
    ) -> TestGrantHookGuard {
        let hook: Arc<dyn Fn() + Send + Sync> = Arc::new(hook);
        self.hooks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(Arc::downgrade(&hook));
        TestGrantHookGuard { _hook: hook }
    }

    fn fire_hooks(&self) {
        let live: Vec<Arc<dyn Fn() + Send + Sync>> = {
            let mut hooks = self.hooks.lock().unwrap_or_else(|e| e.into_inner());
            let mut live = Vec::with_capacity(hooks.len());
            hooks.retain(|weak| match weak.upgrade() {
                Some(strong) => {
                    live.push(strong);
                    true
                }
                None => false,
            });
            live
        };
        for hook in live {
            hook();
        }
    }

    pub(crate) fn grant_live(
        &self,
        kind: &str,
        scope: GrantScope,
        ttl: Option<Duration>,
    ) -> Result<GrantStatus, String> {
        let now = Instant::now();
        let now_ms = now_unix_ms();
        let status = {
            let mut store = self.store.lock().unwrap_or_else(|e| e.into_inner());
            store.grant_live(kind, scope, ttl, now, now_ms)?
        };
        self.fire_hooks();
        Ok(status)
    }

    /// Let the next lookup discover expiry, without firing revocation hooks.
    pub(crate) fn expire_only_grant(&self) {
        let mut store = self.store.lock().unwrap_or_else(|e| e.into_inner());
        let [grant] = store.entries.as_mut_slice() else {
            panic!("expected exactly one grant");
        };
        grant.expires_at = Some(Instant::now());
    }

    pub(crate) fn revoke(
        &self,
        kind: &str,
        products: Option<&BTreeSet<BrowserProduct>>,
    ) -> Result<usize, String> {
        let now = Instant::now();
        let (removed, pruned) = {
            let mut store = self.store.lock().unwrap_or_else(|e| e.into_inner());
            store.revoke(kind, products, now)?
        };
        if removed > 0 || pruned {
            self.fire_hooks();
        }
        Ok(removed)
    }

    pub(crate) fn has_any_active(&self, kind: &str) -> bool {
        let Ok(canonical) = normalize_launch_grant(kind) else {
            return false;
        };
        let now = Instant::now();
        let mut store = self.store.lock().unwrap_or_else(|e| e.into_inner());
        store.prune_expired(now);
        store.has_any_active(canonical, now)
    }

    pub(crate) fn covers_product(&self, kind: &str, product: Option<BrowserProduct>) -> bool {
        let Ok(canonical) = normalize_launch_grant(kind) else {
            return false;
        };
        let now = Instant::now();
        let mut store = self.store.lock().unwrap_or_else(|e| e.into_inner());
        store.prune_expired(now);
        store.covers_product(canonical, product, now)
    }
}
