// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! `cua cloud add aws`: EC2 hosts in your connected AWS account (`cua cloud
//! connect aws`) that join your pool by themselves. A thin command over the
//! elastic pool's host lifecycle (`cua_byoc::hosts`), the same one every
//! cloud and the automatic scaler use: each host is tagged and recorded
//! before it exists, installs cua and runs `cua host setup --pair <code>
//! --no-desktop --provide-spaces --dedicated`, and powers off (EC2 then
//! terminates it) at its TTL. GPU types boot the AWS Deep Learning image.
//! Hosts made here are pinned: the scaler never removes them; `--down`
//! does, after listing them and asking. Hosts of this kind let each other in
//! on every TCP and UDP port (and nothing else in): frameworks such as
//! PyTorch open rank ports of their own choosing, which a run reaches
//! directly inside the VPC.

use std::io::{IsTerminal as _, Write};
use std::sync::Arc;
use std::time::Duration;

use cua_byoc::hosts::{HostOptions, Hosts};
use cua_byoc::state::Store;
use cua_sandbox_core::byoc::{AddHost, CloudHost};
use cua_sdk::CuaError;
use serde_json::json;

use crate::onboard::AwsArgs;
use crate::sandbox::{DeleteConfirmation, confirm_delete};
use crate::util::{hint_line, line};

/// The TCP ports open between pool hosts (and only between them): all of
/// them, since ranks of frameworks such as PyTorch (NCCL, Gloo) listen on
/// ports of their own choosing.
pub const GANG_PORTS: (u16, u16) = (0, 65535);
/// How long `cua cloud add aws` waits for its hosts to join.
const JOIN_WAIT: Duration = Duration::from_secs(20 * 60);

fn err(e: cua_sandbox_core::Error) -> CuaError {
    CuaError::from(e)
}

/// The lifecycle over this home's clouds.
fn lifecycle() -> Hosts {
    let home = crate::util::cua_home();
    Hosts::new(
        cua_byoc::builtin_apis(),
        Arc::new(Store::new(&home)),
        Some(cua_byoc::RelayAccess::from_env()),
    )
}

/// `cua cloud add aws`.
pub async fn run(a: AwsArgs, json: bool, out: &mut dyn Write) -> Result<i32, CuaError> {
    let hosts = lifecycle();
    if a.list {
        return list(&hosts, json, out).await;
    }
    if a.down {
        let t = Teardown::from_args(&a, std::io::stdin().is_terminal())?;
        let ask = |q: &str| crate::util::confirm(q, false);
        return down(&hosts, t, ask, json, out, &mut std::io::stderr()).await;
    }
    add(a, &hosts, json, out).await
}

