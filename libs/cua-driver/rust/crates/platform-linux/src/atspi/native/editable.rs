// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Focus-free writes through EditableText and Value.

use super::*;

pub(super) fn pick_editable<'v, 'a>(
    visited: &'v [Visited<'a>],
    complete: bool,
) -> Option<&'v Visited<'a>> {
    let flags = visited.iter().map(|v| EditableFlags {
        editable: v.has_editable,
        focused: v.focused,
        in_web_doc: v.in_web_doc,
    });
    visited.get(pick_editable_index(flags, complete)?)
}

#[derive(Clone, Copy)]
pub(super) struct EditableFlags {
    pub(super) editable: bool,
    pub(super) focused: bool,
    pub(super) in_web_doc: bool,
}

/// Index of the sole editable node, or `None` when there are none or several.
pub(super) fn only_editable(nodes: impl Iterator<Item = EditableFlags>) -> Option<usize> {
    let mut editables = nodes.enumerate().filter(|(_, n)| n.editable);
    match (editables.next(), editables.next()) {
        (Some((index, _)), None) => Some(index),
        _ => None,
    }
}

/// Index of the editable to write into, by priority:
///   1. the focused editable (if the toolkit exposes focus),
///   2. an editable inside web/document content — for a browser this is the
///      page's field, not the address bar (which sorts first in the tree but is
///      chrome),
///   3. the *only* editable, when the app has exactly one (covers single-field
///      apps like a GTK dialog entry, or a GTK4 GtkEntry).
///
/// Rule 3 used to take the first editable in tree order. In Geany that is the
/// toolbar search entry, several nodes above the document, so text written
/// while nothing reported focus landed in the search box and the write was
/// still reported as confirmed. With more than one candidate and no focus to
/// choose between them, no pick is safe, so this returns `None` and the caller
/// falls through to a route that follows the app's real focus.
///
/// `complete` says whether the nodes are the whole tree. A *partial* walk keeps
/// only rule 1: the focused field may not have been reached yet, and rules 2
/// and 3 would then write into an earlier field (a second page input, a search
/// box), a silent misdelivery.
pub(super) fn pick_editable_index(
    nodes: impl Iterator<Item = EditableFlags> + Clone,
    complete: bool,
) -> Option<usize> {
    let first =
        |rule: fn(&EditableFlags) -> bool| nodes.clone().position(|n| n.editable && rule(&n));
    first(|n| n.focused).or_else(|| {
        complete
            .then(|| first(|n| n.in_web_doc).or_else(|| only_editable(nodes.clone())))
            .flatten()
    })
}

pub(super) async fn write_into_editable_target(
    req: crate::input::Request<'_>,
    conn: &AccessibilityConnection,
    target: &Visited<'_>,
    text: &str,
) -> Result<Option<WrittenEditable>> {
    tracing::debug!(
        "insert target: role={:?} in_web_doc={} focused={} has_component={}",
        target.role,
        target.in_web_doc,
        target.focused,
        target.has_component
    );
    let before = read_before_write(
        conn,
        &target.acc,
        &target.role,
        ValueRead {
            value: target.has_value,
            text: target.has_text,
            selection: false,
            anchor_caret: true,
        },
        text,
    )
    .await;
    if write_into_editable_acc(req, &target.acc, target.has_component, text).await? {
        Ok(Some(WrittenEditable {
            object_ref: target.object_ref.clone(),
            before,
        }))
    } else {
        Ok(None)
    }
}

