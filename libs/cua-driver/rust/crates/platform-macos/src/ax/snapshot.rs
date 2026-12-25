// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use super::batch::{NodeAttr, NodeAttributes};
use super::bindings::{copy_action_names_checked, AXUIElementRef, Ax};
use super::tree::{AXNode, AX_MESSAGING_TIMEOUT_SECONDS};
use cua_driver_core::accessibility::TextColumns;
use cua_driver_core::snapshot_store::{SnapshotPayload, SnapshotStore};

/// What a snapshot showed the caller about one element: the attributes that
/// say which control it is, read and normalised the way the tree prints them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ObservedIdentity {
    pub(crate) role: String,
    pub(crate) title: Option<String>,
    pub(crate) description: Option<String>,
    pub(crate) identifier: Option<String>,
}

impl ObservedIdentity {
    unsafe fn read(attrs: &NodeAttributes) -> Option<Self> {
        let role = attrs.string(NodeAttr::Role)?;
        let title = attrs.string(NodeAttr::Title);
        let description = attrs.string(NodeAttr::Description);
        let identifier = attrs.string(NodeAttr::Identifier);
        let title =
            super::tree::title_or_title_element(title.as_deref(), description.as_deref(), || {
                super::tree::title_element_text(
                    attrs.title_element()?,
                    AX_MESSAGING_TIMEOUT_SECONDS,
                )
            });
        (!attrs.timed_out()).then(|| Self {
            role,
            title: normalized_label(title),
            description: normalized_label(description),
            identifier,
        })
    }
}

fn normalized_label(value: Option<String>) -> Option<String> {
    value.map(|v| v.trim().to_owned()).filter(|v| !v.is_empty())
}

#[derive(Clone, Debug)]
pub struct RetainedElement(Option<Ax>, Option<ObservedIdentity>);

/// A live read for one admission. Re-read after activation or a structural
/// notification. Neither the frame nor advertised actions identify a token.
pub(crate) struct ClickTarget<'a> {
    pub identity: &'a ObservedIdentity,
    pub frame: Option<[f64; 4]>,
    pub actions: Vec<String>,
    /// Whether `actions` came from a confirmed action-names read (including an
    /// empty or unsupported action list), rather than an IPC failure such as a
    /// timeout or stale handle.
    pub actions_confirmed: bool,
    pub epoch: u64,
}

impl RetainedElement {
    pub fn as_ptr(&self) -> usize {
        self.0.as_ref().map_or(0, |ax| **ax as usize)
    }

    pub(crate) fn ax(&self) -> Option<&Ax> {
        self.0.as_ref()
    }

    /// Recheck the identity that the caller observed, without treating mutable
    /// control values or layout as identity. The retained AX object alone does
    /// not prove that a button still represents the observed action.
    pub fn observed_identity_is_current(&self) -> bool {
        self.checked_attributes().is_some()
    }

    pub(crate) fn click_target(&self) -> Option<ClickTarget<'_>> {
        let epoch = cua_driver_core::desktop_state::desktop().snapshot().epoch;
        let attrs = self.checked_attributes()?;
        let raw_actions = unsafe { copy_action_names_checked(**self.0.as_ref()?) };
        let actions_confirmed =
            super::actions::read_is_confirmed(raw_actions.as_deref().map_err(|&error| error));
        Some(ClickTarget {
            identity: self.1.as_ref()?,
            frame: unsafe { attrs.screen_rect() },
            actions: raw_actions.unwrap_or_default(),
            actions_confirmed,
            epoch,
        })
    }

    fn checked_attributes(&self) -> Option<NodeAttributes> {
        let expected = self.1.as_ref()?;
        let attrs = unsafe { NodeAttributes::for_click(**self.0.as_ref()?) };
        let live = unsafe { ObservedIdentity::read(&attrs)? };
        (live == *expected).then_some(attrs)
    }

    /// Take a +1 reference on an AX element pointer (0 is kept as null).
    ///
    /// # Safety
    ///
    /// A nonzero `ptr` must be a live `AXUIElementRef`.
    pub unsafe fn retain(ptr: usize) -> Self {
        Self(unsafe { Ax::retain(ptr as AXUIElementRef) }, None)
    }
}

/// The indexed elements of one read, in token index order: their handles, and
/// the role, title, description and identifier the caller saw. An element
/// without an observed identity never passes
/// [`RetainedElement::observed_identity_is_current`].
#[derive(Default)]
pub struct AxSnapshot {
    handles: Vec<Option<Ax>>,
    observed: TextColumns<4>,
}

impl AxSnapshot {
    pub fn from_nodes(nodes: &[AXNode]) -> Self {
        let mut snapshot = Self::default();
        for node in nodes.iter().filter(|node| node.element_index.is_some()) {
            snapshot.handles.push(node.element.clone());
            snapshot.observed.push([
                Some(&node.role),
                node.title.as_deref(),
                node.description.as_deref(),
                node.identifier.as_deref(),
            ]);
        }
        snapshot
    }

    /// Handles alone, with no observed identity.
    pub fn from_handles(elements: Vec<RetainedElement>) -> Self {
        Self {
            handles: elements.into_iter().map(|element| element.0).collect(),
            observed: TextColumns::default(),
        }
    }
}

