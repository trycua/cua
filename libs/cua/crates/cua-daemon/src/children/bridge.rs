//! Keeps the spawn channel of every running Space on this computer that has
//! children on, and ends the capabilities of Spaces that are gone.
//!
//! For each such Space the host mints a capability, starts the guest's end
//! (`TunnelService.StartSpawn`) and keeps the WebSocket open, serving each
//! stream that arrives with [`super::channel_app`] for that Space. When the
//! guest restarts, the socket closes and the host starts the channel again
//! with a fresh capability (the old one, in a snapshot or a fork, is dead).

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::watch;
use tokio::task::JoinHandle;

use super::capability::{DEFAULT_MAX_DEPTH, DEFAULT_TTL_SECS, RENEW_AFTER_SECS};
use crate::server::Shared;

/// How often the loop looks again without being woken.
const EVERY: Duration = Duration::from_secs(5);
/// Wait before trying a Space that could not be reached again.
const RETRY: Duration = Duration::from_secs(5);
/// Wait before asking a guest without the spawn channel again (an older
/// cua-spacesd).
const NO_FEATURE_RETRY: Duration = Duration::from_secs(60);

/// How long a Space counts as just started.
const YOUNG: Duration = Duration::from_secs(180);

/// The most runs asked for in one list (the most a coordinator gives).
const RUNS_LISTED: u32 = 1000;

/// How often orphaned children are judged.
const REAP_EVERY: Duration = Duration::from_secs(60);

/// Ids of all Spaces in the registry plus persisted local sandboxes not yet in
/// `spaces.json`, excluding cached relay directory entries. Returns `None` if
/// either read fails so callers decide nothing on an unreadable store.
fn known_space_ids(spaces: &cua_spaces::Spaces) -> Option<BTreeSet<String>> {
    let mut ids: BTreeSet<String> = spaces
        .registry()
        .list()
        .ok()?
        .into_iter()
        .map(|r| r.id)
        .collect();
    for info in spaces.list().ok()? {
        if info.provider == cua_spaces::Provider::Local {
            ids.insert(info.id);
        }
    }
    Some(ids)
}

/// Every Space the daemon sees now, for the reaper. `None` when the store can
/// not be read (then nothing is decided).
pub(crate) fn seen(shared: &Shared) -> Option<Vec<super::reaper::Seen>> {
    let spaces = shared.runtime.spaces();
    let records = spaces.registry().list().ok()?;
    let meta = spaces.registry().all_meta();
    let mut out: Vec<super::reaper::Seen> = records
        .into_iter()
        .map(|r| {
            let m = meta.get(&r.id);
            super::reaper::Seen {
                parent: m.and_then(super::api::parent_of),
                created_at: m.map(|m| m.created_at_unix).unwrap_or(0),
                id: r.id,
            }
        })
        .collect();
    let mut ids: BTreeSet<String> = out.iter().map(|s| s.id.clone()).collect();
    for info in spaces.list().ok()? {
        if info.provider == cua_spaces::Provider::Local && ids.insert(info.id.clone()) {
            out.push(super::reaper::Seen {
                parent: None,
                created_at: info.created_at_unix,
                id: info.id,
            });
        }
    }
    Some(out)
}

/// Judges the children of this computer and ends the ones whose parent is
/// provably gone for the grace period (each with everything below it).
pub(crate) fn reap(shared: &Arc<Shared>) {
    use super::reaper::{Memory, Verdict, judge};
    let home = shared.runtime.spaces().home_dir().to_path_buf();
    if !home.is_dir() {
        return;
    }
    let Some(seen) = seen(shared) else {
        return;
    };
    let before = Memory::load(&home);
    let mut memory = before.clone();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let verdicts = judge(&seen, &mut memory, now);
    if memory != before
        && home.join("spawn").is_dir()
        && let Err(e) = memory.save(&home)
        && e.kind() != std::io::ErrorKind::NotFound
    {
        tracing::warn!(error = %e, "could not save the orphan records");
    }
    let Ok(links) = super::api::links_of(shared.runtime.spaces()) else {
        return;
    };
    for (id, verdict) in verdicts {
        let Verdict::End { why } = verdict else {
            continue;
        };
        let mut order = super::tree::subtree(&links, &id);
        order.push(id.clone());
        tracing::warn!(space = %id, below = order.len() - 1, %why, "ending an orphaned child Space");
        let shared = shared.clone();
        tokio::spawn(async move {
            use cua_proto::daemon::v1::space_service_server::SpaceService as _;
            for victim in order {
                let owner = crate::server::Svc(shared.clone());
                let r = owner
                    .delete_space(tonic::Request::new(
                        cua_proto::daemon::v1::DeleteSpaceRequest {
                            space: victim.clone(),
                            keep_children: false,
                        },
                    ))
                    .await;
                if let Some(a) = shared.spawn_authority() {
                    a.revoke(&victim);
                }
                match r {
                    Ok(_) => tracing::info!(space = %victim, "orphaned child Space ended"),
                    Err(e) if e.code() == tonic::Code::NotFound => {}
                    Err(e) => {
                        tracing::warn!(space = %victim, error = %e, "could not end an orphaned child Space")
                    }
                }
            }
        });
    }
}

