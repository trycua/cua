// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Ref-to-point resolution shared by the browser input tools.
//!
//! A trusted CDP mouse event lands on whatever the page renders at the point,
//! not on the ref it was computed from. [`trusted_ref_point`] proves the point
//! is inside the frame's visible viewport and hit-tests to the ref (or one of
//! its descendants) before any trusted event is sent, so a partly off-screen
//! or covered element is refused instead of silently missed.

use serde_json::{json, Value};

use super::cdp_ws::CdpConnection;
use super::refusal::{BrowserRefusal, BrowserRefusalCode};

/// Checks whether the node returned by `DOM.getNodeForLocation` proves a hit on
/// `this` (the ref's node). Nodes from another frame's JavaScript world fail to
/// pass in, which the caller treats as a miss.
///
/// Chromium's `DOM.getNodeForLocation` never returns a `Text` node
/// (`nodeType === 3`): it steps off text nodes via `node = node->parentNode()`
/// (after `SetToShadowHostIfInUAShadowRoot()` retargets user-agent shadow hits
/// to their shadow host). Because a `Text` node is a leaf, we require an exact
/// match against its direct parent—or, for a `ShadowRoot` (`nodeType === 11`
/// with a `host`), against the shadow root itself or its host. Detached text
/// nodes and hostless `DocumentFragment`s fail closed. Walking ancestors from
/// the hit node would falsely accept a sibling overlay inside the same parent
/// (for example `<div>text<button style="position:absolute;inset:0">`) as if it
/// were the text itself. Because `DOM.getNodeForLocation` reads
/// `InnerPossiblyPseudoNode()`, a covering `::before`/`::after` resolves to the
/// pseudo-element rather than the owning element and also fails closed.
///
/// For non-text refs (elements), walks from the hit node up through parents and
/// shadow hosts so clicking a `<button>` ref still matches when the point lands
/// on a descendant `<span>`.
const REF_HIT_ANCESTRY_CHECK: &str = "function(node) { /* cua_trusted_ref_hit */ \
    if (!node) return false; \
    if (this && this.nodeType === 3) { \
        const parent = this.parentNode; \
        if (!parent) return false; \
        if (parent.nodeType === 11) { \
            return Boolean(parent.host && (node === parent || node === parent.host)); \
        } \
        return node === parent; \
    } \
    while (node) { \
        if (node === this) return true; \
        const root = node.getRootNode ? node.getRootNode() : null; \
        node = node.parentNode || (root && root.host) || null; \
    } \
    return false; \
}";

/// Why a trusted point did not provably hit its ref.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RefHitMiss {
    /// The point is outside the frame's visible viewport after scrolling.
    OutsideViewport,
    /// Nothing, or another element, is rendered at the point.
    Covered,
}

impl RefHitMiss {
    fn as_str(self) -> &'static str {
        match self {
            Self::OutsideViewport => "outside_viewport",
            Self::Covered => "covered",
        }
    }
}

/// Scroll the ref into view (best effort) and return its content-box center
/// in the frame's viewport CSS pixels.
pub(crate) async fn ref_point(
    conn: &CdpConnection,
    cdp_session: &str,
    backend_node_id: i64,
) -> Result<(f64, f64), BrowserRefusal> {
    // Older Chromium lacks this method; the trusted hit test below catches a
    // ref it leaves off screen.
    let _ = conn
        .call(
            Some(cdp_session),
            "DOM.scrollIntoViewIfNeeded",
            json!({ "backendNodeId": backend_node_id }),
        )
        .await;
    ref_box_center(conn, cdp_session, backend_node_id).await
}

async fn ref_box_center(
    conn: &CdpConnection,
    cdp_session: &str,
    backend_node_id: i64,
) -> Result<(f64, f64), BrowserRefusal> {
    let model = conn
        .call(
            Some(cdp_session),
            "DOM.getBoxModel",
            json!({ "backendNodeId": backend_node_id }),
        )
        .await
        .map_err(|_| {
            BrowserRefusal::new(
                BrowserRefusalCode::BrowserRefStale,
                "the ref's node has no layout box; it left the DOM or is hidden",
            )
        })?;
    quad_center(&model).ok_or_else(|| {
        BrowserRefusal::new(
            BrowserRefusalCode::BrowserRefStale,
            "the ref's node returned an unusable layout box",
        )
    })
}

