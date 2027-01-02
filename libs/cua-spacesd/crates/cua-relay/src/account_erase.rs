// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Account erasure (`DELETE /internal/v1/accounts/{sub}?email=<email>`).
//!
//! The Spaces API calls this when a person deletes their account. The relay
//! then erases or revokes everything it holds for that account:
//!
//! - **machines** the account owns (record, live tunnel, team entries,
//!   mesh nodes), and its entries on other people's machines (allowlist and
//!   viewers, by account id and by each `email`);
//! - **access**: live streams and outstanding tickets are cut; the tickets
//!   stay refused for their lifetime by a hash, not by the id;
//! - **devices**, their sessions and the account's audit chain (other
//!   accounts' chains are separate and still verify), its phones' push
//!   registrations and alert preferences, pairing codes, public TCP shares;
//! - **teams** (leave, delete the ones solely owned, scrub invites and the
//!   audit log), who-reached-what rows (`grants`), usage and queued
//!   analytics events, the account's default Space settings and its removed
//!   computers' pending Space deletions, the cached
//!   plan, cached team-access answers, mesh nodes and pairings, and the
//!   account's pool.
//!
//! While it runs the account is locked out and its requests in progress are
//! ended ([`crate::erasure`]).
//!
//! It needs the internal token (like every `/internal/v1/*` route), is
//! idempotent (a second call, or an unknown account, answers 200 with zero
//! counts) and resumable (a failed write answers 500 with
//! `"complete": false`, and the same call again finishes the job: every
//! store is rewritten on each call). The account's addresses come from the
//! stores that are erased, so they are saved before the first one is
//! ([`crate::devices::DeviceStore::begin_erase`]) and until the last one is:
//! the same call finishes the job after a restart too, whether or not it
//! names them. If they cannot be saved nothing is erased. An erasure is
//! also incomplete while old audit files set aside for their size are read
//! for the account (`audit_archive`, [`crate::archive_erasure`]): everything
//! else is done by then, and that goes on without the caller. The answer
//! holds counts only, plus
//! the PostHog distinct id the relay used for the account, so the caller
//! can delete that person in PostHog. Logs name the account by a short
//! keyed tag only ([`crate::ident`]).

use axum::extract::{Path, RawQuery, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};

use crate::server::Relay;

/// One erase at a time: two calls for one account would only repeat work.
static ERASING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Longest account id accepted.
const MAX_SUB: usize = 256;
/// Most `email` parameters used.
const MAX_EMAILS: usize = 32;

use crate::ident::tag;

struct EraseFailure {
    step: &'static str,
    detail: String,
}

/// Runs `work`, which waits on the disk, off the async workers.
async fn blocking<T, E>(
    step: &'static str,
    work: impl FnOnce() -> Result<T, E> + Send + 'static,
) -> Result<T, EraseFailure>
where
    T: Send + 'static,
    E: std::fmt::Display + Send + 'static,
{
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|e| failed(step, e))?
        .map_err(|e| failed(step, e))
}

fn failed(step: &'static str, error: impl std::fmt::Display) -> EraseFailure {
    EraseFailure {
        step,
        detail: error.to_string(),
    }
}

/// `DELETE /internal/v1/accounts/{sub}?email=<email>` (email optional and
/// repeatable). See the module docs.
pub(crate) async fn erase(
    State(relay): State<Relay>,
    _auth: crate::hosted::InternalAuth,
    Path(sub): Path<String>,
    RawQuery(query): RawQuery,
) -> Response {
    let sub = sub.trim().to_owned();
    if sub.is_empty() || sub.len() > MAX_SUB || sub.chars().any(char::is_control) {
        return (StatusCode::BAD_REQUEST, "invalid account id").into_response();
    }
    let mut emails: Vec<String> = Vec::new();
    for (k, v) in url::form_urlencoded::parse(query.unwrap_or_default().as_bytes()) {
        let v = v.trim().to_ascii_lowercase();
        if k == "email" && v.contains('@') && v.len() <= 254 && !emails.contains(&v) {
            emails.push(v);
        }
    }
    let tag = tag(&sub);
    let run = {
        let _one = ERASING.lock().await;
        run(&relay, &sub, &emails).await
    };
    match run {
        Ok(counts) => {
            tracing::info!(account = %tag, counts = %counts, "account erased");
            axum::Json(counts).into_response()
        }
        Err(e) => {
            tracing::warn!(
                account = %tag,
                step = e.step,
                error = %e.detail,
                "account erase incomplete; retry"
            );
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                axum::Json(serde_json::json!({
                    "error": "erase_incomplete",
                    "detail": format!("{}: internal server error", e.step),
                    "complete": false,
                })),
            )
                .into_response()
        }
    }
}

