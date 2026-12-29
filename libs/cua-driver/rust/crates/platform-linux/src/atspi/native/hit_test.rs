// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Point ownership for element clicks.
//!
//! A snapshot frame is where the toolkit *said* an element is; a real pointer
//! press lands on whatever the toolkit *draws* there. The two disagree when a
//! view that is not on screen still reports its rows with frames: Qt's
//! `QAccessibleTableCell::state()` never derives `invisible` from its view, so
//! the QListView of a QFileDialog in Detail mode (a QStackedWidget page that is
//! not current) lists every row over the visible QTreeView. Pressing the
//! list-row centre hit the tree's "Name" column header and flipped the sort
//! order instead of selecting the file (VLC "Convert / Save", round 7).
//!
//! Before a press, ask the toolkit's own `GetAccessibleAtPoint` who owns the
//! resolved point. The observed object (or an ancestor of the deepest hit)
//! owning it means the press is honest. Otherwise look for the same-named
//! selectable item of the table-like container the point really belongs to
//! (the visible tree row) and press that; failing that the caller falls back
//! to the element's AT-SPI action or refuses with the owner named.

use super::*;

/// The accessible that owns a screen point, as the toolkit answers it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PointOwner {
    pub object_ref: ObjectRef,
    pub role: String,
    pub name: String,
}

impl PointOwner {
    /// `tree item "Desktop"` / `column header` (unnamed).
    pub fn describe(&self) -> String {
        if self.name.is_empty() {
            format!("{} (unnamed)", self.role)
        } else {
            format!("{} \"{}\"", self.role, self.name)
        }
    }
}

/// What a hit-test of an element's press point found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PointOwnership {
    /// The element itself, or one of its descendants, owns the point.
    Owned,
    /// Another object owns the point, but a same-named selectable item of a
    /// table-like container on the owner's chain has a point of its own.
    Redirect {
        owner: PointOwner,
        target: PointOwner,
        /// Screen centre of `target`.
        screen_point: (i32, i32),
    },
    /// Another object owns the point and no equivalent item was found.
    Mismatch { owner: PointOwner },
    /// The toolkit could not be asked (Wayland, no application, no
    /// `GetAccessibleAtPoint` answer, timeout): the press proceeds unchecked.
    Unknown,
}

/// Rows of a table-like container the name lookup may redirect to.
fn is_row_container_role(role_lower: &str) -> bool {
    matches!(role_lower, "tree" | "tree table" | "table" | "list")
}

/// Children a redirect lookup reads from one container at most.
const REDIRECT_CHILDREN_CAP: usize = 512;

async fn describe_node(node: &HitNode<'_>) -> PointOwner {
    let role = accessible_role_name(&node.acc)
        .await
        .and_then(Result::ok)
        .unwrap_or_default();
    let name = call(node.acc.name())
        .await
        .and_then(Result::ok)
        .unwrap_or_default();
    PointOwner {
        object_ref: ObjectRef {
            bus: node.oref.name.clone(),
            path: node.oref.path.clone(),
        },
        role,
        name,
    }
}

