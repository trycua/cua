//! Space lifetimes ([`Spaces::set_lifetime`]): recorded next to the
//! registry, listed once over, and ended by [`Spaces::reap_expired`] (the
//! daemon's loop). A Space added by an MCP URL on loopback stands in for any
//! registered Space: ending it forgets it. No VMs, no host processes.

use cua_sandbox_core::LocalExpiry;
use cua_sandbox_core::testing::McpTestServer;
use cua_spaces::{Error, Spaces};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

async fn registered(spaces: &Spaces, url: &str, name: &str) -> String {
    spaces
        .add(&format!("{url}/mcp"), None, Some(name.into()))
        .await
        .unwrap()
        .id
}

#[tokio::test]
async fn a_lifetime_ends_the_space_once_it_passes() {
    let server = McpTestServer::start("").await.unwrap();
    let home = tempfile::tempdir().unwrap();
    let spaces = Spaces::builder().home(home.path()).build();
    let id = registered(&spaces, &server.url, "short").await;

    let at = spaces
        .set_lifetime(&id, Duration::from_secs(60), None)
        .unwrap();
    let now = SystemTime::now();
    assert!(at > now + Duration::from_secs(55) && at <= now + Duration::from_secs(61));
    let l = spaces.lifetime("short").unwrap();
    assert_eq!(l.action(), LocalExpiry::Delete);
    assert!(spaces.expired(now).is_empty());
    assert_eq!(
        spaces.expired(now + Duration::from_secs(120)),
        [(id.clone(), LocalExpiry::Delete)]
    );
    // Nothing has passed yet: the reaper leaves it.
    assert!(spaces.reap_expired().await.is_empty());
    assert_eq!(spaces.list().unwrap().len(), 1);

    // A later call replaces it, here with a lifetime already over.
    spaces.set_lifetime(&id, Duration::ZERO, None).unwrap();
    assert_eq!(spaces.reap_expired().await, std::slice::from_ref(&id));
    assert!(spaces.list().unwrap().is_empty(), "the Space is gone");
    assert!(spaces.lifetime(&id).is_none(), "and so is its lifetime");
}

#[tokio::test]
async fn the_record_survives_a_new_spaces_handle() {
    let server = McpTestServer::start("").await.unwrap();
    let home = tempfile::tempdir().unwrap();
    let id = {
        let spaces = Spaces::builder().home(home.path()).build();
        let id = registered(&spaces, &server.url, "kept").await;
        spaces
            .set_lifetime(&id, Duration::from_secs(600), Some(LocalExpiry::Suspend))
            .unwrap();
        id
    };
    // What a daemon started later (or another process) reads.
    let again = Spaces::builder().home(home.path()).build();
    let l = again.lifetime(&id).unwrap();
    assert_eq!(l.action(), LocalExpiry::Suspend);
    // Without an action, a new lifetime keeps the old one's.
    again
        .set_lifetime(&id, Duration::from_secs(5), None)
        .unwrap();
    assert_eq!(again.lifetime(&id).unwrap().action(), LocalExpiry::Suspend);
    again.clear_lifetime(&id).unwrap();
    assert!(again.lifetime(&id).is_none());
}

