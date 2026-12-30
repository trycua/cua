// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! `<cua home>/cloud/audit.jsonl` (0600): an append-only history of what
//! Cua did in your clouds. `state.json` holds only the present (a deleted
//! resource's record is dropped); this file keeps the past, one JSON
//! object per line:
//!
//! ```json
//! {"ts":"2026-10-21T09:00:00Z","action":"resource_deleted","provider":"aws",
//!  "kind":"instance","id":"i-0abc","space":"research","actor":"auto-sweep",
//!  "outcome":"ok","detail":"expired"}
//! ```
//!
//! Nothing secret is ever written: the fields are names and ids Cua
//! already shows in `cua cloud status`, and free text ([`redact`]) has
//! anything that looks like a token or key removed. At more than
//! [`ROTATE_BYTES`] the file moves to `audit.jsonl.1` (replacing the
//! previous one) and a new file starts, so the log never grows past about
//! twice that.

use std::path::Path;

pub use cua_sandbox_core::byoc::CloudAuditEntry;

use crate::files::LineLog;
use crate::model;

/// The log rotates when it is larger than this.
pub const ROTATE_BYTES: u64 = 5 * 1024 * 1024;

/// The longest `detail` kept.
const DETAIL_MAX: usize = 300;

/// A new entry for `action` on `provider` by `actor`, outcome `ok`; the
/// rest is chained on.
pub fn entry(action: &str, provider: &str, actor: &str) -> CloudAuditEntry {
    CloudAuditEntry {
        ts: String::new(),
        action: action.into(),
        provider: provider.into(),
        actor: actor.into(),
        outcome: "ok".into(),
        ..Default::default()
    }
}

/// The audit entry of `r` for `action`.
pub fn of_resource(
    action: &str,
    r: &model::Resource,
    actor: &str,
    outcome: &str,
    detail: &str,
) -> CloudAuditEntry {
    let space = match r.sandbox.split_once(':') {
        Some((_, s)) => s.to_string(),
        None => r
            .tags
            .get(model::tag::SPACE)
            .cloned()
            .unwrap_or_else(|| r.sandbox.clone()),
    };
    CloudAuditEntry {
        action: action.into(),
        provider: r.provider.clone(),
        kind: r.resource_type.clone(),
        id: if r.id.is_empty() {
            r.name.clone()
        } else {
            r.id.clone()
        },
        space,
        actor: actor.into(),
        outcome: outcome.into(),
        detail: detail.into(),
        ..Default::default()
    }
}

/// Where the value of a secret starts in `word` (`token=abc`,
/// `https://h/?access_token=abc`, `{"a":1,"password":"x"}`, `user:pw@` in a
/// URL); everything from there on is hidden.
fn secret_value(word: &str) -> Option<usize> {
    const KEYS: &[&str] = &["token", "secret", "password", "passwd", "apikey", "api_key"];
    let lower = word.to_ascii_lowercase();
    let named = lower.match_indices(['=', ':']).find_map(|(i, _)| {
        let key = lower[..i].trim_end_matches(['"', '\'']);
        let start = key
            .rfind(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '-'))
            .map_or(0, |p| p + 1);
        KEYS.iter()
            .any(|k| key[start..].contains(k))
            .then_some(i + 1)
    });
    let in_url = lower.find("://").and_then(|i| {
        let from = i + 3;
        let host = &lower[from..];
        let end = host.find(['/', '?', '#']).unwrap_or(host.len());
        host[..end].contains('@').then_some(from)
    });
    [named, in_url].into_iter().flatten().min()
}

/// Whether `word` holds something that looks like a known token or key.
fn looks_secret(word: &str) -> bool {
    const PREFIXES: &[&str] = &[
        "cmt_",
        "sk-",
        "sk_",
        "ya29.",
        "ghp_",
        "gho_",
        "github_pat_",
        "xoxb-",
        "xoxp-",
        "eyj",
        "key_",
    ];
    let lower = word.to_ascii_lowercase();
    // Where a value can start: the word, or after punctuation in it.
    let starts = |p: &str| {
        lower.match_indices(p).any(|(i, _)| {
            !lower[..i].ends_with(|c: char| c.is_ascii_alphanumeric() || "_-.".contains(c))
        })
    };
    let aws_key = word.split(|c: char| !c.is_ascii_alphanumeric()).any(|w| {
        (w.starts_with("AKIA") || w.starts_with("ASIA"))
            && w.len() >= 16
            && w.chars()
                .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
    });
    aws_key || PREFIXES.iter().any(|p| starts(p))
}

