// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! One accessible object: its address, its D-Bus proxies and its children.

use super::*;

/// The AT-SPI role for `acc`, preferring the human-readable `GetRoleName`.
///
/// Some toolkits (AccessKit-backed ones such as GPUI apps) implement only
/// `GetRole` and the localized role name, so `GetRoleName` fails with
/// `UnknownMethod`. `libatspi` falls back to `GetRole` in that case; do the
/// same instead of reporting every element as having an empty role. A node
/// that timed out on `GetRoleName` is not asked again.
pub(super) async fn accessible_role_name(
    acc: &AccessibleProxy<'_>,
) -> Option<Result<String, zbus::Error>> {
    match call(acc.get_role_name()).await {
        Some(Ok(name)) if !name.is_empty() => Some(Ok(name)),
        None => None,
        role_name => match call(acc.get_role()).await {
            Some(Ok(role)) => Some(Ok(role.name().to_owned())),
            Some(Err(error)) => Some(Err(error)),
            None => role_name,
        },
    }
}

/// [`accessible_role_name`] for a node of WebKitGTK's web process, whose
/// `GetRoleName` is blank for almost every node. The role it does name differs
/// from `GetRole` only for text, which `GetRole` calls `static`.
pub(super) async fn web_process_role_name(
    acc: &AccessibleProxy<'_>,
) -> Option<Result<String, zbus::Error>> {
    match call(acc.get_role()).await? {
        Ok(role) if role != atspi::Role::Static => Some(Ok(role.name().to_owned())),
        _ => accessible_role_name(acc).await,
    }
}

/// A node discovered during the pre-order walk, with its proxy retained so the
/// per-index operations can act on it without re-walking the tree.
pub(super) struct Visited<'a> {
    pub(super) depth: usize,
    pub(super) role: String,
    /// Display text: the accessible `name`, or — for editable/text widgets that
    /// expose no name — the Text-interface content (where typed text lives).
    pub(super) name: String,
    /// AT-SPI `Description`, read for controls only: Qt publishes a control's
    /// tooltip there ("Play"/"Pause", "Look in"), GTK its tooltip text.
    pub(super) description: String,
    pub(super) value: Option<String>,
    pub(super) checked: Option<cua_driver_contract::CheckedState>,
    pub(super) expanded: Option<bool>,
    pub(super) enabled: Option<bool>,
    pub(super) selected: Option<bool>,
    pub(super) selectable: bool,
    pub(super) editable_state: bool,
    /// False when the toolkit's state set is known and marks the widget
    /// neither `Showing` nor `Visible`: it exists in the tree but is hidden
    /// (a widget on an unmapped page). Unknown state sets count as showing.
    pub(super) showing: bool,
    /// `Visible` but not `Showing`: listed and indexed, but not on screen
    /// right now (GTK3 drops `Showing` for a control scrolled out of its
    /// viewport, and for a revealer child such as Nautilus' hover-only eject
    /// buttons). The tree says so, so the caller can scroll it into view or
    /// prefer an on-screen control.
    pub(super) offscreen: bool,
    /// Children this walk deliberately did not enumerate: the items of a
    /// menu that is not open (every closed LibreOffice menu would otherwise
    /// put ~500 frameless entries ahead of the document).
    pub(super) collapsed_children: Option<usize>,
    pub(super) actions: Vec<String>,
    pub(super) has_editable: bool,
    pub(super) has_value: bool,
    pub(super) has_text: bool,
    pub(super) has_component: bool,
    pub(super) focused: bool,
    /// True when an ancestor is a web document (e.g. role "document web"),
    /// i.e. this node is page content rather than browser chrome.
    pub(super) in_web_doc: bool,
    /// The WebKit web view this node belongs to, named by the walk's key for
    /// the view's topmost node. `Some` only in a separate WebProcess:
    /// Chromium keeps its document on the application's ordinary AT-SPI bus,
    /// where descendant Window extents already include the document origin.
    pub(super) web_view: Option<u64>,
    /// Position of the application top-level (frame/window) this node descends
    /// from, in `app.get_children()` order. AT-SPI exposes one application per
    /// process, so a multi-window app publishes every window's controls in one
    /// tree; this is what lets a caller that named an exact native window prove
    /// which of those windows a node actually lives in.
    pub(super) frame_ordinal: usize,
    /// D-Bus identity (bus name + object path) of this accessible, so a later
    /// per-index action can re-open it directly from a cached snapshot instead
    /// of re-walking the application.
    pub(super) object_ref: ObjectRef,
    pub(super) identity: Option<AtspiIdentity>,
    pub(super) acc: AccessibleProxy<'a>,
}

