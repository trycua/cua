//! One handler per contract tool.

use super::ToolOutcome;
use crate::error::{Error, Result};
use crate::{Space, SpaceCreate, SpaceCreated, Spaces};
use cua_spaces_contract::inputs as i;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
#[cfg(feature = "spaces-files")]
use std::path::PathBuf;
use std::pin::Pin;
use std::time::Duration;

/// The most Spaces one `create_space` call makes.
const MAX_CREATE_COUNT: u32 = 8;
/// How long a tool that takes an app name waits for that app's window: `launch_app` answers when
/// the process starts, a moment before its window exists.
#[cfg(feature = "spaces-stream")]
const APP_WINDOW_WAIT: std::time::Duration = std::time::Duration::from_secs(10);

pub(super) fn args<T: DeserializeOwned>(tool: &str, value: Value) -> Result<T> {
    let value = if value.is_null() { json!({}) } else { value };
    serde_json::from_value(value)
        .map_err(|e| Error::invalid(format!("{tool}: {e} (see the tool's inputSchema)")))
}

#[cfg(feature = "spaces-files")]
fn expand_host_path(path: &str) -> PathBuf {
    if let Some(rest) = path.strip_prefix("~/")
        && let Some(home) = std::env::var_os("HOME")
    {
        return PathBuf::from(home).join(rest);
    }
    PathBuf::from(path)
}

/// Checks the contract's `requires` for `tool` against the Space. Wildcard
/// entries (`teleport.*`) and `stream_endpoint` (display vs window) are
/// checked by the primitive itself, which knows the concrete feature.
fn gate(tool: &str, space: &Space) -> Result<()> {
    if tool == "stream_endpoint" {
        return Ok(());
    }
    let Some(spec) = cua_spaces_contract::tool(tool) else {
        return Ok(());
    };
    for feature in spec.requires.iter().filter(|f| !f.ends_with(".*")) {
        space.require(feature)?;
    }
    Ok(())
}

tokio::task_local! {
    /// The Space [`call_on`] pinned for this call.
    static PINNED: Space;
}

async fn space_for(spaces: &Spaces, tool: &str, id: &str) -> Result<Space> {
    let space = match PINNED.try_with(Space::clone) {
        Ok(pinned) => pinned,
        Err(_) => spaces.space(id).await?,
    };
    gate(tool, &space)?;
    Ok(space)
}

#[allow(dead_code)] // used only when an optional module is compiled out
fn unavailable(feature: &str) -> Error {
    Error::host(
        "feature",
        format!("this build of cua-spaces has no `{feature}` module"),
    )
}

pub(super) async fn call(
    spaces: &Spaces,
    tool: &str,
    arguments: Value,
    broker: Option<&std::sync::Arc<dyn crate::teleport_broker::SessionBroker>>,
) -> ToolOutcome {
    // A former tool name (`drive_ls`) runs as the tool it now is.
    let tool = cua_spaces_contract::canonical(tool);
    let space = arguments
        .get("space")
        .and_then(Value::as_str)
        .map(str::to_owned);
    match dispatch(spaces, tool, arguments, broker).await {
        Ok(outcome) => outcome,
        Err(e) => {
            // A call cut because the Space's mesh connection went away
            // says why, not just "broken pipe".
            let e = match &space {
                Some(space) => {
                    let e = spaces.explain_mesh_cut(space, e).await;
                    // The connection itself failed: the next call dials
                    // again rather than reuse it (its cua-spacesd may have
                    // restarted, and nothing resets a connection over the
                    // mesh).
                    if matches!(e, Error::Env(cua_spacesd_client::Error::Transport(_)))
                        && let Ok(id) = spaces.resolve(space)
                    {
                        spaces.forget_stale_connection(&id.to_string()).await;
                    }
                    e
                }
                None => e,
            };
            tracing::debug!(tool, error = %e, "tool failed");
            ToolOutcome::error(&e)
        }
    }
}

pub(super) async fn call_on(space: &Space, tool: &str, mut arguments: Value) -> ToolOutcome {
    if !super::SPACE_SCOPED_TOOLS.contains(&tool) {
        return ToolOutcome::error(&Error::invalid(format!(
            "{tool} is not a Space-scoped tool"
        )));
    }
    if arguments.is_null() {
        arguments = json!({});
    }
    if let Some(o) = arguments.as_object_mut() {
        o.insert("space".into(), json!(space.id().to_string()));
    }
    // A registry-less runtime: pinned calls never read or write the registry.
    let scratch = Spaces::builder()
        .home(std::env::temp_dir().join("cua-spaces-call-on"))
        .build();
    PINNED
        .scope(space.clone(), call(&scratch, tool, arguments, None))
        .await
}

/// One `phase` vocabulary for every provider (the client's `SpaceState`):
/// `ready` once the Space answered its handshake (direct, relay) or its
/// instance runs (local); `starting` while an instance is provisioning.
pub const PHASE_READY: &str = "ready";
/// See [`PHASE_READY`].
pub const PHASE_STARTING: &str = "starting";
/// A relay machine the relay cannot reach now (its `status`): a machine
/// that is off or stopped sharing, or a Space that is gone and left its
/// record (`relay_unregister_space` removes it).
pub const PHASE_OFFLINE: &str = "offline";

async fn dispatch(
    spaces: &Spaces,
    tool: &str,
    mut a: Value,
    broker: Option<&std::sync::Arc<dyn crate::teleport_broker::SessionBroker>>,
) -> Result<ToolOutcome> {
    // A thread or agent member call for a Space whose thread lives on
    // another machine (one that provides it) runs there, as this device's
    // signed-in account. Only this machine's own user is forwarded: a
    // caller someone else's machine vouched for never is.
    if crate::thread_route::routed(tool, &a)
        && PINNED.try_with(|_| ()).is_err()
        && matches!(
            crate::extension::Caller::current(),
            crate::extension::Caller::Owner
        )
        && let Some(space) = a.get("space").and_then(Value::as_str).map(str::to_owned)
    {
        match spaces.thread_home(&space).await? {
            crate::thread_route::ThreadHome::Owner {
                host,
                space,
                granted,
            } => {
                return spaces
                    .call_thread_owner(&host, &space, tool, granted, a)
                    .await;
            }
            crate::thread_route::ThreadHome::Here(Some(here)) => a["space"] = json!(here),
            crate::thread_route::ThreadHome::Here(None) => {}
        }
    }
    // Tools a registered extension serves (teleport, the Cua Volume,
    // persistent agents): see `crate::extension`.
    if let Some(ext) = spaces.extension_for(tool) {
        let pinned = PINNED.try_with(Space::clone).ok();
        return ext
            .call_tool(crate::extension::ToolCall {
                spaces,
                tool,
                args: if a.is_null() { json!({}) } else { a },
                broker,
                pinned: pinned.as_ref(),
                caller: crate::extension::Caller::current(),
            })
            .await;
    }
    if let Some(what) = extension_capability(tool) {
        return Err(Error::needs_cua_spaces(what));
    }
    run_tool(spaces, tool, a).await
}

/// One tool's call, on the heap.
type ToolFuture<'a> = Pin<Box<dyn Future<Output = Result<ToolOutcome>> + Send + 'a>>;

/// Builds a tool's future on the heap, in a frame that is gone before the
/// future is first polled. An unoptimized `async fn` gives every `.await` its
/// own stack slots, so awaiting each tool from one function took the sum of
/// all of them (over 800 KiB) whichever one ran, and every caller carried
/// that state in its own frame too.
#[inline(never)]
fn boxed<'a, F>(call: impl FnOnce() -> F) -> ToolFuture<'a>
where
    F: Future<Output = Result<ToolOutcome>> + Send + 'a,
{
    Box::pin(call())
}

