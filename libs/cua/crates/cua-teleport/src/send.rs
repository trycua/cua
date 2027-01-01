// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The send flow: manifest → selection → consent → OS authorization →
//! capture → chunked upload through `cua.env.v1.TeleportService`.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use cua_machine_seal::{MachinePublicKey, PinStore};
use cua_spacesd_client::{EndpointKind, SpacesdClient, pb};
use sha2::{Digest, Sha256};

use crate::host::HostEffects;
use crate::registry::ExportRegistry;
use crate::{AppRef, ManifestItem, TeleportError, TransferManifest, TransferScope};

/// Shown (and required to be shown) to the user before a caller sets
/// [`SendOptions::relay_plaintext_ack`] (S1). Keep this exact wording in
/// sync anywhere it is surfaced in a client UI.
pub const RELAY_UNSEALED_WARNING: &str =
    "this Space's image predates end-to-end sealing; the Cua relay could read these secrets";

/// Where this sender's per-Space TOFU pins of a guest's sealed-delivery
/// public key persist (S1): `<CUA_HOME>/machine-seal-pins`, 0600.
fn relay_pin_path() -> PathBuf {
    cua_home::cua_home().join("machine-seal-pins")
}

fn pin_error(message: String) -> Error {
    Error::Env(cua_spacesd_client::Error::Protocol(message))
}

/// Opens the pin store at `path`. Only a file that does not exist is an
/// empty store: with any other file that cannot be read as pins, whether the
/// relay swapped this Space's key is unknown, so nothing is sent.
fn open_relay_pin_store(path: &Path) -> Result<PinStore, Error> {
    PinStore::open(path.to_path_buf()).map_err(|e| {
        pin_error(format!(
            "the saved sealed-delivery keys of your Spaces can't be checked, so nothing was \
             sent: {e}. Restore the file, or remove it only if you accept trusting each \
             Space's key again on the next send"
        ))
    })
}

/// Checks `key` against the one pinned for `machine_id` in the store at
/// `path`, pinning it (atomically, 0600) when the Space has none yet. An
/// error means the key is not trusted.
fn check_relay_pin(path: &Path, machine_id: &str, key: MachinePublicKey) -> Result<(), Error> {
    // The store is lines of `<id> <key>`: such an id would corrupt it.
    if machine_id.is_empty() || machine_id.contains(char::is_whitespace) {
        return Err(pin_error(format!(
            "{machine_id:?} is not a Space id a sealed-delivery key can be saved for"
        )));
    }
    let pins = open_relay_pin_store(path)?;
    let saved = match pins.get(machine_id) {
        Some(_) => Ok(()),
        // Another send may pin this Space first: `pin` then refuses a
        // different key and `get` has the one that send saved.
        None => pins.pin(machine_id, key),
    };
    if pins.get(machine_id).is_some_and(|pinned| pinned != key) {
        return Err(pin_error(format!(
            "this Space's sealed-delivery key changed unexpectedly: {machine_id} is pinned to a \
             different key"
        )));
    }
    saved.map_err(|e| {
        pin_error(format!(
            "this Space's sealed-delivery key could not be saved, so nothing was sent: {e}"
        ))
    })
}

/// Seals `source`'s full bytes to the destination's pinned sealed-delivery
/// key (S1), when the destination is a `relay:` Space that reports one.
/// TOFU-pins a newly seen key. Returns the sealed wire bytes and their
/// SHA-256 -- what the caller actually transmits and what the guest's
/// existing integrity check verifies -- or `None` when sealing does not
/// apply: not a relay destination, or a guest that reports no key and never
/// had one pinned (its image predates sealing). `None` leaves the existing
/// relay: consent gate as the caller's next check.
///
/// Everything else on a relay is an error, which no consent overrides: pins
/// at `pin_path` that cannot be read or saved, a key other than the pinned
/// one, no key from a Space that has one pinned (the relay may have removed
/// it to get the bundle unsealed), and a bundle larger than this crate seals
/// ([`cua_machine_seal::MAX_PLAINTEXT_LEN`]).
async fn seal_for_relay(
    env: &SpacesdClient,
    import_id: &str,
    source: &mut BundleSource<'_>,
    pin_path: &Path,
) -> Result<Option<(Vec<u8>, String)>, Error> {
    let EndpointKind::Relay { machine_id } = env.endpoint().kind() else {
        return Ok(None);
    };
    let pinned = open_relay_pin_store(pin_path)?.is_pinned(machine_id);
    let key = env.machine_seal_public_key().await.map_err(Error::Env)?;
    if pinned && key.is_none() {
        return Err(pin_error(format!(
            "this Space no longer reports its sealed-delivery key: {machine_id} has one pinned, \
             so the relay may have removed it and nothing was sent"
        )));
    }
    let total = source.len().await?;
    if total > cua_machine_seal::MAX_PLAINTEXT_LEN as u64 {
        return Err(pin_error(format!(
            "the bundle is too large to seal for a Space behind the relay ({total} bytes, at \
             most {}), so nothing was sent; select fewer items",
            cua_machine_seal::MAX_PLAINTEXT_LEN
        )));
    }
    let Some(key) = key else {
        return Ok(None);
    };
    let recipient = MachinePublicKey::from_bytes(key).map_err(|e| pin_error(e.to_string()))?;
    check_relay_pin(pin_path, machine_id, recipient)?;
    let plaintext = source.read_at(0, total as usize).await?;
    let envelope = cua_machine_seal::seal(
        recipient,
        import_id,
        cua_machine_seal::purpose::TELEPORT_BUNDLE,
        &plaintext,
    )
    .map_err(|e| Error::Env(cua_spacesd_client::Error::Protocol(e.to_string())))?;
    let wire = envelope.to_bytes();
    let sha = hex::encode(Sha256::digest(&wire));
    Ok(Some((wire, sha)))
}

