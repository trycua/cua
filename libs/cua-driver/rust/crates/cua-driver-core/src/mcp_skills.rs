// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Read-only transport for the canonical, compiled-in Cua Driver skill pack.
//!
//! Implements SEP-2640 at d6b31a03504c15677d49b922b6b6ace0ef65728d.
//! Reading these resources neither activates a skill nor grants execution authority.

use std::sync::OnceLock;

use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::protocol::{Request, Response};

const SKILL_URI: &str = "skill://cua-driver/SKILL.md";
const URI_PREFIX: &str = "skill://cua-driver/";

// This is the entire resource namespace. Never resolve a client URI on disk.
const FILES: &[(&str, &str)] = &[
    (
        "BROWSER.md",
        include_str!("../../../Skills/cua-driver/BROWSER.md"),
    ),
    (
        "EMBEDDING.md",
        include_str!("../../../Skills/cua-driver/EMBEDDING.md"),
    ),
    (
        "LINUX.md",
        include_str!("../../../Skills/cua-driver/LINUX.md"),
    ),
    (
        "MACOS.md",
        include_str!("../../../Skills/cua-driver/MACOS.md"),
    ),
    (
        "README.md",
        include_str!("../../../Skills/cua-driver/README.md"),
    ),
    (
        "RECORDING.md",
        include_str!("../../../Skills/cua-driver/RECORDING.md"),
    ),
    (
        "RUNTIME.md",
        include_str!("../../../Skills/cua-driver/RUNTIME.md"),
    ),
    (
        "SKILL.md",
        include_str!("../../../Skills/cua-driver/SKILL.md"),
    ),
    (
        "VISUAL.md",
        include_str!("../../../Skills/cua-driver/VISUAL.md"),
    ),
    (
        "WORKFLOW.md",
        include_str!("../../../Skills/cua-driver/WORKFLOW.md"),
    ),
    (
        "WINDOWS.md",
        include_str!("../../../Skills/cua-driver/WINDOWS.md"),
    ),
];

/// The compiled-in skill files as `(file name, text)`. The same bytes back
/// the MCP resources and the offline skill installer, so both always match this
/// binary.
pub fn embedded_files() -> &'static [(&'static str, &'static str)] {
    FILES
}

/// One compiled-in skill file by its name (for example `MACOS.md`).
pub fn embedded_file(name: &str) -> Option<&'static str> {
    FILES
        .iter()
        .find_map(|(file, text)| (*file == name).then_some(*text))
}

struct Pack {
    entry: Value,
    resources: Vec<Value>,
}

/// The version an installed `SKILL.md` declares, or `Err` when the text is not
/// a cua-driver skill. Packs before 0.42 kept `version` at the top level, and
/// the first ones were named `cua-driver-rs` and had none.
pub fn installed_skill_version(source: &str) -> Result<Option<String>, String> {
    let frontmatter = read_frontmatter(source)?;
    if !matches!(
        frontmatter.get("name").and_then(Value::as_str),
        Some("cua-driver" | "cua-driver-rs")
    ) {
        return Err("skill frontmatter must describe cua-driver".into());
    }
    Ok(frontmatter
        .pointer("/metadata/version")
        .or_else(|| frontmatter.get("version"))
        .and_then(Value::as_str)
        .map(str::to_owned))
}

fn parse_frontmatter(source: &str) -> Result<Value, String> {
    let value = read_frontmatter(source)?;
    if value.get("name").and_then(Value::as_str) != Some("cua-driver")
        || value.get("description").and_then(Value::as_str).is_none()
    {
        return Err("skill frontmatter must describe cua-driver".into());
    }
    Ok(value)
}

fn read_frontmatter(source: &str) -> Result<Value, String> {
    let mut lines = source.lines();
    if lines.next() != Some("---") {
        return Err("skill must start with YAML frontmatter".into());
    }
    let mut yaml = String::new();
    for line in lines {
        if line == "---" {
            let value: Value = serde_yaml_ng::from_str(&yaml).map_err(|e| e.to_string())?;
            return Ok(value);
        }
        yaml.push_str(line);
        yaml.push('\n');
    }
    Err("skill frontmatter is not terminated".into())
}

