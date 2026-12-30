// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The opt-in diagnostic report for a failed Space create.
//!
//! Standard crash-report pattern: on a failed create the app builds the
//! report here ([`create_report`]), redacted ([`redact`]), and shows it in a
//! review sheet. The person can edit or leave out each part, and nothing
//! leaves the machine unless they send it. Open email opens a prefilled
//! email to Cua support ([`report_mailto`], a `mailto:` link) in their mail
//! app with the kept parts. Reports are private: they go only to
//! support@trycua.com, and only when the person sends that email themselves.
//! No new service receives anything.
//!
//! Redaction runs twice: when the sheet is built, and again on the text the
//! person sends (their edits included).

use std::net::Ipv6Addr;

use serde::{Deserialize, Serialize};

use crate::about::AboutInput;

/// What the app knows about one failed create.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct CreateReportInput {
    /// The error text the create failed with (the SDK's words, before the
    /// app rewrote them).
    pub error: String,
    /// What the failed row showed, when different.
    pub shown: Option<String>,
    /// The phase it failed in (`pulling`, `booting`, ...).
    pub phase: String,
    /// `linux`, `windows` or `macos`.
    pub os: String,
    /// `local`, `cloud` or `relay`.
    pub provider: String,
    /// `container` or `vm`, when known.
    pub kind: Option<String>,
    /// The image asked for.
    pub image: Option<String>,
    /// GPU acceleration was asked for.
    pub gpu: bool,
    /// Milliseconds from Create to the failure.
    pub elapsed_ms: Option<u64>,
    /// The app and this machine (Settings > About's input).
    pub about: Option<AboutInput>,
    /// Names to hide wherever they appear: this machine's and the account's
    /// other machines' names (Bonjour names have no dots, so [`redact`]
    /// cannot find them on its own).
    pub names: Vec<String>,
}

/// One part of the report the person can edit or leave out.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReportPart {
    /// `details`, `error` or `environment`.
    pub id: String,
    /// "What was created".
    pub label: String,
    /// The redacted text.
    pub text: String,
}

/// The review sheet for a failed create.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateReport {
    /// "Send a diagnostic report".
    pub title: String,
    /// What Open email does, in plain words.
    pub intro: String,
    /// The email subject.
    pub subject: String,
    /// The parts, in order.
    pub parts: Vec<ReportPart>,
    /// "Open email".
    pub send_label: String,
    /// The fixed failure word (`image_pull_auth`), as telemetry records it.
    pub error_kind: String,
}

/// The parts the person kept, as they edited them.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ReportSend {
    pub subject: String,
    pub parts: Vec<ReportPart>,
}

fn word(s: &str) -> &str {
    match s {
        "linux" => "Linux",
        "windows" => "Windows",
        "macos" => "macOS",
        "local" => "this computer",
        "relay" => "another of my computers",
        "container" => "container",
        "vm" => "VM",
        _ => s,
    }
}

fn phase_words(phase: &str) -> &str {
    match phase {
        "preparing" => "preparing",
        "pulling" => "downloading the image",
        "creating" => "creating",
        "booting" => "starting up",
        "waiting_for_services" => "starting its services",
        "connecting" => "connecting",
        "" => "an unknown step",
        p => p,
    }
}

fn platform_name(platform: &str) -> &'static str {
    match platform {
        "windows" => "Windows",
        "linux" => "Linux",
        _ => "macOS",
    }
}

/// The report for a failed create, redacted.
pub fn create_report(input: &CreateReportInput) -> CreateReport {
    let kind = cua_create_failure::create_failure_kind(
        &crate::errors::plain_error(&input.error),
        &input.phase,
        "",
        true,
    );
    let error_kind = if kind.is_empty() { "other" } else { kind }.to_string();
    let r = |s: &str| redact_with(s, &input.names);
    let mut details = vec![
        format!(
            "Space: {} {}",
            word(&input.os),
            input.kind.as_deref().map(word).unwrap_or("Space")
        ),
        format!("Where: {}", word(&input.provider)),
    ];
    if let Some(image) = input.image.as_deref().filter(|i| !i.trim().is_empty()) {
        details.push(format!("Image: {}", r(image.trim())));
    }
    details.push(format!("Failed while: {}", phase_words(&input.phase)));
    details.push(format!("Failure kind: {error_kind}"));
    if input.gpu {
        details.push("GPU acceleration: on".into());
    }
    if let Some(ms) = input.elapsed_ms {
        let secs = ms / 1000;
        details.push(if secs >= 120 {
            format!("Time to failure: {} min", secs / 60)
        } else {
            format!("Time to failure: {secs} s")
        });
    }
    let mut error = r(input.error.trim());
    if error.is_empty() {
        error = "No error text was reported.".into();
    }
    if let Some(shown) = input.shown.as_deref().map(str::trim)
        && !shown.is_empty()
        && shown != input.error.trim()
    {
        error = format!("{error}\n\nThe app showed: {}", r(shown));
    }
    let environment = match &input.about {
        Some(a) => {
            let mut e = format!(
                "Cua Spaces for {} {}",
                platform_name(&a.platform),
                crate::about::version_line(&a.version, &a.build).trim_start_matches("Version ")
            );
            if !a.os.is_empty() {
                e.push('\n');
                e.push_str(&r(&a.os));
            }
            e
        }
        None => "Cua Spaces".into(),
    };
    CreateReport {
        title: "Send a diagnostic report".into(),
        intro: format!(
            "This is what the report says. We removed tokens, email addresses, \
             hostnames and your home folder. Edit it or leave parts out. Open \
             email starts an email to Cua support ({SUPPORT_EMAIL}) in your mail \
             app, with the parts you kept. It goes nowhere else, and nothing is \
             sent until you press Send there."
        ),
        subject: format!(
            "Spaces: {} {} create failed ({error_kind})",
            word(&input.os),
            input.kind.as_deref().map(word).unwrap_or("Space")
        ),
        parts: vec![
            ReportPart {
                id: "details".into(),
                label: "What was created".into(),
                text: details.join("\n"),
            },
            ReportPart {
                id: "error".into(),
                label: "Error".into(),
                text: error,
            },
            ReportPart {
                id: "environment".into(),
                label: "App and system".into(),
                text: environment,
            },
        ],
        send_label: "Open email".into(),
        error_kind,
    }
}

/// Where reports go: Cua's support address, as on the public site.
pub const SUPPORT_EMAIL: &str = "support@trycua.com";

/// Longest body the email link carries, counted as written in the link
/// (percent-encoded). Mail apps and the OS cut or drop much longer links
/// (Windows' limit is about 2,000 characters for the whole link).
const BODY_MAX: usize = 1800;

/// Longest subject, in characters.
const SUBJECT_MAX: usize = 150;

/// Added where a part is cut to fit the link.
const CUT_NOTE: &str = "[cut: too long for an email link]";