impl SnapshotPayload for AxSnapshot {
    type Element = RetainedElement;
    fn len(&self) -> usize {
        self.handles.len()
    }
    fn retain(&self, index: usize) -> Option<RetainedElement> {
        let handle = self.handles.get(index)?.clone();
        let [role, title, description, identifier] =
            self.observed.row(index).map(|text| text.map(str::to_owned));
        let observed = role.map(|role| ObservedIdentity {
            role,
            title,
            description,
            identifier,
        });
        Some(RetainedElement(handle, observed))
    }
}

pub type Snapshots = SnapshotStore<AxSnapshot>;

#[cfg(test)]
mod tests {
    use super::*;
    use core_foundation::base::{CFGetRetainCount, CFTypeRef, TCFType};
    use core_foundation::string::CFString;
    use cua_driver_core::element_token::{token_for, ResolvedElement};

    fn resolve(cache: &Snapshots, snapshot: u32, index: usize) -> Option<RetainedElement> {
        match cache
            .resolve(
                1,
                &serde_json::json!({ "element_token": token_for(snapshot, index) }),
            )
            .ok()?
        {
            ResolvedElement::Element { element, .. } => Some(element),
            _ => None,
        }
    }

    fn payload(ptr: usize) -> AxSnapshot {
        AxSnapshot::from_handles(vec![unsafe { RetainedElement::retain(ptr) }])
    }

    #[test]
    fn fresh_labels_match_tree_normalization() {
        assert_eq!(normalized_label(None), None);
        assert_eq!(normalized_label(Some(String::new())), None);
        assert_eq!(normalized_label(Some("  ".into())), None);
        assert_eq!(
            normalized_label(Some("  Submit  ".into())),
            Some("Submit".into())
        );
    }

    #[test]
    fn element_without_an_observed_identity_is_never_current() {
        let value = CFString::new("cua-driver-unobserved-element");
        let ptr = value.as_concrete_TypeRef() as usize;
        let cache = Snapshots::new();
        let snapshot = cache.publish(1, 2, payload(ptr));
        let element = resolve(&cache, snapshot, 0).unwrap();
        assert!(!element.observed_identity_is_current());
        assert!(!element.clone().observed_identity_is_current());
        assert!(!unsafe { RetainedElement::retain(0) }.observed_identity_is_current());
    }

    #[test]
    fn retained_element_survives_concurrent_snapshot_replace() {
        let value = CFString::new("cua-driver-uaf-test-element-placeholder");
        let ptr = value.as_concrete_TypeRef() as usize;
        let base = unsafe { CFGetRetainCount(ptr as CFTypeRef) };
        let cache = Snapshots::new();
        let snapshot = cache.publish(1, 2, payload(ptr));
        assert_eq!(unsafe { CFGetRetainCount(ptr as CFTypeRef) }, base + 1);
        let guard = resolve(&cache, snapshot, 0).unwrap();
        assert_eq!(unsafe { CFGetRetainCount(ptr as CFTypeRef) }, base + 2);
        cache.publish(1, 2, AxSnapshot::from_nodes(&[]));
        assert_eq!(unsafe { CFGetRetainCount(ptr as CFTypeRef) }, base + 1);
        assert!(resolve(&cache, snapshot, 0).is_none());
        drop(guard);
        assert_eq!(unsafe { CFGetRetainCount(ptr as CFTypeRef) }, base);
    }

    #[test]
    fn admitted_element_survives_cache_destruction_until_native_work_finishes() {
        let value = CFString::new("cua-driver-invariant-admitted-native-work");
        let ptr = value.as_concrete_TypeRef() as usize;
        let base = unsafe { CFGetRetainCount(ptr as CFTypeRef) };
        let cache = Snapshots::new();
        let snapshot = cache.publish(1, 2, payload(ptr));
        let guard = resolve(&cache, snapshot, 0).unwrap();
        let (finish_tx, finish_rx) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            finish_rx.recv().unwrap();
            assert_eq!(guard.as_ptr(), ptr);
            drop(guard);
        });
        drop(cache);
        let retained = unsafe { CFGetRetainCount(ptr as CFTypeRef) };
        finish_tx.send(()).unwrap();
        worker.join().unwrap();
        assert_eq!(retained, base + 1);
        assert_eq!(unsafe { CFGetRetainCount(ptr as CFTypeRef) }, base);
    }

    #[test]
    fn missing_index_returns_none() {
        let cache = Snapshots::new();
        assert!(resolve(&cache, 0, 0).is_none());
        let snapshot = cache.publish(1, 2, AxSnapshot::from_nodes(&[]));
        assert!(resolve(&cache, snapshot, 0).is_none());
        assert!(resolve(&cache, snapshot, 5).is_none());
    }

    #[test]
    fn abandoned_preparation_releases_native_payload_without_replacing_snapshot() {
        let original = CFString::new("cua-driver-original-published-native-work");
        let replacement = CFString::new("cua-driver-abandoned-prepared-native-work");
        let original_ptr = original.as_concrete_TypeRef() as usize;
        let replacement_ptr = replacement.as_concrete_TypeRef() as usize;
        let base = unsafe { CFGetRetainCount(replacement_ptr as CFTypeRef) };
        let cache = Snapshots::new();
        let snapshot = cache.publish(1, 2, payload(original_ptr));
        let prepared = payload(replacement_ptr);
        assert_eq!(resolve(&cache, snapshot, 0).unwrap().as_ptr(), original_ptr);
        drop(prepared);
        assert_eq!(
            unsafe { CFGetRetainCount(replacement_ptr as CFTypeRef) },
            base
        );
        assert_eq!(resolve(&cache, snapshot, 0).unwrap().as_ptr(), original_ptr);
    }
}
