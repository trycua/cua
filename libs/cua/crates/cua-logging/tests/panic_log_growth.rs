// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! `init` in a process of its own (the panic hook is global): the panic log
//! of a process that survives its panics stays under the size cap.

const CAP: u64 = 10 * 1024 * 1024;

#[test]
fn a_running_process_keeps_its_panic_log_under_the_cap() {
    let directory = std::env::temp_dir().join(format!("cua-panic-growth-{}", std::process::id()));
    std::env::set_var("CUA_ENV_LOG_DIR", &directory);
    let guard = cua_logging::init("host").unwrap();
    let text = "x".repeat(1024 * 1024);
    // Several threads at once, as tasks of a daemon panic.
    let threads: Vec<_> = (0..4)
        .map(|_| {
            let text = text.clone();
            std::thread::spawn(move || {
                for _ in 0..4 {
                    let text = text.clone();
                    let _ = std::panic::catch_unwind(move || panic!("{text}"));
                }
            })
        })
        .collect();
    for t in threads {
        t.join().unwrap();
    }
    let _ = std::panic::catch_unwind(|| panic!("the newest panic"));

    let log = std::fs::read(guard.path()).unwrap();
    assert!(log.len() as u64 <= CAP, "{} bytes", log.len());
    assert!(log.len() as u64 > CAP / 4, "recent panics are kept");
    let end = String::from_utf8_lossy(&log[log.len().saturating_sub(256 * 1024)..]).into_owned();
    assert!(end.contains("the newest panic"));
    drop(guard);
    let _ = std::fs::remove_dir_all(&directory);
}