/// EditableText write against a bare accessible (from a cached snapshot ref or
/// the focus-event log). `has_component` gates the GrabFocus retry.
pub(super) async fn write_into_editable_acc(
    req: crate::input::Request<'_>,
    acc: &AccessibleProxy<'_>,
    has_component: bool,
    text: &str,
) -> Result<bool> {
    let target_has_component = has_component;
    let proxies = acc
        .proxies()
        .await
        .map_err(|e| anyhow!("interface proxies unavailable: {e}"))?;
    let toolkit = editable_write_toolkit(acc).await?;
    let Some(len) = editable_insert_length(toolkit.as_deref(), text) else {
        tracing::debug!("toolkit unknown, no safe InsertText length for non-ASCII text");
        return Ok(false);
    };

    // A focus-free EditableText write is the strongest background route. Try it
    // before GrabFocus: WebKitGTK can invalidate the original proxy when focus
    // changes, and writing through that stale object then returns false.
    if write_through_editable_proxies(req, &proxies, text, len).await? {
        return Ok(true);
    }

    // Try to grab focus on the widget via AT-SPI Component.GrabFocus.
    // This should give the widget internal keyboard focus without activating
    // the window, allowing GTK4 (and similar toolkits) to expose EditableText
    // on an unfocused window's focused widget.
    if target_has_component {
        if let Ok(comp) = proxies.component().await {
            req.admit(|| ())?;
            match call(comp.grab_focus()).await {
                Some(Ok(true)) => tracing::debug!("GrabFocus succeeded"),
                Some(Ok(false)) => tracing::debug!("GrabFocus returned false"),
                Some(Err(e)) => tracing::debug!("GrabFocus failed: {}", e),
                None => tracing::debug!("GrabFocus timed out"),
            }
        } else {
            tracing::debug!("Component interface unavailable despite has_component=true");
        }
    } else {
        tracing::debug!("Target has no Component interface, skipping GrabFocus");
    }

    write_through_editable_proxies(req, &proxies, text, len).await
}

/// The toolkit behind `acc`, read within [`before_write_reserve`], once an
/// `EditableText` write to it is known to be safe: never to a single-line
/// field of a Qt application ([`QtLineEditSetsText`]).
pub(super) async fn editable_write_toolkit(acc: &AccessibleProxy<'_>) -> Result<Option<String>> {
    let toolkit = before_write_reserve(toolkit_of(acc)).await.flatten();
    if toolkit.as_deref().is_some_and(is_qt) && !is_multi_line(acc).await {
        return Err(QtLineEditSetsText.into());
    }
    Ok(toolkit)
}

pub(super) async fn write_through_editable_proxies(
    req: crate::input::Request<'_>,
    proxies: &atspi::proxy::proxy_ext::Proxies<'_>,
    text: &str,
    len: i32,
) -> Result<bool> {
    let et = proxies
        .editable_text()
        .await
        .map_err(|e| anyhow!("EditableText unavailable: {e}"))?;

    let off = match proxies.text().await {
        Ok(tp) => tp.caret_offset().await.unwrap_or(0),
        Err(_) => 0,
    };
    write_editable_text(req, &et, off, text, len).await
}

/// Insert `text` at `offset`, or replace the contents when the toolkit declines
/// the insert. A `false` answer is the toolkit declining the write. A failed or
/// unanswered call may still have written, so it ends the attempt with
/// [`InputMayHaveLanded`] instead of writing the text again through
/// SetTextContents or after GrabFocus.
pub(super) async fn write_editable_text(
    req: crate::input::Request<'_>,
    et: &atspi::proxy::editable_text::EditableTextProxy<'_>,
    offset: i32,
    text: &str,
    len: i32,
) -> Result<bool> {
    if send_input(
        req,
        "EditableText.InsertText",
        et.insert_text(offset, text, len),
    )
    .await?
    {
        return Ok(true);
    }
    send_input(
        req,
        "EditableText.SetTextContents",
        et.set_text_contents(text),
    )
    .await
}

/// Run `lookup` only while it leaves [`EDITABLE_WRITE_RESERVE`] of the budget
/// for the write; `None` once it would eat into it. A write that went out but
/// answered after the deadline would be retried as synthetic input and typed
/// twice.
pub(super) async fn before_write_reserve<T>(lookup: impl Future<Output = T>) -> Option<T> {
    let budget = remaining_budget().saturating_sub(EDITABLE_WRITE_RESERVE);
    if budget.is_zero() {
        return None;
    }
    tokio::time::timeout(budget, lookup).await.ok()
}

/// Run a walk that finds the element to write into, so it stops early enough
/// for the toolkit lookup and the write. A big app's tree outlasts any budget,
/// and with none left the write would be skipped or answer past the deadline.
pub(super) async fn walk_before_write<T>(walk: impl Future<Output = T>) -> T {
    let early = OP_DEADLINE
        .try_with(|deadline| deadline.checked_sub(EDITABLE_WALK_RESERVE))
        .ok()
        .flatten();
    match early {
        Some(deadline) => OP_DEADLINE.scope(deadline, walk).await,
        None => walk.await,
    }
}