async fn run(
    relay: &Relay,
    sub: &str,
    given: &[String],
) -> Result<serde_json::Value, EraseFailure> {
    // Until this returns, nobody of the account is let in, and no request
    // that was is still running. By then `grants` refuses the account's
    // credentials from before (6. below).
    let erasing = relay.begin_erase(sub);
    erasing.requests_done().await;
    // The addresses the caller named plus every one the relay itself holds
    // for the account, found before anything is erased.
    let mut emails: Vec<String> = given.to_vec();
    let mut held: Vec<String> = relay
        .directory
        .all()
        .into_iter()
        .filter(|r| r.owner.id == sub)
        .filter_map(|r| r.owner.email)
        .collect();
    held.extend(
        relay
            .meter
            .all()
            .into_iter()
            .filter(|r| r.user == sub)
            .filter_map(|r| r.email),
    );
    held.extend(relay.teams.emails_of(sub));
    held.extend(relay.mesh.emails_of(sub));
    held.extend(relay.pairing.emails_of(sub));
    held.extend(relay.grants.emails_of(sub));
    for e in held {
        let e = e.trim().to_ascii_lowercase();
        if e.contains('@') && !emails.contains(&e) && emails.len() < MAX_EMAILS {
            emails.push(e);
        }
    }
    // On disk before anything is erased, with those an earlier call that did
    // not finish had found: the stores may no longer hold them.
    let emails = relay
        .devices
        .begin_erase(sub, &emails)
        .await
        .map_err(|e| failed("erasure", e))?;
    let emails = &emails[..];
    let mut people = vec![sub.to_owned()];
    people.extend(emails.iter().cloned());
    let me = |s: &str| people.iter().any(|p| p.eq_ignore_ascii_case(s));

    // 1. Cut what is live first: nothing new is authorized from here on, and
    //    the rest of the work races no open stream.
    let mut sessions_cut = 0;
    for id in relay.machine_ids() {
        let Some(machine) = relay.machine(&id) else {
            continue;
        };
        for (user, c) in machine.presence() {
            if me(&user) || c.email.as_deref().is_some_and(me) {
                machine.cut_user(&user);
                sessions_cut += 1;
            }
        }
    }
    relay.cut_account(sub, None);

    // 2. Machines the account owns.
    let mut machine_ids: Vec<String> = Vec::new();
    let mut mesh_nodes = 0;
    for record in relay.directory.all() {
        if record.owner.id != sub {
            continue;
        }
        match relay.directory.remove(&record.id).await {
            Ok(_) | Err(crate::directory::DirectoryError::NotFound) => {}
            Err(e) => return Err(failed("machines", format!("{e:?}"))),
        }
        mesh_nodes += relay.drop_machine(&record.id);
        // Spaces other accounts kept on it lose their computer.
        for child in relay.directory.children_of(&record.id) {
            relay.drop_machine(&child.id);
        }
        relay.teams.forget_machine(&record.id);
        machine_ids.push(record.id);
    }

    // 3. Its entries on other people's machines.
    let mut shares_removed = 0;
    let mut touched: Vec<String> = Vec::new();
    for record in relay.directory.all() {
        if record.owner.id == sub {
            continue;
        }
        let n = record
            .allow
            .iter()
            .chain(record.viewers.iter())
            .filter(|a| me(a))
            .count();
        if n == 0 {
            continue;
        }
        match relay.directory.remove_shares(&record.id, &people).await {
            Ok(Some(_)) => {
                shares_removed += n;
                touched.push(record.id);
            }
            Ok(None) => {}
            Err(e) => return Err(failed("shares", format!("{e:?}"))),
        }
    }

    // Where others' records still name it: team machines it left, and Spaces
    // kept from its computers.
    relay
        .directory
        .forget_account(sub)
        .await
        .map_err(|e| failed("directory", format!("{e:?}")))?;

    // 4. Teams (so team access to others' machines goes too).
    let teams = relay
        .teams
        .erase_account(sub, emails)
        .await
        .map_err(|e| failed("teams", e))?;

    // 5. Whatever the account still reaches loses it: cut again with the
    //    sharing and teams changes in, and re-check the machines it was
    //    removed from.
    relay.cut_account(sub, None);
    if !touched.is_empty() {
        relay.reauthorize(Some(&touched));
    }
    // A stream without an account is metered as whoever used the machine last.
    for machine in relay
        .machine_ids()
        .iter()
        .filter_map(|id| relay.machine(id))
    {
        for (user, c) in machine.presence() {
            if me(&user) || c.email.as_deref().is_some_and(me) {
                machine.forget_client(&user);
            }
        }
    }

    // 6. The stores. The mesh goes before the devices: it also refuses the
    //    account's connects still in progress, so none is recorded in the
    //    audit log after that is dropped.
    mesh_nodes += blocking("mesh", {
        let (mesh, sub, ids) = (relay.mesh.clone(), sub.to_owned(), machine_ids.clone());
        move || mesh.erase_account(&sub, &ids)
    })
    .await?;
    relay.mesh.changed();
    // Closing a share writes to the audit log: before the devices too.
    let tcp_shares = match &relay.tcp {
        Some(tcp) => tcp
            .erase_account(sub)
            .await
            .map_err(|e| failed("tcp_shares", e))?,
        None => 0,
    };
    let devices = relay
        .devices
        .erase_account(sub, emails)
        .await
        .map_err(|e| failed("devices", e))?;
    let push = match &relay.config.push {
        Some(push) => {
            let (hub, sub) = (push.hub.clone(), sub.to_owned());
            blocking("push", move || hub.registry.erase(&sub)).await?
        }
        None => false,
    };
    let pairing_codes = relay
        .pairing
        .erase_account(sub)
        .await
        .map_err(|e| failed("pairing", e))?;
    let grants = relay
        .grants
        .erase_account(sub, emails)
        .await
        .map_err(|e| failed("grants", e))?;
    let usage = relay
        .meter
        .erase_user(sub)
        .await
        .map_err(|e| failed("usage", e))?;
    let plan_cache = match &relay.plans {
        Some(plans) => plans.forget(sub).await.map_err(|e| failed("plans", e))?,
        None => false,
    };
    relay.org.erase_account(sub, emails, &machine_ids);
    let spaces_settings = relay
        .spaces
        .erase_account(sub)
        .await
        .map_err(|e| failed("spaces", e))?;
    let pool = relay
        .pool
        .erase_account(sub)
        .await
        .map_err(|e| failed("pool", e))?;
    let pending_deletions = relay
        .pending_deletions
        .erase_account(sub)
        .await
        .map_err(|e| failed("pending_deletions", e))?;
    // Last, and only asked: audit files set aside are read by a thread of
    // their own, queued with the devices above. Everything that lets the
    // account in or acts for it is gone by now. Until that is done too the
    // erasure is not complete, and the same call again asks anew.
    match relay.devices.archives_erased(sub, emails).await {
        Ok(true) => {}
        Ok(false) => {
            return Err(failed(
                "audit_archive",
                "the audit files set aside are still being read",
            ))
        }
        Err(e) => return Err(failed("audit_archive", e)),
    }
    // Nothing names the account any more but the record of its erasure.
    relay
        .devices
        .end_erase(sub)
        .await
        .map_err(|e| failed("erasure", e))?;

    Ok(serde_json::json!({
        "machines": machine_ids.len(),
        "shares_removed": shares_removed,
        "devices": devices.devices,
        "pairing_codes": pairing_codes,
        "tcp_shares": tcp_shares,
        "sessions_cut": sessions_cut + devices.sessions,
        "mesh_nodes": mesh_nodes,
        "push": push,
        "usage": usage,
        "plan_cache": plan_cache,
        "pool": pool,
        "spaces_settings": spaces_settings,
        "pending_deletions": pending_deletions,
        "teams": teams,
        "grants": grants,
        "posthog_distinct_id": crate::meter::posthog_distinct_id(sub),
        "complete": true,
    }))
}