/// Removes what looks like a secret from free text and caps its length.
/// Words that hold a known token or key are replaced, and the value of
/// `key=value` or `key: value` when the key names a secret, alone or inside
/// a URL or JSON.
pub fn redact(text: &str) -> String {
    const SECRET_WORDS: &[&str] = &["token", "secret", "password", "passwd", "apikey", "api_key"];
    let mut out: Vec<String> = Vec::new();
    let mut hide_next = false;
    for word in text.split_whitespace() {
        if hide_next {
            // `token = abc`: the value is still to come.
            if word.chars().all(|c| "=:".contains(c)) {
                out.push(word.into());
                continue;
            }
            // `Authorization: Bearer abc`, `password: Bearer abc`.
            hide_next = word.eq_ignore_ascii_case("bearer");
            out.push("[redacted]".into());
            continue;
        }
        let lower = word.to_ascii_lowercase();
        let bare = lower.trim_matches(|c: char| !c.is_ascii_alphanumeric());
        if let Some(at) = secret_value(word) {
            if word[at..].trim_matches(['"', '\'']).is_empty() {
                hide_next = true;
                out.push(word.into());
            } else {
                out.push(format!("{}[redacted]", &word[..at]));
            }
            continue;
        }
        if looks_secret(word) {
            out.push("[redacted]".into());
            continue;
        }
        hide_next = bare.starts_with("bearer") || SECRET_WORDS.contains(&bare);
        out.push(word.into());
    }
    let mut s = out.join(" ");
    if s.chars().count() > DETAIL_MAX {
        s = s.chars().take(DETAIL_MAX).collect::<String>() + "...";
    }
    s
}

/// The log file of one cua home.
pub struct AuditLog(LineLog);

impl AuditLog {
    /// The log under `home` (`<home>/cloud/audit.jsonl`).
    pub fn new(home: &Path) -> Self {
        AuditLog(LineLog::new(
            home.join("cloud").join("audit.jsonl"),
            ROTATE_BYTES,
        ))
    }

    /// Rotates at `bytes` instead of [`ROTATE_BYTES`] (tests).
    pub fn rotating_at(mut self, bytes: u64) -> Self {
        self.0.rotate_at = bytes;
        self
    }

    /// Where it lives.
    pub fn path(&self) -> &Path {
        self.0.path()
    }

    /// Appends `e` (its time set now when empty). Free text is redacted.
    pub fn append(&self, mut e: CloudAuditEntry) -> std::io::Result<()> {
        if e.ts.is_empty() {
            e.ts = model::rfc3339(model::now());
        }
        e.detail = redact(&e.detail);
        self.0.append(&e)
    }

    /// The newest `limit` entries, newest last (the rotated file first
    /// when the current one has fewer).
    pub fn read(&self, limit: usize) -> std::io::Result<Vec<CloudAuditEntry>> {
        let mut all = self.0.read()?;
        let skip = all.len().saturating_sub(limit);
        Ok(all.split_off(skip))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secrets_in_free_text_are_removed() {
        let r = redact(
            "failed: token=abc123 with Bearer eyJhbGci.x.y and cmt_deadbeef, key AKIAIOSFODNN7EXAMPLE password: hunter2",
        );
        for bad in [
            "abc123",
            "eyJhbGci",
            "cmt_deadbeef",
            "AKIAIOSFODNN7",
            "hunter2",
        ] {
            assert!(!r.contains(bad), "{bad} in {r}");
        }
        assert!(r.contains("failed:"));
        assert_eq!(redact("expired"), "expired");
        assert_eq!(redact("in asia-east1-a"), "in asia-east1-a");
        assert_eq!(redact("i-0abc quota exceeded"), "i-0abc quota exceeded");
        assert!(redact(&"x ".repeat(400)).len() < 400);
        for (text, secret) in [
            (
                "GET https://h.example/x?a=1&access_token=abc123 failed",
                "abc123",
            ),
            ("https://user:hunter2@h.example/x", "hunter2"),
            ("body {\"a\":1,\"password\":\"hunter2\"}", "hunter2"),
            ("token = abc123", "abc123"),
            ("client_secret: Bearer abc123", "abc123"),
            ("(url=ya29.abc123)", "abc123"),
        ] {
            let r = redact(text);
            assert!(!r.contains(secret), "{secret} in {r}");
        }
        let url = "https://h.example/a:b?region=us-west-2";
        assert_eq!(redact(url), url);
    }
}

#[cfg(test)]
mod log_tests {
    use super::*;