/// `length` for `EditableText.InsertText`. The unit depends on the toolkit. Qt
/// resizes the string to exactly `length` UTF-16 units, so a shorter count drops
/// the tail and a longer one appends uninitialized memory. GTK3 reads bytes, the
/// unit AT-SPI documents. Every other toolkit gets bytes too because no count is
/// larger: one that ignores or clamps `length` still inserts the whole text, and
/// only one that reads a smaller unit exactly would over-read. ASCII is the same
/// in every unit. Any other text for an unknown toolkit has no safe length:
/// UTF-16 units cut GTK3 short and bytes over-read in Qt.
pub(super) fn editable_insert_length(toolkit: Option<&str>, text: &str) -> Option<i32> {
    let length = match toolkit {
        _ if text.is_ascii() => text.len(),
        Some(name) if is_qt(name) => text.encode_utf16().count(),
        Some(_) => text.len(),
        None => return None,
    };
    i32::try_from(length).ok()
}

pub(super) fn is_qt(toolkit: &str) -> bool {
    toolkit.trim().eq_ignore_ascii_case("qt")
}

/// Whether `acc` reports `MULTI_LINE`, read within [`before_write_reserve`] so
/// a slow answer never leaves the write without time to answer. No answer
/// counts as single-line, which sends nothing to a Qt field.
pub(super) async fn is_multi_line(acc: &AccessibleProxy<'_>) -> bool {
    matches!(
        before_write_reserve(call(acc.get_state())).await.flatten(),
        Some(Ok(states)) if states.contains(State::MultiLine)
    )
}

/// The toolkit behind an element, from its application's root object.
pub(super) async fn toolkit_of(acc: &AccessibleProxy<'_>) -> Option<String> {
    let inner = acc.inner();
    let application = atspi::proxy::application::ApplicationProxy::builder(inner.connection())
        .cache_properties(zbus::proxy::CacheProperties::No)
        .destination(inner.destination().to_owned())
        .ok()?
        .build()
        .await
        .ok()?;
    call(application.toolkit_name()).await?.ok()
}

/// Write into the best editable exposed by the current AT-SPI tree without
/// falling through to synthetic X11 input.
pub fn type_into_editable(pid: u32, text: &str) -> Result<()> {
    type_into_editable_target(crate::input::Request::default(), pid, text).map(drop)
}

/// Write `text` into the focused editable, else the best one the current tree
/// exposes, returning the exact accessible written and its pre-write snapshot
/// so callers can verify read-back. `None` when the tree proves no target; the
/// caller then takes a route that does not guess a field, or refuses.
pub(crate) fn insert_text_target(
    req: crate::input::Request<'_>,
    pid: u32,
    text: &str,
) -> Result<Option<WrittenEditable>> {
    bounded_for(
        INPUT_QUERY_BUDGET,
        async {
            let conn = shared_connection().await?;
            if let Some(written) = write_into_focused_editable(req, conn, pid, text).await? {
                return Ok(Some(written));
            }
            let Some(tree) =
                walk_before_write(collect_visited_bounded(conn, pid, 0, None, None)).await?
            else {
                return Ok(None);
            };
            // GrabFocus gives the widget keyboard focus without activating the
            // window, so toolkits that expose EditableText on an unfocused
            // window accept the write here.
            match pick_editable(&tree.visited, tree.truncation.is_none()) {
                Some(target) => write_into_editable_target(req, conn, target, text).await,
                None => Ok(None),
            }
        },
        || Ok(None),
    )
}

/// [`insert_text_target`] for a caller with no other route.
pub(crate) fn type_into_editable_target(
    req: crate::input::Request<'_>,
    pid: u32,
    text: &str,
) -> Result<WrittenEditable> {
    insert_text_target(req, pid, text)?
        .ok_or_else(|| anyhow!("no writable AT-SPI element found for pid {pid} in time"))
}

