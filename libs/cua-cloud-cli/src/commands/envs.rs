// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Environment lifecycle commands: `create`, `ls`, `fork`, `snapshot`, and `rm`.

use std::io::{self, Write};
use std::sync::Arc;

use futures_util::stream::{self, StreamExt};
use serde_json::{Value, json};
use tokio::sync::Semaphore;

use crate::cli::{CreateArgs, ForkArgs, LsArgs, RmArgs, SnapshotArgs};
use crate::client::{
    CloudClient, CommitRequest, CreateEnvRequest, Env, ForkEnvsRequest, ForkEnvsResponse,
    ForkTemplate, SnapshotRequest, SseEvent, validate_idempotency_key,
};
use crate::commands::{RuntimeContext, format_envs_table, is_stdin_tty, print_json, print_ndjson};
use crate::error::{CliError, Result, exit_code};

pub const DEFAULT_IMAGE: &str = "macos-tahoe-desktop";
const MAX_FORK_COUNT: u32 = 64;
const MAX_PUBLISH_PORTS: usize = 16;
const RESERVED_VIEWER_PORT: u16 = 8006;
const RM_CONCURRENCY: usize = 8;

pub async fn run_create(ctx: &RuntimeContext, args: &CreateArgs) -> Result<i32> {
    if args.count == 0 || args.count > MAX_FORK_COUNT {
        return Err(CliError::InvalidArg(format!(
            "--count must be between 1 and {MAX_FORK_COUNT}"
        )));
    }
    if args.stream && args.idempotency_key.is_some() {
        return Err(CliError::InvalidArg(
            "--idempotency-key cannot be combined with --stream; use JSON mode for idempotent requests"
                .to_string(),
        ));
    }
    if let Some(key) = &args.idempotency_key {
        validate_idempotency_key(key)?;
    }
    validate_ports(&args.ports, args.network.as_deref())?;
    let cpus_milli = parse_cpus_milli(args.cpus)?;
    let image = args
        .image
        .clone()
        .unwrap_or_else(|| DEFAULT_IMAGE.to_string());

    if args.count == 1 {
        if args.stream {
            return Err(CliError::InvalidArg(
                "--stream is only valid when --count > 1".to_string(),
            ));
        }
        if args.name_prefix.is_some() {
            return Err(CliError::InvalidArg(
                "--name-prefix is only valid when --count > 1; use --name instead".to_string(),
            ));
        }
        let req = CreateEnvRequest {
            image,
            name: args.name.clone(),
            display: args.display.clone(),
            size: args.size.clone(),
            desktop_profile: args.desktop_profile.clone(),
            viewer: args.viewer.clone(),
            network: args.network.clone(),
            publish_ports: args.ports.clone(),
            disk_gb: args.disk_gb,
            cpus_milli,
            memory_mb: args.memory,
        };
        let client = ctx.client().await?;
        let env = client
            .create_env(&req, args.idempotency_key.as_deref())
            .await?;
        emit_single_env(ctx, &env)?;
        return Ok(exit_code::OK);
    }

    if args.name.is_some() {
        return Err(CliError::InvalidArg(
            "--name is only valid when --count is 1; use --name-prefix instead".to_string(),
        ));
    }
    let template = ForkTemplate {
        display: args.display.clone(),
        size: args.size.clone(),
        desktop_profile: args.desktop_profile.clone(),
        viewer: args.viewer.clone(),
        network: args.network.clone(),
        publish_ports: args.ports.clone(),
        disk_gb: args.disk_gb,
        cpus_milli,
        memory_mb: args.memory,
    };
    let req = ForkEnvsRequest {
        image,
        count: args.count,
        name_prefix: args.name_prefix.clone(),
        template: if template.is_empty() {
            None
        } else {
            Some(template)
        },
        all_or_nothing: args.all_or_nothing,
    };
    execute_fork(ctx, &req, args.stream, args.idempotency_key.as_deref()).await
}

