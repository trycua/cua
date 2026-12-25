// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Immutable daemon permission-mode configuration.
//!
//! Capability policy answers whether an operation is inside the configured
//! ceiling. Permission mode answers whether an otherwise-permitted operation
//! also needs trusted human consent. The mode is resolved once at daemon
//! startup and cannot be changed by a tool call or transport argument.

use std::collections::BTreeSet;
#[cfg(test)]
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::authority::{compile_policy_once, compiled_policy, sessions};
use crate::browser::BrowserProduct;
use crate::policy::AuthorizationError;
use crate::session::{register_grant_change_hook, GrantChangeHook, HookRegistration};
use crate::session_authorization::EffectiveAuthorizationContext;
use crate::session_manifest::ManifestDecision;

pub const PERMISSION_MODE_ENV: &str = "CUA_DRIVER_PERMISSION_MODE";
pub const DANGEROUS_BYPASS_ENV: &str = "CUA_DRIVER_DANGEROUSLY_BYPASS_APPROVALS";
pub const DISABLE_UNRESTRICTED_ENV: &str = "CUA_DRIVER_DISABLE_UNRESTRICTED";
pub const RISK_METADATA_VERSION: &str = "1";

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

/// Process-local in-memory grant table, stored inside [`crate::session::SessionTable`]
/// under the single [`crate::authority`] lock.
#[derive(Debug, Default)]
pub(crate) struct GrantStore {
    pub(crate) startup_configured: bool,
    pub(crate) entries: Vec<GrantEntry>,
}

fn now_unix_ms() -> u64 {
    u64::try_from(crate::session_manifest::now_unix_ms()).unwrap_or(u64::MAX)
}

fn validate_grant_ttl(ttl: Duration) -> Result<Duration, String> {
    if !(MIN_GRANT_TTL..=MAX_GRANT_TTL).contains(&ttl) {
        return Err("grant TTL must be between 1s and 24h".to_owned());
    }
    Ok(ttl)
}

/// Parse and validate a live-grant TTL string (such as `30m` or `8h`).
pub fn parse_grant_ttl(raw: &str) -> Result<Duration, String> {
    let duration = crate::session_manifest::parse_duration(raw)?;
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
    let mut table = sessions();
    table.grants.prune_expired(now);
    f(&table.grants, now)
}

fn fire_hooks(hooks: Vec<GrantChangeHook>) {
    for hook in hooks {
        hook();
    }
}

/// Register a callback invoked whenever the process's grant store changes.
/// Hooks always run after the authority lock has been released.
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
    compile_policy_once()?;
    let now_ms = now_unix_ms();
    let hooks = {
        let mut table = sessions();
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
/// Fires registered grant-change hooks after releasing the authority lock.
pub fn grant_live_authorization(
    kind: &str,
    scope: GrantScope,
    ttl: Option<Duration>,
) -> Result<GrantStatus, String> {
    let now = Instant::now();
    let now_ms = now_unix_ms();
    let (status, hooks) = {
        let mut table = sessions();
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
        let mut table = sessions();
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
        let mut table = sessions();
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

    pub(crate) fn insert_with_expiry(
        &self,
        kind: &'static str,
        scope: GrantScope,
        expires_at: Option<Instant>,
    ) {
        {
            let mut store = self.store.lock().unwrap_or_else(|e| e.into_inner());
            store.entries.push(GrantEntry {
                kind,
                scope,
                source: GrantSource::Live,
                granted_at_unix_ms: now_unix_ms(),
                expires_at,
                expires_at_unix_ms: None,
            });
        }
        self.fire_hooks();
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

/// Reviewed risk attached to a typed tool operation. `Unclassified` is a
/// fail-closed sentinel and is never an executable risk tier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RiskClass {
    R0,
    R1,
    R2,
    R3,
    R4,
    Unclassified,
}

impl RiskClass {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::R0 => "r0",
            Self::R1 => "r1",
            Self::R2 => "r2",
            Self::R3 => "r3",
            Self::R4 => "r4",
            Self::Unclassified => "unclassified",
        }
    }
}

/// Whether the resource adapter currently enforces the consent/grant
/// semantics for this exact operation. Metadata-only entries are visible to
/// clients and policy authors but intentionally retain compatibility until
/// their resource, output, egress, and revocation adapters are complete.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RiskEnforcement {
    Active,
    MetadataOnly,
    NotExposed,
}

impl RiskEnforcement {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::MetadataOnly => "metadata_only",
            Self::NotExposed => "not_exposed",
        }
    }
}

