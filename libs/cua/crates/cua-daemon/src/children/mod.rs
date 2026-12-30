//! Child Spaces: a Space makes, lists and deletes Spaces of its own, on a
//! narrow channel only it can reach.
//!
//! - [`capability`]: the per-Space spawn capability this host mints.
//! - [`home`]: what an agent home (a Space made on the first ask-first request and reused)
//!   may reach beyond its own tree, and what the person must approve.
//! - [`image`]: what a Space may start a child or a pool job from.
//! - [`tree`]: who is whose child; every answer stays inside the caller's
//!   subtree.
//! - [`api`]: `SpaceService` and `DaemonService` answered for one Space's
//!   subtree (so `cua` and the SDKs work in a Space unchanged).
//! - [`bridge`]: keeps the channel of each running Space with children on:
//!   the guest's cua-spacesd listens on its own loopback and relays each
//!   connection over a WebSocket this host opened (`TunnelService.
//!   StartSpawn`), so the channel's Space is known by the connection, never
//!   by what the guest says. It is never the daemon's socket or loopback
//!   listener, and a guest never holds the daemon's token.

pub mod api;
pub mod bridge;
pub mod budget;
pub mod capability;
pub mod home;
mod image;
pub mod reaper;
pub mod runs;
#[cfg(test)]
mod tests;
pub mod tree;

use std::path::Path;
use std::sync::Arc;

use axum::body::Body as AxumBody;
use axum::extract::{Path as AxPath, State};
use axum::response::{IntoResponse, Response};
use http::Request;

use crate::server::Shared;

/// The feature a daemon reached on a spawn channel reports.
pub const CHILDREN_FEATURE: &str = "children";

/// Creates `dir` without recreating missing ancestor directories, so a
/// background writer cannot bring a deleted home directory back.
pub(crate) fn ensure_spawn_dir(dir: &Path) -> std::io::Result<()> {
    match std::fs::create_dir(dir) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        Err(e) => Err(e),
    }
}

/// The capability a request presented (for the passthrough's bearer).
#[derive(Clone, Debug)]
pub struct Presented(pub String);

/// The channel's address as the caller dialed it (`127.0.0.1:<port>` in
/// the guest), for URLs handed back to it.
#[derive(Clone, Debug)]
pub struct Origin(pub String);

fn origin<B>(req: &Request<B>) -> String {
    req.uri()
        .authority()
        .map(|a| a.to_string())
        .or_else(|| {
            req.headers()
                .get(http::header::HOST)
                .and_then(|h| h.to_str().ok())
                .map(str::to_owned)
        })
        .unwrap_or_default()
}

/// The daemon's child-Space state.
pub struct Children {
    /// Mints and checks capabilities.
    pub authority: capability::Authority,
    /// Trees' budgets and the reservations of creates in flight.
    pub budget: budget::Ledger,
    /// Runs the pool said are over and no longer lists: not asked about
    /// again ([`bridge::write_job_rows`]).
    pub(crate) runs_over: std::sync::Mutex<std::collections::BTreeSet<String>>,
}

impl Children {
    /// Opens the state in `home`.
    pub fn open(home: &Path) -> std::io::Result<Self> {
        // A create the last daemon was making when it stopped will never finish: its row says so.
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_millis() as u64);
        cua_spaces::child_creates::fail_orphans(home, now);
        Ok(Self {
            authority: capability::Authority::open(home)?,
            budget: budget::Ledger::open(home),
            runs_over: Default::default(),
        })
    }
}

/// A reservation in a tree's budget, released when dropped (the create is
/// over: its child now counts as used, or it failed).
pub(crate) struct Held {
    shared: Arc<Shared>,
    ticket: Option<budget::Ticket>,
}

impl Drop for Held {
    fn drop(&mut self) {
        if let (Some(t), Some(c)) = (self.ticket.take(), self.shared.children.as_deref()) {
            c.budget.release(t);
        }
    }
}