/// The tools this crate serves itself.
fn run_tool<'a>(spaces: &'a Spaces, tool: &'a str, a: Value) -> ToolFuture<'a> {
    match tool {
        // --- lifecycle ------------------------------------------------------
        "add_space" => boxed(move || async move {
            let a: i::AddSpace = args(tool, a)?;
            let info = spaces
                .add_with_service(&a.url, a.token, a.name, a.service)
                .await?;
            Ok(ToolOutcome::json(&with(
                &info,
                json!({"phase": PHASE_READY}),
            )))
        }),
        "remove_space" => boxed(move || async move {
            let a: i::RemoveSpace = args(tool, a)?;
            let info = spaces.remove(&a.space).await?;
            Ok(ToolOutcome::json(&json!({"removed": info})))
        }),
        "list_spaces" => boxed(move || async move {
            let filter: i::ListSpaces = args(tool, a)?;
            let want = filter.labels.unwrap_or_default();
            // `phase` is the state at the last handshake: a registered Space
            // answered GetCapabilities when it was added.
            // Includes the signed-in account's relay machines (refreshed).
            // A host added by its direct address, and a Space on a host,
            // say how they are reached (`via`).
            let direct_hosts: Vec<String> = spaces
                .registry()
                .direct_hosts()
                .unwrap_or_default()
                .into_iter()
                .map(|h| h.space)
                .collect();
            let default = spaces.default_space_id().await;
            let rows: Vec<Value> = spaces
                .list_all()
                .await?
                .iter()
                .filter(|info| want.iter().all(|(k, v)| info.labels.get(k) == Some(v)))
                .map(|info| {
                    // A relay machine the relay cannot reach is not ready (a
                    // Space that is gone left its record; a host is off or
                    // stopped sharing).
                    let phase = if !info.status.is_empty() {
                        PHASE_OFFLINE
                    } else {
                        PHASE_READY
                    };
                    with(
                        info,
                        row_extra(info, &direct_hosts, phase, default.as_deref()),
                    )
                })
                .collect();
            Ok(ToolOutcome::json(&rows))
        }),
        "create_space" => boxed(move || async move {
            let a: i::CreateSpace = args(tool, a)?;
            let place = |e: cua_sandbox_core::placement::PlacementError| {
                Error::Sandbox(cua_sandbox_core::Error::InvalidPlacement(e))
            };
            // A plain word that names no location is one of the user's
            // machines ("mac-mini" is "host:mac-mini").
            let on =
                a.on.as_deref()
                    .map(str::trim)
                    .filter(|o| !o.is_empty())
                    .map(cua_sandbox_core::placement::On::parse_or_host)
                    .transpose()
                    .map_err(place)?;
            let kind = cua_sandbox_core::placement::Kind::parse(
                a.kind.map(|k| k.as_str()).unwrap_or("auto"),
            )
            .map_err(place)?;
            let runtime =
                cua_sandbox_core::placement::Runtime::parse(a.runtime.as_deref().unwrap_or(""))
                    .map_err(place)?;
            let keep_files = cua_sandbox_core::parse_files(a.files.as_deref().unwrap_or(""))
                .map_err(Error::invalid)?;
            let count = a.count.unwrap_or(1);
            if !(1..=MAX_CREATE_COUNT).contains(&count) {
                return Err(Error::invalid(format!(
                    "count {count}: create 1 to {MAX_CREATE_COUNT} Spaces at a time"
                )));
            }
            // The network: tightening only (anything opening more than
            // Internet only is the user's to choose).
            let network_settings = match (&a.network, &a.allow, &a.deny) {
                (None, None, None) => None,
                _ => {
                    let s = crate::network::parse_network(
                        a.network.as_deref().unwrap_or("internet"),
                        a.allow.as_deref().unwrap_or_default(),
                        a.deny.as_deref().unwrap_or_default(),
                    )?;
                    crate::network::refuse_widening_by_agent(&s, None)?;
                    Some(s)
                }
            };
            let one = |name: Option<String>| SpaceCreate {
                network_settings: network_settings.clone(),
                parent: a.parent.clone(),
                image: a.image.clone(),
                on: on.clone(),
                kind,
                runtime: runtime.clone(),
                keep_files,
                name,
                cpus: a.cpus,
                memory_mb: a.memory_mb,
                timeout: a.timeout.map(Duration::from_secs),
                wait: a.wait,
                reuse: a.reuse.unwrap_or(false),
                spacesd: a.workload.spacesd,
                command: a.workload.command.clone(),
                env: a.workload.env.clone().unwrap_or_default(),
                services: a.workload.services.clone().unwrap_or_default(),
                durable: a.durable.unwrap_or(false),
                instance_type: a.instance_type.clone(),
                region: a.region.clone(),
                labels: a.labels.clone().unwrap_or_default(),
                ..Default::default()
            };
            let row = |created: SpaceCreated| match created {
                SpaceCreated::Ready { info, reused } => {
                    let mut extra = row_extra(&info, &[], PHASE_READY, None);
                    extra["reused"] = json!(reused);
                    with(&info, extra)
                }
                SpaceCreated::Starting(p) => json!({
                    "id": p.id,
                    "provider": p.id.split_once(':').map_or("", |(l, _)| l),
                    "phase": PHASE_STARTING,
                }),
            };
            if count == 1 {
                return Ok(ToolOutcome::json(&row(spaces
                    .create(one(a.name.clone()))
                    .await?)));
            }
            // Several at once, concurrently: a host reserves capacity per
            // Space, so a limit fails only the ones past it.
            let names: Vec<Option<String>> = (1..=count)
                .map(|n| {
                    a.name.as_ref().map(|base| {
                        if n == 1 {
                            base.clone()
                        } else {
                            format!("{base}-{n}")
                        }
                    })
                })
                .collect();
            let results =
                futures_util::future::join_all(names.into_iter().map(|n| spaces.create(one(n))))
                    .await;
            let mut rows = Vec::new();
            let mut first_error = None;
            for r in results {
                match r {
                    Ok(c) => rows.push(row(c)),
                    Err(e) => {
                        rows.push(json!({"error": {"kind": e.tag(), "message": e.to_string()}}));
                        first_error.get_or_insert(e);
                    }
                }
            }
            if rows.iter().all(|r| r.get("error").is_some()) {
                return Err(first_error.expect("an error"));
            }
            Ok(ToolOutcome::json(&rows))
        }),
        "delete_space" => boxed(move || async move {
            let a: i::SpaceOnly = args(tool, a)?;
            Ok(ToolOutcome::text(spaces.delete(&a.space).await?))
        }),
        "network_show" => boxed(move || async move {
            let a: i::SpaceOnly = args(tool, a)?;
            Ok(ToolOutcome::json(&spaces.network_info(&a.space).await?))
        }),
        "network_log" => boxed(move || async move {
            let a: i::SpaceOnly = args(tool, a)?;
            Ok(ToolOutcome::json(&spaces.network_events(&a.space).await?))
        }),
        "network_set" => boxed(move || network_set(spaces, tool, a)),
        "stop_space" => boxed(move || async move {
            let a: i::StopSpace = args(tool, a)?;
            if a.suspend.unwrap_or(false) {
                Ok(ToolOutcome::json(&spaces.suspend(&a.space).await?))
            } else {
                Ok(ToolOutcome::json(&spaces.stop(&a.space).await?))
            }
        }),
        "resize_space" => boxed(move || async move {
            let a: i::ResizeSpace = args(tool, a)?;
            Ok(ToolOutcome::json(
                &spaces
                    .resize(&a.space, a.cpus, a.memory_mb, a.disk_gb)
                    .await?,
            ))
        }),
        "start_space" => boxed(move || async move {
            let a: i::SpaceOnly = args(tool, a)?;
            Ok(ToolOutcome::json(&spaces.start(&a.space).await?))
        }),
        // --- your cloud (the sandbox layer's cloud manager) ---------------
        "cloud_status" => boxed(move || async move {
            let a: i::CloudStatus = args(tool, a)?;
            let c = spaces.sandboxes().clouds()?;
            Ok(json_of(&c.status(a.provider.as_deref()).await?))
        }),
        "cloud_test" => boxed(move || async move {
            let a: i::CloudTest = args(tool, a)?;
            let c = spaces.sandboxes().clouds()?;
            Ok(json_of(&c.test(&cloud_target(a.target)).await?))
        }),
        "cloud_connect" => boxed(move || async move {
            let a: i::CloudConnect = args(tool, a)?;
            let c = spaces.sandboxes().clouds()?;
            let req = cua_sandbox_core::byoc::ConnectRequest {
                target: cloud_target(a.target),
                make_default: a.make_default.unwrap_or(false),
                ttl_hours: a.ttl_hours,
                auth: a.auth,
                budget_usd_month: a.budget_usd_month,
                max_size: a.max_size,
                account_id: a.account_id,
                role_arn: a.role_arn,
                project_number: a.project_number,
                service_account: a.service_account,
                subscription_id: a.subscription_id,
                tenant_id: a.tenant_id,
                client_id: a.client_id,
                resource_group: a.resource_group,
                check: a.check.unwrap_or(false),
                // The caller's word, else the agent this daemon runs for.
                agent: a
                    .agent
                    .filter(|x| !x.trim().is_empty())
                    .or_else(cua_sandbox_core::byoc::cua_agent),
            };
            Ok(json_of(&c.connect_with(&req).await?))
        }),
        "cloud_approve" => boxed(move || async move {
            let a: i::CloudApprove = args(tool, a)?;
            let c = spaces.sandboxes().clouds()?;
            Ok(json_of(
                &c.approve(&a.provider, a.deny.unwrap_or(false)).await?,
            ))
        }),
        "cloud_disconnect" => boxed(move || async move {
            let a: i::CloudDisconnect = args(tool, a)?;
            let c = spaces.sandboxes().clouds()?;
            Ok(json_of(
                &c.disconnect(&a.provider, a.delete.unwrap_or(false)).await?,
            ))
        }),
        // --- the elastic pool --------------------------------------------
        "cloud_plan" => boxed(move || async move {
            let a: i::CloudPlan = args(tool, a)?;
            let caller = match a.caller.as_deref().map(str::trim) {
                None | Some("") => {
                    if a.count.unwrap_or(1) > 1 {
                        cua_cluster::elastic::detect::Caller::Batch
                    } else {
                        cua_cluster::elastic::detect::Caller::Interactive
                    }
                }
                Some("interactive") => cua_cluster::elastic::detect::Caller::Interactive,
                Some("batch") => cua_cluster::elastic::detect::Caller::Batch,
                Some("compat") => cua_cluster::elastic::detect::Caller::Compat,
                Some("persistent_agent") => cua_cluster::elastic::detect::Caller::PersistentAgent,
                Some(o) => {
                    return Err(Error::invalid(format!(
                        "caller {o:?}: interactive, batch, compat or persistent_agent"
                    )));
                }
            };
            let req = crate::elastic::ElasticRequest {
                image: a.image.clone().unwrap_or_default(),
                kind: a.kind.clone().unwrap_or_default(),
                cpus: a.cpus,
                memory_mb: a.memory_mb,
                count: a.count.unwrap_or(1).clamp(1, 4096),
                whole: a.together.unwrap_or(false),
                caller,
                duration_secs: a.duration_secs,
                profile: String::new(),
                pins: cua_cluster::elastic::Pins {
                    provider: a.provider.clone().filter(|p| !p.trim().is_empty()),
                    region: a.region.clone().filter(|p| !p.trim().is_empty()),
                    type_name: a.instance_type.clone().filter(|p| !p.trim().is_empty()),
                    new_hosts: a.hosts,
                    no_scale: a.no_scale.unwrap_or(false),
                    devices_only: a.devices_only.unwrap_or(false),
                },
                pin_host: String::new(),
                arch: String::new(),
                clouds_only: false,
            };
            let mut plan = spaces.elastic_plan(std::slice::from_ref(&req)).await?;
            if let Some(cap) = a.max_usd_per_hour {
                if !(cap >= 0.0 && cap.is_finite()) {
                    return Err(Error::invalid("max_usd_per_hour is 0 or more"));
                }
                // The budget's cap is the user's: a plan's own only lowers it.
                let budget = spaces.elastic_policy().max_usd_per_hour;
                plan.pool.constraints.max_usd_per_hour = Some(cap.min(budget));
                plan.plan = cua_cluster::elastic::solve(
                    &plan.groups,
                    &plan.pool.hosts,
                    &plan.pool.offers,
                    &plan.pool.constraints,
                );
            }
            let mut v = serde_json::to_value(&plan).unwrap_or(Value::Null);
            if a.apply.unwrap_or(false) {
                let added = spaces.elastic_apply(&plan.plan).await?;
                v["added"] = json!(added.into_iter().flatten().collect::<Vec<_>>());
            }
            Ok(ToolOutcome::json(&v))
        }),
        "cloud_hosts" => boxed(move || async move {
            let _: i::CloudHosts = args(tool, a)?;
            let c = spaces.sandboxes().clouds()?;
            Ok(json_of(&c.hosts().await?))
        }),
        "cloud_add_host" => boxed(move || async move {
            let a: i::CloudAddHost = args(tool, a)?;
            let n = a.count.unwrap_or(1);
            if !(1..=10).contains(&n) {
                return Err(Error::invalid("count is 1 to 10"));
            }
            let ttl = a.ttl_hours.unwrap_or(24);
            if !(1..=168).contains(&ttl) {
                return Err(Error::invalid("ttl_hours is 1 to 168"));
            }
            let c = spaces.sandboxes().clouds()?;
            let mut out = Vec::new();
            for _ in 0..n {
                let h = c
                    .add_host(&cua_sandbox_core::byoc::AddHost {
                        provider: a.provider.trim().to_ascii_lowercase(),
                        type_name: a.instance_type.trim().to_string(),
                        region: a.region.clone().unwrap_or_default(),
                        name: String::new(),
                        pinned: true,
                        ttl_secs: u64::from(ttl) * 3600,
                        prepull: vec![],
                    })
                    .await?;
                crate::elastic::ledger_append(
                    spaces.home_dir(),
                    &crate::elastic::LedgerLine {
                        at: h.started,
                        event: "add".into(),
                        host: h.name.clone(),
                        provider: h.provider.clone(),
                        type_name: h.type_name.clone(),
                        region: h.region.clone(),
                        usd_per_hour: h.usd_per_hour,
                        billing_step_secs: h.billing_step_secs,
                        billing_min_secs: h.billing_min_secs,
                        reason: "added by hand".into(),
                        count: 0,
                    },
                );
                out.push(h);
            }
            Ok(json_of(&out))
        }),
        "cloud_remove_host" => boxed(move || async move {
            let a: i::CloudRemoveHost = args(tool, a)?;
            let c = spaces.sandboxes().clouds()?;
            let (mut removed, mut failed) = (Vec::new(), Vec::new());
            let before = c.hosts().await.unwrap_or_default();
            for name in &a.names {
                match c.remove_host(name).await {
                    Ok(()) => {
                        for h in before.iter().filter(|h| &h.name == name) {
                            spaces.forget_routing_host(&h.machine).await;
                        }
                        crate::elastic::ledger_append(
                            spaces.home_dir(),
                            &crate::elastic::LedgerLine {
                                at: std::time::SystemTime::now()
                                    .duration_since(std::time::UNIX_EPOCH)
                                    .map(|d| d.as_secs())
                                    .unwrap_or(0),
                                event: "remove".into(),
                                host: name.clone(),
                                reason: "removed by hand".into(),
                                ..Default::default()
                            },
                        );
                        removed.push(name.clone());
                    }
                    Err(e) => failed.push(json!({"name": name, "error": e.to_string()})),
                }
            }
            Ok(ToolOutcome::json(
                &json!({"removed": removed, "failed": failed}),
            ))
        }),
        "cloud_budget" => boxed(move || async move {
            // It once set the caps too. A call that still asks for that is
            // refused, never answered as if it had been a read.
            if a.as_object()
                .is_some_and(|o| o.values().any(|v| !v.is_null()))
            {
                return Err(Error::extension(
                    "permission_denied",
                    "cloud_budget only reads the budget: ask the user to change it with \
                     `cua cloud budget` in their own terminal",
                ));
            }
            let _: i::CloudBudget = args(tool, a)?;
            budget_view(spaces).await
        }),
        "cloud_budget_set" => boxed(move || async move {
            refuse_budget_change_by_caller()?;
            let a: i::CloudBudgetSet = args(tool, a)?;
            let mut p = spaces.elastic_policy();
            if let Some(v) = a.max_usd_per_hour {
                if !(v >= 0.0 && v.is_finite()) {
                    return Err(Error::invalid("max_usd_per_hour is 0 or more"));
                }
                p.max_usd_per_hour = v;
                p.budget_set = true;
            }
            if let Some(v) = a.monthly_usd {
                if !(v >= 0.0 && v.is_finite()) {
                    return Err(Error::invalid("monthly_usd is 0 or more"));
                }
                p.monthly_usd = v;
                p.budget_set = true;
            }
            if let Some(v) = a.autoscale {
                p.autoscale = v;
            }
            if let Some(v) = a.max_new_hosts {
                p.max_new_hosts = v.min(100);
            }
            if let Some(v) = a.warm {
                p.warm = v;
            }
            if let Some(v) = a.allow_metal {
                p.allow_metal = v;
            }
            spaces.set_elastic_policy(&p)?;
            budget_view(spaces).await
        }),
        "prewarm" => boxed(move || async move {
            let a: i::Prewarm = args(tool, a)?;
            let p = spaces
                .prewarm(crate::prewarm::PrewarmRequest {
                    image: a.image,
                    count: a.count.unwrap_or(1),
                    on: a.on,
                    kind: a.kind,
                    cpus: a.cpus,
                    memory_mb: a.memory_mb,
                    ttl_secs: a.ttl_secs,
                    instance_type: a.instance_type,
                    region: a.region,
                })
                .await?;
            Ok(json_of(&p))
        }),
        "prewarm_list" => boxed(move || async move {
            let _: i::PrewarmList = args(tool, a)?;
            Ok(json_of(&spaces.prewarms().await?))
        }),
        "prewarm_remove" => boxed(move || async move {
            let a: i::PrewarmRemove = args(tool, a)?;
            let removed = spaces.remove_prewarm(&a.id).await?;
            Ok(json_of(&serde_json::json!({ "removed": removed })))
        }),
        "cloud_reconcile" => boxed(move || async move {
            let _: i::CloudReconcile = args(tool, a)?;
            let d = spaces.elastic_reconcile().await?;
            Ok(json_of(&d))
        }),
        "cloud_sweep" => boxed(move || async move {
            let a: i::CloudSweep = args(tool, a)?;
            let c = spaces.sandboxes().clouds()?;
            Ok(json_of(
                &c.sweep(
                    a.provider.as_deref(),
                    a.dry_run.unwrap_or(true),
                    a.all.unwrap_or(false),
                )
                .await?,
            ))
        }),
        "cloud_audit" => boxed(move || async move {
            let a: i::CloudAudit = args(tool, a)?;
            let c = spaces.sandboxes().clouds()?;
            let limit = a.limit.unwrap_or(50).clamp(1, 1000) as usize;
            Ok(json_of(&c.audit_for(a.provider.as_deref(), limit).await?))
        }),
        "cloud_cost" => boxed(move || async move {
            let a: i::CloudCost = args(tool, a)?;
            let c = spaces.sandboxes().clouds()?;
            Ok(json_of(
                &c.cost(
                    a.provider.as_deref(),
                    a.by.as_deref().unwrap_or("space"),
                    a.since.as_deref(),
                )
                .await?,
            ))
        }),
        // --- execution --------------------------------------------------------
        "space_bash" => boxed(move || async move {
            let a: i::SpaceBash = args(tool, a)?;
            let s = space_for(spaces, tool, &a.space).await?;
            let t = Duration::from_secs(a.timeout.unwrap_or(60).clamp(1, 24 * 3600));
            Ok(ToolOutcome::text(s.bash(&a.command, t).await?.render()))
        }),
        "space_service" => boxed(move || async move {
            let a: i::SpaceService = args(tool, a)?;
            let s = space_for(spaces, tool, &a.space).await?;
            Ok(ToolOutcome::json(&space_service(&s, a).await?))
        }),
        "space_job" => boxed(move || async move {
            let a: i::SpaceJob = args(tool, a)?;
            let s = space_for(spaces, tool, &a.space).await?;
            let mut out = s.job(&a).await?;
            if a.action == "start" && a.notify.unwrap_or(false) {
                out["notify"] = crate::space_jobs::watch(spaces, &s, &out, &a).await;
            }
            Ok(json_of(&out))
        }),
        "space_write" => boxed(move || async move {
            let a: i::SpaceWrite = args(tool, a)?;
            let s = space_for(spaces, tool, &a.space).await?;
            let r = s.write(&a.path, a.content.into_bytes()).await?;
            Ok(ToolOutcome::text(format!(
                "wrote {} ({} bytes, sha256 {} verified in Space)",
                r.path, r.bytes, r.sha256
            )))
        }),
        #[cfg(feature = "spaces-files")]
        "upload" => boxed(move || async move {
            let a: i::Upload = args(tool, a)?;
            let s = space_for(spaces, tool, &a.space).await?;
            Ok(ToolOutcome::json(
                &s.upload(&expand_host_path(&a.path), a.dest.as_deref())
                    .await?,
            ))
        }),
        #[cfg(feature = "spaces-files")]
        "send_file" => boxed(move || async move {
            let a: i::SendFile = args(tool, a)?;
            let s = space_for(spaces, tool, &a.space).await?;
            let needs_home = a
                .target_directory
                .as_deref()
                .is_some_and(|t| t.starts_with('/'));
            let home = if needs_home {
                s.home().await.ok()
            } else {
                None
            };
            let subdir =
                crate::files::downloads_subdir(a.target_directory.as_deref(), home.as_deref())?;
            let report = s
                .send_file(
                    &expand_host_path(&a.path),
                    crate::files::SendFileOptions {
                        subdir,
                        respect_ignore_files: a.respect_ignorefiles.unwrap_or(true),
                        ..Default::default()
                    },
                )
                .await?;
            Ok(ToolOutcome::json(&report))
        }),
        #[cfg(feature = "spaces-files")]
        "download" => boxed(move || async move {
            let a: i::Download = args(tool, a)?;
            let s = space_for(spaces, tool, &a.space).await?;
            let dest = a
                .dest
                .map(|d| expand_host_path(&d))
                .unwrap_or_else(|| spaces.download_dir().to_path_buf());
            Ok(ToolOutcome::json(&s.download(&a.path, &dest).await?))
        }),
        #[cfg(not(feature = "spaces-files"))]
        "upload" | "send_file" | "download" => {
            boxed(move || async move { Err(unavailable("spaces-files")) })
        }
        // --- streams ----------------------------------------------------------
        #[cfg(feature = "spaces-stream")]
        "stream_endpoint" => boxed(move || tool_stream_endpoint(spaces, tool, a)),
        #[cfg(feature = "spaces-stream")]
        "list_space_windows" => boxed(move || tool_list_space_windows(spaces, tool, a)),
        #[cfg(feature = "spaces-stream")]
        "stream_space_window" => boxed(move || tool_stream_space_window(spaces, tool, a)),
        #[cfg(not(feature = "spaces-stream"))]
        "stream_endpoint" | "list_space_windows" | "stream_space_window" => {
            boxed(move || async move { Err(unavailable("spaces-stream")) })
        }
        "show_space_pip" | "hide_space_pip" | "open_space_viewer" => boxed(move || async move {
            let a: i::SpaceOnly = args(tool, a)?;
            let id = spaces.resolve(&a.space)?.to_string();
            let display = spaces.operator_display();
            match tool {
                "show_space_pip" => {
                    space_for(spaces, tool, &id).await?;
                    display.pin_pip(&id).await?;
                    Ok(ToolOutcome::text(format!(
                        "Pinned {id} as picture-in-picture on your desktop."
                    )))
                }
                "hide_space_pip" => {
                    display.unpin_pip(&id).await?;
                    Ok(ToolOutcome::text(format!(
                        "Unpinned {id} from your desktop."
                    )))
                }
                _ => {
                    space_for(spaces, tool, &id).await?;
                    display.open_viewer(&id).await?;
                    Ok(ToolOutcome::text(format!(
                        "Opened the {id} viewer on your desktop."
                    )))
                }
            }
        }),
        // --- services ---------------------------------------------------------
        "list_tools" => boxed(move || async move {
            let a: i::ListTools = args(tool, a)?;
            let s = space_for(spaces, tool, &a.space).await?;
            let route = s.resolve_service(a.service.as_deref())?;
            let (tools, contract) = s.list_tools(Some(route.name())).await?;
            let filter = a
                .name
                .as_deref()
                .map(str::to_lowercase)
                .filter(|f| !f.is_empty());
            let detailed: Vec<Value> = match &filter {
                Some(f) => tools
                    .iter()
                    .filter(|t| t.name.to_lowercase().contains(f))
                    .map(|t| json!({"name": t.name, "description": t.description, "inputSchema": t.input_schema}))
                    .collect(),
                None => tools
                    .iter()
                    .map(|t| {
                        let first: String = t.description.trim().lines().next().unwrap_or("").chars().take(140).collect();
                        json!({"name": t.name, "description": first})
                    })
                    .collect(),
            };
            let mut out = json!({
                "service": route.name(),
                "count": detailed.len(),
                "tools": detailed,
                "services": s.services(),
                "contract_version": contract,
            });
            if filter.is_none() {
                out["hint"] = json!(
                    "call list_tools again with name=<substring> for full input schemas of matching tools"
                );
            }
            Ok(ToolOutcome::json(&out))
        }),
        "call_tool" => boxed(move || async move {
            let a: i::CallTool = args(tool, a)?;
            let s = space_for(spaces, tool, &a.space).await?;
            let r = s
                .call_tool(
                    a.service.as_deref(),
                    &a.tool,
                    a.arguments.unwrap_or_default(),
                    None,
                )
                .await?;
            Ok(ToolOutcome {
                content: r.content,
                structured: r.structured.filter(|v| v.is_object()),
                is_error: r.is_error,
                meta: r.meta,
            })
        }),
        // --- agents -----------------------------------------------------------
        #[cfg(feature = "spaces-agents")]
        "agent_start" | "agent_message" | "agent_status" | "agent_events" | "agent_interrupt"
        | "agent_stop" | "agent_list" | "agent_sign_in" => boxed(move || agents(spaces, tool, a)),
        #[cfg(feature = "spaces-agents")]
        "agent_capabilities" => boxed(move || async move {
            let _: i::AgentCapabilities = args(tool, a)?;
            Ok(ToolOutcome::json(&crate::agents::capabilities()))
        }),
        #[cfg(not(feature = "spaces-agents"))]
        "agent_start" | "agent_message" | "agent_status" | "agent_events" | "agent_interrupt"
        | "agent_stop" | "agent_list" | "agent_capabilities" | "agent_sign_in" => {
            boxed(move || async move { Err(unavailable("spaces-agents")) })
        }
        // --- keyvault ---------------------------------------------------------
        "request_site_login" => boxed(move || async move {
            let a = crate::site_login::parse_args(a)?;
            space_for(spaces, tool, &a.space).await?;
            Ok(ToolOutcome::json(
                &crate::site_login::request_site_login(spaces, a, None).await?,
            ))
        }),
        // --- hotspot ----------------------------------------------------------
        #[cfg(feature = "spaces-hotspot")]
        "hotspot_start" => boxed(move || hotspot_start(spaces, tool, a)),
        #[cfg(feature = "spaces-hotspot")]
        "hotspot_stop" => boxed(move || async move {
            let a: i::HotspotTarget = args(tool, a)?;
            let stopped = spaces.hotspot_stop(a.space.as_deref()).await?;
            Ok(ToolOutcome::json(&json!({"stopped": stopped})))
        }),
        #[cfg(feature = "spaces-hotspot")]
        "hotspot_status" => boxed(move || async move {
            let a: i::HotspotTarget = args(tool, a)?;
            Ok(ToolOutcome::json(&json!({
                "hotspots": spaces.hotspot_statuses(a.space.as_deref()).await?
            })))
        }),
        #[cfg(not(feature = "spaces-hotspot"))]
        "hotspot_start" | "hotspot_stop" | "hotspot_status" => {
            boxed(move || async move { Err(unavailable("spaces-hotspot")) })
        }
        // --- sharing ----------------------------------------------------------
        #[cfg(feature = "spaces-agents")]
        "share_space" => boxed(move || async move {
            let a: i::ShareSpace = args(tool, a)?;
            let role = crate::share::ShareRole::parse(a.role.as_deref().unwrap_or("viewer"))?;
            let shares = spaces.share_space(&a.space, &a.who, role).await?;
            Ok(ToolOutcome::json(&shares))
        }),
        #[cfg(feature = "spaces-agents")]
        "unshare_space" => boxed(move || async move {
            let a: i::UnshareSpace = args(tool, a)?;
            let shares = spaces.unshare_space(&a.space, a.who.as_deref()).await?;
            Ok(ToolOutcome::json(&shares))
        }),
        #[cfg(feature = "spaces-agents")]
        "space_shares" => boxed(move || async move {
            let a: i::SpaceShares = args(tool, a)?;
            let shares = spaces.space_shares(&a.space).await?;
            let mut out = serde_json::to_value(&shares)?;
            if let Some(n) = a.audit.filter(|n| *n > 0) {
                out["audit"] =
                    serde_json::to_value(spaces.share_audit(Some(&shares.space), n as usize)?)?;
            }
            Ok(ToolOutcome::json(&out))
        }),
        #[cfg(feature = "spaces-agents")]
        "relay_register_space" => boxed(move || async move {
            let a: i::SpaceOnly = args(tool, a)?;
            Ok(ToolOutcome::json(&spaces.relay_register(&a.space).await?))
        }),
        #[cfg(feature = "spaces-agents")]
        "relay_unregister_space" => boxed(move || async move {
            let a: i::RelayUnregisterSpace = args(tool, a)?;
            let unregistered = spaces
                .remove_computer(&a.space, a.delete_spaces.unwrap_or(false))
                .await?;
            let space = spaces.resolve(&a.space)?.to_string();
            Ok(ToolOutcome::json(
                &json!({"space": space, "unregistered": unregistered}),
            ))
        }),
        #[cfg(not(feature = "spaces-agents"))]
        "share_space"
        | "unshare_space"
        | "space_shares"
        | "relay_register_space"
        | "relay_unregister_space" => {
            boxed(move || async move { Err(unavailable("spaces-agents")) })
        }
        other => boxed(move || async move { Err(Error::NotFound(format!("tool {other}"))) }),
    }
}