async fn add(a: AwsArgs, hosts: &Hosts, json: bool, out: &mut dyn Write) -> Result<i32, CuaError> {
    if !(1..=20).contains(&a.count) {
        return Err(CuaError::InvalidArgument("--count is 1 to 20".into()));
    }
    if let Some(h) = a.ttl_hours
        && !(1..=168).contains(&h)
    {
        return Err(CuaError::InvalidArgument(
            "--ttl-hours is 1 to 168: pool hosts always end".into(),
        ));
    }
    if a.disk_gb.is_some_and(|d| d < 60) {
        return Err(CuaError::InvalidArgument(
            "--disk-gb is at least 60 (models and images)".into(),
        ));
    }
    let opts = HostOptions {
        disk_gb: a.disk_gb,
        peer_ports: Some(GANG_PORTS),
        extra_tags: cua_byoc::hosts::user_tags(&a.tags).map_err(err)?,
        env: crate::onboard::env_prefix()
            .split_whitespace()
            .map(str::to_string)
            .collect(),
        ..Default::default()
    };
    let made = hosts
        .add_many(
            &AddHost {
                provider: "aws".into(),
                type_name: a.instance_type.trim().to_ascii_lowercase(),
                region: a.region.clone().unwrap_or_default(),
                name: String::new(),
                pinned: true,
                ttl_secs: u64::from(a.ttl_hours.unwrap_or(8)) * 3600,
                prepull: vec![],
            },
            a.count,
            &opts,
        )
        .await
        .map_err(err)?;
    if !json {
        for h in &made {
            line(
                out,
                format!(
                    "{}: {} {} in {} (${:.4}/h, ends {})",
                    h.name,
                    h.id,
                    h.type_name,
                    h.region,
                    h.usd_per_hour,
                    cua_byoc::model::rfc3339(h.expires)
                ),
            );
        }
    }
    if a.no_wait {
        if json {
            line(out, json!({"hosts": rows(&made)}).to_string());
        } else {
            hint_line(
                out,
                "They join your pool in a few minutes: cua cloud add aws --list, cua cloud hosts ls",
            );
        }
        return Ok(0);
    }
    if !json {
        line(
            out,
            "Waiting for them to boot, install cua and join (a few minutes; Ctrl-C is safe, they \
             join anyway)...",
        );
    }
    let names: Vec<String> = made.iter().map(|h| h.name.clone()).collect();
    let mut joined_lines = Vec::new();
    let all = hosts
        .wait_joined(&names, JOIN_WAIT, |h| {
            joined_lines.push(format!(
                "{}: joined as relay computer {}",
                h.name, h.machine
            ));
        })
        .await
        .map_err(err)?;
    let joined = all.iter().filter(|h| h.state == "joined").count();
    if json {
        line(out, json!({"hosts": rows(&all)}).to_string());
    } else {
        for l in joined_lines {
            line(out, l);
        }
        if joined == made.len() {
            hint_line(
                out,
                format!(
                    "{joined} host{} in your pool: cua computers · cua sb run --on {} -- echo hi · \
                     cua cloud add aws --down {} when done",
                    if joined == 1 { " is" } else { "s are" },
                    made[0].name,
                    if joined == 1 {
                        format!("--name {}", made[0].name)
                    } else {
                        "--all".into()
                    }
                ),
            );
        } else {
            hint_line(
                out,
                "Not all hosts joined within 20 minutes: see `cua cloud add aws --list`; its boot log \
                 says why: aws ec2 get-console-output --latest --instance-id <instance>",
            );
        }
    }
    Ok(if joined < made.len() { 1 } else { 0 })
}

fn aws_hosts(all: Vec<CloudHost>) -> Vec<CloudHost> {
    all.into_iter().filter(|h| h.provider == "aws").collect()
}

fn rows(hosts: &[CloudHost]) -> Vec<serde_json::Value> {
    hosts
        .iter()
        .map(|h| {
            json!({
                "name": h.name,
                "instance": h.id,
                "type": h.type_name,
                "region": h.region,
                "state": h.state,
                "machine": h.machine,
                "usd_per_hour": h.usd_per_hour,
                "expires": cua_byoc::model::rfc3339(h.expires),
            })
        })
        .collect()
}

/// `cua cloud add aws --list`: the hosts, their state and whether they joined.
async fn list(hosts: &Hosts, json: bool, out: &mut dyn Write) -> Result<i32, CuaError> {
    let hs = aws_hosts(hosts.list().await.map_err(err)?);
    if json {
        line(out, json!({"hosts": rows(&hs)}).to_string());
        return Ok(0);
    }
    if hs.is_empty() {
        line(out, "No AWS hosts here.");
        return Ok(0);
    }
    line(
        out,
        format!(
            "{:<8}  {:<20}  {:<12}  {:<10}  {:>8}  {:<20}  MACHINE",
            "NAME", "INSTANCE", "TYPE", "STATE", "$/H", "ENDS"
        ),
    );
    for h in &hs {
        line(
            out,
            format!(
                "{:<8}  {:<20}  {:<12}  {:<10}  {:>8}  {:<20}  {}",
                h.name,
                h.id,
                h.type_name,
                h.state,
                format!("${:.4}", h.usd_per_hour),
                cua_byoc::model::rfc3339(h.expires),
                if h.machine.is_empty() {
                    "(not joined yet)"
                } else {
                    &h.machine
                }
            ),
        );
    }
    Ok(0)
}

