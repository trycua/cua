// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Proof that an element belongs to the window it is used for.

use super::*;

pub(super) const WINDOW_SCOPE_UNPROVEN: &str =
    "the accessibility frame of this GNOME window is unproven \
     and its process has other windows";
pub(super) const ELEMENT_OUTSIDE_WINDOW: &str = "element does not belong to the requested window";

/// A window-bound element request failed its window-membership proof. Callers
/// acting for an exact window refuse on it instead of acting elsewhere.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub(crate) struct WindowMembershipUnproven(pub(super) &'static str);

pub(crate) fn is_window_membership_unproven(error: &anyhow::Error) -> bool {
    error.downcast_ref::<WindowMembershipUnproven>().is_some()
}

/// The AT-SPI window list's handle for top-level `ordinal` of `pid`: stable,
/// non-zero and unique per (pid, ordinal).
pub(crate) fn accessibility_window_id(pid: u32, ordinal: usize) -> u64 {
    ((u64::from(pid) << 16) | ordinal as u64).max(1)
}

/// GNOME ties an AT-SPI top-level to a Shell window only through frame
/// correlation. Without it, a window-bound query would admit every same-PID
/// window's nodes and project them with the requested window's origin, so a
/// sibling's control could be hit-tested or bounded as the requested one.
///
/// A correlated `scoped_frame` is proof. Otherwise the attested Shell must
/// list exactly one window for the PID, the requested one. With no attested
/// Shell, a GNOME session proves nothing, except that the AT-SPI window list's
/// own handle for an application's first top-level names that top-level
/// (`accessibility_handle`). Compositors without a GNOME Shell keep their
/// route.
pub(crate) fn gnome_window_scope_proven(
    xid: u64,
    scoped_frame: Option<usize>,
    accessibility_handle: bool,
    gnome_session: impl FnOnce() -> bool,
    pid_shell_windows: impl FnOnce() -> Option<Vec<u64>>,
) -> bool {
    if xid == 0 || scoped_frame.is_some() {
        return true;
    }
    match pid_shell_windows() {
        Some(ids) => ids == [xid],
        None => accessibility_handle || !gnome_session(),
    }
}

/// Whether an application's lone AT-SPI top-level renders window `xid` on a
/// Wayland session outside Hyprland.
pub(crate) fn lone_top_level_renders(
    pid: u32,
    xid: u64,
    gnome_session: impl FnOnce() -> bool,
    pid_shell_windows: impl FnOnce() -> Option<Vec<u64>>,
) -> bool {
    gnome_window_scope_proven(
        xid,
        None,
        xid == accessibility_window_id(pid, 0),
        gnome_session,
        pid_shell_windows,
    )
}

pub(super) fn lone_top_level_proves_window(pid: u32, xid: u64) -> bool {
    lone_top_level_renders(
        pid,
        xid,
        crate::wayland::shell_helper::gnome_shell_session,
        || crate::wayland::shell_helper::trusted_top_level_ids_for_pid(pid),
    )
}

/// An element answers a window-bound query only from a proven window scope,
/// and only from that window's top-level when one was correlated.
pub(super) fn window_bound_element(
    element_frame: usize,
    scoped_frame: Option<usize>,
    scope_proven: impl FnOnce() -> bool,
) -> Result<()> {
    if !scope_proven() {
        return Err(WindowMembershipUnproven(WINDOW_SCOPE_UNPROVEN).into());
    }
    if scoped_frame.is_some_and(|scope| element_frame != scope) {
        return Err(WindowMembershipUnproven(ELEMENT_OUTSIDE_WINDOW).into());
    }
    Ok(())
}

/// The window-scope rule for a walk of window `xid`. X11 and Hyprland keep
/// their own routes.
pub(super) fn window_scope_proven(pid: u32, xid: u64, scoped_frame: Option<usize>) -> bool {
    if !crate::wayland::is_wayland() || crate::wayland::hyprland::is_session() {
        return true;
    }
    gnome_window_scope_proven(
        xid,
        scoped_frame,
        false,
        crate::wayland::shell_helper::gnome_shell_session,
        || crate::wayland::shell_helper::trusted_top_level_ids_for_pid(pid),
    )
}