/// The pool's caps and what the clouds cost (`cloud_budget`).
async fn budget_view(spaces: &Spaces) -> Result<ToolOutcome> {
    let view = spaces.elastic_view().await?;
    Ok(ToolOutcome::json(&json!({
        "policy": spaces.elastic_policy(),
        "month_usd": view.month_usd,
        "running_usd_per_hour": view.constraints.running_usd_per_hour,
        "hosts": view.cloud.iter().filter(|h| h.state != "gone").count(),
    })))
}

/// Only this computer's user changes the caps: not another account through
/// the relay, not an agent through its bridge or member key, and not a Cua
/// agent this process runs for. A coding agent's marker (`CLAUDECODE`) is
/// read where the call starts (the SDK), not here: a daemon keeps the
/// environment of whoever started it first.
fn refuse_budget_change_by_caller() -> Result<()> {
    use crate::extension::Caller;
    let who = match Caller::current() {
        Caller::Owner => cua_sandbox_core::byoc::cua_agent(),
        Caller::Relay { account, .. } => Some(format!("account {account}")),
        Caller::Agent { name, .. } => Some(format!("agent {name}")),
        Caller::Member { handle, .. } => Some(format!("agent {handle}")),
    };
    crate::elastic::refuse_budget_change_by_agent(who.as_deref())
}