/// Owned D-Bus identity of an accessible object: `(bus name, object path)`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ObjectRef {
    pub bus: String,
    pub path: String,
}

/// The exact accessible written by an AT-SPI text insert, together with the
/// value read from it immediately before the write (when available within the
/// pre-write reserve).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct WrittenEditable {
    pub object_ref: ObjectRef,
    pub before: ReadbackValue,
}

/// Why a tree walk stopped before exhausting the application's tree.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Truncation {
    /// Machine-readable reason: `timeout`, `node_budget`, `app_unresponsive`,
    /// `app_lookup_timeout`.
    pub reason: &'static str,
    /// Nodes fully visited before the walk stopped.
    pub visited: usize,
    /// Nodes discovered but not yet visited when the walk stopped (lower bound
    /// on what is missing — their descendants are unknown).
    pub pending: usize,
}

/// Result of one bounded collection pass.
pub(super) struct Collected<'a> {
    pub(super) visited: Vec<Visited<'a>>,
    pub(super) scoped_frame: Option<usize>,
    pub(super) truncation: Option<Truncation>,
    pub(super) web_content_pending: bool,
}

/// Role names that denote embedded web/document content. An editable beneath
/// one of these is page content (the field a user means when typing into a
/// background browser) rather than browser chrome like the address bar.
pub(super) fn is_document_role(role: &str) -> bool {
    let r = role.to_ascii_lowercase();
    r.contains("document") || r == "embedded"
}

pub(super) fn is_web_process_bus(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    name.contains("webkit") || name.contains("webprocess")
}

/// Build an `AccessibleProxy` for an arbitrary (bus name, path) in the tree.
/// Uses owned `String`s for destination/path so the resulting `BusName`/
/// `ObjectPath` are `'static` and the proxy borrows only the connection.
///
/// `cache_properties(No)` is load-bearing, not just an optimization: with the
/// zbus default (`Lazily`) the first property read on the proxy — our
/// `acc.name()` during the walk — makes zbus issue
/// `org.freedesktop.DBus.Properties.GetAll` (one argument: the interface name)
/// to warm the cache. Qt5's AT-SPI bridge (`AtSpiAdaptor::handleMessage`)
/// assumes every Properties call is `Get`/`Set` and unconditionally reads
/// `message.arguments().at(1)`; for a one-argument `GetAll` that index is out
/// of range, so the following `QVariant::toString()` dereferences garbage and
/// the Qt5 app *segfaults* (observed crash: `libQt5Core` via
/// `AtSpiAdaptor::handleMessage`). Qt6's bridge handles `GetAll`, which is why
/// only Qt5 crashed. Forcing `No` makes zbus issue per-property `Get` calls
/// (two arguments) instead, which Qt5 handles correctly — so the Qt5 window can
/// be walked and written without killing the app. Other toolkits are
/// unaffected (they already tolerate `GetAll`), and the sub-interface proxies
/// from `proxies()` already use `CacheProperties::No`.
/// Build the proxy on the shared bus connection, never the peer socket.
pub(super) async fn accessible_via_bus<'a>(
    conn: &'a AccessibilityConnection,
    oref: &RawObjectRef,
) -> Result<AccessibleProxy<'a>> {
    AccessibleProxy::builder(conn.connection())
        .cache_properties(atspi::zbus::proxy::CacheProperties::No)
        .destination(oref.name.clone())
        .map_err(|e| anyhow!("bad a11y destination: {e}"))?
        .path(oref.path.clone())
        .map_err(|e| anyhow!("bad a11y path: {e}"))?
        .build()
        .await
        .map_err(|e| anyhow!("AccessibleProxy build failed: {e}"))
}

pub(super) async fn accessible_for<'a>(
    conn: &'a AccessibilityConnection,
    oref: &RawObjectRef,
) -> Result<AccessibleProxy<'a>> {
    // Always the session a11y bus. WebKitGTK's late WebProcess children use a
    // well-known name that only the explicit bus builder can address, and the
    // crate's peer-to-peer route is disabled (see Cargo.toml).
    accessible_via_bus(conn, oref).await
}

/// AT-SPI's `(so)` object references are documented as unique bus names, but
/// WebKitGTK uses its well-known WebProcess name for the embedded web tree.
/// Keep the wire values as strings while walking so zbus does not reject that
/// validly addressable well-known name before we can call it.
#[derive(Clone, Debug)]
pub(super) struct RawObjectRef {
    pub(super) name: String,
    pub(super) path: String,
}