/// Why a teleport send failed.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// Describing or capturing the session failed (no provider, unsupported
    /// scope, unreadable profile, denied OS authorization, bundle limits).
    #[error(transparent)]
    Teleport(#[from] TeleportError),
    /// The selection names items the manifest does not offer, or selects
    /// nothing.
    #[error("invalid selection: {0}")]
    InvalidSelection(String),
    /// The [`Approval`] callback declined. Nothing was read or sent.
    #[error("teleport was not approved")]
    NotApproved,
    /// The sandbox has no importer for this app.
    #[error("the sandbox cannot import {app:?}: {reason}")]
    Unsupported {
        /// Provider id.
        app: String,
        /// The guest's explanation.
        reason: String,
    },
    /// The destination is a `relay:` Space and nothing has sealed this
    /// delivery end to end (S1): refused unless
    /// [`SendOptions::relay_plaintext_ack`] is set, which the caller must
    /// only do after showing [`RELAY_UNSEALED_WARNING`] and getting
    /// explicit, per-delivery consent. Local and direct Spaces are
    /// unaffected (no relay in the path).
    #[error("{RELAY_UNSEALED_WARNING}")]
    RelayUnsealed,
    /// Talking to cua-spacesd failed.
    #[error(transparent)]
    Env(#[from] cua_spacesd_client::Error),
    /// The blocking export task panicked or was cancelled.
    #[error("export task failed: {0}")]
    Task(String),
}

/// Which manifest items to send.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Selection {
    /// The provider's default selection: every item with
    /// `default_checked: true`. Items a provider leaves unchecked (Claude
    /// Code's transcripts, Chrome's cookies) are sensitive or bulky and must
    /// be opted into with [`Selection::Items`].
    #[default]
    Default,
    /// Everything the scope implies.
    All,
    /// Exactly these manifest `rel_path`s (what a consent UI's checkboxes
    /// produce). Each must be offered by the manifest.
    Items(Vec<String>),
}

/// What an [`Approval`] is asked to consent to.
#[derive(Clone, Debug)]
pub struct ApprovalRequest<'a> {
    /// The full manifest (what could move).
    pub manifest: &'a TransferManifest,
    /// The items that will move.
    pub selected: Vec<ManifestItem>,
    /// Whether any selected item is sensitive. When true, the OS
    /// authorization prompt (Touch ID / passcode) follows an approval.
    pub sensitive: bool,
    /// Where the session goes (the spacesd endpoint).
    pub destination: String,
}

/// The consent gate: shown the manifest and the selection before anything is
/// read. Returning `false` aborts with [`Error::NotApproved`].
///
/// This is in addition to, never instead of, the OS authorization that
/// [`crate::ExportProvider::export_selected`] enforces for sensitive items.
pub trait Approval: Send + Sync {
    /// Approve or decline the transfer.
    fn approve(&self, request: &ApprovalRequest<'_>) -> bool;
}

impl<F> Approval for F
where
    F: Fn(&ApprovalRequest<'_>) -> bool + Send + Sync,
{
    fn approve(&self, request: &ApprovalRequest<'_>) -> bool {
        self(request)
    }
}

/// Approves every request (the caller already has consent, for example an
/// explicit `cua teleport push`). Sensitive items still need OS authorization.
#[derive(Clone, Copy, Debug, Default)]
pub struct AutoApprove;

impl Approval for AutoApprove {
    fn approve(&self, _: &ApprovalRequest<'_>) -> bool {
        true
    }
}

/// Upload progress callback: `(sent_bytes, total_bytes)`.
pub type Progress = Arc<dyn Fn(u64, u64) + Send + Sync>;

/// Upload and import options.
#[derive(Clone)]
pub struct SendOptions {
    /// Launch the app in the sandbox after importing (default true).
    pub launch_after: bool,
    /// Ask the guest to close a running instance first.
    pub close_running_app: bool,
    /// Replace existing state instead of merging.
    pub replace_existing: bool,
    /// Chunk size; default: the guest's preferred chunk size (1 MiB).
    pub chunk_bytes: Option<usize>,
    /// Import id (stable across retries); default: random.
    pub import_id: Option<String>,
    /// When the guest must wipe the delivered copy, Unix ms (`0`: no
    /// guest-side expiry). The Keyvault broker sets this so a delivered
    /// session has a TTL on the target even if the host never calls
    /// `WipeImport` (design 5.9).
    pub expires_at_ms: u64,
    /// Upload progress: bytes the Space has, of the total. It reports the
    /// total as the last chunk goes out, so `sent == total` means the Space
    /// is importing (the call returns once it has).
    pub progress: Option<Progress>,
    /// Marks a delivery the Keyvault broker authorized
    /// (`ImportOptions.broker_grant`); `None` for direct sends.
    pub broker_grant: Option<String>,
    /// Explicit, per-delivery opt-in to send over a `relay:` Space whose
    /// image predates end-to-end sealing (S1). `false` refuses such a send
    /// with [`Error::RelayUnsealed`] before anything is read or uploaded;
    /// set this only right after showing the caller
    /// [`RELAY_UNSEALED_WARNING`] and getting their explicit consent for
    /// *this* delivery -- never a standing setting. Local and direct
    /// Spaces are unaffected.
    pub relay_plaintext_ack: bool,
}

impl Default for SendOptions {
    fn default() -> Self {
        Self {
            launch_after: true,
            close_running_app: false,
            replace_existing: false,
            chunk_bytes: None,
            import_id: None,
            expires_at_ms: 0,
            progress: None,
            broker_grant: None,
            relay_plaintext_ack: false,
        }
    }
}

impl std::fmt::Debug for SendOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SendOptions")
            .field("launch_after", &self.launch_after)
            .field("close_running_app", &self.close_running_app)
            .field("replace_existing", &self.replace_existing)
            .field("chunk_bytes", &self.chunk_bytes)
            .field("import_id", &self.import_id)
            .finish_non_exhaustive()
    }
}

