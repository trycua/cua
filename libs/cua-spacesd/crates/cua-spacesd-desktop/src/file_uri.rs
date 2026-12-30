// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! `file:` URIs, as Linux clipboards carry copied files (`text/uri-list`).

/// The URI of the absolute `path`, percent-encoded: a file manager decodes it,
/// so a raw `%`, `#` or space in a name would make it look for another file.
pub fn from_path(path: &str) -> String {
    use std::fmt::Write as _;
    let mut uri = String::from("file://");
    for byte in path.bytes() {
        if byte.is_ascii_alphanumeric() || b"/-._~".contains(&byte) {
            uri.push(byte.into());
        } else {
            let _ = write!(uri, "%{byte:02X}");
        }
    }
    uri
}

/// The path `uri` names on this computer, percent-decoded. `None` for anything
/// that names no local file, or one whose path is not UTF-8.
pub fn to_path(uri: &str) -> Option<String> {
    let rest = uri.strip_prefix("file://")?;
    // `file://host/path`; the host is empty or this computer's.
    let path = &rest[rest.find('/')?..];
    let mut bytes = Vec::with_capacity(path.len());
    let mut left = path.as_bytes();
    while let [byte, tail @ ..] = left {
        let hex = |digit: &u8| char::from(*digit).to_digit(16);
        let escaped = match tail {
            [high, low, ..] if *byte == b'%' => hex(high).zip(hex(low)),
            _ => None,
        };
        if let Some((high, low)) = escaped {
            bytes.push((high * 16 + low) as u8);
            left = &tail[2..];
        } else {
            bytes.push(*byte);
            left = tail;
        }
    }
    String::from_utf8(bytes).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_manager_s_uri_is_decoded() {
        for (uri, path) in [
            ("file:///home/u/My%20File.txt", "/home/u/My File.txt"),
            ("file:///home/u/caf%C3%A9", "/home/u/caf\u{e9}"),
            ("file:///home/u/caf%c3%a9", "/home/u/caf\u{e9}"),
            ("file://localhost/tmp/a", "/tmp/a"),
            // Not an escape: taken as it is.
            ("file:///tmp/100%", "/tmp/100%"),
            ("file:///tmp/%zz%4", "/tmp/%zz%4"),
        ] {
            assert_eq!(to_path(uri).as_deref(), Some(path), "{uri}");
        }
        for uri in ["https://example.com/a", "file://", "file:///tmp/%FF"] {
            assert_eq!(to_path(uri), None, "{uri}");
        }
    }

    #[test]
    fn a_path_survives_the_round_trip() {
        assert_eq!(
            from_path("/tmp/a b%20#?.txt"),
            "file:///tmp/a%20b%2520%23%3F.txt"
        );
        for path in [
            "/tmp/plain-1.2_~",
            "/tmp/50% off",
            "/tmp/%41",
            "/tmp/caf\u{e9} \u{1f600}",
        ] {
            let uri = from_path(path);
            assert!(uri.is_ascii());
            assert_eq!(to_path(&uri).as_deref(), Some(path));
        }
    }
}