/// Write `text` into the element at `idx`, returning the exact accessible written and
/// its pre-write snapshot so callers can verify read-back.
pub(crate) fn type_into_editable_at_target(
    req: crate::input::Request<'_>,
    pid: u32,
    idx: usize,
    text: &str,
) -> Result<WrittenEditable> {
    bounded_for(
        INDEX_RESOLVE_BUDGET,
        async {
            let conn = shared_connection().await?;
            let visited = walk_before_write(collect_visited(conn, pid))
                .await?
                .ok_or_else(|| anyhow!("no AT-SPI application for pid {pid}"))?;
            let target = visited
                .iter()
                .filter(|node| is_indexable(node))
                .nth(idx)
                .ok_or_else(|| anyhow!("element {idx} not found (total: {})", visited.len()))?;
            if let Some(written) = write_into_editable_target(req, conn, target, text).await? {
                return Ok(written);
            }
            // GrabFocus can rebuild WebKitGTK's accessibility object. Walk
            // the same index space again and retry only that exact element;
            // never fall through to a different focused/first editable.
            let refreshed = walk_before_write(collect_visited(conn, pid))
                .await?
                .ok_or_else(|| anyhow!("no AT-SPI application for pid {pid}"))?;
            let refreshed_target = refreshed
                .iter()
                .filter(|node| is_indexable(node))
                .nth(idx)
                .ok_or_else(|| anyhow!("element {idx} disappeared after AT-SPI focus refresh"))?;
            write_into_editable_target(req, conn, refreshed_target, text)
                .await?
                .ok_or_else(|| anyhow!("element {idx} is not writable through AT-SPI EditableText"))
        },
        || {
            Err(anyhow!(
                "AT-SPI editable write timed out for element {idx} in pid {pid}"
            ))
        },
    )
}

pub fn insert_text(pid: u32, text: &str) -> Result<bool> {
    insert_text_target(crate::input::Request::default(), pid, text).map(|written| written.is_some())
}

/// Write `text` into `object_ref`, returning the exact accessible written and
/// its pre-write snapshot so callers can verify read-back.
pub(crate) fn type_into_editable_ref_target(
    req: crate::input::Request<'_>,
    object_ref: &ObjectRef,
    text: &str,
) -> Result<WrittenEditable> {
    bounded_for(
        REF_ACTION_BUDGET,
        async {
            let conn = shared_connection().await?;
            let (acc, role) = live_accessible(conn, object_ref).await?;
            let ifaces = match call(acc.get_interfaces()).await {
                Some(Ok(ifaces)) => ifaces,
                _ => return Err(anyhow!("cached element interfaces unavailable")),
            };
            if !ifaces.contains(Interface::EditableText) {
                return Err(anyhow!("cached element is not editable"));
            }
            let before = read_before_write(
                conn,
                &acc,
                &role,
                ValueRead {
                    value: ifaces.contains(Interface::Value),
                    text: ifaces.contains(Interface::Text),
                    selection: false,
                    anchor_caret: true,
                },
                text,
            )
            .await;
            if write_into_editable_acc(req, &acc, ifaces.contains(Interface::Component), text)
                .await?
            {
                Ok(WrittenEditable {
                    object_ref: object_ref.clone(),
                    before,
                })
            } else {
                Err(anyhow!("EditableText write was rejected"))
            }
        },
        || Err(anyhow!("type_into_editable (cached element) timed out")),
    )
}

/// Write `text` into the focused widget known from the focus-event log, if it
/// is editable. `Ok(Some(written))` = accepted by the toolkit, `Ok(None)` = no
/// usable focus record, not editable, or write rejected. A write that may have
/// landed, or that Qt would apply past the field's validator, is an error, so
/// the caller does not write another field.
pub(super) async fn write_into_focused_editable(
    req: crate::input::Request<'_>,
    conn: &AccessibilityConnection,
    pid: u32,
    text: &str,
) -> Result<Option<WrittenEditable>> {
    let Some((acc, oref)) = focused_accessible_via_events(conn, pid).await else {
        return Ok(None);
    };
    let Some(Ok(ifaces)) = call(acc.get_interfaces()).await else {
        return Ok(None);
    };
    if !ifaces.contains(Interface::EditableText) {
        tracing::debug!("focused object {} is not editable", oref.path);
        return Ok(None);
    }
    let has_value = ifaces.contains(Interface::Value);
    let has_text = ifaces.contains(Interface::Text);
    let role = if text.trim().is_empty() || (!has_value && !has_text) {
        None
    } else {
        before_write_reserve(accessible_role_name(&acc))
            .await
            .flatten()
            .and_then(Result::ok)
    };
    // Require a known role before reading Text so a password field's mask is
    // never read back if GetRoleName timed out.
    let before = if let Some(role) = role {
        read_before_write(
            conn,
            &acc,
            &role,
            ValueRead {
                value: has_value,
                text: has_text,
                selection: false,
                anchor_caret: true,
            },
            text,
        )
        .await
    } else {
        ReadbackValue::Unavailable
    };
    match write_into_editable_acc(req, &acc, ifaces.contains(Interface::Component), text).await {
        Ok(true) => Ok(Some(WrittenEditable {
            object_ref: oref,
            before,
        })),
        Ok(false) => Ok(None),
        Err(error) if error.is::<InputMayHaveLanded>() || error.is::<QtLineEditSetsText>() => {
            Err(error)
        }
        Err(error) => {
            tracing::debug!("focused editable write failed: {error:#}");
            Ok(None)
        }
    }
}

