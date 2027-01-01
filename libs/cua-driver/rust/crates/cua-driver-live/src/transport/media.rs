// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Encode native pixels once, then publish the bytes to the ring or inline
//! them in stdio JSON. Only forwarded MCP responses arrive base64-encoded.

use crate::{camera::Capture, preview, MAX_FRAME_BYTES};
use anyhow::{bail, ensure, Context, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use cua_driver_core::image_utils::{RgbaFrame, ScreenshotEncoding};
use cua_driver_core::ipc::lanes::{
    Frame, FrameReader, FrameWriter, Message, PixelFormat, TargetEpoch, SLOTS,
};
use serde_json::{json, Value};
use std::sync::Arc;
use tokio::sync::{mpsc, watch};
mod forwarded;

pub(crate) use cua_driver_core::image_utils::EncodedScreenshot as Encoded;

/// Only live tool and preview images have the inline 3 MiB limit. Other
/// registry screenshots keep their own bounds and the ring capacity.
pub(crate) fn encode_image(frame: &RgbaFrame, encoding: ScreenshotEncoding) -> Result<Encoded> {
    let image = frame.encode_pixels(encoding)?;
    ensure!(
        image.bytes.len().div_ceil(3) * 4 <= MAX_FRAME_BYTES,
        "oversized frame"
    );
    Ok(image)
}

fn publish(image: &Encoded, ring: &mut FrameWriter, epoch: TargetEpoch) -> Result<Frame> {
    let format = match image.encoding {
        ScreenshotEncoding::Png => PixelFormat::Png,
        ScreenshotEncoding::Jpeg { .. } => PixelFormat::Jpeg,
    };
    ring.publish(&image.bytes, image.width, image.height, format, epoch)
}

impl Capture {
    /// Finish the image before granting a view. An encoding failure or size
    /// refusal must still close the watch instead of leaving a usable view.
    pub(crate) async fn encode(self, frame: Arc<RgbaFrame>) -> Result<Encoded> {
        tokio::task::spawn_blocking(move || encode_image(&frame, self.encoding)).await?
    }
}

#[derive(Clone)]
pub(super) struct Preview {
    pub epoch: TargetEpoch,
    pub frame: preview::Frame,
}

/// Local attachments are ordered alongside the MCP image blocks. Only the
/// producer supplies them. A forwarded JSON object can never name one.
pub(super) enum Attachments {
    Forwarded,
    Images(Vec<Encoded>),
    Preview(Arc<RgbaFrame>),
}

pub(super) struct Receipt {
    pub value: Value,
    pub attachments: Attachments,
}

impl Receipt {
    pub(super) fn pending_bytes(&self) -> usize {
        // A large accessibility tree can accompany even a tiny thumbnail.
        // Count its strings without serializing the whole reply on the actor.
        fn text_bytes(value: &Value) -> usize {
            match value {
                Value::String(s) => s.len(),
                Value::Array(items) => items.iter().map(text_bytes).sum(),
                Value::Object(fields) => fields.values().map(text_bytes).sum(),
                _ => 0,
            }
        }
        text_bytes(&self.value)
            + match &self.attachments {
                Attachments::Images(images) => {
                    images.iter().map(|i| i.bytes.len().div_ceil(3) * 4).sum()
                }
                Attachments::Preview(frame) => frame.pixels.len(),
                Attachments::Forwarded => 0,
            }
    }

    /// Resolve each attachment at the final edge. The preview is the only
    /// image that isn't already encoded as part of completing a tool call.
    fn attach(&mut self, mut transfer: impl FnMut(&Encoded) -> Result<Value>) -> Result<()> {
        match &self.attachments {
            Attachments::Preview(frame) => {
                let image = encode_image(frame, ScreenshotEncoding::Png)?;
                let path = if self.value.get("id").is_some() {
                    "/result/contents/0/blob"
                } else {
                    "/params/image/data"
                };
                let field = self
                    .value
                    .pointer_mut(path)
                    .context("missing preview field")?;
                *field = transfer(&image)?;
            }
            Attachments::Images(frames) => {
                let mut frames = frames.iter();
                for item in images(&mut self.value) {
                    let frame = frames.next().context("missing attachment")?;
                    let (mime, field) = image_field(item).unwrap();
                    ensure!(mime == frame.encoding.mime_type(), "wrong frame format");
                    ensure!(
                        item[field].is_null() || item[field] == "",
                        "image already has data"
                    );
                    item[field] = transfer(frame)?;
                }
                ensure!(frames.next().is_none(), "extra attachment");
            }
            Attachments::Forwarded => bail!("expected native attachments"),
        }
        Ok(())
    }

    pub(super) fn inline(mut self) -> Option<Value> {
        if self
            .attach(|image| Ok(Value::String(STANDARD.encode(&image.bytes))))
            .is_err()
        {
            // Drop a failed notification. A request still needs a receipt.
            self.value.get("id")?;
            unavailable(&mut self.value);
        }
        Some(self.value)
    }
}

enum Job {
    Preview(Preview),
    Receipt(TargetEpoch, Receipt),
}

pub(super) struct Media {
    receipts: mpsc::Sender<(TargetEpoch, Receipt)>,
    latest: watch::Sender<Option<Preview>>,
}

impl Media {
    pub(super) fn start(ring: FrameWriter, output: mpsc::Sender<Message>) -> Self {
        let (receipts, mut rx) = mpsc::channel(2);
        let (latest, mut watch) = watch::channel(None);
        tokio::spawn(async move {
            let mut ring = ring;
            let mut bytes = Vec::new();
            // One producer, no unbounded blocking pool queue. Receipts have
            // priority. A late viewer always skips straight to the latest frame.
            loop {
                let job = tokio::select! {
                    biased;
                    _ = output.closed() => break,
                    receipt = rx.recv() => match receipt {
                        Some((epoch, value)) => Job::Receipt(epoch, value),
                        None => break,
                    },
                    Ok(()) = watch.changed() => match watch.borrow_and_update().clone() {
                        Some(frame) => Job::Preview(frame),
                        None => continue,
                    },
                };
                let Ok((writer, buffer, message)) = tokio::task::spawn_blocking(move || {
                    let result = encode(&mut ring, &mut bytes, job);
                    (ring, bytes, result)
                })
                .await
                else {
                    break;
                };
                ring = writer;
                bytes = buffer;
                if let Some(message) = message {
                    if let Message::Frame { frame, window, .. } = &message {
                        // A cleared watch (Stop / target switch) invalidates
                        // work already in the encoder. Keep space for receipts.
                        if watch.borrow().as_ref().is_some_and(|active| {
                            active.epoch == frame.epoch && active.frame.window == *window
                        }) && output.capacity() > 2
                        {
                            let _ = output.try_send(message);
                        }
                    } else if output.send(message).await.is_err() {
                        break;
                    }
                }
            }
        });
        Self { receipts, latest }
    }

    pub(super) fn preview(&self, frame: Option<Preview>) {
        self.latest.send_replace(frame);
    }

    pub(super) fn receipt(&self, epoch: TargetEpoch, value: Receipt) -> Result<()> {
        self.receipts
            .try_send((epoch, value))
            .context("image output stalled")
    }
}

// Restrict attachment substitution to the MCP image and resource fields.
// Never recursively interpret tool data or caller-provided JSON as handles.
fn image_field(item: &Value) -> Option<(&str, &'static str)> {
    // Fail closed on malformed image blocks instead of leaking an
    // unbounded data field onto Lane 1.
    let mime = item["mimeType"].as_str().unwrap_or_default();
    if item["type"] == "image" {
        Some((mime, "data"))
    } else if mime.starts_with("image/") && item.get("blob").is_some() {
        Some((mime, "blob"))
    } else {
        None
    }
}

fn images(value: &mut Value) -> impl Iterator<Item = &mut Value> {
    let result = if value.get("error").is_some() {
        value.pointer_mut("/error/data")
    } else {
        value.get_mut("result")
    }
    .and_then(Value::as_object_mut);
    result
        .into_iter()
        .flat_map(|result| {
            let key = if result.contains_key("content") {
                "content"
            } else {
                "contents"
            };
            result
                .get_mut(key)
                .and_then(Value::as_array_mut)
                .into_iter()
                .flatten()
        })
        .map(|item| {
            if item["type"] == "resource" {
                &mut item["resource"]
            } else {
                item
            }
        })
        .filter(|item| image_field(item).is_some())
}

pub(super) fn has_images(value: &mut Value) -> bool {
    images(value).next().is_some()
}

fn unavailable(value: &mut Value) {
    *value = json!({"jsonrpc":"2.0", "id":value["id"], "error":{
        "code":-32603,"message":"Frame unavailable. Earlier actions may have run. Do not replay."}});
}

fn encode(ring: &mut FrameWriter, bytes: &mut Vec<u8>, job: Job) -> Option<Message> {
    match job {
        Job::Preview(Preview { epoch, frame }) => {
            let image = encode_image(&frame.payload, ScreenshotEncoding::Png).ok()?;
            Some(Message::Frame {
                frame: publish(&image, ring, epoch).ok()?,
                window: frame.window,
                sample: frame.sequence,
            })
        }
        Job::Receipt(epoch, mut receipt) => {
            let result = match &receipt.attachments {
                Attachments::Forwarded => forwarded::pack(ring, bytes, epoch, &mut receipt.value),
                Attachments::Images(images) if images.len() > SLOTS => {
                    Err(anyhow::anyhow!("too many images in one receipt"))
                }
                _ => {
                    receipt.attach(|image| Ok(serde_json::to_value(publish(image, ring, epoch)?)?))
                }
            };
            if result.is_err() {
                unavailable(&mut receipt.value);
            }
            Some(Message::Reply(receipt.value))
        }
    }
}

pub(crate) fn to_stdio(
    message: Message,
    reader: Option<&FrameReader>,
    bytes: &mut Vec<u8>,
) -> Result<Option<Value>> {
    Ok(Some(match message {
        Message::Reply(mut reply) => {
            let mut missing = false;
            for item in images(&mut reply) {
                let (_, field) = image_field(item).unwrap();
                let frame = serde_json::from_value(item[field].take())?;
                if !reader
                    .map(|r| r.copy_into(frame, bytes))
                    .transpose()?
                    .unwrap_or(false)
                {
                    missing = true;
                    break;
                }
                item[field] = Value::String(STANDARD.encode(&*bytes));
            }
            if missing {
                unavailable(&mut reply);
            }
            reply
        }
        Message::Notice(notice) => notice,
        Message::Interrupted { epoch, reason } => {
            json!({"jsonrpc":"2.0","method":"notifications/cua/interrupt",
            "params":{"view":epoch.0,"reason":reason}})
        }
        Message::Frame {
            frame,
            window,
            sample,
        } => {
            let Some(reader) = reader else {
                return Ok(None);
            };
            if !reader.copy_into(frame, bytes)? {
                return Ok(None);
            }
            let mime = match frame.pixel_format {
                PixelFormat::Png => "image/png",
                PixelFormat::Jpeg => "image/jpeg",
                _ => bail!("unsupported MCP frame format"),
            };
            json!({"jsonrpc":"2.0","method":"notifications/cua/frame","params":{
                "window":window,"sequence":sample,"display_only":true,
                "image":{"type":"image","mimeType":mime,"data":STANDARD.encode(&*bytes)}}})
        }
        Message::Focus { .. } | Message::Windows { .. } => return Ok(None),
    }))
}
