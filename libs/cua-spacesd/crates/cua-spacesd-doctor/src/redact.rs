// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Keeps secrets out of reports, which are printed, archived and shared:
//! the access token, side-channel tickets and passwords in URLs. Messages
//! quote whatever a program or a transport error said, so every check goes
//! through here rather than each check guarding its own text.

use std::sync::OnceLock;

use cua_spacesd_client::diagnose::Check;
use regex::Regex;

const REDACTED: &str = "[redacted]";

/// `text` without the token, tickets and URL credentials.
pub fn text(text: &str, token: Option<&str>) -> String {
    static URLS: OnceLock<(Regex, Regex)> = OnceLock::new();
    let (query, userinfo) = URLS.get_or_init(|| {
        (
            Regex::new(r#"(?i)([?&](?:ticket|token|access_token)=)[^&\s"'<>)\]}]+"#)
                .expect("valid pattern"),
            Regex::new(r"(://)[^/?#@\s]+@").expect("valid pattern"),
        )
    });
    let text = match token.map(str::trim).filter(|t| !t.is_empty()) {
        Some(token) => text.replace(token, REDACTED),
        None => text.to_owned(),
    };
    let text = query.replace_all(&text, format!("${{1}}{REDACTED}"));
    userinfo
        .replace_all(&text, format!("${{1}}{REDACTED}@"))
        .into_owned()
}

/// Redacts everything `check` says.
pub fn check(check: &mut Check, token: Option<&str>) {
    check.message = text(&check.message, token);
    check.remediation = text(&check.remediation, token);
    for value in check.facts.values_mut() {
        *value = text(value, token);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cua_spacesd_client::diagnose::Status;

    #[test]
    fn tokens_tickets_and_url_passwords_are_removed() {
        assert_eq!(
            text("bad token s3cret (s3cret)", Some("s3cret\n")),
            "bad token [redacted] ([redacted])"
        );
        assert_eq!(
            text(
                "WebSocket ws://127.0.0.1:1/volume?ticket=abc-1.2&x=1: refused",
                None
            ),
            "WebSocket ws://127.0.0.1:1/volume?ticket=[redacted]&x=1: refused"
        );
        assert_eq!(
            text("cannot reach http://me:pw@host:1/", None),
            "cannot reach http://[redacted]@host:1/"
        );
        for plain in ["see a@b.c", "http://h/x?y=1", "ticket=, token from file /x"] {
            assert_eq!(text(plain, Some("")), plain);
        }
    }

    #[test]
    fn every_text_of_a_check_is_covered() {
        let mut c = Check::new("a.b", Status::Fail, "m tok-1")
            .fix("f tok-1")
            .fact("k", "v tok-1");
        check(&mut c, Some("tok-1"));
        assert!(!format!("{c:?}").contains("tok-1"), "{c:?}");
    }
}
