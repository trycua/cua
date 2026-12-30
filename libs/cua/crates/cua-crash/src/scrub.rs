//! Pure scrubbing of events before they leave the machine.
//!
//! Hard rules: exception values and messages are cleared (they can carry
//! Space names, file names, emails); the user, request bodies and headers,
//! breadcrumbs, contexts and the host name are dropped; every string that
//! remains loses home folder prefixes (`~`), emails (`[email]`) and
//! token-shaped secrets (`[redacted]`), the names of tags and extras
//! included, and so does a value under a name such as `token` or `password`;
//! URLs lose query strings and fragments.

use std::sync::LazyLock;

use regex_lite::Regex;
use sentry::protocol::{DebugImage, Event, Frame, Stacktrace};
use serde_json::Value;

/// What a redacted secret is replaced with.
const REDACTED: &str = "[redacted]";

/// JWT-shaped strings: a base64url JSON header (`eyJ`), a payload and a
/// signature (which may be empty for unsigned tokens).
static JWT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\beyJ[A-Za-z0-9_-]{4,}\.[A-Za-z0-9_-]{4,}\.[A-Za-z0-9_-]*").unwrap()
});

/// `Bearer <credential>` as it appears in an Authorization header.
static BEARER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\b(bearer\s+)[A-Za-z0-9._~+/=-]{8,}").unwrap());

/// AWS access key ids (long-lived and temporary) and the other IAM id kinds.
static AWS_KEY_ID: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\b(?:AKIA|ASIA|AGPA|AIDA|AROA|ANPA|ANVA|AIPA|ABIA|ACCA)[A-Z0-9]{16}\b").unwrap()
});

/// A long base64, base64url or hex value after `token`, `key`, `secret` or
/// `password` (any prefix such as `api_key` or `aws_secret_access_key`) and
/// `=` or `:`, bare, quoted, or as a JSON string.
static KEYED_SECRET: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?i)\b([a-z0-9_.-]*(?:token|key|secret)[a-z0-9_-]*["']?\s*[=:]\s*["']?)[A-Za-z0-9+/_~.=-]{16,}"#,
    )
    .unwrap()
});

/// `password=` secrets are shorter than API tokens, so the bar is lower.
static KEYED_PASSWORD: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?i)\b([a-z0-9_.-]*(?:password|passwd)[a-z0-9_-]*["']?\s*[=:]\s*["']?)[^\s"'&,;)}\]]{8,}"#,
    )
    .unwrap()
});

/// Replaces token-shaped strings with `[redacted]`: JWTs, `Bearer`
/// credentials, AWS access key ids, and long secrets after `token=`,
/// `key=`, `secret=` and `password=` (also with `:`). Runs on every string
/// that leaves the machine, as part of [`scrub_text_with_home`].
pub fn scrub_secrets(s: &str) -> String {
    let s = JWT.replace_all(s, REDACTED);
    let s = BEARER.replace_all(&s, format!("${{1}}{REDACTED}").as_str());
    let s = AWS_KEY_ID.replace_all(&s, REDACTED);
    let s = KEYED_SECRET.replace_all(&s, format!("${{1}}{REDACTED}").as_str());
    KEYED_PASSWORD
        .replace_all(&s, format!("${{1}}{REDACTED}").as_str())
        .into_owned()
}

/// `value`, stored under `name`: what a text `name=value` would have
/// redacted goes as a whole, since here it is known where the value ends (a
/// password may hold spaces and commas).
fn scrub_value(name: &str, value: &str, home: Option<&str>) -> String {
    let named = |rule: &Regex, value: &str| {
        rule.find(&format!("{name}={value}"))
            .is_some_and(|m| m.start() <= name.len())
    };
    let password = value.chars().count() >= 8 && named(&KEYED_PASSWORD, "xxxxxxxx");
    if password || named(&KEYED_SECRET, value) {
        return REDACTED.into();
    }
    scrub_text_with_home(value, home)
}

/// Marker directories whose next path segment is a user name.
const HOME_PARENTS: [&str; 3] = ["/Users/", "/home/", "\\Users\\"];