impl RawObjectRef {
    pub(super) fn from_atspi(oref: &atspi::ObjectRefOwned) -> Option<Self> {
        Some(Self {
            name: oref.name_as_str()?.to_owned(),
            path: oref.path_as_str().to_owned(),
        })
    }
}

/// Containers with more children than this are not expanded. LibreOffice
/// Calc's spreadsheet accessible reports the whole sheet (rows x columns, in
/// the billions); a `GetChildren` on it makes the application enumerate every
/// cell, which stalls its accessibility bridge for minutes and wedges every
/// later call from this connection behind it. pyatspi/Orca never enumerate
/// such containers wholesale either. A caller-supplied `max_elements` above
/// this raises the cap (the walk cannot exceed the budget anyway).
pub(crate) const CHILD_ENUMERATION_CAP: usize = 2048;

/// Accessible.ChildCount: one cheap property read that tells a leaf (skip the
/// GetChildren round-trip entirely) from a container that must not be expanded.
pub(super) async fn raw_child_count(
    conn: &atspi::zbus::Connection,
    oref: &RawObjectRef,
) -> Result<i32> {
    // `cache_properties(No)` is load-bearing (see `accessible_via_bus`): a
    // zbus proxy with the default lazy cache answers this one `ChildCount`
    // read with `Properties.GetAll`, which segfaults Qt5's AT-SPI bridge
    // (VLC died on the first get_window_state walk).
    let proxy = atspi::zbus::proxy::Builder::<atspi::zbus::Proxy<'_>>::new(conn)
        .cache_properties(atspi::zbus::proxy::CacheProperties::No)
        .destination(oref.name.as_str())
        .map_err(|e| anyhow!("bad a11y destination: {e}"))?
        .path(oref.path.as_str())
        .map_err(|e| anyhow!("bad a11y path: {e}"))?
        .interface("org.a11y.atspi.Accessible")
        .map_err(|e| anyhow!("bad a11y interface: {e}"))?
        .build()
        .await
        .map_err(|e| anyhow!("Accessible proxy unavailable: {e}"))?;
    proxy
        .get_property::<i32>("ChildCount")
        .await
        .map_err(|e| anyhow!("Accessible.ChildCount failed: {e}"))
}

/// Whether an application built on `toolkit` may be asked for all of an
/// accessible's properties at once.
///
/// Only toolkits known to answer it correctly and at the price of a single
/// property are listed. Qt5 must never be: `Properties.GetAll` crashes it (see
/// [`accessible_via_bus`]), and Qt6 reports the same name. Chromium answers it
/// more slowly than it does the properties one by one.
pub(super) fn batches_properties(toolkit: &str) -> bool {
    // GTK3 says "gtk", GTK4 "GTK". GTK2's bridge says "GAIL".
    toolkit.eq_ignore_ascii_case("gtk")
}

/// The properties of one accessible a walk needs, as far as they are known.
#[derive(Default)]
pub(super) struct NodeProperties {
    pub(super) name: Option<String>,
    pub(super) child_count: Option<Result<i32>>,
    pub(super) description: Option<String>,
}

/// Name, ChildCount and Description in one round trip. Only for a peer that
/// [`batches_properties`], or WebKitGTK's web process.
pub(super) async fn node_properties(acc: &AccessibleProxy<'_>) -> Result<NodeProperties> {
    let proxy = acc.inner();
    let reply = proxy
        .connection()
        .call_method(
            Some(proxy.destination()),
            proxy.path(),
            Some("org.freedesktop.DBus.Properties"),
            "GetAll",
            &("org.a11y.atspi.Accessible",),
        )
        .await?;
    let body = reply.body();
    let mut all: HashMap<&str, zbus::zvariant::Value<'_>> = body.deserialize()?;
    let mut text = |key| {
        all.remove(key)
            .and_then(|value| String::try_from(value).ok())
    };
    let (name, description) = (text("Name"), text("Description"));
    let child_count = all
        .remove("ChildCount")
        .and_then(|value| i32::try_from(value).ok());
    Ok(NodeProperties {
        name,
        child_count: Some(child_count.ok_or_else(|| anyhow!("no ChildCount"))),
        description,
    })
}

