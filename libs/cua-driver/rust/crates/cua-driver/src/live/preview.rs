// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! An MCP viewer can follow the app even during an action program. This is
//! a latest-value channel, never a queue. Reads cannot open a stream, renew
//! a lease, mint a view, or choose a target. Only SDK display-only images
//! can be published here.

use cua_driver_core::protocol::{Request, Response};
use serde_json::{json, Value};
use std::sync::Arc;
use tokio::{sync::watch, time::Instant};

const URI: &str = "cua://live/preview";

pub struct Frame {
    pub window: u64,
    pub sequence: u64,
    pub repaints: u64,
    pub at: Instant,
    pub image: Arc<Value>,
}

#[derive(Clone, Copy, Default)]
pub(super) struct Demand {
    pub subscribed: bool,
    pub polls: u64,
    pub actor: Option<Instant>,
}

#[derive(Clone)]
pub struct Publisher {
    pub latest: watch::Sender<Option<Frame>>,
    pub demand: watch::Sender<Demand>,
}

pub struct Viewer {
    #[cfg(feature = "experimental-realtime")]
    pub(super) push: bool,
    latest: watch::Receiver<Option<Frame>>,
    demand: watch::Sender<Demand>,
}

pub fn channel() -> (Publisher, Viewer) {
    let (frames, latest) = watch::channel(None);
    let demand = watch::Sender::new(Demand::default());
    (
        Publisher {
            latest: frames,
            demand: demand.clone(),
        },
        Viewer {
            latest,
            demand,
            #[cfg(feature = "experimental-realtime")]
            push: false,
        },
    )
}

impl Viewer {
    pub async fn notification(&mut self) -> Value {
        // Release the watch read lock before waiting. Actor checks also write demand.
        let subscribed = self.demand.borrow().subscribed;
        if !subscribed || self.latest.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
        #[cfg(feature = "experimental-realtime")]
        if self.push {
            if let Some(frame) = self.latest.borrow().as_ref() {
                return json!({"jsonrpc":"2.0","method":"notifications/cua/frame",
                    "params":{"window":frame.window,"sequence":frame.sequence,
                    "display_only":true,"image":frame.image.as_ref()}});
            }
        }
        json!({"jsonrpc":"2.0","method":"notifications/resources/updated","params":{"uri":URI}})
    }

