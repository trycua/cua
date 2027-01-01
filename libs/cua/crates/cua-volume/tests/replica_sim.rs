// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Simulations of the replicated volume across machines: partitions, a
//! closed laptop, a takeover with the old owner waking up, jitter, big files
//! on a flapping link, a quorum of three. Time is scaled down (heartbeat
//! 50 ms) and the network is `SimNet`; the nodes are the real ones.

mod common;

use std::time::{Duration, Instant};

use common::*;
use cua_volume::backend::{Backend, Condition};
use cua_volume::replica::simnet::Impair;
use cua_volume::replica::{Config, Durability, PowerEvent};

/// Fast ticks for simulations, with enough slack on `ack_wait` and the silence
/// floor that real disk syncs on a busy runner do not look like a slow or dead
/// peer.
fn disk_tolerant_fast() -> Config {
    let mut cfg = Config::fast();
    cfg.ack_wait = Duration::from_secs(2);
    cfg.timing.floor = Duration::from_secs(2);
    cfg
}

#[tokio::test]
async fn two_machines_agree_on_an_owner_and_hold_two_copies() {
    let sim = Sim::with(&[("studio", 9000), ("laptop", 2000)], disk_tolerant_fast()).await;
    // Both started alone with a volume of their own; the less reliable one
    // joins the other's and the more reliable owns it.
    group_ready(&sim, "studio").await;
    let studio = sim.get("studio");
    let (meta, d) = studio
        .backend
        .put_durable("agents/ada/notes.md", b"hello".to_vec(), Condition::None)
        .await
        .unwrap();
    assert_eq!(
        d,
        Durability::Replicated(2),
        "the write waits for the second copy"
    );
    let laptop = sim.get("laptop");
    // The second copy holds the same version and bytes.
    let h = laptop
        .store
        .head("agents/ada/notes.md")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(h.version, meta.version);
    assert_eq!(
        laptop
            .store
            .get("agents/ada/notes.md", None)
            .await
            .unwrap()
            .0,
        b"hello"
    );
    let s = laptop.node.status().await;
    assert!(!s.i_own && s.owner == "studio" && s.copies_now == 2 && s.copies_wanted == 2);
    sim.shutdown().await;
}

#[tokio::test]
async fn a_write_on_the_laptop_goes_through_the_owner_and_both_see_it() {
    let sim = Sim::with(&[("studio", 9000), ("laptop", 2000)], disk_tolerant_fast()).await;
    group_ready(&sim, "studio").await;
    let laptop = sim.get("laptop");
    let (meta, d) = laptop
        .backend
        .put_durable("public/a.txt", b"from the laptop".to_vec(), Condition::None)
        .await
        .unwrap();
    assert_eq!(d, Durability::Replicated(2));
    // Read-your-writes on the laptop, and the owner has it.
    assert_eq!(
        laptop
            .backend
            .get("public/a.txt", None)
            .await
            .unwrap()
            .1
            .version,
        meta.version
    );
    assert_eq!(
        sim.get("studio")
            .store
            .head("public/a.txt")
            .await
            .unwrap()
            .unwrap()
            .version,
        meta.version
    );
    // A conditional write from the laptop is atomic across machines: a
    // second create-only loses.
    laptop
        .backend
        .put(
            "agents/ada/.cua-lease",
            b"laptop".to_vec(),
            Condition::IfNoneMatch,
        )
        .await
        .unwrap();
    let e = sim
        .get("studio")
        .backend
        .put(
            "agents/ada/.cua-lease",
            b"studio".to_vec(),
            Condition::IfNoneMatch,
        )
        .await
        .unwrap_err();
    assert_eq!(e.tag(), "precondition_failed");
    sim.shutdown().await;
}

#[tokio::test]
async fn a_closed_laptop_never_blocks_the_studio_and_catches_up_when_it_returns() {
    let sim = Sim::new(&[("studio", 9000), ("laptop", 2000)]).await;
    group_ready(&sim, "studio").await;
    let studio = sim.get("studio");
    studio
        .backend
        .put("agents/ada/before.txt", b"1".to_vec(), Condition::None)
        .await
        .unwrap();
    // The lid closes: the laptop says goodbye and goes dark.
    sim.get("laptop")
        .node
        .notify_power(PowerEvent::WillSleep)
        .await;
    // The OS gives the machine a moment between "will sleep" and sleep.
    tokio::time::sleep(Duration::from_millis(50)).await;
    sim.get("laptop").node.freeze(true);
    sim.cut("studio", "laptop");
    let t0 = Instant::now();
    let mut last = Durability::Pending;
    for i in 0..20 {
        let (_, d) = studio
            .backend
            .put_durable(
                &format!("agents/ada/out-{i}.txt"),
                format!("line {i}").into_bytes(),
                Condition::None,
            )
            .await
            .unwrap();
        last = d;
    }
    // 20 writes while the second machine is away took 20 short waits at
    // most, and each says there is one copy.
    assert_eq!(last, Durability::Local(1));
    assert!(
        t0.elapsed() < Duration::from_secs(20 * 400 / 1000 + 4),
        "writes were held up: {:?}",
        t0.elapsed()
    );
    let s = studio.node.status().await;
    assert!(
        s.unreplicated > 0,
        "the status says files are on one machine"
    );
    let words = studio.node.summary(Some("studio")).await;
    assert_eq!(words.holders_up, vec!["studio".to_string()]);
    assert_eq!(words.holders_away, vec!["laptop".to_string()]);
    // The lid opens.
    sim.heal("studio", "laptop");
    sim.get("laptop").node.freeze(false);
    sim.get("laptop")
        .node
        .notify_power(PowerEvent::DidWake)
        .await;
    eventually("the laptop catches up", 15, || async {
        converged(&sim, &["studio", "laptop"]).await
            && sim.get("studio").node.status().await.unreplicated == 0
    })
    .await;
    assert_eq!(heads(sim.get("laptop")).await.len(), 21);
    sim.shutdown().await;
}

#[tokio::test]
async fn changes_made_on_a_laptop_with_no_owner_are_saved_and_sync_later() {
    let sim = Sim::new(&[("studio", 9000), ("laptop", 2000)]).await;
    group_ready(&sim, "studio").await;
    sim.cut("studio", "laptop");
    let laptop = sim.get("laptop");
    eventually("the laptop sees the studio go", 10, || async {
        laptop.node.status().await.peers[0].health != "up"
    })
    .await;
    let (_, d) = laptop
        .backend
        .put_durable(
            "agents/ada/draft.md",
            b"written on a plane".to_vec(),
            Condition::None,
        )
        .await
        .unwrap();
    assert_eq!(d, Durability::Pending);
    // The laptop shows its own write, and says what is waiting.
    assert_eq!(
        laptop
            .backend
            .get("agents/ada/draft.md", None)
            .await
            .unwrap()
            .0,
        b"written on a plane"
    );
    let s = laptop.node.status().await;
    assert_eq!(s.pending.len(), 1);
    let words = laptop.node.summary(Some("studio")).await;
    assert_eq!(words.pending_here, 1);
    // A conditional write cannot be ordered without the owner: it fails
    // plainly instead of pretending.
    let e = laptop
        .backend
        .put(
            "agents/ada/.cua-lease",
            b"x".to_vec(),
            Condition::IfNoneMatch,
        )
        .await
        .unwrap_err();
    assert!(e.to_string().contains("cannot be reached"), "{e}");
    sim.heal("studio", "laptop");
    eventually("the studio takes the change", 15, || async {
        head_etag(sim.get("studio"), "agents/ada/draft.md")
            .await
            .is_some()
            && laptop.node.status().await.pending.is_empty()
    })
    .await;
    assert_eq!(
        sim.get("studio")
            .store
            .get("agents/ada/draft.md", None)
            .await
            .unwrap()
            .0,
        b"written on a plane"
    );
    eventually("both agree", 10, || async {
        converged(&sim, &["studio", "laptop"]).await
    })
    .await;
    sim.shutdown().await;
}

/// A device writes its presence record every 30 s and keeps only the newest
/// version of it. While the owner is away, each heartbeat used to be saved
/// as its own change whose bytes the next one deleted: the owner then asked
/// for bytes that were gone, again and again, and logged it every time.
#[tokio::test]
async fn saved_heartbeats_replace_each_other_instead_of_waiting_for_bytes_that_are_gone() {
    let sim = Sim::new(&[("studio", 9000), ("laptop", 2000)]).await;
    group_ready(&sim, "studio").await;
    sim.cut("studio", "laptop");
    let laptop = sim.get("laptop");
    eventually("the laptop sees the studio go", 10, || async {
        laptop.node.status().await.peers[0].health != "up"
    })
    .await;
    let key = format!("{}laptop.json", cua_volume::feed::DEVICES_PREFIX);
    for i in 0..4 {
        laptop
            .backend
            .put_durable(
                &key,
                format!("{{\"last_seen_ms\":{i}}}").into_bytes(),
                Condition::None,
            )
            .await
            .unwrap();
    }
    assert_eq!(laptop.node.status().await.pending.len(), 1);
    sim.heal("studio", "laptop");
    eventually("the studio takes the newest heartbeat", 15, || async {
        laptop.node.status().await.pending.is_empty()
            && sim
                .get("studio")
                .store
                .get(&key, None)
                .await
                .is_ok_and(|(b, _)| b == b"{\"last_seen_ms\":3}")
    })
    .await;
    sim.shutdown().await;
}