/// The same-named selectable item among the children of the table-like
/// containers on `chain` (deepest first), with its trusted screen centre.
async fn same_named_item_on_chain(
    conn: &AccessibilityConnection,
    chain: &[HitNode<'_>],
    name: &str,
    display: Option<(u32, u32)>,
) -> Option<(PointOwner, (i32, i32))> {
    for node in chain.iter().rev().skip(1) {
        let Some(Ok(role)) = accessible_role_name(&node.acc).await else {
            continue;
        };
        if !is_row_container_role(&role.trim().to_ascii_lowercase()) {
            continue;
        }
        let Some(children) = hit_children(conn.connection(), &node.oref).await else {
            continue;
        };
        for child in children.iter().take(REDIRECT_CHILDREN_CAP) {
            let Some(Ok(acc)) = call(accessible_for(conn, child)).await else {
                continue;
            };
            let Some(Ok(child_name)) = call(acc.name()).await else {
                continue;
            };
            if child_name != name {
                continue;
            }
            let Some(Ok(child_role)) = accessible_role_name(&acc).await else {
                continue;
            };
            if !is_selectable_item_role(&child_role) {
                continue;
            }
            let Some(Ok(proxies)) = call(acc.proxies()).await else {
                continue;
            };
            let Some(Ok(component)) = call(proxies.component()).await else {
                continue;
            };
            let Some(Ok(raw)) = call(component.get_extents(CoordType::Screen)).await else {
                continue;
            };
            if !screen_extents_trusted(raw, display) || raw.2 <= 0 || raw.3 <= 0 {
                continue;
            }
            let centre = (raw.0 + raw.2 / 2, raw.1 + raw.3 / 2);
            return Some((
                PointOwner {
                    object_ref: ObjectRef {
                        bus: child.name.clone(),
                        path: child.path.clone(),
                    },
                    role: child_role,
                    name: child_name,
                },
                centre,
            ));
        }
    }
    None
}

/// Screen point to toolkit `Window` coordinates for `GetAccessibleAtPoint`.
///
/// GTK4 snapshot frames are `screen = client_origin + gtk_inset + window_xy`
/// (`window_to_screen_offset`): `GetExtents(Screen)` collapses to `(0, 0)`, so
/// the driver rebuilds them from `CoordType::Window` plus `_GTK_FRAME_EXTENTS`.
/// Asking at-point with only `client_origin` subtracted lands one shadow away,
/// on the neighbouring control — GNOME Calculator's "1" was reported as owned
/// by the "." label, and the press was refused. Drop the inset when that
/// collapse is what the snapshot used. Trusted Screen extents (GTK3, Qt, GTK
/// 4.6) were stored unchanged, so `screen_extents_collapsed` stays false and
/// the inset is not removed from a point that never had it added.
#[cfg(test)]
fn window_coords_for_hit(
    screen: (i32, i32),
    client_origin: (i32, i32),
    gtk_inset: Option<(i32, i32)>,
    screen_extents_collapsed: bool,
) -> (i32, i32) {
    resolve_x11_hit_window_coords(
        screen,
        client_origin,
        gtk_inset,
        screen_extents_collapsed,
        None,
    )
}

/// `true` when this element's `GetExtents(Screen)` is the GTK4 `(0, 0)`
/// collapse (or otherwise unusable): the snapshot then rebuilt the frame from
/// `Window` coordinates plus `_GTK_FRAME_EXTENTS`. A failed query returns
/// `false`. Subtracting an inset we did not confirm would move a correct
/// GTK3/Qt point onto a neighbour.
async fn gtk_screen_extents_collapsed(
    conn: &AccessibilityConnection,
    observed: &RawObjectRef,
    display: Option<(u32, u32)>,
) -> bool {
    let Some(Ok(acc)) = call(accessible_for(conn, observed)).await else {
        return false;
    };
    let Some(Ok(proxies)) = call(acc.proxies()).await else {
        return false;
    };
    let Some(Ok(component)) = call(proxies.component()).await else {
        return false;
    };
    let Some(Ok(raw)) = call(component.get_extents(CoordType::Screen)).await else {
        return false;
    };
    !screen_extents_trusted(raw, display)
}

/// Who owns screen point `(sx, sy)` of window `xid` in `pid`'s application,
/// relative to the snapshot object `observed` a click is about to press.
/// Blocking; bounded by [`INPUT_QUERY_BUDGET`]. Never errors: an unanswered
/// question is [`PointOwnership::Unknown`].
pub fn point_ownership(
    pid: u32,
    xid: u64,
    observed: &ObjectRef,
    sx: i32,
    sy: i32,
) -> PointOwnership {
    if crate::wayland::is_wayland() {
        return PointOwnership::Unknown;
    }
    // Read on this blocking thread. The async hit-test below only consumes it.
    let Some(X11WindowGeometry {
        geometry: x11_window,
        extents: gtk_extents,
    }) = x11_window_geometry_and_gtk_extents(xid)
    else {
        return PointOwnership::Unknown;
    };
    let client_origin = (x11_window.0, x11_window.1);
    let display = x11_display_size();
    let observed_raw = raw_ref(observed);
    let result: Result<PointOwnership> = bounded_for(
        INPUT_QUERY_BUDGET,
        async {
            let conn = shared_connection().await?;
            let Some(app) = app_for_pid(conn, pid).await? else {
                return Ok(PointOwnership::Unknown);
            };
            let seeds: Vec<RawObjectRef> = match call(app.get_children()).await {
                Some(Ok(children)) => children
                    .into_iter()
                    .filter_map(|child| RawObjectRef::from_atspi(&child))
                    .collect(),
                _ => return Ok(PointOwnership::Unknown),
            };
            let scoped = resolve_window_frame(conn, pid, xid, &seeds).await;
            // GTK is not a frame-coordinate toolkit, so the VCL rebase below is
            // a no-op there and the CSD inverse above it does not disturb VCL
            // (LibreOffice has no `_GTK_FRAME_EXTENTS`).
            let collapsed = gtk_extents.is_some()
                && gtk_screen_extents_collapsed(conn, &observed_raw, display).await;
            let resolved = match (gtk_extents, scoped.and_then(|ordinal| seeds.get(ordinal))) {
                (Some(extents), Some(seed)) => match call(accessible_for(conn, seed)).await {
                    Some(Ok(frame)) => {
                        resolve_x11_frame_offset(&frame, x11_window, extents, display).await
                    }
                    _ => None,
                },
                _ => None,
            };
            let gtk_inset = gtk_extents.map(|e| e.clamped_inset(x11_window.2, x11_window.3));
            let (win_x, win_y) = resolve_x11_hit_window_coords(
                (sx, sy),
                client_origin,
                gtk_inset,
                collapsed,
                resolved,
            );
            let (hit_x, hit_y) = match scoped {
                Some(ordinal) => {
                    let frame_origin = decoration_frame_origin(conn, &app, &seeds[ordinal]).await;
                    at_point_toolkit_coords((win_x, win_y), Some(client_origin), frame_origin)
                }
                None => (win_x, win_y),
            };
            let ordered: Vec<RawObjectRef> = match scoped {
                Some(ordinal) => seeds.get(ordinal).cloned().into_iter().collect(),
                None => seeds,
            };
            let stacking = SiblingStacking::of_app(&app).await;
            for seed in ordered {
                let chain = descend_at_point(conn, seed, hit_x, hit_y, stacking).await;
                if chain.len() <= 1 {
                    continue;
                }
                if chain.iter().any(|node| node.oref == observed_raw) {
                    return Ok(PointOwnership::Owned);
                }
                let deepest = chain.last().expect("chain has more than one node");
                // The toolkit stopped at one of the target's own containers
                // (a web document answers with its `panel` / `filler`): it
                // cannot resolve the point any deeper, which is not evidence
                // that a different control owns it.
                if is_ancestor_of(conn, &deepest.oref, &observed_raw).await {
                    return Ok(PointOwnership::Unknown);
                }
                // GTK4 buttons wrap a slightly smaller inner label, and
                // GetAccessibleAtPoint returns that label without the button
                // on the descent chain. The label is still inside the control
                // the snapshot named, so the press is honest. A sibling (the
                // "." next to "1") is not an ancestor match and stays a mismatch.
                if is_ancestor_of(conn, &observed_raw, &deepest.oref).await {
                    return Ok(PointOwnership::Owned);
                }
                let owner = describe_node(deepest).await;
                let observed_name = match call(accessible_for(conn, &observed_raw)).await {
                    Some(Ok(acc)) => call(acc.name())
                        .await
                        .and_then(Result::ok)
                        .unwrap_or_default(),
                    _ => String::new(),
                };
                if !observed_name.is_empty() {
                    if let Some((target, screen_point)) =
                        same_named_item_on_chain(conn, &chain, &observed_name, display).await
                    {
                        if target.object_ref != observed.clone() {
                            return Ok(PointOwnership::Redirect {
                                owner,
                                target,
                                screen_point,
                            });
                        }
                    }
                }
                return Ok(PointOwnership::Mismatch { owner });
            }
            Ok(PointOwnership::Unknown)
        },
        || Ok(PointOwnership::Unknown),
    );
    result.unwrap_or(PointOwnership::Unknown)
}

/// Whether `ancestor` is on `node`'s parent chain (bounded).
pub(super) async fn is_ancestor_of(
    conn: &AccessibilityConnection,
    ancestor: &RawObjectRef,
    node: &RawObjectRef,
) -> bool {
    let same = |a: &RawObjectRef, b: &RawObjectRef| a.name == b.name && a.path == b.path;
    let mut current = node.clone();
    for _ in 0..32 {
        let Some(Ok(acc)) = call(accessible_for(conn, &current)).await else {
            return false;
        };
        let Some(Ok(parent)) = call(acc.parent()).await else {
            return false;
        };
        let Some(parent) = RawObjectRef::from_atspi(&parent) else {
            return false;
        };
        if same(&parent, ancestor) {
            return true;
        }
        if same(&parent, &current) {
            return false;
        }
        current = parent;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gtk4_csd_inset_comes_back_off_a_collapsed_screen_point() {
        // `_GTK_FRAME_EXTENTS` left/top of 61/55 (the parser fixture) and a
        // GNOME calculator button about 64×44. Snapshot stored
        // screen = client + inset + window. At-point must recover window.
        assert_eq!(
            window_coords_for_hit((504, 506), (400, 40), Some((61, 55)), true),
            (43, 411)
        );
    }

    #[test]
    fn trusted_screen_extents_do_not_subtract_the_gtk_inset() {
        // GTK3 / Qt / GTK 4.6 keep the real Screen extent. Removing the shadow
        // would slide the press onto the next control.
        assert_eq!(
            window_coords_for_hit((504, 506), (400, 40), Some((61, 55)), false),
            (104, 466)
        );
        assert_eq!(
            window_coords_for_hit((504, 506), (400, 40), None, true),
            (104, 466)
        );
    }

    #[test]
    fn no_display_is_unknown_not_an_error() {
        let observed = ObjectRef {
            bus: ":1.9".into(),
            path: "/org/a11y/atspi/accessible/1".into(),
        };
        let display = crate::test_env::unreachable_x11_display();
        let ownership = point_ownership(1, 0x1234, &observed, 10, 10);
        drop(display);
        assert_eq!(ownership, PointOwnership::Unknown);
    }
}
