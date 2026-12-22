// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Configuration persistence (`~/.cua/cloud.toml`) and endpoint/org resolution.

use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use url::Url;

use crate::error::{CliError, Result};

pub const PROD_DOMAIN_SUFFIX: &str = "mac.cua.sh";
pub const STAGING_DOMAIN_SUFFIX: &str = "mac.staging.cua.sh";

pub const PROD_OIDC_ISSUER: &str = "https://auth.cua.ai/realms/cyclops-cs";
pub const STAGING_OIDC_ISSUER: &str = "https://auth.staging.cua.ai/realms/cua-staging";
pub const OIDC_CLIENT_ID: &str = "cua-cloud-cli";
pub const OIDC_SCOPES: &str = "openid profile offline_access organization:* org-endpoint";

const RESERVED_ORG_LABELS: &[&str] = &[
    "admin",
    "api",
    "app",
    "assets",
    "auth",
    "billing",
    "blog",
    "cdn",
    "cloud",
    "console",
    "cua",
    "dashboard",
    "dev",
    "docs",
    "download",
    "downloads",
    "edge",
    "ftp",
    "gateway",
    "help",
    "internal",
    "localhost",
    "login",
    "logout",
    "mac",
    "mail",
    "mcp",
    "metrics",
    "oauth",
    "org",
    "orgs",
    "portal",
    "prod",
    "relay",
    "root",
    "security",
    "staging",
    "static",
    "status",
    "support",
    "system",
    "test",
    "www",
];

/// Persistent configuration stored at `~/.cua/cloud.toml`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct CloudConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub org: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env: Option<String>,
}

/// Return the default `~/.cua` directory path.
pub fn default_cua_dir() -> Result<PathBuf> {
    #[cfg(windows)]
    let home = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME"));
    #[cfg(not(windows))]
    let home = std::env::var_os("HOME");

    let home = home
        .filter(|v| !v.is_empty())
        .ok_or_else(|| CliError::General("could not determine user home directory".to_string()))?;
    Ok(PathBuf::from(home).join(".cua"))
}

/// Ensure `dir` exists with mode `0700` on Unix.
pub fn ensure_cua_dir(dir: &Path) -> Result<()> {
    if !dir.exists() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            let mut builder = fs::DirBuilder::new();
            builder.recursive(true).mode(0o700);
            builder.create(dir).map_err(|e| {
                CliError::General(format!("failed to create {}: {e}", dir.display()))
            })?;
        }
        #[cfg(not(unix))]
        {
            fs::create_dir_all(dir).map_err(|e| {
                CliError::General(format!("failed to create {}: {e}", dir.display()))
            })?;
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let meta = fs::metadata(dir)
            .map_err(|e| CliError::General(format!("failed to inspect {}: {e}", dir.display())))?;
        if meta.permissions().mode() & 0o777 != 0o700 {
            let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
        }
    }
    Ok(())
}

/// Load `~/.cua/cloud.toml`, returning [`CloudConfig::default`] if absent.
pub fn load_config(cua_dir: &Path) -> Result<CloudConfig> {
    let path = cua_dir.join("cloud.toml");
    let raw = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(CloudConfig::default()),
        Err(e) => {
            return Err(CliError::General(format!(
                "failed to read {}: {e}",
                path.display()
            )));
        }
    };
    toml::from_str(&raw)
        .map_err(|e| CliError::General(format!("failed to parse {}: {e}", path.display())))
}

/// Save `~/.cua/cloud.toml`, ensuring `cua_dir` exists with mode `0700` on Unix.
pub fn save_config(cua_dir: &Path, cfg: &CloudConfig) -> Result<()> {
    ensure_cua_dir(cua_dir)?;
    let path = cua_dir.join("cloud.toml");
    let rendered = toml::to_string_pretty(cfg)
        .map_err(|e| CliError::General(format!("failed to serialize config: {e}")))?;
    write_file_atomic(&path, rendered.as_bytes(), 0o600)
}

/// Atomically write `bytes` to `target` using a freshly created temp file in the same directory.
pub(crate) fn write_file_atomic(target: &Path, bytes: &[u8], mode: u32) -> Result<()> {
    use rand::RngCore;
    use std::io::Write;

    let parent = target.parent().ok_or_else(|| {
        CliError::General(format!("invalid destination path {}", target.display()))
    })?;
    ensure_cua_dir(parent)?;

    let file_name = target.file_name().and_then(|n| n.to_str()).unwrap_or("tmp");
    let mut suffix = [0u8; 8];
    rand::rng().fill_bytes(&mut suffix);
    let hex: String = suffix.iter().map(|b| format!("{b:02x}")).collect();
    let tmp_path = parent.join(format!(".{file_name}.{hex}.tmp"));

    let mut opts = fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(mode);
    }
    #[cfg(not(unix))]
    let _ = mode;

    let write_res = (|| -> std::io::Result<()> {
        let mut file = opts.open(&tmp_path)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        Ok(())
    })();

    if let Err(e) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(CliError::General(format!(
            "failed to write {}: {e}",
            target.display()
        )));
    }

    if let Err(e) = fs::rename(&tmp_path, target) {
        let _ = fs::remove_file(&tmp_path);
        return Err(CliError::General(format!(
            "failed to replace {}: {e}",
            target.display()
        )));
    }
    Ok(())
}