/// A captured, not yet uploaded, bundle. `Debug` prints the size, never the
/// session itself.
#[derive(Clone)]
pub struct ExportedBundle {
    /// Provider id (the receiver's importer).
    pub provider_id: String,
    /// Scope.
    pub scope: TransferScope,
    /// The `SessionBundle` bytes.
    pub bytes: Vec<u8>,
    /// Lowercase hex SHA-256 of `bytes`.
    pub sha256: String,
    /// Manifest items that were selected.
    pub selected: Vec<ManifestItem>,
    /// Manifest items that were not (default selection only).
    pub withheld: Vec<ManifestItem>,
}

impl std::fmt::Debug for ExportedBundle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ExportedBundle")
            .field("provider_id", &self.provider_id)
            .field("scope", &self.scope)
            .field("bytes_len", &self.bytes.len())
            .field("sha256", &self.sha256)
            .field("selected", &self.selected)
            .field("withheld", &self.withheld)
            .finish()
    }
}

/// The result of a completed send.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SendOutcome {
    /// Provider id.
    pub provider_id: String,
    /// Import id used for the upload.
    pub import_id: String,
    /// Bundle size.
    pub bundle_bytes: u64,
    /// Bundle SHA-256.
    pub sha256: String,
    /// Selected manifest `rel_path`s.
    pub sent: Vec<String>,
    /// Manifest `rel_path`s left out by the default selection.
    pub withheld: Vec<String>,
    /// Items the guest imported.
    pub imported: Vec<String>,
    /// Items the guest skipped, as "item: reason".
    pub skipped: Vec<String>,
    /// Whether the guest launched the app.
    pub launched: bool,
}

/// Runs teleports from this machine: a provider registry (acting on one
/// host) plus upload options.
pub struct Teleporter {
    registry: Arc<ExportRegistry>,
    options: SendOptions,
}

impl Default for Teleporter {
    fn default() -> Self {
        Self::new()
    }
}

impl Teleporter {
    /// Built-in providers on [`crate::host::default_host`].
    pub fn new() -> Self {
        Self::with_registry(ExportRegistry::with_builtin())
    }

    /// Built-in providers on `host` (tests pass a
    /// [`crate::host::FakeHost`] with a temporary home).
    pub fn with_host(host: Arc<dyn HostEffects>) -> Self {
        Self::with_registry(ExportRegistry::with_builtin_host(host))
    }

    /// A custom registry.
    pub fn with_registry(registry: ExportRegistry) -> Self {
        Self {
            registry: Arc::new(registry),
            options: SendOptions::default(),
        }
    }

    /// Sets the upload options.
    pub fn options(mut self, options: SendOptions) -> Self {
        self.options = options;
        self
    }

    /// The provider registry.
    pub fn registry(&self) -> &ExportRegistry {
        &self.registry
    }

    /// The provider id that would handle `app`.
    pub fn provider_id(&self, app: &AppRef) -> Result<String, Error> {
        Ok(self.registry.resolve_for_app(app)?.id().to_string())
    }

    /// Describes what a transfer would move (blocking: reads the profile and
    /// may query the live app). Never prompts.
    pub fn manifest(&self, app: &AppRef, scope: TransferScope) -> Result<TransferManifest, Error> {
        Ok(self
            .registry
            .resolve_for_app(app)?
            .manifest(app, None, scope)?)
    }

    /// Captures the selected items into a bundle (blocking). Asks `approval`
    /// first, then the OS authorization for sensitive items; nothing is read
    /// before both pass.
    pub fn export(
        &self,
        app: &AppRef,
        scope: TransferScope,
        selection: &Selection,
        approval: &dyn Approval,
        destination: &str,
    ) -> Result<ExportedBundle, Error> {
        export_blocking(&self.registry, app, scope, selection, approval, destination)
    }