    fn line(n: usize) -> CloudAuditEntry {
        let mut e = entry("resource_created", "aws", "user");
        e.id = format!("i-{n}");
        e
    }

    #[test]
    fn lines_append_newest_last_and_the_file_is_private() {
        let dir = tempfile::tempdir().unwrap();
        let log = AuditLog::new(dir.path());
        assert!(log.read(10).unwrap().is_empty(), "no file yet");
        for n in 0..5 {
            log.append(line(n)).unwrap();
        }
        let last3 = log.read(3).unwrap();
        assert_eq!(
            last3.iter().map(|e| e.id.as_str()).collect::<Vec<_>>(),
            ["i-2", "i-3", "i-4"]
        );
        assert!(last3[0].ts.ends_with('Z'), "{}", last3[0].ts);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(log.path()).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        // A torn or foreign line is skipped, not fatal.
        std::fs::write(
            log.path(),
            format!(
                "{}\nnot json\n",
                std::fs::read_to_string(log.path()).unwrap().trim_end()
            ),
        )
        .unwrap();
        assert_eq!(log.read(100).unwrap().len(), 5);
    }

    /// The daemon and CLI runs append at once (each its own log here): one
    /// rotation per full file, so nothing recent is lost.
    #[test]
    fn writers_in_several_processes_never_rotate_twice() {
        let dir = tempfile::tempdir().unwrap();
        std::thread::scope(|s| {
            for w in 0..8 {
                let home = dir.path();
                s.spawn(move || {
                    let log = AuditLog::new(home).rotating_at(20_000);
                    for n in 0..40 {
                        log.append(line(w * 1000 + n)).unwrap();
                        let kept = log.read(usize::MAX).unwrap().len();
                        let size = |p: &str| {
                            std::fs::metadata(home.join("cloud").join(p)).map_or(0, |m| m.len())
                        };
                        let old = size("audit.jsonl.1");
                        assert!(
                            old == 0 || old > 20_000,
                            "a short file rotated: {old} ({kept})"
                        );
                    }
                });
            }
        });
    }

    #[test]
    fn it_rotates_past_the_limit_and_keeps_one_old_file() {
        let dir = tempfile::tempdir().unwrap();
        let log = AuditLog::new(dir.path()).rotating_at(600);
        for n in 0..40 {
            log.append(line(n)).unwrap();
        }
        let old = dir.path().join("cloud").join("audit.jsonl.1");
        assert!(old.exists(), "rotated");
        assert!(!dir.path().join("cloud").join("audit.jsonl.2").exists());
        let size = |p: &Path| std::fs::metadata(p).unwrap().len();
        assert!(
            size(log.path()) <= 600 + 300,
            "current stays near the limit"
        );
        assert!(size(&old) > 0);
        // Reading spans both files, newest last, and the newest line is last.
        let all = log.read(1000).unwrap();
        assert_eq!(all.last().unwrap().id, "i-39");
        assert!(all.len() < 40, "the oldest rotated out: {}", all.len());
        let ids: Vec<usize> = all
            .iter()
            .map(|e| e.id.trim_start_matches("i-").parse().unwrap())
            .collect();
        assert!(ids.windows(2).all(|w| w[0] < w[1]), "in order: {ids:?}");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(log.path()).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600, "a new file after rotation is private");
        }
    }
}
