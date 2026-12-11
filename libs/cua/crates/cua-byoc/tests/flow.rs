// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The whole cloud flow against a scripted cloud and the fake relay,
//! through the sandbox layer: connect, create (the guest "joins" the relay
//! when the cloud boots it), find, stop and start, delete, rollback of a
//! failed create, and the sweeper leaving everything Cua did not create
//! exactly as it was.

use std::collections::BTreeMap;
use std::sync::Arc;

use cua_byoc::model::{self, Resource, Tier};
use cua_byoc::testing::FakeProvider;
use cua_byoc::{RelayAccess, Target};
use cua_host::testing::FakeRelay;
use cua_sandbox_core::byoc::DETAIL_RELAY_MACHINE;
use cua_sandbox_core::{CreateOptions, ProviderKind, Sandboxes};

struct World {
    dir: tempfile::TempDir,
    relay: Arc<FakeRelay>,
    sandboxes: Sandboxes,
    fake: Arc<FakeProvider>,
}

async fn world(tier: Tier) -> World {
    let dir = tempfile::tempdir().unwrap();
    let relay = Arc::new(FakeRelay::start().await);
    relay.add_account("acct-token", "user-1", Some("ada@example.com"));
    let fake = FakeProvider::new("aws", tier);
    let access = RelayAccess::new(
        relay.url.clone(),
        Arc::new(cua_host::relay::StaticToken("acct-token".into())),
    );
    let sandboxes = cua_byoc::install_with(
        Sandboxes::builder().state_dir(dir.path().join("sandboxes")),
        dir.path(),
        vec![fake.clone()],
        access,
    )
    .build();
    World {
        dir,
        relay,
        sandboxes,
        fake,
    }
}

fn aws() -> Target {
    Target {
        provider: "aws".into(),
        region: Some("us-west-2".into()),
        ..Default::default()
    }
}

/// When the cloud "boots" a machine, its cua-spacesd joins the relay.
fn guest_joins(w: &World) {
    let relay = w.relay.clone();
    w.fake.on_boot(Arc::new(move |spec, _| {
        relay.set_online(&spec.tags[model::tag::MACHINE], true, "0.1.0");
    }));
}

/// An image the registry lookup cannot resolve (hermetic: no network), run
/// as given; the family is Linux.
const IMAGE: &str = "registry.invalid/trycua/linux:24.04";

fn create(name: &str) -> CreateOptions {
    let mut o = CreateOptions::new(ProviderKind::Contrib, IMAGE);
    o.contrib = Some("aws".into());
    o.name = Some(name.into());
    o
}

