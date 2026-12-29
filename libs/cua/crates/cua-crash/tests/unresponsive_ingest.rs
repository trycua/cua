//! An ingest that accepts connections and never answers does not hold up the
//! end of the process. Its own file: the panic hook and the SDK's main hub
//! are process-wide.

use std::net::TcpListener;
use std::sync::{Arc, mpsc};
use std::time::Duration;

#[test]
fn closing_never_waits_for_an_ingest_that_does_not_answer() {
    // Never accepted from: the system completes the handshake, and that is
    // all the client ever hears.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let (done, closed) = mpsc::channel();
    std::thread::spawn(move || {
        let guard = cua_crash::init_with(
            cua_crash::Config {
                dsn: format!("http://publickey@127.0.0.1:{port}/42"),
                release: None,
                environment: "local".into(),
                shell: "swift".into(),
                component: "core".into(),
            },
            Arc::new(|| true),
        )
        .expect("init");
        let _ = std::thread::spawn(|| panic!("test")).join();
        drop(guard);
        let _ = done.send(());
    });
    // The panic waits 2 s, the request ends after 3 s; the rest is slack for
    // a loaded machine.
    assert!(
        closed.recv_timeout(Duration::from_secs(20)).is_ok(),
        "closing crash reporting hung"
    );
    drop(listener);
}
