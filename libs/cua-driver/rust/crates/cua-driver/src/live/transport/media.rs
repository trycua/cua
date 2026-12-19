// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The SDK currently returns MCP image blocks. Remove their base64 at the
//! producer, before JSON framing. Only the stdio compatibility edge needs to
//! put it back. A native consumer can publish/read bytes directly.

use anyhow::{bail, ensure, Context, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use cua_driver_core::ipc::lanes::{
    Frame, FrameReader, FrameWriter, Message, PixelFormat, TargetEpoch, CAPACITY, SLOTS,
};
use serde_json::{json, Value};
use std::sync::Arc;
use tokio::sync::{mpsc, watch};
use zune_jpeg::{zune_core::bytestream::ZCursor, JpegDecoder};

#[derive(Clone)]
pub(super) struct Preview {
    pub epoch: TargetEpoch,
    pub window: u64,
    pub sample: u64,
    pub image: Arc<Value>,
}

enum Job {
    Preview(Preview),
    Receipt(TargetEpoch, Value),
}

pub(super) struct Media {
    receipts: mpsc::Sender<(TargetEpoch, Value)>,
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
                            active.epoch == frame.epoch && active.window == *window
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

    pub(super) fn receipt(&self, epoch: TargetEpoch, value: Value) -> Result<()> {
        self.receipts
            .try_send((epoch, value))
            .context("image output stalled")
    }
}

fn publish(
    ring: &mut FrameWriter,
    bytes: &mut Vec<u8>,
    epoch: TargetEpoch,
    mime: &str,
    data: &str,
) -> Result<Frame> {
    ensure!(data.len() <= CAPACITY.div_ceil(3) * 4, "frame too large");
    // Preserve the initialized portion of the scratch buffer between
    // frames. decode_vec would zero it first on every clear/append.
    bytes.resize(base64::decoded_len_estimate(data.len()), 0);
    let len = STANDARD.decode_slice(data, bytes)?;
    bytes.truncate(len);
    let (pixel_format, (width, height)) = match mime {
        "image/png" => (
            PixelFormat::Png,
            cua_driver_core::image_utils::png_dimensions(bytes)?,
        ),
        "image/jpeg" => {
            // image::ImageReader copies the entire JPEG just to read its
            // dimensions. The underlying decoder can read our slice in place.
            let mut decoder = JpegDecoder::new(ZCursor::new(bytes.as_slice()));
            decoder.decode_headers()?;
            let (w, h) = decoder.dimensions().context("missing JPEG dimensions")?;
            (PixelFormat::Jpeg, (w.try_into()?, h.try_into()?))
        }
        _ => bail!("unsupported frame format"),
    };
    ring.publish(bytes, width, height, pixel_format, epoch)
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

fn pack(
    ring: &mut FrameWriter,
    bytes: &mut Vec<u8>,
    epoch: TargetEpoch,
    value: &mut Value,
) -> Result<()> {
    for (i, item) in images(value).enumerate() {
        ensure!(i < SLOTS, "too many images in one receipt");
        let (mime, field) = image_field(item).unwrap();
        let frame = publish(
            ring,
            bytes,
            epoch,
            mime,
            item[field].as_str().context("missing image bytes")?,
        )?;
        item[field] = serde_json::to_value(frame)?;
    }
    Ok(())
}

fn unavailable(value: &mut Value) {
    *value = json!({"jsonrpc":"2.0", "id":value["id"], "error":{
        "code":-32603,"message":"Frame unavailable. Earlier actions may have run. Do not replay."}});
}

fn encode(ring: &mut FrameWriter, bytes: &mut Vec<u8>, job: Job) -> Option<Message> {
    match job {
        Job::Preview(Preview {
            epoch,
            window,
            sample,
            image,
        }) => {
            let frame = publish(
                ring,
                bytes,
                epoch,
                image["mimeType"].as_str()?,
                image["data"].as_str()?,
            )
            .ok()?;
            Some(Message::Frame {
                frame,
                window,
                sample,
            })
        }
        Job::Receipt(epoch, mut value) => {
            if pack(ring, bytes, epoch, &mut value).is_err() {
                unavailable(&mut value);
            }
            Some(Message::Reply(value))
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