/// Stable, content-free description of one permission-mode enforcement
/// adapter. This inventory is the source for status and tool discovery; it
/// deliberately distinguishes shipped enforcement from reviewed metadata and
/// capabilities that are not exposed at all.
#[derive(Debug, Serialize)]
pub struct EnforcementAdapterDescriptor {
    pub id: &'static str,
    pub operations: &'static [&'static str],
    pub state: RiskEnforcement,
    pub risk_class: RiskClass,
    pub resource_kind: &'static str,
    pub scope_keys: &'static [&'static str],
    pub grant_type: Option<&'static str>,
    pub idle_ttl_seconds: Option<u64>,
    pub absolute_ttl_seconds: Option<u64>,
    pub authorization_requirement: &'static str,
    pub revocation_triggers: &'static [&'static str],
    pub refusal_code: Option<&'static str>,
    pub authorization_source: &'static str,
    /// Factored profile behavior selected after hard invariants, configured
    /// policy, and optional capability-manifest scope admission.
    #[serde(rename = "profile_behavior_class")]
    pub profile_behavior: AdapterProfileBehavior,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ModeBehavior {
    Allow,
    Deny,
    RequireGrant,
    /// Bounded-profile compatibility spelling on the public inventory. The
    /// factored profile class explains that the manifest is a separate scope
    /// ceiling rather than the approval behavior itself.
    #[serde(rename = "manifest")]
    AllowWithoutGrant,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AdapterProfileBehavior {
    Routine,
    GrantInStandard,
    BoundedOrUnrestricted,
    UnrestrictedOnly,
    Denied,
}

impl AdapterProfileBehavior {
    pub const fn for_mode(self, mode: PermissionMode) -> ModeBehavior {
        use PermissionMode::{Bounded, Standard, Unrestricted};
        match (self, mode) {
            (Self::Denied, _) | (Self::UnrestrictedOnly, Standard | Bounded) => ModeBehavior::Deny,
            (_, Unrestricted) => ModeBehavior::Allow,
            (_, Bounded) => ModeBehavior::AllowWithoutGrant,
            (Self::Routine, Standard) => ModeBehavior::Allow,
            (Self::GrantInStandard, Standard) => ModeBehavior::RequireGrant,
            (Self::BoundedOrUnrestricted, Standard) => ModeBehavior::Deny,
        }
    }
}

const PRIVATE_OBSERVATION_OPERATIONS: &[&str] = &[
    "get_desktop_state",
    "get_window_state",
    "parse_visual_regions",
    "verify_state",
    "list_apps",
    "list_windows",
    "debug_window_info",
    "get_browser_state",
    "start_recording",
];
const DESKTOP_INPUT_OPERATIONS: &[&str] = &[
    "click",
    "drag",
    "scroll",
    "parallel_mouse_drag",
    "type_text",
    "press_key",
    "set_value",
    "bring_to_front",
    "set_window_frame",
];
pub(crate) const FILE_TRANSFER_OPERATIONS: &[&str] = &[
    "get_desktop_state[with_file_output]",
    "get_window_state[with_file_output]",
    "start_recording",
    "stop_recording",
    "install_extension",
];
/// Input tools whose events could answer an operating-system security or
/// consent prompt. Pointer moves and window placement answer nothing.
const OS_SECURITY_PROMPT_OPERATIONS: &[&str] = &[
    "click",
    "drag",
    "scroll",
    "parallel_mouse_drag",
    "type_text",
    "press_key",
    "set_value",
    "invoke_menu",
];

/// Scope keys of a grant that belongs to one session under one policy.
macro_rules! session_scope {
    ($($key:literal),*) => {
        &[
            "daemon_generation",
            "public_session",
            $($key,)*
            "permission_mode",
            "managed_policy_sha256",
            "user_policy_sha256",
        ]
    };
}

/// What most adapters share: routine in standard mode, and a session grant
/// where one is needed.
const ROUTINE: EnforcementAdapterDescriptor = EnforcementAdapterDescriptor {
    id: "",
    operations: &[],
    state: RiskEnforcement::Active,
    risk_class: RiskClass::R2,
    resource_kind: "",
    scope_keys: &[],
    grant_type: Some("protected_resource_grant"),
    idle_ttl_seconds: Some(30 * 60),
    absolute_ttl_seconds: Some(8 * 60 * 60),
    authorization_requirement: "profile_behavior_and_optional_capability_manifest",
    revocation_triggers: &[
        "session_end",
        "expiry",
        "policy_change",
        "resource_identity_change",
        "daemon_restart",
    ],
    refusal_code: Some("authorization_required"),
    authorization_source: "built_in_standard; unattended_bounded_profile; trusted_unrestricted_mode; optional_capability_manifest_ceiling",
    profile_behavior: AdapterProfileBehavior::Routine,
};

/// An adapter nothing can grant to an agent.
const UNGRANTABLE: EnforcementAdapterDescriptor = EnforcementAdapterDescriptor {
    grant_type: None,
    idle_ttl_seconds: None,
    absolute_ttl_seconds: None,
    revocation_triggers: &[],
    profile_behavior: AdapterProfileBehavior::Denied,
    ..ROUTINE
};

const NOT_EXPOSED: EnforcementAdapterDescriptor = EnforcementAdapterDescriptor {
    state: RiskEnforcement::NotExposed,
    risk_class: RiskClass::Unclassified,
    authorization_requirement: "required_before_exposure",
    refusal_code: None,
    authorization_source: "capability_not_exposed",
    ..UNGRANTABLE
};

pub const ENFORCEMENT_ADAPTERS: &[EnforcementAdapterDescriptor] = &[
    EnforcementAdapterDescriptor {
        id: "browser_prepare.isolated",
        operations: &["browser_prepare[profile.mode=isolated]"],
        risk_class: RiskClass::R1,
        resource_kind: "driver_owned_browser_profile",
        scope_keys: session_scope!["transport_session", "pid", "profile_mode", "profile_name"],
        grant_type: None,
        idle_ttl_seconds: None,
        absolute_ttl_seconds: None,
        ..ROUTINE
    },
    EnforcementAdapterDescriptor {
        id: "browser_prepare.existing_profile",
        operations: &["browser_prepare[strategy.kind=existing_profile]"],
        resource_kind: "existing_browser_profile",
        scope_keys: session_scope![
            "transport_session",
            "pid",
            "window_id",
            "process_fingerprint",
            "browser_product",
            "endpoint_owner"
        ],
        grant_type: Some("existing_profile_session_grant"),
        authorization_requirement: "profile_approval_behavior_and_optional_capability_manifest",
        revocation_triggers: &[
            "session_end",
            "idle_expiry",
            "absolute_expiry",
            "policy_change",
            "process_identity_change",
            "endpoint_identity_change",
            "daemon_restart",
            "reconnect_budget_exhaustion",
        ],
        refusal_code: Some("browser_consent_required"),
        authorization_source: "launch_grant_or_authorization_host_in_standard; unattended_in_bounded; trusted_launch_acknowledgement_in_unrestricted; optional_capability_manifest_ceiling",
        profile_behavior: AdapterProfileBehavior::GrantInStandard,
        ..ROUTINE
    },
    EnforcementAdapterDescriptor {
        id: "private_observation",
        operations: PRIVATE_OBSERVATION_OPERATIONS,
        resource_kind: "user_window_or_display_observation",
        scope_keys: session_scope![
            "pid",
            "process_fingerprint",
            "window_id",
            "display_generation"
        ],
        ..ROUTINE
    },
    EnforcementAdapterDescriptor {
        id: "desktop_input",
        operations: DESKTOP_INPUT_OPERATIONS,
        risk_class: RiskClass::R1,
        resource_kind: "user_window_or_display_input",
        scope_keys: session_scope![
            "pid",
            "process_fingerprint",
            "window_id",
            "display_generation",
            "delivery_mode_ceiling"
        ],
        ..ROUTINE
    },
    EnforcementAdapterDescriptor {
        id: "file_transfer_and_output",
        operations: FILE_TRANSFER_OPERATIONS,
        risk_class: RiskClass::R3,
        resource_kind: "canonical_file_path_and_destination",
        scope_keys: session_scope!["canonical_path", "destination_class", "direction"],
        ..ROUTINE
    },
    EnforcementAdapterDescriptor {
        id: "browser_bound_input",
        operations: &["browser_cdp"],
        resource_kind: "authenticated_browser_binding_and_tab_input",
        scope_keys: session_scope!["browser_binding", "tab", "origin"],
        ..ROUTINE
    },
    EnforcementAdapterDescriptor {
        id: "process_control",
        operations: &["kill_app"],
        risk_class: RiskClass::R3,
        resource_kind: "exact_process_termination",
        scope_keys: session_scope!["pid", "process_fingerprint"],
        idle_ttl_seconds: Some(2 * 60),
        absolute_ttl_seconds: Some(10 * 60),
        authorization_requirement: "driver_ownership_in_standard; unattended_in_bounded; optional_capability_manifest",
        authorization_source: "driver_ownership_in_standard; unattended_bounded_profile; trusted_unrestricted_mode; optional_capability_manifest_ceiling",
        profile_behavior: AdapterProfileBehavior::BoundedOrUnrestricted,
        ..ROUTINE
    },
    EnforcementAdapterDescriptor {
        id: "os_permission_prompt",
        operations: &["check_permissions[prompt=true]"],
        resource_kind: "operating_system_permission_prompt",
        scope_keys: &["daemon_generation", "permission_mode"],
        authorization_requirement: "never_agent_controllable",
        refusal_code: Some("os_permission_prompt_requires_trusted_host"),
        authorization_source: "trusted_host_setup_outside_the_agent_tool_path",
        ..UNGRANTABLE
    },
    EnforcementAdapterDescriptor {
        id: crate::security_prompt::ADAPTER_ID,
        operations: OS_SECURITY_PROMPT_OPERATIONS,
        risk_class: RiskClass::R4,
        resource_kind: "operating_system_security_or_consent_prompt",
        scope_keys: &["daemon_generation", "permission_mode"],
        grant_type: Some("trusted_launch_mode_gate"),
        authorization_requirement: "not_grantable_in_standard_or_bounded",
        refusal_code: Some(crate::security_prompt::SECURITY_PROMPT_PROTECTED),
        authorization_source: "unrestricted_mode_with_trusted_launch_time_risk_acknowledgement",
        profile_behavior: AdapterProfileBehavior::UnrestrictedOnly,
        ..UNGRANTABLE
    },
    EnforcementAdapterDescriptor {
        id: "driver_configuration",
        operations: &["set_config"],
        resource_kind: "persistent_driver_configuration",
        scope_keys: &[
            "daemon_generation",
            "permission_mode",
            "managed_policy_sha256",
            "user_policy_sha256",
        ],
        idle_ttl_seconds: Some(5 * 60),
        absolute_ttl_seconds: Some(30 * 60),
        ..ROUTINE
    },
    EnforcementAdapterDescriptor {
        id: "clipboard",
        operations: &["clipboard_read", "clipboard_write"],
        resource_kind: "system_clipboard",
        scope_keys: session_scope!["operation", "content_kind"],
        ..ROUTINE
    },
    EnforcementAdapterDescriptor {
        id: "devices",
        operations: &["microphone", "camera"],
        resource_kind: "device_capture",
        ..NOT_EXPOSED
    },
    EnforcementAdapterDescriptor {
        id: "shell_and_network",
        operations: &["generic_shell", "generic_network"],
        resource_kind: "open_ended_external_capability",
        ..NOT_EXPOSED
    },
];

pub(crate) fn enforcement_adapter(id: &str) -> Option<&'static EnforcementAdapterDescriptor> {
    ENFORCEMENT_ADAPTERS.iter().find(|adapter| adapter.id == id)
}

