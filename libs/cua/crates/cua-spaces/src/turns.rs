// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! One change at a time per key: what a change reads after it has its turn is
//! what the last one left.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

/// A lock per key, kept only while someone holds or waits for it.
#[derive(Debug, Default)]
pub(crate) struct Turns(Mutex<BTreeMap<String, Arc<tokio::sync::Mutex<()>>>>);

impl Turns {
    /// Waits for `key`'s turn, held until the guard drops.
    pub(crate) async fn wait(&self, key: &str) -> tokio::sync::OwnedMutexGuard<()> {
        let turn = {
            let mut turns = self.0.lock().unwrap_or_else(|e| e.into_inner());
            // Nobody holds or waits for these.
            turns.retain(|_, t| Arc::strong_count(t) > 1);
            turns.entry(key.to_string()).or_default().clone()
        };
        turn.lock_owned().await
    }
}