/// Error-message prefix when an element offers neither `EditableText` nor
/// `Value`: the tool layer branches to the keyboard fallback on it.
pub const NO_VALUE_ROUTE: &str = "no_value_route";

pub(crate) fn is_no_value_route(error: &anyhow::Error) -> bool {
    error.to_string().starts_with(NO_VALUE_ROUTE)
}

/// Spin controls parse their numeric entry on activation. Activating an
/// ordinary text entry can submit its dialog or send a message.
pub(super) async fn commit_spin_edit(role: &str, proxies: &atspi::proxy::proxy_ext::Proxies<'_>) {
    if !matches!(role, "spin button" | "spin scale") {
        return;
    }
    let Some(Ok(ap)) = call(proxies.action()).await else {
        return;
    };
    let names = action_names(&ap).await;
    if let Some(index) = names
        .iter()
        .position(|name| normalized_action_verb(name) == "activate")
    {
        let _ = call(ap.do_action(index as i32)).await;
    }
}

/// The focus-free write shared by the index and cached-ref entry points.
/// SetValue never calls Component.GrabFocus: GTK may activate and raise the
/// toplevel in response, violating the background contract. Toolkits that
/// expose EditableText only while focused get an honest `NO_VALUE_ROUTE`.
pub(super) async fn set_value_on(
    acc: &AccessibleProxy<'_>,
    role: &str,
    has_value: bool,
    value: &str,
    label: &str,
) -> Result<()> {
    let proxies = acc
        .proxies()
        .await
        .map_err(|e| anyhow!("interface proxies unavailable: {e}"))?;
    if let Ok(et) = proxies.editable_text().await {
        let toolkit = editable_write_toolkit(acc).await?;
        // Replace whole contents (parity with the Windows/macOS set_value,
        // which overwrite rather than insert at the caret).
        if et.set_text_contents(value).await.unwrap_or(false) {
            commit_spin_edit(role, &proxies).await;
            return Ok(());
        }
        // Some toolkits reject SetTextContents but accept an insert at the
        // caret offset; clear-then-insert as a fallback.
        let off = match proxies.text().await {
            Ok(tp) => tp.caret_offset().await.unwrap_or(0),
            Err(_) => 0,
        };
        match editable_insert_length(toolkit.as_deref(), value) {
            Some(len) if et.insert_text(off, value, len).await.unwrap_or(false) => {
                commit_spin_edit(role, &proxies).await;
                return Ok(());
            }
            Some(_) => {}
            None => {
                tracing::debug!("toolkit unknown, no safe InsertText length for non-ASCII value")
            }
        }
    }
    if has_value {
        let v: f64 = value
            .parse()
            .map_err(|_| anyhow!("value '{value}' is not numeric for a Value element"))?;
        proxies
            .value()
            .await
            .map_err(|e| anyhow!("Value unavailable: {e}"))?
            .set_current_value(v)
            .await
            .map_err(|e| anyhow!("setCurrentValue failed: {e}"))?;
        return Ok(());
    }
    Err(anyhow!(
        "{NO_VALUE_ROUTE}: {label} exposes neither EditableText nor Value"
    ))
}