#[tokio::test]
async fn a_cloud_sandbox_is_created_found_stopped_started_and_deleted() {
    let w = world(Tier::Vm).await;
    guest_joins(&w);
    // Not connected yet: says how to connect, creates nothing.
    let err = w.sandboxes.create(create("research")).await.unwrap_err();
    assert!(err.to_string().contains("cua cloud connect aws"), "{err}");
    assert!(w.fake.calls().is_empty());

    let clouds = w.sandboxes.clouds().unwrap();
    let c = clouds.connect(&aws(), false, Some(2)).await.unwrap();
    assert!(c.provider.connected);
    assert_eq!(c.provider.label, "Fake \u{b7} us-west-2");
    assert_eq!(c.provider.ttl_hours, 2);

    let sb = w.sandboxes.create(create("research")).await.unwrap();
    let details = sb.provider_details();
    let machine = details[DETAIL_RELAY_MACHINE].clone();
    assert!(machine.starts_with("cloud-"), "{machine}");
    // The VM was told to run the image joined to the relay, and end itself.
    let spec = w.fake.account.lock().unwrap().specs[0].clone();
    assert!(spec.user_data.starts_with("#cloud-config\n"));
    assert!(!spec.user_data.contains("cmt_"), "no token in clear text");
    assert_eq!(spec.tags[model::tag::MANAGED], "true");
    assert_eq!(spec.tags[model::tag::SPACE], "research");
    assert_eq!(spec.tags[model::tag::MACHINE], machine);
    assert_eq!(spec.ttl_secs, 2 * 3600);
    let owner = w.sandboxes.clouds().unwrap();
    let status = owner.status(None).await.unwrap();
    assert_eq!(status.resources.len(), 1);
    assert_eq!(status.resources[0].sandbox, "aws:research");
    assert_eq!(status.resources[0].machine, machine);

    // A listing from state shows where it runs and when it expires.
    let saved = w.sandboxes.persisted_details("research");
    assert_eq!(saved["place"], "Fake \u{b7} us-west-2");
    assert!(saved.contains_key("expires") && saved.contains_key("machine_type"));
    assert_eq!(
        w.sandboxes.cloud_of_relay_machine(&machine),
        Some(("aws".to_string(), "Fake \u{b7} us-west-2".to_string()))
    );

    // Spaces finds it by its relay machine.
    assert_eq!(
        w.sandboxes.by_relay_machine(&machine).unwrap().as_deref(),
        Some("research")
    );

    // Stop and start through the sandbox API.
    w.sandboxes.suspend("research").await.unwrap();
    assert!(w.fake.calls().iter().any(|c| c.starts_with("stop fake-")));
    w.sandboxes.resume("research").await.unwrap();
    assert!(w.fake.calls().iter().any(|c| c.starts_with("start fake-")));

    // Delete: the instance and the relay machine go, the record too.
    w.sandboxes.delete("research").await.unwrap();
    assert!(w.fake.calls().iter().any(|c| c.starts_with("delete fake-")));
    assert!(w.relay.machine(&machine).is_none());
    let status = w.sandboxes.clouds().unwrap().status(None).await.unwrap();
    assert!(status.resources.is_empty());
    assert!(w.fake.account.lock().unwrap().resources.is_empty());
}

#[tokio::test]
async fn a_failed_create_leaves_nothing_behind() {
    let w = world(Tier::Vm).await;
    let clouds = w.sandboxes.clouds().unwrap();
    clouds.connect(&aws(), false, None).await.unwrap();
    // The cloud refuses: nothing recorded, the relay machine forgotten,
    // the error is the cloud's.
    w.fake.account.lock().unwrap().fail_provision = true;
    let err = w.sandboxes.create(create("a")).await.unwrap_err();
    assert!(matches!(err, cua_sandbox_core::Error::Cloud(_)), "{err}");
    assert!(clouds.status(None).await.unwrap().resources.is_empty());

    // A guest that never joins (no boot hook) and a machine that dies:
    // the instance is deleted and nothing is left.
    w.fake.on_boot(Arc::new({
        let acct = w.fake.account.clone();
        move |_, r| {
            acct.lock().unwrap().resources.get_mut(&r.id).unwrap().state = "terminated".into();
        }
    }));
    let err = w.sandboxes.create(create("b")).await.unwrap_err();
    assert!(err.to_string().contains("terminated"), "{err}");
    assert!(w.fake.calls().iter().any(|c| c.starts_with("delete fake-")));
    assert!(w.fake.account.lock().unwrap().resources.is_empty());
    assert!(clouds.status(None).await.unwrap().resources.is_empty());

    // An image family the cloud cannot run is refused before any call.
    let before = w.fake.calls().len();
    let mut mac = create("c");
    mac.image = "registry.invalid/trycua/macos:26".into();
    let err = w.sandboxes.create(mac).await.unwrap_err();
    assert!(err.to_string().contains("not offered"), "{err}");
    assert_eq!(w.fake.calls().len(), before);
}

fn inventory(w: &World) -> BTreeMap<String, Resource> {
    w.fake.account.lock().unwrap().resources.clone()
}