/// Validate an organization alias against RFC 1123 lowercase DNS label rules.
pub fn validate_org_alias(alias: &str) -> Result<()> {
    let bytes = alias.as_bytes();
    if bytes.is_empty() || bytes.len() > 63 {
        return Err(CliError::InvalidArg(format!(
            "invalid organization alias '{alias}': must be 1 to 63 lowercase letters, digits, or hyphens"
        )));
    }
    if !bytes[0].is_ascii_lowercase() && !bytes[0].is_ascii_digit() {
        return Err(CliError::InvalidArg(format!(
            "invalid organization alias '{alias}': must start with a lowercase letter or digit"
        )));
    }
    if !bytes[bytes.len() - 1].is_ascii_lowercase() && !bytes[bytes.len() - 1].is_ascii_digit() {
        return Err(CliError::InvalidArg(format!(
            "invalid organization alias '{alias}': must end with a lowercase letter or digit"
        )));
    }
    if !bytes
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-')
    {
        return Err(CliError::InvalidArg(format!(
            "invalid organization alias '{alias}': must contain only lowercase letters, digits, and hyphens"
        )));
    }
    if bytes.len() >= 4 && bytes[2] == b'-' && bytes[3] == b'-' {
        return Err(CliError::InvalidArg(format!(
            "invalid organization alias '{alias}': punycode labels are not allowed"
        )));
    }
    if RESERVED_ORG_LABELS.contains(&alias) {
        return Err(CliError::InvalidArg(format!(
            "invalid organization alias '{alias}': label is reserved"
        )));
    }
    Ok(())
}

/// Resolve whether staging is active from flag, environment variable, or saved config.
pub fn is_staging(flag_staging: bool, cua_env: Option<&str>, cfg: &CloudConfig) -> bool {
    if flag_staging {
        return true;
    }
    if let Some(env_val) = cua_env.filter(|v| !v.is_empty()) {
        return env_val.eq_ignore_ascii_case("staging");
    }
    cfg.env
        .as_deref()
        .is_some_and(|v| v.eq_ignore_ascii_case("staging"))
}

/// Validate that `raw` is an `https://` URL or a loopback `http://` URL.
pub fn validate_https_or_loopback_url(raw: &str, label: &str) -> Result<Url> {
    let parsed = Url::parse(raw)
        .map_err(|e| CliError::InvalidArg(format!("invalid {label} URL '{raw}': {e}")))?;
    match parsed.scheme() {
        "https" => {}
        "http" => {
            let is_local = parsed.host().is_some_and(|host| match host {
                url::Host::Domain(d) => d.eq_ignore_ascii_case("localhost"),
                url::Host::Ipv4(ip) => ip.is_loopback(),
                url::Host::Ipv6(ip) => ip.is_loopback(),
            });
            if !is_local {
                return Err(CliError::InvalidArg(format!(
                    "invalid {label} URL '{raw}': plaintext http is only allowed for loopback addresses"
                )));
            }
        }
        scheme => {
            return Err(CliError::InvalidArg(format!(
                "invalid {label} URL '{raw}': unsupported scheme '{scheme}'"
            )));
        }
    }
    Ok(parsed)
}

/// Return the validated OIDC issuer URL for the selected environment.
pub fn oidc_issuer(staging: bool) -> Result<String> {
    let override_url = std::env::var("CUA_OIDC_ISSUER").ok();
    oidc_issuer_from(override_url.as_deref(), staging)
}

fn oidc_issuer_from(override_url: Option<&str>, staging: bool) -> Result<String> {
    if let Some(raw) = override_url.map(str::trim).filter(|s| !s.is_empty()) {
        validate_https_or_loopback_url(raw, "CUA_OIDC_ISSUER")?;
        return Ok(raw.trim_end_matches('/').to_string());
    }
    let default = if staging {
        STAGING_OIDC_ISSUER
    } else {
        PROD_OIDC_ISSUER
    };
    validate_https_or_loopback_url(default, "OIDC issuer")?;
    Ok(default.to_string())
}

