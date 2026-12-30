// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! `cloud_sweep`: what Cua left in a cloud. The rules, in one place:
//!
//! - A resource is a candidate only when the cloud shows it tagged
//!   `cua-managed=true` and `cua-owner=<this home's owner>` (the provider
//!   lists by those tags and they are checked again here) AND it is either
//!   recorded in this home's state or carries this owner id. Untagged
//!   resources, other owners' resources and anything Cua did not create
//!   are never candidates, whatever their names.
//! - A candidate is deleted when it has expired (its `cua-expires` tag or
//!   record), when its sandbox is gone (an instance or sandbox no record
//!   names, older than a grace period so a create under way is left
//!   alone), or with `all`. The automatic sweep, which nobody watches,
//!   deletes only what has expired and what a failed create left: a machine
//!   within its time that no record accounts for is reported as
//!   [`UNTRACKED`] and left to a person (`cua cloud sweep --delete`) or to
//!   its expiry, because a missing record does not mean an unused machine.
//!   The share edge is no sandbox's either, but its own record
//!   ([`crate::share_net::EdgeManager`]) and sweep account for it: until it
//!   expires only `all` deletes it here.
//!   Shared resources (a security group, a
//!   firewall rule) go only with `all` and only once no Cua instance is
//!   left.
//! - A record whose resource the cloud no longer has is forgotten, but only
//!   when the cloud was asked where the record lives ([`Connection::at`]:
//!   its region, zone and project, in the account it was made in). A record
//!   from a place that did not answer is "not seen", never "gone".
//!   The automatic sweep never forgets a record at all.
//! - Dry run by default: nothing is deleted.

use std::collections::BTreeMap;

use cua_sandbox_core::byoc::{CloudSweepItem, CloudSweepReport};

use crate::api::{CloudApi, Result};
use crate::audit;
use crate::model::{self, Connection, Resource, now};
use crate::state::Store;

/// A create younger than this is never "orphaned" (it is still booting).
pub const GRACE_SECS: u64 = 30 * 60;

/// What to do with one resource.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Verdict {
    /// Delete it (else keep).
    pub delete: bool,
    /// Kept only because the sweep is automatic: no record accounts for it.
    pub untracked: bool,
    /// Why.
    pub reason: String,
}

/// What a sweep may delete.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scope {
    /// The daemon's own pass: what has expired or a failed create left.
    Auto,
    /// `cua cloud sweep`: also machines no Space or host refers to.
    Orphans,
    /// `--all`: everything Cua made.
    All,
}

/// The action of a machine the automatic sweep found without a record that
/// accounts for it, and left running.
pub const UNTRACKED: &str = "untracked";

/// The order a sweep deletes in: machines first, then what they used (a
/// security group), then the parts of a cloud network from the inside out
/// (subnets, route table, internet gateway), the network last.
fn delete_rank(resource_type: &str) -> u8 {
    match resource_type {
        "instance" | "sandbox" => 0,
        "subnet" => 2,
        "route_table" => 3,
        "internet_gateway" => 4,
        "vpc" => 5,
        _ => 1,
    }
}

/// The name of the machine `r` was made for, when it is one of the parts
/// every Azure machine has of its own (`<machine>-nic`, `<machine>-ip`).
fn machine_of_part(r: &Resource) -> Option<&str> {
    match r.resource_type.as_str() {
        "nic" => r.name.strip_suffix("-nic"),
        "public_ip" => r.name.strip_suffix("-ip"),
        _ => None,
    }
}

