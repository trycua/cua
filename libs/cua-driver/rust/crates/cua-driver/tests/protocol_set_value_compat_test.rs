// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Linux wire-argument compatibility, without any desktop input.
//! Missing element tokens force the real handler to refuse before AT-SPI or
//! keyboard delivery. This certifies argument admission, not value delivery.
#![cfg(target_os = "linux")]

use cua_driver_testkit::DaemonDriver;
use serde_json::{json, Value};

#[test]
fn numeric_set_value_reaches_the_same_handler_directly_and_in_a_batch() {
    let mut driver = DaemonDriver::spawn().expect("spawn source-built driver");
    let expected = "set_value requires element_token to address the target element.";
    for value in [
        json!(0),
        json!(-12),
        json!(4.5),
        json!(18446744073709551615u64),
        json!(" 004.50 "),
    ] {
        let arguments = json!({"pid":1,"window_id":1,"value":value});
        let direct = driver.call_raw("set_value", json!(arguments));
        assert_eq!(direct["result"]["isError"], true, "{direct}");
        assert_eq!(direct["result"]["content"][0]["text"], expected, "{direct}");
        let batch = driver.call_raw(
            "run_steps",
            json!({"steps":[{"tool":"set_value","args":arguments}]}),
        );
        let result = &batch["result"]["structuredContent"];
        assert_ne!(result["code"], "invalid_batch", "{batch}");
        assert_eq!(result["steps"][0]["phase"], "action", "{batch}");
        assert_eq!(result["steps"][0]["message"], expected, "{batch}");
    }
    for value in [Value::Null, json!(true), json!([]), json!({})] {
        let direct = driver.call_raw("set_value", json!({"pid":1,"window_id":1,"value":value}));
        assert_eq!(
            direct["result"]["structuredContent"]["code"], "invalid_arguments",
            "{direct}"
        );
        let text = direct["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or_default();
        assert!(
            text.starts_with("set_value: 'value' must be a string or a number."),
            "{direct}"
        );
    }
}