/// Resolve the base API URL from `--api-base` / `CUA_API_BASE` or `<org>.mac[.staging].cua.sh`.
pub fn resolve_api_base(
    api_base_override: Option<&str>,
    org: Option<&str>,
    staging: bool,
) -> Result<String> {
    if let Some(raw) = api_base_override.map(str::trim).filter(|s| !s.is_empty()) {
        validate_https_or_loopback_url(raw, "--api-base")?;
        return Ok(raw.trim_end_matches('/').to_string());
    }

    let org = org
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            CliError::InvalidArg(
                "no organization specified; pass --org <alias>, set CUA_ORG, or run 'cua login'"
                    .to_string(),
            )
        })?;
    validate_org_alias(org)?;
    let suffix = if staging {
        STAGING_DOMAIN_SUFFIX
    } else {
        PROD_DOMAIN_SUFFIX
    };
    Ok(format!("https://{org}.{suffix}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn org_alias_validation() {
        assert!(validate_org_alias("acme").is_ok());
        assert!(validate_org_alias("acme-corp-1").is_ok());
        assert!(validate_org_alias("a").is_ok());
        assert!(validate_org_alias("").is_err());
        assert!(validate_org_alias("Acme").is_err());
        assert!(validate_org_alias("-acme").is_err());
        assert!(validate_org_alias("acme-").is_err());
        assert!(validate_org_alias("acme_corp").is_err());
        assert!(validate_org_alias("xn--punycode").is_err());
        assert!(validate_org_alias("staging").is_err());
        assert!(validate_org_alias("api").is_err());
        assert!(validate_org_alias(&"a".repeat(64)).is_err());
        assert!(validate_org_alias(&"a".repeat(63)).is_ok());
    }

    #[test]
    fn api_base_resolution() {
        assert_eq!(
            resolve_api_base(None, Some("acme"), false).unwrap(),
            "https://acme.mac.cua.sh"
        );
        assert_eq!(
            resolve_api_base(None, Some("acme"), true).unwrap(),
            "https://acme.mac.staging.cua.sh"
        );
        assert_eq!(
            resolve_api_base(Some("https://custom.example.com/"), None, false).unwrap(),
            "https://custom.example.com"
        );
        assert_eq!(
            resolve_api_base(Some("http://127.0.0.1:8443/"), None, false).unwrap(),
            "http://127.0.0.1:8443"
        );
        assert!(resolve_api_base(Some("http://example.com"), None, false).is_err());
        assert!(resolve_api_base(None, None, false).is_err());
    }

    #[test]
    fn oidc_issuer_enforces_https_or_loopback() {
        assert_eq!(oidc_issuer_from(None, false).unwrap(), PROD_OIDC_ISSUER);
        assert_eq!(oidc_issuer_from(None, true).unwrap(), STAGING_OIDC_ISSUER);
        assert_eq!(
            oidc_issuer_from(Some("https://idp.example.com/realm/"), false).unwrap(),
            "https://idp.example.com/realm"
        );
        assert_eq!(
            oidc_issuer_from(Some("http://127.0.0.1:8080/"), false).unwrap(),
            "http://127.0.0.1:8080"
        );
        assert_eq!(
            oidc_issuer_from(Some("http://localhost:8080"), false).unwrap(),
            "http://localhost:8080"
        );
        assert_eq!(
            oidc_issuer_from(Some("http://[::1]:8080/"), false).unwrap(),
            "http://[::1]:8080"
        );
        assert!(oidc_issuer_from(Some("http://idp.example.com"), false).is_err());
        assert!(oidc_issuer_from(Some("http://127.0.0.1.example.com"), false).is_err());
        assert!(oidc_issuer_from(Some("http://localhost.example.com"), false).is_err());
        assert!(oidc_issuer_from(Some("ftp://idp.example.com"), false).is_err());
        assert!(oidc_issuer_from(Some("file:///etc/passwd"), false).is_err());
    }

    #[test]
    fn staging_resolution_precedence() {
        let prod_cfg = CloudConfig::default();
        let stg_cfg = CloudConfig {
            org: Some("acme".into()),
            env: Some("staging".into()),
        };
        assert!(!is_staging(false, None, &prod_cfg));
        assert!(is_staging(true, None, &prod_cfg));
        assert!(is_staging(false, Some("staging"), &prod_cfg));
        assert!(is_staging(false, None, &stg_cfg));
        assert!(!is_staging(false, Some("production"), &stg_cfg));
    }

    #[test]
    fn config_round_trip_and_dir_permissions() {
        let tmp = tempfile::tempdir().unwrap();
        let cua_dir = tmp.path().join(".cua");
        assert_eq!(load_config(&cua_dir).unwrap(), CloudConfig::default());

        let cfg = CloudConfig {
            org: Some("acme".into()),
            env: Some("staging".into()),
        };
        save_config(&cua_dir, &cfg).unwrap();
        assert_eq!(load_config(&cua_dir).unwrap(), cfg);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let dir_mode = fs::metadata(&cua_dir).unwrap().permissions().mode() & 0o777;
            assert_eq!(dir_mode, 0o700);
            let file_mode = fs::metadata(cua_dir.join("cloud.toml"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(file_mode, 0o600);
        }
    }
}
