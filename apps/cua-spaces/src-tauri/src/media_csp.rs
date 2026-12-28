// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! WebSocket access for the windows that play a Space's streams.
//!
//! The policy in `tauri.conf.json` allows no WebSockets, so the main window,
//! the portal and the teleport picker cannot open any. The stream windows
//! need them: the page attaches straight to the Space's media endpoint
//! (`ws_url` of its stream ticket). That is whatever address the Space was
//! added with: a local container port, a machine on the LAN by name or IP
//! (plain `ws:`), a cloud host or a relay the user runs. A Space can also
//! change address while its window is open. The hosts are therefore not known
//! when the policy is written, and these windows get the `ws:` and `wss:`
//! schemes.

use std::borrow::Cow;

use tauri::http::{header::CONTENT_SECURITY_POLICY, HeaderValue, Response};

/// Adds the WebSocket schemes to the policy of a page served to a stream
/// window. Responses without a policy (scripts, images) are left alone.
pub(crate) fn allow_media_sockets(response: &mut Response<Cow<'static, [u8]>>) {
    let Some(policy) = response.headers().get(CONTENT_SECURITY_POLICY) else {
        return;
    };
    // On a policy this cannot read or write back, keep the stricter one.
    let Some(policy) = policy
        .to_str()
        .ok()
        .and_then(|p| HeaderValue::from_str(&with_media_sockets(p)).ok())
    else {
        return;
    };
    response
        .headers_mut()
        .insert(CONTENT_SECURITY_POLICY, policy);
}

fn with_media_sockets(policy: &str) -> String {
    policy
        .split(';')
        .map(str::trim)
        .filter(|directive| !directive.is_empty())
        .map(|directive| {
            if directive.split_whitespace().next() == Some("connect-src") {
                format!("{directive} ws: wss:")
            } else {
                directive.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join("; ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn configured_policy() -> String {
        let config: serde_json::Value =
            serde_json::from_str(include_str!("../tauri.conf.json")).unwrap();
        config["app"]["security"]["csp"]
            .as_str()
            .unwrap()
            .to_string()
    }

    fn sources<'a>(policy: &'a str, name: &str) -> Vec<&'a str> {
        policy
            .split(';')
            .map(|d| d.split_whitespace().collect::<Vec<_>>())
            .find(|d| d.first() == Some(&name))
            .map(|d| d[1..].to_vec())
            .unwrap_or_default()
    }

    #[test]
    fn the_default_policy_connects_only_to_the_app() {
        assert_eq!(
            sources(&configured_policy(), "connect-src"),
            ["'self'", "ipc:", "http://ipc.localhost"]
        );
    }

    #[test]
    fn stream_windows_add_only_the_websocket_schemes() {
        let policy = configured_policy();
        let mut response = Response::new(Cow::Borrowed(&b""[..]));
        response.headers_mut().insert(
            CONTENT_SECURITY_POLICY,
            HeaderValue::from_str(&policy).unwrap(),
        );
        allow_media_sockets(&mut response);
        let widened = response.headers()[CONTENT_SECURITY_POLICY]
            .to_str()
            .unwrap();
        assert_eq!(
            sources(widened, "connect-src"),
            ["'self'", "ipc:", "http://ipc.localhost", "ws:", "wss:"]
        );
        assert_eq!(widened.replace(" ws: wss:", ""), policy);
    }

    #[test]
    fn responses_without_a_policy_get_none() {
        let mut response = Response::new(Cow::Borrowed(&b""[..]));
        allow_media_sockets(&mut response);
        assert!(response.headers().is_empty());
    }
}