/// What the children of `root`'s tree hold now: each counts as a Space;
/// the ones not stopped hold their vCPUs and memory. An error when the
/// records can't be read: that is no empty tree.
pub(crate) fn tree_usage(shared: &Shared, root: &str) -> cua_spaces::Result<budget::Usage> {
    let spaces = shared.runtime.spaces();
    let links = api::links_of(spaces)?;
    let mut u = budget::Usage::default();
    let ledger = shared.children.as_deref().map(|c| &c.budget);
    for id in tree::subtree(&links, root) {
        u.spaces = u.spaces.saturating_add(1);
        if is_stopped(spaces, &id) {
            continue;
        }
        let (cpus, mem) = size_of(shared, &id);
        u.vcpus = u.vcpus.saturating_add(cpus);
        u.memory_mb = u.memory_mb.saturating_add(mem);
    }
    if let Some(l) = ledger {
        (u.usd_per_hour, u.usd_spent) = l.spend(root, unix_now());
    }
    Ok(u)
}

/// Whether the Space `id` is stopped, holding no vCPUs and no memory. A
/// suspended one keeps its memory, so it is not.
fn is_stopped(spaces: &cua_spaces::Spaces, id: &str) -> bool {
    spaces.power_of(id).1 == cua_sandbox_core::PowerState::Stopped.as_str()
}

/// The vCPUs and memory (MiB) the child `id` holds while it is on: what it
/// was made with, else its recorded size.
fn size_of(shared: &Shared, id: &str) -> (u32, u64) {
    match shared.children.as_deref().and_then(|c| c.budget.cost(id)) {
        Some(c) => (c.vcpus, c.memory_mb),
        None => local_size(shared, id),
    }
}