/// [`identity_ref`] when it needs no round-trip; `None` when the owner of a
/// well-known name has not been looked up yet.
pub(super) fn known_identity(
    raw: &RawObjectRef,
    owners: &std::collections::HashMap<String, Option<String>>,
) -> Option<Option<RawObjectRef>> {
    let owner = if raw.name.starts_with(':') {
        Some(&raw.name)
    } else {
        owners.get(&raw.name)?.as_ref()
    };
    Some(owner.map(|owner| RawObjectRef {
        name: owner.clone(),
        path: raw.path.clone(),
    }))
}

/// Pin well-known names to their current unique owner. A missing owner is
/// discovery-only: indexed clicks cannot use an unproven persistent identity.
pub(super) async fn identity_ref(
    conn: &AccessibilityConnection,
    raw: &RawObjectRef,
    owners: &mut std::collections::HashMap<String, Option<String>>,
) -> Option<RawObjectRef> {
    if let Some(identity) = known_identity(raw, owners) {
        return identity;
    }
    let owner = async {
        let bus = atspi::zbus::fdo::DBusProxy::new(conn.connection())
            .await
            .ok()?;
        let name = atspi::zbus::names::BusName::try_from(raw.name.as_str()).ok()?;
        call(bus.get_name_owner(name))
            .await?
            .ok()
            .map(|name| name.to_string())
    }
    .await;
    owners.insert(raw.name.clone(), owner);
    known_identity(raw, owners).flatten()
}

/// Another interface of `acc`, which the caller knows from `GetInterfaces`
/// that it implements; `acc.proxies()` would ask the application again. Like
/// every proxy here it never caches properties (see [`accessible_via_bus`]).
pub(super) async fn interface_of<'a, P>(acc: &AccessibleProxy<'a>) -> Option<P>
where
    P: atspi::zbus::proxy::Defaults + From<atspi::zbus::Proxy<'a>>,
{
    atspi::zbus::proxy::Builder::<'a, P>::new(acc.inner().connection())
        .cache_properties(atspi::zbus::proxy::CacheProperties::No)
        .destination(acc.inner().destination().clone())
        .ok()?
        .path(acc.inner().path().clone())
        .ok()?
        .build()
        .await
        .ok()
}

/// Read Accessible.GetChildren without deserializing the bus-name field as a
/// `UniqueName`. WebKitGTK's embedded WebProcess exposes a well-known name
/// containing a UUID; D-Bus can address it, but the stricter AT-SPI wrapper
/// rejects it as an invalid unique name.
pub(super) async fn raw_children(
    conn: &atspi::zbus::Connection,
    oref: &RawObjectRef,
) -> Result<Vec<RawObjectRef>> {
    let proxy = atspi::zbus::Proxy::new(
        conn,
        oref.name.as_str(),
        oref.path.as_str(),
        "org.a11y.atspi.Accessible",
    )
    .await
    .map_err(|e| anyhow!("Accessible proxy unavailable: {e}"))?;
    let refs: Vec<(String, atspi::zbus::zvariant::OwnedObjectPath)> = proxy
        .call("GetChildren", &())
        .await
        .map_err(|e| anyhow!("Accessible.GetChildren failed: {e}"))?;
    Ok(refs
        .into_iter()
        .map(|(name, path)| RawObjectRef {
            name,
            path: path.to_string(),
        })
        .collect())
}

/// Hit tests descend into arbitrary containers, including a spreadsheet
/// reached through a stale tab's bounds. The peer does all the work of
/// GetChildren even if we time out or take only a prefix of its reply.
/// Skip the optional sibling search unless its size is known and bounded.
pub(super) async fn hit_children(
    conn: &atspi::zbus::Connection,
    parent: &RawObjectRef,
) -> Option<Vec<RawObjectRef>> {
    let count = call(raw_child_count(conn, parent)).await?.ok()?;
    if !(1..=CHILD_ENUMERATION_CAP as i32).contains(&count) {
        return None;
    }
    call(raw_children(conn, parent)).await?.ok()
}

/// Resolve the process id behind an application accessible's D-Bus name.
pub(super) async fn pid_of(
    dbus: &atspi::zbus::fdo::DBusProxy<'_>,
    oref: &atspi::ObjectRefOwned,
) -> Option<u32> {
    let bus = atspi::zbus::names::BusName::try_from(oref.name_as_str()?.to_owned()).ok()?;
    dbus.get_connection_unix_process_id(bus).await.ok()
}

impl PartialEq for RawObjectRef {
    fn eq(&self, other: &Self) -> bool {
        self.name == other.name && self.path == other.path
    }
}