/// Cancels the pool runs whose submitting Space is gone or turned off: a
/// deleted or stopped parent leaves no job running ([`super::runs`]).
pub(crate) fn reap_runs(shared: &Arc<Shared>) {
    let spaces = shared.runtime.spaces();
    let home = spaces.home_dir().to_path_buf();
    if !home.is_dir() {
        return;
    }
    let ledger = super::runs::Ledger::load(&home);
    if ledger.runs.is_empty() {
        return;
    }
    // A registry that cannot be read decides nothing.
    let Some(ids) = known_space_ids(spaces) else {
        return;
    };
    let alive = |id: &str| {
        if !ids.contains(id) {
            return false;
        }
        let (_, state) = spaces.power_of(id);
        !matches!(state.as_str(), "stopped" | "suspended")
    };
    for run in super::runs::orphaned(&ledger, alive) {
        let shared = shared.clone();
        let home = home.clone();
        // One whose submit got no answer: the root of the tree that sent it.
        let unproven = ledger
            .runs
            .get(&run)
            .filter(|o| o.pending)
            .map(|o| (o.root.clone(), o.claims.clone()));
        tokio::spawn(async move {
            use cua_proto::daemon::v1::space_service_server::SpaceService as _;
            let target = super::runs::target_of_run(&run);
            let owner = crate::server::Svc(shared);
            if let Some((root, claims)) = unproven {
                use super::runs::{Holder, Ledger};
                let Ok(submitter) = Ledger::submitter(&home, &root) else {
                    return;
                };
                match super::api::run_holder(&owner, &run, &submitter).await {
                    Ok(Ok(Holder::Tree)) => {}
                    // It never landed, or the run is somebody else's: not
                    // this tree's to cancel.
                    Ok(Ok(Holder::Free | Holder::Other)) => {
                        if home.is_dir() {
                            let _ = Ledger::update(&home, |l| l.rollback(&run, &root, &claims));
                        }
                        return;
                    }
                    // The pool does not say: asked again at the next look.
                    Ok(Err(_)) | Err(_) => return,
                }
            }
            let r = owner
                .pool_request(tonic::Request::new(
                    cua_proto::daemon::v1::PoolRequestRequest {
                        target: target.into(),
                        method: "cancel_run".into(),
                        params_json: serde_json::json!({ "run": run }).to_string(),
                    },
                ))
                .await;
            match r {
                // Canceled, or no such run any more: done either way.
                Ok(r) if matches!(r.get_ref().status, 200..=299 | 404) => {
                    tracing::info!(%run, "canceled a run whose Space is gone");
                    if home.is_dir() {
                        let _ = super::runs::Ledger::update(&home, |l| {
                            l.runs.remove(&run);
                        });
                    }
                }
                // It still runs: kept, and canceled again at the next look.
                Ok(r) => {
                    tracing::warn!(%run, status = r.get_ref().status, "the pool did not cancel an orphaned run");
                }
                Err(e) => tracing::warn!(%run, error = %e, "could not cancel an orphaned run"),
            }
        });
    }
}