// Packed and full-registry clients use the same source files. Serve just
// the packed portion of the browser guide on the live transport. Hash and
// size the exact bytes each client can read.
fn resource_text(name: &str, packed: bool) -> Option<&'static str> {
    let text = embedded_file(name)?;
    if packed && name == "BROWSER.md" {
        Some(text.split_once("### CLI and legacy MCP")?.0)
    } else {
        Some(text)
    }
}

fn pack(packed: bool) -> &'static Pack {
    static FULL: OnceLock<Pack> = OnceLock::new();
    static PACKED: OnceLock<Pack> = OnceLock::new();
    let cache = if packed { &PACKED } else { &FULL };
    cache.get_or_init(|| build_pack(packed))
}

fn build_pack(packed: bool) -> Pack {
    let frontmatter = parse_frontmatter(include_str!("../../../Skills/cua-driver/SKILL.md"))
        .expect("embedded canonical skill must have valid JSON-compatible frontmatter");
    let mut manifest = Vec::with_capacity(FILES.len());
    let mut resources = Vec::with_capacity(FILES.len());
    for (name, _) in FILES {
        let text = resource_text(name, packed).expect("embedded skill file");
        let uri = format!("{URI_PREFIX}{name}");
        manifest.push(json!({
            "uri": uri,
            "digest": format!("sha256:{:x}", Sha256::digest(text.as_bytes())),
            "size": text.len(),
        }));
        let mut resource = json!({
            "uri": uri,
            "name": name,
            "mimeType": "text/markdown",
            "size": text.len(),
        });
        if *name == "SKILL.md" {
            resource["name"] = frontmatter["name"].clone();
            resource["description"] = frontmatter["description"].clone();
        }
        resources.push(resource);
    }
    Pack {
        entry: json!({"uri": SKILL_URI, "frontmatter": frontmatter, "resources": manifest}),
        resources,
    }
}

/// The pack's `resources/list` entries, for a transport that also serves
/// resources of its own.
pub fn resources() -> Value {
    json!(&pack(false).resources)
}

pub fn packed_resources() -> Value {
    json!(&pack(true).resources)
}

/// Capabilities shared by every MCP transport serving this pack.
pub fn capabilities() -> Value {
    json!({
        "tools": {},
        "resources": {},
        "extensions": {"io.modelcontextprotocol/skills": {}},
    })
}

fn params(request: &Request) -> Result<Option<&Map<String, Value>>, &'static str> {
    match &request.params {
        None => Ok(None),
        Some(Value::Object(params)) => Ok(Some(params)),
        Some(_) => Err("params must be an object"),
    }
}

fn required_uri(params: Option<&Map<String, Value>>) -> Result<&str, &'static str> {
    params
        .and_then(|params| params.get("uri"))
        .and_then(Value::as_str)
        .ok_or("uri must be a string")
}

fn result(request: &Request, packed: bool) -> Result<Value, &'static str> {
    let params = params(request)?;
    // A complete, single-page catalog has no valid continuation cursor.
    if params.is_some_and(|params| params.contains_key("cursor")) {
        return Err("this resource catalog has no continuation cursor");
    }
    match request.method.as_str() {
        "skills/list" => Ok(json!({"skills": [&pack(packed).entry]})),
        "skills/get" => {
            if required_uri(params)? != SKILL_URI {
                return Err("unknown skill URI");
            }
            Ok(json!({"skill": &pack(packed).entry}))
        }
        "resources/list" => Ok(json!({"resources": &pack(packed).resources})),
        "resources/read" => {
            let uri = required_uri(params)?;
            let name = uri.strip_prefix(URI_PREFIX).ok_or("unknown resource URI")?;
            let text = resource_text(name, packed).ok_or("unknown resource URI")?;
            Ok(json!({"contents": [{"uri": uri, "mimeType": "text/markdown", "text": text}]}))
        }
        _ => unreachable!("handle filters methods"),
    }
}

