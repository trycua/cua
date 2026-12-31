// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The secret scanner run on writes under `agents/`.
//!
//! Agent memory files are where tokens leak: a harness that was shown an API
//! key writes it into its notes, and the notes outlive the Space. The drive
//! refuses such a write (and a sync skips the file), records it in the
//! audit log by kind and line, and never repeats the value anywhere.
//! Patterns are high-precision on purpose: a false positive blocks an
//! agent's memory write.

use std::sync::OnceLock;

use regex::bytes::Regex;

/// One hit: what it looks like and where. Never the value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Finding {
    pub kind: &'static str,
    /// 1-based line.
    pub line: usize,
}

/// What each kind of secret looks like. None of them matches a newline.
const SECRETS: [(&str, &str); 8] = [
    (
        "private key",
        r"-----BEGIN (?:RSA |EC |DSA |OPENSSH |PGP |ENCRYPTED )?PRIVATE KEY(?: BLOCK)?-----",
    ),
    ("AWS access key", r"(?:AKIA|ASIA)[0-9A-Z]{16}\b"),
    (
        "GitHub token",
        r"(?:gh[pousr]_[A-Za-z0-9]{36,}|github_pat_[A-Za-z0-9_]{60,})\b",
    ),
    ("Anthropic API key", r"sk-ant-[A-Za-z0-9_\-]{20,}"),
    (
        "OpenAI API key",
        r"sk-(?:proj-|svcacct-|admin-)?[A-Za-z0-9_\-]{32,}",
    ),
    ("Slack token", r"xox[abposr]-[A-Za-z0-9\-]{10,}"),
    ("Stripe secret key", r"(?:sk|rk)_live_[A-Za-z0-9]{16,}"),
    ("Google API key", r"AIza[0-9A-Za-z_\-]{35}\b"),
];

/// One pattern per kind, which decides whether a line holds that secret.
fn patterns() -> &'static [(&'static str, Regex)] {
    static P: OnceLock<Vec<(&'static str, Regex)>> = OnceLock::new();
    P.get_or_init(|| {
        SECRETS
            .into_iter()
            .map(|(k, re)| {
                // A token starts a word, or follows a JSON escape: the `n` of
                // `\n` is a letter, but not one of the word after it.
                let start = if k == "private key" {
                    ""
                } else {
                    r"(?:\b|\\[bfnrt]|\\u[0-9A-Fa-f]{4})"
                };
                let re = format!("{start}(?P<secret>{re})");
                (k, Regex::new(&re).expect("valid pattern"))
            })
            .collect()
    })
}

/// Finds anything shaped like a secret, wherever it stands. It matches in
/// every line one of [`patterns`] does and in few others, and searches a whole
/// file many times faster than they can: it leaves out the word boundaries,
/// so every match starts with one of a few fixed prefixes.
fn candidates() -> &'static Regex {
    static C: OnceLock<Regex> = OnceLock::new();
    C.get_or_init(|| {
        let shapes = SECRETS.map(|(_, re)| re.strip_suffix(r"\b").unwrap_or(re));
        Regex::new(&shapes.join("|")).expect("valid pattern")
    })
}

fn newlines(bytes: &[u8]) -> usize {
    bytes.iter().filter(|b| **b == b'\n').count()
}

/// Scans `bytes` (any encoding; binary is scanned as bytes). Each line
/// reports at most one finding.
pub fn scan(bytes: &[u8]) -> Vec<Finding> {
    let mut out = vec![];
    let mut rest = bytes;
    let mut line = 1;
    // Only the lines with a candidate are worth a look at every pattern.
    while let Some(hit) = candidates().find(rest) {
        let start = rest[..hit.start()]
            .iter()
            .rposition(|b| *b == b'\n')
            .map_or(0, |i| i + 1);
        line += newlines(&rest[..start]);
        rest = &rest[start..];
        let end = rest.iter().position(|b| *b == b'\n');
        let text = &rest[..end.unwrap_or(rest.len())];
        // `sk-ant-` also matches the generic `sk-` shape; the specific kind
        // comes first and wins.
        if let Some((kind, _)) = patterns().iter().find(|(_, re)| re.is_match(text)) {
            out.push(Finding { kind, line });
        }
        let Some(end) = end.filter(|_| out.len() < 32) else {
            break;
        };
        rest = &rest[end + 1..];
        line += 1;
    }
    out
}