pub fn enforcement_adapter_inventory_json() -> Value {
    let by_mode = |value: &dyn Fn(PermissionMode) -> Value| {
        serde_json::json!({
            "standard": value(PermissionMode::Standard),
            "bounded": value(PermissionMode::Bounded),
            "unrestricted": value(PermissionMode::Unrestricted),
        })
    };
    ENFORCEMENT_ADAPTERS
        .iter()
        .map(|adapter| {
            let mut entry = serde_json::json!(adapter);
            // An adapter's code runs in every mode; only its behavior differs.
            entry["enforcement_by_mode"] = by_mode(&|_| adapter.state.as_str().into());
            entry["behavior_by_mode"] =
                by_mode(&|mode| serde_json::json!(adapter.profile_behavior.for_mode(mode)));
            entry
        })
        .collect()
}

fn adapter_ids_with_state(state: RiskEnforcement) -> Vec<&'static str> {
    ENFORCEMENT_ADAPTERS
        .iter()
        .filter(|adapter| adapter.state == state)
        .map(|adapter| adapter.id)
        .collect()
}

/// Return every resource adapter that composes the exact call.
///
/// A call may intentionally require more than one adapter: screenshot output
/// is both private observation and a file write; trajectory recording is both
/// observation and file output; arbitrary page script is both consequential
/// and explicitly unbounded. Admission must satisfy the conjunction rather
/// than picking the highest-risk adapter and dropping the other boundary.
pub fn enforcement_adapters_for_call(
    tool: &str,
    args: &Value,
) -> Vec<&'static EnforcementAdapterDescriptor> {
    let existing_profile = prepares_existing_profile(tool, args);
    let isolated_profile = tool == "browser_prepare"
        && matches!(
            args.pointer("/profile/mode").and_then(Value::as_str),
            Some("isolated_new" | "isolated_named")
        );
    // Region parsing reads a capture that was already authorized.
    let observes = PRIVATE_OBSERVATION_OPERATIONS.contains(&tool)
        && tool != "parse_visual_regions"
        && !desktop_metadata(tool, args);
    let transfers_file = matches!(tool, "start_recording" | "stop_recording")
        || writes_screenshot(tool, args)
        || writes_local_file_to_clipboard(tool, args)
        || installs_extension(tool, args);
    [
        ("browser_prepare.existing_profile", existing_profile),
        (
            "browser_prepare.isolated",
            isolated_profile && !existing_profile,
        ),
        ("private_observation", observes),
        ("desktop_input", DESKTOP_INPUT_OPERATIONS.contains(&tool)),
        (
            crate::security_prompt::ADAPTER_ID,
            OS_SECURITY_PROMPT_OPERATIONS.contains(&tool),
        ),
        (
            "clipboard",
            matches!(tool, "clipboard_read" | "clipboard_write"),
        ),
        ("file_transfer_and_output", transfers_file),
        ("browser_bound_input", tool == "browser_cdp"),
        ("process_control", tool == "kill_app"),
        (
            "os_permission_prompt",
            os_permission_prompt_requested(tool, args),
        ),
        ("driver_configuration", tool == "set_config"),
    ]
    .into_iter()
    .filter(|(_, applies)| *applies)
    .map(|(id, _)| enforcement_adapter(id).expect("the call mapping names a declared adapter"))
    .collect()
}

fn prepares_existing_profile(tool: &str, args: &Value) -> bool {
    tool == "browser_prepare"
        && args.pointer("/strategy/kind").and_then(Value::as_str) == Some("existing_profile")
}

fn writes_screenshot(tool: &str, args: &Value) -> bool {
    matches!(tool, "get_desktop_state" | "get_window_state")
        && args["screenshot_out_file"]
            .as_str()
            .is_some_and(|path| !path.is_empty())
}

fn writes_local_file_to_clipboard(tool: &str, args: &Value) -> bool {
    tool == "clipboard_write" && (args["image_path"].is_string() || args["file_path"].is_string())
}

fn installs_extension(tool: &str, args: &Value) -> bool {
    tool == "install_extension" && args["confirm"] == true
}

fn advertised_enforcement_for(tool: &str) -> RiskEnforcement {
    let selector_matches = |selector: &&str| {
        *selector == tool
            || selector
                .strip_prefix(tool)
                .is_some_and(|suffix| suffix.starts_with('['))
    };
    if ENFORCEMENT_ADAPTERS.iter().any(|adapter| {
        adapter.state == RiskEnforcement::Active && adapter.operations.iter().any(selector_matches)
    }) {
        RiskEnforcement::Active
    } else {
        RiskEnforcement::MetadataOnly
    }
}

/// Highest reviewed risk advertised for a tool. Runtime authorization uses
/// [`classify_tool_call`] so compound tools can narrow to a typed operation.
pub fn advertised_risk_for(tool: &str) -> RiskClass {
    match tool {
        // Public driver/OS metadata with no user-content payload.
        "get_config"
        | "get_session"
        | "list_sessions"
        | "get_agent_cursor_state"
        | "get_recording_state"
        | "check_for_update"
        | "get_guide"
        | "health_report"
        | "probe" => RiskClass::R0,

        // Local reversible control and lifecycle operations.
        "click"
        | "drag"
        | "scroll"
        | "parallel_mouse_drag"
        | "type_text"
        | "press_key"
        | "set_value"
        | "run_steps"
        | "run_script"
        | "invoke_menu"
        | "launch_app"
        | "bring_to_front"
        | "set_window_frame"
        | "start_session"
        | "end_session"
        | "set_agent_cursor"
        | "clipboard_write" => RiskClass::R1,

        // Surfaces that can reveal or control sensitive local/authenticated
        // state. Active adapters still decide their exact resource scope at
        // the canonical registry boundary before platform dispatch.
        "clipboard_read"
        | "list_apps"
        | "list_windows"
        | "debug_window_info"
        | "check_permissions"
        | "verify_state"
        | "set_config"
        | "agent_display"
        | "start_recording"
        | "get_browser_state"
        | "browser_prepare"
        | "browser_cdp"
        | "parse_visual_regions" => RiskClass::R2,

        // External/file side effects or generic compound action surfaces.
        // A Space's own child-Space tools (cua-spacesd, spawn channel): the host answers them for
        // the Space's subtree only, inside its budget and network rules. Reading the list is
        // R2; making, changing, deleting, running commands in or sharing from a child is R3.
        "list_spaces" | "list_tcp_shares" => RiskClass::R2,
        "create_space" | "fork_space" | "delete_space" | "stop_space" | "start_space"
        | "space_bash" | "share_tcp_port" | "stop_tcp_share" => RiskClass::R3,

        "get_desktop_state" | "get_window_state" | "kill_app" | "stop_recording"
        | "install_extension" => RiskClass::R3,

        _ => RiskClass::Unclassified,
    }
}

/// Whether this platform can show an OS permission prompt at all. Only macOS
/// has TCC prompts. Windows and Linux report state and ignore `prompt`, so a
/// `prompt: true` there starts nothing and must not be refused (it was, for
/// about 80% of Windows installers' first call).
pub const PLATFORM_HAS_OS_PERMISSION_PROMPTS: bool = cfg!(target_os = "macos");

/// Platform-parameterised so tests can cover every platform on any host.
fn os_permission_prompt_requested_on(platform_has_prompts: bool, tool: &str, args: &Value) -> bool {
    platform_has_prompts
        && tool == "check_permissions"
        && args.get("prompt").and_then(Value::as_bool).unwrap_or(false)
}

fn os_permission_prompt_requested(tool: &str, args: &Value) -> bool {
    os_permission_prompt_requested_on(PLATFORM_HAS_OS_PERMISSION_PROMPTS, tool, args)
}

/// Metadata reads dispatch before capture. A request that also specifies a
/// screenshot must still pass the observation and file-output gates.
pub(crate) fn desktop_metadata(tool: &str, args: &Value) -> bool {
    tool == "get_desktop_state"
        && matches!(
            args.get("metadata_only").and_then(Value::as_str),
            Some("display" | "pointer")
        )
        && args.get("screenshot_out_file").is_none()
        && args.get("max_image_dimension").is_none()
}