/// [`window_scope_proven`] from async code. Cases that need no Shell query
/// answer at once; the rest run off the runtime and refuse on timeout.
pub(super) async fn window_scope_proven_async(
    pid: u32,
    xid: u64,
    scoped_frame: Option<usize>,
) -> bool {
    if xid == 0
        || scoped_frame.is_some()
        || !crate::wayland::is_wayland()
        || crate::wayland::hyprland::is_session()
    {
        return true;
    }
    bounded_blocking(move || window_scope_proven(pid, xid, scoped_frame))
        .await
        .unwrap_or(false)
}

/// [`window_bound_element`] where GNOME's rules apply: Wayland outside
/// Hyprland with an attested Shell helper or a GNOME session. X11, Hyprland
/// and compositors without a GNOME Shell keep their routes.
pub(super) fn gnome_window_bound_element(
    pid: u32,
    xid: u64,
    element_frame: usize,
    scoped_frame: Option<usize>,
) -> Result<()> {
    if xid == 0 || !crate::wayland::is_wayland() || crate::wayland::hyprland::is_session() {
        return Ok(());
    }
    let shell_windows = crate::wayland::shell_helper::trusted_top_level_ids_for_pid(pid);
    if shell_windows.is_none() && !crate::wayland::shell_helper::gnome_shell_session() {
        return Ok(());
    }
    window_bound_element(element_frame, scoped_frame, || {
        gnome_window_scope_proven(xid, scoped_frame, false, || true, || shell_windows)
    })
}

pub(super) async fn gnome_window_bound_element_async(
    pid: u32,
    xid: u64,
    element_frame: usize,
    scoped_frame: Option<usize>,
) -> Result<()> {
    if xid == 0 || !crate::wayland::is_wayland() || crate::wayland::hyprland::is_session() {
        return Ok(());
    }
    bounded_blocking(move || gnome_window_bound_element(pid, xid, element_frame, scoped_frame))
        .await
        .unwrap_or_else(|| {
            Err(WindowMembershipUnproven("the window-membership check timed out").into())
        })
}

/// Whether a snapshot of window `xid` may bind its elements to that window as
/// element tokens. Compositors addressed by exact window ids (Hyprland, niri)
/// need a correlated top-level, since an application-wide walk can include
/// another window of the same process. Elsewhere a native walk's correlated
/// top-level counts, or else the window-scope rule for an uncorrelated walk:
/// always on X11 and on compositors without a GNOME Shell, and on GNOME only
/// when the attested Shell lists exactly `xid` for the PID.
pub(crate) fn snapshot_binds_window(
    exact_window_ids: bool,
    window_scoped: bool,
    trusted: bool,
    unscoped_walk_proven: impl FnOnce() -> bool,
) -> bool {
    if exact_window_ids {
        return window_scoped;
    }
    (trusted && window_scoped) || unscoped_walk_proven()
}

pub(super) fn requires_frame_identity(xid: u64) -> bool {
    is_registration_window(xid) || crate::wayland::kwin_capture::listed(xid)
}

/// Whether a menu walk may act for the requested window. KWin and registration
/// ids need their own frame; other ids follow the window-scope rule, which
/// also admits a walk no single frame was correlated in.
pub(super) fn menu_scope_proven(
    exact_frame: bool,
    scoped_frame: Option<usize>,
    window_scope_proven: bool,
) -> bool {
    scoped_frame.is_some() || (!exact_frame && window_scope_proven)
}

pub(crate) fn snapshot_binds_window_for(
    pid: u32,
    xid: u64,
    window_scoped: bool,
    trusted: bool,
) -> bool {
    snapshot_binds_window(
        requires_frame_identity(xid)
            || crate::wayland::is_wayland()
                && (crate::wayland::hyprland::is_session() || crate::wayland::niri::is_session()),
        window_scoped,
        trusted,
        || window_scope_proven(pid, xid, None),
    )
}

/// The element a window-bound action names: an index into the walk the
/// action makes, or the AT-SPI identity a snapshot observed.
pub(crate) enum WindowElement {
    Index(usize),
    Identity(super::AtspiIdentity),
}

impl WindowElement {
    pub(super) fn find<'v, 'a>(&self, visited: &'v [Visited<'a>]) -> Option<&'v Visited<'a>> {
        match self {
            Self::Index(idx) => visited.iter().filter(|v| is_indexable(v)).nth(*idx),
            Self::Identity(identity) => visited
                .iter()
                .find(|v| v.identity.as_ref() == Some(identity)),
        }
    }
}