pub async fn run_fork(ctx: &RuntimeContext, args: &ForkArgs) -> Result<i32> {
    if args.count == 0 || args.count > MAX_FORK_COUNT {
        return Err(CliError::InvalidArg(format!(
            "--count must be between 1 and {MAX_FORK_COUNT}"
        )));
    }
    if let Some(key) = &args.idempotency_key {
        validate_idempotency_key(key)?;
    }
    let template = ForkTemplate {
        display: args.display.clone(),
        size: args.size.clone(),
        desktop_profile: args.desktop_profile.clone(),
        viewer: args.viewer.clone(),
        network: args.network.clone(),
        ..Default::default()
    };
    let req = ForkEnvsRequest {
        image: args.image.clone(),
        count: args.count,
        name_prefix: args.name_prefix.clone(),
        template: if template.is_empty() {
            None
        } else {
            Some(template)
        },
        all_or_nothing: args.all_or_nothing,
    };
    execute_fork(ctx, &req, args.stream, args.idempotency_key.as_deref()).await
}

async fn execute_fork(
    ctx: &RuntimeContext,
    req: &ForkEnvsRequest,
    stream_sse: bool,
    idempotency_key: Option<&str>,
) -> Result<i32> {
    if stream_sse && idempotency_key.is_some() {
        return Err(CliError::InvalidArg(
            "--idempotency-key cannot be combined with --stream; use JSON mode for idempotent forks"
                .to_string(),
        ));
    }
    let client = ctx.client().await?;
    if stream_sse {
        let mut had_error = false;
        let json_mode = ctx.global.json;
        let quiet = ctx.global.quiet;
        client
            .fork_envs_stream(req, |ev| {
                if handle_fork_sse_event(&ev, json_mode, quiet)? {
                    had_error = true;
                }
                Ok(())
            })
            .await?;
        return Ok(if had_error {
            exit_code::FAILURE
        } else {
            exit_code::OK
        });
    }

    let resp = client.fork_envs(req, idempotency_key).await?;
    emit_fork_response(ctx, &resp)?;
    Ok(if resp.errors.is_empty() {
        exit_code::OK
    } else {
        exit_code::FAILURE
    })
}

fn handle_fork_sse_event(ev: &SseEvent, json_mode: bool, quiet: bool) -> Result<bool> {
    let kind = ev.event.as_deref().unwrap_or("message");
    if json_mode {
        let parsed: Value =
            serde_json::from_str(&ev.data).unwrap_or(Value::String(ev.data.clone()));
        print_ndjson(&json!({ "event": kind, "data": parsed }))?;
        return Ok(kind == "error");
    }
    match kind {
        "env" => {
            if let Ok(env) = serde_json::from_str::<Env>(&ev.data) {
                if quiet {
                    println!("{}", env.env_id);
                } else {
                    println!("{}\t{}\t{}", env.env_id, env.name, env.status);
                }
            } else {
                println!("{}", ev.data);
            }
            Ok(false)
        }
        "error" => {
            eprintln!("error: {}", ev.data);
            Ok(true)
        }
        _ => Ok(false),
    }
}

pub async fn run_ls(ctx: &RuntimeContext, args: &LsArgs) -> Result<i32> {
    let client = ctx.client().await?;
    let envs = client.list_envs(args.display.as_deref()).await?;
    if ctx.global.json {
        print_json(&envs)?;
    } else if ctx.global.quiet {
        for env in &envs {
            println!("{}", env.env_id);
        }
    } else {
        println!("{}", format_envs_table(&envs));
    }
    Ok(exit_code::OK)
}