pub fn set_value(pid: u32, idx: usize, value: &str) -> Result<()> {
    bounded_for(
        INDEX_RESOLVE_BUDGET,
        async {
            let conn = shared_connection().await?;
            let visited = walk_before_write(collect_visited(conn, pid))
                .await?
                .ok_or_else(|| anyhow!("no AT-SPI application for pid {pid}"))?;
            let action_nodes: Vec<&Visited> = visited.iter().filter(|v| is_indexable(v)).collect();
            let target = action_nodes.get(idx).ok_or_else(|| {
                anyhow!("element {idx} not found (total: {})", action_nodes.len())
            })?;
            set_value_on(
                &target.acc,
                &target.role,
                target.has_value,
                value,
                &format!("element {idx}"),
            )
            .await
        },
        || {
            Err(anyhow!(
                "set_value timed out for pid {pid} (app unresponsive to AT-SPI)"
            ))
        },
    )
}

/// [`set_value`] on a snapshot-cached element identity (the exact object the
/// caller's `element_index` named, not the same ordinal in a fresh walk).
pub(crate) fn set_value_ref(object_ref: &ObjectRef, value: &str) -> Result<()> {
    bounded_for(
        REF_ACTION_BUDGET,
        async {
            let conn = shared_connection().await?;
            let (acc, role) = live_accessible(conn, object_ref).await?;
            let ifaces = match call(acc.get_interfaces()).await {
                Some(Ok(ifaces)) => ifaces,
                _ => return Err(anyhow!("cached element interfaces unavailable")),
            };
            set_value_on(
                &acc,
                &role,
                ifaces.contains(Interface::Value),
                value,
                "cached element",
            )
            .await
        },
        || Err(anyhow!("set_value (cached element) timed out")),
    )
}

#[cfg(test)]
mod pick_editable_tests {
    use super::{pick_editable_index, EditableFlags};

    const ENTRY: EditableFlags = EditableFlags {
        editable: true,
        focused: false,
        in_web_doc: false,
    };
    const PAGE_FIELD: EditableFlags = EditableFlags {
        in_web_doc: true,
        ..ENTRY
    };
    const LABEL: EditableFlags = EditableFlags {
        editable: false,
        ..ENTRY
    };

    fn pick(nodes: &[EditableFlags], complete: bool) -> Option<usize> {
        pick_editable_index(nodes.iter().copied(), complete)
    }

    #[test]
    fn a_reached_focused_editable_wins_on_any_walk() {
        let focused = EditableFlags {
            focused: true,
            ..PAGE_FIELD
        };
        let tree = [ENTRY, PAGE_FIELD, LABEL, focused];
        assert_eq!(pick(&tree, true), Some(3));
        assert_eq!(pick(&tree, false), Some(3));
    }

    #[test]
    fn a_partial_walk_writes_nowhere_but_the_focused_editable() {
        // The focused field may sit past where the walk stopped, so neither an
        // earlier page field nor an earlier entry is a safe target.
        assert_eq!(pick(&[ENTRY, LABEL, PAGE_FIELD], false), None);
        assert_eq!(pick(&[PAGE_FIELD], false), None);
        assert_eq!(pick(&[ENTRY], false), None);
    }

    #[test]
    fn a_complete_walk_without_focus_prefers_page_content_then_the_only_editable() {
        assert_eq!(pick(&[ENTRY, LABEL, PAGE_FIELD], true), Some(2));
        assert_eq!(pick(&[LABEL, ENTRY, LABEL], true), Some(1));
        assert_eq!(pick(&[LABEL], true), None);
    }

    #[test]
    fn several_editables_with_no_focus_and_no_page_content_pick_nothing() {
        // Geany: the toolbar search entry sorts above the document, and tree
        // order is not a reason to write into it.
        assert_eq!(pick(&[LABEL, ENTRY, ENTRY], true), None);
        assert_eq!(pick(&[ENTRY, ENTRY], true), None);
    }

    #[test]
    fn focus_on_a_non_editable_node_is_not_a_target() {
        let focused_label = EditableFlags {
            focused: true,
            ..LABEL
        };
        assert_eq!(pick(&[focused_label, PAGE_FIELD], false), None);
        assert_eq!(pick(&[focused_label, PAGE_FIELD], true), Some(1));
    }
}

#[cfg(test)]
mod editable_insert_length_tests {
    use super::{
        before_write_reserve, deadline_passed, editable_insert_length, walk_before_write,
        EDITABLE_WRITE_RESERVE, INPUT_QUERY_BUDGET, OP_DEADLINE,
    };
    use std::time::Duration;
    use tokio::time::{sleep, Instant};