/// Membership of an element found at `element_frame` (`None` when the fresh
/// walk no longer has it) in a window-bound walk.
pub(crate) fn window_element_membership(
    element_frame: Option<usize>,
    scoped_frame: Option<usize>,
    scope_proven: impl FnOnce() -> bool,
) -> Result<()> {
    let frame = element_frame.ok_or(WindowMembershipUnproven(
        "the element is no longer in the application's accessibility tree",
    ))?;
    window_bound_element(frame, scoped_frame, scope_proven)
}

/// Check live membership and report whether this walk was scoped to a
/// window. A scoped walk orders the requested frame first, so its indices
/// can never be retried in an application-wide walk.
pub(crate) fn require_window_element(pid: u32, xid: u64, element: WindowElement) -> Result<bool> {
    let exact = requires_frame_identity(xid);
    let shell_windows = if exact {
        None
    } else {
        if xid == 0 || !crate::wayland::is_wayland() || crate::wayland::hyprland::is_session() {
            return Ok(false);
        }
        let windows = crate::wayland::shell_helper::trusted_top_level_ids_for_pid(pid);
        if windows.is_none() && !crate::wayland::shell_helper::gnome_shell_session() {
            return Ok(false);
        }
        windows
    };
    bounded_for(
        INDEX_RESOLVE_BUDGET,
        async move {
            let conn = shared_connection().await?;
            let Collected {
                visited,
                scoped_frame,
                ..
            } = collect_visited_bounded(conn, pid, xid, None, None)
                .await?
                .ok_or_else(|| anyhow!("no AT-SPI application for pid {pid}"))?;
            let element_frame = element.find(&visited).map(|v| v.frame_ordinal);
            window_element_membership(element_frame, scoped_frame, || {
                if exact {
                    scoped_frame.is_some()
                } else {
                    gnome_window_scope_proven(xid, scoped_frame, false, || true, || shell_windows)
                }
            })?;
            Ok(true)
        },
        || {
            Err(WindowMembershipUnproven(
                "the window-membership walk timed out (app unresponsive to AT-SPI)",
            )
            .into())
        },
    )
}

#[cfg(test)]
mod window_scope_tests {
    use super::{
        accessibility_window_id, gnome_window_scope_proven, lone_top_level_renders,
        project_screen_extents, scoped_component_nodes, select_click_target, window_bound_element,
        ELEMENT_OUTSIDE_WINDOW, WINDOW_SCOPE_UNPROVEN,
    };

    /// `(frame_ordinal, has_component, window-local extents)`.
    type Node = (usize, bool, (i32, i32, i32, i32));

    // One PID owns Shell windows 1 (sibling A, AT-SPI frame 0) and 2
    // (requested B, frame 1). Both frames have a button at window-local
    // (10,10); B sits at compositor origin (600,0).
    const PID: u32 = 6079;
    const SIBLING_A: u64 = 1;
    const REQUESTED_B: u64 = 2;
    const NODES: [Node; 2] = [(0, true, (10, 10, 20, 20)), (1, true, (10, 10, 40, 40))];
    const B_ORIGIN: (i32, i32) = (600, 0);

    fn project(
        nodes: &[Node],
        scoped_frame: Option<usize>,
    ) -> Vec<(usize, i32, i32, u32, u32, bool)> {
        scoped_component_nodes(nodes, scoped_frame, |node| (node.0, node.1))
            .filter_map(|(idx, node)| {
                project_screen_extents(node.2, B_ORIGIN, None)
                    .map(|(x, y, w, h)| (idx, x, y, w, h, false))
            })
            .collect()
    }

