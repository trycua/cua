// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Only publish fields built here. A browser may put a full navigation URL
//! in a tab name, even when the address field itself is empty.

use cua_driver_contract::BrowserPage;

pub(super) fn private_marker(label: &str) -> bool {
    let lower = label.to_lowercase();
    // Identifiers can be camelCase. Labels may have punctuation or a count.
    [
        "incognito",
        "incógnito",
        "inprivate",
        "privatebrowsing",
        "privatewindow",
        "privatemode",
        "privateindicator",
        "guestprofile",
        "guestmode",
        "guestwindow",
        "modo invitado",
        "navigation privée",
        "navegación privada",
        "navegação privada",
        "janela privativa",
        "modo anônimo",
        "navegação anônima",
        "التصفح المتخفي",
        "गुप्त",
        "privates fenster",
        "privater modus",
        "im gastmodus",
        "finestra privata",
        "privévenster",
        "приватн",
        "инкогнито",
        "гостев",
        "无痕",
        "無痕",
        "访客",
        "訪客",
        "隐私浏览",
        "私密瀏覽",
        "シークレット",
        "プライベート",
        "ゲスト",
        "시크릿",
        "게스트",
    ]
    .iter()
    .any(|marker| lower.contains(marker))
        || lower.split(|c: char| !c.is_alphanumeric()).any(|word| {
            matches!(
                word,
                "private"
                    | "guest"
                    | "privat"
                    | "privée"
                    | "privada"
                    | "privato"
                    | "gast"
                    | "invité"
                    | "invitado"
                    | "ospite"
                    | "anônimo"
                    | "anônima"
                    | "visitante"
                    | "convidado"
                    | "ضيف"
            )
        })
}

/// Chromium can append a localized mode after the browser name only on
/// the accessibility frame. A mode we don't recognize cannot prove a
/// regular window. Parentheses in the page title alone are unremarkable.
pub(super) fn qualified_window(label: &str) -> bool {
    let label = label.trim_end_matches([' ', '\u{200e}', '\u{200f}', '\u{2069}']);
    let Some(prefix) = label.strip_suffix([')', '）', ']', '】']) else {
        return false;
    };
    let Some((base, _)) = prefix.rsplit_once(['(', '（', '[', '【']) else {
        return false;
    };
    let app = base.rsplit(['-', '–', '—', '|']).next().unwrap_or(base);
    crate::browser::BrowserProduct::identify(app).is_some()
}

