// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! AT-SPI element cache for Linux.
//!
//! Two views of the same `get_window_state` snapshot live here:
//!
//! 1. [`AtspiSnapshot`], the [`SnapshotPayload`] published into the runtime
//!    snapshot store (`cua_driver_core::snapshot_store`). An `element_token`
//!    resolves through it to a [`CachedElement`]: the
//!    element's proven AT-SPI identity ([`AtspiIdentity`]) plus what a later
//!    per-index action needs to act WITHOUT re-walking the application (its
//!    D-Bus address ([`native::ObjectRef`]), role, and the screen frame the
//!    snapshot reported). Re-walking large trees (LibreOffice, GIMP, Nautilus)
//!    was the multi-second stall behind every element-index click.
//!
//! 2. A process-global (pid, WindowKey) side index over the same elements, so the
//!    free functions in `atspi` (perform_action, get_element_bounds,
//!    perform_action_at_point_in, ...) can consult the last snapshot by window
//!    without the tool state threaded through every input path.
//!
//! Membership follows the runtime cache rule: only nodes with an
//! `element_index` AND a proven identity are addressable. An unproven
//! identity (a well-known bus name whose owner could not be pinned) is
//! discovery-only.

use super::native::{self, ObjectRef};
use super::{AtspiIdentity, AtspiNode, Grounding, LocalRect};
use crate::inventory::{self, Placement, WindowBasis, WindowKey};
use anyhow::{ensure, Context};
use cua_driver_core::snapshot_store::{SnapshotPayload, SnapshotStore};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct CacheKey {
    pid: u32,
    window: WindowKey,
}

#[derive(Debug, Clone)]
pub(crate) struct ElementFrame {
    basis: Arc<WindowBasis>,
    local: LocalRect,
}

impl ElementFrame {
    fn live(&self, pid: u32, xid: Option<u64>) -> anyhow::Result<inventory::WindowRecord> {
        let key = self.basis.key;
        ensure!(xid.is_none_or(|id| id == key.id), "window_identity_stale");
        inventory::resolve(key, Some(pid))
    }

    fn checked(&self, basis: WindowBasis) -> anyhow::Result<LocalRect> {
        ensure!(
            basis == *self.basis,
            "window_identity_stale: element belongs to a different surface or size"
        );
        Ok(self.local)
    }

    fn center(&self, basis: WindowBasis) -> anyhow::Result<(f64, f64)> {
        let local = self.checked(basis)?;
        let (x, y) = local.origin.xy();
        let (w, h) = local.size;
        ensure!(w != 0 && h != 0, "element_bounds_unavailable");
        Ok((
            f64::from(x) + f64::from(w) / 2.0,
            f64::from(y) + f64::from(h) / 2.0,
        ))
    }

    fn project(
        &self,
        basis: WindowBasis,
        placement: Placement,
    ) -> anyhow::Result<(i32, i32, u32, u32)> {
        let local = self.checked(basis)?;
        let (x, y) = local.origin.xy();
        let (width, height) = local.size;
        Ok((
            placement.x.checked_add(x).context("geometry_overflow")?,
            placement.y.checked_add(y).context("geometry_overflow")?,
            width,
            height,
        ))
    }
}