/// The sweeper's decision for `r`, as the cloud shows it with `tags`,
/// given this home's `records`. Pure, so the rules are tested directly.
pub fn verdict(
    r: &Resource,
    tags: &BTreeMap<String, String>,
    owner: &str,
    records: &[Resource],
    scope: Scope,
    instances_left: bool,
    now: u64,
) -> Verdict {
    let keep = |reason: &str| Verdict {
        delete: false,
        untracked: false,
        reason: reason.into(),
    };
    let del = |reason: &str| Verdict {
        delete: true,
        untracked: false,
        reason: reason.into(),
    };
    // Unused as far as this home knows, which is all a person asking for a
    // sweep needs and not enough for one nobody asked for.
    let orphan = |reason: &str| match scope {
        Scope::Auto => Verdict {
            delete: false,
            untracked: true,
            reason: format!(
                "{reason}, but it has not expired: left running (`cua cloud sweep --delete` \
                 deletes it)"
            ),
        },
        Scope::Orphans | Scope::All => del(reason),
    };
    if !model::is_ours(tags, owner) {
        return keep("not Cua's (tags): never touched");
    }
    let recorded = records.iter().find(|x| x.same(r));
    let expires = recorded
        .map(|x| x.expires)
        .filter(|e| *e > 0)
        .unwrap_or_else(|| model::tag_expires(tags));
    // An Azure machine's own interface and address (a static address is
    // billed): they go with their machine, or like one when it is gone.
    if let Some(machine) = machine_of_part(r) {
        let theirs = records.iter().find(|x| {
            x.provider == r.provider && x.resource_type == "instance" && x.name == machine
        });
        return match theirs {
            _ if scope == Scope::All => del("--all"),
            Some(x) if x.state != "failed" => keep("part of a machine"),
            _ if expires > 0 && now >= expires => del("expired"),
            Some(_) => del("a failed create left it"),
            None if r.created > 0 && now.saturating_sub(r.created) < GRACE_SECS => {
                keep("being created elsewhere")
            }
            None => orphan("its machine is gone"),
        };
    }
    let shared = !matches!(r.resource_type.as_str(), "instance" | "sandbox");
    if shared {
        return if scope == Scope::All && !instances_left {
            del("shared resource, no Cua instance left")
        } else {
            keep("shared by Cua sandboxes here")
        };
    }
    if scope == Scope::All {
        return del("--all");
    }
    if expires > 0 && now >= expires {
        return del("expired");
    }
    if tags.get(model::tag::ROLE).map(String::as_str) == Some(crate::share_edge::ROLE_EDGE) {
        return keep("the share edge (its lease and its own sweep end it)");
    }
    match recorded {
        Some(x) if x.state == "failed" => del("a failed create left it"),
        // A pool host (`host:<name>`) has no sandbox of its own: its record
        // stays as the cloud returned it (Hetzner: pending) however long it
        // serves. Its TTL ends it (above), and the pool removes it when idle
        // or when it never joined.
        Some(x) if x.sandbox.starts_with("host:") && !x.id.is_empty() => {
            keep("a pool host (its TTL and the pool end it)")
        }
        Some(x) if x.state != "pending" && !x.sandbox.is_empty() && !x.id.is_empty() => {
            keep("its sandbox exists")
        }
        Some(x) if now.saturating_sub(x.created) < GRACE_SECS => keep("being created"),
        Some(_) => orphan("its sandbox was never created"),
        None => {
            let created = r.created;
            if created > 0 && now.saturating_sub(created) < GRACE_SECS {
                keep("being created elsewhere")
            } else {
                orphan("no sandbox refers to it")
            }
        }
    }
}

/// The audit actor, and the pass, of the daemon's automatic sweep.
pub const AUTO_ACTOR: &str = "auto-sweep";

/// How one sweep runs.
#[derive(Clone, Copy, Debug)]
pub struct SweepOpts<'a> {
    /// Delete nothing.
    pub dry_run: bool,
    /// What it may delete. Only a sweep somebody asked for forgets the
    /// record of a resource the cloud confirms is gone.
    pub scope: Scope,
    /// What the audit log names as the one who deleted (`sweep`,
    /// `auto-sweep`, `disconnect`).
    pub actor: &'a str,
}

/// Whether the cloud, asked through `conn`, can answer for `rec`: the
/// record is from the connection's region (and zone), or the cloud has no
/// regions (Modal). A record from anywhere else is only unverified when it
/// is not listed.
pub fn in_scope(rec: &Resource, conn: &Connection) -> bool {
    conn.covers(&rec.region)
        && (rec.zone.is_empty() || conn.zone.is_empty() || rec.zone == conn.zone)
}