/// Writes the job rows of the child Spaces list (`spawn/job-rows.json`): one per run of a
/// Space's tree, from the run ledger and the pool's own answer, wherever the run is placed
/// (this computer, another one, a native machine job with no Space at all). The app reads it
/// with the tree, so a job shows under its submitting Space as the logical child it is.
pub(crate) async fn write_job_rows(shared: &Arc<Shared>) {
    use cua_proto::daemon::v1::space_service_server::SpaceService as _;
    let home = shared.runtime.spaces().home_dir().to_path_buf();
    if !home.is_dir() {
        return;
    }
    let ledger = super::runs::Ledger::load(&home);
    let path = home.join("spawn").join("job-rows.json");
    if ledger.runs.is_empty() {
        if path.exists() {
            let _ = std::fs::write(&path, b"[]");
        }
        return;
    }
    let owner = crate::server::Svc(shared.clone());
    let ask = async |target: &str, method: &str, params: serde_json::Value| {
        let r = owner
            .pool_request(tonic::Request::new(
                cua_proto::daemon::v1::PoolRequestRequest {
                    target: target.into(),
                    method: method.into(),
                    params_json: params.to_string(),
                },
            ))
            .await
            .ok()?
            .into_inner();
        let body: serde_json::Value = serde_json::from_str(&r.body_json).unwrap_or_default();
        Some((r.status, body))
    };
    // What the pool says of each run: the pool's list, and the local coordinator's.
    let mut known: BTreeMap<String, serde_json::Value> = Default::default();
    let mut answered: BTreeSet<&str> = Default::default();
    for target in ["pool", "local"] {
        let limit = serde_json::json!({ "limit": RUNS_LISTED });
        let Some((200, body)) = ask(target, "runs", limit).await else {
            continue;
        };
        answered.insert(target);
        for run in body["runs"].as_array().into_iter().flatten() {
            if let Some(id) = run["run"].as_str() {
                known.insert(id.to_string(), run.clone());
            }
        }
    }
    let before: BTreeMap<String, super::runs::JobRowOut> = std::fs::read(&path)
        .ok()
        .and_then(|b| serde_json::from_slice::<Vec<super::runs::JobRowOut>>(&b).ok())
        .unwrap_or_default()
        .into_iter()
        .map(|r| (r.run.clone(), r))
        .collect();
    let mut over = shared
        .children
        .as_deref()
        .map(|c| c.runs_over.lock().unwrap().clone())
        .unwrap_or_default();
    over.retain(|run| ledger.runs.contains_key(run));
    let mut rows: Vec<super::runs::JobRowOut> = Vec::new();
    for (run, owned) in ledger.runs.iter().filter(|(_, o)| !o.pending) {
        if let Some(said) = known.get(run) {
            over.remove(run);
            rows.extend(super::runs::job_row(run, owned, said));
            continue;
        }
        if over.contains(run) {
            continue;
        }
        // Not in the list (it holds the newest runs only): asked by name.
        let target = super::runs::target_of_run(run);
        let said = if answered.contains(target) {
            ask(target, "run", serde_json::json!({ "run": run })).await
        } else {
            None
        };
        match said {
            Some((200, said)) => match super::runs::job_row(run, owned, &said) {
                Some(row) => rows.push(row),
                None => {
                    over.insert(run.clone());
                }
            },
            // The pool has no such run any more.
            Some((404, _)) => {
                over.insert(run.clone());
            }
            // Nobody says: its row stays as it was.
            _ => rows.extend(before.get(run).cloned()),
        }
    }
    if let Some(c) = shared.children.as_deref() {
        *c.runs_over.lock().unwrap() = over;
    }
    if !home.is_dir() {
        return;
    }
    let json = serde_json::to_vec_pretty(&rows).unwrap_or_default();
    if std::fs::read(&path).ok().as_deref() != Some(json.as_slice()) {
        let tmp = path.with_extension("tmp");
        if std::fs::write(&tmp, &json).is_ok() {
            let _ = std::fs::rename(tmp, path);
        }
    }
}

/// Only Spaces this computer runs itself hold a channel to it.
fn runs_here(id: &str) -> bool {
    id.starts_with("local:")
}

/// The loop; ends with the daemon.
pub(crate) fn spawn(shared: Arc<Shared>, mut shutdown: watch::Receiver<bool>) -> JoinHandle<()> {
    let home = shared.runtime.spaces().home_dir().to_path_buf();
    let home_id = crate::DirIdentity::capture(&home);
    tokio::spawn(async move {
        if shared.children.is_none() {
            return;
        }
        let mut bridges: BTreeMap<String, JoinHandle<()>> = BTreeMap::new();
        // Unset, not a time in the past: a computer that just booted has none
        // that long ago.
        let mut last_reap: Option<std::time::Instant> = None;
        loop {
            if *shutdown.borrow() {
                break;
            }
            if home_id.is_intact(&home) {
                reconcile(&shared, &mut bridges);
                reap_runs(&shared);
                write_job_rows(&shared).await;
                if last_reap.is_none_or(|t| t.elapsed() >= REAP_EVERY)
                    && !*shutdown.borrow()
                    && home_id.is_intact(&home)
                {
                    last_reap = Some(std::time::Instant::now());
                    reap(&shared);
                }
            }
            tokio::select! {
                biased;
                _ = shutdown.changed() => break,
                _ = cua_spaces::children::CHANGED.notified() => {}
                _ = tokio::time::sleep(EVERY) => {}
            }
        }
        for (_, t) in bridges {
            t.abort();
        }
    })
}