/// `phase`, and for a host added by its direct address or a Space on a
/// host, `via`: `direct` (its Tailscale or LAN address, no relay) or
/// `relay`.
async fn network_set(spaces: &Spaces, tool: &str, a: Value) -> Result<ToolOutcome> {
    let a: i::NetworkSet = args(tool, a)?;
    let current = spaces.network_info(&a.space).await?.settings;
    let mut s = crate::network::parse_network(
        &a.network,
        a.allow.as_deref().unwrap_or_default(),
        a.deny.as_deref().unwrap_or_default(),
    )?;
    // The exit: as asked, else the one it has.
    s = match a.via.as_deref() {
        Some(word) => crate::network::with_via(s, word)?,
        None => crate::network::with_via(
            s,
            &current
                .via
                .as_ref()
                .map(|v| v.as_word())
                .unwrap_or_default(),
        )?,
    };
    crate::network::refuse_widening_by_agent(&s, Some(&current))?;
    crate::network::refuse_exit_by_agent(&s, Some(&current))?;
    let tree = a.tree.unwrap_or(false);
    let applied = spaces.set_network(&a.space, &s, false, tree).await?;
    Ok(ToolOutcome::json(&json!({
        "applied": match applied {
            crate::network::Applied::Now => "now",
            crate::network::Applied::NextStart => "next_start",
        },
        "network": spaces.network_info(&a.space).await?,
    })))
}