pub async fn run_snapshot(ctx: &RuntimeContext, args: &SnapshotArgs) -> Result<i32> {
    if let Some(key) = &args.idempotency_key {
        validate_idempotency_key(key)?;
    }
    if args.commit && args.prewarm.is_some() {
        return Err(CliError::InvalidArg(
            "--prewarm is only valid for snapshots, not --commit".to_string(),
        ));
    }
    let client = ctx.client().await?;
    let resp = if args.commit {
        client
            .commit(
                &args.env,
                &CommitRequest {
                    image: args.name.clone(),
                },
                args.idempotency_key.as_deref(),
            )
            .await?
    } else {
        client
            .snapshot(
                &args.env,
                &SnapshotRequest {
                    name: args.name.clone(),
                    prewarm: args.prewarm,
                },
                args.idempotency_key.as_deref(),
            )
            .await?
    };

    if ctx.global.json {
        print_json(&resp)?;
    } else {
        let handle = resp
            .image
            .as_str()
            .or_else(|| resp.image.get("handle").and_then(Value::as_str))
            .unwrap_or(&args.name);
        if ctx.global.quiet {
            println!("{handle}");
        } else if args.commit {
            println!("Committed image: {handle}");
        } else {
            println!("Created snapshot: {handle}");
        }
    }
    Ok(exit_code::OK)
}

pub async fn run_rm(ctx: &RuntimeContext, args: &RmArgs) -> Result<i32> {
    if !args.all && args.envs.is_empty() {
        return Err(CliError::InvalidArg(
            "specify one or more environments to delete, or pass --all".to_string(),
        ));
    }
    if args.all && !args.envs.is_empty() {
        return Err(CliError::InvalidArg(
            "cannot combine --all with explicit environment arguments".to_string(),
        ));
    }

    let client = Arc::new(ctx.client().await?);
    let targets: Vec<String> = if args.all {
        let envs = client.list_envs(None).await?;
        if envs.is_empty() {
            if ctx.global.json {
                print_json(&Vec::<Value>::new())?;
            } else if !ctx.global.quiet {
                println!("No dedicated macOS environments to delete.");
            }
            return Ok(exit_code::OK);
        }
        if !args.yes {
            if !is_stdin_tty() {
                return Err(CliError::InvalidArg(
                    "--all requires confirmation; re-run with --yes in non-interactive shells"
                        .to_string(),
                ));
            }
            eprint!(
                "Delete {} dedicated macOS environment(s)? [y/N]: ",
                envs.len()
            );
            let _ = io::stderr().flush();
            let mut answer = String::new();
            io::stdin()
                .read_line(&mut answer)
                .map_err(|e| CliError::General(format!("failed to read confirmation: {e}")))?;
            let normalized = answer.trim().to_ascii_lowercase();
            if normalized != "y" && normalized != "yes" {
                eprintln!("Aborted.");
                return Ok(exit_code::FAILURE);
            }
        }
        envs.into_iter().map(|e| e.env_id).collect()
    } else {
        args.envs.clone()
    };

    let outcomes = delete_concurrently(client, targets, RM_CONCURRENCY).await;
    let mut deleted = Vec::new();
    let mut failures = Vec::new();
    let mut first_exit = exit_code::OK;

    for (target, res) in outcomes {
        match res {
            Ok(resp) => deleted.push(resp),
            Err(err) => {
                if first_exit == exit_code::OK {
                    first_exit = err.exit_code();
                }
                failures.push((target, err));
            }
        }
    }

    if ctx.global.json {
        print_json(&deleted)?;
        for (target, err) in &failures {
            eprintln!(
                "{}",
                serde_json::to_string(&json!({
                    "target": target,
                    "error": { "message": err.to_string(), "exit_code": err.exit_code() }
                }))
                .unwrap_or_default()
            );
        }
    } else {
        for item in &deleted {
            if ctx.global.quiet {
                println!("{}", item.env_id);
            } else {
                println!("{}\t{}", item.env_id, item.status);
            }
        }
        for (target, err) in &failures {
            eprintln!("error deleting {target}: {err}");
        }
    }

    Ok(first_exit)
}