/// [`ref_point`], then prove a trusted mouse event at that point reaches the
/// ref. The returned point is the one that was hit-tested; dispatch there.
pub(crate) async fn trusted_ref_point(
    conn: &CdpConnection,
    cdp_session: &str,
    backend_node_id: i64,
) -> Result<(f64, f64), BrowserRefusal> {
    let _ = conn
        .call(
            Some(cdp_session),
            "DOM.scrollIntoViewIfNeeded",
            json!({ "backendNodeId": backend_node_id }),
        )
        .await;
    trusted_ref_point_in_place(conn, cdp_session, backend_node_id).await
}

/// [`trusted_ref_point`] without scrolling: for a point that a later scroll
/// (another ref's) may have moved.
pub(crate) async fn trusted_ref_point_in_place(
    conn: &CdpConnection,
    cdp_session: &str,
    backend_node_id: i64,
) -> Result<(f64, f64), BrowserRefusal> {
    let center = ref_box_center(conn, cdp_session, backend_node_id).await?;
    let point = (center.0.floor(), center.1.floor());
    match ref_hit(conn, cdp_session, backend_node_id, point).await? {
        None => Ok(point),
        Some(miss) => Err(miss_refusal(miss, point)),
    }
}

/// Prove again that a point [`trusted_ref_point`] returned still hits its ref.
/// Entering focus emulation runs page focus handlers, which can draw an
/// overlay over the point, so this runs after that and right before dispatch.
pub(crate) async fn confirm_ref_point(
    conn: &CdpConnection,
    cdp_session: &str,
    backend_node_id: i64,
    point: (f64, f64),
) -> Result<(), BrowserRefusal> {
    match ref_hit(conn, cdp_session, backend_node_id, point).await? {
        None => Ok(()),
        Some(miss) => Err(miss_refusal(miss, point)),
    }
}

/// Leave focus emulation after [`confirm_ref_point`] refused, and say so in
/// the refusal when that fails, because the page then stays focus-emulated.
pub(crate) async fn refuse_in_focus_emulation(
    conn: &CdpConnection,
    cdp_session: &str,
    mut refusal: BrowserRefusal,
) -> BrowserRefusal {
    let Err(error) = conn
        .call(
            Some(cdp_session),
            "Emulation.setFocusEmulationEnabled",
            json!({ "enabled": false }),
        )
        .await
    else {
        return refusal;
    };
    refusal.message = format!(
        "{} Focus emulation could not be restored afterwards ({error}).",
        refusal.message
    );
    let mut detail = refusal.detail.take().unwrap_or_else(|| json!({}));
    detail["focus_emulation_restored"] = json!(false);
    refusal.with_detail(detail)
}

async fn ref_hit(
    conn: &CdpConnection,
    cdp_session: &str,
    backend_node_id: i64,
    point: (f64, f64),
) -> Result<Option<RefHitMiss>, BrowserRefusal> {
    let metrics = conn
        .call(Some(cdp_session), "Page.getLayoutMetrics", json!({}))
        .await
        .map_err(|error| check_failed(format!("Page.getLayoutMetrics failed: {error}")))?;
    let viewport = FrameViewport::parse(&metrics).ok_or_else(|| {
        check_failed("Page.getLayoutMetrics returned no usable viewport".to_owned())
    })?;
    if !viewport.contains(point) {
        return Ok(Some(RefHitMiss::OutsideViewport));
    }

    // Chromium hit-tests this method in document coordinates: at a scrolled
    // offset, viewport coordinates report "No node found".
    let (doc_x, doc_y) = viewport.to_document(point);
    let hit = match conn
        .call(
            Some(cdp_session),
            "DOM.getNodeForLocation",
            json!({
                "x": doc_x as i64,
                "y": doc_y as i64,
                "includeUserAgentShadowDOM": false,
                "ignorePointerEventsNone": false,
            }),
        )
        .await
    {
        Ok(hit) => hit,
        // Chromium answers an empty point with an error, not an empty result.
        Err(_) => return Ok(Some(RefHitMiss::Covered)),
    };
    let Some(hit_backend) = hit.get("backendNodeId").and_then(Value::as_i64) else {
        return Ok(Some(RefHitMiss::Covered));
    };
    if hit_backend == backend_node_id {
        return Ok(None);
    }

    let (Some(target), Some(hit_object)) = (
        resolve_object(conn, cdp_session, backend_node_id).await,
        resolve_object(conn, cdp_session, hit_backend).await,
    ) else {
        return Ok(Some(RefHitMiss::Covered));
    };
    let contained = conn
        .call(
            Some(cdp_session),
            "Runtime.callFunctionOn",
            json!({
                "objectId": target,
                "functionDeclaration": REF_HIT_ANCESTRY_CHECK,
                "arguments": [{ "objectId": hit_object }],
                "returnByValue": true,
            }),
        )
        .await
        .ok()
        .and_then(|reply| reply.pointer("/result/value").and_then(Value::as_bool))
        == Some(true);
    Ok((!contained).then_some(RefHitMiss::Covered))
}