/// Whether `b` stays as it is in a URL query value (RFC 3986 unreserved).
fn is_unreserved(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~')
}

/// `s` for a URL query value. Line breaks become `%0D%0A`, as RFC 6068 asks
/// for a mail body.
fn query_value(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b == b'\n' {
            out.push_str("%0D%0A");
        } else if is_unreserved(b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// What `c` adds to a query value, as [`query_value`] writes it.
fn encoded_cost(c: char) -> usize {
    match c {
        '\n' => 6,
        c if c.is_ascii() => {
            if is_unreserved(c as u8) {
                1
            } else {
                3
            }
        }
        c => 3 * c.len_utf8(),
    }
}

fn encoded_len(s: &str) -> usize {
    s.chars().map(encoded_cost).sum()
}

/// The longest start of `s` that takes at most `max` in a query value.
fn encoded_prefix(s: &str, max: usize) -> &str {
    let mut used = 0;
    for (i, c) in s.char_indices() {
        used += encoded_cost(c);
        if used > max {
            return &s[..i];
        }
    }
    s
}

/// `s` with line breaks as `\n` and no leading or trailing blank space.
fn tidy(s: &str) -> String {
    s.replace("\r\n", "\n")
        .replace('\r', "\n")
        .trim()
        .to_string()
}

/// The email body from the parts the person kept. Over [`BODY_MAX`], the
/// error is cut first (it is the part that grows), then the whole body, each
/// with a note. Redaction has already run, so a cut never shows half a secret.
fn mail_body(details: Option<&str>, error: Option<&str>, environment: Option<&str>) -> String {
    let build = |error: Option<&str>| {
        let mut out = String::from(
            "Sent from the diagnostic report in Cua Spaces after a Space failed to create.",
        );
        for (heading, text) in [
            ("What was created", details),
            ("Error", error),
            ("App and system", environment),
        ] {
            if let Some(text) = text {
                out.push_str(&format!("\n\n{heading}\n{text}"));
            }
        }
        out
    };
    let note = format!("\n{CUT_NOTE}");
    let body = build(error);
    if encoded_len(&body) <= BODY_MAX {
        return body;
    }
    if let Some(error) = error {
        // The error gets the room the other parts leave.
        let room = BODY_MAX.saturating_sub(encoded_len(&build(Some(&note))));
        let kept = encoded_prefix(error, room).trim_end();
        let body = build(Some(&format!("{kept}{note}")));
        if encoded_len(&body) <= BODY_MAX {
            return body;
        }
    }
    let room = BODY_MAX.saturating_sub(encoded_len(&note));
    format!("{}{note}", encoded_prefix(&body, room).trim_end())
}

/// The prefilled email to Cua support with the parts the person kept,
/// redacted again (their edits included), as a `mailto:` link. Nothing is
/// sent by building it: the shell opens it in the person's mail app, where
/// they press Send themselves.
pub fn report_mailto(send: &ReportSend, names: &[String]) -> String {
    let r = |s: &str| redact_with(&tidy(s), names);
    let part = |id: &str| {
        send.parts
            .iter()
            .find(|p| p.id == id)
            .map(|p| r(&p.text))
            .filter(|t| !t.is_empty())
    };
    let subject = r(&send.subject)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let subject: String = subject.chars().take(SUBJECT_MAX).collect();
    let subject = if subject.is_empty() {
        "Spaces: create failed".to_string()
    } else {
        subject
    };
    let body = mail_body(
        part("details").as_deref(),
        part("error").as_deref(),
        part("environment").as_deref(),
    );
    format!(
        "mailto:{SUPPORT_EMAIL}?subject={}&body={}",
        query_value(&subject),
        query_value(&body)
    )
}

// ---- Redaction --------------------------------------------------------------

/// `text` with tokens, email addresses, home folders, hostnames and public
/// IP addresses replaced.
pub fn redact(text: &str) -> String {
    redact_with(text, &[])
}

/// [`redact`], also hiding each of `names` (machine names) wherever it
/// appears.
pub fn redact_with(text: &str, names: &[String]) -> String {
    let s = hide_names(&home_paths(text), names);
    let s = hide_userinfo(&hide_secret_values(&s));
    let mut out = String::with_capacity(s.len());
    let mut start = 0;
    for (i, c) in s.char_indices() {
        if is_delimiter(&s, i, c) {
            out.push_str(&redact_atom(&s[start..i]));
            out.push(c);
            start = i + c.len_utf8();
        }
    }
    out.push_str(&redact_atom(&s[start..]));
    out
}

/// How the app words the machine it runs on ("This Mac", "This PC",
/// "This computer", and the This machine page). They identify no one, so
/// they stay even when a machine's name is the phrase itself.
const THIS_MACHINE_PHRASES: &[&str] = &["this mac", "this pc", "this computer", "this machine"];

/// Byte ranges of every ASCII case-insensitive `needle` in `hay` (which
/// `lower` is the ASCII lowercase of, so offsets agree), not overlapping.
fn find_all_ci(lower: &str, needle: &str) -> Vec<(usize, usize)> {
    let n = needle.to_ascii_lowercase();
    let mut out = Vec::new();
    if n.is_empty() {
        return out;
    }
    let mut i = 0;
    while let Some(off) = lower[i..].find(&n) {
        let at = i + off;
        out.push((at, at + n.len()));
        i = at + n.len();
    }
    out
}

/// Whether a phrase at `at..end` of `s` stands alone, not inside a longer
/// word or name (`This MacBook-Pro`).
fn is_whole_phrase(s: &str, at: usize, end: usize) -> bool {
    let joins = |c: char| c.is_alphanumeric() || matches!(c, '-' | '_');
    !s[..at].chars().next_back().is_some_and(joins) && !s[end..].chars().next().is_some_and(joins)
}

/// `s` with each of `names` (machine names, ASCII case-insensitive) replaced
/// by `<machine>`, except where the match sits inside the app's own words
/// for this machine ([`THIS_MACHINE_PHRASES`]). A name that contains such a
/// phrase and more (`This Mac (Maya)`) is still hidden whole.
fn hide_names(s: &str, names: &[String]) -> String {
    let lower = s.to_ascii_lowercase();
    let phrases: Vec<(usize, usize)> = THIS_MACHINE_PHRASES
        .iter()
        .flat_map(|p| find_all_ci(&lower, p))
        .filter(|&(at, end)| is_whole_phrase(s, at, end))
        .collect();
    let mut hits: Vec<(usize, usize)> = names
        .iter()
        .map(|n| n.trim())
        .filter(|n| n.chars().count() >= 3)
        .flat_map(|n| find_all_ci(&lower, n))
        .filter(|&(at, end)| !phrases.iter().any(|&(pa, pe)| pa <= at && end <= pe))
        .collect();
    if hits.is_empty() {
        return s.to_string();
    }
    hits.sort_unstable();
    // Overlapping hits (`Studio` and `Studio Mac`) become one.
    let mut spans: Vec<(usize, usize)> = Vec::new();
    for (at, end) in hits {
        match spans.last_mut() {
            Some(last) if at < last.1 => last.1 = last.1.max(end),
            _ => spans.push((at, end)),
        }
    }
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    for (at, end) in spans {
        out.push_str(&s[i..at]);
        out.push_str("<computer>");
        i = end;
    }
    out.push_str(&s[i..]);
    out
}

/// Where home folders are, and whether Windows names them (after a drive
/// letter). A prefix that contains another comes before it.
const HOME_PREFIXES: &[(&str, bool)] = &[
    (":\\users\\", true),
    (":\\\\users\\\\", true),
    (":/users/", true),
    ("/var/home/", false),
    ("/users/", false),
    ("/home/", false),
];

/// Where the drive letter before the `:` at `colon` starts. With forward
/// slashes only a letter on its own is a drive: `file:/Users/x` has none.
fn drive_start(s: &str, colon: usize) -> Option<usize> {
    let before = s[..colon].strip_suffix(|c: char| c.is_ascii_alphabetic())?;
    let alone = !before.ends_with(|c: char| c.is_alphanumeric());
    (alone || !s[colon..].starts_with(":/")).then_some(before.len())
}

/// `/Users/<name>`, `/home/<name>`, `C:\Users\<name>` (any case and drive,
/// either slash, or doubled as JSON writes it) become `~`. A Windows name may
/// hold spaces: it ends at the next slash when only the name can be before it.
fn home_paths(s: &str) -> String {
    let mut out = s.to_string();
    for &(prefix, windows) in HOME_PREFIXES {
        let mut result = String::with_capacity(out.len());
        let lower = out.to_ascii_lowercase();
        let mut i = 0;
        while let Some(off) = lower[i..].find(prefix) {
            let found = i + off;
            let name_start = found + prefix.len();
            let at = if windows {
                drive_start(&out, found).filter(|&at| at >= i)
            } else {
                Some(found)
            };
            let Some(at) = at else {
                result.push_str(&out[i..name_start]);
                i = name_start;
                continue;
            };
            let rest = &out[name_start..];
            let ends = ['/', '\\', '\'', '"', ')', ':', ',', '\n'];
            let name_len = rest
                .find(ends)
                .filter(|&e| windows && rest[e..].starts_with(['/', '\\']))
                .or_else(|| rest.find(|c| c == ' ' || ends.contains(&c)))
                .unwrap_or(rest.len());
            let name_end = name_start + name_len;
            let name = &out[name_start..name_end];
            result.push_str(&out[i..at]);
            if name.is_empty() || name.eq_ignore_ascii_case("shared") {
                result.push_str(&out[at..name_end]);
            } else {
                result.push('~');
            }
            i = name_end;
        }
        result.push_str(&out[i..]);
        out = result;
    }
    out
}

/// Last words of the keys whose value is a secret (`token=`, `clientSecret:`,
/// `X-Api-Key`), as [`key_words`] writes them.
const SECRET_KEYS: &[&str] = &[
    "token",
    "accesstoken",
    "authtoken",
    "refreshtoken",
    "jwt",
    "secret",
    "password",
    "passwd",
    "passphrase",
    "pass",
    "pwd",
    "api_key",
    "apikey",
    "access_key",
    "secret_key",
    "private_key",
    "auth",
    "authorization",
    "bearer",
    "credential",
    "credentials",
    "session",
    "cookie",
    "cookies",
    "signature",
    "sig",
];

/// Header names whose value is the rest of the line, not one word.
const LINE_KEYS: &[&str] = &["authorization", "cookie"];

/// What a secret is replaced by.
const REDACTED: &str = "<redacted>";

/// Token prefixes of well-known credentials.
const TOKEN_PREFIXES: &[&str] = &[
    "ghp_",
    "gho_",
    "ghu_",
    "ghs_",
    "ghr_",
    "github_pat_",
    "glpat-",
    "sk-",
    "sk_live_",
    "sk_test_",
    "rk_live_",
    "pk_live_",
    "xoxb-",
    "xoxp-",
    "xoxa-",
    "akia",
    "eyj",
    "cua_",
    "cuak_",
    "hf_",
    "npm_",
];

/// Registries and services whose names say nothing about the person.
const PUBLIC_HOSTS: &[&str] = &[
    "ghcr.io",
    "github.com",
    "docker.io",
    "registry-1.docker.io",
    "index.docker.io",
    "quay.io",
    "cua.ai",
    "trycua.com",
    "apple.com",
    "microsoft.com",
    "ubuntu.com",
    "debian.org",
    "localhost",
];

/// Top-level domains a hostname ends with (filenames like `config.json`
/// do not).
const TLDS: &[&str] = &[
    "com",
    "net",
    "org",
    "io",
    "ai",
    "dev",
    "co",
    "cloud",
    "sh",
    "me",
    "xyz",
    "tech",
    "us",
    "uk",
    "de",
    "fr",
    "eu",
    "it",
    "es",
    "nl",
    "ch",
    "ca",
    "au",
    "jp",
    "in",
    "br",
    "info",
    "biz",
    "local",
    "lan",
    "internal",
    "home",
    "corp",
    "localdomain",
    "arpa",
];

/// A key as lowercase words joined by `_`: `clientSecret`, `Client-Secret`
/// and `CLIENT_SECRET` are all `client_secret`.
fn key_words(k: &str) -> String {
    let b = k.as_bytes();
    let mut out = String::with_capacity(k.len() + 4);
    for (i, &c) in b.iter().enumerate() {
        let starts_word = c.is_ascii_uppercase()
            && i > 0
            && (b[i - 1].is_ascii_lowercase()
                || b[i - 1].is_ascii_digit()
                || (b[i - 1].is_ascii_uppercase()
                    && b.get(i + 1).is_some_and(u8::is_ascii_lowercase)));
        if starts_word {
            out.push('_');
        }
        out.push(if c == b'-' {
            '_'
        } else {
            c.to_ascii_lowercase() as char
        });
    }
    out
}

/// Whether the key `k` is, or ends in, one of `keys`.
fn key_ends_in(k: &str, keys: &[&str]) -> bool {
    let k = key_words(k);
    keys.iter().any(|s| {
        k.strip_suffix(s)
            .is_some_and(|before| before.is_empty() || before.ends_with('_'))
    })
}

/// Every secret named by its key (`token=x`, `"clientSecret": "x"`,
/// `Authorization: Bearer x`, `--password x`) replaced by [`REDACTED`], in
/// any notation: with or without quotes, spaces or JSON escapes.
fn hide_secret_values(s: &str) -> String {
    let b = s.as_bytes();
    let is_key = |c: u8| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-');
    let mut out = String::with_capacity(s.len());
    let (mut i, mut copied) = (0, 0);
    while i < b.len() {
        if !is_key(b[i]) {
            i += 1;
            continue;
        }
        let start = i;
        while i < b.len() && is_key(b[i]) {
            i += 1;
        }
        if let Some((from, to)) = secret_value(s, start, i) {
            out.push_str(&s[copied..from]);
            out.push_str(REDACTED);
            copied = to;
            i = to;
        }
    }
    out.push_str(&s[copied..]);
    out
}

/// The byte range of the secret that the key at `start..end` of `s` names.
/// `None`: the key names none, or its value says nothing.
fn secret_value(s: &str, start: usize, end: usize) -> Option<(usize, usize)> {
    let key = &s[start..end];
    if !key_ends_in(key, SECRET_KEYS) {
        return None;
    }
    let skip = |from: usize, what: fn(char) -> bool| {
        from + s[from..].len() - s[from..].trim_start_matches(what).len()
    };
    let blank = |c: char| c == ' ' || c == '\t';
    let quote = |c: char| matches!(c, '"' | '\'' | '`');

    // The key's closing quote, then its separator.
    let closed = skip(end, |c| c == '\\');
    let key_quoted = s[closed..].starts_with(quote);
    let after_key = if key_quoted { closed + 1 } else { end };
    let sep = skip(after_key, blank);
    let rest = &s[sep..];
    let at = if rest.starts_with(':') && !rest.starts_with("::") && !rest.starts_with("://") {
        skip(skip(sep + 1, |c| c == '='), char::is_whitespace)
    } else if rest.starts_with('=') {
        skip(skip(sep, |c| matches!(c, '=' | '>')), blank)
    } else if sep > after_key
        && !key_quoted
        && (key.eq_ignore_ascii_case("bearer") || (key.starts_with("--") && !rest.starts_with('-')))
    {
        // `Bearer x` and `--token x`.
        sep
    } else {
        return None;
    };

    let whole_line = key_ends_in(key, LINE_KEYS);
    let line_end = at + s[at..].find(['\n', '\r']).unwrap_or(s.len() - at);
    let open = skip(at, |c| c == '\\');
    let opener = s[open..].chars().next()?;
    let quoted = quote(opener);
    let (mut from, mut to) = if quoted {
        let from = open + 1;
        let to = closing_quote(s, from, opener, open - at).unwrap_or(line_end.max(from));
        (from, to)
    } else if matches!(opener, '{' | '[') {
        (at, closing_bracket(s, open).unwrap_or(line_end))
    } else {
        // `'Authorization: x' url`: the value ends where the quoted header does.
        let header_end = s[..start]
            .chars()
            .next_back()
            .filter(|&c| !key_quoted && quote(c))
            .and_then(|q| closing_quote(s, at, q, 0));
        let to = if whole_line {
            line_end.min(header_end.unwrap_or(line_end))
        } else {
            word_end(s, at).min(header_end.unwrap_or(s.len()))
        };
        (at, to)
    };

    // `Authorization: Bearer x`: the scheme says something, and x is a word.
    if whole_line {
        let value = &s[from..to];
        if let Some(scheme) = ["bearer", "basic"].iter().find(|w| {
            value
                .get(..w.len())
                .is_some_and(|v| v.eq_ignore_ascii_case(w))
                && value[w.len()..].starts_with(blank)
        }) {
            from = skip(from + scheme.len(), blank);
            if !quoted {
                to = to.min(word_end(s, from));
            }
        }
    }
    let value = &s[from..to];
    if ["", REDACTED, "null", "none", "true", "false"]
        .iter()
        .any(|w| value.eq_ignore_ascii_case(w))
    {
        return None;
    }
    Some((from, to))
}

/// Where the quoted text from `from` closes: at a `quote` that is not
/// escaped deeper than its opening one, which had `depth` backslashes.
fn closing_quote(s: &str, from: usize, quote: char, depth: usize) -> Option<usize> {
    s[from..].match_indices(quote).find_map(|(i, _)| {
        let at = from + i;
        let escapes = at - from - s[from..at].trim_end_matches('\\').len();
        match depth {
            0 => escapes.is_multiple_of(2).then_some(at),
            _ => (escapes <= depth).then_some(at - escapes),
        }
    })
}

/// Just past the bracket that closes the one at `from`.
fn closing_bracket(s: &str, from: usize) -> Option<usize> {
    let mut depth = 0usize;
    for (i, c) in s[from..].char_indices() {
        match c {
            '{' | '[' => depth += 1,
            '}' | ']' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some(from + i + 1);
                }
            }
            _ => {}
        }
    }
    None
}