/// Where the JSON string `rest` continues ends: its first quote that is not
/// escaped, or the end of `rest`.
fn string_end(rest: &[u8]) -> usize {
    let mut i = 0;
    while i < rest.len() {
        match rest[i] {
            b'"' => return i,
            b'\\' => i += 2,
            _ => i += 1,
        }
    }
    rest.len()
}

/// Overwrites every secret in `line` with `*`, keeping its length (so byte
/// offsets into a journal stay valid) and a JSON line JSON: the patterns
/// match no quote or backslash, and a private key is blanked, whole escapes
/// included, from its header to its `END` marker or to the end of the JSON
/// string it is in. Returns the kinds found, in order.
pub fn redact_line(line: &mut [u8]) -> Vec<&'static str> {
    let mut kinds = vec![];
    if !candidates().is_match(line) {
        return kinds;
    }
    for (kind, re) in patterns() {
        let spans: Vec<(usize, usize)> = re
            .captures_iter(line)
            .map(|c| {
                let m = c.name("secret").expect("in every pattern");
                let mut end = m.end();
                if *kind == "private key" {
                    let rest = &line[end..];
                    let rest = &rest[..string_end(rest)];
                    let stop = rest
                        .windows(9)
                        .position(|w| w == b"-----END ")
                        .and_then(|i| {
                            rest[i + 9..]
                                .windows(5)
                                .position(|w| w == b"-----")
                                .map(|j| i + 9 + j + 5)
                        })
                        .unwrap_or(rest.len());
                    end += stop;
                }
                (m.start(), end)
            })
            .collect();
        if spans.is_empty() {
            continue;
        }
        kinds.push(*kind);
        for (s, e) in spans {
            line[s..e].fill(b'*');
        }
    }
    kinds
}

/// Bytes read per step by [`scan_reader`].
const CHUNK: usize = 4 * 1024 * 1024;
/// A line longer than this is scanned in overlapping windows (every
/// pattern is far shorter than the overlap).
const MAX_LINE: usize = 16 * 1024 * 1024;
const OVERLAP: usize = 4096;

