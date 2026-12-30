//! An empty `HOME` does not hide the home folder `USERPROFILE` names. Its own
//! file: the environment, the panic hook and the SDK's main hub are
//! process-wide.

use std::sync::Arc;

mod common;
use common::{config, mock_ingest};

#[test]
fn an_empty_home_does_not_hide_the_profile_folder() {
    // SAFETY: the only test of this process, before it starts a thread.
    unsafe {
        std::env::set_var("HOME", "");
        std::env::set_var("USERPROFILE", "/data/alicia");
    }
    let (port, bodies) = mock_ingest();
    let guard = cua_crash::init_with(config(port), Arc::new(|| true)).expect("init");
    sentry::configure_scope(|s| s.set_extra("note", "from /data/alicia/x".into()));
    let _ = std::thread::spawn(|| panic!("test")).join();
    drop(guard);
    let got = bodies.lock().unwrap().clone();
    assert_eq!(got.len(), 1, "one envelope expected, got {got:?}");
    assert!(!got[0].contains("alicia"), "the user name leaked");
    assert!(got[0].contains("from ~/x"), "{}", got[0]);
}