/// Where the unquoted value from `from` ends: at white space or the next
/// pair of a query (`&page=`), without the punctuation around it.
fn word_end(s: &str, from: usize) -> usize {
    let word = s[from..].split(char::is_whitespace).next().unwrap_or("");
    if word.starts_with(REDACTED) {
        return from + REDACTED.len();
    }
    let next_pair = word.match_indices('&').find(|(i, _)| {
        let name = &word[i + 1..];
        let len = name
            .find(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.')))
            .unwrap_or(name.len());
        len > 0 && name[len..].starts_with('=')
    });
    let word = &word[..next_pair.map_or(word.len(), |(i, _)| i)];
    let core =
        word.trim_end_matches(['"', '\'', ')', ']', '>', '}', ',', ';', '.', '`', ':', '\\']);
    from + core.len()
}

/// `user:password@` before a host, with or without a scheme, replaced whole:
/// a password may hold any punctuation. A plain `name@host` is an address
/// ([`is_email`]) and `image:tag@sha256:...` names an image.
fn hide_userinfo(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut copied = 0;
    for (at, _) in s.match_indices('@') {
        let host = &s[at + 1..];
        if host.starts_with("sha256:") || host.starts_with("sha512:") {
            continue;
        }
        let from = copied
            + s[copied..at]
                .rfind(|c: char| c.is_whitespace() || matches!(c, '/' | '"' | '\'' | '`'))
                .map_or(0, |i| {
                    i + s[copied + i..].chars().next().map_or(1, char::len_utf8)
                });
        let user = s[from..at].trim_start_matches(['(', '<', '[', '{']);
        let in_url = s[..from].ends_with("//");
        if user.is_empty() || user == &REDACTED[1..] || !(in_url || user.contains(':')) {
            continue;
        }
        out.push_str(&s[copied..at - user.len()]);
        out.push_str(REDACTED);
        copied = at;
    }
    out.push_str(&s[copied..]);
    out
}

/// Characters between two atoms: white space, quotes, brackets and what
/// joins the pairs of a list or a query. A trailing `=` is a token's padding.
fn is_delimiter(s: &str, at: usize, c: char) -> bool {
    match c {
        '=' => s[at + 1..]
            .chars()
            .next()
            .is_some_and(|n| n.is_alphanumeric() || matches!(n, '/' | '[' | '<' | '"' | '\'')),
        '"' | '\'' | '`' | '(' | ')' | '[' | ']' | '{' | '}' | '<' | '>' | ',' | ';' | '|'
        | '\\' | '?' | '&' | '#' => true,
        c => c.is_whitespace(),
    }
}

/// A credential of a well-known kind, by its prefix.
fn has_token_prefix(w: &str) -> bool {
    let l = w.to_ascii_lowercase();
    TOKEN_PREFIXES.iter().any(|p| l.starts_with(p))
        && w.len() >= 12
        && w.chars().any(|c| c.is_ascii_digit())
}

fn looks_like_token(w: &str) -> bool {
    if has_token_prefix(w) {
        return true;
    }
    let l = w.to_ascii_lowercase();
    // Digests and ids stay: they help and are not secrets.
    if l.starts_with("sha256:") || l.starts_with("sha512:") || is_uuid(w) {
        return false;
    }
    if w.len() < 32 {
        return false;
    }
    let allowed = w
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '+' | '/' | '=' | '.'));
    let digits = w.chars().any(|c| c.is_ascii_digit());
    let letters = w.chars().any(|c| c.is_ascii_alphabetic());
    // A plain hex string (a digest without its prefix, a container id)
    // stays too.
    let hex = w.chars().all(|c| c.is_ascii_hexdigit());
    allowed && digits && letters && !hex && !w.contains("..") && !w.starts_with('/')
}