    /// `perform_action_at_screen_point` on window B in a GNOME session: the
    /// scope gate, then the projection of admitted nodes with B's origin,
    /// then the hit-test.
    fn click_b(
        nodes: &[Node],
        scoped_frame: Option<usize>,
        pid_shell_windows: Option<Vec<u64>>,
        x: i32,
        y: i32,
    ) -> Result<Option<usize>, &'static str> {
        if !gnome_window_scope_proven(
            REQUESTED_B,
            scoped_frame,
            false,
            || true,
            || pid_shell_windows,
        ) {
            return Err(WINDOW_SCOPE_UNPROVEN);
        }
        Ok(select_click_target(&project(nodes, scoped_frame), x, y))
    }

    #[test]
    fn unresolved_frame_with_a_same_pid_sibling_refuses() {
        for shell_windows in [
            Some(vec![SIBLING_A, REQUESTED_B]),
            Some(vec![REQUESTED_B, SIBLING_A]),
            Some(vec![REQUESTED_B, REQUESTED_B]),
            Some(vec![SIBLING_A]),
            Some(vec![]),
            None,
        ] {
            assert_eq!(
                click_b(&NODES, None, shell_windows.clone(), 615, 15),
                Err(WINDOW_SCOPE_UNPROVEN),
                "{shell_windows:?}"
            );
        }
    }

    #[test]
    fn proven_scope_selects_the_requested_window() {
        assert_eq!(
            click_b(&NODES, Some(1), Some(vec![SIBLING_A, REQUESTED_B]), 615, 15),
            Ok(Some(1))
        );
    }

    #[test]
    fn a_single_shell_window_keeps_the_unscoped_walk() {
        // One Shell window whose app publishes a second top-level (a popover)
        // that frame correlation cannot place.
        let nodes = [(0, true, (10, 10, 40, 40)), (1, true, (200, 200, 30, 30))];
        let single = Some(vec![REQUESTED_B]);
        assert_eq!(click_b(&nodes, None, single.clone(), 615, 15), Ok(Some(0)));
        assert_eq!(click_b(&nodes, None, single, 815, 215), Ok(Some(1)));
    }

    #[test]
    fn element_bounds_apply_the_same_rule() {
        let siblings = || {
            gnome_window_scope_proven(
                REQUESTED_B,
                None,
                false,
                || true,
                || Some(vec![SIBLING_A, REQUESTED_B]),
            )
        };
        for frame in [0, 1] {
            assert_eq!(
                window_bound_element(frame, None, siblings)
                    .unwrap_err()
                    .to_string(),
                WINDOW_SCOPE_UNPROVEN
            );
        }

        let correlated = || {
            gnome_window_scope_proven(
                REQUESTED_B,
                Some(1),
                false,
                || panic!("a correlated frame needs no session check"),
                || panic!("a correlated frame needs no Shell window list"),
            )
        };
        assert!(window_bound_element(1, Some(1), correlated).is_ok());
        assert_eq!(
            window_bound_element(0, Some(1), correlated)
                .unwrap_err()
                .to_string(),
            ELEMENT_OUTSIDE_WINDOW
        );

        let single = || {
            gnome_window_scope_proven(
                REQUESTED_B,
                None,
                false,
                || true,
                || Some(vec![REQUESTED_B]),
            )
        };
        assert!(window_bound_element(0, None, single).is_ok());

        // No window context keeps application-wide bounds.
        assert!(gnome_window_scope_proven(
            0,
            None,
            false,
            || panic!("no window, no session check"),
            || panic!("no window, no Shell query")
        ));
    }

    #[test]
    fn the_rule_follows_the_attested_shell_not_the_desktop_name() {
        // An attested Shell applies the rule whatever the session reports.
        let siblings = Some(vec![SIBLING_A, REQUESTED_B]);
        assert!(!gnome_window_scope_proven(
            REQUESTED_B,
            None,
            false,
            || false,
            || siblings
        ));
        // GNOME without an attested Shell refuses; compositors without a
        // GNOME Shell keep their own route.
        assert!(!gnome_window_scope_proven(
            REQUESTED_B,
            None,
            false,
            || true,
            || None
        ));
        assert!(gnome_window_scope_proven(
            REQUESTED_B,
            None,
            false,
            || false,
            || None
        ));
    }

    // AT-SPI exports one top-level (frame 0) for the PID. Window B's tree is
    // not exported, so when the Shell also lists sibling A, that top-level is
    // A's; its button at window-local (10,10) sits under B's click (615,15).
    const LONE_TOP_LEVEL: [Node; 1] = [(0, true, (10, 10, 20, 20))];

    /// `resolve_window_frame` for `xid` on a Wayland session outside
    /// Hyprland. Geometry correlation adds nothing: a Shell stable sequence
    /// names no X11 window.
    fn resolve(
        xid: u64,
        top_levels: usize,
        gnome_session: bool,
        pid_shell_windows: Option<Vec<u64>>,
    ) -> Option<usize> {
        (top_levels == 1
            && lone_top_level_renders(PID, xid, || gnome_session, || pid_shell_windows))
        .then_some(0)
    }

    /// `element_bounds_by_walk` for an element of `frame` in B on GNOME.
    fn bounds_b(
        frame: usize,
        scoped_frame: Option<usize>,
        pid_shell_windows: Option<Vec<u64>>,
    ) -> Result<(), String> {
        window_bound_element(frame, scoped_frame, || {
            gnome_window_scope_proven(
                REQUESTED_B,
                scoped_frame,
                false,
                || true,
                || pid_shell_windows,
            )
        })
        .map_err(|error| error.to_string())
    }

    #[test]
    fn a_lone_top_level_proves_nothing_while_the_shell_lists_another_window() {
        for shell_windows in [
            vec![SIBLING_A, REQUESTED_B],
            vec![REQUESTED_B, SIBLING_A],
            vec![REQUESTED_B, REQUESTED_B],
            vec![SIBLING_A],
            vec![],
        ] {
            let scope = resolve(REQUESTED_B, 1, true, Some(shell_windows.clone()));
            assert_eq!(scope, None, "{shell_windows:?}");
            assert_eq!(
                click_b(&LONE_TOP_LEVEL, scope, Some(shell_windows.clone()), 615, 15),
                Err(WINDOW_SCOPE_UNPROVEN),
                "{shell_windows:?}"
            );
            assert_eq!(
                bounds_b(0, scope, Some(shell_windows.clone())),
                Err(WINDOW_SCOPE_UNPROVEN.to_owned()),
                "{shell_windows:?}"
            );
            // The attested Shell decides even when the session check says
            // the compositor is not GNOME.
            assert_eq!(
                resolve(REQUESTED_B, 1, false, Some(shell_windows.clone())),
                None,
                "{shell_windows:?}"
            );
        }
        // The AT-SPI handle for frame 0 is no proof while a Shell answers.
        let handle = accessibility_window_id(PID, 0);
        assert_eq!(resolve(handle, 1, true, Some(vec![SIBLING_A])), None);
    }

    #[test]
    fn a_lone_top_level_resolves_when_the_shell_lists_only_the_requested_window() {
        let only_b = Some(vec![REQUESTED_B]);
        let scope = resolve(REQUESTED_B, 1, true, only_b.clone());
        assert_eq!(scope, Some(0));
        assert_eq!(
            click_b(&LONE_TOP_LEVEL, scope, only_b.clone(), 615, 15),
            Ok(Some(0))
        );
        assert_eq!(bounds_b(0, scope, only_b), Ok(()));
    }

    #[test]
    fn without_an_attested_shell_gnome_trusts_only_the_accessibility_handle() {
        // A Shell sequence ID while no attested Shell answers proves nothing.
        let scope = resolve(REQUESTED_B, 1, true, None);
        assert_eq!(scope, None);
        assert_eq!(
            click_b(&LONE_TOP_LEVEL, scope, None, 615, 15),
            Err(WINDOW_SCOPE_UNPROVEN)
        );
        assert_eq!(
            bounds_b(0, scope, None),
            Err(WINDOW_SCOPE_UNPROVEN.to_owned())
        );
        // The AT-SPI window list's own handle for the PID's first top-level
        // names it, so a single-window app keeps working without the helper.
        assert_eq!(
            resolve(accessibility_window_id(PID, 0), 1, true, None),
            Some(0)
        );
        assert_eq!(
            resolve(accessibility_window_id(PID, 1), 1, true, None),
            None
        );
        assert_eq!(
            resolve(accessibility_window_id(PID + 1, 0), 1, true, None),
            None
        );
    }

    #[test]
    fn other_sessions_keep_the_lone_top_level_route() {
        // Sway and KDE have no GNOME session and no Shell helper.
        assert_eq!(resolve(REQUESTED_B, 1, false, None), Some(0));
    }

    #[test]
    fn accessibility_handles_match_the_window_list() {
        assert_eq!(accessibility_window_id(6079, 0), 6079 << 16);
        assert_eq!(accessibility_window_id(6079, 3), (6079 << 16) | 3);
        assert_eq!(accessibility_window_id(0, 0), 1);
    }
}