#[tokio::test]
async fn the_sweeper_touches_only_what_this_owner_tagged_and_recorded() {
    let w = world(Tier::Vm).await;
    let clouds = w.sandboxes.clouds().unwrap();
    clouds.connect(&aws(), false, None).await.unwrap();
    let store = cua_byoc::Store::new(w.dir.path());
    let owner = store.owner_id().unwrap();
    let t = model::now();
    let old = t - 3600 * 24;
    let put = |id: &str, ty: &str, tags: BTreeMap<String, String>| {
        w.fake.preexisting(Resource {
            provider: "aws".into(),
            id: id.into(),
            resource_type: ty.into(),
            name: id.into(),
            created: old,
            tags,
            state: "running".into(),
            ..Default::default()
        });
    };
    // What the account already had: untagged, another owner's (even
    // expired), one that only looks like Cua's by name, a default group.
    put("i-untagged", "instance", BTreeMap::new());
    put(
        "i-other-owner",
        "instance",
        model::tags("someone-else", "x", "cloud-x", t - 10),
    );
    put(
        "cua-aws-lookalike",
        "instance",
        BTreeMap::from([("Name".to_string(), "cua-aws-1".to_string())]),
    );
    put("sg-default", "security_group", BTreeMap::new());
    let untouched = inventory(&w);

    // Cua's own: one expired, one orphan (no record), one live with its
    // sandbox recorded, and the shared security group.
    // The expired one's relay machine is registered (it joined once).
    RelayAccess::new(
        w.relay.url.clone(),
        Arc::new(cua_host::relay::StaticToken("acct-token".into())),
    )
    .register("cloud-00000000000000c1", "s1")
    .await
    .unwrap();
    put(
        "i-expired",
        "instance",
        model::tags(&owner, "s1", "cloud-00000000000000c1", t - 1),
    );
    put(
        "i-orphan",
        "instance",
        model::tags(&owner, "s2", "c2", t + 3600),
    );
    put(
        "i-live",
        "instance",
        model::tags(&owner, "s3", "c3", t + 3600),
    );
    put("sg-cua", "security_group", model::tags(&owner, "", "", 0));
    store
        .record(Resource {
            provider: "aws".into(),
            id: "i-live".into(),
            resource_type: "instance".into(),
            sandbox: "aws:s3".into(),
            state: "running".into(),
            created: old,
            expires: t + 3600,
            ..Default::default()
        })
        .unwrap();

    // Dry run: says what it would do, changes nothing.
    let before = inventory(&w);
    let r = clouds.sweep(Some("aws"), true, false).await.unwrap();
    assert!(r.dry_run);
    let action = |id: &str| {
        r.resources
            .iter()
            .find(|i| i.resource.id == id)
            .map(|i| i.action.clone())
    };
    assert_eq!(action("i-expired").as_deref(), Some("delete"));
    assert_eq!(action("i-orphan").as_deref(), Some("delete"));
    assert_eq!(action("i-live").as_deref(), Some("keep"));
    assert_eq!(action("sg-cua").as_deref(), Some("keep"));
    for id in untouched.keys() {
        assert_eq!(action(id), None, "{id} is not even listed");
    }
    assert_eq!(inventory(&w), before, "a dry run changes nothing");

    // For real: only Cua's expired and orphaned instances go.
    clouds.sweep(Some("aws"), false, false).await.unwrap();
    let after = inventory(&w);
    assert!(!after.contains_key("i-expired") && !after.contains_key("i-orphan"));
    assert!(after.contains_key("i-live") && after.contains_key("sg-cua"));
    for (id, r) in &untouched {
        assert_eq!(after.get(id), Some(r), "{id} unchanged");
    }

    // Deleting a sandbox's machine also removes its relay machine.
    assert!(w.relay.machine("cloud-00000000000000c1").is_none());
    assert!(
        !store
            .resources()
            .unwrap()
            .iter()
            .any(|r| r.resource_type == model::RELAY_MACHINE)
    );

    // all: every Cua resource, the shared group last; still nothing else.
    clouds.sweep(None, false, true).await.unwrap();
    assert_eq!(
        inventory(&w),
        untouched,
        "only what the account already had"
    );
    let deletes: Vec<String> = w
        .fake
        .calls()
        .into_iter()
        .filter(|c| c.starts_with("delete "))
        .collect();
    assert_eq!(
        deletes,
        vec![
            "delete i-expired",
            "delete i-orphan",
            "delete i-live",
            "delete sg-cua"
        ]
    );
}