/// The frame's visible region, in the viewport CSS pixels `DOM.getBoxModel`
/// reports, plus the layout viewport's document scroll offset.
#[derive(Debug, Clone, Copy, PartialEq)]
struct FrameViewport {
    visible_x: f64,
    visible_y: f64,
    width: f64,
    height: f64,
    scroll_x: f64,
    scroll_y: f64,
}

impl FrameViewport {
    fn parse(metrics: &Value) -> Option<Self> {
        let number = |path: &str| {
            metrics
                .pointer(path)
                .and_then(Value::as_f64)
                .filter(|value| value.is_finite())
        };
        let viewport = Self {
            // Pinch zoom shifts the visible region inside the layout viewport.
            visible_x: number("/cssVisualViewport/offsetX").unwrap_or(0.0),
            visible_y: number("/cssVisualViewport/offsetY").unwrap_or(0.0),
            width: number("/cssVisualViewport/clientWidth")?,
            height: number("/cssVisualViewport/clientHeight")?,
            scroll_x: number("/cssLayoutViewport/pageX")?,
            scroll_y: number("/cssLayoutViewport/pageY")?,
        };
        (viewport.width > 0.0 && viewport.height > 0.0).then_some(viewport)
    }

    fn contains(self, (x, y): (f64, f64)) -> bool {
        x.is_finite()
            && y.is_finite()
            && x >= self.visible_x
            && y >= self.visible_y
            && x < self.visible_x + self.width
            && y < self.visible_y + self.height
    }

    fn to_document(self, (x, y): (f64, f64)) -> (f64, f64) {
        (x + self.scroll_x, y + self.scroll_y)
    }
}

fn miss_refusal(miss: RefHitMiss, (x, y): (f64, f64)) -> BrowserRefusal {
    let reason = match miss {
        RefHitMiss::OutsideViewport => "is outside the visible viewport",
        RefHitMiss::Covered => "does not hit the ref's element (another element covers it)",
    };
    BrowserRefusal::new(
        BrowserRefusalCode::BrowserInputTrustUnavailable,
        format!(
            "the ref's trusted input point ({x:.0}, {y:.0}) {reason}, so a trusted event would \
             land elsewhere; nothing was sent. Refresh page state, or use \
             input_route=\"dom_event\" to dispatch on the element itself"
        ),
    )
    .with_detail(json!({
        "requested_route": "trusted",
        "hit_test": miss.as_str(),
        "x": x,
        "y": y,
        "alternative_route": "dom_event",
        "alternative_requires_ref": true,
        "trusted_delivery_attempted": false,
    }))
}

fn check_failed(message: String) -> BrowserRefusal {
    BrowserRefusal::new(
        BrowserRefusalCode::BrowserInputTrustUnavailable,
        format!("the trusted input hit test could not run ({message}); nothing was sent"),
    )
    .with_detail(json!({ "trusted_delivery_attempted": false }))
}

async fn resolve_object(
    conn: &CdpConnection,
    cdp_session: &str,
    backend_node_id: i64,
) -> Option<String> {
    conn.call(
        Some(cdp_session),
        "DOM.resolveNode",
        json!({ "backendNodeId": backend_node_id }),
    )
    .await
    .ok()?
    .pointer("/object/objectId")?
    .as_str()
    .map(str::to_owned)
}