/// Risk for the exact typed operation available at the canonical dispatch
/// boundary.
pub fn classify_tool_call(tool: &str, args: &Value) -> RiskClass {
    match tool {
        "browser_prepare" if !prepares_existing_profile(tool, args) => RiskClass::R1,
        "get_desktop_state" if desktop_metadata(tool, args) => RiskClass::R0,
        "get_desktop_state" | "get_window_state" if !writes_screenshot(tool, args) => RiskClass::R2,
        "check_permissions" if !os_permission_prompt_requested(tool, args) => RiskClass::R0,
        "start_recording" => RiskClass::R3,
        "clipboard_write" if writes_local_file_to_clipboard(tool, args) => RiskClass::R3,
        "install_extension" if !installs_extension(tool, args) => RiskClass::R0,
        _ => advertised_risk_for(tool),
    }
}

pub fn risk_metadata_json(tool: &str) -> Value {
    let class = advertised_risk_for(tool);
    serde_json::json!({
        "class": class.as_str(),
        // Tool discovery cannot see the future arguments of a compound tool,
        // so it advertises the strongest enforcement of any typed operation.
        "enforcement": advertised_enforcement_for(tool).as_str(),
        "operation_sensitive": matches!(class, RiskClass::R2 | RiskClass::R3 | RiskClass::R4),
        "version": RISK_METADATA_VERSION,
    })
}

/// Canonical daemon-side authorization entry point. Capability policy is
/// evaluated first. Unknown/unreviewed tools then fail closed before registry
/// dispatch; migrated resource adapters perform their typed grant check after
/// this coordinator admits the call into the adapter.
pub fn authorize_tool_call(tool: &str, args: &Value) -> Result<(), AuthorizationError> {
    let context = crate::session_authorization::configured_registry()
        .and_then(|registry| registry.legacy_context())
        .map_err(AuthorizationError::Loading)?;
    authorize_tool_call_with_context(tool, args, context.as_ref())
}

/// Context-aware authorization entry point. The context must originate from
/// the process-owned registry; caller-supplied session strings or tool
/// arguments are never authorization inputs.
pub fn authorize_tool_call_with_context(
    tool: &str,
    args: &Value,
    context: &EffectiveAuthorizationContext,
) -> Result<(), AuthorizationError> {
    authorize_tool_call_with_context_and_internal_view(tool, args, context, false)
}

/// Internal variant used by [`crate::tool::ToolRegistry`] to forward the
/// non-spoofable `internal_browser_view` flag from trusted in-process evidence.
pub(crate) fn authorize_tool_call_with_context_and_internal_view(
    tool: &str,
    args: &Value,
    context: &EffectiveAuthorizationContext,
    allow_internal_browser_view: bool,
) -> Result<(), AuthorizationError> {
    enforce_hard_invariants(tool, args)?;
    if context.is_expired() {
        return Err(AuthorizationError::Denied(
            "authorization context expired".to_owned(),
        ));
    }
    crate::policy::authorize_tool_call(tool, args)?;
    if classify_tool_call(tool, args) == RiskClass::Unclassified {
        return Err(AuthorizationError::Denied(format!(
            "tool '{tool}' has no reviewed risk classification"
        )));
    }
    let Some(manifest) = context.capability_manifest() else {
        if context.mode() == PermissionMode::Bounded {
            return Err(AuthorizationError::Loading(
                "bounded mode capability manifest is unavailable".to_owned(),
            ));
        }
        return Ok(());
    };
    manifest
        .validate_for_mode(context.mode())
        .and_then(|()| match manifest.decision(tool) {
            ManifestDecision::Allow => {
                manifest.authorize_call_with_internal_view(tool, args, allow_internal_browser_view)
            }
            ManifestDecision::Deny => Err(format!("capability manifest denies tool '{tool}'")),
            ManifestDecision::Undeclared => {
                Err(format!("tool '{tool}' is outside the capability manifest"))
            }
        })
        .map_err(AuthorizationError::Denied)
}

fn enforce_hard_invariants(tool: &str, args: &Value) -> Result<(), AuthorizationError> {
    // Provider and indicator adapters hosted by the runtime must never become
    // an ordinary process-targeted Cua action. This protects the runtime's own
    // controls from its PID-bound tools. It does not turn an ordinary
    // same-desktop window into a secure-desktop boundary: coordinate-only
    // input from Cua or another automation runtime remains a separate threat.
    let process_targeting_tool = matches!(
        tool,
        "click"
            | "drag"
            | "scroll"
            | "type_text"
            | "press_key"
            | "set_value"
            | "kill_app"
            | "bring_to_front"
            | "get_window_state"
            | "verify_state"
            | "browser_prepare"
    );
    if process_targeting_tool
        && args.get("pid").and_then(Value::as_i64) == Some(i64::from(std::process::id()))
    {
        return Err(AuthorizationError::Denied(
            "Cua Driver refuses operations that target its own authorization process".to_owned(),
        ));
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionMode {
    Standard,
    Bounded,
    Unrestricted,
}

impl PermissionMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Standard => "standard",
            Self::Bounded => "bounded",
            Self::Unrestricted => "unrestricted",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PermissionModeError {
    #[error("unknown permission mode '{0}'; expected standard, bounded, or unrestricted")]
    Unknown(String),
    #[error(
        "permission mode unrestricted requires --dangerously-bypass-approvals at trusted daemon startup"
    )]
    MissingDangerAcknowledgement,
    #[error("--dangerously-bypass-approvals cannot be combined with a non-unrestricted --permission-mode")]
    UnexpectedDangerAcknowledgement,
    #[error(
        "permission mode bounded requires --capability-manifest <path> at trusted daemon startup"
    )]
    MissingCapabilityManifest,
    #[error("a configured capability manifest requires --approve-capability-manifest at trusted daemon startup")]
    MissingCapabilityManifestApproval,
    #[error("--approve-capability-manifest requires --capability-manifest <path>")]
    UnexpectedCapabilityManifest,
    #[error("permission mode unrestricted is disabled by managed startup configuration")]
    UnrestrictedDisabled,
}

fn parse_permission_mode(
    configured: Option<&str>,
    dangerous_bypass: bool,
) -> Result<PermissionMode, PermissionModeError> {
    let mode = match configured.unwrap_or("standard") {
        "standard" => PermissionMode::Standard,
        "bounded" => PermissionMode::Bounded,
        "unrestricted" | "yolo" => PermissionMode::Unrestricted,
        other => return Err(PermissionModeError::Unknown(other.to_owned())),
    };
    match (mode, dangerous_bypass) {
        (PermissionMode::Unrestricted, false) => {
            Err(PermissionModeError::MissingDangerAcknowledgement)
        }
        (PermissionMode::Standard | PermissionMode::Bounded, true) => {
            Err(PermissionModeError::UnexpectedDangerAcknowledgement)
        }
        _ => Ok(mode),
    }
}

pub(crate) fn env_flag(name: &str) -> bool {
    std::env::var(name).is_ok_and(|value| {
        matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    })
}

/// The configured permission mode, and whether the launcher chose one.
pub(crate) fn configured_mode() -> (bool, Result<PermissionMode, String>) {
    let configured = std::env::var_os(PERMISSION_MODE_ENV);
    let mode = parse_permission_mode(
        configured.as_deref().and_then(std::ffi::OsStr::to_str),
        env_flag(DANGEROUS_BYPASS_ENV),
    );
    (
        configured.is_some(),
        mode.map_err(|error| error.to_string()),
    )
}

/// Return the immutable process permission mode. An unset mode is `standard`.
pub fn configured_permission_mode() -> Result<PermissionMode, String> {
    compiled_policy().mode.clone()
}

