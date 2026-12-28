// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Run alone so the idle override is local to this process.
use cua_driver_core::wire::Wire;
use std::time::Duration;

#[tokio::test(start_paused = true)]
async fn recording_idle_override_is_independent_of_the_session_ttl() {
    std::env::set_var("CUA_DRIVER_RS_RECORDING_IDLE_TTL_SECS", "2");
    let wire = Wire::new().shared();
    let dir = tempfile::tempdir().unwrap();
    wire.recording
        .start(dir.path().to_str().unwrap(), false, None)
        .unwrap();
    tokio::task::yield_now().await;
    tokio::time::advance(Duration::from_secs(1)).await;
    assert!(wire.recording.is_armed());
    tokio::time::advance(Duration::from_secs(1)).await;
    tokio::time::timeout(Duration::from_secs(1), async {
        while wire.recording.is_armed() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("idle recording was never finalized");
}