/// Reserves what turning on `space` takes from `root`'s tree: the size of
/// each stopped Space among it and its children, which start with it.
/// `None` when none of them is stopped.
pub(crate) fn admit_start(
    shared: &Arc<Shared>,
    root: &str,
    space: &str,
) -> Result<Option<Held>, tonic::Status> {
    let spaces = shared.runtime.spaces();
    let links = api::links_of(spaces).map_err(api::records_unread)?;
    let mut ask = budget::Ask::default();
    let mut any = false;
    for id in tree::subtree(&links, space)
        .into_iter()
        .chain([space.to_owned()])
        .filter(|id| is_stopped(spaces, id))
    {
        any = true;
        let (cpus, mem) = size_of(shared, &id);
        ask.vcpus = ask.vcpus.saturating_add(cpus);
        ask.memory_mb = ask.memory_mb.saturating_add(mem);
    }
    any.then(|| admit(shared, root, ask)).transpose()
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Records what a new child of `root`'s tree was made with (its size and
/// cost per hour), so its tree's use and spend count it.
pub(crate) fn record_cost(shared: &Shared, root: &str, child: &str, ask: budget::Ask) {
    if let Some(c) = shared.children.as_deref() {
        c.budget.record(root, child, &ask, unix_now());
    }
}

/// A local Space's vCPUs and memory (MiB) as recorded, else the create
/// defaults (2, 4096).
pub(crate) fn local_size(shared: &Shared, id: &str) -> (u32, u64) {
    let recorded = id.strip_prefix("local:").and_then(|name| {
        let cua_sandbox_core::SandboxState::Local(l) =
            shared.runtime.sandboxes().state().load(name)?
        else {
            return None;
        };
        Some((l.cpu_count, l.memory_mb))
    });
    let (cpus, mem) = recorded.unwrap_or((None, None));
    (cpus.unwrap_or(2), mem.unwrap_or(4096))
}

/// Reserves `ask` in `root`'s tree, or says plainly why it does not fit.
pub(crate) fn admit(
    shared: &Arc<Shared>,
    root: &str,
    ask: budget::Ask,
) -> Result<Held, tonic::Status> {
    let Some(c) = shared.children.as_deref() else {
        return Ok(Held {
            shared: shared.clone(),
            ticket: None,
        });
    };
    let limits = c.budget.budget(root).effective();
    let used = || {
        tree_usage(shared, root).map_err(|e| {
            tracing::warn!(%root, error = %e, "refused a child: what its tree uses could not be read");
            budget::Refusal(
                "what this tree uses could not be read on this computer, so no child is made; \
                 try again, and tell the owner if it stays"
                    .into(),
            )
        })
    };
    let ticket = c
        .budget
        .reserve(root, &limits, used, ask)
        .map_err(|r| tonic::Status::resource_exhausted(r.0))?;
    Ok(Held {
        shared: shared.clone(),
        ticket: Some(ticket),
    })
}

/// The orphans of this computer as the reaper judges them now (without
/// changing what it remembers).
pub(crate) fn orphans(shared: &Shared) -> Vec<cua_proto::daemon::v1::Orphan> {
    use reaper::Verdict;
    let Some(seen) = bridge::seen(shared) else {
        return Vec::new();
    };
    let mut memory = reaper::Memory::load(shared.runtime.spaces().home_dir());
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let parents: std::collections::BTreeMap<String, String> = seen
        .iter()
        .filter_map(|s| Some((s.id.clone(), s.parent.clone()?)))
        .collect();
    reaper::judge(&seen, &mut memory, now)
        .into_iter()
        .filter_map(|(space, v)| {
            let parent = parents.get(&space).cloned().unwrap_or_default();
            let (state, why, ends_in_secs) = match v {
                Verdict::Keep => return None,
                Verdict::Waiting { left } => (
                    "ending",
                    format!("its parent {parent} is gone; it ends after the grace period"),
                    i64::try_from(left).unwrap_or(i64::MAX),
                ),
                Verdict::End { why } => ("ending", why, 0),
                Verdict::Orphan { why } => ("listed", why, 0),
            };
            Some(cua_proto::daemon::v1::Orphan {
                space,
                parent,
                state: state.into(),
                why,
                ends_in_secs,
            })
        })
        .collect()
}

impl Shared {
    /// The capability authority, when child Spaces are available.
    pub(crate) fn spawn_authority(&self) -> Option<&capability::Authority> {
        self.children.as_deref().map(|c| &c.authority)
    }
}

/// The bearer of a request (`authorization: Bearer <capability>`).
fn bearer<B>(req: &Request<B>) -> Option<String> {
    req.headers()
        .get(http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(|v| v.trim().to_owned())
}

fn unauthenticated(grpc: bool, message: &str) -> Response {
    if grpc {
        let status = tonic::Status::unauthenticated(message);
        return status.into_http::<AxumBody>();
    }
    (http::StatusCode::UNAUTHORIZED, message.to_owned()).into_response()
}

/// The app one Space's channel serves.
pub(crate) fn channel_app(shared: Arc<Shared>, space: String) -> axum::Router {
    use cua_proto::daemon::v1::{
        daemon_service_server::DaemonServiceServer, space_service_server::SpaceServiceServer,
    };
    let scoped = api::Scoped {
        shared: shared.clone(),
        space: space.clone(),
    };
    let limit = cua_spacesd_client::MAX_MESSAGE_BYTES;
    let grpc = tonic::service::Routes::new(
        SpaceServiceServer::new(scoped.clone())
            .max_decoding_message_size(limit)
            .max_encoding_message_size(limit),
    )
    .add_service(DaemonServiceServer::new(scoped.clone()))
    // Public TCP shares of the Space's own tree (an experiment of its own,
    // checked by the share hub).
    .add_service(
        cua_proto::daemon::v1::share_service_server::ShareServiceServer::new(scoped.clone()),
    )
    .into_axum_router();
    let routes = axum::Router::new()
        .route(
            "/v1/spaces/{key}/env/{*rest}",
            axum::routing::any(child_env_passthrough),
        )
        .with_state(scoped)
        .merge(grpc);
    let check = move |mut req: Request<AxumBody>, next: axum::middleware::Next| {
        let shared = shared.clone();
        let space = space.clone();
        async move {
            let grpc = crate::passthrough::is_grpc(&req);
            // A caller header is never identity here: the channel is.
            crate::server::strip_forwarded_caller(req.headers_mut());
            let Some(authority) = shared.spawn_authority() else {
                return unauthenticated(grpc, "child Spaces are off on this computer");
            };
            let Some(token) = bearer(&req) else {
                return unauthenticated(grpc, capability::Refusal::Malformed.message());
            };
            match authority.verify(&token, &space) {
                Ok(claims) => {
                    let at = Origin(origin(&req));
                    req.extensions_mut().insert(claims);
                    req.extensions_mut().insert(Presented(token));
                    req.extensions_mut().insert(at);
                    next.run(req).await
                }
                Err(why) => {
                    tracing::warn!(space = %space, ?why, "spawn capability refused");
                    unauthenticated(grpc, why.message())
                }
            }
        }
    };
    routes.layer(axum::middleware::from_fn(check))
}

/// gRPC methods of a child's cua-spacesd its parent may not call: the
/// child's own spawn channel belongs to the host alone.
const CHILD_ENV_DENIED: &[&str] = &[
    "/cua.env.v1.TunnelService/StartSpawn",
    "/cua.env.v1.TunnelService/StopSpawn",
];

/// `/v1/spaces/<key>/env/<rest>` on a channel: the daemon's env
/// passthrough, for the caller's descendants only.
async fn child_env_passthrough(
    State(scoped): State<api::Scoped>,
    AxPath((key, rest)): AxPath<(String, String)>,
    req: Request<AxumBody>,
) -> Response {
    let (req, ws) = match crate::passthrough::split_upgrade(req).await {
        Ok(v) => v,
        Err(r) => return *r,
    };
    let grpc = ws.is_none() && crate::passthrough::is_grpc(&req);
    let refuse = |status: tonic::Status| -> Response {
        if grpc {
            status.into_http::<AxumBody>()
        } else {
            (http::StatusCode::NOT_FOUND, status.message().to_owned()).into_response()
        }
    };
    let id = match crate::passthrough::space_from_key(&key) {
        Ok(id) => id,
        Err(_) => return refuse(api::not_found(&key)),
    };
    let child = match scoped.resolve(&id) {
        Ok(c) if c.id == id => c,
        Ok(_) | Err(_) => return refuse(api::not_found(&id)),
    };
    let path = format!("/{}", rest.trim_start_matches('/'));
    if CHILD_ENV_DENIED.contains(&path.as_str()) || path == cua_proto::metadata::SPAWN_WS_PATH {
        return refuse(tonic::Status::permission_denied(
            "a child's spawn channel belongs to its host",
        ));
    }
    let space = match scoped.shared.runtime.spaces().space(&child.id).await {
        Ok(s) => s,
        Err(e) => return crate::passthrough::error_response(e.into(), grpc),
    };
    let headers = if ws.is_some() {
        match space.websocket_headers().await {
            Ok(h) => h,
            Err(e) => return crate::passthrough::error_response(e.into(), false),
        }
    } else {
        vec![]
    };
    let env = match space.spacesd() {
        Ok(env) => env,
        Err(e) => return crate::passthrough::error_response(e.into(), grpc),
    };
    crate::passthrough::forward(env, headers, req, ws).await
}

/// Serves `app` on one relayed stream (HTTP/1.1 or h2c).
pub(crate) async fn serve_stream<T>(app: axum::Router, io: T)
where
    T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    use hyper_util::{
        rt::{TokioExecutor, TokioIo},
        server::conn::auto::Builder,
        service::TowerToHyperService,
    };
    let svc = TowerToHyperService::new(app);
    let mut builder = Builder::new(TokioExecutor::new());
    builder
        .http2()
        .initial_stream_window_size(cua_spacesd_client::transport::STREAM_WINDOW)
        .initial_connection_window_size(cua_spacesd_client::transport::CONNECTION_WINDOW)
        .max_frame_size(cua_spacesd_client::transport::MAX_FRAME);
    let _ = builder
        .serve_connection_with_upgrades(TokioIo::new(io), svc)
        .await;
}
