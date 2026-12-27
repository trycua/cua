// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Reading a written element back, and focus probes for key routes.

use super::*;

/// Poll `object_ref` briefly after an accepted AT-SPI text write and classify
/// whether `text` landed. Synchronous toolkits confirm on the first read with
/// no sleep; async toolkits (such as Firefox/Gecko e10s) are given up to
/// [`READBACK_SETTLE_BUDGET`] before a non-matching complete value is reported
/// as [`ReadbackVerdict::Mismatch`].
pub(crate) fn verify_typed_ref(
    object_ref: &ObjectRef,
    text: &str,
    before: &ReadbackValue,
) -> ReadbackVerdict {
    if text.trim().is_empty() {
        return ReadbackVerdict::Unverifiable;
    }
    bounded_for(
        REF_ACTION_BUDGET,
        async {
            let conn = shared_connection().await?;
            let (acc, role) = live_accessible(conn, object_ref).await?;
            let Some(Ok(ifaces)) = call(acc.get_interfaces()).await else {
                return Ok(ReadbackVerdict::Unverifiable);
            };
            let Some(Ok(proxies)) = call(acc.proxies()).await else {
                return Ok(ReadbackVerdict::Unverifiable);
            };
            let opts = ValueRead {
                value: ifaces.contains(Interface::Value),
                text: ifaces.contains(Interface::Text),
                selection: false,
                anchor_caret: true,
            };
            let budget = READBACK_SETTLE_BUDGET.min(remaining_budget());
            let mut changes = Changes::of(object_ref);
            Ok(poll_readback(
                text,
                before,
                budget,
                async |left| {
                    let bus = conn.connection();
                    changes.pause_on(bus, READBACK_POLL_INTERVAL, left).await;
                },
                || read_value_on(conn, &acc, &role, &proxies, None, opts),
            )
            .await)
        },
        || Ok(ReadbackVerdict::Unverifiable),
    )
    .unwrap_or(ReadbackVerdict::Unverifiable)
}

/// Resolve the unique AT-SPI top-level frame matching KWin window `(pid, xid)`.
///
/// Calling this before activation also initializes the shared AT-SPI connection
/// and focus tracker so subsequent `object:state-changed:focused` events are
/// recorded in [`focus_map`]. Returns `None` for popups, absent AT-SPI buses,
/// unregistered processes, timeouts, or ambiguous window titles.
pub(crate) fn resolve_kwin_frame_ref(pid: u32, xid: u64, budget: Duration) -> Option<ObjectRef> {
    if pid == 0
        || xid == 0
        || budget.is_zero()
        || crate::wayland::kwin_capture::popup_owner(xid).is_some()
    {
        return None;
    }
    bounded_for(
        budget,
        async {
            let Some(Ok(conn)) = call(shared_connection()).await else {
                return Ok(None);
            };
            let Ok(Some(resolved)) = resolve_app_for_pid(conn, pid, xid).await else {
                return Ok(None);
            };
            let Some(seeds) = (match resolved.children {
                Some(seeds) => Some(seeds),
                None => application_frames(&resolved.app).await,
            }) else {
                return Ok(None);
            };
            let ordinal = match resolved.scoped_frame {
                Some(ordinal) => ordinal,
                None => match resolve_window_frame(conn, pid, xid, &seeds).await {
                    Some(ordinal) => ordinal,
                    None => return Ok(None),
                },
            };
            let Some(frame) = seeds.get(ordinal) else {
                return Ok(None);
            };
            Ok(Some(ObjectRef {
                bus: frame.name.clone(),
                path: frame.path.clone(),
            }))
        },
        || Ok(None),
    )
    .ok()
    .flatten()
}

/// Most nodes a focus search reads under one frame.
pub(super) const FOCUS_SEARCH_CAP: usize = 256;