#[tokio::test]
async fn a_space_that_cannot_be_turned_off_is_tried_again() {
    let server = McpTestServer::start("").await.unwrap();
    let home = tempfile::tempdir().unwrap();
    let spaces = Spaces::builder().home(home.path()).build();
    let id = registered(&spaces, &server.url, "always-on").await;
    // A Space added by address cannot be turned off: the reaper keeps its
    // lifetime and retries instead of dropping it.
    spaces
        .set_lifetime(&id, Duration::ZERO, Some(LocalExpiry::Suspend))
        .unwrap();
    assert!(spaces.reap_expired().await.is_empty());
    assert!(spaces.lifetime(&id).is_some());
    assert_eq!(spaces.list().unwrap().len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_lifetime_made_longer_while_others_end_is_kept() {
    let server = McpTestServer::start("").await.unwrap();
    let other = McpTestServer::start("").await.unwrap();
    let home = tempfile::tempdir().unwrap();
    let spaces = Spaces::builder().home(home.path()).build();
    let mut ids = [
        registered(&spaces, &server.url, "one").await,
        registered(&spaces, &other.url, "two").await,
    ];
    ids.sort();
    let [first, second] = ids;
    for id in [&first, &second] {
        spaces.set_lifetime(id, Duration::ZERO, None).unwrap();
    }
    // Ending the first one waits for the registry, which this test holds.
    let registry = std::fs::File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(spaces.registry().lock_path())
        .unwrap();
    registry.lock().unwrap();
    let reaper = spaces.clone();
    let reaped = tokio::spawn(async move { reaper.reap_expired().await });
    tokio::time::sleep(Duration::from_millis(700)).await;
    // Meanwhile another process gives the second one an hour more.
    let app = Spaces::builder().home(home.path()).build();
    app.set_lifetime(&second, Duration::from_secs(3600), None)
        .unwrap();
    drop(registry);

    assert_eq!(reaped.await.unwrap(), [first]);
    let left = app.list().unwrap();
    assert_eq!(left.len(), 1, "the second Space is still there");
    assert_eq!(left[0].id, second);
    assert!(app.lifetime(&second).unwrap().expires_at() > SystemTime::now());
}

#[tokio::test]
async fn unknown_spaces_have_no_lifetime() {
    let home = tempfile::tempdir().unwrap();
    let spaces = Spaces::builder().home(home.path()).build();
    assert!(matches!(
        spaces.set_lifetime("direct:127.0.0.1:9", Duration::from_secs(1), None),
        Err(Error::NotFound(_))
    ));
}

/// 9999-12-31T23:59:59Z.
const LAST_SECOND: u64 = 253_402_300_799;

#[tokio::test]
async fn a_lifetime_past_the_year_9999_is_refused() {
    let server = McpTestServer::start("").await.unwrap();
    let home = tempfile::tempdir().unwrap();
    let spaces = Spaces::builder().home(home.path()).build();
    let id = registered(&spaces, &server.url, "long").await;
    spaces
        .set_lifetime(&id, Duration::from_secs(600), Some(LocalExpiry::Suspend))
        .unwrap();
    let kept = spaces.lifetime(&id).unwrap();
    for too_long in [
        Duration::MAX,
        Duration::from_secs(i64::MAX as u64),
        Duration::from_secs(LAST_SECOND),
    ] {
        assert!(matches!(
            spaces.set_lifetime(&id, too_long, None),
            Err(Error::InvalidArgument(_))
        ));
    }
    assert_eq!(spaces.lifetime(&id).unwrap(), kept);
    // A very long one that can be written is fine.
    let years = Duration::from_secs(1000 * 365 * 24 * 3600);
    assert!(spaces.set_lifetime(&id, years, None).unwrap() > SystemTime::now());
}

#[tokio::test]
async fn a_recorded_end_no_clock_can_hold_never_comes_and_spares_the_others() {
    let server = McpTestServer::start("").await.unwrap();
    // Past the clock, past the year 9999, past 64 bits, before 1970.
    for bad in [
        "18446744073709551615",
        "253402300800",
        "99999999999999999999999",
        "-1",
    ] {
        let home = tempfile::tempdir().unwrap();
        let spaces = Spaces::builder().home(home.path()).build();
        let keep = registered(&spaces, &server.url, "keep").await;
        std::fs::write(
            home.path().join("space-lifetimes.json"),
            format!(
                r#"{{"{keep}": {{"expires_at_unix": {bad}, "on_expire": "delete"}},
                    "direct:gone": {{"expires_at_unix": 1, "on_expire": "delete"}}}}"#
            ),
        )
        .unwrap();
        assert!(spaces.lifetime(&keep).is_none(), "{bad}");
        assert_eq!(spaces.list().unwrap()[0].expires_at_unix, 0, "{bad}");
        // The other one is still found and handled.
        assert_eq!(
            spaces.expired(SystemTime::now()),
            [("direct:gone".to_string(), LocalExpiry::Delete)],
            "{bad}"
        );
        assert!(spaces.reap_expired().await.is_empty(), "{bad}");
        assert!(spaces.expired(SystemTime::now()).is_empty(), "{bad}");
        assert_eq!(spaces.list().unwrap().len(), 1, "{bad}: the Space stays");
    }
}

#[test]
fn a_huge_end_reads_as_the_last_one() {
    let l = cua_spaces::lifetimes::Lifetime {
        expires_at_unix: u64::MAX,
        on_expire: "delete".into(),
    };
    assert_eq!(
        l.expires_at(),
        UNIX_EPOCH + Duration::from_secs(LAST_SECOND)
    );
}