#[cfg(feature = "spaces-hotspot")]
async fn hotspot_start(spaces: &Spaces, tool: &str, a: Value) -> Result<ToolOutcome> {
    let a: i::HotspotStart = args(tool, a)?;
    space_for(spaces, tool, &a.space).await?;
    crate::hotspot::require_confirmed(a.confirm)?;
    let secure = cua_vmm::network::Mode::from_env() == cua_vmm::network::Mode::Secure;
    let status = spaces
        .hotspot_start(
            &a.space,
            crate::hotspot::HotspotOptions {
                set_system_proxy: a.set_system_proxy.unwrap_or(!secure),
                bypass: a.bypass.unwrap_or_default(),
                ..Default::default()
            },
        )
        .await?;
    Ok(ToolOutcome::json(&status))
}

fn row_extra(
    info: &crate::SpaceInfo,
    direct_hosts: &[String],
    phase: &str,
    default: Option<&str>,
) -> Value {
    let mut extra = json!({
        "phase": phase,
        "clipboard": info.clipboard.as_str(),
        "parent": info.parent_space_id(),
        "default": default == Some(info.id.as_str()),
    });
    let via = if direct_hosts.contains(&info.id) || info.host.starts_with("direct:") {
        Some("direct")
    } else if !info.host.is_empty() {
        Some("relay")
    } else {
        None
    };
    if let Some(via) = via {
        extra["via"] = json!(via);
    }
    extra
}