/// Center of the content quad from a `DOM.getBoxModel` result.
pub(crate) fn quad_center(box_model: &Value) -> Option<(f64, f64)> {
    let quad = box_model.get("model")?.get("content")?.as_array()?;
    let values = quad
        .iter()
        .take(8)
        .map(Value::as_f64)
        .collect::<Option<Vec<_>>>()?;
    if values.len() < 8 {
        return None;
    }
    Some((
        (values[0] + values[2] + values[4] + values[6]) / 4.0,
        (values[1] + values[3] + values[5] + values[7]) / 4.0,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quad_center_rejects_malformed_models() {
        assert_eq!(
            quad_center(&json!({ "model": { "content": [0, 0, 10, 0, 10, 20, 0, 20] } })),
            Some((5.0, 10.0))
        );
        assert_eq!(
            quad_center(&json!({ "model": { "content": [0, 0] } })),
            None
        );
        assert_eq!(
            quad_center(&json!({ "model": { "content": [0, 0, "x", 0, 10, 20, 0, 20] } })),
            None
        );
    }

    fn metrics(offset_y: f64, height: f64, page_y: f64) -> Value {
        json!({
            "cssVisualViewport": {
                "offsetX": 0.0, "offsetY": offset_y,
                "clientWidth": 800.0, "clientHeight": height,
            },
            "cssLayoutViewport": { "pageX": 0.0, "pageY": page_y },
        })
    }

    #[test]
    fn viewport_excludes_the_far_edges() {
        // The issue's case: a 725px viewport, a row whose center sits at 685
        // is inside, but a point at the bottom edge is not.
        let viewport = FrameViewport::parse(&metrics(0.0, 725.0, 0.0)).unwrap();
        assert!(viewport.contains((442.0, 685.0)));
        assert!(!viewport.contains((442.0, 725.0)));
        assert!(!viewport.contains((800.0, 10.0)));
        assert!(!viewport.contains((-1.0, 10.0)));
        assert!(!viewport.contains((f64::NAN, 10.0)));
    }

    #[test]
    fn pinch_zoom_moves_the_visible_region() {
        let viewport = FrameViewport::parse(&metrics(300.0, 319.0, 0.0)).unwrap();
        assert!(!viewport.contains((10.0, 100.0)));
        assert!(viewport.contains((10.0, 400.0)));
        assert!(!viewport.contains((10.0, 619.0)));
    }

    #[test]
    fn hit_test_points_are_document_coordinates() {
        let viewport = FrameViewport::parse(&metrics(0.0, 600.0, 1211.0)).unwrap();
        assert_eq!(viewport.to_document((100.0, 319.0)), (100.0, 1530.0));
    }

    #[test]
    fn viewport_metrics_without_a_size_are_unusable() {
        assert_eq!(FrameViewport::parse(&json!({})), None);
        assert_eq!(FrameViewport::parse(&metrics(0.0, 0.0, 0.0)), None);
    }

    #[cfg(feature = "script")]
    fn eval_ref_hit_check(declaration: &str, body: &str) -> Value {
        let runtime = rquickjs::Runtime::new().expect("quickjs runtime");
        let context = rquickjs::Context::full(&runtime).expect("quickjs context");
        context.with(|ctx| {
            let script =
                format!("const check = ({declaration}); JSON.stringify((() => {{ {body} }})())");
            let encoded: String = ctx
                .eval(script)
                .expect("evaluate REF_HIT_ANCESTRY_CHECK in QuickJS");
            serde_json::from_str(&encoded).expect("decode QuickJS JSON result")
        })
    }

    #[cfg(feature = "script")]
    #[test]
    fn ref_hit_check_accepts_only_direct_parent_for_text_nodes() {
        let out = eval_ref_hit_check(
            REF_HIT_ANCESTRY_CHECK,
            "const div = { nodeType: 1, parentNode: null }; \
             const text = { nodeType: 3, parentNode: div }; \
             const span = { nodeType: 1, parentNode: div }; \
             const nestedText = { nodeType: 3, parentNode: span }; \
             const siblingButton = { nodeType: 1, parentNode: div }; \
             const nestedOverlay = { nodeType: 1, parentNode: siblingButton }; \
             const externalOverlay = { nodeType: 1, parentNode: null }; \
             const detachedText = { nodeType: 3, parentNode: null }; \
             return { \
                 directParent: check.call(text, div), \
                 nestedInlineParent: check.call(nestedText, span), \
                 siblingOverlay: check.call(text, siblingButton), \
                 nestedSiblingOverlay: check.call(text, nestedOverlay), \
                 externalOverlay: check.call(text, externalOverlay), \
                 ancestorOfParent: check.call(nestedText, div), \
                 detachedWithElement: check.call(detachedText, div), \
                 detachedWithNull: check.call(detachedText, null), \
                 detachedWithSelf: check.call(detachedText, detachedText), \
                 nullHit: check.call(text, null), \
                 undefinedHit: check.call(text, undefined), \
             };",
        );
        assert_eq!(
            out,
            json!({
                "directParent": true,
                "nestedInlineParent": true,
                "siblingOverlay": false,
                "nestedSiblingOverlay": false,
                "externalOverlay": false,
                "ancestorOfParent": false,
                "detachedWithElement": false,
                "detachedWithNull": false,
                "detachedWithSelf": false,
                "nullHit": false,
                "undefinedHit": false,
            })
        );
    }

    #[cfg(feature = "script")]
    #[test]
    fn ref_hit_check_handles_text_nodes_in_shadow_roots_and_fragments() {
        let out = eval_ref_hit_check(
            REF_HIT_ANCESTRY_CHECK,
            "const body = { nodeType: 1, parentNode: null }; \
             const host = { nodeType: 1, parentNode: body }; \
             const shadow = { nodeType: 11, parentNode: null, host }; \
             const directShadowText = { nodeType: 3, parentNode: shadow }; \
             const shadowButton = { nodeType: 1, parentNode: shadow }; \
             const shadowNested = { nodeType: 1, parentNode: shadowButton }; \
             const shadowSpan = { nodeType: 1, parentNode: shadow }; \
             const nestedShadowText = { nodeType: 3, parentNode: shadowSpan }; \
             const external = { nodeType: 1, parentNode: null }; \
             const fragmentNoHost = { nodeType: 11, parentNode: null }; \
             const fragmentNullHost = { nodeType: 11, parentNode: null, host: null }; \
             const textInFragNoHost = { nodeType: 3, parentNode: fragmentNoHost }; \
             const textInFragNullHost = { nodeType: 3, parentNode: fragmentNullHost }; \
             return { \
                 shadowHostHit: check.call(directShadowText, host), \
                 shadowRootHit: check.call(directShadowText, shadow), \
                 shadowChildOverlay: check.call(directShadowText, shadowButton), \
                 shadowNestedOverlay: check.call(directShadowText, shadowNested), \
                 shadowHostParentHit: check.call(directShadowText, body), \
                 shadowExternalOverlay: check.call(directShadowText, external), \
                 nestedShadowSpanHit: check.call(nestedShadowText, shadowSpan), \
                 nestedShadowRootHit: check.call(nestedShadowText, shadow), \
                 nestedShadowHostHit: check.call(nestedShadowText, host), \
                 fragmentNoHostHitSelf: check.call(textInFragNoHost, fragmentNoHost), \
                 fragmentNoHostHitOther: check.call(textInFragNoHost, external), \
                 fragmentNoHostHitNull: check.call(textInFragNoHost, null), \
                 fragmentNullHostHitSelf: check.call(textInFragNullHost, fragmentNullHost), \
                 fragmentNullHostHitOther: check.call(textInFragNullHost, host), \
             };",
        );
        assert_eq!(
            out,
            json!({
                "shadowHostHit": true,
                "shadowRootHit": true,
                "shadowChildOverlay": false,
                "shadowNestedOverlay": false,
                "shadowHostParentHit": false,
                "shadowExternalOverlay": false,
                "nestedShadowSpanHit": true,
                "nestedShadowRootHit": false,
                "nestedShadowHostHit": false,
                "fragmentNoHostHitSelf": false,
                "fragmentNoHostHitOther": false,
                "fragmentNoHostHitNull": false,
                "fragmentNullHostHitSelf": false,
                "fragmentNullHostHitOther": false,
            })
        );
    }

    #[cfg(feature = "script")]
    #[test]
    fn ref_hit_check_preserves_ancestry_walk_for_element_refs() {
        let out = eval_ref_hit_check(
            REF_HIT_ANCESTRY_CHECK,
            "const parent = { nodeType: 1, parentNode: null }; \
             const button = { nodeType: 1, parentNode: parent }; \
             const span = { nodeType: 1, parentNode: button }; \
             const icon = { nodeType: 1, parentNode: span }; \
             const shadow = { nodeType: 11, parentNode: null, host: button }; \
             shadow.getRootNode = () => shadow; \
             const shadowChild = { nodeType: 1, parentNode: shadow, getRootNode: () => shadow }; \
             const overlay = { nodeType: 1, parentNode: parent }; \
             return { \
                 self: check.call(button, button), \
                 child: check.call(button, span), \
                 grandchild: check.call(button, icon), \
                 shadowRoot: check.call(button, shadow), \
                 shadowChild: check.call(button, shadowChild), \
                 parent: check.call(button, parent), \
                 overlay: check.call(button, overlay), \
                 nullHit: check.call(button, null), \
             };",
        );
        assert_eq!(
            out,
            json!({
                "self": true,
                "child": true,
                "grandchild": true,
                "shadowRoot": true,
                "shadowChild": true,
                "parent": false,
                "overlay": false,
                "nullHit": false,
            })
        );
    }

    #[cfg(feature = "script")]
    #[tokio::test]
    async fn ref_hit_accepts_parent_and_rejects_sibling_overlay_for_text_ref() {
        use std::sync::atomic::{AtomicI64, Ordering};
        use std::sync::Arc;

        use crate::browser::mock_cdp::{MockCdpServer, MockReply};

        // Backend IDs: 1 = <div>, 2 = Text inside <div>, 3 = sibling <button> inside <div>.
        let hit_backend = Arc::new(AtomicI64::new(1));
        let hit_for_server = hit_backend.clone();
        let server = MockCdpServer::start(Arc::new(move |call| match call.method.as_str() {
            "Page.getLayoutMetrics" => MockReply::ok(metrics(0.0, 600.0, 0.0)),
            "DOM.getNodeForLocation" => {
                MockReply::ok(json!({ "backendNodeId": hit_for_server.load(Ordering::SeqCst) }))
            }
            "DOM.resolveNode" => {
                let backend = call.params["backendNodeId"].as_i64().unwrap();
                MockReply::ok(json!({ "object": { "objectId": format!("obj-{backend}") } }))
            }
            "Runtime.callFunctionOn" => {
                let declaration = call.params["functionDeclaration"].as_str().unwrap();
                let target_id = call.params["objectId"].as_str().unwrap();
                let arg_id = call.params["arguments"][0]["objectId"].as_str().unwrap();
                let value = eval_ref_hit_check(
                    declaration,
                    &format!(
                        "const div = {{ nodeType: 1, parentNode: null }}; \
                         const text = {{ nodeType: 3, parentNode: div }}; \
                         const sibling = {{ nodeType: 1, parentNode: div }}; \
                         const nodes = {{ 'obj-1': div, 'obj-2': text, 'obj-3': sibling }}; \
                         return check.call(nodes[{target_id:?}], nodes[{arg_id:?}]);"
                    ),
                );
                MockReply::ok(json!({ "result": { "value": value } }))
            }
            other => panic!("unexpected CDP method: {other}"),
        }))
        .await;
        let conn = CdpConnection::connect(&server.ws_url()).await.unwrap();

        assert_eq!(
            ref_hit(&conn, "tab-1", 2, (50.0, 50.0)).await.unwrap(),
            None
        );

        hit_backend.store(3, Ordering::SeqCst);
        assert_eq!(
            ref_hit(&conn, "tab-1", 2, (50.0, 50.0)).await.unwrap(),
            Some(RefHitMiss::Covered)
        );
    }
}