/// A saved change whose bytes are gone (what an older build left behind for
/// a presence record) can never be sent: it is forgotten, not retried forever.
#[tokio::test]
async fn a_saved_change_whose_bytes_are_gone_is_forgotten() {
    let sim = Sim::new(&[("studio", 9000), ("laptop", 2000)]).await;
    group_ready(&sim, "studio").await;
    sim.cut("studio", "laptop");
    let laptop = sim.get("laptop");
    eventually("the laptop sees the studio go", 10, || async {
        laptop.node.status().await.peers[0].health != "up"
    })
    .await;
    laptop
        .backend
        .put_durable("agents/ada/lost.md", b"gone".to_vec(), Condition::None)
        .await
        .unwrap();
    laptop
        .backend
        .put_durable("agents/ada/kept.md", b"kept".to_vec(), Condition::None)
        .await
        .unwrap();
    assert_eq!(laptop.node.status().await.pending.len(), 2);
    let spool = cua_volume::fs::FsBackend::new(laptop.dir.path().join("replica/spool"));
    let v = spool.versions("agents/ada/lost.md").await.unwrap();
    assert_eq!(v.len(), 1);
    std::fs::remove_file(
        spool
            .version_file("agents/ada/lost.md", &v[0].version)
            .unwrap(),
    )
    .unwrap();
    sim.heal("studio", "laptop");
    eventually("the studio takes the change", 15, || async {
        laptop.node.status().await.pending.is_empty()
            && head_etag(sim.get("studio"), "agents/ada/kept.md")
                .await
                .is_some()
    })
    .await;
    sim.shutdown().await;
}

#[tokio::test]
async fn two_machines_changing_one_file_keep_both_versions() {
    let sim = Sim::new(&[("studio", 9000), ("laptop", 2000)]).await;
    group_ready(&sim, "studio").await;
    sim.get("studio")
        .backend
        .put("agents/ada/plan.md", b"v0".to_vec(), Condition::None)
        .await
        .unwrap();
    eventually("replicated", 10, || async {
        head_etag(sim.get("laptop"), "agents/ada/plan.md")
            .await
            .is_some()
    })
    .await;
    sim.cut("studio", "laptop");
    let laptop = sim.get("laptop");
    eventually("laptop notices", 10, || async {
        laptop.node.status().await.peers[0].health != "up"
    })
    .await;
    laptop
        .backend
        .put(
            "agents/ada/plan.md",
            b"laptop edit".to_vec(),
            Condition::None,
        )
        .await
        .unwrap();
    sim.get("studio")
        .backend
        .put(
            "agents/ada/plan.md",
            b"studio edit".to_vec(),
            Condition::None,
        )
        .await
        .unwrap();
    sim.heal("studio", "laptop");
    eventually("both converge", 20, || async {
        converged(&sim, &["studio", "laptop"]).await
            && laptop.node.status().await.pending.is_empty()
    })
    .await;
    // The owner's version stays at the key; the laptop's edit is a copy.
    let st = sim.get("studio");
    assert_eq!(
        st.store.get("agents/ada/plan.md", None).await.unwrap().0,
        b"studio edit"
    );
    let all = heads(st).await;
    let copies: Vec<_> = all
        .iter()
        .filter(|(k, _)| k.contains("(conflict from laptop"))
        .collect();
    assert_eq!(copies.len(), 1, "{all:?}");
    assert_eq!(
        st.store.get(&copies[0].0, None).await.unwrap().0,
        b"laptop edit"
    );
    sim.shutdown().await;
}

/// The laptop owns the volume, is cut off, and writes; the studio takes
/// over and writes; the laptop wakes. Nothing is lost, there is one owner,
/// the laptop's stale records are refused, and both end up equal.
#[tokio::test]
async fn the_old_owner_waking_after_a_takeover_is_fenced_and_loses_nothing() {
    // The laptop is the more reliable one here, so it owns at the start and
    // gets the volume back at the end.
    let sim = Sim::new(&[("laptop", 9000), ("studio", 2000)]).await;
    group_ready(&sim, "laptop").await;
    let laptop = sim.get("laptop");
    let studio = sim.get("studio");
    laptop
        .backend
        .put("agents/ada/base.txt", b"base".to_vec(), Condition::None)
        .await
        .unwrap();
    laptop
        .backend
        .put("agents/ada/shared.txt", b"s0".to_vec(), Condition::None)
        .await
        .unwrap();
    eventually("studio holds the base", 10, || async {
        head_etag(studio, "agents/ada/shared.txt").await.is_some()
    })
    .await;
    // A partition: the laptop keeps writing as owner; nobody hears it.
    sim.cut("laptop", "studio");
    laptop
        .backend
        .put("agents/ada/lonely-1.txt", b"L1".to_vec(), Condition::None)
        .await
        .unwrap();
    laptop
        .backend
        .put(
            "agents/ada/shared.txt",
            b"laptop shared".to_vec(),
            Condition::None,
        )
        .await
        .unwrap();
    // The studio needs to order a write (an agent's fence): it takes over.
    needs_authority(studio, "spaces/dev/sessions/s1/fence-x").await;
    assert!(studio.node.status().await.i_own);
    studio
        .backend
        .put("agents/ada/studio-1.txt", b"S1".to_vec(), Condition::None)
        .await
        .unwrap();
    studio
        .backend
        .put(
            "agents/ada/shared.txt",
            b"studio shared".to_vec(),
            Condition::None,
        )
        .await
        .unwrap();
    assert!(!laptop.node.status().await.peers.is_empty());
    // The laptop still thinks it owns the volume and keeps writing.
    assert!(laptop.node.status().await.i_own);
    laptop
        .backend
        .put("agents/ada/lonely-2.txt", b"L2".to_vec(), Condition::None)
        .await
        .unwrap();
    sim.heal("laptop", "studio");
    eventually("everything converges", 30, || async {
        converged(&sim, &["laptop", "studio"]).await
            && laptop.node.status().await.pending.is_empty()
            && head_etag(studio, "agents/ada/lonely-2.txt").await.is_some()
    })
    .await;
    // The studio's era stood; nothing from the laptop's divergent tail was
    // applied as is.
    let st = studio.node.status().await;
    assert!(st.epoch >= 2, "{st:?}");
    // Nothing is lost: every written value is a head or a conflict copy.
    let mut values: Vec<Vec<u8>> = vec![];
    for (k, _) in heads(studio).await {
        values.push(studio.store.get(&k, None).await.unwrap().0);
    }
    for want in [
        b"base".to_vec(),
        b"L1".to_vec(),
        b"L2".to_vec(),
        b"S1".to_vec(),
        b"studio shared".to_vec(),
        b"laptop shared".to_vec(),
    ] {
        assert!(
            values.contains(&want),
            "lost {:?}: {:?}",
            String::from_utf8_lossy(&want),
            values
                .iter()
                .map(|v| String::from_utf8_lossy(v).to_string())
                .collect::<Vec<_>>()
        );
    }
    // The key both sides changed has the owner's value and a copy of the other.
    let owner_now = if studio.node.status().await.i_own {
        studio
    } else {
        laptop
    };
    let v = owner_now
        .store
        .get("agents/ada/shared.txt", None)
        .await
        .unwrap()
        .0;
    assert!(v == b"studio shared" || v == b"laptop shared");
    // The more reliable laptop gets the volume back, without anyone losing it.
    eventually("the volume goes back to the laptop", 20, || async {
        laptop.node.status().await.i_own && studio.node.status().await.owner == "laptop"
    })
    .await;
    let s = studio.node.status().await;
    assert!(s.handbacks >= 1 || laptop.node.status().await.handbacks >= 1);
    sim.shutdown().await;
}

#[tokio::test]
async fn a_goodbye_hands_the_volume_over_at_once() {
    let sim = Sim::new(&[("laptop", 9000), ("studio", 2000)]).await;
    group_ready(&sim, "laptop").await;
    sim.get("laptop")
        .backend
        .put("agents/ada/a.txt", b"a".to_vec(), Condition::None)
        .await
        .unwrap();
    eventually("replicated", 10, || async {
        head_etag(sim.get("studio"), "agents/ada/a.txt")
            .await
            .is_some()
    })
    .await;
    let t0 = Instant::now();
    sim.get("laptop")
        .node
        .notify_power(PowerEvent::WillSleep)
        .await;
    eventually("the studio owns the volume", 10, || async {
        sim.get("studio").node.status().await.i_own
    })
    .await;
    let took = t0.elapsed();
    // Silence alone needs the floor (250 ms) plus confirmation (400 ms).
    assert!(took < Duration::from_millis(600), "took {took:?}");
    sim.shutdown().await;
}