/// Sweeps one connected provider.
pub async fn sweep_provider(
    provider: &dyn CloudApi,
    conn: &Connection,
    store: &Store,
    opts: SweepOpts<'_>,
) -> Result<Vec<CloudSweepItem>> {
    let SweepOpts {
        dry_run,
        scope,
        actor,
    } = opts;
    let owner = store.owner_id().map_err(cua_sandbox_core::Error::Io)?;
    let read = || -> Result<Vec<Resource>> {
        Ok(store
            .resources()
            .map_err(cua_sandbox_core::Error::Io)?
            .into_iter()
            .filter(|r| r.provider == provider.name())
            .collect())
    };
    let records = read()?;
    // The connection's own place, and every other one this home recorded
    // something in: what was made in another region, zone or project is
    // listed (and deleted) there, never taken for gone because the
    // connection's own place does not have it.
    let mut places: Vec<Connection> = vec![conn.clone()];
    for r in records.iter().filter(|r| conn.reaches(r)) {
        let there = conn.at(r);
        if !places.iter().any(|p| p.same_place(&there)) {
            places.push(there);
        }
    }
    // Each resource with the place it was listed in.
    let mut listed: Vec<(Resource, &Connection)> = Vec::new();
    let mut swept: Vec<&Connection> = Vec::new();
    for (i, c) in places.iter().enumerate() {
        match provider.list_owned(c, &owner).await {
            Ok(rows) => {
                swept.push(c);
                for mut r in rows {
                    if r.region.is_empty() {
                        r.region = c.region.clone();
                    }
                    if !listed.iter().any(|(x, _)| x.same(&r)) {
                        listed.push((r, c));
                    }
                }
            }
            // The connection's own place must answer; another recorded one
            // that does not is only left unchecked.
            Err(e) if i == 0 => return Err(e),
            Err(e) => tracing::warn!(
                region = c.region,
                zone = c.zone,
                project = c.project,
                "not swept: {e}"
            ),
        }
    }
    let t = now();
    let instances_left = listed.iter().any(|(r, _)| {
        matches!(r.resource_type.as_str(), "instance" | "sandbox")
            && !verdict(r, &r.tags, &owner, &records, scope, true, t).delete
            && r.state != "terminated"
    });
    let mut out = Vec::new();
    // Instances and sandboxes first, shared resources after them.
    let mut ordered: Vec<(&Resource, &Connection)> = listed.iter().map(|(r, c)| (r, *c)).collect();
    ordered.sort_by_key(|(r, _)| delete_rank(&r.resource_type));
    for (r, place) in ordered {
        if r.state == "terminated" {
            continue;
        }
        let mut v = verdict(r, &r.tags, &owner, &records, scope, instances_left, t);
        // The listing and the deletes before this one took time: another
        // process may have recorded this machine since.
        let fresh = if v.delete && !dry_run {
            let fresh = read()?;
            v = verdict(r, &r.tags, &owner, &fresh, scope, instances_left, t);
            fresh
        } else {
            vec![]
        };
        // A create whose last write failed: its record gets the machine it
        // made, so the machine can be listed and removed by name again.
        if v.untracked
            && !dry_run
            && let Some(rec) = records.iter().find(|x| x.pending() && x.same(r))
            && let Err(e) = store.modify(rec, |x| {
                x.id = r.id.clone();
                if x.region.is_empty() {
                    x.region = r.region.clone();
                }
            })
        {
            tracing::warn!(resource = %r.id, "its record was not completed: {e}");
        }
        if !v.delete && r.extra.contains_key(model::DEFAULT_VPC) {
            v.reason.push_str(
                "; in the account's default VPC: it is replaced on its next replacement, and \
                 new machines go to Cua's own VPC",
            );
        }
        let mut item = CloudSweepItem {
            resource: r.wire(t),
            action: if v.delete {
                "delete".into()
            } else if v.untracked {
                UNTRACKED.into()
            } else {
                "keep".into()
            },
            reason: v.reason.clone(),
        };
        if v.delete && !dry_run {
            match provider.delete(place, r, &owner).await {
                Ok(()) => {
                    item.action = "deleted".into();
                    store.audit(audit::of_resource(
                        "resource_deleted",
                        r,
                        actor,
                        "ok",
                        &v.reason,
                    ));
                    // Its relay machine goes too (removed right after this,
                    // with the other relay machines left behind).
                    let machine = fresh
                        .iter()
                        .find(|x| x.same(r))
                        .map(|x| x.machine.clone())
                        .filter(|m| !m.is_empty())
                        .or_else(|| r.tags.get(model::tag::MACHINE).cloned())
                        .filter(|m| !m.is_empty());
                    if let Some(m) = machine {
                        let _ = store.record(Resource {
                            provider: r.provider.clone(),
                            id: m.clone(),
                            resource_type: model::RELAY_MACHINE.into(),
                            name: m.clone(),
                            machine: m,
                            created: t,
                            state: "orphaned".into(),
                            ..Default::default()
                        });
                    }
                    if let Err(e) = store.forget(r) {
                        tracing::warn!(resource = %r.id, "deleted, but still recorded: {e}");
                    }
                }
                Err(e) => {
                    item.action = "failed".into();
                    item.reason = format!("{}: {e}", v.reason);
                    store.audit(audit::of_resource(
                        "resource_deleted",
                        r,
                        actor,
                        "failed",
                        &item.reason,
                    ));
                }
            }
        }
        out.push(item);
    }
    // Records whose resource is gone from the cloud.
    for rec in records
        .iter()
        .filter(|r| r.resource_type != model::RELAY_MACHINE)
    {
        if rec.id.is_empty() && t.saturating_sub(rec.created) < GRACE_SECS {
            continue;
        }
        if listed.iter().any(|(r, _)| rec.same(r)) {
            continue;
        }
        // Not in the listing. Gone only if the cloud, asked where the
        // record says it lives, says so; otherwise it is simply not seen
        // and stays recorded. The automatic sweep forgets nothing, so it
        // does not ask.
        let there = conn.at(rec);
        let scoped = conn.reaches(rec)
            && (!rec.region.is_empty() || in_scope(rec, conn))
            && swept.iter().any(|c| c.same_place(&there));
        let gone = scope != Scope::Auto
            && scoped
            && (rec.id.is_empty()
                || match provider.describe(&there, rec).await {
                    Ok(None) => true,
                    Ok(Some((state, _))) => state == "terminated",
                    Err(_) => false,
                });
        let mut w = rec.wire(t);
        if gone {
            if !dry_run {
                match store.forget_unchanged(rec) {
                    Ok(true) => {}
                    // Its create finished meanwhile (or it is already
                    // forgotten): nothing of it is reported gone.
                    Ok(false) => continue,
                    Err(e) => {
                        tracing::warn!(resource = %rec.id, name = %rec.name, "gone, but still recorded: {e}");
                        continue;
                    }
                }
            }
            w.state = "gone".into();
            out.push(CloudSweepItem {
                resource: w,
                action: if dry_run {
                    "forget".into()
                } else {
                    "forgotten".into()
                },
                reason: "no longer in the cloud".into(),
            });
        } else if !rec.id.is_empty() || scope != Scope::Auto {
            let reason = if !conn.reaches(rec) {
                format!(
                    "made in account {}, and this connection is to {}: not checked, left alone",
                    rec.extra
                        .get(model::ACCOUNT)
                        .map(String::as_str)
                        .unwrap_or_default(),
                    conn.account
                )
            } else if !scoped {
                format!(
                    "recorded in {}, which did not answer (this connection is in {}): not checked, left alone",
                    if rec.region.is_empty() {
                        "an unknown region"
                    } else {
                        &rec.region
                    },
                    conn.region
                )
            } else {
                "not seen in the cloud: its record is left alone".to_string()
            };
            tracing::debug!(resource = %rec.id, "{reason}");
            out.push(CloudSweepItem {
                resource: w,
                action: "keep".into(),
                reason,
            });
        }
    }
    Ok(out)
}