#[tokio::test]
async fn connect_can_make_it_the_default_and_disconnect_forgets_it() {
    let w = world(Tier::Vm).await;
    let clouds = w.sandboxes.clouds().unwrap();
    let c = clouds.connect(&aws(), true, None).await.unwrap();
    assert!(c.provider.default);
    let cfg = std::fs::read_to_string(w.dir.path().join("config.toml")).unwrap();
    assert!(cfg.contains("on = \"aws\""), "{cfg}");
    let s = clouds.status(Some("aws")).await.unwrap();
    assert_eq!(s.default_on, "aws");
    assert!(s.providers[0].connected && s.providers[0].credentials.found);
    let d = clouds.disconnect("aws", false).await.unwrap();
    assert!(d.disconnected);
    let cfg = std::fs::read_to_string(w.dir.path().join("config.toml")).unwrap_or_default();
    assert!(!cfg.contains("aws"), "{cfg}");
    assert!(!clouds.status(None).await.unwrap().providers[0].connected);
    let err = clouds.status(Some("nope")).await.unwrap_err();
    assert!(matches!(err, cua_sandbox_core::Error::InvalidArgument(_)));
}

#[tokio::test]
async fn the_sweeper_removes_relay_machines_a_failed_create_left() {
    let w = world(Tier::Vm).await;
    let clouds = w.sandboxes.clouds().unwrap();
    clouds.connect(&aws(), false, None).await.unwrap();
    // A machine registered for a create whose rollback could not reach the
    // relay: recorded, not leaked.
    let access = RelayAccess::new(
        w.relay.url.clone(),
        Arc::new(cua_host::relay::StaticToken("acct-token".into())),
    );
    access
        .register("cloud-00000000000000aa", "left")
        .await
        .unwrap();
    let store = cua_byoc::Store::new(w.dir.path());
    store
        .record(Resource {
            provider: "aws".into(),
            id: "cloud-00000000000000aa".into(),
            resource_type: model::RELAY_MACHINE.into(),
            name: "cloud-00000000000000aa".into(),
            state: "orphaned".into(),
            ..Default::default()
        })
        .unwrap();
    let dry = clouds.sweep(Some("aws"), true, false).await.unwrap();
    let row = dry
        .resources
        .iter()
        .find(|i| i.resource.id == "cloud-00000000000000aa")
        .unwrap();
    assert_eq!(row.action, "delete");
    assert!(w.relay.machine("cloud-00000000000000aa").is_some());
    clouds.sweep(Some("aws"), false, false).await.unwrap();
    assert!(w.relay.machine("cloud-00000000000000aa").is_none());
    assert!(store.resources().unwrap().is_empty());
}

/// Boots a machine that dies: the cloud marks it terminated.
fn machine_dies(w: &World) {
    let acct = w.fake.account.clone();
    w.fake.on_boot(Arc::new(move |_, r| {
        acct.lock().unwrap().resources.get_mut(&r.id).unwrap().state = "terminated".into();
    }));
}