fn with<T: serde::Serialize>(value: &T, extra: Value) -> Value {
    let mut v = serde_json::to_value(value).unwrap_or(Value::Null);
    if let (Some(o), Some(e)) = (v.as_object_mut(), extra.as_object()) {
        for (k, val) in e {
            o.insert(k.clone(), val.clone());
        }
    }
    v
}

fn json_of<T: serde::Serialize>(v: &T) -> ToolOutcome {
    ToolOutcome::json(&serde_json::to_value(v).unwrap_or(Value::Null))
}

/// A `cloud_*` target, trimmed.
fn cloud_target(t: i::CloudTarget) -> cua_sandbox_core::byoc::CloudTarget {
    let some = |s: Option<String>| s.filter(|v| !v.trim().is_empty());
    cua_sandbox_core::byoc::CloudTarget {
        provider: t.provider.trim().to_ascii_lowercase(),
        profile: some(t.profile),
        region: some(t.region),
        zone: some(t.zone),
        project: some(t.project),
        environment: some(t.environment),
        token: some(t.token),
    }
}

/// The capability a contract tool belongs to when an extension serves it
/// (so an MIT build names what is missing instead of "not found").
fn extension_capability(tool: &str) -> Option<&'static str> {
    use cua_spaces_contract::Category;
    match cua_spaces_contract::tool(tool)?.category {
        Category::Teleport => Some("teleport"),
        Category::Volume => Some("Cua Volume"),
        Category::PersistentAgents => Some("persistent agents"),
        Category::Thread => Some("the Space thread and agent members"),
        _ => None,
    }
}

#[cfg(feature = "spaces-agents")]
async fn agents(spaces: &Spaces, tool: &str, a: Value) -> Result<ToolOutcome> {
    use crate::agents as ag;
    let space_arg = a
        .get("space")
        .and_then(Value::as_str)
        .ok_or_else(|| Error::invalid(format!("{tool}: `space` is required")))?
        .to_string();
    let s = space_for(spaces, tool, &space_arg).await?;
    // Starting an agent or sending it a message is not safe to send twice,
    // so it is never sent down a dead connection: a cached one is checked
    // first (This Mac's cua-spacesd restarts when Set up shares its desktop,
    // and the first job right after waited out the keepalive and failed
    // with "http2 error (operation timed out)", CUA-3974). A Space pinned
    // by the caller stays the one it gave.
    let s = if matches!(tool, "agent_start" | "agent_message") && PINNED.try_with(|_| ()).is_err() {
        spaces.checked(s).await?
    } else {
        s
    };
    // `name`: an agent member of this Space in place of a run id.
    let mut a = a;
    if ag::MEMBER_RUN_TOOLS.contains(&tool) {
        let name = a.get("name").and_then(Value::as_str).map(str::to_owned);
        let run_id = a
            .get("run_id")
            .and_then(Value::as_str)
            .filter(|r| !r.is_empty())
            .map(str::to_owned);
        match (name, run_id) {
            (Some(_), Some(_)) => {
                return Err(Error::invalid(format!(
                    "{tool}: give `run_id` or `name`, not both"
                )));
            }
            (None, None) => {
                return Err(Error::invalid(format!(
                    "{tool}: `run_id` (or an agent member's `name`) is required"
                )));
            }
            (Some(name), None) => {
                let ext = spaces
                    .extension_for(ag::MEMBER_OP)
                    .ok_or_else(|| Error::needs_cua_spaces("agent members"))?;
                let mut op = a.clone();
                op["tool"] = json!(tool);
                op["space"] = json!(s.id().to_string());
                op["name"] = json!(name);
                let out = ext
                    .call_tool(crate::extension::ToolCall {
                        spaces,
                        tool: ag::MEMBER_OP,
                        args: op,
                        broker: None,
                        pinned: Some(&s),
                        caller: crate::extension::Caller::current(),
                    })
                    .await?;
                if tool == "agent_message" {
                    return Ok(out);
                }
                let v = crate::extension::outcome_json(out)?;
                a["run_id"] = v["run_id"].clone();
            }
            (None, Some(_)) => {}
        }
    }
    // Apps refresh the list on their own, so it opens no agent runner, which
    // runs commands in the Space.
    if tool == "agent_list" {
        let _: i::SpaceOnly = args(tool, a)?;
        let runs = s.agent_runs().await?;
        runs.iter().for_each(ag::telemetry::observe);
        let runs: Vec<Value> = runs.iter().map(list_row).collect();
        return Ok(ToolOutcome::json(
            &json!({"space": s.id().to_string(), "runs": runs}),
        ));
    }
    let agents = match s.agents().await {
        Ok(agents) => agents,
        Err(e) => {
            if tool == "agent_start" && a.get("home").is_none_or(Value::is_null) {
                let harness = a.get("agent").and_then(Value::as_str).unwrap_or_default();
                ag::telemetry::start_failed(harness, &s.id().to_string(), "spaces_tool", &e);
            }
            return Err(e);
        }
    };
    // Events without their raw ACP payload (the default for a model).
    let compact = |e: &ag::AgentEvent, raw: bool| {
        let mut v = serde_json::to_value(e).unwrap_or(Value::Null);
        if !raw && let Some(o) = v.as_object_mut() {
            o.remove("raw");
        }
        v
    };
    let tail_of = |evs: &[ag::AgentEvent], n: usize| -> String {
        let lines: Vec<String> = evs.iter().filter_map(ag::AgentEvent::render).collect();
        lines[lines.len().saturating_sub(n)..].join("\n")
    };
    let (s, agents) = (&s, &agents);
    let call = match tool {
        "agent_start" => boxed(move || async move {
            // `home`: a persistent agent's run (persistent agents ship with
            // Cua Spaces; `agent_start.home` is their extension's operation).
            if a.get("home").is_some_and(|h| !h.is_null()) {
                return match spaces.extension_for("agent_start.home") {
                    Some(ext) => {
                        ext.call_tool(crate::extension::ToolCall {
                            spaces,
                            tool: "agent_start.home",
                            args: a,
                            broker: None,
                            pinned: Some(s),
                            caller: crate::extension::Caller::current(),
                        })
                        .await
                    }
                    None => Err(Error::needs_cua_spaces("persistent agents")),
                };
            }
            let a: i::AgentStart = args(tool, a)?;
            // The caller's env, the env_from_host keys, and the keys saved
            // in Cua Spaces that this harness reads.
            let (opts, missing) = ag::start_options(&a)?;
            // An agent run may make child Spaces of its own Space: this
            // machine keeps the Space's spawn channel while that is on
            // (only for a Space this computer runs).
            let id = s.id().to_string();
            if id.starts_with("local:")
                && spaces.registry().get(&id).ok().flatten().is_some()
                && let Err(e) = spaces.set_children(&id, true)
            {
                tracing::warn!(space = %id, error = %e, "could not turn on child Spaces");
            }
            let started = agents.start(&a.agent, &a.prompt, opts).await;
            // The MCP `agent_start`, the SDKs' `Space.agent_start` and the
            // Spaces app all arrive here.
            let started = match started {
                Ok(started) => {
                    ag::telemetry::started(agents, &s.id().to_string(), "spaces_tool", &started);
                    started
                }
                Err(e) => {
                    // A missing credential names the env_from_host keys
                    // this server could not forward.
                    let e = match e {
                        cua_agents::Error::NoCredential(m) if !missing.is_empty() => {
                            Error::Agent(format!(
                                "{m}. Named in env_from_host but not set in this server's environment: {}",
                                missing.join(", ")
                            ))
                        }
                        e => Error::from(e),
                    };
                    ag::telemetry::start_failed(&a.agent, &s.id().to_string(), "spaces_tool", &e);
                    return Err(e);
                }
            };
            if a.show.unwrap_or(false) {
                show(s, &started.run_dir, &started.run_id).await;
            }
            // The daemon notifies the user once when the run or a turn of
            // it fails (persistent agents' runs have their own supervisor).
            if let Some(ext) = spaces.extension_for(ag::WATCH_OP) {
                let call = crate::extension::ToolCall {
                    spaces,
                    tool: ag::WATCH_OP,
                    args: json!({"space": s.id().to_string(), "run_id": started.run_id,
                                 "agent": started.harness}),
                    broker: None,
                    pinned: Some(s),
                    caller: crate::extension::Caller::current(),
                };
                if let Err(e) = ext.call_tool(call).await {
                    tracing::warn!(run = %started.run_id, error = %e, "agent run not watched");
                }
            }
            let mut notes = started.notes.clone();
            for m in missing {
                notes.push(format!(
                    "{m} is not set in this server's environment; not forwarded"
                ));
            }
            Ok(ToolOutcome::json(&json!({
                "run_id": started.run_id, "agent": started.harness, "space": s.id().to_string(),
                "process_tag": started.process_tag, "cwd": started.cwd, "notes": notes,
                "hint": "follow with agent_events(cursor) or agent_status; continue with agent_message; cancel a turn with agent_interrupt",
            })))
        }),
        "agent_message" => boxed(move || async move {
            let a: i::AgentMessage = args(tool, a)?;
            if a.force.unwrap_or(false) {
                agents.interrupt(&a.run_id).await?;
            }
            let steered = a.force.unwrap_or(false);
            let st = agents.send(&a.run_id, &a.text, vec![]).await?;
            Ok(ToolOutcome::json(&json!({
                "delivered": true, "run_id": a.run_id, "status": st.status, "phase": st.phase,
                // `queued` behind the running turn, `steered` (the running turn
                // was interrupted first) or `started` (a turn of its own).
                "mode": if steered { "steered" } else if st.phase == "working" { "queued" } else { "started" },
                "reason": if st.phase == "working" { "queued after the running turn" } else { "a new turn in the same session" },
            })))
        }),
        "agent_events" => boxed(move || async move {
            let a: i::AgentEvents = args(tool, a)?;
            let raw = a.raw.unwrap_or(false);
            let page = agents
                .events(
                    &a.run_id,
                    a.cursor.unwrap_or(0),
                    a.max.unwrap_or(100).clamp(1, 1000) as usize,
                )
                .await?;
            let st = agents.status(&a.run_id).await?;
            ag::telemetry::observe(&st);
            Ok(ToolOutcome::json(&json!({
                "run_id": a.run_id, "status": st.status, "phase": st.phase,
                "events": page.events.iter().map(|e| compact(e, raw)).collect::<Vec<_>>(),
                "cursor": page.cursor, "caught_up": page.caught_up,
            })))
        }),
        "agent_sign_in" => boxed(move || async move {
            let a: i::AgentSignIn = args(tool, a)?;
            let action = ag::remote_login::Action::parse(
                a.action.as_deref().unwrap_or("status"),
                a.code.clone(),
            )
            .ok_or_else(|| {
                Error::invalid("agent_sign_in: action is status, start, code (with code) or cancel")
            })?;
            let state = agents.sign_in(&a.agent, action, a.after_refusal).await?;
            let mut out = serde_json::to_value(&state)?;
            out["space"] = json!(s.id().to_string());
            out["agent"] = json!(a.agent);
            Ok(ToolOutcome::json(&out))
        }),
        "agent_status" => boxed(move || async move {
            let a: i::AgentStatus = args(tool, a)?;
            let st = agents.status(&a.run_id).await?;
            ag::telemetry::observe(&st);
            let result = agents.result(&a.run_id).await?;
            let tail = agents.events(&a.run_id, 0, 100_000).await?;
            Ok(ToolOutcome::json(&json!({
                "run_id": st.run_id, "agent": st.harness, "status": st.status, "phase": st.phase,
                "reason": st.reason, "turn": st.turn, "alive": st.alive,
                "accepts_message": st.accepts_message,
                "summary": st.meta.as_ref().map(|m| m.prompt.chars().take(100).collect::<String>()),
                "created_at": st.meta.as_ref().map(|m| m.created_at),
                "result": result,
                "output_tail": tail_of(&tail.events, a.tail.unwrap_or(40) as usize),
                "space": s.id().to_string(),
            })))
        }),
        "agent_interrupt" => boxed(move || async move {
            let a: i::AgentInterrupt = args(tool, a)?;
            let st = agents.interrupt(&a.run_id).await?;
            Ok(ToolOutcome::json(&json!({
                "run_id": a.run_id, "interrupted": st.alive == Some(true), "status": st.status,
            })))
        }),
        "agent_stop" => boxed(move || async move {
            let a: i::AgentStop = args(tool, a)?;
            ag::telemetry::before_stop(agents, &a.run_id).await;
            let st = agents.stop(&a.run_id).await?;
            ag::telemetry::stopped(&a.run_id);
            Ok(ToolOutcome::json(&json!({
                "run_id": a.run_id, "stopped": st.alive == Some(false), "alive": st.alive,
                "reason": match st.alive {
                    Some(false) => "the run's process is gone",
                    Some(true) => "the run is STILL RUNNING after the stop attempt",
                    None => "could not confirm: the liveness probe did not run",
                },
            })))
        }),
        _ => {
            boxed(
                move || async move { Err(Error::invalid(format!("{tool} is not an agent run tool"))) },
            )
        }
    };
    call.await
}