/// The first finding in a stream, scanned line by line with bounded memory
/// (a multi-gigabyte file never sits in memory whole). Line numbers match
/// [`scan`].
pub fn scan_reader(mut r: impl std::io::Read) -> std::io::Result<Option<Finding>> {
    let mut buf: Vec<u8> = Vec::with_capacity(CHUNK);
    let mut line = 1usize;
    let mut chunk = vec![0u8; CHUNK];
    let mut eof = false;
    while !eof {
        let n = r.read(&mut chunk)?;
        if n == 0 {
            eof = true;
        } else {
            buf.extend_from_slice(&chunk[..n]);
        }
        // Everything up to the last newline is complete lines.
        let cut = if eof {
            buf.len()
        } else {
            match buf.iter().rposition(|b| *b == b'\n') {
                Some(i) => i + 1,
                None if buf.len() > MAX_LINE => {
                    // One enormous line: scan it and keep an overlap.
                    if let Some(f) = scan(&buf).into_iter().next() {
                        return Ok(Some(Finding { line, ..f }));
                    }
                    let keep = buf.split_off(buf.len() - OVERLAP);
                    buf = keep;
                    continue;
                }
                None => continue,
            }
        };
        let rest = buf.split_off(cut);
        if let Some(f) = scan(&buf).into_iter().next() {
            return Ok(Some(Finding {
                line: line + f.line - 1,
                ..f
            }));
        }
        line += newlines(&buf);
        buf = rest;
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redaction_keeps_the_length_and_the_json() {
        let ant = format!("sk-{}-{}", "ant", "api03-ABCDEFGHIJKLMNOPQRSTUVWXYZabcd");
        let pem = format!(
            "-----BEGIN {} KEY-----\\nAAAABBBB\\n-----END {} KEY-----",
            "OPENSSH PRIVATE", "OPENSSH PRIVATE"
        );
        let line = serde_json::json!({"seq": 1, "text": format!("key {ant} and {pem} done")})
            .to_string()
            .into_bytes();
        let mut out = line.clone();
        let kinds = redact_line(&mut out);
        assert_eq!(kinds, ["private key", "Anthropic API key"]);
        assert_eq!(out.len(), line.len());
        let v: serde_json::Value = serde_json::from_slice(&out).unwrap();
        let text = v["text"].as_str().unwrap();
        assert!(
            !text.contains("sk-ant") && !text.contains("AAAABBBB"),
            "{text}"
        );
        assert!(
            text.starts_with("key ***") && text.ends_with(" done"),
            "{text}"
        );
        assert!(scan(&out).is_empty());
        let mut clean = b"{\"a\":\"nothing here\"}".to_vec();
        assert!(redact_line(&mut clean).is_empty());
        assert_eq!(clean, b"{\"a\":\"nothing here\"}");
    }

    /// In JSON text the `n` of a newline's `\n` is a letter right before the
    /// token that starts the next line.
    #[test]
    fn a_token_after_a_json_escape_is_found_and_redacted() {
        let tokens = [
            format!("sk-{}-{}", "ant", "api03-ABCDEFGHIJKLMNOPQRSTUVWXYZabcd"),
            format!("gh{}_{}", "p", "A".repeat(36)),
            format!("AK{}{}", "IA", "ABCDEFGHIJKLMNOP"),
        ];
        for token in &tokens {
            for before in ["\n", "\t", "\u{1}", "key: "] {
                let text = format!("env:{before}{token}\nend");
                let inner = serde_json::json!({ "text": text }).to_string();
                // A tool's JSON answer inside a journal line is escaped twice.
                let outer = serde_json::json!({ "out": inner }).to_string();
                for line in [inner, outer] {
                    assert_eq!(scan(line.as_bytes()).len(), 1, "{line}");
                    let mut out = line.clone().into_bytes();
                    assert_eq!(redact_line(&mut out).len(), 1, "{line}");
                    let want = line.replace(token.as_str(), &"*".repeat(token.len()));
                    assert_eq!(String::from_utf8(out).unwrap(), want);
                }
            }
        }
    }

    /// A private key as a program writes it into JSON: its line breaks are
    /// escapes, and it may be cut before its end marker.
    #[test]
    fn a_redacted_private_key_leaves_valid_json() {
        let begin = format!("-----BEGIN {} KEY-----", "OPENSSH PRIVATE");
        let end = format!("-----END {} KEY-----", "OPENSSH PRIVATE");
        let whole = format!("{begin}\nAAAA\u{1}BBBB\n{end}");
        let cut = format!("{begin}\nAAAABBBB \"quoted\" CCCC");
        for (key, after) in [(whole.as_str(), " done"), (cut.as_str(), "")] {
            let line = serde_json::json!({
                "a": format!("key {key}{after}"),
                "b": "kept",
                "c": format!("prose about {end}"),
            })
            .to_string();
            let mut out = line.clone().into_bytes();
            assert_eq!(redact_line(&mut out), ["private key"]);
            assert_eq!(out.len(), line.len());
            let v: serde_json::Value = serde_json::from_slice(&out)
                .unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&out)));
            let a = v["a"].as_str().unwrap();
            assert!(a.starts_with("key ***") && a.ends_with(after), "{a}");
            assert!(!a.contains("AAAA") && !a.contains("BBBB") && !a.contains("CCCC"));
            assert_eq!(v["b"], "kept");
            assert_eq!(v["c"], format!("prose about {end}"));
        }
    }

    #[test]
    fn the_stream_scanner_matches_the_buffer_scanner() {
        let gh = format!("gh{}_{}", "p", "A".repeat(36));
        let mut text = String::new();
        for i in 0..200_000 {
            text.push_str(&format!("line {i} of harmless notes\n"));
        }
        text.push_str(&format!("token={gh}\n"));
        let want = scan(text.as_bytes()).into_iter().next().unwrap();
        let got = scan_reader(text.as_bytes()).unwrap().unwrap();
        assert_eq!(got, want);
        assert_eq!(got.line, 200_001);
        assert!(scan_reader(&b"nothing here\n"[..]).unwrap().is_none());
    }

    /// Searching a whole text for candidates finds what trying every pattern
    /// on every line does.
    #[test]
    fn candidates_hide_nothing_the_patterns_find() {
        let tokens = [
            format!("-----BEGIN {} KEY-----", "RSA PRIVATE"),
            format!("AK{}{}", "IA", "ABCDEFGHIJKLMNOP"),
            format!("gh{}_{}", "s", "A1".repeat(18)),
            format!("github_{}_{}", "pat", "a_".repeat(30)),
            format!("sk-{}-{}", "ant", "api03-ABCDEFGHIJKLMN"),
            format!("sk-{}-{}", "proj", "Ab_-".repeat(8)),
            format!("xo{}-{}", "xb", "1234567890"),
            format!("rk_{}_{}", "live", "a1".repeat(8)),
            format!("AI{}{}", "za", "b".repeat(35)),
        ];
        let around: [&[u8]; 14] = [
            b"\n",
            b"\n",
            b" ",
            b"\"",
            b"\\n",
            b"\\u0001",
            b"\\",
            b"x",
            b"_",
            b"-",
            b"\r\n",
            "é".as_bytes(),
            "—".as_bytes(),
            b"\xff",
        ];
        let mut state = 0x9e37_79b9_u32;
        let mut pick = |n: usize| {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            state as usize % n
        };
        let (mut found, mut clean) = (0, 0);
        for _ in 0..4000 {
            let mut text = vec![];
            for _ in 0..pick(12) {
                if pick(3) == 0 {
                    // Whole, or cut short at either end.
                    let token = tokens[pick(tokens.len())].as_bytes();
                    let from = pick(2) * pick(token.len());
                    let to = token.len() - pick(2) * pick(token.len() - from);
                    text.extend_from_slice(&token[from..to]);
                } else {
                    text.extend_from_slice(around[pick(around.len())]);
                }
            }
            let shown = String::from_utf8_lossy(&text);
            let mut want = vec![];
            for (i, line) in text.split(|b| *b == b'\n').enumerate() {
                let kind = patterns().iter().find(|(_, re)| re.is_match(line));
                let redacted = redact_line(&mut line.to_vec());
                assert_eq!(redacted.first(), kind.map(|(kind, _)| kind), "{shown:?}");
                match kind {
                    Some((kind, _)) => want.push(Finding { kind, line: i + 1 }),
                    None => clean += 1,
                }
            }
            assert_eq!(scan(&text), want, "{shown:?}");
            found += want.len();
        }
        assert!(found > 1000 && clean > 1000, "{found} {clean}");
    }

    #[test]
    fn a_scan_stops_after_32_findings() {
        let text = format!("notes\nAK{}{}\n", "IA", "ABCDEFGHIJKLMNOP").repeat(40);
        let lines: Vec<usize> = scan(text.as_bytes()).iter().map(|f| f.line).collect();
        assert_eq!(lines, (1..=32).map(|i| i * 2).collect::<Vec<_>>());
    }

    #[test]
    fn finds_the_usual_suspects_by_kind_and_line() {
        // Built at runtime so this file does not trip other scanners.
        let ant = format!("sk-{}-{}", "ant", "api03-ABCDEFGHIJKLMNOPQRSTUVWXYZabcd");
        let gh = format!("gh{}_{}", "p", "A".repeat(36));
        let aws = format!("AK{}{}", "IA", "ABCDEFGHIJKLMNOP");
        let pem = format!("-----BEGIN {} KEY-----", "OPENSSH PRIVATE");
        let text = format!(
            "# Memory\nThe user likes tea.\nkey: {ant}\ntoken={gh}\n{aws}\n{pem}\nsk-short\n"
        );
        let f = scan(text.as_bytes());
        let kinds: Vec<(&str, usize)> = f.iter().map(|x| (x.kind, x.line)).collect();
        assert_eq!(
            kinds,
            [
                ("Anthropic API key", 3),
                ("GitHub token", 4),
                ("AWS access key", 5),
                ("private key", 6)
            ]
        );
        assert!(scan(b"just notes about sk-learn and AKIA in prose").is_empty());
    }
}
