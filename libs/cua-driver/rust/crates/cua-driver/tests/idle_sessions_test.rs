// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The daemon's sweep ends idle sessions of SDK clients, and a client that
//! comes back gets a new one.

use cua_driver_testkit::{DaemonDriver, Driver};
use serde_json::json;
use std::time::{Duration, Instant};

#[test]
fn an_idle_session_is_reclaimed_and_recreated_by_its_next_call() {
    let env = [("CUA_DRIVER_RS_SESSION_IDLE_TTL_SECS", "1")];
    let mut driver = DaemonDriver::spawn_with_env(&env).expect("test daemon");
    let config = |driver: &mut DaemonDriver, args| driver.call("get_config", args);
    let named = || json!({"session": "named-idle"});
    assert!(!config(&mut driver, json!({})).is_error());
    assert!(!config(&mut driver, named()).is_error());

    // The runtime sweeps every 30 seconds; wait for it to reclaim both.
    let deadline = Instant::now() + Duration::from_secs(75);
    loop {
        let request = cua_driver_core::daemon::DaemonRequest::new("sessions_list");
        let reply = cua_driver_core::daemon::send_request(driver.socket(), &request).unwrap();
        let listed = reply.result.unwrap();
        if listed["sessions"].as_array().is_some_and(Vec::is_empty) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "idle sweep did not end the sessions: {listed}"
        );
        std::thread::sleep(Duration::from_millis(250));
    }
    assert!(!config(&mut driver, json!({})).is_error());
    assert!(!config(&mut driver, named()).is_error());

    // Only end_session makes the label refuse, with its working recovery.
    assert!(!driver.call("end_session", named()).is_error());
    let ended = config(&mut driver, named());
    assert!(ended.is_error());
    assert!(
        ended
            .text()
            .contains("start_session with session 'named-idle'"),
        "{}",
        ended.text()
    );
    assert!(!driver.call("start_session", named()).is_error());
    assert!(!config(&mut driver, named()).is_error());
}