/// A report from the rows of every provider.
pub fn report(dry_run: bool, resources: Vec<CloudSweepItem>) -> CloudSweepReport {
    CloudSweepReport { dry_run, resources }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::tags;

    fn inst(id: &str, tags: BTreeMap<String, String>, created: u64) -> Resource {
        Resource {
            provider: "aws".into(),
            id: id.into(),
            resource_type: "instance".into(),
            created,
            tags,
            ..Default::default()
        }
    }

    const NOW: u64 = 1_000_000;

    #[test]
    fn untagged_and_foreign_resources_are_never_touched() {
        let mine = tags("me", "s", "h", 0);
        let theirs = tags("someone-else", "s", "h", 0);
        let mut unmanaged = mine.clone();
        unmanaged.remove(model::tag::MANAGED);
        for (t, why) in [
            (BTreeMap::new(), "untagged"),
            (theirs, "other owner"),
            (unmanaged, "no managed tag"),
        ] {
            let r = inst("i-x", t.clone(), 1);
            // Whatever the scope, even recorded, even expired.
            let recorded = vec![Resource {
                expires: 1,
                ..r.clone()
            }];
            for scope in [Scope::Auto, Scope::Orphans, Scope::All] {
                let v = verdict(&r, &t, "me", &recorded, scope, false, NOW);
                assert!(!v.delete && !v.untracked, "{why} {scope:?}: {v:?}");
            }
        }
    }

    #[test]
    fn ours_go_when_expired_orphaned_or_all() {
        let live = tags("me", "s", "h", NOW + 100);
        let expired = tags("me", "s", "h", NOW - 1);
        let rec_live = Resource {
            sandbox: "aws:space-1".into(),
            state: "running".into(),
            ..inst("i-1", live.clone(), NOW - 10)
        };
        // Recorded with its sandbox, not expired: kept.
        assert!(
            !verdict(
                &rec_live,
                &live,
                "me",
                std::slice::from_ref(&rec_live),
                Scope::Orphans,
                true,
                NOW
            )
            .delete
        );
        // Expired: deleted.
        assert!(verdict(&rec_live, &expired, "me", &[], Scope::Orphans, true, NOW).delete);
        // Unrecorded and old: an orphan of this owner.
        let old = inst("i-2", live.clone(), NOW - GRACE_SECS - 1);
        assert_eq!(
            verdict(&old, &live, "me", &[], Scope::Orphans, true, NOW).reason,
            "no sandbox refers to it"
        );
        // Unrecorded but young: being created.
        let young = inst("i-3", live.clone(), NOW - 5);
        assert!(!verdict(&young, &live, "me", &[], Scope::Orphans, true, NOW).delete);
        // all: everything ours.
        assert!(
            verdict(
                &rec_live,
                &live,
                "me",
                std::slice::from_ref(&rec_live),
                Scope::All,
                true,
                NOW
            )
            .delete
        );
    }

    /// A joined pool host is never an orphan to the automatic sweep, however
    /// long it serves (its record keeps the state the cloud returned at
    /// create, Hetzner's "pending"); its TTL still ends it.
    #[test]
    fn a_pool_host_is_kept_until_its_ttl() {
        let live = tags("me", "host:hetzner-1", "h", NOW + 3600);
        let host = Resource {
            provider: "hetzner".into(),
            sandbox: "host:hetzner-1".into(),
            state: "pending".into(),
            ..inst("171928710", live.clone(), NOW - GRACE_SECS - 60)
        };
        let recs = std::slice::from_ref(&host);
        let v = verdict(&host, &live, "me", recs, Scope::Orphans, true, NOW);
        assert!(!v.delete, "{v:?}");
        let expired = tags("me", "host:hetzner-1", "h", NOW - 1);
        let gone = Resource {
            expires: NOW - 1,
            ..host.clone()
        };
        assert!(
            verdict(
                &gone,
                &expired,
                "me",
                std::slice::from_ref(&gone),
                Scope::Orphans,
                true,
                NOW
            )
            .delete
        );
    }

    /// The share edge is recorded in `share/edge.json`, never here: it is
    /// not an orphan while its lease runs.
    #[test]
    fn a_share_edge_is_kept_until_its_lease_ends() {
        let plan = crate::share_edge::plan(&crate::share_edge::EdgeInputs {
            provider: "aws",
            region: "us-west-2",
            owner: "me",
            token: "edge-test-token-not-a-secret",
            version: "1.2.3",
            now: NOW,
        });
        let edge = inst("i-edge", plan.tags.clone(), NOW - GRACE_SECS - 1);
        for scope in [Scope::Auto, Scope::Orphans] {
            let v = verdict(&edge, &plan.tags, "me", &[], scope, true, NOW);
            assert!(!v.delete && !v.untracked, "{scope:?}: {v:?}");
            let v = verdict(&edge, &plan.tags, "me", &[], scope, true, plan.expires);
            assert_eq!((v.delete, v.reason.as_str()), (true, "expired"));
        }
        assert!(verdict(&edge, &plan.tags, "me", &[], Scope::All, true, NOW).delete);
    }

    #[test]
    fn what_a_failed_create_left_goes_without_the_grace_period() {
        let t = tags("me", "s", "c", NOW + 3600);
        let r = Resource {
            state: "failed".into(),
            sandbox: "aws:s".into(),
            created: NOW - 5,
            ..inst("i-9", t.clone(), NOW - 5)
        };
        let v = verdict(
            &r,
            &t,
            "me",
            std::slice::from_ref(&r),
            Scope::Orphans,
            true,
            NOW,
        );
        assert!(v.delete, "{v:?}");
        assert_eq!(v.reason, "a failed create left it");
    }

    #[test]
    fn the_automatic_sweep_leaves_what_no_record_accounts_for_until_it_expires() {
        let live = tags("me", "s", "c", NOW + 3600);
        let r = inst("i-1", live.clone(), NOW - GRACE_SECS - 1);
        let half_made = Resource {
            state: "pending".into(),
            sandbox: "aws:s".into(),
            ..r.clone()
        };
        for records in [vec![], vec![half_made.clone()]] {
            let v = verdict(&r, &live, "me", &records, Scope::Auto, true, NOW);
            assert!(!v.delete && v.untracked, "{v:?}");
            // The same machine goes when a person asks for the sweep...
            let v = verdict(&r, &live, "me", &records, Scope::Orphans, true, NOW);
            assert!(v.delete, "{v:?}");
            // ...or once its time is over.
            let over = tags("me", "s", "c", NOW - 1);
            let v = verdict(&r, &over, "me", &records, Scope::Auto, true, NOW);
            assert_eq!((v.delete, v.reason.as_str()), (true, "expired"));
        }
        // One made without an end never expires, so it is never taken.
        let endless = tags("me", "s", "c", 0);
        let v = verdict(&r, &endless, "me", &[], Scope::Auto, true, NOW);
        assert!(!v.delete && v.untracked, "{v:?}");
        // A create known to have failed needs nobody.
        let failed = Resource {
            state: "failed".into(),
            ..half_made
        };
        assert!(verdict(&r, &live, "me", &[failed], Scope::Auto, true, NOW).delete);
    }

    #[test]
    fn shared_resources_go_only_with_all_and_no_instance_left() {
        let t = tags("me", "", "", 0);
        let sg = Resource {
            provider: "aws".into(),
            id: "sg-1".into(),
            resource_type: "security_group".into(),
            ..Default::default()
        };
        assert!(!verdict(&sg, &t, "me", &[], Scope::Orphans, false, NOW).delete);
        assert!(!verdict(&sg, &t, "me", &[], Scope::All, true, NOW).delete);
        assert!(verdict(&sg, &t, "me", &[], Scope::All, false, NOW).delete);
    }
}