/// One `agent_list` row. It carries the same published `reason`, `alive`
/// and `accepts_message` as `agent_status`, so a roster built from one list
/// call never has to guess (or default) whether a follow-up would be taken.
#[cfg(feature = "spaces-agents")]
fn list_row(r: &crate::agents::RunInfo) -> Value {
    json!({"run_id": r.run_id, "agent": r.harness, "status": r.status,
        "phase": r.phase, "reason": r.reason, "turn": r.turn, "alive": r.alive,
        "accepts_message": r.accepts_message,
        "summary": r.meta.as_ref().map(|m| m.prompt.chars().take(100).collect::<String>()),
        "created_at": r.meta.as_ref().map(|m| m.created_at),
        "label": r.meta.as_ref().and_then(|m| m.label.clone())})
}

#[cfg(all(test, feature = "spaces-agents"))]
mod list_row_tests {
    use super::list_row;
    use crate::agents::{RunInfo, RunStatus};

    fn run(status: RunStatus, accepts_message: bool) -> RunInfo {
        RunInfo {
            run_id: "run-1".into(),
            harness: Some("goose".into()),
            status,
            phase: "waiting".into(),
            reason: "waiting for a follow-up".into(),
            turn: 1,
            session_id: None,
            stop_reason: None,
            error: None,
            alive: Some(true),
            accepts_message,
            meta: None,
        }
    }

    #[test]
    fn an_idle_row_publishes_that_it_accepts_a_message() {
        let row = list_row(&run(RunStatus::Idle, true));
        assert_eq!(row["status"], "idle");
        assert_eq!(row["accepts_message"], true);
        assert_eq!(row["reason"], "waiting for a follow-up");
        assert_eq!(row["alive"], true);
    }

    #[test]
    fn a_row_that_refuses_says_so_rather_than_omitting_it() {
        let row = list_row(&run(RunStatus::Failed, false));
        assert_eq!(row["accepts_message"], false);
    }
}

/// Best effort: a terminal on the Space's desktop following the run's
/// event log. Never fatal.
#[cfg(feature = "spaces-agents")]
async fn show(s: &crate::Space, run_dir: &str, run_id: &str) {
    use crate::agents::runs::TAG_PREFIX;
    let q = |x: &str| cua_agents::quote(x);
    let viewer = format!("tail -n +1 -f {}/events.jsonl", q(run_dir));
    let script = format!(
        "export DISPLAY=\"${{DISPLAY:-:1}}\"; command -v xterm >/dev/null 2>&1 && exec xterm -T {} -e sh -c {}",
        q(&format!("agent-{run_id}")),
        q(&viewer)
    );
    if let Ok(g) = s.spacesd()
        && let Ok(h) = g
            .spawn(
                cua_spacesd_client::Command::shell(script)
                    .tag(format!("{TAG_PREFIX}{run_id}/view")),
            )
            .await
    {
        h.detach();
    }
}