#[derive(Debug, Clone)]
pub struct CachedElement {
    /// Opaque AT-SPI path hash (legacy `element_key`).
    pub key: u64,
    /// Proven identity (unique bus owner + owning frame): what an indexed
    /// click acts on; the live ordinal is never used to retarget.
    pub identity: AtspiIdentity,
    /// D-Bus address for the cached fast paths (same object as `identity`).
    pub object_ref: Option<ObjectRef>,
    pub role: String,
    /// The snapshot read the node as disabled. A disabled control is indexed
    /// so its state can be read, but a point hit never picks it.
    pub disabled: bool,
    /// The node lives inside an embedded web document (bounds need the
    /// document origin, which only a walk resolves).
    pub in_web_content: bool,
    /// Screen-space frame `(x, y, w, h)` when the snapshot resolved one.
    pub bounds: Option<(i32, i32, u32, u32)>,
    // A native snapshot retains local coordinates, never an absolute
    // origin that could go stale after the compositor moves the window.
    pub(crate) frame: Option<ElementFrame>,
}
impl CachedElement {
    /// A native pointer target needs local measurements tied to this exact
    /// surface. Keep the record so aiming cannot subtract a later origin.
    pub(crate) fn local_center(
        &self,
        pid: u32,
        xid: Option<u64>,
    ) -> anyhow::Result<(inventory::WindowRecord, (f64, f64))> {
        let frame = self
            .frame
            .as_ref()
            .context("element_bounds_unavailable: no grounded window frame")?;
        let live = frame.live(pid, xid)?;
        let center = frame.center(live.basis().context("surface_identity_unproven")?)?;
        Ok((live, center))
    }

    pub(crate) fn screen_bounds(
        &self,
        pid: u32,
        xid: Option<u64>,
    ) -> anyhow::Result<Option<(i32, i32, u32, u32)>> {
        let Some(frame) = &self.frame else {
            return Ok(self.bounds);
        };
        let live = frame.live(pid, xid)?;
        let basis = live.basis().context("surface_identity_unproven")?;
        let placement = live.placement.context("window_unplaced")?;
        frame.project(basis, placement).map(Some)
    }
}

pub struct AtspiSnapshot {
    elements: Arc<HashMap<usize, CachedElement>>,
}

impl AtspiSnapshot {
    pub fn from_nodes(nodes: &[AtspiNode]) -> Self {
        Self::from_nodes_with_bounds(nodes, &[])
    }

    /// `bounds` are the screen frames the same walk produced, keyed by
    /// element_index.
    pub fn from_nodes_with_bounds(
        nodes: &[AtspiNode],
        bounds: &[(usize, i32, i32, u32, u32)],
    ) -> Self {
        let mut elements: HashMap<usize, CachedElement> = nodes
            .iter()
            .filter_map(|node| {
                let index = node.element_index?;
                let identity = node.identity.clone()?;
                Some((
                    index,
                    CachedElement {
                        key: node.element_key,
                        identity,
                        object_ref: node.object_ref.clone(),
                        role: node.role.clone(),
                        disabled: node.enabled == Some(false),
                        in_web_content: node.in_web_content,
                        bounds: None,
                        frame: None,
                    },
                ))
            })
            .collect();
        for &(idx, x, y, w, h) in bounds {
            if let Some(element) = elements.get_mut(&idx) {
                element.bounds = Some((x, y, w, h));
            }
        }
        Self {
            elements: Arc::new(elements),
        }
    }
}

impl SnapshotPayload for AtspiSnapshot {
    type Element = CachedElement;
    fn len(&self) -> usize {
        self.elements.len()
    }
    fn retain(&self, index: usize) -> Option<CachedElement> {
        self.elements.get(&index).cloned()
    }
}

pub type Snapshots = SnapshotStore<AtspiSnapshot>;

// -- (pid, WindowKey) side index ----------------------------------------------------

type SideIndex = HashMap<CacheKey, Arc<HashMap<usize, CachedElement>>>;

fn store() -> &'static Mutex<SideIndex> {
    static STORE: OnceLock<Mutex<SideIndex>> = OnceLock::new();
    STORE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Build the payload for (pid, xid) and record its elements in the side index.
/// Returns the payload for the caller to publish into the runtime cache.
pub(crate) fn update_snapshot(
    pid: u32,
    xid: u64,
    nodes: &[AtspiNode],
    bounds: &[(usize, i32, i32, u32, u32)],
    grounding: Option<&Grounding>,
) -> AtspiSnapshot {
    let window = WindowKey::current(xid);
    let mut snapshot = AtspiSnapshot::from_nodes_with_bounds(nodes, bounds);
    if let Some(grounding) = grounding {
        let basis = Arc::new(grounding.basis);
        for (idx, element) in Arc::make_mut(&mut snapshot.elements) {
            element.bounds = None;
            element.frame = grounding.elements.get(idx).map(|local| ElementFrame {
                basis: basis.clone(),
                local: *local,
            });
        }
    }
    let mut index = store().lock().unwrap();
    index.retain(|key, _| key.window.generation == window.generation);
    index.insert(CacheKey { pid, window }, snapshot.elements.clone());
    snapshot
}