#[cfg(test)]
mod token_scope_tests {
    use super::{
        gnome_window_scope_proven, is_window_membership_unproven, lone_top_level_renders,
        menu_scope_proven, snapshot_binds_window, window_element_membership,
        ELEMENT_OUTSIDE_WINDOW, WINDOW_SCOPE_UNPROVEN,
    };

    // One PID owns Shell windows A and B; `get_window_state` reads B.
    const PID: u32 = 6079;
    const SIBLING_A: u64 = 1;
    const REQUESTED_B: u64 = 2;

    /// The binding decision `get_window_state` makes for B on GNOME with an
    /// attested Shell: the walk's frame resolution, then the token rule.
    fn binds_b(shell_windows: &[u64], top_levels: usize) -> bool {
        let shell = || Some(shell_windows.to_vec());
        let window_scoped =
            top_levels == 1 && lone_top_level_renders(PID, REQUESTED_B, || true, shell);
        snapshot_binds_window(false, window_scoped, true, || {
            gnome_window_scope_proven(REQUESTED_B, None, false, || true, shell)
        })
    }

    #[test]
    fn a_menu_walk_without_a_frame_follows_the_window_scope_rule() {
        let proven = |gnome: bool, shell: Option<Vec<u64>>| {
            gnome_window_scope_proven(REQUESTED_B, None, false, || gnome, || shell)
        };
        let lone = proven(true, Some(vec![REQUESTED_B]));
        assert!(menu_scope_proven(false, None, lone));
        assert!(menu_scope_proven(false, None, proven(false, None)));
        let sibling = proven(true, Some(vec![SIBLING_A, REQUESTED_B]));
        assert!(!menu_scope_proven(false, None, sibling));
        assert!(!menu_scope_proven(false, None, proven(true, None)));
        // A KWin or registration id needs its own frame whatever the session.
        assert!(!menu_scope_proven(true, None, true));
        assert!(menu_scope_proven(true, Some(1), true));
    }