#[tokio::test]
async fn a_failed_boot_keeps_its_filtered_log_before_the_machine_is_deleted() {
    let w = world(Tier::Vm).await;
    let clouds = w.sandboxes.clouds().unwrap();
    clouds.connect(&aws(), false, None).await.unwrap();
    machine_dies(&w);
    let mut log = String::new();
    for i in 0..300 {
        log.push_str(&format!("[ {i}.0] kernel: line {i}\n"));
    }
    log.push_str("cloud-init: relay token cmt_PLANTED123456 written\n");
    log.push_str("cloud-init: docker pull failed: no space left on device\n");
    w.fake.account.lock().unwrap().boot_log = Some(log);

    let err = w
        .sandboxes
        .create(create("boot"))
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("terminated"), "{err}");
    assert!(err.contains("no space left on device"), "{err}");
    assert!(!err.contains("cmt_PLANTED"), "{err}");
    let path = w.dir.path().join("cloud/boot-logs/fake-1.log");
    assert!(err.contains(&path.display().to_string()), "{err}");

    let saved = std::fs::read_to_string(&path).unwrap();
    assert!(saved.contains("no space left on device"));
    assert!(!saved.contains("cmt_") && !saved.contains("PLANTED"));
    assert_eq!(saved.lines().count(), 200, "the last 200 lines");
    assert!(!saved.contains("line 50\n") && saved.contains("line 299"));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    // Read first, then deleted; nothing left behind.
    let calls = w.fake.calls();
    let read = calls.iter().position(|c| c == "boot_log fake-1").unwrap();
    let del = calls.iter().position(|c| c == "delete fake-1").unwrap();
    assert!(read < del, "{calls:?}");
    assert!(w.fake.account.lock().unwrap().resources.is_empty());
    assert!(clouds.status(None).await.unwrap().resources.is_empty());
}

#[tokio::test]
async fn an_unreadable_boot_log_never_blocks_the_rollback() {
    let w = world(Tier::Vm).await;
    let clouds = w.sandboxes.clouds().unwrap();
    clouds.connect(&aws(), false, None).await.unwrap();
    machine_dies(&w);
    w.fake.account.lock().unwrap().fail_boot_log = true;
    let err = w
        .sandboxes
        .create(create("a"))
        .await
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("terminated") && !err.contains("boot log saved"),
        "{err}"
    );
    assert!(w.fake.calls().iter().any(|c| c == "delete fake-1"));
    assert!(w.fake.account.lock().unwrap().resources.is_empty());
    assert!(!w.dir.path().join("cloud/boot-logs").exists());

    // A cloud with nothing on the console keeps nothing either.
    {
        let mut a = w.fake.account.lock().unwrap();
        a.fail_boot_log = false;
        a.boot_log = None;
    }
    let err = w
        .sandboxes
        .create(create("b"))
        .await
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("terminated") && !err.contains("boot log saved"),
        "{err}"
    );
    assert!(w.fake.account.lock().unwrap().resources.is_empty());
}

#[tokio::test]
async fn a_boot_log_that_never_arrives_is_given_up_on() {
    let w = world(Tier::Vm).await;
    let clouds = w.sandboxes.clouds().unwrap();
    clouds.connect(&aws(), false, None).await.unwrap();
    machine_dies(&w);
    w.fake.account.lock().unwrap().hang_boot_log = true;
    let started = std::time::Instant::now();
    let err = w
        .sandboxes
        .create(create("h"))
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("terminated"), "{err}");
    // The wait for the machine took at most ~20 s; the log's allowance is 20 s more.
    assert!(started.elapsed() < std::time::Duration::from_secs(60));
    assert!(w.fake.calls().iter().any(|c| c == "delete fake-1"));
    assert!(w.fake.account.lock().unwrap().resources.is_empty());
}

#[tokio::test]
async fn a_connections_own_limits_refuse_a_machine_before_any_cloud_call() {
    let w = world(Tier::Vm).await;
    guest_joins(&w);
    let clouds = w.sandboxes.clouds().unwrap();
    clouds.connect(&aws(), false, Some(2)).await.unwrap();
    let store = cua_byoc::Store::new(w.dir.path());
    let mut conn = store.connection("aws").unwrap().unwrap();
    let before = w.fake.calls().len();

    // Larger than the connection allows.
    conn.max_size = Some(cua_byoc::MaxSize {
        vcpu: 1,
        mem_gib: 1,
    });
    store.connect(conn.clone()).unwrap();
    let mut big = create("big");
    big.cpus = 2;
    big.memory_mb = 4096;
    let err = w.sandboxes.create(big).await.unwrap_err();
    assert!(
        matches!(err, cua_sandbox_core::Error::InvalidArgument(_)),
        "{err:?}"
    );
    assert!(
        err.to_string()
            .contains("allows machines up to 1 vCPU and 1 GB"),
        "{err}"
    );

    // This month's budget is used up.
    conn.max_size = None;
    conn.budget_usd_month = Some(0.0);
    store.connect(conn).unwrap();
    let err = w.sandboxes.create(create("over")).await.unwrap_err();
    assert!(matches!(err, cua_sandbox_core::Error::Cloud(_)), "{err:?}");
    assert!(
        err.to_string()
            .contains("budget of $0.00 this month is reached"),
        "{err}"
    );

    // Neither reached the cloud, nor recorded anything.
    assert_eq!(w.fake.calls().len(), before, "{:?}", w.fake.calls());
    assert!(store.resources().unwrap().is_empty());
}