/// Forget the side-index entry for (pid, xid) (the runtime cache is retired
/// separately by the owning `SnapshotStore`).
pub(crate) fn forget_window(pid: u32, xid: u64) {
    let window = WindowKey::current(xid);
    store().lock().unwrap().remove(&CacheKey { pid, window });
}

fn snapshot_for(pid: u32, xid: Option<u64>) -> Option<Arc<HashMap<usize, CachedElement>>> {
    let generation = crate::session::current().generation;
    let store = store().lock().unwrap();
    if let Some(id) = xid {
        return store
            .get(&CacheKey {
                pid,
                window: WindowKey { generation, id },
            })
            .cloned();
    }
    let mut windows = store
        .iter()
        .filter(|(key, _)| key.pid == pid && key.window.generation == generation);
    let (_, only) = windows.next()?;
    windows.next().is_none().then(|| only.clone())
}

/// A PID alone names a snapshot only while exactly one window matches.
pub(crate) fn cached_element(pid: u32, xid: Option<u64>, idx: usize) -> Option<CachedElement> {
    snapshot_for(pid, xid)?.get(&idx).cloned()
}

/// Hit-test a *screen* point against the cached frames of (pid, xid): the
/// smallest covering real actuator wins, then a passive label. Returns the
/// element index and its cached identity.
pub(crate) fn hit_test(pid: u32, xid: u64, sx: i32, sy: i32) -> Option<(usize, CachedElement)> {
    let elements = snapshot_for(pid, Some(xid))?;
    let mut indexed: Vec<(&usize, &CachedElement)> = elements.iter().collect();
    indexed.sort_by_key(|(idx, _)| **idx);
    let frames: Vec<(usize, i32, i32, u32, u32, bool)> = indexed
        .iter()
        .enumerate()
        .filter_map(|(pos, (_, e))| {
            let (x, y, w, h) = e.bounds?;
            // The application's own frame is never the control under a
            // point; leave such a hit to the live descent.
            (w > 0
                && h > 0
                && !e.disabled
                && !crate::at_point_policy::is_top_level_shell_role(&e.role))
            .then_some((pos, x, y, w, h, native::is_passive_role(&e.role)))
        })
        .collect();
    let pos = native::select_click_target(&frames, sx, sy)?;
    let (idx, element) = indexed[pos];
    Some((*idx, element.clone()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use cua_driver_core::element_token::{token_for, ResolvedElement};

    fn node(index: usize) -> AtspiNode {
        node_with_role(index, "button")
    }

    fn node_with_role(index: usize, role: &str) -> AtspiNode {
        AtspiNode {
            element_index: Some(index),
            role: role.into(),
            name: None,
            value: None,
            checked: None,
            enabled: None,
            selected: None,
            focused: None,
            description: None,
            document_uri: None,
            actions: Vec::new(),
            element_key: 999,
            identity: Some(AtspiIdentity {
                bus_name: ":1.1".into(),
                path: format!("/node/{index}"),
                frame_bus_name: ":1.1".into(),
                frame_path: "/frame".into(),
            }),
            depth: 0,
            parent_element_index: None,
            in_web_content: false,
            object_ref: Some(ObjectRef {
                bus: ":1.1".into(),
                path: format!("/node/{index}"),
            }),
        }
    }

    #[test]
    fn sparse_application_indices_are_members_not_dense_offsets_or_native_keys() {
        let cache = Snapshots::new();
        let id = cache.publish(42, 7, AtspiSnapshot::from_nodes(&[node(11), node(7)]));
        for index in [7, 11] {
            let resolved = cache
                .resolve(
                    42,
                    &serde_json::json!({ "element_token": token_for(id, index) }),
                )
                .unwrap();
            assert!(
                matches!(resolved, ResolvedElement::Element { element, .. } if element.identity.path == format!("/node/{index}"))
            );
        }
        for index in [0, 1, 8, 999] {
            assert!(cache
                .resolve(
                    42,
                    &serde_json::json!({ "element_token": token_for(id, index) })
                )
                .is_err());
        }
    }

    #[test]
    fn duplicate_and_unindexed_nodes_do_not_create_members() {
        let mut unindexed = node(8);
        unindexed.element_index = None;
        let payload = AtspiSnapshot::from_nodes(&[node(11), unindexed, node(7), node(11)]);
        assert_eq!(payload.len(), 2);
        assert_eq!(payload.retain(7).unwrap().identity.path, "/node/7");
        assert_eq!(payload.retain(11).unwrap().identity.path, "/node/11");
        assert!(payload.retain(8).is_none());
        assert!(payload.retain(0).is_none());
    }

    #[test]
    fn unproven_identity_is_discovery_only() {
        let mut unproven = node(3);
        unproven.identity = None;
        let payload = AtspiSnapshot::from_nodes(&[unproven, node(4)]);
        assert_eq!(payload.len(), 1);
        assert!(payload.retain(3).is_none());
    }

    #[test]
    fn reordered_live_index_cannot_retarget_an_observed_control() {
        let cache = Snapshots::new();
        let observed = cache.publish(42, 7, AtspiSnapshot::from_nodes(&[node(5)]));
        let mut replacement = node(5);
        replacement.identity.as_mut().unwrap().path = "/node/replacement".into();
        let current = cache.publish(42, 7, AtspiSnapshot::from_nodes(&[replacement]));

        // The former observation is invalidated rather than resolving index 5
        // to the replacement. The current token retains the replacement's own
        // object address for the X11 click resolver to match directly.
        assert!(cache
            .resolve(
                42,
                &serde_json::json!({ "element_token": token_for(observed, 5) })
            )
            .is_err());
        let current = cache
            .resolve(
                42,
                &serde_json::json!({ "element_token": token_for(current, 5) }),
            )
            .unwrap();
        assert!(
            matches!(current, ResolvedElement::Element { element, .. } if element.identity.path == "/node/replacement")
        );
    }

    #[test]
    fn replacement_retires_old_linux_membership() {
        let cache = Snapshots::new();
        let old = cache.publish(42, 7, AtspiSnapshot::from_nodes(&[node(7), node(11)]));
        let fresh = cache.publish(42, 7, AtspiSnapshot::from_nodes(&[node(3)]));
        for index in [7, 11] {
            let refusal = cache
                .resolve(
                    42,
                    &serde_json::json!({ "element_token": token_for(old, index) }),
                )
                .unwrap_err();
            assert_eq!(
                refusal.structured_content.unwrap()["refusal"]["code"],
                "stale_element_token"
            );
            assert!(cache
                .resolve(
                    42,
                    &serde_json::json!({ "element_token": token_for(fresh, index) })
                )
                .is_err());
        }
        let target = cache
            .resolve(
                42,
                &serde_json::json!({ "element_token": token_for(fresh, 3) }),
            )
            .unwrap();
        assert!(matches!(
            target,
            ResolvedElement::Element {
                window_id: 7,
                element,
                ..
            } if element.identity.path == "/node/3"
        ));
    }

    #[test]
    fn empty_linux_snapshot_has_no_element_zero() {
        let cache = Snapshots::new();
        let id = cache.publish(42, 7, AtspiSnapshot::from_nodes(&[]));
        assert!(cache
            .resolve(
                42,
                &serde_json::json!({ "element_token": token_for(id, 0) })
            )
            .is_err());
    }

    #[test]
    fn same_pid_snapshots_do_not_supply_each_others_bounds() {
        let _session = crate::test_env::stable_session();
        let pid = 424_244;
        for id in [11, 12] {
            update_snapshot(pid, id, &[node(1)], &[(1, id as i32, 0, 12, 15)], None);
        }
        assert!(cached_element(pid, None, 1).is_none());
        assert_eq!(
            cached_element(pid, Some(12), 1).unwrap().bounds.unwrap().0,
            12
        );
        forget_window(pid, 12);
        assert_eq!(cached_element(pid, None, 1).unwrap().bounds.unwrap().0, 11);
        forget_window(pid, 11);
    }

    #[test]
    fn native_element_tracks_moves_but_refuses_siblings_and_resizes() {
        let _session = crate::test_env::stable_session();
        let pid = std::process::id();
        let basis = WindowBasis {
            key: WindowKey::current(902),
            owner: crate::session::ProcessInstance::read(pid).unwrap(),
            provider: crate::inventory::Provider::Sway,
            size: (400, 240),
            content_offset: (0, 0),
        };
        let local = LocalRect {
            origin: crate::layout::space::Point::new(31, 12),
            size: (100, 21),
        };
        let snapshot = update_snapshot(
            pid,
            902,
            &[node(1)],
            &[(1, 31, 12, 100, 21)],
            Some(&Grounding {
                basis,
                elements: HashMap::from([(1, local)]),
                observations: HashMap::new(),
            }),
        );
        let element = snapshot.retain(1).unwrap();
        assert!(element.bounds.is_none());
        let frame = element.frame.unwrap();
        let moved = Placement {
            x: -1000,
            y: 30,
            width: 400,
            height: 240,
        };
        assert_eq!(frame.center(basis).unwrap(), (81.0, 22.5));
        assert_eq!(frame.project(basis, moved).unwrap(), (-969, 42, 100, 21));
        for different in [
            WindowBasis {
                key: WindowKey::current(903),
                ..basis
            },
            WindowBasis {
                size: (401, 240),
                ..basis
            },
        ] {
            assert!(frame.center(different).is_err());
            assert!(frame.project(different, moved).is_err());
        }
        forget_window(pid, 902);
    }

    #[test]
    fn snapshot_hit_test_never_picks_a_disabled_control() {
        let _session = crate::test_env::stable_session();
        let pid = 424_243;
        let mut disabled = node_with_role(1, "push button");
        disabled.enabled = Some(false);
        let nodes = vec![node_with_role(0, "panel"), disabled];
        let snapshot = update_snapshot(
            pid,
            77,
            &nodes,
            &[(0, 0, 0, 500, 500), (1, 100, 100, 50, 20)],
            None,
        );
        assert!(snapshot.retain(1).unwrap().disabled);
        let (idx, _) = hit_test(pid, 77, 110, 110).expect("hit");
        assert_eq!(idx, 0, "a point over a disabled button must not pick it");
        forget_window(pid, 77);
    }

    #[test]
    fn snapshot_hit_test_prefers_smallest_real_actuator_and_keeps_refs() {
        let _session = crate::test_env::stable_session();
        let pid = 424_242;
        let nodes = vec![
            node_with_role(0, "panel"),
            node_with_role(1, "push button"),
            node_with_role(2, "label"),
        ];
        let snapshot = update_snapshot(
            pid,
            77,
            &nodes,
            &[
                (0, 0, 0, 500, 500),
                (1, 100, 100, 50, 20),
                (2, 105, 102, 40, 16),
            ],
            None,
        );
        assert_eq!(snapshot.retain(1).unwrap().bounds, Some((100, 100, 50, 20)));
        let (idx, element) = hit_test(pid, 77, 110, 110).expect("hit");
        assert_eq!(idx, 1);
        assert_eq!(
            element.object_ref.as_ref().map(|r| r.path.as_str()),
            Some("/node/1")
        );
        assert!(hit_test(pid, 77, 900, 900).is_none());
        // Index lookup without an xid falls back to any snapshot for the pid.
        assert_eq!(cached_element(pid, None, 2).unwrap().role, "label");
        assert!(cached_element(pid, Some(78), 2).is_none());
        forget_window(pid, 77);
        assert!(cached_element(pid, None, 0).is_none());
    }
}
