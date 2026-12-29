// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! AT-SPI element cache for Linux.
//!
//! [`AtspiSnapshot`] is the [`SnapshotPayload`] published into the runtime's
//! [`Observations`]. An `element_token` resolves through it to a
//! [`CachedElement`]: the element's proven AT-SPI identity ([`AtspiIdentity`])
//! plus what a later per-index action needs to act WITHOUT re-walking the
//! application (its D-Bus address ([`native::ObjectRef`]), role, and the screen
//! frame the snapshot reported). Re-walking large trees (LibreOffice, GIMP,
//! Nautilus) was the multi-second stall behind every element-index click.
//!
//! The free functions in `atspi` (perform_action,
//! perform_action_at_point_in, ...) have only a pid and a window, so
//! [`cached_element`] and [`hit_test`] read the newest snapshot of the window
//! instead of threading the tool state through every input path.
//!
//! Membership follows the runtime cache rule: only nodes with an
//! `element_index` AND a proven identity are addressable. An unproven
//! identity (a well-known bus name whose owner could not be pinned) is
//! discovery-only.

use super::native::{self, ObjectRef};
use super::{AtspiIdentity, AtspiNode};
use cua_driver_core::accessibility::TextColumns;
use cua_driver_core::observations::{with_newest_rows, Observations, SnapshotPayload};
use std::collections::{BTreeMap, HashMap};

/// One indexed element as the last `get_window_state` snapshot saw it.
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
}

impl CachedElement {
    /// The D-Bus object the snapshot saw here.
    pub fn object(&self) -> anyhow::Result<&ObjectRef> {
        self.object_ref.as_ref().ok_or_else(|| {
            super::native::CachedElementGone("observed element has no D-Bus address".into()).into()
        })
    }
}

/// The elements of one read in index order: the numbers a point hit or an index
/// lookup scans, beside the text only a resolved element needs.
#[derive(Default)]
struct Elements {
    rows: Vec<Row>,
    /// Role; bus name, path, frame bus name and frame path of the identity;
    /// bus and path of the object reference.
    text: TextColumns<7>,
}

struct Row {
    index: usize,
    key: u64,
    bounds: Option<(i32, i32, u32, u32)>,
    disabled: bool,
    in_web_content: bool,
}

impl Elements {
    fn new(nodes: &[AtspiNode], bounds: &[(usize, i32, i32, u32, u32)]) -> Self {
        // The last node or frame to claim an index holds it.
        let nodes: BTreeMap<_, _> = nodes
            .iter()
            .filter_map(|node| {
                let (index, identity) = node.snapshot_address()?;
                Some((index, (node, identity)))
            })
            .collect();
        let bounds: HashMap<_, _> = bounds
            .iter()
            .map(|&(index, x, y, w, h)| (index, (x, y, w, h)))
            .collect();
        let mut elements = Self::default();
        for (index, (node, identity)) in nodes {
            elements.rows.push(Row {
                index,
                key: node.element_key,
                bounds: bounds.get(&index).copied(),
                disabled: node.enabled == Some(false),
                in_web_content: node.in_web_content,
            });
            let object = node.object_ref.as_ref();
            elements.text.push([
                Some(&node.role),
                Some(&identity.bus_name),
                Some(&identity.path),
                Some(&identity.frame_bus_name),
                Some(&identity.frame_path),
                object.map(|object| object.bus.as_str()),
                object.map(|object| object.path.as_str()),
            ]);
        }
        elements
    }

    fn find(&self, index: usize) -> Option<CachedElement> {
        let at = self.rows.binary_search_by_key(&index, |row| row.index);
        self.element(at.ok()?)
    }

    fn element(&self, at: usize) -> Option<CachedElement> {
        let row = self.rows.get(at)?;
        let [role, bus_name, path, frame_bus_name, frame_path, bus, object] =
            self.text.row(at).map(|text| text.map(str::to_owned));
        Some(CachedElement {
            key: row.key,
            identity: AtspiIdentity {
                bus_name: bus_name?,
                path: path?,
                frame_bus_name: frame_bus_name?,
                frame_path: frame_path?,
            },
            object_ref: bus.zip(object).map(|(bus, path)| ObjectRef { bus, path }),
            role: role?,
            disabled: row.disabled,
            in_web_content: row.in_web_content,
            bounds: row.bounds,
        })
    }
}

pub struct AtspiSnapshot(Elements);

impl AtspiSnapshot {
    #[cfg(test)]
    pub fn from_nodes(nodes: &[AtspiNode]) -> Self {
        Self::from_nodes_with_bounds(nodes, &[])
    }