    /// The whole flow against a cua-spacesd: checks the guest can import
    /// the app, captures (after consent and OS authorization) and uploads the
    /// bundle with `TeleportService.ImportSession` in chunks.
    pub async fn send(
        &self,
        env: &SpacesdClient,
        app: &AppRef,
        scope: TransferScope,
        selection: Selection,
        approval: Arc<dyn Approval>,
    ) -> Result<SendOutcome, Error> {
        // Not `require_sealed_or_ack` here: it does not know whether this
        // destination can be sealed, so it would refuse a perfectly sealed
        // relay delivery too. `upload_bundle` makes the real decision,
        // after trying to seal, only reaching the gate when it could not.
        let provider_id = self.provider_id(app)?;
        // Ask the guest first, so the user is never prompted for a transfer
        // the sandbox cannot take.
        let manifest = env
            .teleport()
            .get_manifest(pb::GetManifestRequest {
                app: provider_id.clone(),
                scope: proto_scope(scope) as i32,
            })
            .await
            .map_err(cua_spacesd_client::Error::from)?
            .into_inner();
        if !manifest.supported {
            return Err(Error::Unsupported {
                app: provider_id,
                reason: manifest.limitation,
            });
        }
        let registry = self.registry.clone();
        let destination = env.endpoint().to_string();
        let app_owned = app.clone();
        let exported = tokio::task::spawn_blocking(move || {
            export_blocking(
                &registry,
                &app_owned,
                scope,
                &selection,
                approval.as_ref(),
                &destination,
            )
        })
        .await
        .map_err(|e| Error::Task(e.to_string()))??;
        let import_id = self
            .options
            .import_id
            .clone()
            .unwrap_or_else(random_import_id);
        let result = upload_bundle(
            env,
            &import_id,
            &exported.provider_id,
            scope,
            BundleSource::Bytes(&exported.bytes),
            &exported.sha256,
            &self.options,
        )
        .await?;
        Ok(SendOutcome {
            provider_id: exported.provider_id,
            import_id,
            bundle_bytes: exported.bytes.len() as u64,
            sha256: exported.sha256,
            sent: exported.selected.into_iter().map(|i| i.rel_path).collect(),
            withheld: exported.withheld.into_iter().map(|i| i.rel_path).collect(),
            imported: result.imported,
            skipped: result.skipped,
            launched: result.launched,
        })
    }
}

/// Teleports `app` from this machine into the sandbox behind `env` with the
/// built-in providers acting on the real host. See [`Teleporter::send`].
pub async fn send(
    env: &SpacesdClient,
    app: &AppRef,
    scope: TransferScope,
    selection: Selection,
    approval: Arc<dyn Approval>,
) -> Result<SendOutcome, Error> {
    Teleporter::new()
        .send(env, app, scope, selection, approval)
        .await
}

/// S1's mandatory minimum: refuse a `relay:` delivery unless the bundle was
/// sealed to the guest's pinned key, or the caller explicitly opted in for
/// this one send (the app's "this Space predates end-to-end sealing; the
/// Cua relay could read these secrets. Send anyway?" dialog, wired through
/// [`SendOptions::relay_plaintext_ack`] and the `ux` module's
/// `Consent::acknowledge_relay_plaintext`).
/// **On**: end-to-end sealing (the guest keypair, capability, TOFU pin,
/// seal/unseal) and the app consent dialogs both ship together with this
/// flip, so a sealed-capable Space (any guest image built from this point
/// on) never hits the refusal at all, and an older, unrepublished image
/// over a relay refuses until the app's opt-in or a republish.
pub const RELAY_SEALING_ENFORCED: bool = true;

/// The enforcement decision, kept pure and independent of any transport so
/// both states are trivial to test without a live or mocked spacesd.
fn gate_relay_delivery(kind: &EndpointKind, ack: bool, enforced: bool) -> Result<(), Error> {
    if enforced && matches!(kind, EndpointKind::Relay { .. }) && !ack {
        return Err(Error::RelayUnsealed);
    }
    Ok(())
}

fn require_sealed_or_ack(env: &SpacesdClient, options: &SendOptions) -> Result<(), Error> {
    gate_relay_delivery(
        env.endpoint().kind(),
        options.relay_plaintext_ack,
        RELAY_SEALING_ENFORCED,
    )
}

fn proto_scope(scope: TransferScope) -> pb::TeleportScope {
    match scope {
        TransferScope::TabsOnly => pb::TeleportScope::Session,
        TransferScope::FullProfile => pb::TeleportScope::Profile,
    }
}

fn random_import_id() -> String {
    format!("tp-{}", hex::encode(rand::random::<[u8; 12]>()))
}

fn export_blocking(
    registry: &ExportRegistry,
    app: &AppRef,
    scope: TransferScope,
    selection: &Selection,
    approval: &dyn Approval,
    destination: &str,
) -> Result<ExportedBundle, Error> {
    let provider = registry.resolve_for_app(app)?;
    let manifest = provider.manifest(app, None, scope)?;
    let (include, selected, withheld) = resolve_selection(&manifest, selection)?;
    let request = ApprovalRequest {
        manifest: &manifest,
        sensitive: selected.iter().any(|i| i.sensitive),
        selected: selected.clone(),
        destination: destination.to_string(),
    };
    if !approval.approve(&request) {
        return Err(Error::NotApproved);
    }
    let mut bytes = Vec::new();
    provider.export_selected(app, scope, include.as_ref(), &mut bytes)?;
    let sha256 = hex::encode(Sha256::digest(&bytes));
    Ok(ExportedBundle {
        provider_id: provider.id().to_string(),
        scope,
        bytes,
        sha256,
        selected,
        withheld,
    })
}

/// The `include` set for a provider, plus the selected and withheld items.
pub type Resolved = (
    Option<HashSet<String>>,
    Vec<ManifestItem>,
    Vec<ManifestItem>,
);