#[tokio::test]
async fn abort_create_ends_the_instance_of_a_create_that_died_before_recording_it() {
    let w = world(Tier::Vm).await;
    let clouds = w.sandboxes.clouds().unwrap();
    clouds.connect(&aws(), false, None).await.unwrap();
    let store = cua_byoc::Store::new(w.dir.path());
    let owner = store.owner_id().unwrap();
    let machine = "cloud-00000000000000bb";
    // The record the create wrote before its cloud call. The client died
    // before the cloud answered, so the record has no instance id: the
    // journal leaves the rest to reconciling against the cloud's tags.
    store
        .record(Resource {
            provider: "aws".into(),
            resource_type: "instance".into(),
            name: "cua-aws-0000000000ff".into(),
            sandbox: "aws:cancelled".into(),
            machine: machine.into(),
            created: model::now(),
            tags: model::tags(&owner, "cancelled", machine, 0),
            state: "pending".into(),
            ..Default::default()
        })
        .unwrap();
    // What the cloud shows: the launched instance, tagged for that sandbox,
    // and no record of its id here.
    w.fake.account.lock().unwrap().resources.insert(
        "i-1".into(),
        Resource {
            provider: "aws".into(),
            id: "i-1".into(),
            resource_type: "instance".into(),
            name: "cua-aws-0000000000ff".into(),
            region: "us-west-2".into(),
            created: model::now(),
            tags: model::tags(&owner, "cancelled", machine, 0),
            state: "pending".into(),
            ..Default::default()
        },
    );
    w.sandboxes
        .contrib_provider("aws")
        .unwrap()
        .abort_create("cancelled")
        .await
        .unwrap();
    assert!(
        w.fake.account.lock().unwrap().resources.is_empty(),
        "{:?}",
        w.fake.account.lock().unwrap().resources
    );
    assert!(
        w.fake.calls().iter().any(|c| c == "delete i-1"),
        "{:?}",
        w.fake.calls()
    );
    assert!(clouds.status(None).await.unwrap().resources.is_empty());
}

#[tokio::test]
async fn abort_create_leaves_a_working_sandbox_of_another_name_alone() {
    let w = world(Tier::Vm).await;
    guest_joins(&w);
    let clouds = w.sandboxes.clouds().unwrap();
    clouds.connect(&aws(), false, None).await.unwrap();
    let keep = w.sandboxes.create(create("keep")).await.unwrap();
    let keep_machine = keep.provider_details()[DETAIL_RELAY_MACHINE].clone();
    // The next create never joins: aborting it must not touch `keep`.
    w.fake.on_boot(Arc::new(|_, _| {}));
    let sandboxes = w.sandboxes.clone();
    let create = tokio::spawn(async move { sandboxes.create(create("cancelled")).await });
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while w.fake.account.lock().unwrap().specs.len() < 2 {
        assert!(std::time::Instant::now() < deadline, "never provisioned");
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    create.abort();
    let _ = create.await;
    w.sandboxes
        .contrib_provider("aws")
        .unwrap()
        .abort_create("cancelled")
        .await
        .unwrap();
    assert!(w.sandboxes.get("keep").await.is_ok(), "keep still runs");
    assert!(w.relay.machine(&keep_machine).is_some());
    let rows = clouds.status(None).await.unwrap().resources;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].sandbox, "aws:keep");
}