/// `space_service`.
async fn space_service(s: &crate::Space, a: i::SpaceService) -> Result<Value> {
    use crate::keep::{Probe, Restart, ServiceControl, ServiceDef};
    let name = || {
        a.name
            .clone()
            .filter(|n| !n.trim().is_empty())
            .ok_or_else(|| Error::InvalidArgument(format!("{} needs `name`", a.action)))
    };
    Ok(match a.action.as_str() {
        "add" => {
            let restart = match a.restart.as_deref() {
                None => Restart::Always,
                Some(r) => Restart::parse(r).ok_or_else(|| {
                    Error::InvalidArgument(format!(
                        "restart {r:?}: use always, on-failure or never"
                    ))
                })?,
            };
            let probe = (a.http.is_some() || a.tcp.is_some() || a.check.is_some()).then(|| Probe {
                http: a.http.clone(),
                tcp: a.tcp.clone(),
                command: a.check.clone(),
                ..Default::default()
            });
            let def = ServiceDef {
                name: name()?,
                command: a
                    .command
                    .clone()
                    .ok_or_else(|| Error::InvalidArgument("add needs `command`".into()))?,
                restart,
                probe,
                start_on_boot: a.start_on_boot.unwrap_or(true),
                ..Default::default()
            };
            serde_json::to_value(s.put_service(&def).await?).unwrap_or(Value::Null)
        }
        "list" => json!({ "services": s.kept_services().await? }),
        "start" => serde_json::to_value(s.control_service(&name()?, ServiceControl::Start).await?)
            .unwrap_or(Value::Null),
        "stop" => serde_json::to_value(s.control_service(&name()?, ServiceControl::Stop).await?)
            .unwrap_or(Value::Null),
        "restart" => {
            serde_json::to_value(s.control_service(&name()?, ServiceControl::Restart).await?)
                .unwrap_or(Value::Null)
        }
        "remove" => {
            let n = name()?;
            s.delete_service(&n).await?;
            json!({ "removed": n })
        }
        "logs" => json!({ "logs": s.service_logs(&name()?, a.tail_bytes.unwrap_or(0)).await? }),
        other => {
            return Err(Error::InvalidArgument(format!(
                "action {other:?}: use add, list, start, stop, restart, remove or logs"
            )));
        }
    })
}

/// Out of line (and boxed by the caller) so `dispatch`'s own future stays small: every tool arm that
/// lives in it adds to the stack a call needs, and a debug build of a test thread has 2 MiB.
#[cfg(feature = "spaces-stream")]
async fn tool_stream_endpoint(spaces: &Spaces, tool: &str, a: Value) -> Result<ToolOutcome> {
    use crate::stream::{StreamOptions, StreamTarget};
    let a: i::StreamEndpoint = args(tool, a)?;
    // A window another Space shows here: decided at open time, straight
    // from its origin when the viewer may reach it.
    if let Some(w) = a
        .window_id
        .as_deref()
        .filter(|w| crate::stream_registry::entry_of_window_id(w).is_some())
    {
        let opened = spaces
            .open_stream_entry(
                w,
                StreamOptions {
                    max_fps: a.max_fps.unwrap_or(0),
                    ticket_ttl: a.ticket_ttl.map(Duration::from_secs),
                    ..Default::default()
                },
            )
            .await?;
        return Ok(ToolOutcome::json(&json!({
            "route": opened.route,
            "origin_space": opened.entry.origin_space,
            "minted_by": opened.minted_by,
            "access": opened.access,
            "ticket": opened.ticket,
        })));
    }
    let s = space_for(spaces, tool, &a.space).await?;
    let target = match (a.window_id, a.app_name) {
        (Some(w), _) if !w.is_empty() => StreamTarget::Window(w),
        (_, Some(app)) if !app.is_empty() => {
            StreamTarget::Window(s.find_window_within(&app, APP_WINDOW_WAIT).await?.window_id)
        }
        _ => StreamTarget::Display(a.display),
    };
    let ticket = s
        .open_stream(
            target,
            StreamOptions {
                max_fps: a.max_fps.unwrap_or(0),
                ticket_ttl: a.ticket_ttl.map(Duration::from_secs),
                ..Default::default()
            },
        )
        .await?;
    Ok(ToolOutcome::json(&ticket))
}

/// Out of line (and boxed by the caller) so `dispatch`'s own future stays small: every tool arm that
/// lives in it adds to the stack a call needs, and a debug build of a test thread has 2 MiB.
#[cfg(feature = "spaces-stream")]
async fn tool_list_space_windows(spaces: &Spaces, tool: &str, a: Value) -> Result<ToolOutcome> {
    let a: i::ListSpaceWindows = args(tool, a)?;
    let s = space_for(spaces, tool, &a.space).await?;
    let mut windows = s.windows(a.app_name.as_deref()).await?;
    windows.extend(
        spaces
            .stream_windows(s.id().to_string().as_str())
            .await
            .into_iter()
            .filter(|w| {
                a.app_name
                    .as_deref()
                    .is_none_or(|n| w.app_name.to_lowercase().contains(&n.to_lowercase()))
            }),
    );
    Ok(ToolOutcome::json(&windows))
}

/// Out of line (and boxed by the caller) so `dispatch`'s own future stays small: every tool arm that
/// lives in it adds to the stack a call needs, and a debug build of a test thread has 2 MiB.
#[cfg(feature = "spaces-stream")]
async fn tool_stream_space_window(spaces: &Spaces, tool: &str, a: Value) -> Result<ToolOutcome> {
    use crate::stream::{StreamOptions, StreamTarget};
    let a: i::StreamSpaceWindow = args(tool, a)?;
    let s = space_for(spaces, tool, &a.space).await?;
    let window = match (a.window_id.filter(|w| !w.is_empty()), a.app_name.as_deref()) {
        (Some(id), _) => s
            .windows(None)
            .await?
            .into_iter()
            .find(|w| w.window_id == id)
            .ok_or_else(|| Error::NotFound(format!("window {id} in {}", s.id())))?,
        (None, Some(app)) if !app.is_empty() => s.find_window_within(app, APP_WINDOW_WAIT).await?,
        _ => {
            return Err(Error::invalid(
                "stream_space_window needs a window_id or an app_name",
            ));
        }
    };
    // Into a Space: the explicit `into`, else the Space that made this
    // one. `desktop` (or no parent) is the operator's desktop.
    let into = match a.into.as_deref().map(str::trim).filter(|x| !x.is_empty()) {
        Some("desktop") => None,
        Some(x) => Some(x.to_string()),
        None => spaces
            .tree_link(&s.id().to_string())
            .ok()
            .and_then(|l| l.parent),
    };
    if let Some(parent) = into {
        let entry = spaces
            .register_stream(&parent, &s, &window, a.title.clone())
            .await?;
        let parent_name = spaces
            .find(&entry.parent)
            .await
            .map(|i| i.shown_name().to_string())
            .unwrap_or_else(|_| entry.parent.clone());
        return Ok(ToolOutcome::json(&json!({
            "shown": true,
            "message": format!(
                "Showing {} window ({}) of {} in {}'s Stream section.",
                if window.app_name.is_empty() { "a" } else { &window.app_name },
                window.window_id, entry.origin_name, parent_name
            ),
            "entry": entry.id,
            "window_id": crate::stream_registry::entry_window_id(&entry.id),
            "into": entry.parent,
            "origin_space": entry.origin_space,
            "origin_name": entry.origin_name,
            "app_name": entry.app_name,
            "title": entry.title,
        })));
    }
    let ticket = s
        .open_stream(
            StreamTarget::Window(window.window_id.clone()),
            StreamOptions {
                policy: Some(cua_spacesd_client::pb::SessionPolicy::BackgroundOnly),
                ticket_ttl: Some(Duration::from_secs(120)),
                ..Default::default()
            },
        )
        .await?;
    let label = if window.app_name.is_empty() {
        format!("window {}", window.window_id)
    } else {
        format!("{} window", window.app_name)
    };
    spaces
        .operator_display()
        .stream_window(crate::operator::WindowStreamRequest {
            space_id: s.id().to_string(),
            window_id: window.window_id.clone(),
            app_name: window.app_name.clone(),
            title: a.title.unwrap_or(window.title),
            media_url: ticket.ws_url,
            media_session_id: ticket.media_session_id,
        })
        .await?;
    Ok(ToolOutcome::text(format!(
        "Streaming {label} ({}) of {} to your desktop (bidirectional).",
        window.window_id,
        s.id()
    )))
}
