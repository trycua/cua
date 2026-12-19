// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Implementations of the 10 built-in `cua` commands.

pub mod attach;
pub mod envs;
pub mod login;
pub mod mcp;
pub mod view;

use std::collections::BTreeMap;
use std::io::IsTerminal;

use serde::Serialize;

use crate::auth::{AuthEnv, resolve_bearer};
use crate::cli::GlobalArgs;
use crate::client::{CloudClient, Env};
use crate::config::{CloudConfig, default_cua_dir, is_staging, load_config, resolve_api_base};
use crate::credentials::CredentialStore;
use crate::error::{CliError, Result};

/// Resolved runtime context for a built-in command.
pub struct RuntimeContext {
    pub global: GlobalArgs,
    pub cfg: CloudConfig,
    pub staging: bool,
    pub store: CredentialStore,
    pub auth_env: AuthEnv,
}

impl RuntimeContext {
    pub fn load(global: GlobalArgs) -> Result<Self> {
        let cua_dir = default_cua_dir()?;
        let cfg = load_config(&cua_dir)?;
        let cua_env = std::env::var("CUA_ENV").ok();
        let staging = is_staging(global.staging, cua_env.as_deref(), &cfg);
        let store = CredentialStore::new(cua_dir, staging);
        let auth_env = AuthEnv::from_process();
        Ok(Self {
            global,
            cfg,
            staging,
            store,
            auth_env,
        })
    }

    pub fn effective_org(&self) -> Option<&str> {
        self.global
            .org
            .as_deref()
            .or(self.cfg.org.as_deref())
            .filter(|s| !s.trim().is_empty())
    }

    pub fn api_base(&self) -> Result<String> {
        resolve_api_base(
            self.global.api_base.as_deref(),
            self.effective_org(),
            self.staging,
        )
    }

    pub async fn client(&self) -> Result<CloudClient> {
        let base = self.api_base()?;
        let auth = resolve_bearer(&self.auth_env, &self.store, false).await?;
        CloudClient::new(base, auth.token)
    }
}

/// Parse repeated `KEY=VALUE` flags into a map.
pub fn parse_env_vars(items: &[String]) -> Result<BTreeMap<String, String>> {
    let mut map = BTreeMap::new();
    for item in items {
        let Some((k, v)) = item.split_once('=') else {
            return Err(CliError::InvalidArg(format!(
                "invalid --env value '{item}': expected KEY=VALUE"
            )));
        };
        if k.is_empty() {
            return Err(CliError::InvalidArg(format!(
                "invalid --env value '{item}': variable name cannot be empty"
            )));
        }
        map.insert(k.to_string(), v.to_string());
    }
    Ok(map)
}

/// Print a value as JSON to stdout.
pub fn print_json<T: Serialize>(value: &T) -> Result<()> {
    let text = serde_json::to_string_pretty(value)
        .map_err(|e| CliError::General(format!("failed to encode JSON output: {e}")))?;
    println!("{text}");
    Ok(())
}

/// Print a compact single-line NDJSON record to stdout.
pub fn print_ndjson<T: Serialize>(value: &T) -> Result<()> {
    let text = serde_json::to_string(value)
        .map_err(|e| CliError::General(format!("failed to encode JSON line: {e}")))?;
    println!("{text}");
    Ok(())
}

/// Format a table of environments (`ID`, `NAME`, `STATUS`, `DISPLAY`, `IMAGE`, `SIZE`, `CREATED`).
pub fn format_envs_table(envs: &[Env]) -> String {
    let headers = [
        "ID", "NAME", "STATUS", "DISPLAY", "IMAGE", "SIZE", "CREATED",
    ];
    let mut widths = headers.map(str::len);
    let rows: Vec<[&str; 7]> = envs
        .iter()
        .map(|e| {
            [
                e.env_id.as_str(),
                if e.name.is_empty() {
                    "-"
                } else {
                    e.name.as_str()
                },
                if e.status.is_empty() {
                    "-"
                } else {
                    e.status.as_str()
                },
                if e.display.is_empty() {
                    "-"
                } else {
                    e.display.as_str()
                },
                if e.image.is_empty() {
                    "-"
                } else {
                    e.image.as_str()
                },
                if e.size.is_empty() {
                    "-"
                } else {
                    e.size.as_str()
                },
                if e.created_at.is_empty() {
                    "-"
                } else {
                    e.created_at.as_str()
                },
            ]
        })
        .collect();
    for row in &rows {
        for (i, cell) in row.iter().enumerate() {
            widths[i] = widths[i].max(cell.len());
        }
    }
    let mut out = String::new();
    for (i, h) in headers.iter().enumerate() {
        if i > 0 {
            out.push_str("  ");
        }
        if i + 1 == headers.len() {
            out.push_str(h);
        } else {
            out.push_str(&format!("{h:<width$}", width = widths[i]));
        }
    }
    for row in &rows {
        out.push('\n');
        for (i, cell) in row.iter().enumerate() {
            if i > 0 {
                out.push_str("  ");
            }
            if i + 1 == row.len() {
                out.push_str(cell);
            } else {
                out.push_str(&format!("{cell:<width$}", width = widths[i]));
            }
        }
    }
    out
}

pub fn is_stdin_tty() -> bool {
    std::io::stdin().is_terminal()
}

pub fn is_stdout_tty() -> bool {
    std::io::stdout().is_terminal()
}