/// A cancelled create takes only what it made: a sandbox of the same name
/// that was already running, and the instance an earlier create of that name
/// launched, are not its to remove.
#[tokio::test]
async fn abort_create_since_leaves_a_sandbox_of_the_same_name_that_came_before() {
    let w = world(Tier::Vm).await;
    guest_joins(&w);
    let clouds = w.sandboxes.clouds().unwrap();
    clouds.connect(&aws(), false, None).await.unwrap();
    let running = w.sandboxes.create(create("dup")).await.unwrap();
    let running_machine = running.provider_details()[DETAIL_RELAY_MACHINE].clone();
    let store = cua_byoc::Store::new(w.dir.path());
    let owner = store.owner_id().unwrap();
    // The create that is cancelled began after everything below existed.
    let since = model::now() + 1;
    // An earlier create of the same name died before the cloud answered: its
    // record has no id and is older than this create.
    let earlier = "cloud-00000000000000dd";
    store
        .record(Resource {
            provider: "aws".into(),
            resource_type: "instance".into(),
            name: "cua-aws-0000000000aa".into(),
            sandbox: "aws:dup".into(),
            machine: earlier.into(),
            created: since - 60,
            tags: model::tags(&owner, "dup", earlier, 0),
            state: "pending".into(),
            ..Default::default()
        })
        .unwrap();
    w.fake.account.lock().unwrap().resources.insert(
        "i-earlier".into(),
        Resource {
            provider: "aws".into(),
            id: "i-earlier".into(),
            resource_type: "instance".into(),
            name: "cua-aws-0000000000aa".into(),
            region: "us-west-2".into(),
            created: since - 60,
            tags: model::tags(&owner, "dup", earlier, 0),
            state: "pending".into(),
            ..Default::default()
        },
    );
    // This create's own record, written before its cloud call, and the
    // instance the cloud launched for it.
    let cancelled = "cloud-00000000000000cc";
    store
        .record(Resource {
            provider: "aws".into(),
            resource_type: "instance".into(),
            name: "cua-aws-0000000000bb".into(),
            sandbox: "aws:dup".into(),
            machine: cancelled.into(),
            created: since,
            tags: model::tags(&owner, "dup", cancelled, 0),
            state: "pending".into(),
            ..Default::default()
        })
        .unwrap();
    w.fake.account.lock().unwrap().resources.insert(
        "i-cancelled".into(),
        Resource {
            provider: "aws".into(),
            id: "i-cancelled".into(),
            resource_type: "instance".into(),
            name: "cua-aws-0000000000bb".into(),
            region: "us-west-2".into(),
            created: since,
            tags: model::tags(&owner, "dup", cancelled, 0),
            state: "pending".into(),
            ..Default::default()
        },
    );
    w.sandboxes
        .contrib_provider("aws")
        .unwrap()
        .abort_create_since("dup", since)
        .await
        .unwrap();
    assert!(
        w.sandboxes.get("dup").await.is_ok(),
        "the running sandbox stays"
    );
    assert!(w.relay.machine(&running_machine).is_some());
    let left = store.resources().unwrap();
    assert!(
        left.iter().any(|r| r.machine == running_machine),
        "{left:?}"
    );
    assert!(left.iter().any(|r| r.machine == earlier), "{left:?}");
    assert!(!left.iter().any(|r| r.machine == cancelled), "{left:?}");
    let ids: Vec<String> = w
        .fake
        .account
        .lock()
        .unwrap()
        .resources
        .keys()
        .cloned()
        .collect();
    assert_eq!(ids.len(), 2, "{ids:?}");
    assert!(ids.contains(&"i-earlier".to_string()), "{ids:?}");
    assert!(!ids.contains(&"i-cancelled".to_string()), "{ids:?}");
}
