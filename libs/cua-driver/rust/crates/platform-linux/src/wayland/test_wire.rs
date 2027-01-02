// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Wayland messages for the socket-pair compositor fixtures.

use std::io::Read;
use std::os::unix::net::UnixStream;

pub(super) fn push_string(out: &mut Vec<u8>, s: &str) {
    let bytes = s.as_bytes();
    let padded = (bytes.len() + 4) & !3;
    out.extend_from_slice(&((bytes.len() + 1) as u32).to_ne_bytes());
    out.extend_from_slice(bytes);
    out.resize(out.len() + padded - bytes.len(), 0);
}

pub(super) fn message(object: u32, opcode: u16, payload: &[u8]) -> Vec<u8> {
    let size = (8 + payload.len()) as u32;
    let mut out = Vec::with_capacity(size as usize);
    out.extend_from_slice(&object.to_ne_bytes());
    out.extend_from_slice(&((size << 16) | u32::from(opcode)).to_ne_bytes());
    out.extend_from_slice(payload);
    out
}

pub(super) fn global_event(registry: u32, name: u32, interface: &str, version: u32) -> Vec<u8> {
    let mut payload = Vec::new();
    payload.extend_from_slice(&name.to_ne_bytes());
    push_string(&mut payload, interface);
    payload.extend_from_slice(&version.to_ne_bytes());
    message(registry, 0, &payload)
}

pub(super) fn word(bytes: &[u8], index: usize) -> u32 {
    let start = index * 4;
    u32::from_ne_bytes(bytes[start..start + 4].try_into().unwrap())
}

pub(super) fn read_request(stream: &mut UnixStream) -> Option<Vec<u8>> {
    let mut request = vec![0; 8];
    stream.read_exact(&mut request).ok()?;
    let size = (word(&request, 1) >> 16) as usize;
    assert!(size >= 8 && size.is_multiple_of(4));
    request.resize(size, 0);
    stream.read_exact(&mut request[8..]).ok()?;
    Some(request)
}