fn is_uuid(w: &str) -> bool {
    let parts: Vec<&str> = w.split('-').collect();
    parts.len() == 5
        && [8, 4, 4, 4, 12]
            .iter()
            .zip(&parts)
            .all(|(n, p)| p.len() == *n && p.chars().all(|c| c.is_ascii_hexdigit()))
}

fn is_email(w: &str) -> bool {
    let Some((user, domain)) = w.split_once('@') else {
        return false;
    };
    !user.is_empty()
        && domain.contains('.')
        && !domain.starts_with('.')
        && domain
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-'))
        && user
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '+' | '%'))
}

/// A hostname to hide: dotted labels ending in a known TLD, not a public
/// registry or service.
fn is_private_host(h: &str) -> bool {
    let h = h.trim_end_matches('.').to_ascii_lowercase();
    let labels: Vec<&str> = h.split('.').collect();
    if labels.len() < 2
        || labels
            .iter()
            .any(|l| l.is_empty() || !l.chars().all(|c| c.is_ascii_alphanumeric() || c == '-'))
    {
        return false;
    }
    let tld = labels[labels.len() - 1];
    TLDS.contains(&tld) && !is_public_host(&h)
}

/// A host of a web address to hide: any name, whatever it ends in, that is
/// not a public registry or service. Numeric addresses are not names.
fn is_private_url_host(h: &str) -> bool {
    let h = h.trim_end_matches('.').to_ascii_lowercase();
    h.chars().any(char::is_alphabetic) && !is_public_host(&h)
}

