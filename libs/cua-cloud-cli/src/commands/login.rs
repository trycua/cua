// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! `cua login` implementation (OIDC PKCE `S256` loopback and RFC 8628 device flow).

use serde_json::json;

use crate::auth::{decode_jwt_claims, discover, login_device, login_pkce, oidc_http_client};
use crate::cli::LoginArgs;
use crate::commands::{RuntimeContext, is_stdin_tty, print_json};
use crate::config::{oidc_issuer, save_config, validate_org_alias};
use crate::credentials::StorageLocation;
use crate::error::{CliError, Result, exit_code};

pub async fn run(ctx: &RuntimeContext, args: &LoginArgs) -> Result<i32> {
    if args.logout {
        ctx.store.delete()?;
        if ctx.global.json {
            print_json(&json!({
                "logged_in": false,
                "environment": env_label(ctx.staging),
            }))?;
        } else if !ctx.global.quiet {
            println!("Signed out of Cua Cloud ({}).", env_label(ctx.staging));
        }
        return Ok(exit_code::OK);
    }

    if args.status {
        return run_status(ctx);
    }

    let requested_org = args
        .org
        .as_deref()
        .or(ctx.global.org.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if let Some(org) = requested_org {
        validate_org_alias(org)?;
    }

    let issuer = oidc_issuer(ctx.staging)?;
    let http = oidc_http_client()?;
    let discovery = discover(&http, &issuer).await?;

    let use_device = args.remote || !is_stdin_tty();
    let mut session = if use_device {
        login_device(&http, &discovery).await?
    } else {
        login_pkce(&http, &discovery, !args.no_browser).await?
    };

    let claims = decode_jwt_claims(&session.access_token);
    let selected_org = pick_org(requested_org, &claims.organizations, ctx.cfg.org.as_deref())?;
    session.org = selected_org.clone();

    let location = ctx.store.save(&session)?;
    let mut new_cfg = ctx.cfg.clone();
    if let Some(org) = &selected_org {
        new_cfg.org = Some(org.clone());
    }
    if ctx.staging {
        new_cfg.env = Some("staging".to_string());
    }
    save_config(ctx.store.cua_dir(), &new_cfg)?;

    let storage_str = match location {
        StorageLocation::Keychain => "keychain",
        StorageLocation::File => "file",
    };

    if ctx.global.json {
        print_json(&json!({
            "logged_in": true,
            "environment": env_label(ctx.staging),
            "issuer": issuer,
            "org": selected_org,
            "organizations": claims.organizations,
            "subject": claims.sub,
            "username": claims.preferred_username,
            "storage": storage_str,
        }))?;
    } else if !ctx.global.quiet {
        let who = claims
            .preferred_username
            .as_deref()
            .or(claims.sub.as_deref())
            .unwrap_or("authenticated user");
        match &selected_org {
            Some(org) => println!(
                "Signed in as {who} (org: {org}, environment: {}, credentials: {storage_str}).",
                env_label(ctx.staging)
            ),
            None => println!(
                "Signed in as {who} (environment: {}, credentials: {storage_str}).",
                env_label(ctx.staging)
            ),
        }
        if claims.organizations.len() > 1 && requested_org.is_none() {
            eprintln!(
                "Available organizations: {}. Pass --org <alias> to switch.",
                claims.organizations.join(", ")
            );
        }
    }

    Ok(exit_code::OK)
}

fn run_status(ctx: &RuntimeContext) -> Result<i32> {
    let env_name = env_label(ctx.staging);
    if ctx.auth_env.token.is_some() {
        emit_status(
            ctx,
            true,
            "CUA_TOKEN",
            env_name,
            ctx.effective_org(),
            None,
            false,
        )?;
        return Ok(exit_code::OK);
    }
    if ctx.auth_env.api_key.is_some() {
        emit_status(
            ctx,
            true,
            "CUA_API_KEY",
            env_name,
            ctx.effective_org(),
            None,
            false,
        )?;
        return Ok(exit_code::OK);
    }
    if ctx.auth_env.client_id.is_some() && ctx.auth_env.client_secret.is_some() {
        emit_status(
            ctx,
            true,
            "CUA_CLIENT_ID",
            env_name,
            ctx.effective_org(),
            None,
            false,
        )?;
        return Ok(exit_code::OK);
    }
    match ctx.store.load()? {
        Some((session, loc)) => {
            let source = match loc {
                StorageLocation::Keychain => "keychain",
                StorageLocation::File => "file",
            };
            let org = session.org.as_deref().or(ctx.effective_org());
            let expired = session.is_expired(0);
            emit_status(
                ctx,
                true,
                source,
                env_name,
                org,
                session.subject.as_deref(),
                expired,
            )?;
            Ok(exit_code::OK)
        }
        None => {
            emit_status(
                ctx,
                false,
                "none",
                env_name,
                ctx.effective_org(),
                None,
                false,
            )?;
            Err(CliError::Auth(format!(
                "not signed in ({env_name}); run 'cua login'"
            )))
        }
    }
}

fn emit_status(
    ctx: &RuntimeContext,
    logged_in: bool,
    source: &str,
    environment: &str,
    org: Option<&str>,
    subject: Option<&str>,
    expired: bool,
) -> Result<()> {
    if ctx.global.json {
        print_json(&json!({
            "logged_in": logged_in,
            "source": source,
            "environment": environment,
            "org": org,
            "subject": subject,
            "access_token_expired": expired,
        }))?;
    } else if !ctx.global.quiet && logged_in {
        let mut line = format!("Signed in ({environment}, source: {source}");
        if let Some(o) = org {
            line.push_str(&format!(", org: {o}"));
        }
        if expired {
            line.push_str(", access token expired; will refresh");
        }
        line.push_str(").");
        println!("{line}");
    }
    Ok(())
}

fn env_label(staging: bool) -> &'static str {
    if staging { "staging" } else { "production" }
}

fn pick_org(
    requested: Option<&str>,
    claim_orgs: &[String],
    existing_default: Option<&str>,
) -> Result<Option<String>> {
    if let Some(org) = requested {
        if !claim_orgs.is_empty() && !claim_orgs.iter().any(|o| o == org) {
            return Err(CliError::Auth(format!(
                "organization '{org}' is not present in your account (available: {})",
                claim_orgs.join(", ")
            )));
        }
        return Ok(Some(org.to_string()));
    }
    if claim_orgs.len() == 1 {
        return Ok(Some(claim_orgs[0].clone()));
    }
    if let Some(prev) = existing_default
        && claim_orgs.iter().any(|o| o == prev)
    {
        return Ok(Some(prev.to_string()));
    }
    Ok(claim_orgs.first().cloned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pick_org_handles_single_multi_and_explicit() {
        let single = vec!["acme".to_string()];
        assert_eq!(
            pick_org(None, &single, None).unwrap().as_deref(),
            Some("acme")
        );

        let multi = vec!["acme".to_string(), "beta".to_string()];
        assert_eq!(
            pick_org(None, &multi, Some("beta")).unwrap().as_deref(),
            Some("beta")
        );
        assert_eq!(
            pick_org(None, &multi, None).unwrap().as_deref(),
            Some("acme")
        );
        assert!(pick_org(Some("other"), &multi, None).is_err());
        assert_eq!(
            pick_org(Some("other"), &[], None).unwrap().as_deref(),
            Some("other")
        );
    }
}
