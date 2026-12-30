//! A panic goes to a local mock ingest only when consent is on, and what
//! arrives is scrubbed. One test function: the panic hook and the SDK's main
//! hub are process-wide.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

mod common;
use common::{config, mock_ingest};

fn panic_in_thread() {
    let _ = std::thread::spawn(|| {
        panic!("opened /Users/alicia/Secret Space.txt for alicia@example.com");
    })
    .join();
}

#[test]
fn consent_gates_and_scrubs() {
    // Consent off: the panic produces no request.
    let (port, bodies) = mock_ingest();
    let guard = cua_crash::init_with(config(port), Arc::new(|| false)).expect("init");
    panic_in_thread();
    drop(guard);
    std::thread::sleep(Duration::from_millis(300));
    assert!(
        bodies.lock().unwrap().is_empty(),
        "nothing may be sent with consent off"
    );

    // Consent on (and revoked later in the same run): the event arrives,
    // scrubbed.
    let (port, bodies) = mock_ingest();
    let on = Arc::new(AtomicBool::new(true));
    let flag = on.clone();
    let guard = cua_crash::init_with(config(port), Arc::new(move || flag.load(Ordering::SeqCst)))
        .expect("init");
    sentry::configure_scope(|s| {
        s.set_extra("note", "from /home/bobby/x".into());
        s.set_user(Some(sentry::User {
            email: Some("caroline@example.com".into()),
            ..Default::default()
        }));
    });
    sentry::add_breadcrumb(sentry::Breadcrumb {
        message: Some("click on Secret Space".into()),
        ..Default::default()
    });
    panic_in_thread();
    // The panic path flushes before it returns; no sleep needed.
    let got = bodies.lock().unwrap().clone();
    assert_eq!(got.len(), 1, "one envelope expected, got {got:?}");
    let body = &got[0];
    for leaked in [
        "alicia",
        "bobby",
        "caroline",
        "example.com",
        "Secret",
        "Space.txt",
    ] {
        assert!(!body.contains(leaked), "{leaked} leaked");
    }
    for want in [
        "\"type\":\"panic\"",
        "\"shell\":\"swift\"",
        "\"component\":\"core\"",
        "cua-spaces-desktop@0.0.0-test",
        "\"environment\":\"local\"",
        "~/",
    ] {
        assert!(body.contains(want), "{want} missing");
    }
    assert!(!body.contains("server_name"), "host name sent");
    assert!(!body.contains("\"user\""), "user sent");
    assert!(!body.contains("breadcrumbs"), "breadcrumbs sent");

    // Consent withdrawn mid-run: the next panic is dropped.
    on.store(false, Ordering::SeqCst);
    panic_in_thread();
    drop(guard);
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(
        bodies.lock().unwrap().len(),
        1,
        "revoked consent still sent"
    );
}