/// Whether the lowercase `h` is one of [`PUBLIC_HOSTS`] or under one.
fn is_public_host(h: &str) -> bool {
    PUBLIC_HOSTS
        .iter()
        .any(|p| h == *p || h.ends_with(&format!(".{p}")))
}

fn is_public_ipv4(h: &str) -> bool {
    let parts: Vec<u8> = h.split('.').filter_map(|p| p.parse().ok()).collect();
    if parts.len() != 4 || h.split('.').count() != 4 {
        return false;
    }
    let private = parts[0] == 10
        || parts[0] == 127
        || (parts[0] == 192 && parts[1] == 168)
        || (parts[0] == 172 && (16..=31).contains(&parts[1]))
        || (parts[0] == 169 && parts[1] == 254)
        || (parts[0] == 100 && (64..=127).contains(&parts[1]))
        || parts[0] == 0;
    !private
}

/// An IPv6 address that is not this machine's or its network's own.
fn is_public_ipv6(h: &str) -> bool {
    let Ok(ip) = h.split('%').next().unwrap_or(h).parse::<Ipv6Addr>() else {
        return false;
    };
    if let Some(v4) = ip.to_ipv4_mapped() {
        return is_public_ipv4(&v4.to_string());
    }
    let first = ip.segments()[0];
    let private = ip.is_loopback()
        || ip.is_unspecified()
        || (first & 0xffc0) == 0xfe80
        || (first & 0xfe00) == 0xfc00;
    !private
}

/// One atom (no white space, quotes or brackets), redacted.
fn redact_atom(atom: &str) -> String {
    let core = atom.trim_end_matches(['.', ':']);
    if core.is_empty() {
        return atom.to_string();
    }
    format!("{}{}", redact_core(core), &atom[core.len()..])
}