    pub fn request(&mut self, req: &Request, id: Value) -> Response {
        let method = req.method.as_str();
        match method {
            "resources/list" => {
                return Response::ok(
                    id,
                    json!({"resources":[{
                        "uri": URI, "name":"Live window preview",
                        "description":"Latest display-only image. Never use for input. A computer view starts capture."
                    }]}),
                )
            }
            "resources/templates/list" => return Response::ok(id, json!({"resourceTemplates":[]})),
            "resources/read" | "resources/subscribe" | "resources/unsubscribe" => (),
            _ => return Response::method_not_found(id, method),
        }
        if req.params.as_ref().and_then(|p| p["uri"].as_str()) != Some(URI) {
            return Response::error(id, -32002, "Unknown live resource");
        }
        if method != "resources/read" {
            let wants_push = req
                .params
                .as_ref()
                .is_some_and(|p| p["_meta"]["ai.cua/push"] == true);
            #[cfg(not(feature = "experimental-realtime"))]
            if wants_push {
                return Response::error(
                    id,
                    -32602,
                    "ai.cua/push requires the experimental-realtime feature",
                );
            }
            #[cfg(feature = "experimental-realtime")]
            {
                self.push = method == "resources/subscribe" && wants_push;
            }
            self.demand.send_if_modified(|d| {
                let before = d.subscribed;
                d.subscribed = method == "resources/subscribe";
                d.subscribed != before
            });
            self.latest.borrow_and_update();
            return Response::ok(id, json!({}));
        }
        // A polling client gets the last frame immediately and requests
        // one refresh on an existing stream. Never extend the actor lease.
        self.demand.send_if_modified(|d| {
            if d.subscribed {
                return false;
            }
            d.polls = d.polls.wrapping_add(1);
            true
        });
        let latest = self.latest.borrow_and_update();
        let Some(frame) = latest.as_ref() else {
            return Response::error(id, -32002, "No active preview");
        };
        Response::ok(
            id,
            json!({"contents":[{
                "uri":URI, "mimeType":frame.image["mimeType"], "blob":frame.image["data"],
                "_meta":{"window":frame.window,"sequence":frame.sequence,"repaints":frame.repaints,
                    "age_ms":frame.at.elapsed().as_millis(),"display_only":true}
            }]}),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rpc(viewer: &mut Viewer, method: &str, uri: &str) -> Value {
        let req: Request = serde_json::from_value(json!({
            "jsonrpc":"2.0", "id":1, "method":method, "params":{"uri":uri}
        }))
        .unwrap();
        json!(viewer.request(&req, json!(1)))
    }

    #[cfg(feature = "experimental-realtime")]
    #[tokio::test]
    async fn push_delivers_display_only_pixels_without_a_view() {
        let (publisher, mut viewer) = channel();
        let req = serde_json::from_value(json!({"jsonrpc":"2.0","id":1,
            "method":"resources/subscribe","params":{"uri":URI,"_meta":{"ai.cua/push":true}}}))
        .unwrap();
        viewer.request(&req, json!(1));
        publisher.latest.send_replace(Some(Frame {
            window: 7,
            sequence: 4,
            repaints: 6,
            at: Instant::now(),
            image: Arc::new(json!({"data":"abc"})),
        }));
        assert_eq!(
            viewer.notification().await,
            json!({"jsonrpc":"2.0","method":"notifications/cua/frame",
            "params":{"window":7,"sequence":4,"image":{"data":"abc"},"display_only":true}})
        );
        let mut unsubscribe = req;
        unsubscribe.method = "resources/unsubscribe".into();
        viewer.request(&unsubscribe, json!(2));
        assert!(!viewer.push);
    }

    #[cfg(not(feature = "experimental-realtime"))]
    #[test]
    fn push_is_rejected_without_experimental_realtime() {
        let (_publisher, mut viewer) = channel();
        let req = serde_json::from_value(json!({"jsonrpc":"2.0","id":1,
            "method":"resources/subscribe","params":{"uri":URI,"_meta":{"ai.cua/push":true}}}))
        .unwrap();
        let reply = json!(viewer.request(&req, json!(1)));
        assert_eq!(reply["error"]["code"], -32602);
    }

    #[tokio::test]
    async fn a_slow_viewer_receives_only_the_latest_preview_and_no_authority() {
        let (publisher, mut viewer) = channel();
        assert_eq!(
            rpc(&mut viewer, "resources/subscribe", "cua://live/foreign")["error"]["code"],
            -32002
        );
        assert_eq!(
            rpc(&mut viewer, "resources/subscribe", URI)["result"],
            json!({})
        );
        assert!(publisher.demand.borrow().subscribed);
        for n in 1..=100 {
            publisher.latest.send_replace(Some(Frame {
                window: 13,
                sequence: n,
                repaints: n * 2,
                at: Instant::now(),
                image: Arc::new(json!({"mimeType":"image/png","data":n.to_string()})),
            }));
        }
        let notice = viewer.notification().await;
        assert_eq!(
            notice,
            json!({"jsonrpc":"2.0","method":"notifications/resources/updated","params":{"uri":URI}})
        );
        let reply = rpc(&mut viewer, "resources/read", URI);
        let image = &reply["result"]["contents"][0];
        assert_eq!(image["blob"], "100");
        assert_eq!(image["_meta"]["display_only"], true);
        assert_eq!(image["_meta"]["sequence"], 100);
        assert_eq!(image["_meta"]["repaints"], 200);
        assert!(image["_meta"].get("view").is_none());
        assert!(!viewer.latest.has_changed().unwrap());
        assert_eq!(publisher.demand.borrow().polls, 0);
        rpc(&mut viewer, "resources/unsubscribe", URI);
        assert!(!publisher.demand.borrow().subscribed);
        publisher.latest.send_replace(None);
        assert_eq!(
            rpc(&mut viewer, "resources/read", URI)["error"]["code"],
            -32002
        );
        assert_eq!(publisher.demand.borrow().polls, 1);
    }
}