/// The first answer `accept` gives for a node reporting `FOCUSED`, searching
/// `frame` breadth-first within its own bus name and the operation deadline.
pub(super) async fn find_focused_in<T>(
    conn: &AccessibilityConnection,
    frame: RawObjectRef,
    accept: impl AsyncFn(&AccessibleProxy<'_>, &StateSet, &RawObjectRef) -> Option<T>,
) -> Option<T> {
    let bus = frame.name.clone();
    let mut seen = HashSet::from([frame.path.clone()]);
    let mut queue = std::collections::VecDeque::from([frame]);
    for _ in 0..FOCUS_SEARCH_CAP {
        if deadline_passed() {
            break;
        }
        let current = queue.pop_front()?;
        let Some(Ok(acc)) = call(accessible_for(conn, &current)).await else {
            continue;
        };
        if let Some(Ok(state)) = call(acc.get_state()).await {
            if state.contains(State::Focused) {
                if let Some(found) = accept(&acc, &state, &current).await {
                    return Some(found);
                }
            }
        }
        if let Some(Ok(children)) = call(acc.get_children()).await {
            let children = children.iter().filter_map(RawObjectRef::from_atspi);
            queue.extend(children.filter(|c| c.name == bus && seen.insert(c.path.clone())));
        }
    }
    None
}

/// Probe whether `frame` currently reports `State::Active` (or `State::Focused`),
/// or whether a verified descendant inside `frame` reports `State::Focused`.
///
/// Checks [`focus_map`] first (O(1)). When [`focus_map`] has no entry for the
/// application's bus (for example on cold start before `spawn_focus_tracker`
/// observes a focus transition), falls back to a tightly bounded BFS inside
/// `frame` so a live focused descendant does not report `Pending`.
pub(crate) fn probe_kwin_frame_focus(
    frame: &ObjectRef,
    budget: Duration,
) -> crate::kwin_input_ready::ClientFocus {
    probe_kwin_frame_focus_inner(frame, budget, true)
}

/// Perform a single bounded `GetState` round-trip against `frame` without
/// scanning descendants, so post-send focus-restore synchronization never walks
/// a large tree when the return value is unused.
pub(crate) fn sync_kwin_frame(frame: &ObjectRef, budget: Duration) {
    let _ = probe_kwin_frame_focus_inner(frame, budget, false);
}

pub(super) fn probe_kwin_frame_focus_inner(
    frame: &ObjectRef,
    budget: Duration,
    check_descendants: bool,
) -> crate::kwin_input_ready::ClientFocus {
    use crate::kwin_input_ready::ClientFocus;
    use std::sync::atomic::{AtomicBool, Ordering};

    if budget.is_zero() {
        return ClientFocus::Unresponsive;
    }
    let frame = frame.clone();
    // Once `frame`'s `GetState` replies, the client's event loop is proven
    // alive; a subsequent timeout while scanning descendants must report
    // `Pending` rather than falsely flagging a healthy client `Unresponsive`.
    let frame_answered = AtomicBool::new(false);
    let answered_ref = &frame_answered;
    bounded_for(
        budget,
        async move {
            let Some(Ok(conn)) = call(shared_connection()).await else {
                return Ok(ClientFocus::Unavailable);
            };
            let frame_raw = raw_ref(&frame);
            let Some(Ok(acc)) = call(accessible_for(conn, &frame_raw)).await else {
                return Ok(if deadline_passed() {
                    ClientFocus::Unresponsive
                } else {
                    ClientFocus::Unavailable
                });
            };
            match call(acc.get_state()).await {
                Some(Ok(state))
                    if state.contains(State::Active) || state.contains(State::Focused) =>
                {
                    return Ok(ClientFocus::Ready);
                }
                Some(Ok(_)) => answered_ref.store(true, Ordering::Relaxed),
                Some(Err(_)) => return Ok(ClientFocus::Unavailable),
                None => return Ok(ClientFocus::Unresponsive),
            }
            if !check_descendants {
                return Ok(ClientFocus::Pending);
            }
            let focused_path = focus_map().lock().unwrap().get(&frame.bus).cloned();
            if let Some(path) = focused_path {
                let node_raw = RawObjectRef {
                    name: frame.bus.clone(),
                    path: path.clone(),
                };
                if let Some(Ok(node_acc)) = call(accessible_for(conn, &node_raw)).await {
                    if matches!(call(node_acc.get_state()).await, Some(Ok(state)) if state.contains(State::Focused))
                        && (path == frame.path
                            || hit_test::is_ancestor_of(conn, &frame_raw, &node_raw).await)
                    {
                        return Ok(ClientFocus::Ready);
                    }
                }
            } else if !deadline_passed()
                && find_focused_in(conn, frame_raw.clone(), async |_, _, found| {
                    (found.path != frame_raw.path).then(|| {
                        note_focus_event(&frame_raw.name, &found.path, true);
                    })
                })
                .await
                .is_some()
            {
                return Ok(ClientFocus::Ready);
            }
            Ok(ClientFocus::Pending)
        },
        || {
            Ok(if frame_answered.load(Ordering::Relaxed) {
                ClientFocus::Pending
            } else {
                ClientFocus::Unresponsive
            })
        },
    )
    .unwrap_or(ClientFocus::Unavailable)
}

pub(super) async fn editable_readback_snapshot(
    conn: &AccessibilityConnection,
    acc: &AccessibleProxy<'_>,
    state: &atspi::StateSet,
    object_ref: ObjectRef,
) -> Option<WrittenEditable> {
    if !state.contains(State::Editable) {
        return None;
    }
    let role = accessible_role_name(acc).await.and_then(Result::ok)?;
    let role_lower = role.to_ascii_lowercase();
    if is_password_role(&role_lower) || is_terminal_role(&role_lower) {
        return None;
    }
    let ifaces = call(acc.get_interfaces()).await?.ok()?;
    let has_value = ifaces.contains(Interface::Value);
    let has_text = ifaces.contains(Interface::Text);
    if !has_value && !has_text {
        return None;
    }
    let opts = ValueRead {
        value: has_value,
        text: has_text,
        selection: false,
        anchor_caret: true,
    };
    let proxies = call(acc.proxies()).await?.ok()?;
    let before = read_value_on(conn, acc, &role, &proxies, None, opts).await;
    if matches!(before, ReadbackValue::Unavailable) {
        return None;
    }
    Some(WrittenEditable { object_ref, before })
}

/// Snapshot the current readable value of an explicit cached accessible if it
/// is a writable editable (non-password, non-terminal).
pub(crate) fn snapshot_editable_ref(
    object_ref: &ObjectRef,
    text: &str,
    budget: Duration,
) -> Option<WrittenEditable> {
    if budget.is_zero() || !cua_driver_core::typed_text::supports_key_readback(text) {
        return None;
    }
    let object_ref = object_ref.clone();
    bounded_for(
        budget,
        async move {
            let Some(Ok(conn)) = call(shared_connection()).await else {
                return Ok(None);
            };
            let raw = raw_ref(&object_ref);
            let Some(Ok(acc)) = call(accessible_for(conn, &raw)).await else {
                return Ok(None);
            };
            let Some(Ok(state)) = call(acc.get_state()).await else {
                return Ok(None);
            };
            Ok(editable_readback_snapshot(conn, &acc, &state, object_ref).await)
        },
        || Ok(None),
    )
    .ok()
    .flatten()
}

/// Snapshot the focused writable editable inside `frame` before sending keys.
///
/// Checks [`focus_map`] first (O(1)) and falls back to a tightly bounded BFS
/// strictly inside `frame` (at most 256 nodes within `budget`) when the focus
/// event log has no live entry. Never picks an unfocused editable.
pub(crate) fn snapshot_focused_editable_in_frame(
    frame: &ObjectRef,
    text: &str,
    budget: Duration,
) -> Option<WrittenEditable> {
    if budget.is_zero() || !cua_driver_core::typed_text::supports_key_readback(text) {
        return None;
    }
    let frame = frame.clone();
    bounded_for(
        budget,
        async move {
            let Some(Ok(conn)) = call(shared_connection()).await else {
                return Ok(None);
            };
            let frame_raw = raw_ref(&frame);
            let logged = focus_map().lock().unwrap().get(&frame.bus).cloned();
            if let Some(path) = logged {
                let node_raw = RawObjectRef {
                    name: frame.bus.clone(),
                    path: path.clone(),
                };
                if let Some(Ok(acc)) = call(accessible_for(conn, &node_raw)).await {
                    if let Some(Ok(state)) = call(acc.get_state()).await {
                        if state.contains(State::Focused)
                            && (path == frame.path
                                || hit_test::is_ancestor_of(conn, &frame_raw, &node_raw).await)
                        {
                            let oref = ObjectRef {
                                bus: frame.bus.clone(),
                                path: path.clone(),
                            };
                            let snapshot =
                                editable_readback_snapshot(conn, &acc, &state, oref).await;
                            if snapshot.is_some() || path != frame.path {
                                return Ok(snapshot);
                            }
                        }
                    }
                }
            }
            Ok(find_focused_in(conn, frame_raw, async |acc, state, found| {
                let oref = ObjectRef {
                    bus: found.name.clone(),
                    path: found.path.clone(),
                };
                editable_readback_snapshot(conn, acc, state, oref).await
            })
            .await)
        },
        || Ok(None),
    )
    .ok()
    .flatten()
}

/// Perform a single bounded read-back of `object_ref` without internal polling,
/// so callers on a blocking thread can interleave compositor focus checks
/// without blocking the single-threaded AT-SPI Tokio runtime.
pub(crate) fn read_readback_ref(object_ref: &ObjectRef, budget: Duration) -> ReadbackValue {
    if budget.is_zero() {
        return ReadbackValue::Unavailable;
    }
    let object_ref = object_ref.clone();
    bounded_for(
        budget,
        async move {
            let Some(Ok(conn)) = call(shared_connection()).await else {
                return Ok(ReadbackValue::Unavailable);
            };
            let (acc, role) = live_accessible(conn, &object_ref).await?;
            let Some(Ok(ifaces)) = call(acc.get_interfaces()).await else {
                return Ok(ReadbackValue::Unavailable);
            };
            let Some(Ok(proxies)) = call(acc.proxies()).await else {
                return Ok(ReadbackValue::Unavailable);
            };
            let opts = ValueRead {
                value: ifaces.contains(Interface::Value),
                text: ifaces.contains(Interface::Text),
                selection: false,
                anchor_caret: true,
            };
            Ok(read_value_on(conn, &acc, &role, &proxies, None, opts).await)
        },
        || Ok(ReadbackValue::Unavailable),
    )
    .unwrap_or(ReadbackValue::Unavailable)
}