    async fn answers_after(delay: Duration, toolkit: &str) -> Option<String> {
        sleep(delay).await;
        Some(toolkit.to_owned())
    }

    /// The `length` an `EditableText` write sends for `text`: the toolkit read
    /// within the reserve, then its unit.
    async fn length_for(
        text: &str,
        lookup: impl std::future::Future<Output = Option<String>>,
    ) -> Option<i32> {
        let toolkit = before_write_reserve(lookup).await.flatten();
        editable_insert_length(toolkit.as_deref(), text)
    }

    #[tokio::test(start_paused = true)]
    async fn a_delayed_lookup_sends_no_length_and_leaves_the_write_its_reserve() {
        let deadline = Instant::now() + Duration::from_millis(400);
        OP_DEADLINE
            .scope(deadline, async {
                let lookup = answers_after(Duration::from_secs(1), "GTK");
                assert_eq!(length_for("ñ🙂ab", lookup).await, None);
                assert_eq!(deadline - Instant::now(), EDITABLE_WRITE_RESERVE);
            })
            .await;
    }

    #[tokio::test(start_paused = true)]
    async fn a_walk_that_outlasts_the_budget_leaves_the_lookup_and_the_write_their_time() {
        let deadline = Instant::now() + INPUT_QUERY_BUDGET;
        OP_DEADLINE
            .scope(deadline, async {
                walk_before_write(async {
                    while !deadline_passed() {
                        sleep(Duration::from_millis(10)).await;
                    }
                })
                .await;
                assert!(!deadline_passed());
                let lookup = answers_after(Duration::from_millis(100), "Qt");
                assert_eq!(length_for("ñ🙂ab", lookup).await, Some(5));
                assert!(deadline - Instant::now() >= EDITABLE_WRITE_RESERVE);
            })
            .await;
    }

    #[tokio::test(start_paused = true)]
    async fn no_lookup_runs_when_only_the_reserve_is_left() {
        let deadline = Instant::now() + EDITABLE_WRITE_RESERVE;
        OP_DEADLINE
            .scope(deadline, async {
                let lookup = answers_after(Duration::ZERO, "GTK");
                assert_eq!(length_for("ñ🙂ab", lookup).await, None);
                assert_eq!(Instant::now() + EDITABLE_WRITE_RESERVE, deadline);
            })
            .await;
    }

    #[tokio::test(start_paused = true)]
    async fn a_failed_lookup_sends_no_length_for_non_ascii_text() {
        OP_DEADLINE
            .scope(Instant::now() + Duration::from_secs(1), async {
                let failed = async { None };
                assert_eq!(length_for("ñ🙂ab", failed).await, None);
            })
            .await;
    }

    #[tokio::test(start_paused = true)]
    async fn a_prompt_lookup_names_the_unit_and_ascii_needs_no_toolkit() {
        OP_DEADLINE
            .scope(Instant::now() + Duration::from_secs(1), async {
                let gtk = answers_after(Duration::from_millis(10), "GTK");
                assert_eq!(length_for("ñ🙂ab", gtk).await, Some(8));
                let qt = answers_after(Duration::from_millis(10), "Qt");
                assert_eq!(length_for("ñ🙂ab", qt).await, Some(5));
                let failed = async { None };
                assert_eq!(length_for("abc", failed).await, Some(3));
            })
            .await;
    }

    #[test]
    fn qt_gets_utf16_units_because_it_resizes_the_string_to_exactly_that() {
        // Measured on Qt 6: 4 drops the last character, 8 appends garbage.
        assert_eq!(editable_insert_length(Some("Qt"), "ñ🙂ab"), Some(5));
        assert_eq!(editable_insert_length(Some("qt"), "ok"), Some(2));
    }

    #[test]
    fn every_other_toolkit_gets_bytes() {
        for toolkit in ["GTK", "gail", "Chromium"] {
            assert_eq!(
                editable_insert_length(Some(toolkit), "ñ🙂ab"),
                Some(8),
                "{toolkit}"
            );
        }
    }

    #[test]
    fn an_unknown_toolkit_gets_no_length_for_text_the_units_disagree_on() {
        // GTK reads bytes (8) and Qt UTF-16 units (5): either guess breaks one.
        assert_eq!(editable_insert_length(None, "ñ🙂ab"), None);
        assert_eq!(editable_insert_length(None, "abc"), Some(3));
    }
}