/// [`scrub_text_with_home`] with no extra home folder.
pub fn scrub_text(s: &str) -> String {
    scrub_text_with_home(s, None)
}

/// Replaces home folder prefixes (`/Users/<x>`, `/home/<x>`,
/// `C:\Users\<x>`, and `home` itself) with `~` and emails with `[email]`.
pub fn scrub_text_with_home(s: &str, home: Option<&str>) -> String {
    let out = match home.map(|h| h.trim_end_matches(['/', '\\'])) {
        Some(h) if h.len() > 1 => replace_home(s, h),
        _ => s.to_string(),
    };
    scrub_emails(&scrub_home_dirs(&scrub_secrets(&out)))
}

/// `home` as `~`, only where it is a whole folder: with `/Users/al` as home,
/// `/Users/alice/x` is someone else's (and would become `~ice/x`, which no
/// later rule recognises).
fn replace_home(s: &str, home: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut last = 0;
    for (i, _) in s.match_indices(home) {
        let end = i + home.len();
        if s[end..].chars().next().is_none_or(ends_home) {
            out.push_str(&s[last..i]);
            out.push('~');
            last = end;
        }
    }
    out.push_str(&s[last..]);
    out
}

fn is_sep(c: char) -> bool {
    matches!(c, '/' | '\\') || c.is_whitespace() || matches!(c, '"' | '\'' | ':' | ',' | ')')
}

/// Whether `c` after a home folder ends it: a separator, or a mark that
/// closes or follows a path in a text.
fn ends_home(c: char) -> bool {
    is_sep(c) || matches!(c, '<' | '>' | ']' | '{' | '}' | '|' | ';' | '?' | '#' | '`')
}

/// The length of the user name that starts `s` (the text after `/Users/`).
/// Windows user names may hold spaces and apostrophes, so the name runs to the
/// next path separator; it ends at the first space only where no separator
/// follows in the same path.
fn user_name_len(s: &str) -> usize {
    let mut space = None;
    let mut before = None;
    for (i, c) in s.char_indices() {
        let next = s[i + c.len_utf8()..].chars().next();
        match c {
            // A separator after a space starts another path.
            '/' | '\\' if before.is_some_and(char::is_whitespace) => return space.unwrap_or(i),
            '/' | '\\' => return i,
            // Inside a name, as in `O'Brien`.
            '\'' if before.is_some_and(char::is_alphanumeric)
                && next.is_some_and(char::is_alphanumeric) => {}
            c if c.is_control() || (is_sep(c) && !c.is_whitespace()) => {
                return space.unwrap_or(i);
            }
            c if c.is_whitespace() => space = space.or(Some(i)),
            _ => {}
        }
        before = Some(c);
    }
    space.unwrap_or(s.len())
}

fn scrub_home_dirs(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    loop {
        let hit = HOME_PARENTS
            .iter()
            .filter_map(|m| find_ci(rest, m).map(|i| (i, m.len())))
            .min_by_key(|(i, _)| *i);
        let Some((i, mlen)) = hit else {
            out.push_str(rest);
            return out;
        };
        // Separators may be doubled: a Windows path in JSON or `{:?}` output.
        let after = rest[i + mlen..].trim_start_matches(['/', '\\']);
        let seg_len = user_name_len(after);
        if seg_len == 0 {
            out.push_str(&rest[..rest.len() - after.len()]);
            rest = after;
            continue;
        }
        let mut head = &rest[..i];
        // A Windows drive prefix (`C:`) belongs to the home folder.
        let drive = head.trim_end_matches(['/', '\\']);
        let b = drive.as_bytes();
        if mlen == 7
            && b.len() >= 2
            && b[b.len() - 1] == b':'
            && b[b.len() - 2].is_ascii_alphabetic()
        {
            head = &drive[..drive.len() - 2];
        }
        out.push_str(head);
        out.push('~');
        rest = &after[seg_len..];
    }
}

/// Case-insensitive (ASCII) find of an ASCII `needle`.
fn find_ci(hay: &str, needle: &str) -> Option<usize> {
    let (h, n) = (hay.as_bytes(), needle.as_bytes());
    if n.len() > h.len() {
        return None;
    }
    (0..=h.len() - n.len()).find(|&i| h[i..i + n.len()].eq_ignore_ascii_case(n))
}