async fn delete_concurrently(
    client: Arc<CloudClient>,
    targets: Vec<String>,
    concurrency: usize,
) -> Vec<(String, Result<crate::client::DeleteEnvResponse>)> {
    let sem = Arc::new(Semaphore::new(concurrency.max(1)));
    stream::iter(targets.into_iter().map(|target| {
        let client = Arc::clone(&client);
        let sem = Arc::clone(&sem);
        async move {
            let _permit = sem.acquire_owned().await.expect("semaphore open");
            let res = client.delete_env(&target).await;
            (target, res)
        }
    }))
    .buffer_unordered(concurrency.max(1))
    .collect()
    .await
}

fn emit_single_env(ctx: &RuntimeContext, env: &Env) -> Result<()> {
    if ctx.global.json {
        print_json(env)
    } else if ctx.global.quiet {
        println!("{}", env.env_id);
        Ok(())
    } else {
        println!("{}", format_envs_table(std::slice::from_ref(env)));
        Ok(())
    }
}

fn emit_fork_response(ctx: &RuntimeContext, resp: &ForkEnvsResponse) -> Result<()> {
    if ctx.global.json {
        print_json(resp)?;
        return Ok(());
    }
    if ctx.global.quiet {
        for env in &resp.envs {
            println!("{}", env.env_id);
        }
    } else if !resp.envs.is_empty() {
        println!("{}", format_envs_table(&resp.envs));
    }
    for err in &resp.errors {
        let label = err
            .name
            .as_deref()
            .map(str::to_string)
            .or_else(|| err.index.map(|i| format!("#{i}")))
            .unwrap_or_else(|| "item".to_string());
        eprintln!("error ({label}): {}", err.message);
    }
    Ok(())
}

fn validate_ports(ports: &[u16], network: Option<&str>) -> Result<()> {
    if ports.is_empty() {
        return Ok(());
    }
    if ports.len() > MAX_PUBLISH_PORTS {
        return Err(CliError::InvalidArg(format!(
            "at most {MAX_PUBLISH_PORTS} ports may be published"
        )));
    }
    if network == Some("none") {
        return Err(CliError::InvalidArg(
            "publishing ports requires --network bridge".to_string(),
        ));
    }
    for &p in ports {
        if p == 0 {
            return Err(CliError::InvalidArg("port 0 is invalid".to_string()));
        }
        if p == RESERVED_VIEWER_PORT {
            return Err(CliError::InvalidArg(
                "port 8006 is reserved for the desktop viewer; omit it from -p".to_string(),
            ));
        }
    }
    Ok(())
}

fn parse_cpus_milli(cpus: Option<f64>) -> Result<Option<u32>> {
    let Some(v) = cpus else {
        return Ok(None);
    };
    if !v.is_finite() || v <= 0.0 || v > 256.0 {
        return Err(CliError::InvalidArg(
            "--cpus must be a positive finite number (at most 256)".to_string(),
        ));
    }
    Ok(Some((v * 1000.0).round() as u32))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn port_validation_rules() {
        assert!(validate_ports(&[], None).is_ok());
        assert!(validate_ports(&[8080, 3000], Some("bridge")).is_ok());
        assert!(validate_ports(&[8006], Some("bridge")).is_err());
        assert!(validate_ports(&[0], None).is_err());
        assert!(validate_ports(&[8080], Some("none")).is_err());
        let too_many: Vec<u16> = (1..=17).collect();
        assert!(validate_ports(&too_many, None).is_err());
    }

    #[test]
    fn cpu_milli_conversion() {
        assert_eq!(parse_cpus_milli(None).unwrap(), None);
        assert_eq!(parse_cpus_milli(Some(4.0)).unwrap(), Some(4000));
        assert_eq!(parse_cpus_milli(Some(2.5)).unwrap(), Some(2500));
        assert!(parse_cpus_milli(Some(0.0)).is_err());
        assert!(parse_cpus_milli(Some(-1.0)).is_err());
        assert!(parse_cpus_milli(Some(f64::NAN)).is_err());
    }
}