#[tokio::test]
async fn jitter_and_a_skewed_clock_cause_no_takeover() {
    let mut cfg = Config::fast();
    cfg.wall_skew_ms = 3_600_000; // the studio's clock is an hour ahead
    let sim = Sim::with(&[("laptop", 9000), ("studio", 2000)], cfg).await;
    group_ready(&sim, "laptop").await;
    sim.net.set_both(
        "laptop",
        "studio",
        Impair {
            latency: Duration::from_millis(30),
            jitter: Duration::from_millis(140),
            ..Default::default()
        },
    );
    let laptop = sim.get("laptop");
    for i in 0..40 {
        laptop
            .backend
            .put(
                &format!("agents/ada/j-{i}.txt"),
                vec![b'x'; 2000],
                Condition::None,
            )
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    eventually("replicated under jitter", 20, || async {
        converged(&sim, &["laptop", "studio"]).await
    })
    .await;
    for id in ["laptop", "studio"] {
        let s = sim.get(id).node.status().await;
        assert_eq!(s.takeovers, 0, "{id} took over on jitter");
        assert_eq!(s.epoch, 1, "{id}");
    }
    sim.shutdown().await;
}

fn sample(n: usize, seed: u8) -> Vec<u8> {
    (0..n)
        .map(|i| ((i as u64 * 2654435761 + seed as u64) >> 7) as u8)
        .collect()
}

#[tokio::test]
async fn a_big_file_survives_a_flapping_link_without_being_sent_again() {
    let mut cfg = Config::fast();
    cfg.block = 256 * 1024;
    cfg.data_timeout = Duration::from_secs(3);
    let sim = Sim::with(&[("studio", 9000), ("laptop", 2000)], cfg).await;
    group_ready(&sim, "studio").await;
    let size = 6 * 1024 * 1024;
    let body = sample(size, 3);
    // 100 kB per second each way: the file takes a minute without help, so
    // flap it.
    sim.net.set_both(
        "studio",
        "laptop",
        Impair {
            bandwidth: 2 * 1024 * 1024,
            latency: Duration::from_millis(5),
            ..Default::default()
        },
    );
    let before = sim.net.bytes("studio", "laptop");
    let studio = sim.get("studio");
    let w = {
        let b = studio.backend.clone();
        let body = body.clone();
        tokio::spawn(async move { b.put("agents/ada/big.bin", body, Condition::None).await })
    };
    // Cut the link a few times while it moves.
    for _ in 0..4 {
        tokio::time::sleep(Duration::from_millis(400)).await;
        sim.cut("studio", "laptop");
        tokio::time::sleep(Duration::from_millis(300)).await;
        sim.heal("studio", "laptop");
    }
    w.await.unwrap().unwrap();
    let t = Instant::now();
    eventually("the big file arrives intact", 25, || async {
        if t.elapsed().as_secs() % 5 == 4 {
            eprintln!(
                "laptop {:?}\nstudio {:?}",
                sim.get("laptop").node.status().await,
                sim.get("studio").node.status().await
            );
        }
        sim.get("laptop")
            .store
            .head("agents/ada/big.bin")
            .await
            .unwrap()
            .is_some()
    })
    .await;
    let got = sim
        .get("laptop")
        .store
        .get("agents/ada/big.bin", None)
        .await
        .unwrap()
        .0;
    assert_eq!(got.len(), size);
    assert_eq!(
        cua_volume::sha256_hex(&got),
        cua_volume::sha256_hex(&body),
        "bytes differ"
    );
    let moved = sim.net.bytes("studio", "laptop") - before;
    assert!(
        moved < (size as u64) * 2,
        "{moved} bytes crossed for a {size} byte file: it was sent again"
    );
    // A new version that only grows at the end costs its end, not the file.
    let mut longer = body.clone();
    longer.extend(sample(100 * 1024, 9));
    let b2 = sim.net.bytes("studio", "laptop");
    studio
        .backend
        .put("agents/ada/big.bin", longer.clone(), Condition::None)
        .await
        .unwrap();
    eventually("the longer version arrives", 30, || async {
        sim.get("laptop")
            .store
            .head("agents/ada/big.bin")
            .await
            .unwrap()
            .is_some_and(|h| h.size == longer.len() as u64)
    })
    .await;
    let moved2 = sim.net.bytes("studio", "laptop") - b2;
    assert!(
        moved2 < 1024 * 1024,
        "{moved2} bytes crossed for an append of 100 KiB"
    );
    sim.shutdown().await;
}

#[tokio::test]
async fn with_three_machines_a_lone_minority_does_not_take_over() {
    let sim = Sim::new(&[("studio", 9000), ("mini", 7000), ("laptop", 2000)]).await;
    group_ready(&sim, "studio").await;
    let mini = sim.get("mini");
    // The laptop keeps no copy (two copies: studio and mini).
    let s = sim.get("laptop").node.status().await;
    assert_eq!(s.role, cua_volume::replica::Role::Client);
    // The mini is cut off from both: it is a minority of one.
    sim.cut("mini", "studio");
    sim.cut("mini", "laptop");
    tokio::time::sleep(Duration::from_millis(2500)).await;
    let s = mini.node.status().await;
    assert_eq!(s.takeovers, 0, "a minority must not take over");
    assert_ne!(s.owner, "mini");
    // The studio goes away; the mini, back with the laptop, now has a
    // majority (itself and the laptop) and takes over.
    sim.heal("mini", "laptop");
    sim.heal("mini", "studio");
    sim.cut("studio", "mini");
    sim.cut("studio", "laptop");
    needs_authority(mini, "agents/ada/.cua-lease").await;
    assert!(mini.node.status().await.i_own);
    sim.shutdown().await;
}

#[tokio::test]
async fn a_machine_that_keeps_no_copy_reads_through_its_peers() {
    let sim = Sim::new(&[("studio", 9000), ("mini", 7000), ("laptop", 2000)]).await;
    group_ready(&sim, "studio").await;
    let laptop = sim.get("laptop");
    assert!(
        laptop.backend.remote(),
        "a client sits behind the block cache"
    );
    sim.get("studio")
        .backend
        .put("agents/ada/r.txt", b"read me".to_vec(), Condition::None)
        .await
        .unwrap();
    let (bytes, meta) = laptop.backend.get("agents/ada/r.txt", None).await.unwrap();
    assert_eq!(bytes, b"read me");
    assert_eq!(
        laptop
            .backend
            .get_range("agents/ada/r.txt", &meta.version, 5, 2)
            .await
            .unwrap(),
        b"me"
    );
    assert_eq!(laptop.backend.list("agents/").await.unwrap().len(), 1);
    // The owner goes away: the other copy serves.
    sim.cut("studio", "laptop");
    sim.cut("studio", "mini");
    eventually("the laptop reads from the mini", 15, || async {
        laptop.backend.get("agents/ada/r.txt", None).await.is_ok()
    })
    .await;
    // Someone needs an ordered write: the mini takes over (with the laptop's
    // vote), and a write from the client goes to it.
    needs_authority(sim.get("mini"), "agents/ada/.cua-lease").await;
    let (_, d) = laptop
        .backend
        .put_durable("agents/ada/w.txt", b"w".to_vec(), Condition::None)
        .await
        .unwrap();
    assert!(matches!(
        d,
        Durability::Local(_) | Durability::Replicated(_)
    ));
    sim.shutdown().await;
}

/// One answer carries a few MiB at most. A larger file still reads whole on
/// a machine that keeps no copy.
#[tokio::test]
async fn a_machine_that_keeps_no_copy_reads_large_files_too() {
    let sim = Sim::new(&[("studio", 9000), ("mini", 7000), ("laptop", 2000)]).await;
    group_ready(&sim, "studio").await;
    let big: Vec<u8> = (0..9u32 << 20).map(|i| (i % 251) as u8).collect();
    let studio = &sim.get("studio").backend;
    let put = studio.put("public/big.bin", big.clone(), Condition::None);
    let put = put.await.unwrap();
    let laptop = &sim.get("laptop").backend;
    for version in [None, Some(put.version.as_str())] {
        let (bytes, meta) = laptop.get("public/big.bin", version).await.unwrap();
        assert!(bytes == big, "{} bytes", bytes.len());
        assert_eq!(meta.etag, put.etag);
    }
    let end = big.len() as u64;
    for (offset, len, want) in [
        (0, end, &big[..]),
        (5, u64::MAX, &big[5..]),
        (end, 9, &big[..0]),
    ] {
        let got = laptop.get_range("public/big.bin", &put.version, offset, len);
        assert!(got.await.unwrap() == want, "{offset} {len}");
    }
    sim.shutdown().await;
}

#[tokio::test]
async fn a_restart_keeps_the_log_and_the_outbox() {
    let mut sim = Sim::new(&[("studio", 9000), ("laptop", 2000)]).await;
    group_ready(&sim, "studio").await;
    sim.cut("studio", "laptop");
    let laptop_id = "laptop";
    eventually("laptop sees the studio go", 10, || async {
        sim.get(laptop_id).node.status().await.peers[0].health != "up"
    })
    .await;
    sim.get("laptop")
        .backend
        .put(
            "agents/ada/kept.txt",
            b"survives a restart".to_vec(),
            Condition::None,
        )
        .await
        .unwrap();
    sim.restart("laptop").await;
    assert_eq!(sim.get("laptop").node.status().await.pending.len(), 1);
    sim.heal("studio", "laptop");
    eventually("the studio takes it after the restart", 20, || async {
        head_etag(sim.get("studio"), "agents/ada/kept.txt")
            .await
            .is_some()
            && sim.get("laptop").node.status().await.pending.is_empty()
    })
    .await;
    sim.shutdown().await;
}

/// A laptop on bad wifi comes and goes. It must never take the volume away
/// from the studio that runs the agent (its changes wait in the outbox), and
/// the studio's ordered writes (leases, fences) never wait for it.
#[tokio::test]
async fn a_flaky_laptop_never_takes_the_volume_from_the_studio() {
    let sim = Sim::new(&[("studio", 9000), ("laptop", 2000)]).await;
    group_ready(&sim, "studio").await;
    let studio = sim.get("studio");
    let laptop = sim.get("laptop");
    for round in 0..6 {
        sim.cut("studio", "laptop");
        tokio::time::sleep(Duration::from_millis(900)).await; // longer than detection
        laptop
            .backend
            .put(
                &format!("agents/ada/plane-{round}.txt"),
                vec![b'p'; 100],
                Condition::None,
            )
            .await
            .unwrap();
        // The studio's ordered writes are immediate.
        let t = Instant::now();
        studio
            .backend
            .put(
                &format!("agents/ada/.fence-{round}"),
                b"1".to_vec(),
                Condition::IfNoneMatch,
            )
            .await
            .unwrap();
        assert!(
            t.elapsed() < Duration::from_millis(1200),
            "the studio waited for the laptop"
        );
        sim.heal("studio", "laptop");
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
    eventually("everything lands", 30, || async {
        converged(&sim, &["studio", "laptop"]).await
            && laptop.node.status().await.pending.is_empty()
    })
    .await;
    let s = laptop.node.status().await;
    assert_eq!(s.takeovers, 0, "the laptop took the volume");
    assert_eq!(studio.node.status().await.epoch, 1);
    assert!(studio.node.status().await.i_own);
    assert_eq!(heads(studio).await.len(), 12);
    sim.shutdown().await;
}

/// The usual way a second machine arrives: the laptop already has a volume
/// with files in it, and the studio is new. The studio, the more reliable
/// one, ends up owning it; the laptop's files are not lost and are not
/// duplicated; writes from either side stay quick afterwards.
#[tokio::test]
async fn a_new_studio_joins_a_laptop_that_already_has_files() {
    let mut sim = Sim::with(&[("laptop", 2000)], disk_tolerant_fast()).await;
    let laptop_files = [
        ("agents/ada/old-1.txt", "one"),
        ("agents/ada/old-2.txt", "two"),
        ("public/readme.md", "hello"),
    ];
    for (k, v) in laptop_files {
        sim.get("laptop")
            .backend
            .put(k, v.as_bytes().to_vec(), Condition::None)
            .await
            .unwrap();
    }
    // The studio signs in: the laptop's machines list gains it.
    sim.members.push(member("studio", 9000));
    let studio_member = member("studio", 9000);
    sim.get("laptop")
        .node
        .set_members(vec![studio_member])
        .await;
    let dir = tempfile::tempdir().unwrap();
    sim.boot("studio", dir).await;
    group_ready(&sim, "studio").await;
    // Wait until the studio holds all three files and the laptop has
    // acknowledged the studio's replicated log records, so the follow-up write
    // does not queue behind the join batch.
    eventually("the laptop's files are on the studio, once", 20, || async {
        let studio = sim.get("studio").node.status().await;
        let laptop = sim.get("laptop").node.status().await;
        heads(sim.get("studio")).await.len() == 3
            && converged(&sim, &["studio", "laptop"]).await
            && laptop.pending.is_empty()
            && studio.i_own
            && studio.unreplicated == 0
            && studio.peers.iter().all(|p| p.connected && p.health == "up")
            && laptop.peers.iter().all(|p| p.connected && p.health == "up")
    })
    .await;
    for (k, v) in laptop_files {
        assert_eq!(
            sim.get("studio").store.get(k, None).await.unwrap().0,
            v.as_bytes()
        );
    }
    // A write from the laptop replicates within ack_wait without stalling or
    // falling back to local-only or pending.
    let (meta, d) = sim
        .get("laptop")
        .backend
        .put_durable("agents/ada/new.txt", b"n".to_vec(), Condition::None)
        .await
        .unwrap();
    assert_eq!(d, Durability::Replicated(2));
    assert_eq!(
        sim.get("studio")
            .store
            .head("agents/ada/new.txt")
            .await
            .unwrap()
            .unwrap()
            .version,
        meta.version
    );
    assert_eq!(
        sim.get("laptop")
            .store
            .head("agents/ada/new.txt")
            .await
            .unwrap()
            .unwrap()
            .version,
        meta.version
    );
    assert!(sim.get("laptop").node.status().await.pending.is_empty());
    // And in the other direction.
    let (meta2, d2) = sim
        .get("studio")
        .backend
        .put_durable("agents/ada/new2.txt", b"n".to_vec(), Condition::None)
        .await
        .unwrap();
    assert_eq!(d2, Durability::Replicated(2));
    assert_eq!(
        sim.get("laptop")
            .store
            .head("agents/ada/new2.txt")
            .await
            .unwrap()
            .unwrap()
            .version,
        meta2.version
    );
    assert_eq!(sim.get("studio").node.status().await.unreplicated, 0);
    sim.shutdown().await;
}

/// A laptop that vanishes without a goodbye (a dead battery, a dropped
/// link) is waited for at most twice: after two writes whose second copy
/// never came, the studio stops waiting until the laptop answers again.
///
/// The waits are counted, not timed: how long a write takes is mostly the
/// disk's doing.
#[tokio::test]
async fn a_laptop_that_vanishes_without_a_goodbye_costs_the_studio_two_waits() {
    let mut cfg = Config::fast();
    // Long enough that a slow disk does not pass for a laptop too slow to
    // wait for.
    cfg.ack_wait = Duration::from_secs(2);
    // The failure detector stays out of it: only the missed acknowledgements
    // can end the waiting.
    cfg.timing.floor = Duration::from_secs(120);
    let ack_wait = cfg.ack_wait;
    let sim = Sim::with(&[("studio", 9000), ("laptop", 2000)], cfg).await;
    group_ready(&sim, "studio").await;
    let studio = sim.get("studio");
    let put = async |key: &str| {
        studio
            .backend
            .put_durable(key, vec![b'v'; 100], Condition::None)
            .await
            .unwrap()
            .1
    };
    eventually("the laptop acknowledges promptly", 30, || async {
        let t = Instant::now();
        put("agents/ada/warm.txt").await == Durability::Replicated(2) && t.elapsed() < ack_wait / 4
    })
    .await;
    sim.get("laptop").node.freeze(true);
    // A stopped process behind an open connection: nothing arrives, nothing
    // is reset.
    sim.net.set_both(
        "studio",
        "laptop",
        Impair {
            hold: true,
            ..Default::default()
        },
    );
    let before = studio.node.ack_waits();
    let mut waits = vec![];
    for i in 0..12 {
        let d = put(&format!("agents/ada/v-{i}.txt")).await;
        assert_eq!(d, Durability::Local(1), "write {i}");
        waits.push(studio.node.ack_waits() - before);
    }
    assert_eq!(waits, [1, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2]);
    assert_eq!(
        studio.node.status().await.peers[0].health,
        "up",
        "the detector ended the waiting, not the missed acknowledgements"
    );
    // It answers again, and is waited for again.
    sim.get("laptop").node.freeze(false);
    sim.heal("studio", "laptop");
    eventually(
        "new writes wait for the laptop again and it holds them",
        30,
        || async {
            let before = studio.node.ack_waits();
            put("agents/ada/back.txt").await == Durability::Replicated(2)
                && studio.node.ack_waits() > before
        },
    )
    .await;
    sim.shutdown().await;
}

/// A machine whose process is gone answers dials with a refusal. That is
/// far better evidence than silence, so the volume does not wait out the
/// silence window before a machine that needs authority takes over.
#[tokio::test]
async fn a_machine_that_refuses_connections_is_replaced_faster_than_a_silent_one() {
    // Silence would need 1.5 s of quiet and 3 s of confirmation.
    let mut cfg = Config::fast();
    cfg.timing.floor = Duration::from_millis(1500);
    cfg.timing.confirm = Duration::from_millis(3000);
    let sim = Sim::with(&[("laptop", 9000), ("studio", 2000)], cfg.clone()).await;
    group_ready(&sim, "laptop").await;
    // The owner's process dies: its connections break, nothing answers.
    sim.get("laptop").node.freeze(true);
    sim.net.leave("laptop");
    let t = Instant::now();
    needs_authority(sim.get("studio"), "agents/ada/.cua-lease").await;
    let took = t.elapsed();
    assert!(
        took < cfg.timing.floor + cfg.timing.confirm - Duration::from_millis(1500),
        "took {took:?}, as long as silence would"
    );
    assert!(sim.get("studio").node.status().await.i_own);
    sim.shutdown().await;
}

/// An older Cua Spaces build on the same home writes to the store directly
/// (it does not know about replication). When the new build starts again
/// those changes are found and reach the other machine; nothing is lost and
/// nothing diverges silently.
#[tokio::test]
async fn changes_an_older_build_made_behind_replications_back_still_arrive() {
    let mut sim = Sim::new(&[("studio", 9000), ("laptop", 2000)]).await;
    group_ready(&sim, "studio").await;
    sim.get("studio")
        .backend
        .put("agents/ada/a.txt", b"a".to_vec(), Condition::None)
        .await
        .unwrap();
    sim.get("studio")
        .backend
        .put("agents/ada/b.txt", b"b".to_vec(), Condition::None)
        .await
        .unwrap();
    eventually("replicated", 10, || async {
        converged(&sim, &["studio", "laptop"]).await && heads(sim.get("laptop")).await.len() == 2
    })
    .await;
    // Both machines stop cleanly (the app is quit); an older build then
    // writes on each home.
    let (studio_store, laptop_store) = (
        sim.get("studio").store.clone(),
        sim.get("laptop").store.clone(),
    );
    sim.get("studio").node.shutdown().await;
    sim.get("laptop").node.shutdown().await;
    studio_store
        .put(
            "agents/ada/a.txt",
            b"a, edited by the old build".to_vec(),
            Condition::None,
        )
        .await
        .unwrap();
    studio_store
        .put(
            "agents/ada/from-old-build.txt",
            b"new".to_vec(),
            Condition::None,
        )
        .await
        .unwrap();
    laptop_store
        .delete("agents/ada/b.txt", Condition::None)
        .await
        .unwrap();
    // The new build starts again on both.
    sim.restart("studio").await;
    sim.restart("laptop").await;
    group_ready(&sim, "studio").await;
    eventually("the changes reach both machines", 30, || async {
        converged(&sim, &["studio", "laptop"]).await
            && sim.get("laptop").node.status().await.pending.is_empty()
            && head_etag(sim.get("laptop"), "agents/ada/from-old-build.txt")
                .await
                .is_some()
    })
    .await;
    assert_eq!(
        sim.get("laptop")
            .store
            .get("agents/ada/a.txt", None)
            .await
            .unwrap()
            .0,
        b"a, edited by the old build"
    );
    assert!(
        head_etag(sim.get("studio"), "agents/ada/b.txt")
            .await
            .is_none(),
        "the delete arrived"
    );
    sim.shutdown().await;
}

/// The first time replication touches a Volume that has files, a copy of its
/// heads is taken; a directory prepared by a newer format is refused.
#[tokio::test]
async fn turning_replication_on_backs_up_the_heads_and_refuses_a_newer_format() {
    let dir = tempfile::tempdir().unwrap();
    let store = cua_volume::fs::FsBackend::new(dir.path().join("data"));
    for i in 0..5 {
        store
            .put(
                &format!("agents/ada/f{i}.txt"),
                vec![b'x'; 10 + i],
                Condition::None,
            )
            .await
            .unwrap();
    }
    let net = cua_volume::replica::simnet::SimNet::new();
    let (tr, _rx) = net.join("m");
    let node = cua_volume::replica::ReplicaNode::open(
        Config::fast(),
        "m",
        "m",
        dir.path(),
        store.clone(),
        std::sync::Arc::new(tr),
        vec![common::member("m", 5000)],
    )
    .await
    .unwrap();
    let backups: Vec<_> = std::fs::read_dir(dir.path().join("replica/backup"))
        .unwrap()
        .collect();
    assert_eq!(backups.len(), 1, "one backup of the heads");
    // The Volume's own files are untouched.
    assert_eq!(store.list("").await.unwrap().len(), 5);
    node.shutdown().await;
    drop(node);
    // A newer format is refused with a plain message.
    std::fs::write(
        dir.path().join("replica/format.json"),
        br#"{"format":99,"created_ms":1}"#,
    )
    .unwrap();
    let (tr2, _rx2) = net.join("m2");
    let e = cua_volume::replica::ReplicaNode::open(
        Config::fast(),
        "m",
        "m",
        dir.path(),
        store,
        std::sync::Arc::new(tr2),
        vec![common::member("m", 5000)],
    )
    .await
    .unwrap_err();
    assert!(e.to_string().contains("newer Cua Spaces"), "{e}");
}

/// A machine that wrote while the owner was away and then became the owner
/// itself must put those writes in the log so the other machine gets them
/// (they were visible on the writing machine as heads of their own).
#[tokio::test]
async fn writes_made_while_apart_by_the_machine_that_takes_over_reach_the_other() {
    let sim = Sim::new(&[("studio", 9000), ("laptop", 2000)]).await;
    group_ready(&sim, "studio").await;
    sim.cut("studio", "laptop");
    let laptop = sim.get("laptop");
    eventually("the laptop sees the studio go", 10, || async {
        laptop.node.status().await.peers[0].health != "up"
    })
    .await;
    // Written while the owner is away: saved, visible here, not in any log.
    laptop
        .backend
        .put(
            "agents/laptop-w/p1",
            b"typed on a plane".to_vec(),
            Condition::None,
        )
        .await
        .unwrap();
    // The laptop then needs an ordered write and becomes the owner.
    needs_authority(laptop, "agents/ada/.cua-lease").await;
    assert!(laptop.node.status().await.i_own);
    sim.heal("studio", "laptop");
    eventually("the studio has it too", 30, || async {
        converged(&sim, &["studio", "laptop"]).await
            && head_etag(sim.get("studio"), "agents/laptop-w/p1")
                .await
                .is_some()
    })
    .await;
    assert_eq!(
        sim.get("studio")
            .store
            .get("agents/laptop-w/p1", None)
            .await
            .unwrap()
            .0,
        b"typed on a plane"
    );
    sim.shutdown().await;
}

/// A folder copy-in is one batch at the owner (one disk barrier, one run of
/// log records) and reaches the other machine whole.
#[tokio::test]
async fn a_batch_of_files_is_one_write_at_the_owner_and_reaches_the_other_machine() {
    let sim = Sim::with(&[("studio", 9000), ("laptop", 2000)], disk_tolerant_fast()).await;
    group_ready(&sim, "studio").await;
    let items: Vec<(String, Vec<u8>)> = (0..300)
        .map(|i| {
            (
                format!("agents/ada/batch/f{i}"),
                format!("file {i}").into_bytes(),
            )
        })
        .collect();
    let metas = sim
        .get("studio")
        .backend
        .put_many(items.clone())
        .await
        .unwrap();
    assert_eq!(metas.len(), 300);
    eventually_explained("all of it is on the laptop", 20, || async {
        let studio = heads(sim.get("studio")).await;
        let laptop = heads(sim.get("laptop")).await;
        let converged = studio == laptop;
        if converged && laptop.len() == 300 {
            Ok(())
        } else {
            Err(format!(
                "studio heads={}, laptop heads={}, converged={converged}",
                studio.len(),
                laptop.len()
            ))
        }
    })
    .await;
    for (k, v) in items.iter().step_by(37) {
        assert_eq!(&sim.get("laptop").store.get(k, None).await.unwrap().0, v);
    }
    sim.shutdown().await;
}

/// A disk that stops taking `m`'s writes until the guard is dropped: the
/// store's own lock, held by someone else.
fn stall_disk(m: &M) -> std::fs::File {
    std::fs::create_dir_all(m.store.root()).unwrap();
    let f = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(m.store.root().join(".lock"))
        .unwrap();
    f.lock().unwrap();
    f
}

/// Waits until a write of `m` is on its way to the (stalled) disk.
async fn write_under_way(m: &M) {
    let intent = m.dir.path().join("replica/intent.json");
    eventually("the write reaches the disk", 10, || async {
        intent.is_file()
    })
    .await;
}

/// A slow disk is not a dead machine: while a batch waits for the disk, the
/// owner answers heartbeats and status, and nobody takes the volume from it.
#[tokio::test]
async fn an_owner_whose_disk_is_slow_keeps_answering_and_keeps_the_volume() {
    let cfg = disk_tolerant_fast();
    let sim = Sim::with(&[("studio", 9000), ("laptop", 2000)], cfg.clone()).await;
    group_ready(&sim, "studio").await;
    let (studio, laptop) = (sim.get("studio"), sim.get("laptop"));
    let epoch = studio.node.status().await.epoch;
    let disk = stall_disk(studio);
    let items: Vec<_> = (0..20)
        .map(|i| (format!("agents/ada/slow/f{i}"), vec![i]))
        .collect();
    let backend = studio.backend.clone();
    let write = tokio::spawn(async move { backend.put_many(items).await });
    write_under_way(studio).await;
    // Longer than the silence that counts as a death.
    let end = Instant::now() + cfg.timing.floor + cfg.timing.confirm + Duration::from_secs(2);
    let mut waits = vec![];
    while Instant::now() < end {
        let t0 = Instant::now();
        // The disk stays stalled meanwhile, so an answer cannot have waited
        // for it.
        tokio::time::timeout(Duration::from_secs(5), studio.node.status())
            .await
            .expect("the status waits for the disk");
        waits.push(t0.elapsed());
        let seen = laptop.node.status().await;
        assert_ne!(seen.peers[0].health, "down", "a slow disk looked dead");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    waits.sort();
    let typical = waits[waits.len() / 2];
    assert!(
        typical < Config::fast().timing.floor,
        "answers took {typical:?}"
    );
    assert!(!write.is_finished(), "the disk was not stalled");
    drop(disk);
    assert_eq!(write.await.unwrap().unwrap().len(), 20);
    eventually("the batch is on the laptop", 20, || async {
        heads(laptop).await.len() == 20 && converged(&sim, &["studio", "laptop"]).await
    })
    .await;
    for m in [studio, laptop] {
        let s = m.node.status().await;
        assert_eq!((s.owner.as_str(), s.epoch), ("studio", epoch));
    }
    sim.shutdown().await;
}

/// The laptop takes the volume while the studio's writes wait for the disk.
/// Returns once the studio knows, its disk still stalled.
async fn lose_the_volume_mid_write(sim: &Sim, lease: &str) {
    let (studio, laptop) = (sim.get("studio"), sim.get("laptop"));
    write_under_way(studio).await;
    sim.cut("studio", "laptop");
    needs_authority(laptop, lease).await;
    sim.heal("studio", "laptop");
    let learned = eventually("the studio learns it lost the volume", 15, || async {
        let s = studio.node.status().await;
        !s.i_own && s.peers[0].connected
    });
    // An owner that cannot answer while it writes would hang here.
    tokio::time::timeout(Duration::from_secs(20), learned)
        .await
        .expect("the status waits for the disk");
}

/// Stays with the laptop once it took over.
fn no_handback() -> Config {
    let mut cfg = disk_tolerant_fast();
    cfg.handback_after = Duration::from_secs(3600);
    cfg
}

/// The era moves while a batch is being written without the state lock: the
/// batch goes through the new owner, and no head is left that its log does
/// not know.
#[tokio::test]
async fn a_batch_the_volume_moved_away_from_goes_through_the_new_owner() {
    let sim = Sim::with(&[("studio", 9000), ("laptop", 2000)], no_handback()).await;
    group_ready(&sim, "studio").await;
    let (studio, laptop) = (sim.get("studio"), sim.get("laptop"));
    studio
        .backend
        .put("agents/ada/f0", b"old".to_vec(), Condition::None)
        .await
        .unwrap();
    let items: Vec<_> = (0..20)
        .map(|i| (format!("agents/ada/f{i}"), format!("new {i}").into_bytes()))
        .collect();
    let disk = stall_disk(studio);
    let (backend, batch) = (studio.backend.clone(), items.clone());
    let write = tokio::spawn(async move { backend.put_many(batch).await });
    lose_the_volume_mid_write(&sim, "agents/ada/.cua-lease").await;
    drop(disk);
    let metas = write.await.unwrap().unwrap();
    eventually(
        "both hold the batch as the laptop ordered it",
        20,
        || async {
            let (a, b) = (
                studio.store.list("").await.unwrap(),
                laptop.store.list("").await.unwrap(),
            );
            // Versions too: a head of the studio's own would differ.
            a == b && a.len() == 21
        },
    )
    .await;
    for ((key, bytes), meta) in items.iter().zip(&metas) {
        let (got, head) = laptop.store.get(key, None).await.unwrap();
        assert_eq!((&got, &head), (bytes, meta));
    }
    let s = studio.node.status().await;
    assert_eq!((s.owner.as_str(), s.conflict_copies), ("laptop", 0));
    assert!(s.pending.is_empty());
    sim.shutdown().await;
}

/// A lease the studio was still writing when the laptop took the volume and
/// granted the same lease must not be granted twice.
#[tokio::test]
async fn a_lease_is_not_granted_by_an_owner_that_lost_the_volume_while_writing_it() {
    let sim = Sim::with(&[("studio", 9000), ("laptop", 2000)], no_handback()).await;
    group_ready(&sim, "studio").await;
    let (studio, laptop) = (sim.get("studio"), sim.get("laptop"));
    const LEASE: &str = "agents/ada/.cua-lease";
    let disk = stall_disk(studio);
    let backend = studio.backend.clone();
    let write = tokio::spawn(async move {
        backend
            .put(LEASE, b"studio".to_vec(), Condition::IfNoneMatch)
            .await
    });
    lose_the_volume_mid_write(&sim, LEASE).await;
    drop(disk);
    let e = write.await.unwrap().unwrap_err();
    assert_eq!(e.tag(), "precondition_failed", "{e}");
    eventually("both hold the laptop's lease", 20, || async {
        converged(&sim, &["studio", "laptop"]).await
            && laptop.store.get(LEASE, None).await.unwrap().0 == b"x"
    })
    .await;
    sim.shutdown().await;
}

/// What every head of `m` holds.
async fn contents(m: &M) -> Vec<(String, Vec<u8>)> {
    let mut out = vec![];
    for (k, _) in heads(m).await {
        let bytes = m.store.get(&k, None).await.unwrap().0;
        out.push((k, bytes));
    }
    out
}

/// `id` signs in to a group that so far had only the machines booted.
async fn sign_in(sim: &mut Sim, id: &str, rank: u64, dir: tempfile::TempDir) {
    sim.members.push(member(id, rank));
    for m in sim.m.values() {
        m.node.set_members(vec![member(id, rank)]).await;
    }
    sim.boot(id, dir).await;
}

/// The owner had its files before the second machine came, so no log tells
/// of them. It goes to sleep while they are still being copied: the second
/// machine must not take the volume with only some of them.
#[tokio::test]
async fn a_machine_still_copying_does_not_take_the_volume_from_a_sleeping_owner() {
    let files: Vec<_> = (0..12)
        .map(|i| (format!("agents/ada/f{i:02}.bin"), sample(200_000, i as u8)))
        .collect();
    let dir = tempfile::tempdir().unwrap();
    let store = cua_volume::fs::FsBackend::new(dir.path().join("data"));
    for (k, v) in &files {
        store.put(k, v.clone(), Condition::None).await.unwrap();
    }
    let mut sim = Sim::with(&[], disk_tolerant_fast()).await;
    sign_in(&mut sim, "studio", 9000, dir).await;
    sim.net.set_both(
        "studio",
        "laptop",
        Impair {
            bandwidth: 400_000,
            ..Default::default()
        },
    );
    sign_in(&mut sim, "laptop", 2000, tempfile::tempdir().unwrap()).await;
    eventually("some of the files are on the laptop", 20, || async {
        heads(sim.get("laptop")).await.len() >= 2
    })
    .await;
    let s = sim.get("laptop").node.status().await;
    assert!(!s.copy_complete && s.owner == "studio", "{s:?}");
    assert_eq!(sim.get("studio").node.status().await.copies_now, 1);
    sim.get("studio")
        .node
        .notify_power(PowerEvent::WillSleep)
        .await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    sim.cut("studio", "laptop");
    assert!(heads(sim.get("laptop")).await.len() < files.len());
    // It asks for the volume, for longer than an idle takeover takes, and
    // after a restart too.
    for round in 0..2 {
        let end = Instant::now() + sim.cfg.idle_takeover + Duration::from_secs(1);
        while Instant::now() < end {
            sim.get("laptop")
                .backend
                .put(
                    "agents/ada/.cua-lease",
                    b"x".to_vec(),
                    Condition::IfNoneMatch,
                )
                .await
                .unwrap_err();
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let s = sim.get("laptop").node.status().await;
        assert_eq!((s.takeovers, s.owner.as_str()), (0, "studio"));
        assert!(!s.copy_complete);
        if round == 0 {
            sim.restart("laptop").await;
        }
    }
    // The owner wakes and the copy is completed. Now the laptop can.
    sim.heal("studio", "laptop");
    sim.get("studio")
        .node
        .notify_power(PowerEvent::DidWake)
        .await;
    group_ready(&sim, "studio").await;
    sim.get("studio")
        .node
        .notify_power(PowerEvent::WillSleep)
        .await;
    needs_authority(sim.get("laptop"), "agents/ada/.cua-lease").await;
    let have = contents(sim.get("laptop")).await;
    for f in &files {
        assert!(have.contains(f), "lost {}", f.0);
    }
    sim.shutdown().await;
}

/// What an older build could leave: the laptop took the volume holding only
/// one of the studio's files, none of which any log tells of. When the studio
/// is back, its files are compared and end up in the volume, not hidden.
#[tokio::test]
async fn files_no_log_tells_of_survive_a_takeover_by_a_machine_that_lacked_them() {
    let mut cfg = disk_tolerant_fast();
    cfg.handback_after = Duration::from_secs(3600);
    let mut sim = Sim::with(&[("studio", 9000)], cfg).await;
    let studio_store = sim.get("studio").store.clone();
    sim.get("studio").node.shutdown().await;
    let dir = std::mem::replace(
        &mut sim.m.get_mut("studio").unwrap().dir,
        tempfile::tempdir().unwrap(),
    );
    sim.m.remove("studio");
    // Files from before replication.
    std::fs::remove_dir_all(dir.path().join("replica")).unwrap();
    let mut metas = vec![];
    for (k, v) in [("a.md", "a"), ("b.md", "b"), ("c.md", "studio c")] {
        let m = studio_store.put(k, v.into(), Condition::None).await;
        metas.push(m.unwrap());
    }
    sim.boot("studio", dir).await;
    sim.get("studio").node.shutdown().await;
    let replica = |sim: &Sim| sim.get("studio").dir.path().join("replica");
    let eras: cua_volume::replica::Eras =
        serde_json::from_slice(&std::fs::read(replica(&sim).join("era.json")).unwrap()).unwrap();

    // The laptop's side, as that build left it.
    let dir = tempfile::tempdir().unwrap();
    let store = cua_volume::fs::FsBackend::new(dir.path().join("data"));
    let src = cua_volume::fs::ApplySource::Bytes(b"a".to_vec());
    store.apply_put(metas[0].clone(), src).await.unwrap();
    store
        .put("c.md", b"laptop c".to_vec(), Condition::None)
        .await
        .unwrap();
    let mut later = eras.clone();
    assert!(later.adopt(cua_volume::replica::EraRec {
        epoch: 2,
        owner: "laptop".into(),
        base: cua_volume::replica::Pos::ZERO,
        at_ms: 0,
    }));
    std::fs::create_dir_all(dir.path().join("replica")).unwrap();
    std::fs::write(
        dir.path().join("replica/era.json"),
        serde_json::to_vec(&later).unwrap(),
    )
    .unwrap();
    sign_in(&mut sim, "laptop", 2000, dir).await;
    sim.restart("studio").await;
    group_ready(&sim, "laptop").await;
    eventually("both hold every file", 20, || async {
        contents(sim.get("studio")).await == contents(sim.get("laptop")).await
            && heads(sim.get("laptop")).await.len() == 4
    })
    .await;
    let all = contents(sim.get("laptop")).await;
    let get = |k: &str| all.iter().find(|(n, _)| n == k).map(|(_, v)| v.as_slice());
    assert_eq!(get("a.md"), Some(&b"a"[..]));
    assert_eq!(get("b.md"), Some(&b"b"[..]));
    assert_eq!(get("c.md"), Some(&b"laptop c"[..]));
    let copy = all
        .iter()
        .find(|(k, _)| k.starts_with("c (conflict from studio"));
    assert_eq!(copy.map(|(_, v)| v.as_slice()), Some(&b"studio c"[..]));
    sim.shutdown().await;
}

/// A machine that was away longer than the log reaches copies in full: a
/// file deleted meanwhile does not come back as a change of its own, nor does
/// the old version of one that changed.
#[tokio::test]
async fn a_full_copy_brings_back_no_deleted_or_replaced_file() {
    let mut cfg = disk_tolerant_fast();
    cfg.log_keep = 2;
    let sim = Sim::with(&[("studio", 9000), ("laptop", 2000)], cfg).await;
    group_ready(&sim, "studio").await;
    let (studio, laptop) = (sim.get("studio"), sim.get("laptop"));
    for k in ["gone.md", "changed.md", "kept.md"] {
        let (_, d) = studio
            .backend
            .put_durable(k, b"old".to_vec(), Condition::None)
            .await
            .unwrap();
        assert_eq!(d, Durability::Replicated(2));
    }
    sim.cut("studio", "laptop");
    let b = &studio.backend;
    b.delete("gone.md", Condition::None).await.unwrap();
    for i in 0..8 {
        b.put("changed.md", vec![b'0' + i], Condition::None)
            .await
            .unwrap();
    }
    sim.heal("studio", "laptop");
    eventually("the laptop is whole again", 20, || async {
        studio.node.status().await.copies_now == 2
    })
    .await;
    let want = vec![
        ("changed.md".to_string(), b"7".to_vec()),
        ("kept.md".to_string(), b"old".to_vec()),
    ];
    assert_eq!(contents(studio).await, want);
    assert_eq!(contents(laptop).await, want);
    // The delete itself arrived, for the next machine that asks this one.
    assert!(laptop.store.versions("gone.md").await.unwrap()[0].deleted);
    sim.shutdown().await;
}

/// Both machines had a `notes.md` of their own before they met. The owner's
/// stays, the other's becomes a conflict copy, and both machines show the
/// same two files before either says there are two copies.
#[tokio::test]
async fn machines_that_join_with_different_files_end_up_with_the_same_ones() {
    let mut sim = Sim::with(&[("studio", 9000)], disk_tolerant_fast()).await;
    let put = async |m: &M, k: &str, v: &str| {
        m.backend.put(k, v.into(), Condition::None).await.unwrap();
    };
    put(sim.get("studio"), "notes.md", "the studio's").await;
    put(sim.get("studio"), "same.md", "same").await;
    // The laptop on its own, elsewhere.
    let alone = Sim::with(&[("laptop", 2000)], disk_tolerant_fast()).await;
    put(alone.get("laptop"), "notes.md", "the laptop's").await;
    put(alone.get("laptop"), "same.md", "same").await;
    put(alone.get("laptop"), "only.md", "only here").await;
    alone.shutdown().await;
    let mut alone = alone;
    let dir = alone.m.remove("laptop").unwrap().dir;

    // Slow enough to look while it happens.
    sim.net.set_both(
        "studio",
        "laptop",
        Impair {
            latency: Duration::from_millis(15),
            ..Default::default()
        },
    );
    sign_in(&mut sim, "laptop", 2000, dir).await;
    let (studio, laptop) = (sim.get("studio"), sim.get("laptop"));
    eventually("each says there are two copies", 30, || async {
        let mut both = true;
        for m in [studio, laptop] {
            let s = m.node.status().await;
            let two = s.owner == "studio" && s.copies_now >= 2;
            let peer_caught_up = s.i_own && s.peers.iter().any(|p| p.lag == 0);
            if two || peer_caught_up {
                assert_eq!(contents(studio).await, contents(laptop).await, "{}", m.id);
                assert!(laptop.node.status().await.pending.is_empty());
                assert_eq!(heads(laptop).await.len(), 4, "{}", m.id);
            }
            both &= two;
        }
        both
    })
    .await;
    let all = contents(laptop).await;
    let get = |k: &str| all.iter().find(|(n, _)| n == k).map(|(_, v)| v.as_slice());
    assert_eq!(get("notes.md"), Some(&b"the studio's"[..]));
    assert_eq!(get("only.md"), Some(&b"only here"[..]));
    assert_eq!(get("same.md"), Some(&b"same"[..]));
    let copy = all
        .iter()
        .find(|(k, _)| k.starts_with("notes (conflict from laptop"));
    assert_eq!(copy.map(|(_, v)| v.as_slice()), Some(&b"the laptop's"[..]));
    // Versions too: neither shows one of its own.
    assert_eq!(
        studio.store.list("").await.unwrap(),
        laptop.store.list("").await.unwrap()
    );
    sim.shutdown().await;
}

/// The owner's disk went back in time: its log ends before what the laptop
/// holds. The laptop's extra records are no copy of the owner's next writes,
/// and they come back into the volume.
#[tokio::test]
async fn records_only_the_replica_still_has_come_back_to_the_owner() {
    let mut sim = Sim::with(&[("studio", 9000), ("laptop", 2000)], no_handback()).await;
    group_ready(&sim, "studio").await;
    let put = async |sim: &Sim, k: &str, v: &str| {
        let b = &sim.get("studio").backend;
        b.put_durable(k, v.into(), Condition::None).await.unwrap().1
    };
    assert_eq!(put(&sim, "a.md", "a").await, Durability::Replicated(2));
    let studio = sim.get("studio");
    let log = studio.dir.path().join("replica/oplog.jsonl");
    let early = std::fs::read(&log).unwrap();
    assert_eq!(put(&sim, "b.md", "b").await, Durability::Replicated(2));
    assert_eq!(put(&sim, "c.md", "c").await, Durability::Replicated(2));
    sim.cut("studio", "laptop");
    sim.get("studio").node.shutdown().await;
    // The files of the lost records are gone with them.
    for k in ["b.md", "c.md"] {
        sim.get("studio").store.set_head(k, None).await.unwrap();
    }
    std::fs::write(&log, early).unwrap();
    let _ = std::fs::remove_file(log.with_file_name("heads.snap"));
    sim.restart("studio").await;
    // It gives the position of `b.md` to another file.
    assert_eq!(put(&sim, "d.md", "d").await, Durability::Local(1));
    sim.heal("studio", "laptop");
    eventually("everything is on both", 30, || async {
        let s = sim.get("studio").node.status().await;
        s.copies_now == 2 && s.unreplicated == 0 && s.epoch > 1
    })
    .await;
    let want: Vec<(String, Vec<u8>)> = ["a", "b", "c", "d"]
        .map(|n| (format!("{n}.md"), n.into()))
        .to_vec();
    assert_eq!(contents(sim.get("studio")).await, want);
    assert_eq!(contents(sim.get("laptop")).await, want);
    sim.shutdown().await;
}

/// The owner restarts alone with a cut or missing log and deletes a file before
/// the laptop comes back. The delete starts a new era instead of reusing an old
/// log position, and the returning laptop drops the deleted file instead of
/// bringing it back.
#[tokio::test]
async fn an_owner_with_a_lost_log_starts_a_new_era_before_writing_and_keeps_deletes() {
    for gone in [false, true] {
        let mut sim = Sim::with(&[("studio", 9000), ("laptop", 2000)], no_handback()).await;
        group_ready(&sim, "studio").await;
        for (k, v) in [("a.md", "a"), ("b.md", "b")] {
            let d = sim
                .get("studio")
                .backend
                .put_durable(k, v.into(), Condition::None)
                .await
                .unwrap()
                .1;
            assert_eq!(d, Durability::Replicated(2), "gone={gone} {k}");
        }
        sim.cut("studio", "laptop");
        sim.get("studio").node.shutdown().await;
        let log = sim.get("studio").dir.path().join("replica/oplog.jsonl");
        let _ = std::fs::remove_file(log.with_file_name("heads.snap"));
        if gone {
            std::fs::remove_file(&log).unwrap();
        } else {
            let mut bytes = std::fs::read(&log).unwrap();
            bytes.extend_from_slice(b"{\"pos\":{\"ep");
            std::fs::write(&log, bytes).unwrap();
        }
        sim.restart("studio").await;
        assert_eq!(
            sim.get("studio").node.status().await.epoch,
            1,
            "gone={gone}"
        );
        sim.get("studio")
            .backend
            .delete("b.md", Condition::None)
            .await
            .unwrap();
        assert_eq!(
            sim.get("studio").node.status().await.epoch,
            2,
            "gone={gone}"
        );
        sim.get("studio")
            .backend
            .put("c.md", b"c".to_vec(), Condition::None)
            .await
            .unwrap();
        sim.heal("studio", "laptop");
        eventually(
            "both converge on era 2 without the deleted file",
            30,
            || async {
                let s = sim.get("studio").node.status().await;
                let l = sim.get("laptop").node.status().await;
                s.copies_now == 2 && s.unreplicated == 0 && s.epoch == 2 && l.epoch == 2
            },
        )
        .await;
        let want = vec![
            ("a.md".to_string(), b"a".to_vec()),
            ("c.md".to_string(), b"c".to_vec()),
        ];
        assert_eq!(contents(sim.get("studio")).await, want, "gone={gone}");
        assert_eq!(contents(sim.get("laptop")).await, want, "gone={gone}");
        sim.shutdown().await;
    }
}

/// An offline put followed by a delete on a laptop that then takes over logs
/// the delete in the new era so the returning studio converges to deleted.
#[tokio::test]
async fn offline_put_then_delete_before_takeover_converges_to_deleted() {
    let sim = Sim::with(&[("studio", 9000), ("laptop", 2000)], no_handback()).await;
    group_ready(&sim, "studio").await;
    let (studio, laptop) = (sim.get("studio"), sim.get("laptop"));
    let (_, d) = studio
        .backend
        .put_durable("f.md", b"initial".to_vec(), Condition::None)
        .await
        .unwrap();
    assert_eq!(d, Durability::Replicated(2));
    sim.cut("studio", "laptop");
    eventually("the laptop sees the studio go", 10, || async {
        laptop.node.status().await.peers[0].health != "up"
    })
    .await;
    let (_, d) = laptop
        .backend
        .put_durable("f.md", b"offline edit".to_vec(), Condition::None)
        .await
        .unwrap();
    assert_eq!(d, Durability::Pending);
    laptop
        .backend
        .delete("f.md", Condition::None)
        .await
        .unwrap();
    assert_eq!(laptop.node.status().await.pending.len(), 2);
    assert_eq!(laptop.store.head("f.md").await.unwrap(), None);
    needs_authority(laptop, "agents/ada/.cua-lease").await;
    let after_takeover = laptop.node.status().await;
    assert!(after_takeover.i_own);
    assert_eq!(after_takeover.epoch, 2);
    eventually("the laptop drains its outbox", 10, || async {
        laptop.node.status().await.pending.is_empty()
    })
    .await;
    sim.heal("studio", "laptop");
    eventually("the studio catches up to era 2", 30, || async {
        let s = studio.node.status().await;
        let l = laptop.node.status().await;
        l.i_own && l.copies_now == 2 && l.unreplicated == 0 && s.epoch == l.epoch
    })
    .await;
    assert_eq!(studio.store.head("f.md").await.unwrap(), None);
    assert_eq!(laptop.store.head("f.md").await.unwrap(), None);
    assert!(converged(&sim, &["studio", "laptop"]).await);
    sim.shutdown().await;
}

/// A machine that does not own the volume saves a large file again: the new
/// content takes its place, as a small file's does, with no conflict copy.
#[tokio::test]
async fn a_big_file_saved_again_on_the_laptop_replaces_the_old_one() {
    let sim = Sim::with(&[("studio", 9000), ("laptop", 2000)], disk_tolerant_fast()).await;
    group_ready(&sim, "studio").await;
    let laptop = sim.get("laptop");
    let key = "agents/ada/big.bin";
    for seed in [1, 2, 2] {
        let body = sample(sim.cfg.push_max + 4096, seed);
        laptop
            .backend
            .put(key, body.clone(), Condition::None)
            .await
            .unwrap();
        let studio = &sim.get("studio").store;
        assert_eq!(studio.get(key, None).await.unwrap().0, body);
        let there = studio.list("agents/ada/").await.unwrap();
        assert_eq!(there.len(), 1, "no conflict copy: {there:?}");
    }
    sim.shutdown().await;
}

/// The files a machine is fetching, or left behind.
fn incoming(sim: &Sim, id: &str) -> Vec<std::path::PathBuf> {
    let dir = sim.get(id).dir.path().join("replica/incoming");
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .map(|e| e.unwrap().path())
        .collect()
}

/// The owner fetches a large file another machine writes. Once it is in the
/// store, or was refused, no second copy of it stays on the owner's disk.
#[tokio::test]
async fn a_big_file_from_the_laptop_is_kept_once() {
    let mut sim = Sim::with(&[("studio", 9000), ("laptop", 2000)], disk_tolerant_fast()).await;
    group_ready(&sim, "studio").await;
    let key = "agents/ada/big.bin";
    let size = sim.cfg.push_max + 4096;
    let write = |seed, cond| {
        let laptop = sim.get("laptop").backend.clone();
        async move { laptop.put(key, sample(size, seed), cond).await }
    };
    let none: Vec<std::path::PathBuf> = vec![];
    write(1, Condition::None).await.unwrap();
    assert_eq!(incoming(&sim, "studio"), none);
    let e = write(2, Condition::IfNoneMatch).await.unwrap_err();
    assert_eq!(e.tag(), "precondition_failed");
    assert_eq!(incoming(&sim, "studio"), none);

    // What a stopped machine was fetching goes too, once nobody has asked
    // for the rest of it for long. A recent start is continued.
    let dir = sim.get("studio").dir.path().join("replica/incoming");
    for (name, days) in [("old.part", 2), ("recent.part", 0)] {
        let f = std::fs::File::create(dir.join(name)).unwrap();
        let at = std::time::SystemTime::now() - Duration::from_secs(days * 86_400);
        f.set_modified(at).unwrap();
    }
    sim.restart("studio").await;
    assert_eq!(incoming(&sim, "studio"), [dir.join("recent.part")]);
    sim.shutdown().await;
}