    #[test]
    fn an_unproven_gnome_snapshot_binds_no_tokens() {
        for (shell_windows, top_levels) in [
            (&[SIBLING_A, REQUESTED_B][..], 1),
            (&[REQUESTED_B, SIBLING_A][..], 1),
            (&[SIBLING_A, REQUESTED_B][..], 2),
            (&[SIBLING_A][..], 1),
            (&[][..], 1),
        ] {
            assert!(
                !binds_b(shell_windows, top_levels),
                "{shell_windows:?} with {top_levels} top-level(s)"
            );
        }
    }

    #[test]
    fn a_single_window_snapshot_binds() {
        assert!(binds_b(&[REQUESTED_B], 1));
        // A popover top-level beside the window: the Shell still vouches.
        assert!(binds_b(&[REQUESTED_B], 2));
    }

    #[test]
    fn x11_hyprland_and_other_compositors_bind_as_before() {
        for window_scoped in [false, true] {
            for trusted in [false, true] {
                // X11 and compositors without a GNOME Shell: the uncorrelated
                // walk rule holds, so the previous `true` stands.
                assert!(snapshot_binds_window(false, window_scoped, trusted, || {
                    gnome_window_scope_proven(REQUESTED_B, None, false, || false, || None)
                }));
                // Hyprland and niri keep their correlated-top-level rule.
                assert_eq!(
                    snapshot_binds_window(true, window_scoped, trusted, || {
                        panic!("exact-id compositors ask no Shell")
                    }),
                    window_scoped
                );
            }
        }
    }

    #[test]
    fn action_time_membership_uses_the_bounds_rule() {
        let proven = |scoped: Option<usize>, shell: Vec<u64>| {
            move || gnome_window_scope_proven(REQUESTED_B, scoped, false, || true, || Some(shell))
        };
        let gone = window_element_membership(None, Some(0), || true).unwrap_err();
        assert!(is_window_membership_unproven(&gone));
        let sibling =
            window_element_membership(Some(0), None, proven(None, vec![SIBLING_A, REQUESTED_B]))
                .unwrap_err();
        assert!(is_window_membership_unproven(&sibling));
        assert_eq!(sibling.to_string(), WINDOW_SCOPE_UNPROVEN);
        let outside = window_element_membership(
            Some(0),
            Some(1),
            proven(Some(1), vec![SIBLING_A, REQUESTED_B]),
        )
        .unwrap_err();
        assert!(is_window_membership_unproven(&outside));
        assert_eq!(outside.to_string(), ELEMENT_OUTSIDE_WINDOW);
        assert!(window_element_membership(
            Some(1),
            Some(1),
            proven(Some(1), vec![SIBLING_A, REQUESTED_B])
        )
        .is_ok());
        assert!(window_element_membership(Some(0), None, proven(None, vec![REQUESTED_B])).is_ok());
    }
}