fn redact_core(core: &str) -> String {
    if is_email(core) {
        return "<email>".into();
    }
    if looks_like_token(core) {
        return REDACTED.into();
    }
    // URLs and host[:port][/path]: hide the host, and any user@.
    let (scheme, rest) = match core.find("://") {
        Some(i) => core.split_at(i + 3),
        None => ("", core),
    };
    let (authority, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
    let (user, host) = match authority.rsplit_once('@') {
        Some(("", h)) => ("@", h),
        Some((_, h)) => ("<redacted>@", h),
        None => ("", authority),
    };
    let l = scheme.to_ascii_lowercase();
    let web = ["http://", "https://", "ws://", "wss://"]
        .iter()
        .any(|s| l.ends_with(s));
    let host = if is_public_ipv6(host) {
        "<ip>".to_string()
    } else {
        host.split(':')
            .enumerate()
            .map(|(i, part)| {
                if is_public_ipv4(part) {
                    "<ip>"
                } else if is_private_host(part) || (web && i == 0 && is_private_url_host(part)) {
                    "<host>"
                } else if looks_like_token(part) {
                    REDACTED
                } else {
                    part
                }
            })
            .collect::<Vec<_>>()
            .join(":")
    };
    // A webhook's address carries its token in the path.
    let path = path
        .split('/')
        .map(|part| {
            if has_token_prefix(part) {
                REDACTED
            } else {
                part
            }
        })
        .collect::<Vec<_>>()
        .join("/");
    format!("{scheme}{user}{host}{path}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hides_tokens() {
        for (raw, want) in [
            (
                concat!(
                    "token gh",
                    "p_abcdefghijklmnopqrstuvwxyz0123456789 rejected"
                ),
                "token <redacted> rejected",
            ),
            (
                // A JWT-shaped fake, joined at build time so no scanner reads
                // a token in the source.
                concat!(
                    "Authorization: Bearer ey",
                    "JfaGVhZGVy.ey",
                    "JfcGF5bG9hZA.c2lnbmF0dXJl"
                ),
                "Authorization: Bearer <redacted>",
            ),
            (
                concat!("api_key=sk", "-live-1234567890abcdef"),
                "api_key=<redacted>",
            ),
            ("password: hunter2!", "password: <redacted>"),
            (
                "GET /v1/x?token=abc123&page=2",
                "GET /v1/x?token=<redacted>&page=2",
            ),
            (
                concat!("key AKI", "AIOSFODNN7EXAMPLE leaked"),
                "key <redacted> leaked",
            ),
            (concat!("xox", "b-1234-5678-abcdefghijkl"), "<redacted>"),
            ("CUA_API_KEY=cua_0123456789abcdef", "CUA_API_KEY=<redacted>"),
            (
                "blob Zm9vYmFyYmF6cXV4MTIzNDU2Nzg5MGFiY2RlZmdoaWo= ok",
                "blob <redacted> ok",
            ),
        ] {
            assert_eq!(redact(raw), want, "{raw}");
        }
    }

    #[test]
    fn keeps_digests_ids_and_ordinary_words() {
        for raw in [
            "pull ghcr.io/trycua/linux:24.04@sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
            "sandbox 3f2504e0-4f89-11d3-9a0c-0305e82c3301 was not ready after 300s",
            "container 0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef exited",
            "Not enough disk space: this Space needs about 30.0 GB.",
            "QEMU (qemu-system-x86_64, qemu-img) is not available: install it",
            "cannot reach the VM at 192.168.64.45:3211 (No route to host (os error 65))",
            "read config.json and Cua Spaces.app",
        ] {
            assert_eq!(redact(raw), raw, "{raw}");
        }
    }

    #[test]
    fn hides_emails() {
        assert_eq!(
            redact("signed in as maya.lee+cua@example.com."),
            "signed in as <email>."
        );
        assert_eq!(redact("<maya@corp.example.org>"), "<<email>>");
    }

    #[test]
    fn hides_home_folders() {
        assert_eq!(
            redact("only 12.0 GB is available on /Users/maya/.lume (APFS)"),
            "only 12.0 GB is available on ~/.lume (APFS)"
        );
        assert_eq!(redact("open /home/sam/.cua/x.sock"), "open ~/.cua/x.sock");
        assert_eq!(redact(r"C:\Users\sam\AppData\Local"), r"~\AppData\Local");
        assert_eq!(redact("/Users/Shared/cua"), "/Users/Shared/cua");
    }

    #[test]
    fn hides_hostnames_and_public_ips() {
        assert_eq!(
            redact("connect to build-box.corp.example.net:8443 failed"),
            "connect to <host>:8443 failed"
        );
        assert_eq!(redact("Mac-mini.local refused"), "<host> refused");
        assert_eq!(
            redact("https://build-7.internal.acme.com/v2/x?sig=abc"),
            "https://<host>/v2/x?sig=<redacted>"
        );
        assert_eq!(
            redact("https://user:pw@ghcr.io/v2/"),
            "https://<redacted>@ghcr.io/v2/"
        );
        assert_eq!(redact("dial 203.0.113.9:443"), "dial <ip>:443");
        // Public registries and services stay: they say what failed.
        assert_eq!(
            redact("registry: Not authorized: ghcr.io/trycua/macos:26 from api.cua.ai"),
            "registry: Not authorized: ghcr.io/trycua/macos:26 from api.cua.ai"
        );
    }

    /// A Windows name may hold spaces, whichever way its slashes lean, and a
    /// profile may be on any drive: no part of the name may stay.
    #[test]
    fn hides_windows_home_folders_with_either_slash_and_on_any_drive() {
        for (raw, want) in [
            ("open C:/Users/Maya Lee/x.log failed", "open ~/x.log failed"),
            (
                r"open D:\Users\Maya Lee\x.log failed",
                r"open ~\x.log failed",
            ),
            ("open d:/users/Maya Lee/x.log failed", "open ~/x.log failed"),
            (r"D:\\Users\\Maya Lee\\x.log", r"~\\x.log"),
            ("/var/home/maya/.cua", "~/.cua"),
            // Not a drive: the letter before the colon ends a word.
            ("file:/Users/maya/x y/z", "file:~/x y/z"),
            ("C:/Users/Shared/cua", "C:/Users/Shared/cua"),
        ] {
            assert_eq!(redact(raw), want, "{raw}");
        }
    }

    /// In a web address the host is a hostname whatever it ends in.
    #[test]
    fn hides_every_private_host_of_a_web_address() {
        for (raw, want) in [
            (
                "GET https://registry.physics.uni.edu/v2/ failed",
                "GET https://<host>/v2/ failed",
            ),
            ("http://build-box:5000/v2/", "http://<host>:5000/v2/"),
            ("WSS://box.acme.app:8443", "WSS://<host>:8443"),
            ("https://ghcr.io/v2/", "https://ghcr.io/v2/"),
            ("http://localhost:3211/x", "http://localhost:3211/x"),
            ("http://192.168.64.45:3211/x", "http://192.168.64.45:3211/x"),
            ("docker://ubuntu:24.04", "docker://ubuntu:24.04"),
        ] {
            assert_eq!(redact(raw), want, "{raw}");
            assert_eq!(redact(want), want, "again: {want}");
        }
    }

    #[test]
    fn hides_machine_names_it_is_told() {
        let names = vec!["Francescos-MacBook-Pro".to_string(), "x".to_string()];
        assert_eq!(
            redact_with("host francescos-macbook-pro said no; x stays", &names),
            "host <computer> said no; x stays"
        );
    }

    #[test]
    fn keeps_the_apps_words_for_this_machine() {
        // The machine row is named "This Mac" ("This PC", "This computer"),
        // so it is among the names to hide. The phrase stays: it names no one.
        for phrase in ["This Mac", "This PC", "This machine", "This machine"] {
            let names = vec![phrase.to_string(), "Studio".to_string()];
            assert_eq!(
                redact_with(&format!("{phrase} can't reach Studio."), &names),
                format!("{phrase} can't reach <computer>."),
            );
            assert_eq!(
                redact_with(&format!("{} can't reach it", phrase.to_uppercase()), &names),
                format!("{} can't reach it", phrase.to_uppercase()),
            );
        }
        // A real name that is part of the phrase (`Mac`) is still hidden
        // elsewhere, but not inside "This Mac".
        let names = vec!["Mac".to_string()];
        assert_eq!(
            redact_with("This Mac lost Mac and my mac", &names),
            "This Mac lost <computer> and my <computer>"
        );
        // A name that contains the phrase and more is hidden whole.
        let names = vec!["This Mac (Maya)".to_string()];
        assert_eq!(
            redact_with("on This Mac (Maya) and This Mac", &names),
            "on <computer> and This Mac"
        );
        // Longer words that start like the phrase are not the phrase.
        let names = vec!["This MacBook-Pro".to_string()];
        assert_eq!(
            redact_with("This MacBook-Pro is offline", &names),
            "<computer> is offline"
        );
        // Overlapping names become one marker.
        let names = vec!["Studio".to_string(), "Studio Mini".to_string()];
        assert_eq!(redact_with("Studio Mini slept", &names), "<computer> slept");
    }

    #[test]
    fn the_report_keeps_this_mac_and_hides_real_names() {
        let mut i = input();
        i.error = "This Mac can't reach Studio-7: connection refused".into();
        i.shown = Some("This Mac can't reach Francescos-Mac-Studio.".into());
        i.names = vec![
            "This Mac".into(),
            "Francescos-Mac-Studio".into(),
            "Studio-7".into(),
        ];
        let r = create_report(&i);
        assert_eq!(
            r.parts[1].text,
            "This Mac can't reach <computer>: connection refused\n\n\
             The app showed: This Mac can't reach <computer>."
        );
        // The second pass, on what the person sends, agrees.
        let mail = report_mailto(&send_of(&r), &i.names);
        assert!(mail_field(&mail, "body").contains("This Mac can't reach <computer>"));
    }

    fn input() -> CreateReportInput {
        CreateReportInput {
            error: concat!(
                "container engine: pull ghcr.io/me/private:1: pull access denied for \
                    ghcr.io/me/private, token gh",
                "p_abcdefghijklmnopqrstuvwxyz0123456789 \
                    (maya@example.com, /Users/maya/.cua)"
            )
            .into(),
            shown: Some("Could not download the image.".into()),
            phase: "pulling".into(),
            os: "linux".into(),
            provider: "local".into(),
            kind: Some("container".into()),
            image: Some("ghcr.io/me/private:1".into()),
            gpu: false,
            elapsed_ms: Some(42_000),
            about: Some(AboutInput {
                platform: "macos".into(),
                version: "0.4.0".into(),
                build: "0.4.0.200".into(),
                os: "macOS 26.0 (arm64)".into(),
                ..AboutInput::default()
            }),
            names: vec!["Studio".into()],
        }
    }

    #[test]
    fn the_report_is_redacted_and_names_the_failure() {
        let r = create_report(&input());
        assert_eq!(r.error_kind, "image_pull_auth");
        assert_eq!(
            r.subject,
            "Spaces: Linux container create failed (image_pull_auth)"
        );
        let ids: Vec<&str> = r.parts.iter().map(|p| p.id.as_str()).collect();
        assert_eq!(ids, ["details", "error", "environment"]);
        let all: String = r.parts.iter().map(|p| p.text.as_str()).collect();
        for leak in ["ghp_", "maya", "/Users/"] {
            assert!(!all.contains(leak), "{leak} in {all}");
        }
        assert!(
            r.parts[0]
                .text
                .contains("Failed while: downloading the image")
        );
        assert!(r.parts[0].text.contains("Time to failure: 42 s"));
        assert!(
            r.parts[1]
                .text
                .contains("The app showed: Could not download the image.")
        );
        assert_eq!(
            r.parts[2].text,
            "Cua Spaces for macOS 0.4.0 (0.4.0.200)\nmacOS 26.0 (arm64)"
        );
        assert!(!r.intro.contains('\u{2014}'), "no em dashes in UI copy");
        // One "Send" in the sheet's copy: the one in the mail app.
        assert_eq!(r.send_label, "Open email");
        assert_eq!(r.intro.matches("Send").count(), 1, "{}", r.intro);
        assert!(r.intro.contains("press Send there"), "{}", r.intro);
        // The sheet says where it goes: an email to Cua support.
        assert!(
            r.intro
                .contains("email to Cua support (support@trycua.com)")
        );
        for public in ["public", "GitHub", "issue"] {
            assert!(!r.intro.contains(public), "{public} in {}", r.intro);
        }
    }

    /// The query value `name` of a `mailto:` link, decoded (line breaks as `\n`).
    fn mail_field(url: &str, name: &str) -> String {
        let query = url.split_once('?').expect("a query").1;
        let raw = query
            .split('&')
            .find_map(|kv| kv.strip_prefix(&format!("{name}=")))
            .unwrap_or_else(|| panic!("no {name} in {url}"));
        let mut bytes = Vec::new();
        let mut it = raw.bytes();
        while let Some(b) = it.next() {
            if b == b'%' {
                let hex: Vec<u8> = it.by_ref().take(2).collect();
                bytes.push(u8::from_str_radix(std::str::from_utf8(&hex).unwrap(), 16).unwrap());
            } else {
                bytes.push(b);
            }
        }
        String::from_utf8(bytes).unwrap().replace("\r\n", "\n")
    }

    fn body_len(url: &str) -> usize {
        url.split_once("&body=").expect("a body").1.len()
    }

    fn send_of(r: &CreateReport) -> ReportSend {
        ReportSend {
            subject: r.subject.clone(),
            parts: r.parts.clone(),
        }
    }

    #[test]
    fn the_link_is_a_private_email_with_only_the_kept_parts_redacted_again() {
        let r = create_report(&input());
        let mut send = send_of(&r);
        // The person left the environment out and pasted a secret in.
        send.parts.retain(|p| p.id != "environment");
        send.parts[1].text.push_str(concat!(
            "\nmy token=gh",
            "p_zzzzzzzzzzzzzzzzzzzzzzzzzzzzzz9 at sam@example.com"
        ));
        let url = report_mailto(&send, &[]);
        assert!(url.starts_with(
            "mailto:support@trycua.com?subject=Spaces%3A%20Linux%20container%20create%20failed"
        ));
        assert!(!url.contains("github"), "no GitHub address in {url}");
        for leak in ["ghp_", "sam%40example.com", "maya"] {
            assert!(!url.contains(leak), "{leak} in {url}");
        }
        assert!(url.contains("token%3D%3Credacted%3E"));
        assert!(url.contains("%0D%0A"), "line breaks follow RFC 6068");
        let body = mail_field(&url, "body");
        assert!(body.contains("What was created\nSpace: Linux container"));
        assert!(body.contains("Error\n"));
        assert!(body.contains("token=<redacted> at <email>"));
        assert!(
            !body.contains("App and system"),
            "a part left out stays out"
        );
        assert_eq!(
            mail_field(&url, "subject"),
            "Spaces: Linux container create failed (image_pull_auth)"
        );
    }

    #[test]
    fn a_long_error_is_cut_and_the_rest_of_the_report_stays() {
        let r = create_report(&input());
        let mut send = send_of(&r);
        send.parts[1].text = "word ".repeat(2000);
        let url = report_mailto(&send, &[]);
        assert!(body_len(&url) <= BODY_MAX, "{} chars", body_len(&url));
        let body = mail_field(&url, "body");
        assert!(body.contains("[cut: too long for an email link]"));
        assert!(body.contains("Space: Linux container"), "details stay");
        assert!(body.contains("Cua Spaces for macOS"), "environment stays");
        assert!(body.contains("word word"), "the start of the error stays");
    }

    #[test]
    fn a_report_that_fits_is_not_cut() {
        let url = report_mailto(&send_of(&create_report(&input())), &[]);
        assert!(body_len(&url) <= BODY_MAX);
        assert!(!mail_field(&url, "body").contains("[cut"));
    }

    #[test]
    fn the_whole_body_is_cut_when_the_other_parts_are_too_long() {
        let r = create_report(&input());
        let mut send = send_of(&r);
        send.parts[0].text = "é ".repeat(3000);
        let url = report_mailto(&send, &[]);
        assert!(body_len(&url) <= BODY_MAX, "{} chars", body_len(&url));
        assert!(mail_field(&url, "body").ends_with("[cut: too long for an email link]"));
    }

    #[test]
    fn the_subject_is_one_short_line() {
        let mut send = send_of(&create_report(&input()));
        send.subject = format!("first line\r\nBcc: x@example.com {}", "long ".repeat(100));
        let url = report_mailto(&send, &[]);
        let subject = mail_field(&url, "subject");
        assert!(!subject.contains('\n') && !subject.contains('\r'));
        assert!(subject.chars().count() <= SUBJECT_MAX);
        assert!(subject.starts_with("first line Bcc: <email>"), "{subject}");
        send.subject = "  ".into();
        assert_eq!(
            mail_field(&report_mailto(&send, &[]), "subject"),
            "Spaces: create failed"
        );
    }

    /// Errors quote whole requests and configs, so a secret comes in every
    /// notation: none of these may reach the email.
    #[test]
    fn hides_secrets_in_every_notation() {
        for (raw, want) in [
            (
                r#"{"status":401,"token":"hunter2"}"#,
                r#"{"status":401,"token":"<redacted>"}"#,
            ),
            (
                r#"{"accessToken":"abc","user":"x"}"#,
                r#"{"accessToken":"<redacted>","user":"x"}"#,
            ),
            (
                r#"{\"clientSecret\":\"abc\",\"n\":1}"#,
                r#"{\"clientSecret\":\"<redacted>\",\"n\":1}"#,
            ),
            (
                r#""password": "two words", next"#,
                r#""password": "<redacted>", next"#,
            ),
            (r#"password="a\"b c" next"#, r#"password="<redacted>" next"#),
            ("password = hunter2 next", "password = <redacted> next"),
            ("a=1,token=x", "a=1,token=<redacted>"),
            ("user=me;pwd=x", "user=me;pwd=<redacted>"),
            (
                "secret_key=x access_key: y",
                "secret_key=<redacted> access_key: <redacted>",
            ),
            ("passphrase: x", "passphrase: <redacted>"),
            ("Authorization: Token abc", "Authorization: <redacted>"),
            (
                r#""Authorization": "Bearer abc" sent"#,
                r#""Authorization": "Bearer <redacted>" sent"#,
            ),
            (
                "Cookie: a=b; c=d\nnext line",
                "Cookie: <redacted>\nnext line",
            ),
            ("Set-Cookie: sid=1; Path=/", "Set-Cookie: <redacted>"),
            ("--token hunter2 failed", "--token <redacted> failed"),
            (
                "curl -H 'Authorization: Token a b' https://ghcr.io",
                "curl -H 'Authorization: <redacted>' https://ghcr.io",
            ),
            (
                r#"{"credentials": {"user": "a", "key": ["b"]}, "n": 1}"#,
                r#"{"credentials": <redacted>, "n": 1}"#,
            ),
            (
                "client_secret=a&b&code=1",
                "client_secret=<redacted>&code=1",
            ),
            ("token=\"cut off", "token=\"<redacted>"),
            (
                "token=\u{e9}t\u{e9} \u{2014} ok",
                "token=<redacted> \u{2014} ok",
            ),
        ] {
            assert_eq!(redact(raw), want, "{raw}");
        }
    }

    #[test]
    fn hides_hosts_addresses_and_tokens_inside_other_text() {
        for (raw, want) in [
            ("addr=203.0.113.9:443", "addr=<ip>:443"),
            (
                r#"{"host":"box.example.com","ip":"203.0.113.9"}"#,
                r#"{"host":"<host>","ip":"<ip>"}"#,
            ),
            ("dial [2606:4700::1111]:443", "dial [<ip>]:443"),
            ("from 2606:4700::1111, refused", "from <ip>, refused"),
            ("by=maya@example.com", "by=<email>"),
            (
                concat!("https://ghcr.io/hook/gh", "p_abcdefghijkl0123/x"),
                "https://ghcr.io/hook/<redacted>/x",
            ),
            (r"C:\\Users\\sam\\AppData", r"~\\AppData"),
            (
                r"open C:\Users\Maya Lee\x.log failed",
                r"open ~\x.log failed",
            ),
            (r"C:\Users\sam is full", r"~ is full"),
            (
                "https://me:p=a,b@ghcr.io/v2",
                "https://<redacted>@ghcr.io/v2",
            ),
            (
                "proxy me:p;w@10.0.0.2:8080",
                "proxy <redacted>@10.0.0.2:8080",
            ),
        ] {
            assert_eq!(redact(raw), want, "{raw}");
        }
    }

    #[test]
    fn keeps_what_only_looks_like_a_secret_or_an_address() {
        for raw in [
            "std::io::Error at src/main.rs:12:5",
            "session ended after 12:30:45",
            "the token expired; sign in again",
            "listening on [::1]:3211 and fe80::1",
            "tokens=12 max_tokens: 4096",
            r#"{"code":"unauthorized","image":"ghcr.io/trycua/linux:24.04"}"#,
        ] {
            assert_eq!(redact(raw), raw, "{raw}");
        }
    }

    /// Redacting twice (the sheet, then the send) changes nothing more.
    #[test]
    fn redacting_again_changes_nothing() {
        for raw in [
            r#"{"token":"hunter2","host":"box.example.com"}"#,
            "Authorization: Bearer abc",
            "password = x by=maya@example.com https://u:p@box.example.com/v2?sig=x",
        ] {
            let once = redact(raw);
            assert_eq!(redact(&once), once, "{raw}");
        }
    }

    /// The text is whatever failed: no order of quotes, escapes, brackets
    /// and separators may panic.
    #[test]
    fn any_order_of_punctuation_is_read() {
        let parts = [
            "token",
            "Authorization",
            "Bearer",
            "--pass",
            "=",
            ":",
            "://",
            "\"",
            "'",
            "\\",
            "{",
            "]",
            "&a=",
            "@",
            "\u{e9}",
            " ",
            "\n",
            "<redacted>",
            "C:\\Users\\",
        ];
        for a in parts {
            for b in parts {
                for c in parts {
                    for d in parts {
                        redact(&[a, b, c, d].concat());
                    }
                }
            }
        }
    }
}