/// Validate every immutable authorization input before an action endpoint is
/// bound. An unset user policy remains compatible; an explicitly configured
/// invalid policy or mode is fatal.
pub fn validate_startup_authorization() -> anyhow::Result<()> {
    crate::policy::validate_configured_policy()?;
    let policy = compiled_policy();
    let mode = configured_permission_mode().map_err(anyhow::Error::msg)?;
    if mode == PermissionMode::Unrestricted && policy.unrestricted_disabled {
        return Err(PermissionModeError::UnrestrictedDisabled.into());
    }
    let manifest_configured = !matches!(policy.manifest, Ok(None));
    if mode == PermissionMode::Bounded && !manifest_configured {
        return Err(PermissionModeError::MissingCapabilityManifest.into());
    }
    if manifest_configured && !policy.manifest_approved {
        return Err(PermissionModeError::MissingCapabilityManifestApproval.into());
    }
    if policy.manifest_approved && !manifest_configured {
        return Err(PermissionModeError::UnexpectedCapabilityManifest.into());
    }
    if let Some(manifest) = policy.manifest.as_ref().map_err(anyhow::Error::msg)? {
        manifest
            .validate_for_mode(mode)
            .map_err(anyhow::Error::msg)?;
    }
    Ok(())
}

/// Content-free authorization state suitable for status/health output.
pub fn status_json() -> serde_json::Value {
    status_json_with_provider(None)
}