pub fn address_field(name: &str) -> bool {
    let lower = name.to_lowercase();
    [
        "address and search",
        "address bar",
        "address field",
        "search or enter",
        "or enter address",
        "or type a url",
        "search google or type",
        "smart search",
        "urlbar",
        "url bar",
        "urlfield",
        "omnibox",
        "location bar",
        "adresse und suche",
        "barra de direcciones",
        "barra de endereços",
        "barre d’adresse",
        "アドレスバー",
        "地址栏",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

fn plain(s: &str) -> bool {
    !s.chars().any(|c| c.is_control() || matches!(c, '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' | '\u{fffd}'))
}

/// Drop the whole label on URL syntax. Trying to find the end of a URL in a
/// free-form title can leak a second token, wrapped query, or scheme payload.
pub(super) fn title(raw: &str) -> Option<String> {
    let raw = raw.trim();
    if raw.is_empty()
        || raw.len() > 1024
        || !plain(raw)
        || raw.contains([
            '/', '\\', '?', '#', '@', '%', '=', '：', '／', '？', '＃', '＠',
        ])
        || raw.split_once(':').is_some_and(|(before, after)| {
            !after.starts_with(' ')
                || after.contains(':')
                || [
                    "data",
                    "blob",
                    "javascript",
                    "view-source",
                    "file",
                    "http",
                    "https",
                ]
                .iter()
                .any(|scheme| before.trim_end().to_ascii_lowercase().ends_with(scheme))
        })
    {
        return None;
    }
    Some(raw.to_owned())
}

/// An unfocused address field often omits the scheme. A bare DNS name is
/// evidence for the host only. Never invent an HTTP/HTTPS choice.
fn address(raw: &str) -> Option<(String, Option<String>)> {
    let raw = raw.trim();
    if raw.is_empty()
        || raw.len() > 8192
        || !plain(raw)
        || raw.contains('\\')
        || raw.contains(char::is_whitespace)
    {
        return None;
    }
    let (scheme, rest) = raw.split_once("://").unwrap_or_default();
    let explicit = scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https");
    let parsed = if explicit {
        // A forgiving web parser turns the first path segment into a host
        // when an extra slash leaves the authority empty.
        if rest.starts_with('/') {
            return None;
        }
        url::Url::parse(raw).ok()?
    } else {
        let first = raw.split(['/', '?', '#']).next()?;
        if !first.contains('.') || first.contains([':', '@', '%']) || raw.starts_with('/') {
            return None;
        }
        url::Url::parse(&format!("https://{raw}")).ok()?
    };
    let host = parsed.host_str()?;
    // Do not pass through strings a permissive URL parser accepts as
    // opaque hosts. The parser has already converted IDNs to ASCII.
    if !host
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b".-:[]".contains(&b))
    {
        return None;
    }
    Some((
        host.to_owned(),
        explicit.then(|| parsed.origin().ascii_serialization()),
    ))
}

pub(super) fn page(title: Option<String>, raw: Option<&str>) -> Option<BrowserPage> {
    let (host, url) = raw
        .and_then(address)
        .map(|(host, url)| (Some(host), url))
        .unwrap_or_default();
    (title.is_some() || host.is_some()).then_some(BrowserPage { title, host, url })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credentials_paths_and_queries_are_never_part_of_a_page() {
        let (host, origin) =
            address("https://me:pass@Example.org:8443/reset/token?q=value#secret").unwrap();
        assert_eq!(host, "example.org");
        assert_eq!(origin.as_deref(), Some("https://example.org:8443"));
        assert_eq!(
            address("example.org/private?q=yes#token"),
            Some(("example.org".into(), None))
        );
        assert_eq!(
            title("Inbox: 3 new messages").as_deref(),
            Some("Inbox: 3 new messages")
        );
        for raw in [
            "data:text/html,hello",
            "JAVASCRIPT:alert(1)",
            "blob:https://example.org/a",
            "view-source:https://user:secret@example.org",
            "file:///tmp/secret",
            "chrome://settings",
            "about:blank",
            "example.org@evil.test",
            "https://a.test/\nsecret",
            "https:///sensitive/path",
            "http:////secret.example/token",
            "a search string",
            "//example.org/secret",
            "https%3A%2F%2Fsite.test%2Fx",
            "data: hello.world",
        ] {
            assert!(address(raw).is_none(), "{raw}");
        }
        for raw in [
            "data: very secret",
            "DATA:text/plain,hello",
            "blob:https://a.test/1234",
            "view-source:https://a/",
            "javascript: alert(1)",
            "example.org/private/token",
            "https://u:p@example.org/?q=1#a",
            "visible#frag",
            "user@host.com",
            "example.org%2Ftoken",
            "https：／／example.org／secret",
            "https://a.test?x=1 https://b.test#s",
        ] {
            assert_eq!(title(&format!("Page — {raw} — Browser")), None, "{raw}");
        }
    }

    #[test]
    fn unknown_window_modes_are_distinct_from_parentheses_in_a_page_title() {
        assert!(qualified_window("Page - Google Chrome (Mode)"));
        assert!(qualified_window("Page - Chrome（Mode）"));
        assert!(qualified_window("\u{200f}Page — Brave [Mode]\u{200f}"));
        assert!(!qualified_window("Page (3) - Google Chrome"));
        assert!(!qualified_window("Inbox (5)"));
    }

    #[test]
    fn privacy_markers_include_titles_and_native_identifiers() {
        for label in [
            "Guest",
            "Page - InPrivate",
            "New Incognito Tab",
            "Private Browsing",
            "privateBrowsingIndicator",
            "Navigation privée",
            "Page - Google Chrome (Modo anônimo)",
            "Page - Google Chrome (visitante)",
            "Page - Google Chrome (गुप्त)",
            "Page - Google Chrome (التصفح المتخفي)",
            "guestProfileButton",
            "シークレット ウィンドウ",
        ] {
            assert!(private_marker(label), "{label}");
        }
        assert!(!private_marker("April tabs – Project"));
        assert!(address_field("Search with Example or enter address"));
        assert!(!address_field("Search with Example"));
    }
}