/// The `include` set for the provider plus the selected and withheld items.
/// Public so a caller that captures elsewhere (the Cua Keyvault broker,
/// which wants the exact `rel_path`s a [`Selection`] resolves to without
/// itself exporting anything) can resolve a selection identically to
/// [`Teleporter::send`], rather than a second, possibly-drifting copy of
/// this logic.
pub fn resolve_selection(
    manifest: &TransferManifest,
    selection: &Selection,
) -> Result<Resolved, Error> {
    let (include, selected, withheld) = match selection {
        Selection::All => (None, manifest.items.clone(), Vec::new()),
        Selection::Default => {
            let (selected, withheld): (Vec<_>, Vec<_>) = manifest
                .items
                .iter()
                .cloned()
                .partition(|i| i.default_checked);
            let include = selected.iter().map(|i| i.rel_path.clone()).collect();
            (Some(include), selected, withheld)
        }
        Selection::Items(paths) => {
            let offered: HashSet<&str> =
                manifest.items.iter().map(|i| i.rel_path.as_str()).collect();
            let unknown: Vec<&str> = paths
                .iter()
                .map(String::as_str)
                .filter(|p| !offered.contains(p))
                .collect();
            if !unknown.is_empty() {
                let mut offered: Vec<&str> = offered.into_iter().collect();
                offered.sort();
                return Err(Error::InvalidSelection(format!(
                    "{} not offered by {}; available: {}",
                    unknown.join(", "),
                    manifest.provider_id,
                    offered.join(", ")
                )));
            }
            let include: HashSet<String> = paths.iter().cloned().collect();
            let selected = manifest
                .items
                .iter()
                .filter(|i| include.contains(&i.rel_path))
                .cloned()
                .collect();
            (Some(include), selected, Vec::new())
        }
    };
    if selected.is_empty() {
        return Err(Error::InvalidSelection(format!(
            "nothing selected from {} ({} items offered)",
            manifest.provider_id,
            manifest.items.len()
        )));
    }
    Ok((include, selected, withheld))
}

/// Where [`upload_bundle`] reads the bundle from.
pub enum BundleSource<'a> {
    /// A bundle in memory.
    Bytes(&'a [u8]),
    /// A bundle in a (temporary) file, read chunk by chunk so a large bundle
    /// never sits in memory.
    File(&'a mut tokio::fs::File),
}

impl BundleSource<'_> {
    async fn len(&mut self) -> Result<u64, Error> {
        Ok(match self {
            BundleSource::Bytes(b) => b.len() as u64,
            BundleSource::File(f) => f
                .metadata()
                .await
                .map_err(cua_spacesd_client::Error::Io)?
                .len(),
        })
    }

    async fn read_at(&mut self, offset: u64, len: usize) -> Result<Vec<u8>, Error> {
        match self {
            BundleSource::Bytes(b) => Ok(b[offset as usize..offset as usize + len].to_vec()),
            BundleSource::File(f) => {
                use tokio::io::{AsyncReadExt, AsyncSeekExt};
                f.seek(std::io::SeekFrom::Start(offset))
                    .await
                    .map_err(cua_spacesd_client::Error::Io)?;
                let mut buf = vec![0u8; len];
                f.read_exact(&mut buf)
                    .await
                    .map_err(cua_spacesd_client::Error::Io)?;
                Ok(buf)
            }
        }
    }
}