fn scrub_emails(s: &str) -> String {
    if !s.contains('@') {
        return s.to_string();
    }
    let local_ok = |c: char| c.is_alphanumeric() || "._%+-".contains(c);
    let domain_ok = |c: char| c.is_alphanumeric() || ".-".contains(c);
    let mut out = String::with_capacity(s.len());
    let mut last = 0;
    for (at, _) in s.match_indices('@') {
        if at < last {
            continue;
        }
        let start = s[last..at]
            .char_indices()
            .rev()
            .take_while(|(_, c)| local_ok(*c))
            .last()
            .map_or(at, |(i, _)| last + i);
        let tail = &s[at + 1..];
        let dlen = tail.find(|c: char| !domain_ok(c)).unwrap_or(tail.len());
        let domain = tail[..dlen].trim_end_matches(['.', '-']);
        if start < at && domain.contains('.') && !domain.starts_with('.') {
            out.push_str(&s[last..start]);
            out.push_str("[email]");
            last = at + 1 + domain.len();
        }
    }
    out.push_str(&s[last..]);
    out
}

/// A URL without credentials, query string or fragment, and with its path
/// scrubbed. Anything that does not parse is returned as scrubbed text cut
/// at the first `?` or `#`.
pub fn scrub_url(url: &str, home: Option<&str>) -> String {
    let cut = url.split(['?', '#']).next().unwrap_or("");
    let no_creds = match cut.split_once("://") {
        Some((scheme, rest)) => {
            let (authority, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
            let host = authority.rsplit('@').next().unwrap_or(authority);
            format!("{scheme}://{host}{path}")
        }
        None => cut.to_string(),
    };
    scrub_text_with_home(&no_creds, home)
}

fn scrub_opt(s: &mut Option<String>, home: Option<&str>) {
    if let Some(v) = s {
        *v = scrub_text_with_home(v, home);
    }
}

/// Scrubs `v`, stored under `name`, and the names inside it.
fn scrub_json(name: &str, v: &mut Value, home: Option<&str>) {
    match v {
        Value::String(s) => *s = scrub_value(name, s, home),
        Value::Number(n) => {
            // A password may be all digits.
            let text = n.to_string();
            let clean = scrub_value(name, &text, home);
            if clean != text {
                *v = Value::String(clean);
            }
        }
        Value::Array(a) => a.iter_mut().for_each(|x| scrub_json(name, x, home)),
        Value::Object(m) => {
            *m = std::mem::take(m)
                .into_iter()
                .map(|(k, mut x)| {
                    scrub_json(&k, &mut x, home);
                    (scrub_text_with_home(&k, home), x)
                })
                .collect();
        }
        _ => {}
    }
}

fn scrub_frame(f: &mut Frame, home: Option<&str>) {
    scrub_opt(&mut f.filename, home);
    scrub_opt(&mut f.abs_path, home);
    scrub_opt(&mut f.package, home);
    // Function and module names are code, not user data, but run the same
    // pass in case a closure name embeds a path.
    scrub_opt(&mut f.function, home);
    scrub_opt(&mut f.symbol, home);
    scrub_opt(&mut f.module, home);
    f.pre_context.clear();
    f.post_context.clear();
    f.context_line = None;
    f.vars.clear();
}

fn scrub_stacktrace(st: &mut Option<Stacktrace>, home: Option<&str>) {
    if let Some(st) = st {
        st.frames.iter_mut().for_each(|f| scrub_frame(f, home));
        st.registers.clear();
    }
}

/// Applies every privacy rule to `event`. `home` is the actual home folder
/// of this process, if known.
pub fn scrub_event(mut event: Event<'static>, home: Option<&str>) -> Event<'static> {
    event.message = None;
    event.logentry = None;
    event.user = None;
    event.server_name = None;
    event.breadcrumbs.values.clear();
    event.contexts.clear();
    event.modules.clear();
    event.template = None;
    event.logger = None;
    scrub_opt(&mut event.culprit, home);
    scrub_opt(&mut event.transaction, home);
    event.fingerprint = event
        .fingerprint
        .iter()
        .map(|v| scrub_text_with_home(v, home).into())
        .collect();

    for ex in &mut event.exception.values {
        ex.value = None;
        ex.ty = scrub_text_with_home(&ex.ty, home);
        if let Some(m) = &mut ex.mechanism {
            m.description = None;
            m.help_link = None;
            m.data.clear();
        }
        scrub_opt(&mut ex.module, home);
        scrub_stacktrace(&mut ex.stacktrace, home);
        scrub_stacktrace(&mut ex.raw_stacktrace, home);
    }
    scrub_stacktrace(&mut event.stacktrace, home);
    for t in &mut event.threads.values {
        scrub_opt(&mut t.name, home);
        scrub_stacktrace(&mut t.stacktrace, home);
        scrub_stacktrace(&mut t.raw_stacktrace, home);
    }

    if let Some(req) = &mut event.request {
        if let Some(url) = &mut req.url {
            let clean = scrub_url(url.as_str(), home);
            if let Ok(u) = clean.parse() {
                *url = u;
            } else {
                req.url = None;
            }
        }
        req.query_string = None;
        req.cookies = None;
        req.data = None;
        req.headers.clear();
        req.env.clear();
    }

    event.tags = std::mem::take(&mut event.tags)
        .into_iter()
        .map(|(k, v)| (scrub_text_with_home(&k, home), scrub_value(&k, &v, home)))
        .collect();
    event.extra = std::mem::take(&mut event.extra)
        .into_iter()
        .map(|(k, mut v)| {
            scrub_json(&k, &mut v, home);
            (scrub_text_with_home(&k, home), v)
        })
        .collect();

    let meta = event.debug_meta.to_mut();
    meta.sdk_info = None;
    for img in &mut meta.images {
        match img {
            DebugImage::Symbolic(i) => {
                i.name = scrub_text_with_home(&i.name, home);
                scrub_opt(&mut i.debug_file, home);
            }
            DebugImage::Apple(i) => i.name = scrub_text_with_home(&i.name, home),
            DebugImage::Wasm(i) => {
                i.name = scrub_text_with_home(&i.name, home);
                i.code_file = scrub_text_with_home(&i.code_file, home);
                scrub_opt(&mut i.debug_file, home);
            }
            _ => {}
        }
    }
    event
}

#[cfg(test)]
mod tests {
    use super::*;
    use sentry::protocol::{Exception, Request, User, Values};

    #[test]
    fn home_paths_become_tilde() {
        assert_eq!(scrub_text("/Users/alice/Library/x.rs"), "~/Library/x.rs");
        assert_eq!(
            scrub_text("at /home/bob/.cargo/lib.rs:3"),
            "at ~/.cargo/lib.rs:3"
        );
        assert_eq!(scrub_text(r"C:\Users\Carol\AppData\x"), r"~\AppData\x");
        assert_eq!(scrub_text("/users/dave/x"), "~/x");
        assert_eq!(
            scrub_text_with_home("/opt/me/work/a.rs", Some("/opt/me")),
            "~/work/a.rs"
        );
        assert_eq!(scrub_text("/Users/"), "/Users/");
        assert_eq!(scrub_text("/usr/lib/libc.dylib"), "/usr/lib/libc.dylib");
        assert_eq!(scrub_text("/Users/a/x and /Users/b/y"), "~/x and ~/y");
    }

    /// Windows user names hold spaces: no part of one is left behind.
    #[test]
    fn a_user_name_with_spaces_leaves_nothing_behind() {
        for (input, want) in [
            (r"C:\Users\Jane Q Doe\AppData\x", r"~\AppData\x"),
            ("C:/Users/Jane Doe/x.rs:3", "~/x.rs:3"),
            (r"C:\Users\Pat O'Brien\x", r"~\x"),
            ("'/Users/jane' is gone", "'~' is gone"),
            ("in /Users/jane then stopped", "in ~ then stopped"),
            ("/Users/jane /opt/x", "~ /opt/x"),
            ("/Users/jane: no such file /opt/x", "~: no such file /opt/x"),
            ("/Users/jane\n/opt/x", "~\n/opt/x"),
        ] {
            assert_eq!(scrub_text(input), want, "{input}");
        }
    }

    /// A path printed with `{:?}` or as JSON has its separators doubled.
    #[test]
    fn an_escaped_windows_path_loses_the_user_name() {
        let path = r"C:\Users\Jane Doe\AppData\x.rs";
        for text in [
            format!("{path:?}"),
            serde_json::to_string(path).unwrap(),
            format!("{:?}", format!("{path:?}")),
        ] {
            let got = scrub_text(&text);
            assert!(!got.contains("Jane") && !got.contains("Doe"), "{got}");
            assert!(got.contains('~') && got.contains("AppData"), "{got}");
        }
        assert_eq!(scrub_text(r"C:\\Users\\Jane\\x"), r"~\\x");
        assert_eq!(scrub_text("/home//jane/x"), "~/x");
    }

    /// A home folder whose name starts another user's never cuts that name in
    /// half, which left the rest of it in the report.
    #[test]
    fn a_home_that_prefixes_another_user_leaks_nothing() {
        let al = Some("/Users/al");
        assert_eq!(scrub_text_with_home("/Users/alice/x.rs", al), "~/x.rs");
        assert_eq!(scrub_text_with_home("/Users/al/x.rs", al), "~/x.rs");
        assert_eq!(scrub_text_with_home("in /Users/al", al), "in ~");
        assert_eq!(
            scrub_text_with_home("/data/al/a /data/alice/b", Some("/data/al/")),
            "~/a /data/alice/b"
        );
    }

    #[test]
    fn every_other_string_of_an_event_is_scrubbed() {
        let mut ev = dirty();
        ev.fingerprint = vec!["/home/alice/x".into()].into();
        ev.exception.values[0].ty = "Bad</Users/alice/x>".into();
        ev.exception.values[0].mechanism = Some(sentry::protocol::Mechanism {
            ty: "panic".into(),
            description: Some("alice".into()),
            data: [("file".to_string(), "alice".into())].into(),
            ..Default::default()
        });
        let all = format!("{:?}", scrub_event(ev, None));
        assert!(!all.contains("alice"), "{all}");
    }

    #[test]
    fn emails_are_replaced() {
        assert_eq!(
            scrub_text("mail f.bonacci+x@trycua.com now"),
            "mail [email] now"
        );
        assert_eq!(scrub_text("<a@b.io>,c@d.org"), "<[email]>,[email]");
        assert_eq!(scrub_text("user@host"), "user@host");
        assert_eq!(scrub_text("@handle and a @ b"), "@handle and a @ b");
    }

    const JWT_SAMPLE: &str = "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiJ1c2VyLTEyMyJ9.c2lnbmF0dXJlX2J5dGVz";

    #[test]
    fn jwts_are_redacted() {
        assert_eq!(
            scrub_text(&format!("auth {JWT_SAMPLE} failed")),
            "auth [redacted] failed"
        );
        assert_eq!(
            scrub_text("eyJhbGciOiJub25lIn0.eyJzdWIiOiIxIn0."),
            "[redacted]"
        );
        assert_eq!(scrub_text("a.b.c and v1.2.3"), "a.b.c and v1.2.3");
    }

    #[test]
    fn bearer_credentials_are_redacted() {
        assert_eq!(
            scrub_text("Authorization: Bearer abc123DEF456ghi789"),
            "Authorization: Bearer [redacted]"
        );
        assert_eq!(scrub_text("bearer sk_live_0123456789"), "bearer [redacted]");
        assert_eq!(scrub_text("the bearer of news"), "the bearer of news");
    }

    #[test]
    fn keyed_secrets_are_redacted() {
        let b64 = "dGhpcyBpcyBhIHNlY3JldCB2YWx1ZQ==";
        let hex = "0123456789abcdef0123456789abcdef";
        for (input, want) in [
            (format!("token={b64}"), "token=[redacted]".to_string()),
            (
                format!("?api_key={hex}&x=1"),
                "?api_key=[redacted]&x=1".into(),
            ),
            (
                format!("client_secret: {hex}"),
                "client_secret: [redacted]".into(),
            ),
            (
                format!(r#"{{"access_token":"{b64}"}}"#),
                r#"{"access_token":"[redacted]"}"#.into(),
            ),
            (
                format!("aws_secret_access_key={b64}"),
                "aws_secret_access_key=[redacted]".into(),
            ),
            (
                "password=hunter2hunter2".into(),
                "password=[redacted]".into(),
            ),
            (
                "PASSWORD: 's3cr3t-pass'".into(),
                "PASSWORD: '[redacted]'".into(),
            ),
        ] {
            assert_eq!(scrub_text(&input), want);
        }
        // Short values and unrelated words stay.
        assert_eq!(scrub_text("key=abc and tokens=3"), "key=abc and tokens=3");
        assert_eq!(scrub_text("keyboard=layout"), "keyboard=layout");
    }

    #[test]
    fn aws_key_ids_are_redacted() {
        assert_eq!(
            scrub_text("id AKIAIOSFODNN7EXAMPLE and ASIAIOSFODNN7EXAMPLE."),
            "id [redacted] and [redacted]."
        );
        assert_eq!(scrub_text("AKIA short"), "AKIA short");
    }

    #[test]
    fn urls_lose_query_fragment_and_credentials() {
        assert_eq!(
            scrub_url("https://u:p@spaces.cua.ai/a/b?token=1&e=a@b.co#frag", None),
            "https://spaces.cua.ai/a/b"
        );
        assert_eq!(scrub_url("/Users/x/f?y=1", None), "~/f");
    }

    /// `password=...` in a text is redacted; the same pair as structured data
    /// must be too.
    #[test]
    fn values_under_a_secret_name_are_redacted() {
        let hex = "0123456789abcdef0123";
        let mut ev = Event::default();
        ev.tags.insert("api_key".into(), hex.into());
        ev.extra.insert("token".into(), hex.into());
        ev.extra.insert(
            "config".into(),
            serde_json::json!({
                "accessToken": hex,
                "password": "hunter2!hunter2",
                "client_secrets": [hex],
                "db_passwd": 1234567890,
                "vnc_password": "a horse, a (long) one",
                "key": "abc",
                "count": 1234567890,
                "note": "from /home/bob/x with token=0123456789abcdef0123",
                "digest": hex,
            }),
        );
        let ev = scrub_event(ev, None);
        assert_eq!(ev.tags["api_key"], REDACTED);
        assert_eq!(ev.extra["token"], REDACTED);
        let config = &ev.extra["config"];
        assert_eq!(config["accessToken"], REDACTED);
        assert_eq!(config["password"], REDACTED);
        assert_eq!(config["client_secrets"][0], REDACTED);
        assert_eq!(config["db_passwd"], REDACTED);
        assert_eq!(config["vnc_password"], REDACTED);
        // As in a text: short values and other names stay.
        assert_eq!(config["key"], "abc");
        assert_eq!(config["count"], 1234567890);
        assert_eq!(config["note"], "from ~/x with token=[redacted]");
        assert_eq!(config["digest"], hex);
    }

    /// A map keyed by path or account names the user as much as its values.
    #[test]
    fn names_of_tags_and_extras_are_scrubbed() {
        let mut ev = Event::default();
        ev.tags.insert("/home/alice/x".into(), "1".into());
        ev.extra.insert("alice@example.com".into(), 1.into());
        ev.extra.insert(
            "sizes".into(),
            serde_json::json!([{"/home/alice/a.txt": {"alice@example.com": 3}}]),
        );
        let ev = scrub_event(ev, None);
        assert_eq!(ev.tags["~/x"], "1");
        assert_eq!(ev.extra["[email]"], 1);
        assert_eq!(ev.extra["sizes"][0]["~/a.txt"]["[email]"], 3);
        assert!(!format!("{ev:?}").contains("alice"));
    }

    /// A home folder outside the usual places is only known by its path, so
    /// whatever closes it must count as its end.
    #[test]
    fn a_home_elsewhere_is_replaced_before_any_closing_mark() {
        let home = Some("/data/alice");
        for (open, close) in [("<", ">"), ("[", "]"), ("{", "}"), ("`", "`"), ("", ";")] {
            assert_eq!(
                scrub_text_with_home(&format!("{open}/data/alice{close}"), home),
                format!("{open}~{close}")
            );
        }
        assert_eq!(scrub_text_with_home("/data/alice2", home), "/data/alice2");
        assert_eq!(scrub_text_with_home("/data/alice-b", home), "/data/alice-b");
    }

    fn dirty() -> Event<'static> {
        let mut ev = Event {
            message: Some("boom in Space acme-secrets".into()),
            server_name: Some("Francescos-MacBook.local".into()),
            user: Some(User {
                ip_address: Some("1.2.3.4".parse().unwrap()),
                email: Some("a@b.co".into()),
                ..Default::default()
            }),
            request: Some(Request {
                url: Some("https://x.test/p?q=secret#f".parse().unwrap()),
                query_string: Some("q=secret".into()),
                headers: [("Cookie".to_string(), "s=1".to_string())].into(),
                ..Default::default()
            }),
            exception: Values::from(vec![Exception {
                ty: "panic".into(),
                value: Some("failed to open /Users/alice/Secret Space.txt".into()),
                stacktrace: Some(Stacktrace {
                    frames: vec![Frame {
                        filename: Some("/Users/alice/src/lib.rs".into()),
                        abs_path: Some("/Users/alice/src/lib.rs".into()),
                        function: Some("run".into()),
                        context_line: Some("let k = 1;".into()),
                        ..Default::default()
                    }],
                    ..Default::default()
                }),
                ..Default::default()
            }]),
            ..Default::default()
        };
        ev.tags.insert("path".into(), "/home/bob/x a@b.co".into());
        ev.extra
            .insert("n".into(), serde_json::json!({"p": ["/Users/zed/q"]}));
        ev.extra.insert(
            "auth".into(),
            serde_json::json!({"h": format!("Bearer {}", "A".repeat(20)), "j": JWT_SAMPLE}),
        );
        ev.tags
            .insert("aws".into(), "AKIAIOSFODNN7EXAMPLE".to_string());
        ev.exception.values[0].stacktrace.as_mut().unwrap().frames[0].function =
            Some("run?token=0123456789abcdef0123".into());
        ev
    }

    #[test]
    fn event_is_scrubbed() {
        let ev = scrub_event(dirty(), None);
        assert!(ev.message.is_none() && ev.logentry.is_none());
        assert!(ev.server_name.is_none());
        assert!(ev.user.is_none());
        assert_eq!(ev.exception.values[0].value, None);
        assert_eq!(ev.exception.values[0].ty, "panic");
        let f = &ev.exception.values[0].stacktrace.as_ref().unwrap().frames[0];
        assert_eq!(f.filename.as_deref(), Some("~/src/lib.rs"));
        assert_eq!(f.abs_path.as_deref(), Some("~/src/lib.rs"));
        assert_eq!(f.function.as_deref(), Some("run?token=[redacted]"));
        assert!(f.context_line.is_none());
        let r = ev.request.clone().unwrap();
        assert_eq!(r.url.clone().unwrap().as_str(), "https://x.test/p");
        assert!(r.query_string.is_none() && r.headers.is_empty());
        assert_eq!(ev.tags["path"], "~/x [email]");
        assert_eq!(ev.extra["n"]["p"][0], "~/q");
        assert_eq!(ev.extra["auth"]["h"], "Bearer [redacted]");
        assert_eq!(ev.extra["auth"]["j"], "[redacted]");
        assert_eq!(ev.tags["aws"], "[redacted]");
        let all = format!("{ev:?}");
        for needle in [
            "alice",
            "bob",
            "zed",
            "secret",
            "MacBook",
            "a@b.co",
            "eyJ",
            "AKIA",
            "0123456789abcdef0123",
        ] {
            assert!(!all.contains(needle), "{needle} leaked: {all}");
        }
    }
}