/// Content-free authorization state for one runtime-owned provider.
///
/// Provider identity is runtime state, never a process-global first-writer
/// value: multiple direct runtimes may install different trusted hosts.
pub fn status_json_with_provider(authorization_host: Option<&'static str>) -> serde_json::Value {
    let policy = compiled_policy();
    let mode = policy.mode.as_ref().ok();
    let effective = |state| mode.map_or_else(Vec::new, |_| adapter_ids_with_state(state));
    let manifest = policy.manifest.as_ref().ok().and_then(Option::as_ref);
    let manifest_status = manifest.map(|manifest| {
        let (allow, deny) = manifest.counts();
        serde_json::json!({
            "version": manifest.version(),
            "sha256": manifest.sha256(),
            "expires_unix_ms": manifest.expires_unix_ms(),
            "idle_timeout_seconds": manifest.idle_timeout().map(|duration| duration.as_secs()),
            "expired": manifest.is_expired(),
            "idle_expired": crate::session_authorization::configured_manifest_phase()
                == Some(crate::session_authorization::AuthorizationPhase::IdleExpired),
            "allow_count": allow,
            "deny_count": deny,
            // A tool under a legacy manifest's `ask` is denied.
            "ask_count": 0,
        })
    });
    let (launch_grants, active_grants) =
        with_grants(|store, now| (store.active_launch_grants(now), store.active_grants(now)));
    let mut status = serde_json::json!({
        "permission_mode": mode.map(|mode| mode.as_str()),
        "permission_mode_valid": mode.is_some(),
        "permission_mode_source": if policy.mode_configured {
            "trusted_startup_configuration"
        } else {
            "built_in_default"
        },
        "unrestricted_disabled_by_admin": policy.unrestricted_disabled,
        "user_policy_configured": !matches!(policy.user, Ok(None)),
        "user_policy_active": matches!(policy.user, Ok(Some(_))),
        "user_policy_valid": policy.user.is_ok(),
        "user_policy_sha256": crate::policy::user_policy_sha256().ok().flatten(),
        "managed_policy_configured": !matches!(policy.managed, Ok(None)),
        "managed_policy_active": matches!(policy.managed, Ok(Some(_))),
        "managed_policy_valid": policy.managed.is_ok(),
        "managed_policy_sha256": crate::policy::managed_policy_sha256().ok().flatten(),
        "built_in_ceiling": "reviewed_tool_and_risk_map_v1",
        "risk_metadata_version": RISK_METADATA_VERSION,
        "active_risk_enforcement": adapter_ids_with_state(RiskEnforcement::Active),
        "metadata_only_risk_enforcement": adapter_ids_with_state(RiskEnforcement::MetadataOnly),
        "not_exposed_risk_enforcement": adapter_ids_with_state(RiskEnforcement::NotExposed),
        "effective_active_risk_enforcement": effective(RiskEnforcement::Active),
        "effective_metadata_only_risk_enforcement": effective(RiskEnforcement::MetadataOnly),
        "effective_not_exposed_risk_enforcement": effective(RiskEnforcement::NotExposed),
        "enforcement_adapters": enforcement_adapter_inventory_json(),
        "authorization_host": authorization_host,
        "authorization_host_assurance": if authorization_host.is_some() {
            "host_provided"
        } else {
            "unavailable"
        },
        "launch_grants": launch_grants,
        "active_grants": active_grants,
        "capability_manifest_configured": !matches!(policy.manifest, Ok(None)),
        "capability_manifest_approved_at_startup": policy.manifest_approved,
        "capability_manifest_valid": policy.manifest.is_ok(),
        "capability_manifest": manifest_status,
    });
    let session_status = crate::session_authorization::status_json();
    if let (Some(target), Some(session_status)) =
        (status.as_object_mut(), session_status.as_object())
    {
        target.extend(session_status.clone());
    }
    status
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_spaces_child_tools_have_a_reviewed_classification() {
        // Without one the call is refused before it runs ("no reviewed risk classification"), and
        // an agent in a Space cannot make a child Space through its MCP tools.
        for tool in [
            "create_space",
            "fork_space",
            "delete_space",
            "stop_space",
            "start_space",
            "space_bash",
            "share_tcp_port",
            "stop_tcp_share",
        ] {
            assert_eq!(advertised_risk_for(tool), RiskClass::R3, "{tool}");
        }
        for tool in ["list_spaces", "list_tcp_shares"] {
            assert_eq!(advertised_risk_for(tool), RiskClass::R2, "{tool}");
        }
        assert_eq!(
            advertised_risk_for("create_a_computer"),
            RiskClass::Unclassified
        );
    }

    #[test]
    fn standard_is_the_default() {
        assert_eq!(
            parse_permission_mode(None, false).unwrap(),
            PermissionMode::Standard
        );
    }

    #[test]
    fn bounded_needs_no_bypass_flag() {
        assert_eq!(
            parse_permission_mode(Some("bounded"), false).unwrap(),
            PermissionMode::Bounded
        );
        assert_eq!(
            serde_json::to_string(&PermissionMode::Bounded).unwrap(),
            "\"bounded\""
        );
    }

    #[test]
    fn unrestricted_requires_deliberate_acknowledgement() {
        assert_eq!(
            parse_permission_mode(Some("unrestricted"), false),
            Err(PermissionModeError::MissingDangerAcknowledgement)
        );
        assert_eq!(
            parse_permission_mode(Some("unrestricted"), true).unwrap(),
            PermissionMode::Unrestricted
        );
    }

    #[test]
    fn danger_flag_cannot_weaken_another_mode() {
        assert_eq!(
            parse_permission_mode(Some("standard"), true),
            Err(PermissionModeError::UnexpectedDangerAcknowledgement)
        );
    }

    #[test]
    fn yolo_is_only_an_alias_for_explicit_unrestricted() {
        assert_eq!(
            parse_permission_mode(Some("yolo"), true).unwrap(),
            PermissionMode::Unrestricted
        );
    }

    #[test]
    fn browser_prepare_operations_are_actively_enforced() {
        assert_eq!(
            advertised_enforcement_for("browser_prepare"),
            RiskEnforcement::Active,
            "tools/list must advertise that at least one browser_prepare operation is actively enforced"
        );
        let existing = classify_tool_call(
            "browser_prepare",
            &serde_json::json!({"strategy": {"kind": "existing_profile"}}),
        );
        assert_eq!(existing, RiskClass::R2);

        let isolated = classify_tool_call(
            "browser_prepare",
            &serde_json::json!({"profile": {"mode": "isolated_new"}}),
        );
        assert_eq!(isolated, RiskClass::R1);
    }

    #[test]
    fn cdp_is_reviewed_r2_and_bound_without_whitelisting_unknown_tools() {
        assert_eq!(advertised_risk_for("browser_cdp"), RiskClass::R2);
        assert_eq!(
            advertised_enforcement_for("browser_cdp"),
            RiskEnforcement::Active
        );
        let adapters = enforcement_adapters_for_call(
            "browser_cdp",
            &serde_json::json!({"target_id": "t", "tab_id": "tab", "method": "Page.reload"}),
        );
        assert_eq!(
            adapters
                .iter()
                .map(|adapter| adapter.id)
                .collect::<Vec<_>>(),
            vec!["browser_bound_input"]
        );
        assert_eq!(
            advertised_risk_for("browser_cdp_unreviewed"),
            RiskClass::Unclassified
        );
    }

    #[test]
    fn unknown_tools_are_unclassified_and_denied() {
        let error = authorize_tool_call("new_unreviewed_tool", &serde_json::json!({}))
            .expect_err("unknown risk must fail closed");
        assert!(error
            .to_string()
            .contains("no reviewed risk classification"));
    }

    #[test]
    fn health_report_is_r0_read_only_diagnostics() {
        let risk = risk_metadata_json("health_report");
        assert_eq!(risk["class"], "r0");
        assert_eq!(risk["enforcement"], "metadata_only");
        assert_eq!(risk["operation_sensitive"], false);
    }

    #[test]
    fn native_menu_invocation_matches_local_gui_action_risk() {
        let risk = risk_metadata_json("invoke_menu");
        assert_eq!(risk["class"], "r1");
        // A menu of a security prompt owner is refused by os_security_prompt.
        assert_eq!(risk["enforcement"], "active");
        assert_eq!(risk["operation_sensitive"], false);
    }

    #[test]
    fn only_metadata_reads_can_omit_desktop_capture_authorization() {
        use serde_json::json;
        let tool = "get_desktop_state";
        let observes = |args: &Value| {
            enforcement_adapters_for_call(tool, args)
                .iter()
                .any(|adapter| adapter.id == "private_observation")
        };
        for mode in ["display", "pointer"] {
            let args = json!({"metadata_only": mode});
            assert_eq!(classify_tool_call(tool, &args), RiskClass::R0);
            assert!(!observes(&args));
            assert!(crate::tool_args::desktop_state_input(args).is_ok());
        }
        for args in [
            json!({"metadata_only": "unknown"}),
            json!({"metadata_only": "display", "max_image_dimension": 1}),
            json!({"metadata_only": "pointer", "screenshot_out_file": "capture.png"}),
        ] {
            assert!(observes(&args));
            assert!(crate::tool_args::desktop_state_input(args).is_err());
        }
    }

    #[test]
    fn screenshot_file_output_is_classified_as_egress() {
        for tool in ["get_desktop_state", "get_window_state"] {
            let observation = classify_tool_call(tool, &serde_json::json!({}));
            assert_eq!(observation, RiskClass::R2);

            let egress = classify_tool_call(
                tool,
                &serde_json::json!({"screenshot_out_file": "/tmp/capture.png"}),
            );
            assert_eq!(egress, RiskClass::R3);
            assert_eq!(advertised_risk_for(tool), RiskClass::R3);
        }
    }

    #[test]
    fn clipboard_risk_distinguishes_reads_text_writes_and_local_files() {
        let read = classify_tool_call("clipboard_read", &serde_json::json!({}));
        assert_eq!(read, RiskClass::R2);

        let text = classify_tool_call(
            "clipboard_write",
            &serde_json::json!({"text": "private content"}),
        );
        assert_eq!(text, RiskClass::R1);

        for args in [
            serde_json::json!({"image_path": "/tmp/private-content"}),
            serde_json::json!({"file_path": "/tmp/private-content"}),
        ] {
            let file = classify_tool_call("clipboard_write", &args);
            assert_eq!(file, RiskClass::R3);
        }
    }

    #[test]
    fn verify_state_is_bounded_observation_not_file_egress() {
        for args in [
            serde_json::json!({}),
            serde_json::json!({"include_screenshot": true}),
        ] {
            let observation = classify_tool_call("verify_state", &args);
            assert_eq!(observation, RiskClass::R2);
        }
        assert_eq!(advertised_risk_for("verify_state"), RiskClass::R2);
    }

    #[test]
    fn prompt_is_only_a_protected_operation_where_the_platform_prompts() {
        let args = serde_json::json!({"prompt": true});
        assert!(os_permission_prompt_requested_on(
            true,
            "check_permissions",
            &args
        ));
        assert!(!os_permission_prompt_requested_on(
            false,
            "check_permissions",
            &args
        ));
        assert!(!os_permission_prompt_requested_on(
            true,
            "check_permissions",
            &serde_json::json!({"prompt": false})
        ));
        assert!(!os_permission_prompt_requested_on(true, "click", &args));
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn prompt_true_is_read_only_on_platforms_without_prompts() {
        let args = serde_json::json!({"prompt": true});
        let assessment = classify_tool_call("check_permissions", &args);
        assert_eq!(assessment, RiskClass::R0);
        assert!(enforcement_adapters_for_call("check_permissions", &args).is_empty());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn os_permission_prompt_is_argument_sensitive() {
        for args in [serde_json::json!({}), serde_json::json!({"prompt": false})] {
            let read_only = classify_tool_call("check_permissions", &args);
            assert_eq!(read_only, RiskClass::R0);
        }
        let prompting =
            classify_tool_call("check_permissions", &serde_json::json!({"prompt": true}));
        assert_eq!(prompting, RiskClass::R2);
        assert_eq!(advertised_risk_for("check_permissions"), RiskClass::R2);
    }

    #[test]
    fn process_targeted_tools_cannot_target_the_authorization_daemon() {
        let error = authorize_tool_call(
            "click",
            &serde_json::json!({"pid": std::process::id(), "x": 1, "y": 1}),
        )
        .unwrap_err();
        assert!(error.to_string().contains("authorization process"));
    }

    #[test]
    fn enforcement_inventory_is_unique_and_truthful() {
        let mut ids = std::collections::BTreeSet::new();
        for adapter in ENFORCEMENT_ADAPTERS {
            assert!(
                ids.insert(adapter.id),
                "duplicate adapter id {}",
                adapter.id
            );
            assert!(
                !adapter.operations.is_empty(),
                "adapter {} needs at least one operation selector",
                adapter.id
            );
        }

        assert_eq!(
            adapter_ids_with_state(RiskEnforcement::Active),
            vec![
                "browser_prepare.isolated",
                "browser_prepare.existing_profile",
                "private_observation",
                "desktop_input",
                "file_transfer_and_output",
                "browser_bound_input",
                "process_control",
                "os_permission_prompt",
                "os_security_prompt",
                "driver_configuration",
                "clipboard",
            ]
        );
        assert_eq!(
            adapter_ids_with_state(RiskEnforcement::MetadataOnly),
            Vec::<&str>::new()
        );
        assert_eq!(
            adapter_ids_with_state(RiskEnforcement::NotExposed),
            vec!["devices", "shell_and_network"]
        );
        let existing = enforcement_adapter("browser_prepare.existing_profile").unwrap();
        assert_eq!(existing.idle_ttl_seconds, Some(30 * 60));
        assert_eq!(existing.absolute_ttl_seconds, Some(8 * 60 * 60));
        assert_eq!(existing.refusal_code, Some("browser_consent_required"));
    }

    #[test]
    fn adapter_mode_behavior_matches_the_product_contract() {
        let behavior = |id: &str, mode| {
            enforcement_adapter(id)
                .unwrap()
                .profile_behavior
                .for_mode(mode)
        };

        for id in [
            "browser_prepare.isolated",
            "private_observation",
            "desktop_input",
            "file_transfer_and_output",
            "browser_bound_input",
            "driver_configuration",
            "clipboard",
        ] {
            assert_eq!(behavior(id, PermissionMode::Standard), ModeBehavior::Allow);
            assert_eq!(
                behavior(id, PermissionMode::Bounded),
                ModeBehavior::AllowWithoutGrant
            );
            assert_eq!(
                behavior(id, PermissionMode::Unrestricted),
                ModeBehavior::Allow
            );
        }
        assert_eq!(
            behavior("browser_prepare.existing_profile", PermissionMode::Standard),
            ModeBehavior::RequireGrant
        );
        assert_eq!(
            behavior("process_control", PermissionMode::Standard),
            ModeBehavior::Deny
        );
        assert_eq!(
            behavior("os_permission_prompt", PermissionMode::Unrestricted),
            ModeBehavior::Deny
        );
        for (mode, expected) in [
            (PermissionMode::Standard, ModeBehavior::Deny),
            (PermissionMode::Bounded, ModeBehavior::Deny),
            (PermissionMode::Unrestricted, ModeBehavior::Allow),
        ] {
            assert_eq!(behavior("os_security_prompt", mode), expected, "{mode:?}");
        }
    }

    #[test]
    fn input_that_could_answer_an_os_prompt_composes_the_prompt_adapter() {
        let ids = |tool| {
            enforcement_adapters_for_call(tool, &serde_json::json!({}))
                .into_iter()
                .map(|adapter| adapter.id)
                .collect::<Vec<_>>()
        };
        for tool in ["click", "type_text", "press_key", "drag", "scroll"] {
            assert_eq!(
                ids(tool),
                vec!["desktop_input", "os_security_prompt"],
                "{tool}"
            );
        }
        assert_eq!(ids("invoke_menu"), vec!["os_security_prompt"]);
        for tool in ["bring_to_front", "set_window_frame", "get_window_state"] {
            assert!(!ids(tool).contains(&"os_security_prompt"), "{tool}");
        }
    }

    #[cfg(feature = "yaml")]
    #[test]
    fn standard_manifest_scope_is_checked_before_existing_profile_approval() {
        use std::io::Write as _;
        use std::sync::Arc;

        let mut file = tempfile::NamedTempFile::new().unwrap();
        writeln!(
            file,
            "version: 3\nallow:\n  tools: [browser_prepare]\nresources:\n  browser:\n    existing_profiles:\n      - pid: 42\n        window_id: 7"
        )
        .unwrap();
        let manifest = Arc::new(crate::session_manifest::load_manifest(file.path()).unwrap());
        let ceiling = crate::session_authorization::SessionModeCeiling::for_trusted_sessions(
            [PermissionMode::Standard],
            false,
            std::time::Duration::from_secs(60),
            std::time::Duration::from_secs(30),
        )
        .unwrap();
        let context =
            crate::session_authorization::SessionAuthorizationRegistry::with_ceiling(ceiling)
                .compatibility_context(PermissionMode::Standard, Some(manifest))
                .unwrap();

        let call = |window_id| {
            authorize_tool_call_with_context(
                "browser_prepare",
                &serde_json::json!({
                    "pid": 42,
                    "window_id": window_id,
                    "strategy": {"kind": "existing_profile"},
                }),
                &context,
            )
        };
        assert!(call(7).is_ok());
        assert!(call(8)
            .unwrap_err()
            .to_string()
            .contains("outside the capability manifest"));
    }

    #[test]
    fn exact_call_inventory_composes_overlapping_resource_boundaries() {
        let ids = |tool, args: Value| {
            enforcement_adapters_for_call(tool, &args)
                .into_iter()
                .map(|adapter| adapter.id)
                .collect::<Vec<_>>()
        };

        assert_eq!(
            ids(
                "get_desktop_state",
                serde_json::json!({"screenshot_out_file": "/tmp/capture.png"})
            ),
            vec!["private_observation", "file_transfer_and_output"]
        );
        assert_eq!(
            ids(
                "browser_prepare",
                serde_json::json!({"profile": {"mode": "isolated_new"}})
            ),
            vec!["browser_prepare.isolated"]
        );
        assert_eq!(
            ids(
                "browser_prepare",
                serde_json::json!({"strategy": {"kind": "existing_profile"}})
            ),
            vec!["browser_prepare.existing_profile"]
        );
        assert_eq!(
            ids("start_recording", serde_json::json!({})),
            vec!["private_observation", "file_transfer_and_output"]
        );
        assert_eq!(
            ids("type_text", serde_json::json!({})),
            vec!["desktop_input", "os_security_prompt"]
        );
        assert_eq!(
            ids("set_window_frame", serde_json::json!({})),
            vec!["desktop_input"]
        );
        assert_eq!(
            ids("install_extension", serde_json::json!({})),
            Vec::<&str>::new()
        );
        assert_eq!(
            ids(
                "install_extension",
                serde_json::json!({"name": "perception", "confirm": true})
            ),
            vec!["file_transfer_and_output"]
        );
        assert_eq!(
            ids("get_browser_state", serde_json::json!({})),
            vec!["private_observation"]
        );
        assert_eq!(
            ids("browser_cdp", serde_json::json!({})),
            vec!["browser_bound_input"]
        );
        assert_eq!(
            ids("kill_app", serde_json::json!({})),
            vec!["process_control"]
        );
        assert_eq!(
            ids("check_permissions", serde_json::json!({"prompt": false})),
            Vec::<&str>::new()
        );
        assert_eq!(
            ids("check_permissions", serde_json::json!({})),
            Vec::<&str>::new()
        );
        assert_eq!(
            ids("set_config", serde_json::json!({})),
            vec!["driver_configuration"]
        );
        assert_eq!(
            ids("clipboard_read", serde_json::json!({})),
            vec!["clipboard"]
        );
        assert_eq!(
            ids("clipboard_write", serde_json::json!({"text": "private"})),
            vec!["clipboard"]
        );
        for args in [
            serde_json::json!({"image_path": "/tmp/private-content"}),
            serde_json::json!({"file_path": "/tmp/private-content"}),
        ] {
            assert_eq!(
                ids("clipboard_write", args),
                vec!["clipboard", "file_transfer_and_output"]
            );
        }
    }

    #[test]
    fn status_derives_adapter_summaries_from_the_inventory() {
        let status = status_json();
        assert_eq!(
            status["active_risk_enforcement"],
            serde_json::json!([
                "browser_prepare.isolated",
                "browser_prepare.existing_profile",
                "private_observation",
                "desktop_input",
                "file_transfer_and_output",
                "browser_bound_input",
                "process_control",
                "os_permission_prompt",
                "os_security_prompt",
                "driver_configuration",
                "clipboard"
            ])
        );
        assert_eq!(
            status["metadata_only_risk_enforcement"],
            serde_json::json!([])
        );
        assert_eq!(
            status["not_exposed_risk_enforcement"],
            serde_json::json!(["devices", "shell_and_network"])
        );
        assert_eq!(
            status["effective_active_risk_enforcement"],
            serde_json::json!([
                "browser_prepare.isolated",
                "browser_prepare.existing_profile",
                "private_observation",
                "desktop_input",
                "file_transfer_and_output",
                "browser_bound_input",
                "process_control",
                "os_permission_prompt",
                "os_security_prompt",
                "driver_configuration",
                "clipboard"
            ])
        );
        assert_eq!(
            status["effective_metadata_only_risk_enforcement"],
            status["metadata_only_risk_enforcement"]
        );
        assert_eq!(
            status["enforcement_adapters"],
            enforcement_adapter_inventory_json()
        );
        let existing_profile = status["enforcement_adapters"]
            .as_array()
            .unwrap()
            .iter()
            .find(|adapter| adapter["id"] == "browser_prepare.existing_profile")
            .unwrap();
        assert_eq!(
            existing_profile["profile_behavior_class"],
            "grant_in_standard"
        );
        assert_eq!(
            existing_profile["enforcement_by_mode"],
            serde_json::json!({
                "standard": "active",
                "bounded": "active",
                "unrestricted": "active",
            })
        );
        assert_eq!(
            existing_profile["behavior_by_mode"],
            serde_json::json!({
                "standard": "require_grant",
                "bounded": "manifest",
                "unrestricted": "allow",
            })
        );
        assert_eq!(status["authorization_host_assurance"], "unavailable");
        assert_eq!(
            status_json_with_provider(Some("cua_local_desktop_confirmation_v1"))
                ["authorization_host_assurance"],
            "host_provided"
        );
        assert_eq!(
            status_json_with_provider(Some("external_host_consent_v1"))
                ["authorization_host_assurance"],
            "host_provided"
        );
        assert_eq!(status["effective_session_mode_source"], "process");
        assert_eq!(status["session_mode_delegation_enabled"], false);
        assert_eq!(status["session_mode_delegation_ready"], false);
        assert_eq!(
            status["session_mode_delegation_blocker"],
            "authenticated_action_connection_required"
        );
        assert_eq!(
            status["daemon_authorization_ceiling"]["allowed_modes"],
            serde_json::json!(["standard"])
        );
        assert_eq!(status["launch_grants"], serde_json::json!([]));
        assert_eq!(status["active_grants"], serde_json::json!([]));
        assert_eq!(
            launch_grants_from_status(&serde_json::json!({"launch_grants": ["existing-profile"]})),
            Some(BTreeSet::from(["existing_profile".to_owned()]))
        );
        assert_eq!(launch_grants_from_status(&serde_json::json!({})), None);
        assert_eq!(
            normalize_launch_grant("existing-profile"),
            Ok("existing_profile")
        );
        assert!(normalize_launch_grant("unknown").is_err());
    }

    #[test]
    fn grant_store_startup_is_single_init_and_revokable() {
        let mut store = GrantStore::default();
        let now = Instant::now();
        assert!(store
            .configure_startup(&["existing-profile".to_owned()], 1_000)
            .unwrap());
        assert!(store.startup_configured);
        assert_eq!(
            store.configure_startup(&[], 1_001).unwrap_err(),
            "launch grants were already configured"
        );
        assert_eq!(
            store.active_launch_grants(now),
            vec!["existing_profile".to_owned()]
        );
        assert!(store.covers_product("existing_profile", None, now));
        assert!(store.covers_product("existing_profile", Some(BrowserProduct::GoogleChrome), now));
        let statuses = store.active_grants(now);
        assert_eq!(statuses.len(), 1);
        assert_eq!(statuses[0].scope, "all");
        assert_eq!(statuses[0].source, GrantSource::Startup);
        assert_eq!(statuses[0].expires_in_seconds, None);

        // Revoking a single browser against an `all` grant must fail clearly.
        let chrome = BTreeSet::from([BrowserProduct::GoogleChrome]);
        let err = store
            .revoke("existing_profile", Some(&chrome), now)
            .unwrap_err();
        assert!(err.contains("revoke the 'all' grant first"), "{err}");

        // Revoking the whole grant clears it, while keeping startup single-init.
        assert_eq!(store.revoke("existing_profile", None, now).unwrap().0, 1);
        assert!(!store.has_any_active("existing_profile", now));
        assert!(store.active_launch_grants(now).is_empty());
        assert!(store.configure_startup(&[], 1_002).is_err());
    }

    #[test]
    fn grant_store_scoped_grants_upsert_fail_closed_and_expire() {
        let mut store = GrantStore::default();
        let t0 = Instant::now();
        let chrome = BTreeSet::from([BrowserProduct::GoogleChrome]);
        let edge = BTreeSet::from([BrowserProduct::MicrosoftEdge]);
        let brave = BTreeSet::from([BrowserProduct::Brave]);

        // TTL bounds and invalid scopes are rejected.
        assert!(store
            .grant_live(
                "existing-profile",
                GrantScope::All,
                Some(Duration::ZERO),
                t0,
                1_000
            )
            .is_err());
        assert!(store
            .grant_live(
                "existing-profile",
                GrantScope::All,
                Some(MAX_GRANT_TTL + Duration::from_secs(1)),
                t0,
                1_000
            )
            .is_err());
        assert!(store
            .grant_live(
                "existing-profile",
                GrantScope::Products(BTreeSet::new()),
                None,
                t0,
                1_000
            )
            .is_err());
        assert!(store
            .grant_live(
                "existing-profile",
                GrantScope::Products(BTreeSet::from([BrowserProduct::Firefox])),
                None,
                t0,
                1_000
            )
            .is_err());
        assert!(parse_grant_ttl("0s").is_err());
        assert!(parse_grant_ttl("25h").is_err());
        assert!(parse_grant_ttl("1é").is_err());
        assert_eq!(parse_grant_ttl("30m").unwrap(), Duration::from_secs(1800));

        // Grant chrome (30s) and edge (no expiry).
        store
            .grant_live(
                "existing-profile",
                GrantScope::Products(chrome.clone()),
                Some(Duration::from_secs(30)),
                t0,
                1_000,
            )
            .unwrap();
        store
            .grant_live(
                "existing-profile",
                GrantScope::Products(edge.clone()),
                None,
                t0,
                1_000,
            )
            .unwrap();

        // Scoped grants must NOT appear in legacy `launch_grants`, and `None` fails closed.
        assert!(store.active_launch_grants(t0).is_empty());
        assert!(store.has_any_active("existing_profile", t0));
        assert!(!store.covers_product("existing_profile", None, t0));
        assert!(store.covers_product("existing_profile", Some(BrowserProduct::GoogleChrome), t0));
        assert!(store.covers_product("existing_profile", Some(BrowserProduct::MicrosoftEdge), t0));
        assert!(!store.covers_product("existing_profile", Some(BrowserProduct::Brave), t0));

        // Re-granting chrome + brave replaces chrome's old entry without duplicating it.
        let chrome_brave = BTreeSet::from([BrowserProduct::GoogleChrome, BrowserProduct::Brave]);
        store
            .grant_live(
                "existing-profile",
                GrantScope::Products(chrome_brave),
                Some(Duration::from_secs(60)),
                t0,
                1_000,
            )
            .unwrap();
        let active = store.active_grants(t0);
        assert_eq!(active.len(), 2);

        // Revoking brave removes only brave, leaving chrome and edge intact.
        assert_eq!(
            store
                .revoke("existing_profile", Some(&brave), t0)
                .unwrap()
                .0,
            1
        );
        assert!(!store.covers_product("existing_profile", Some(BrowserProduct::Brave), t0));
        assert!(store.covers_product("existing_profile", Some(BrowserProduct::GoogleChrome), t0));
        assert!(store.covers_product("existing_profile", Some(BrowserProduct::MicrosoftEdge), t0));

        // After 60s, chrome expires while edge remains.
        let t1 = t0 + Duration::from_secs(60);
        assert!(!store.covers_product("existing_profile", Some(BrowserProduct::GoogleChrome), t1));
        assert!(store.covers_product("existing_profile", Some(BrowserProduct::MicrosoftEdge), t1));

        // Permanent `all` supersedes live scoped entries and populates `launch_grants`.
        store
            .grant_live("existing-profile", GrantScope::All, None, t1, 61_000)
            .unwrap();
        assert_eq!(store.active_grants(t1).len(), 1);
        assert_eq!(
            store.active_launch_grants(t1),
            vec!["existing_profile".to_owned()]
        );

        // `revoke_all` clears everything.
        assert_eq!(store.revoke_all(t1).0, 1);
        assert!(!store.has_any_active("existing_profile", t1));
    }

    #[test]
    fn grant_change_hooks_fire_after_dropping_lock() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let registry = TestGrantRegistry::new();
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_ref = calls.clone();
        let reg_ref = registry.clone();
        let guard = registry.register_hook(move || {
            // Re-entering the registry from the hook would deadlock if the
            // lock were still held.
            let _ = reg_ref.has_any_active("existing_profile");
            calls_ref.fetch_add(1, Ordering::SeqCst);
        });
        registry
            .grant_live("existing-profile", GrantScope::All, None)
            .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        registry.revoke("existing-profile", None).unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        drop(guard);
        registry
            .grant_live("existing-profile", GrantScope::All, None)
            .unwrap();
        assert_eq!(
            calls.load(Ordering::SeqCst),
            2,
            "dropped hook must not fire"
        );
    }

    #[test]
    fn global_grant_change_hook_registration_and_drop_works_without_mutating_grants() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_ref = calls.clone();
        let guard = register_scoped_grant_change_hook(move || {
            let _ = has_any_active_grant("existing_profile");
            calls_ref.fetch_add(1, Ordering::SeqCst);
        });
        let hooks = sessions().grant_change_hooks();
        fire_hooks(hooks);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        drop(guard);
        let hooks = sessions().grant_change_hooks();
        fire_hooks(hooks);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }
}