/// What `--down` was asked to terminate, and how it may ask back.
struct Teardown<'a> {
    /// The host named with `--name`; `None` is every one (`--all`).
    only: Option<&'a str>,
    /// `--yes`: go ahead without asking.
    yes: bool,
    /// Whether there is a terminal to ask on.
    interactive: bool,
}

impl<'a> Teardown<'a> {
    /// From the flags. Every host is only ever meant with `--all`: a
    /// forgotten `--name` must not terminate the whole pool.
    fn from_args(a: &'a AwsArgs, interactive: bool) -> Result<Self, CuaError> {
        if a.name.is_none() && !a.all {
            return Err(CuaError::InvalidArgument(
                "--down needs the host to terminate: --name <host> for one, or --all for every AWS \
                 host here (cua cloud add aws --list shows them)"
                    .into(),
            ));
        }
        Ok(Teardown {
            only: a.name.as_deref(),
            yes: a.yes,
            interactive,
        })
    }
}

/// Whether the records of host `h.name` are still only the machine that was
/// listed: names are reused, and a removal goes by name.
fn as_listed(hosts: &Hosts, h: &CloudHost) -> Result<bool, CuaError> {
    Ok(hosts
        .records()
        .map_err(err)?
        .iter()
        .map(cua_byoc::hosts::cloud_host)
        .filter(|now| now.name == h.name)
        .all(|now| now.provider == h.provider && now.id == h.id))
}

/// `cua cloud add aws --down`: lists the hosts it would remove on `notes`
/// (stderr, so they show next to the question and never mix with `--json`),
/// asks, then removes them (only ones whose tags say this home made them)
/// and their relay machines.
async fn down(
    hosts: &Hosts,
    t: Teardown<'_>,
    ask: impl FnOnce(&str) -> bool,
    json: bool,
    out: &mut dyn Write,
    notes: &mut dyn Write,
) -> Result<i32, CuaError> {
    let hs: Vec<CloudHost> = aws_hosts(hosts.list().await.map_err(err)?)
        .into_iter()
        .filter(|h| t.only.is_none_or(|n| h.name == n))
        .collect();
    if hs.is_empty() {
        line(
            out,
            match t.only {
                Some(n) => format!("No AWS host {n} here."),
                None => "No AWS hosts here.".into(),
            },
        );
        return Ok(if t.only.is_some() { 1 } else { 0 });
    }
    let what = format!(
        "{} AWS host{}",
        hs.len(),
        if hs.len() == 1 { "" } else { "s" }
    );
    line(
        notes,
        format!("This terminates {what} and everything on them:"),
    );
    for h in &hs {
        line(
            notes,
            format!(
                "  {}: {} {} in {} ({})",
                h.name,
                if h.id.is_empty() {
                    "(no instance id yet)"
                } else {
                    &h.id
                },
                h.type_name,
                h.region,
                h.state
            ),
        );
    }
    match confirm_delete(t.yes, t.interactive, || ask(&format!("Terminate {what}?"))) {
        DeleteConfirmation::Proceed => {}
        DeleteConfirmation::Declined => {
            line(notes, "Aborted: nothing was terminated.");
            if json {
                line(out, json!({"terminated": []}).to_string());
            }
            return Ok(0);
        }
        DeleteConfirmation::NeedsForce => {
            return Err(CuaError::InvalidArgument(format!(
                "not confirmed: stdin is not a terminal, so cua cannot ask before it would \
                 terminate {what}; pass --yes (-y) to terminate without a prompt"
            )));
        }
    }
    let mut done = Vec::new();
    let mut failed = 0;
    for h in hs {
        let removed = match as_listed(hosts, &h) {
            Ok(true) => hosts.remove(&h.name).await.map_err(|e| e.to_string()),
            Ok(false) => Err("it changed since it was listed; run this again".into()),
            Err(e) => Err(e.to_string()),
        };
        match removed {
            Ok(()) => {
                if !json {
                    line(out, format!("{}: {} terminated", h.name, h.id));
                }
                done.push(json!({"name": h.name, "instance": h.id, "machine": h.machine}));
            }
            Err(e) => {
                failed += 1;
                line(notes, format!("{}: {} not terminated: {e}", h.name, h.id));
            }
        }
    }
    if json {
        line(out, json!({"terminated": done}).to_string());
    }
    Ok(if failed > 0 { 1 } else { 0 })
}

