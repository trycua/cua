//! Local sandbox lifetimes: `keep_alive` on a local sandbox records when it
//! ends and what ends it, and `expired_local` lists the ones the daemon must
//! end. State files only (temp state dir, no runtime, no host processes).

use cua_sandbox_core::{Error, LocalExpiry, LocalState, SandboxState, Sandboxes};
use std::time::{Duration, SystemTime};

fn record(name: &str, status: &str) -> SandboxState {
    SandboxState::Local(LocalState {
        name: name.into(),
        runtime_type: "qemu".into(),
        host: "127.0.0.1".into(),
        api_port: 1,
        status: status.into(),
        ..Default::default()
    })
}

fn names(v: Vec<(String, LocalExpiry)>) -> Vec<String> {
    let mut n: Vec<_> = v.into_iter().map(|(n, _)| n).collect();
    n.sort();
    n
}

#[tokio::test]
async fn keep_alive_sets_a_lifetime_that_expires() {
    let dir = tempfile::tempdir().unwrap();
    let sbx = Sandboxes::builder().state_dir(dir.path()).build();
    sbx.state().save(&record("a", "running")).unwrap();
    sbx.state().save(&record("b", "running")).unwrap();
    sbx.state().save(&record("never", "running")).unwrap();

    sbx.keep_alive("a", Duration::from_secs(60)).await.unwrap();
    sbx.keep_alive("b", Duration::from_secs(120)).await.unwrap();
    let now = SystemTime::now();
    assert!(sbx.expired_local(now).is_empty());
    let (at, action) = sbx.local_expiry("a").unwrap();
    assert_eq!(action, LocalExpiry::Delete);
    assert!(at > now + Duration::from_secs(55) && at <= now + Duration::from_secs(61));
    assert!(sbx.local_expiry("never").is_none());

    // 90 s later only `a` is over; at 3 min both are.
    assert_eq!(
        names(sbx.expired_local(now + Duration::from_secs(90))),
        ["a"]
    );
    assert_eq!(
        names(sbx.expired_local(now + Duration::from_secs(180))),
        ["a", "b"]
    );

    // A later keep_alive replaces the lifetime, also with a shorter one.
    sbx.keep_alive("b", Duration::from_secs(0)).await.unwrap();
    assert_eq!(
        names(sbx.expired_local(SystemTime::now() + Duration::from_secs(1))),
        ["b"]
    );
}

#[tokio::test]
async fn suspend_lifetimes_end_once() {
    let dir = tempfile::tempdir().unwrap();
    let sbx = Sandboxes::builder().state_dir(dir.path()).build();
    sbx.state().save(&record("p", "running")).unwrap();
    sbx.set_local_expiry("p", Duration::ZERO, Some(LocalExpiry::Suspend))
        .unwrap();
    let later = SystemTime::now() + Duration::from_secs(1);
    assert_eq!(
        sbx.expired_local(later),
        [("p".to_string(), LocalExpiry::Suspend)]
    );
    // A keep_alive without an action keeps `suspend`.
    sbx.keep_alive("p", Duration::ZERO).await.unwrap();
    assert_eq!(sbx.local_expiry("p").unwrap().1, LocalExpiry::Suspend);
    // Once suspended it is not ended again.
    sbx.state().set_status("p", "suspended").unwrap();
    assert!(sbx.expired_local(later).is_empty());
    // Clearing removes the lifetime and keeps the record readable.
    sbx.clear_local_expiry("p").unwrap();
    assert!(sbx.local_expiry("p").is_none());
    assert!(sbx.state().load("p").is_some());
}

#[tokio::test]
async fn keep_alive_on_an_unknown_sandbox_is_not_found() {
    let dir = tempfile::tempdir().unwrap();
    let sbx = Sandboxes::builder().state_dir(dir.path()).build();
    assert!(matches!(
        sbx.keep_alive("missing", Duration::from_secs(1)).await,
        Err(Error::NotFound(_))
    ));
}

#[test]
fn expiry_words() {
    assert_eq!(LocalExpiry::parse("kill"), Some(LocalExpiry::Delete));
    assert_eq!(LocalExpiry::parse("pause"), Some(LocalExpiry::Suspend));
    assert_eq!(LocalExpiry::parse("SUSPEND"), Some(LocalExpiry::Suspend));
    assert_eq!(LocalExpiry::parse("explode"), None);
}

/// 9999-12-31T23:59:59Z, the last time RFC 3339 can write.
const LAST: u64 = 253_402_300_799;

#[tokio::test]
async fn a_lifetime_no_clock_can_hold_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let sbx = Sandboxes::builder().state_dir(dir.path()).build();
    sbx.state().save(&record("a", "running")).unwrap();
    sbx.keep_alive("a", Duration::from_secs(60)).await.unwrap();
    let before = sbx.local_expiry("a");
    for too_long in [
        Duration::MAX,
        Duration::from_secs(i64::MAX as u64),
        Duration::from_secs(LAST),
    ] {
        let set = sbx.keep_alive("a", too_long).await;
        assert!(matches!(set, Err(Error::InvalidArgument(_))), "{set:?}");
    }
    // What it had stays.
    assert_eq!(sbx.local_expiry("a"), before);
}

/// An earlier Cua recorded such lifetimes: that sandbox never ends, and the
/// others still do.
#[test]
fn a_recorded_lifetime_past_every_clock_does_not_stop_the_others() {
    let dir = tempfile::tempdir().unwrap();
    let sbx = Sandboxes::builder().state_dir(dir.path()).build();
    for (name, at) in [("huge", u64::MAX), ("late", LAST + 1), ("over", 1)] {
        let SandboxState::Local(mut l) = record(name, "running") else {
            unreachable!()
        };
        l.extra.insert("expires_at_unix".into(), at.into());
        sbx.state().save(&SandboxState::Local(l)).unwrap();
    }
    assert_eq!(names(sbx.expired_local(SystemTime::now())), ["over"]);
    assert!(sbx.local_expiry("huge").is_none());
    assert!(sbx.local_expiry("late").is_none());
}

/// Clearing a lifetime while another writer changes or deletes the record
/// keeps what that one did.
#[test]
fn clearing_a_lifetime_keeps_a_concurrent_change() {
    let dir = tempfile::tempdir().unwrap();
    let sbx = Sandboxes::builder().state_dir(dir.path()).build();
    for name in ["changed", "deleted"] {
        sbx.state().save(&record(name, "running")).unwrap();
        sbx.set_local_expiry(name, Duration::from_secs(60), None)
            .unwrap();
        let file = dir.path().join(format!("{name}.json"));
        // Another process writes, with the store's lock held.
        let lock = std::fs::File::options()
            .write(true)
            .open(dir.path().join(".lock"))
            .unwrap();
        lock.lock().unwrap();
        std::thread::scope(|s| {
            let clear = s.spawn(|| sbx.clear_local_expiry(name));
            std::thread::sleep(Duration::from_millis(300));
            if name == "deleted" {
                std::fs::remove_file(&file).unwrap();
            } else {
                let mut raw = sbx.state().load_raw(name).unwrap();
                raw.insert("env_token".into(), "rotated".into());
                std::fs::write(&file, serde_json::to_vec(&raw).unwrap()).unwrap();
            }
            drop(lock);
            clear.join().unwrap().unwrap();
        });
    }
    assert!(sbx.state().load("deleted").is_none(), "brought back");
    let raw = sbx.state().load_raw("changed").unwrap();
    assert_eq!(raw["env_token"], "rotated");
    assert!(!raw.contains_key("expires_at_unix"));
}
