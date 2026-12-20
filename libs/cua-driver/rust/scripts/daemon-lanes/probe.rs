// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

#![cfg(target_os = "linux")]

// One native consumer for both daemon builds. Verify every payload. Issue
// commands on an independent task so a slow read never delays the next send.
mod stats;

use anyhow::{bail, ensure, Context, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use cua_driver_core::ipc::{
    lanes::{self, Client, Frame, FrameReader, Message, Receiver, Surface},
    LocalIpcStream,
};
use serde_json::{json, Value};
use stats::now;
use std::{env, time::Duration};
use tokio::io::{AsyncBufReadExt, AsyncWrite, BufReader, ReadHalf};
use tokio::net::{unix::OwnedReadHalf, UnixStream};

fn fixture(path: &str, noise: bool) -> Result<()> {
    let mut seed = 0x1555_4655_u32;
    let mut rgb = vec![0; 1920 * 1080 * 3];
    for (index, pixel) in rgb.chunks_exact_mut(3).enumerate() {
        let (x, y) = (index % 1920, index / 1920);
        if noise || ((1280..1830).contains(&x) && (144..560).contains(&y)) {
            for b in pixel {
                seed ^= seed << 13;
                seed ^= seed >> 17;
                seed ^= seed << 5;
                *b = seed as u8;
            }
        } else {
            // Mixed compressibility: flat areas, contrasting rows of glyph-sized
            // shapes and a textured inset. Both fixtures are synthetic.
            let color = if y < 64 || x < 312 {
                [34, 45, 68]
            } else if x < 1180 && x % 9 < 6 && y % 28 < 11 && (x / 9 + 3 * (y / 28)) % 17 < 14 {
                [64, 76, 92]
            } else {
                [241, 243, 247]
            };
            pixel.copy_from_slice(&color);
        }
    }
    image::codecs::jpeg::JpegEncoder::new_with_quality(std::fs::File::create(path)?, 85).encode(
        &rgb,
        1920,
        1080,
        image::ExtendedColorType::Rgb8,
    )?;
    Ok(())
}

type Writer = Box<dyn AsyncWrite + Send + Unpin>;

enum Reader {
    Legacy(BufReader<OwnedReadHalf>),
    Native(Receiver<BufReader<ReadHalf<LocalIpcStream>>>),
}

async fn connect(path: &str, native: bool) -> Result<(Writer, Reader, Option<FrameReader>)> {
    if native {
        let client = Client::connect(
            path,
            Surface::Live {
                pid: None,
                foreground: false,
            },
        )
        .await?
        .context("v1 required")?;
        let reader = Reader::Native(client.reader);
        Ok((
            Box::new(client.writer),
            reader,
            Some(client.frames.context("no fd")?),
        ))
    } else {
        let (read, mut write) = UnixStream::connect(path).await?.into_split();
        lanes::send(&mut write, &json!({"method":"packed_mcp_stream","args":{}})).await?;
        let mut reader = BufReader::new(read);
        let mut ack = String::new();
        reader.read_line(&mut ack).await?;
        ensure!(serde_json::from_str::<Value>(&ack)?["ok"] == true);
        Ok((Box::new(write), Reader::Legacy(reader), None))
    }
}

async fn send(writer: &mut Writer, id: Value, method: &str, params: Value) -> Result<()> {
    lanes::send(
        writer,
        &json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}),
    )
    .await
}

async fn commands(
    mut writer: Writer,
    start: u64,
    end: u64,
    interrupt: bool,
) -> Result<(usize, usize, Writer)> {
    let mut sent = 0;
    let mut stops = 0;
    // Avoid phase-locking each Stop to a fixed point in the 30/60 Hz frame cycle.
    let mut timer = tokio::time::interval(Duration::from_micros(10_103));
    timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut waiting = false;
    loop {
        timer.tick().await;
        let t = now();
        if t >= end && !waiting {
            break;
        }
        send(&mut writer, json!(format!("p{t}")), "ping", json!({})).await?;
        sent += usize::from((start..end).contains(&t));
        if waiting {
            let t = now();
            send(
                &mut writer,
                json!(format!("s{t}")),
                "tools/call",
                json!({"name":"computer","arguments":{"stop":true}}),
            )
            .await?;
            stops += 1;
            waiting = false;
        } else if interrupt && sent % 10 == 5 && t >= start && t + 30_000_000 < end {
            send(
                &mut writer,
                json!(format!("w{t}")),
                "tools/call",
                json!({"name":"computer","arguments":{"wait_ms":500}}),
            )
            .await?;
            waiting = true;
        }
    }
    // Let the last publication cross the lane before the final control
    // marker can overtake it. The measurement window is already closed.
    tokio::time::sleep(Duration::from_millis(250)).await;
    send(&mut writer, json!("done"), "ping", json!({})).await?;
    Ok((sent, stops, writer))
}

enum Payload {
    Base64(Value),
    Slot(Frame),
}