#[cfg(test)]
mod tests {
    use super::*;
    use cua_byoc::testing::FakeProvider;
    use cua_byoc::{Connection, Resource, Tier};

    /// A home with the AWS hosts `names` in a scripted account.
    struct World {
        fake: Arc<FakeProvider>,
        hosts: Hosts,
        dir: tempfile::TempDir,
    }

    fn world(names: &[&str]) -> World {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Store::new(dir.path()));
        let fake = FakeProvider::new("aws", Tier::Vm);
        store
            .connect(Connection {
                provider: "aws".into(),
                region: "fake-1".into(),
                ..Default::default()
            })
            .unwrap();
        for n in names {
            let r = host(&store, n, &format!("i-{n}"));
            fake.preexisting(r.clone());
            store.record(r).unwrap();
        }
        World {
            hosts: Hosts::new(vec![fake.clone()], store, None),
            fake,
            dir,
        }
    }

    fn host(store: &Store, name: &str, id: &str) -> Resource {
        Resource {
            provider: "aws".into(),
            id: id.into(),
            resource_type: "instance".into(),
            name: format!("cua-host-{name}-{id}"),
            region: "fake-1".into(),
            state: "running".into(),
            created: cua_byoc::model::now(),
            tags: cua_byoc::model::tags(&store.owner_id().unwrap(), "", "", 0),
            extra: [
                ("role".to_string(), "host".to_string()),
                ("host".to_string(), name.to_string()),
                ("instance_type".to_string(), "c7i.large".to_string()),
            ]
            .into(),
            ..Default::default()
        }
    }

    impl World {
        fn deleted(&self) -> Vec<String> {
            let calls = self.fake.calls();
            calls
                .iter()
                .filter_map(|c| c.strip_prefix("delete "))
                .map(str::to_string)
                .collect()
        }

        /// `cua cloud add aws <flags>`: the result, stdout and stderr.
        async fn down(
            &self,
            flags: &[&str],
            interactive: bool,
            ask: impl FnOnce(&str) -> bool,
        ) -> (Result<i32, CuaError>, String, String) {
            #[derive(clap::Parser)]
            struct P {
                #[command(flatten)]
                a: AwsArgs,
            }
            let a = <P as clap::Parser>::parse_from([&["aws"], flags].concat()).a;
            let (mut out, mut notes) = (Vec::new(), Vec::new());
            let r = match Teardown::from_args(&a, interactive) {
                Ok(t) => {
                    let json = false;
                    down(&self.hosts, t, ask, json, &mut out, &mut notes).await
                }
                Err(e) => Err(e),
            };
            (
                r,
                String::from_utf8(out).unwrap(),
                String::from_utf8(notes).unwrap(),
            )
        }
    }

    fn never(_: &str) -> bool {
        panic!("must not ask")
    }

    #[tokio::test]
    async fn down_without_a_name_needs_all_even_with_yes() {
        let w = world(&["aws-1", "aws-2"]);
        for flags in [&["--down"][..], &["--down", "--yes"]] {
            let (r, ..) = w.down(flags, true, never).await;
            let e = r.unwrap_err();
            assert!(matches!(e, CuaError::InvalidArgument(_)), "{e:?}");
            assert!(e.to_string().contains("--all"), "{e}");
        }
        assert!(w.fake.calls().is_empty(), "{:?}", w.fake.calls());
    }

    #[tokio::test]
    async fn down_without_a_terminal_lists_the_hosts_and_needs_yes() {
        let w = world(&["aws-1", "aws-2"]);
        for (flags, listed) in [
            (&["--down", "--all"][..], &["i-aws-1", "i-aws-2"][..]),
            (&["--down", "--name", "aws-2"], &["i-aws-2"]),
        ] {
            let (r, out, notes) = w.down(flags, false, never).await;
            let e = r.unwrap_err();
            assert!(matches!(e, CuaError::InvalidArgument(_)), "{e:?}");
            assert!(e.to_string().contains("--yes"), "{e}");
            for id in ["i-aws-1", "i-aws-2"] {
                assert_eq!(notes.contains(id), listed.contains(&id), "{notes}");
            }
            assert_eq!(out, "");
        }
        assert!(w.deleted().is_empty());
        assert_eq!(w.hosts.records().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn down_with_a_name_and_yes_terminates_only_that_host() {
        let w = world(&["aws-1", "aws-2"]);
        let (r, out, _) = w
            .down(&["--down", "--name", "aws-2", "--yes"], false, never)
            .await;
        assert_eq!(r.unwrap(), 0);
        assert!(out.contains("aws-2: i-aws-2 terminated"), "{out}");
        assert_eq!(w.deleted(), ["i-aws-2"]);
        let (r, ..) = w
            .down(&["--down", "--name", "aws-9", "--yes"], false, never)
            .await;
        assert_eq!(r.unwrap(), 1);
        assert_eq!(w.deleted(), ["i-aws-2"]);
    }

    #[tokio::test]
    async fn down_with_all_and_yes_terminates_every_host() {
        let w = world(&["aws-1", "aws-2"]);
        let (r, _, notes) = w.down(&["--down", "--all", "-y"], false, never).await;
        assert_eq!(r.unwrap(), 0);
        assert!(notes.contains("aws-1") && notes.contains("aws-2"));
        assert_eq!(w.deleted(), ["i-aws-1", "i-aws-2"]);
        assert!(w.hosts.records().unwrap().is_empty());
    }

    #[tokio::test]
    async fn down_on_a_terminal_does_what_the_answer_says() {
        let w = world(&["aws-1", "aws-2"]);
        let (r, _, notes) = w
            .down(&["--down", "--all"], true, |q| {
                assert_eq!(q, "Terminate 2 AWS hosts?");
                false
            })
            .await;
        assert_eq!(r.unwrap(), 0);
        assert!(notes.contains("Aborted"), "{notes}");
        assert!(w.deleted().is_empty());
        let (r, ..) = w.down(&["--down", "--all"], true, |_| true).await;
        assert_eq!(r.unwrap(), 0);
        assert_eq!(w.deleted().len(), 2);
    }

    #[tokio::test]
    async fn down_spares_a_host_that_took_a_listed_name_meanwhile() {
        let w = world(&["aws-1"]);
        let store = Store::new(w.dir.path());
        let (r, _, notes) = w
            .down(&["--down", "--all"], true, |_| {
                let old = store.resources().unwrap().remove(0);
                store.forget(&old).unwrap();
                let new = host(&store, "aws-1", "i-new");
                w.fake.preexisting(new.clone());
                store.record(new).unwrap();
                true
            })
            .await;
        assert_eq!(r.unwrap(), 1);
        assert!(notes.contains("changed since it was listed"), "{notes}");
        assert!(w.deleted().is_empty());
        assert_eq!(w.hosts.records().unwrap()[0].id, "i-new");
    }
}