/// Uploads a captured bundle to the spacesd behind `env` with
/// `TeleportService.ImportSession`: unary, offset-addressed chunks (so it
/// works over gRPC-Web too), resumed from the guest's offset after a
/// transient failure, committed with the whole-bundle SHA-256 on the last
/// chunk. `provider_id` names the guest importer (the bundle header's
/// provider). Returns the guest's import result.
pub async fn upload_bundle(
    env: &SpacesdClient,
    import_id: &str,
    provider_id: &str,
    scope: TransferScope,
    mut source: BundleSource<'_>,
    sha256: &str,
    options: &SendOptions,
) -> Result<pb::ImportResult, Error> {
    // Seal to the guest's pinned key first, when one is available (S1): a
    // sealed delivery needs no ack and is never refused by the gate below,
    // since the relay only ever sees its ciphertext either way. Only then
    // does an unsealed relay: delivery still need the gate.
    let sealed = seal_for_relay(env, import_id, &mut source, &relay_pin_path()).await?;
    let (mut source, sha256) = match &sealed {
        Some((bytes, sha)) => (BundleSource::Bytes(bytes), sha.as_str()),
        None => {
            require_sealed_or_ack(env, options)?;
            (source, sha256)
        }
    };
    let total = source.len().await?;
    let (preferred, max) = env.chunk_limits().await;
    let chunk = options.chunk_bytes.unwrap_or(preferred).min(max).max(1) as u64;
    let policy = env.retry_policy();
    let progress = |sent: u64| {
        if let Some(p) = &options.progress {
            p(sent, total);
        }
    };
    progress(0);
    let mut offset = 0u64;
    // Tries in a row that got the guest no further than it had ever been. The
    // total is not bounded: a long upload may be interrupted many times.
    let mut furthest = 0u64;
    let mut failures = 0u32;
    loop {
        let end = (offset + chunk).min(total);
        let commit = end == total;
        if commit {
            // The last chunk carries the import: everything is on its way,
            // and the Space imports while this call runs.
            progress(end);
        }
        let request = pb::ImportSessionRequest {
            import_id: import_id.to_string(),
            app: provider_id.to_string(),
            scope: proto_scope(scope) as i32,
            offset,
            data: source.read_at(offset, (end - offset) as usize).await?,
            commit,
            sha256: if commit {
                sha256.to_string()
            } else {
                String::new()
            },
            options: commit.then_some(pb::ImportOptions {
                replace_existing: options.replace_existing,
                close_running_app: options.close_running_app,
                launch_after: options.launch_after,
                // The broker's TTL travels to the guest so the receiver
                // wipes on expiry even without a host `WipeImport` (0 = none).
                expires_at_ms: options.expires_at_ms,
                // Set by the Keyvault broker; empty for direct sends.
                broker_grant: options.broker_grant.clone().unwrap_or_default(),
            }),
        };
        let (held, moved) = match env.teleport().import_session(request).await {
            Ok(response) => {
                let response = response.into_inner();
                progress(response.received_bytes.min(total));
                if commit {
                    return response.result.ok_or_else(|| {
                        Error::Env(cua_spacesd_client::Error::Protocol(
                            "the final ImportSession chunk returned no result".into(),
                        ))
                    });
                }
                if response.received_bytes > total {
                    return Err(Error::Env(cua_spacesd_client::Error::Protocol(format!(
                        "guest reports {} of {total} bytes",
                        response.received_bytes
                    ))));
                }
                (response.received_bytes, response.received_bytes > offset)
            }
            Err(status) => match cua_spacesd_client::Error::from(status) {
                cua_spacesd_client::Error::OffsetMismatch {
                    expected_offset: Some(expected),
                    ..
                } if expected <= total => (expected, false),
                e if e.is_retryable() && failures + 1 < policy.max_attempts => {
                    failures += 1;
                    tracing::debug!(offset, error = %e, "teleport upload interrupted; retrying");
                    tokio::time::sleep(policy.backoff(failures)).await;
                    continue;
                }
                e => return Err(e.into()),
            },
        };
        offset = held;
        if offset > furthest {
            furthest = offset;
            failures = 0;
        } else if !moved {
            failures += 1;
            if failures >= policy.max_attempts {
                return Err(Error::Env(cua_spacesd_client::Error::Protocol(format!(
                    "the Space stopped taking the teleport at {offset} of {total} bytes"
                ))));
            }
            tokio::time::sleep(policy.backoff(failures)).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::LazyLock;

    use super::*;

    fn item(rel: &str, sensitive: bool, default_checked: bool) -> ManifestItem {
        ManifestItem {
            label: rel.into(),
            rel_path: rel.into(),
            est_bytes: 1,
            count: None,
            count_noun: None,
            sensitive,
            default_checked,
        }
    }

    #[test]
    fn debug_never_prints_the_captured_session() {
        let text = format!(
            "{:?}",
            ExportedBundle {
                provider_id: "p".into(),
                scope: TransferScope::FullProfile,
                bytes: b"AB".to_vec(),
                sha256: "00".into(),
                selected: vec![],
                withheld: vec![],
            }
        );
        assert!(
            text.contains("bytes_len: 2") && !text.contains("65, 66"),
            "{text}"
        );
    }

    fn manifest() -> TransferManifest {
        TransferManifest {
            provider_id: "p".into(),
            app_display_name: "P".into(),
            scope: TransferScope::FullProfile,
            items: vec![item("a", false, true), item("b", true, false)],
            total_est_bytes: 2,
            notes: vec![],
        }
    }

    #[test]
    fn gate_relay_delivery_both_states() {
        let relay = EndpointKind::Relay {
            machine_id: "m".into(),
        };
        let direct = EndpointKind::Direct;

        // Enforced: a relay destination without ack is refused; ack, or a
        // non-relay destination, is not.
        assert!(matches!(
            gate_relay_delivery(&relay, false, true),
            Err(Error::RelayUnsealed)
        ));
        assert!(gate_relay_delivery(&relay, true, true).is_ok());
        assert!(gate_relay_delivery(&direct, false, true).is_ok());

        // Not enforced (today's default): a relay destination is let
        // through either way.
        assert!(gate_relay_delivery(&relay, false, false).is_ok());
        assert!(gate_relay_delivery(&relay, true, false).is_ok());
        assert!(gate_relay_delivery(&direct, false, false).is_ok());
    }

    #[test]
    fn default_selection_withholds_unchecked_items() {
        let (include, selected, withheld) =
            resolve_selection(&manifest(), &Selection::Default).unwrap();
        assert_eq!(include.unwrap().into_iter().collect::<Vec<_>>(), ["a"]);
        assert_eq!(selected.len(), 1);
        assert_eq!(withheld[0].rel_path, "b");
    }

    #[test]
    fn all_and_explicit_selections() {
        let (include, selected, _) = resolve_selection(&manifest(), &Selection::All).unwrap();
        assert!(include.is_none());
        assert_eq!(selected.len(), 2);
        let (include, selected, _) =
            resolve_selection(&manifest(), &Selection::Items(vec!["b".into()])).unwrap();
        assert!(include.unwrap().contains("b"));
        assert!(selected[0].sensitive);
    }

    #[test]
    fn unknown_or_empty_selection_is_rejected() {
        let err = resolve_selection(&manifest(), &Selection::Items(vec!["zzz".into()]))
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("zzz") && err.contains("available: a, b"),
            "{err}"
        );
        assert!(matches!(
            resolve_selection(&manifest(), &Selection::Items(vec![])),
            Err(Error::InvalidSelection(_))
        ));
    }

    #[test]
    fn scopes_map_to_the_contract() {
        assert_eq!(
            proto_scope(TransferScope::TabsOnly),
            pb::TeleportScope::Session
        );
        assert_eq!(
            proto_scope(TransferScope::FullProfile),
            pb::TeleportScope::Profile
        );
        assert!(random_import_id().starts_with("tp-"));
        assert_ne!(random_import_id(), random_import_id());
    }

    static KEY: LazyLock<MachinePublicKey> = LazyLock::new(|| key_of([7; 32]));
    static OTHER: LazyLock<MachinePublicKey> = LazyLock::new(|| key_of([9; 32]));

    fn key_of(bytes: [u8; 32]) -> MachinePublicKey {
        MachinePublicKey::from_bytes(bytes).unwrap()
    }

    fn pin_file() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("machine-seal-pins");
        (dir, path)
    }

    #[test]
    fn a_missing_pin_file_pins_on_first_use_and_matches_afterwards() {
        let (_dir, path) = pin_file();
        check_relay_pin(&path, "m1", *KEY).unwrap();
        let saved = std::fs::read(&path).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        check_relay_pin(&path, "m1", *KEY).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), saved);
        // Another Space gets a pin of its own beside it.
        check_relay_pin(&path, "m2", *OTHER).unwrap();
        check_relay_pin(&path, "m1", *KEY).unwrap();
        // Saving leaves no temporary file behind, only the lock's.
        let mut left: Vec<_> = std::fs::read_dir(path.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        left.sort();
        assert_eq!(left, ["machine-seal-pins", "machine-seal-pins.lock"]);
    }

    #[test]
    fn a_different_key_is_refused_and_the_pin_kept() {
        let (_dir, path) = pin_file();
        check_relay_pin(&path, "m1", *KEY).unwrap();
        let e = check_relay_pin(&path, "m1", *OTHER)
            .unwrap_err()
            .to_string();
        assert!(e.contains("changed unexpectedly"), "{e}");
        check_relay_pin(&path, "m1", *KEY).unwrap();
    }

    #[test]
    fn a_corrupt_pin_file_is_refused_and_left_as_it_is() {
        let truncated = format!("m1 {}", &KEY.to_base64url()[..20]);
        for raw in [
            b"".as_slice(),
            b"{\"m1\":",
            b"\xff\xfe\x00",
            b"m1",
            truncated.as_bytes(),
        ] {
            let (_dir, path) = pin_file();
            std::fs::write(&path, raw).unwrap();
            let e = check_relay_pin(&path, "m1", *KEY).unwrap_err().to_string();
            assert!(e.contains("can't be checked"), "{raw:?}: {e}");
            assert_eq!(std::fs::read(&path).unwrap(), raw);
        }
    }

    #[test]
    fn a_pin_path_that_is_not_a_file_is_refused() {
        let (_dir, path) = pin_file();
        std::fs::create_dir(&path).unwrap();
        let e = check_relay_pin(&path, "m1", *KEY).unwrap_err().to_string();
        assert!(e.contains("not a regular file"), "{e}");
    }

    #[cfg(unix)]
    #[test]
    fn an_unreadable_pin_file_is_refused() {
        use std::os::unix::fs::PermissionsExt as _;
        let (_dir, path) = pin_file();
        check_relay_pin(&path, "m1", *KEY).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
        if std::fs::read(&path).is_ok() {
            return; // root reads it whatever its mode
        }
        let e = check_relay_pin(&path, "m1", *OTHER)
            .unwrap_err()
            .to_string();
        assert!(e.contains("can't be checked"), "{e}");
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_pin_file_is_refused() {
        let (dir, path) = pin_file();
        let target = dir.path().join("elsewhere");
        // Dangling, then to a store that would accept the key.
        std::os::unix::fs::symlink(&target, &path).unwrap();
        for _ in 0..2 {
            let e = check_relay_pin(&path, "m1", *KEY).unwrap_err().to_string();
            assert!(e.contains("symlink"), "{e}");
            check_relay_pin(&target, "m1", *KEY).unwrap();
        }
    }

    #[test]
    fn an_id_that_would_corrupt_the_store_is_refused() {
        let (_dir, path) = pin_file();
        for id in ["", "a b", "a\nb"] {
            assert!(check_relay_pin(&path, id, *KEY).is_err(), "{id:?}");
        }
        assert!(!path.exists());
    }

    #[test]
    fn a_pin_file_without_pins_or_with_conflicting_ones_is_refused() {
        let conflict = format!("m1 {}\nm1 {}", KEY.to_base64url(), OTHER.to_base64url());
        for raw in ["\n", "   ", " \n\t\n", conflict.as_str()] {
            let (_dir, path) = pin_file();
            std::fs::write(&path, raw).unwrap();
            let e = check_relay_pin(&path, "m1", *KEY).unwrap_err().to_string();
            assert!(e.contains("can't be checked"), "{raw:?}: {e}");
            assert_eq!(std::fs::read(&path).unwrap(), raw.as_bytes());
        }
    }

    #[test]
    fn concurrent_first_sends_keep_every_pin() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fresh/home/machine-seal-pins");
        let start = std::sync::Barrier::new(3);
        let (one, two, raced) = std::thread::scope(|s| {
            let check = |id: &'static str, key| {
                let (path, start) = (&path, &start);
                s.spawn(move || {
                    start.wait();
                    check_relay_pin(path, id, key)
                })
            };
            let (a, b, c) = (check("m1", *KEY), check("m2", *OTHER), check("m1", *OTHER));
            (a.join().unwrap(), b.join().unwrap(), c.join().unwrap())
        });
        two.unwrap();
        check_relay_pin(&path, "m2", *OTHER).unwrap();
        // Of two keys racing to be the first of m1, exactly one is trusted.
        let (kept, lost) = match (one, raced) {
            (Ok(()), Err(e)) => (*KEY, e),
            (Err(e), Ok(())) => (*OTHER, e),
            other => panic!("{other:?}"),
        };
        assert!(lost.to_string().contains("changed unexpectedly"), "{lost}");
        check_relay_pin(&path, "m1", kept).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }

    /// A mock guest behind a relay, as Space `m1`, reporting `key`.
    async fn relay_guest(key: Vec<u8>) -> (cua_spacesd_client::testing::MockServer, SpacesdClient) {
        use cua_spacesd_client::testing::{MockAuth, MockServer};
        use cua_spacesd_client::{ConnectOptions, TransportPreference};
        let mock = MockServer::start(MockAuth {
            token: Some("t".into()),
            prefix: Some("/m/m1".into()),
            ..Default::default()
        })
        .await;
        mock.state.set_machine_seal_public_key(key);
        let env = SpacesdClient::connect(
            ConnectOptions::parse(&format!("{}/m/m1", mock.url()))
                .unwrap()
                .token("t")
                .transport(TransportPreference::Native),
        )
        .await
        .unwrap();
        (mock, env)
    }

    async fn seal(env: &SpacesdClient, path: &Path) -> Result<Option<(Vec<u8>, String)>, Error> {
        seal_for_relay(env, "tp-1", &mut BundleSource::Bytes(b"secret"), path).await
    }

    /// The whole relay path: a key the pins cannot vouch for seals nothing.
    #[tokio::test]
    async fn a_relay_delivery_is_not_sealed_to_an_unverified_key() {
        let (_mock, env) = relay_guest(OTHER.to_bytes().to_vec()).await;

        let (_dir, path) = pin_file();
        std::fs::write(&path, "garbage").unwrap();
        let e = seal(&env, &path).await.unwrap_err().to_string();
        assert!(e.contains("can't be checked"), "{e}");

        let (_dir, path) = pin_file();
        check_relay_pin(&path, "m1", *KEY).unwrap();
        let e = seal(&env, &path).await.unwrap_err().to_string();
        assert!(e.contains("changed unexpectedly"), "{e}");

        let (_dir, path) = pin_file();
        assert!(seal(&env, &path).await.unwrap().is_some());
        check_relay_pin(&path, "m1", *OTHER).unwrap();
    }

    /// Only a Space with no pin may say it has no key.
    #[tokio::test]
    async fn a_missing_key_is_refused_once_the_space_has_a_pin() {
        let (_mock, env) = relay_guest(vec![]).await;

        let (_dir, path) = pin_file();
        check_relay_pin(&path, "m2", *KEY).unwrap();
        assert!(seal(&env, &path).await.unwrap().is_none());
        check_relay_pin(&path, "m1", *KEY).unwrap();
        let e = seal(&env, &path).await.unwrap_err();
        assert!(!matches!(e, Error::RelayUnsealed), "{e}");
        assert!(e.to_string().contains("no longer reports"), "{e}");

        // Pins that can't be read may hold one of this Space.
        std::fs::write(&path, "\n").unwrap();
        let e = seal(&env, &path).await.unwrap_err().to_string();
        assert!(e.contains("can't be checked"), "{e}");
    }

    #[tokio::test]
    async fn a_key_of_the_wrong_length_is_a_protocol_error() {
        for len in [1, 31, 33] {
            let (_mock, env) = relay_guest(vec![7; len]).await;
            let (_dir, path) = pin_file();
            let e = seal(&env, &path).await.unwrap_err();
            assert!(
                matches!(&e, Error::Env(cua_spacesd_client::Error::Protocol(m))
                    if m.contains(&format!("{len} bytes"))),
                "{e}"
            );
            assert!(!path.exists());
        }
    }

    #[tokio::test]
    async fn a_bundle_too_large_to_seal_is_refused_as_such() {
        // Sparse: nothing of it is read.
        let big = tempfile::tempfile().unwrap();
        big.set_len(cua_machine_seal::MAX_PLAINTEXT_LEN as u64 + 1)
            .unwrap();
        let mut big = tokio::fs::File::from_std(big);
        for (key, pinned) in [
            (KEY.to_bytes().to_vec(), false),
            (KEY.to_bytes().to_vec(), true),
            (vec![], false),
        ] {
            let (_mock, env) = relay_guest(key).await;
            let (_dir, path) = pin_file();
            if pinned {
                check_relay_pin(&path, "m1", *KEY).unwrap();
            }
            let e = seal_for_relay(&env, "tp-1", &mut BundleSource::File(&mut big), &path)
                .await
                .unwrap_err();
            assert!(!matches!(e, Error::RelayUnsealed), "{e}");
            assert!(e.to_string().contains("too large to seal"), "{e}");
        }
    }
}