// Both clients offload decoding/copying and verification. Only the framing
// work intrinsic to each protocol stays on the socket reader. Pausing the
// worker once a second exercises overwrite without blocking that reader.
fn consume(
    inbox: std::sync::mpsc::Receiver<(u64, Payload)>,
    ring: Option<FrameReader>,
    jpeg: Vec<u8>,
    start: u64,
    end: u64,
    pause_ms: u64,
) -> Result<(Vec<u64>, usize)> {
    let mut bytes = Vec::new();
    let mut frames = vec![];
    let mut stale = 0;
    let mut pause_at = start;
    for (sample, payload) in inbox {
        let measured = (start..end).contains(&sample);
        if pause_ms > 0 && measured && sample >= pause_at {
            std::thread::sleep(Duration::from_millis(pause_ms));
            pause_at += 1_000_000_000;
        }
        match payload {
            Payload::Base64(value) => {
                bytes.clear();
                STANDARD.decode_vec(
                    value["params"]["image"]["data"].as_str().context("data")?,
                    &mut bytes,
                )?;
            }
            Payload::Slot(frame) => {
                ensure!((frame.width, frame.height) == (1920, 1080));
                if !ring
                    .as_ref()
                    .context("missing ring")?
                    .copy_into(frame, &mut bytes)?
                {
                    stale += usize::from(measured);
                    continue;
                }
            }
        }
        let finished = now();
        ensure!(bytes == jpeg, "wrong or torn pixels");
        if measured {
            frames.push(finished - sample);
        }
    }
    Ok((frames, stale))
}

#[tokio::main(worker_threads = 2)]
async fn main() -> Result<()> {
    let args: Vec<_> = env::args().collect();
    if args[1] == "jpeg" {
        return fixture(&args[2], args[3] == "noise");
    }
    stats::sample();
    let start: u64 = args[3].parse()?;
    let end: u64 = args[4].parse()?;
    let jpeg = std::fs::read(&args[5])?;
    let pause_ms = args[6].parse()?;
    let (mut writer, mut input, ring) = connect(&args[2], args[1] == "native").await?;
    send(&mut writer, json!(0), "initialize", json!({})).await?;
    send(
        &mut writer,
        json!(1),
        "resources/subscribe",
        json!({"uri":"cua://live/preview","_meta":{"ai.cua/push":true}}),
    )
    .await?;
    let task = tokio::spawn(commands(writer, start, end, args[7] == "interrupt"));
    let (tx, rx) = std::sync::mpsc::sync_channel(32);
    let worker = std::thread::spawn(move || consume(rx, ring, jpeg, start, end, pause_ms));
    let (mut ping, mut stop) = (vec![], vec![]);
    let (mut wire, mut descriptor, mut interrupted) = (0, 0, 0);
    let (mut last_sample, mut last_seq) = (0, 0);
    let mut line = Vec::new();
    loop {
        let value = match &mut input {
            Reader::Legacy(reader) => {
                line.clear();
                ensure!(
                    reader.read_until(b'\n', &mut line).await? != 0,
                    "legacy EOF"
                );
                let value: Value = serde_json::from_slice(&line)?;
                if value["method"] == "notifications/cua/frame" {
                    let t = value["params"]["sequence"]
                        .as_u64()
                        .context("missing sequence")?;
                    ensure!(t > last_sample, "duplicate or out-of-order image");
                    last_sample = t;
                    wire = wire.max(line.len());
                    tx.try_send((t, Payload::Base64(value)))
                        .map_err(|_| anyhow::anyhow!("legacy consumer overloaded"))?;
                    continue;
                }
                value
            }
            Reader::Native(reader) => {
                let record = reader.receive().await?.context("native EOF")?;
                if let Message::Frame { frame, sample, .. } = &record.message {
                    ensure!(
                        *sample > last_sample && frame.frame_seq > last_seq,
                        "duplicate or out-of-order frame"
                    );
                    (last_sample, last_seq) = (*sample, frame.frame_seq);
                    // Report the largest serialized sizes, including larger
                    // offsets and sequences after the first trip around the ring.
                    line.clear();
                    serde_json::to_writer(&mut line, &record)?;
                    wire = wire.max(line.len() + 1);
                    line.clear();
                    serde_json::to_writer(&mut line, frame)?;
                    descriptor = descriptor.max(line.len());
                }
                match record.message {
                    Message::Reply(value) => value,
                    Message::Frame { frame, sample, .. } => {
                        tx.try_send((sample, Payload::Slot(frame)))
                            .map_err(|_| anyhow::anyhow!("native consumer overloaded"))?;
                        continue;
                    }
                    _ => continue,
                }
            }
        };
        let finished = now();
        if let Some(id) = value["id"].as_str() {
            if id == "done" {
                break;
            }
            let t = id[1..].parse::<u64>()?;
            // A final Stop still retires its measured turn if the OS
            // descheduled its sender across the end of the interval.
            if &id[..1] == "p" && !(start..end).contains(&t) {
                continue;
            }
            if &id[..1] == "w" {
                ensure!(
                    value["error"]["code"] == -32800,
                    "turn was not interrupted: {value}"
                );
                interrupted += 1;
            } else {
                ensure!(value.get("result").is_some(), "failed control: {value}");
                match &id[..1] {
                    "s" => stop.push(finished - t),
                    "p" => ping.push(finished - t),
                    _ => bail!("unexpected control id"),
                }
            }
        } else {
            ensure!(value.get("error").is_none(), "handshake failed: {value}");
        }
    }
    drop(tx);
    let (frames, stale) = worker.join().expect("frame worker panicked")?;
    let (sent, stops, _writer) = task.await??;
    ensure!(
        sent == ping.len() && stops == stop.len() && interrupted == stop.len(),
        "lost receipts: {sent} pings, {stops} stops, {interrupted} interrupted"
    );
    println!(
        "{}",
        json!({"ping":ping, "stop":stop, "frame":frames, "stale":stale,
        "frame_line_bytes":wire,"descriptor_bytes":descriptor,"interrupted":interrupted})
    );
    Ok(())
}