/// Handle skill/resource methods; the transport adds version-specific envelopes.
pub fn handle(request: &Request, id: Value) -> Option<Response> {
    handle_for_surface(request, id, false)
}

pub fn handle_packed(request: &Request, id: Value) -> Option<Response> {
    handle_for_surface(request, id, true)
}

fn handle_for_surface(request: &Request, id: Value, packed: bool) -> Option<Response> {
    if !matches!(
        request.method.as_str(),
        "skills/list" | "skills/get" | "resources/list" | "resources/read"
    ) {
        return None;
    }
    Some(match result(request, packed) {
        Ok(result) => Response::ok(id, result),
        Err(message) => Response::error(id, -32602, message),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::ResponseBody;

    fn request(method: &str, params: Option<Value>) -> Request {
        Request {
            jsonrpc: "2.0".into(),
            id: Some(json!(42)),
            method: method.into(),
            params,
        }
    }

    fn call(method: &str, params: Option<Value>) -> Value {
        let response = handle(&request(method, params), json!(42)).unwrap();
        assert_eq!(response.id, json!(42));
        match response.body {
            ResponseBody::Result { result } => result,
            ResponseBody::Error { error } => panic!("unexpected error: {error:?}"),
        }
    }

    fn invalid(method: &str, params: Option<Value>) {
        match handle(&request(method, params), json!(42)).unwrap().body {
            ResponseBody::Error { error } => assert_eq!(error.code, -32602),
            ResponseBody::Result { result } => panic!("unexpected success: {result}"),
        }
    }

    #[test]
    fn manifest_matches_every_raw_embedded_resource() {
        let listed = call("skills/list", None);
        assert_eq!(listed["skills"].as_array().unwrap().len(), 1);
        assert!(listed.get("resultType").is_none());
        assert!(listed.get("ttlMs").is_none());
        assert!(listed.get("cacheScope").is_none());
        let entry = &listed["skills"][0];
        assert_eq!(entry["uri"], SKILL_URI);
        assert_eq!(
            call("skills/get", Some(json!({"uri": SKILL_URI})))["skill"],
            *entry
        );
        let manifest = entry["resources"].as_array().unwrap();
        let resources = call("resources/list", Some(json!({})));
        assert_eq!(manifest.len(), FILES.len());
        assert_eq!(
            resources["resources"].as_array().unwrap().len(),
            manifest.len()
        );
        for (index, (name, text)) in FILES.iter().enumerate() {
            let uri = format!("{URI_PREFIX}{name}");
            assert_eq!(manifest[index]["uri"], uri);
            assert_eq!(manifest[index]["size"], text.len());
            assert_eq!(
                manifest[index]["digest"],
                format!("sha256:{:x}", Sha256::digest(text.as_bytes()))
            );
            assert_eq!(resources["resources"][index]["uri"], uri);
            let read = call("resources/read", Some(json!({"uri": uri})));
            assert_eq!(read["contents"].as_array().unwrap().len(), 1);
            assert_eq!(read["contents"][0]["mimeType"], "text/markdown");
            assert_eq!(
                read["contents"][0]["text"].as_str().unwrap().as_bytes(),
                text.as_bytes()
            );
        }
        let skill = FILES
            .iter()
            .find_map(|(name, text)| (*name == "SKILL.md").then_some(*text))
            .unwrap();
        let linked_resources = skill.split("](").skip(1).filter_map(|link| {
            let target = link.split_once(')')?.0.split('#').next()?;
            (!target.contains("://") && target.ends_with(".md")).then_some(target)
        });
        for name in linked_resources {
            let uri = format!("{URI_PREFIX}{name}");
            assert_eq!(
                call("resources/read", Some(json!({"uri": uri})))["contents"][0]["uri"],
                uri
            );
        }
    }

    #[test]
    fn full_frontmatter_preserves_nested_metadata_and_scalar_types() {
        let source = include_str!("../../../Skills/cua-driver/SKILL.md");
        let yaml = source.split("---").nth(1).unwrap();
        let expected: Value = serde_yaml_ng::from_str(yaml).unwrap();
        assert_eq!(pack(false).entry["frontmatter"], expected);
        let extended = "---\nname: cua-driver\ndescription: |\n  A multiline\n  description.\nversion: '1.2.3'\nfuture: {enabled: true, count: 7, values: [null, 1.5, text]}\n---\nbody";
        let parsed = parse_frontmatter(extended).unwrap();
        assert_eq!(parsed["description"], "A multiline\ndescription.\n");
        assert_eq!(
            parsed["future"],
            json!({"enabled": true, "count": 7, "values": [null, 1.5, "text"]})
        );
        assert!(parse_frontmatter("---\nname: cua-driver\n").is_err());
    }

    #[test]
    fn uri_allowlist_rejects_aliases_traversal_and_foreign_resources() {
        for uri in [
            "skill://cua-driver",
            "skill://cua-driver/",
            "skill://cua-driver/unknown.md",
            "skill://cua-driver/../SKILL.md",
            "skill://cua-driver/./SKILL.md",
            "skill://cua-driver/%53KILL.md",
            "skill://cua-driver/%2e%2e/SKILL.md",
            "skill://cua-driver/SKILL.md?query=1",
            "skill://cua-driver/SKILL.md#fragment",
            "skill://cua-driver/SKILL.md/",
            "skill://cua-driver//SKILL.md",
            "skill://cua-driver/skill.md",
            "skill://CUA-DRIVER/SKILL.md",
            "skill://foreign/SKILL.md",
            "file:///etc/passwd",
            "https://cua.ai/SKILL.md",
            "skill://cua-driver/..\\SKILL.md",
            "skill://cua-driver/SKILL.md\0",
        ] {
            invalid("resources/read", Some(json!({"uri": uri})));
            invalid("skills/get", Some(json!({"uri": uri})));
        }
        invalid(
            "skills/get",
            Some(json!({"uri": "skill://cua-driver/BROWSER.md"})),
        );
    }

    #[test]
    fn malformed_params_and_cursors_are_invalid() {
        for method in [
            "skills/list",
            "skills/get",
            "resources/list",
            "resources/read",
        ] {
            for params in [json!(null), json!(1), json!([]), json!("invalid")] {
                invalid(method, Some(params));
            }
            for cursor in [json!("next"), json!(""), json!(null), json!(5)] {
                invalid(method, Some(json!({"uri": SKILL_URI, "cursor": cursor})));
            }
        }
        for method in ["skills/get", "resources/read"] {
            invalid(method, None);
            invalid(method, Some(json!({})));
            invalid(method, Some(json!({"uri": 7})));
        }
    }

    #[test]
    fn packed_browser_guide_slices_cleanly_at_cli_marker() {
        let packed = resource_text("BROWSER.md", true).expect("packed BROWSER.md");
        assert!(packed.contains("Page.navigate"));
        assert!(packed.contains("V8"));
        for forbidden in [
            "browser_",
            "get_browser_state",
            "sleep_ms",
            "QuickJS",
            "\"script\"",
        ] {
            assert!(
                !packed.contains(forbidden),
                "packed BROWSER.md leaked {forbidden:?}"
            );
        }
        let full = resource_text("BROWSER.md", false).expect("full BROWSER.md");
        assert!(full.contains("browser_cdp"));
        assert!(full.contains("browser_prepare"));
    }

    #[test]
    fn only_supported_methods_and_capabilities_are_exposed() {
        assert_eq!(
            capabilities(),
            json!({"tools": {}, "resources": {}, "extensions": {"io.modelcontextprotocol/skills": {}}})
        );
        for method in [
            "tools/call",
            "resources/directory/read",
            "skills/execute",
            "resources/templates/list",
        ] {
            assert!(handle(&request(method, None), json!(42)).is_none());
        }
    }
}