    /// `bounds` are the screen frames the same walk produced, keyed by
    /// element_index.
    pub fn from_nodes_with_bounds(
        nodes: &[AtspiNode],
        bounds: &[(usize, i32, i32, u32, u32)],
    ) -> Self {
        Self(Elements::new(nodes, bounds))
    }
}

impl SnapshotPayload for AtspiSnapshot {
    type Element = CachedElement;
    fn len(&self) -> usize {
        self.0.rows.len()
    }
    fn retain(&self, index: usize) -> Option<CachedElement> {
        self.0.find(index)
    }
}

pub type Snapshots = Observations<AtspiSnapshot>;

/// The element at `idx` in the newest snapshot of (pid, xid); with
/// `xid == None`, in the newest snapshot of any window of `pid`.
pub(crate) fn cached_element(pid: u32, xid: Option<u64>, idx: usize) -> Option<CachedElement> {
    with_newest_rows(pid as i32, xid, |snapshot: &AtspiSnapshot| {
        snapshot.0.find(idx)
    })
}

/// Hit-test a *screen* point against the cached frames of (pid, xid): the
/// smallest covering real actuator wins, then a passive label. Returns the
/// element index and its cached identity.
pub(crate) fn hit_test(pid: u32, xid: u64, sx: i32, sy: i32) -> Option<(usize, CachedElement)> {
    with_newest_rows(pid as i32, Some(xid), |snapshot: &AtspiSnapshot| {
        snapshot.0.hit_test(sx, sy)
    })
}

impl Elements {
    fn hit_test(&self, sx: i32, sy: i32) -> Option<(usize, CachedElement)> {
        let frames: Vec<(usize, i32, i32, u32, u32, bool)> = self
            .rows
            .iter()
            .enumerate()
            .filter_map(|(at, row)| {
                let (x, y, w, h) = row.bounds.filter(|_| !row.disabled)?;
                let role = self.text.row(at)[0]?;
                // The application's own frame is never the control under a
                // point; leave such a hit to the live descent.
                (w > 0 && h > 0 && !crate::at_point_policy::is_top_level_shell_role(role))
                    .then(|| (at, x, y, w, h, native::is_passive_role(role)))
            })
            .collect();
        let at = native::select_click_target(&frames, sx, sy)?;
        Some((self.rows[at].index, self.element(at)?))
    }
}

/// A store under a runtime of its own, which [`cached_element`] and
/// [`hit_test`] can find.
#[cfg(test)]
pub(crate) fn registered_store(runtime: &str) -> std::sync::Arc<Observations<AtspiSnapshot>> {
    cua_driver_core::wire::with_runtime_scope(runtime.into(), || {
        let store = std::sync::Arc::new(Observations::new());
        cua_driver_core::observations::register_runtime_store(&store);
        store
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use cua_driver_core::element_token::{token_for, ResolvedElement};
    use cua_driver_core::observations::{FrameUpdate, Rows};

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
            expanded: None,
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
    fn snapshot_hit_test_never_picks_a_disabled_control() {
        let pid = 424_243;
        let mut disabled = node_with_role(1, "push button");
        disabled.enabled = Some(false);
        let nodes = vec![node_with_role(0, "panel"), disabled];
        let snapshot = AtspiSnapshot::from_nodes_with_bounds(
            &nodes,
            &[(0, 0, 0, 500, 500), (1, 100, 100, 50, 20)],
        );
        assert!(snapshot.retain(1).unwrap().disabled);
        let store = registered_store("disabled-hit-test");
        store.publish(pid as i32, 77, snapshot);
        let (idx, _) = hit_test(pid, 77, 110, 110).expect("hit");
        assert_eq!(idx, 0, "a point over a disabled button must not pick it");
    }

    #[test]
    fn snapshot_hit_test_prefers_smallest_real_actuator_and_keeps_refs() {
        let pid = 424_242;
        let nodes = vec![
            node_with_role(0, "panel"),
            node_with_role(1, "push button"),
            node_with_role(2, "label"),
        ];
        let snapshot = AtspiSnapshot::from_nodes_with_bounds(
            &nodes,
            &[
                (0, 0, 0, 500, 500),
                (1, 100, 100, 50, 20),
                (2, 105, 102, 40, 16),
            ],
        );
        assert_eq!(snapshot.retain(1).unwrap().bounds, Some((100, 100, 50, 20)));
        let store = registered_store("smallest-actuator-hit-test");
        store.publish(pid as i32, 77, snapshot);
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
        // A walk that could not be tied to the window leaves nothing to act on.
        let frame = FrameUpdate::Omitted { geometry: None };
        store.record_read(pid as i32, 77, None, Rows::Retire, frame);
        assert!(cached_element(pid, None, 0).is_none());
    }
}