/// One pass: channels for the Spaces that want one, none for the rest, and
/// no capability or setting left for a Space that is gone.
pub(crate) fn reconcile(shared: &Arc<Shared>, bridges: &mut BTreeMap<String, JoinHandle<()>>) {
    let Some(children) = shared.children.as_deref() else {
        return;
    };
    let spaces = shared.runtime.spaces();
    if !spaces.home_dir().is_dir() {
        return;
    }
    let Some(registered) = known_space_ids(spaces) else {
        return;
    };
    // Children that are gone stop costing; what they cost stays with their
    // tree.
    children.budget.close_gone(
        &registered,
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0),
    );
    for id in children.authority.spaces() {
        if !registered.contains(&id) {
            children.authority.revoke(&id);
        }
    }
    spaces.forget_children_of_gone(&registered);
    let wanted: BTreeSet<String> = spaces
        .children_enabled()
        .into_iter()
        .filter(|id| runs_here(id))
        .collect();
    bridges.retain(|id, task| {
        let keep = wanted.contains(id) && !task.is_finished();
        if !keep {
            task.abort();
            if !wanted.contains(id) {
                children.authority.revoke(id);
            }
        }
        keep
    });
    for id in wanted {
        if !bridges.contains_key(&id) {
            bridges.insert(id.clone(), tokio::spawn(run(shared.clone(), id)));
        }
    }
}

/// The depth limit of `root`'s tree: what its own capability carries, else
/// the default.
fn tree_limit(shared: &Shared, root: &str) -> u32 {
    shared
        .spawn_authority()
        .and_then(|a| a.record(root))
        .map(|r| r.max_depth)
        .unwrap_or(DEFAULT_MAX_DEPTH)
}

/// Keeps one Space's channel until the task is aborted.
async fn run(shared: Arc<Shared>, id: String) {
    let mut warned = false;
    let born = std::time::Instant::now();
    loop {
        let spaces = shared.runtime.spaces();
        let space = match spaces.space(&id).await {
            Ok(s) => s,
            Err(e) => {
                tracing::debug!(space = %id, error = %e, "spawn channel waits for the Space");
                tokio::time::sleep(RETRY).await;
                continue;
            }
        };
        if !space
            .feature(cua_spaces::spawn::SPAWN_FEATURE)
            .is_some_and(|f| f.supported)
        {
            if !warned {
                tracing::info!(
                    space = %id,
                    "this Space's cua-spacesd has no spawn channel; it cannot make children"
                );
                warned = true;
            }
            // A guest that has just started answers before its services are
            // up: look again at once for its first minutes (the agent's first
            // command must find the channel), then rarely (an older cua-spacesd).
            tokio::time::sleep(if born.elapsed() < YOUNG {
                RETRY
            } else {
                NO_FEATURE_RETRY
            })
            .await;
            continue;
        }
        let Some(authority) = shared.spawn_authority() else {
            return;
        };
        // A capability says where in its tree the Space is, so none is made
        // while that can't be read: never one that makes it a tree's root.
        let (root, depth) = match super::api::try_position(spaces, &id) {
            Ok(at) => at,
            Err(e) => {
                tracing::warn!(space = %id, error = %e, "spawn channel waits for the Space's record");
                tokio::time::sleep(RETRY).await;
                continue;
            }
        };
        let limit = if root == id {
            DEFAULT_MAX_DEPTH
        } else {
            tree_limit(&shared, &root)
        };
        let capability = authority.mint(&id, &root, depth, limit, DEFAULT_TTL_SECS);
        let app = super::channel_app(shared.clone(), id.clone());
        let dial = move |_host: String, _port: u16| {
            let app = app.clone();
            async move {
                let (ours, theirs) = tokio::io::duplex(256 * 1024);
                tokio::spawn(super::serve_stream(app, theirs));
                Ok::<_, std::io::Error>(ours)
            }
        };
        let mut channel = match space.start_spawn_with(&capability, dial).await {
            Ok(c) => c,
            Err(e) => {
                tracing::warn!(space = %id, error = %e, "could not start the spawn channel");
                authority.revoke(&id);
                tokio::time::sleep(RETRY).await;
                continue;
            }
        };
        tracing::info!(space = %id, address = %channel.address(), "spawn channel up");
        tokio::select! {
            _ = channel.closed() => {
                tracing::info!(space = %id, "spawn channel closed; starting it again");
            }
            _ = tokio::time::sleep(Duration::from_secs(RENEW_AFTER_SECS)) => {}
        }
    }
}
