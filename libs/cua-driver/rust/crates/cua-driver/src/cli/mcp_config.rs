// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! `cua-driver mcp-config`: the text that connects one client to
//! `cua-driver mcp`.

use super::exit;
use serde_json::json;

/// Print the config or command for `client`, or a generic JSON config.
///
/// A named client also gets the skill pack for its agent unless `no_skills`,
/// because agents connected over MCP rarely read the skill resource on their
/// own. That is reported on stderr and never fails the command, so stdout
/// stays pasteable.
pub(super) fn run(client: Option<&str>, no_skills: bool) {
    let binary = std::env::current_exe()
        .ok()
        .and_then(|path| path.to_str().map(str::to_owned))
        .unwrap_or_else(|| "cua-driver".to_owned());
    let client = client.unwrap_or("");
    let Some(config) = config(client, &binary) else {
        eprintln!("Unknown client '{client}'. Valid: claude, codex, cursor, antigravity, openclaw, opencode, hermes, pi, prime-agent, qwen, droid, zcode, deepseek-harness.");
        exit(2);
    };
    println!("{config}");
    if !client.is_empty() && !no_skills {
        if let Some(line) = crate::skills::install_for_client_line(client) {
            eprintln!("{line}");
        }
    }
}

fn config(client: &str, binary: &str) -> Option<String> {
    // Windows accepts forward slashes, which need no escaping in JSON.
    let slashed = binary.replace('\\', "/");
    // Single-quoted YAML keeps a Windows path's backslashes literal.
    let yaml = binary.replace('\'', "''");
    Some(match client {
        "" => format!(
            r#"{{
  "mcpServers": {{
    "cua-driver": {{
      "command": "{binary}",
      "args": ["mcp"]
    }}
  }}
}}"#
        ),
        "claude" | "claude-code" => {
            // User scope, because the default registers for one directory only.
            // `add-json` because PowerShell mangles long flags after a bare
            // `--`; PowerShell 5.1 also strips inner quotes unless escaped.
            let mut config = json!({ "command": slashed, "args": ["mcp"] }).to_string();
            if cfg!(windows) {
                config = config.replace('"', "\\\"");
            }
            format!("claude mcp add-json --scope user cua-driver '{config}'")
        }
        "codex" => format!("codex mcp add cua-driver -- {binary} mcp"),
        "cursor" => format!(
            r#"{{
  "mcpServers": {{
    "cua-driver": {{
      "command": "{binary}",
      "args": ["mcp"],
      "type": "stdio"
    }}
  }}
}}"#
        ),
        "openclaw" => {
            format!("openclaw mcp set cua-driver '{{\"command\":\"{binary}\",\"args\":[\"mcp\"]}}'")
        }
        "opencode" => format!(
            r#"// add to "mcp.servers" in opencode.json (OpenCode V2):
// Native Wayland is on by default on Hyprland, GNOME, KDE, Sway and niri. To change that, add
// "environment": {{"CUA_DRIVER_RS_ENABLE_WAYLAND": "0"}} to turn it off, or "1" on another compositor.
{{
  "$schema": "https://opencode.ai/config.json",
  "mcp": {{
    "servers": {{
      "cua-driver": {{
        "type": "local",
        "command": [{command}, "mcp"],
        "codemode": false,
        "disabled": false
      }}
    }}
  }}
}}"#,
            command = json!(binary)
        ),
        // A second top-level `mcp_servers` key would replace the first, so
        // the snippet never repeats it.
        "hermes" => format!(
            "\
# Hermes: add this entry under the existing top-level mcp_servers key in
# ~/.hermes/config.yaml, keeping its indentation. If the file has no
# mcp_servers key yet, add a line `mcp_servers:` above it first. Then
# run /reload-mcp inside Hermes.
  cua-driver:
    command: '{yaml}'
    args: [mcp]"
        ),
        // `agy` has no `mcp add`. It replaced the Gemini CLI and kept its
        // directory, which it shares with the Antigravity IDE.
        "antigravity" | "gemini" => format!(
            "\
# Antigravity CLI (the `agy` binary) reads MCP server configs from:
#   ~/.gemini/config/mcp_config.json   (Unix)
#   %USERPROFILE%\\.gemini\\config\\mcp_config.json   (Windows)
#
# No `agy` subcommand for this — drop the JSON below into that file (or
# merge under the existing top-level \"mcpServers\" object if it already
# exists), then restart `agy` to pick up the change.
#
# The same file is shared with the Antigravity IDE.
{:#}",
            json!({ "mcpServers": { "cua-driver": { "command": slashed, "args": ["mcp"] } } })
        ),
        "pi" => format!(
            "\
Pi (badlogic/pi-mono) does not support MCP natively — the author
has stated MCP support will not be added for context-budget reasons.

Use cua-driver as a plain CLI from inside Pi instead:

{binary} list_apps
{binary} click  '{{\"pid\": 1234, \"x\": 100, \"y\": 200}}'
{binary} --help        # full tool catalog

Each call is one-shot and returns JSON / text on stdout, which is
exactly the shape Pi is designed around."
        ),
        "prime-agent" => format!(
            "\
Prime Agent loads Agent Skills and can call cua-driver directly from its
persistent IPython control environment. No MCP registration is required.

Install and verify the Cua Driver skill pack:

{binary} skills install
{binary} skills status

Then run /reload in Prime Agent (or start a new session) and ask it to
use the Cua Driver skill. Use /skill:cua-driver to invoke it explicitly.
The skill calls the cua-driver CLI with a snapshot/action/verify workflow."
        ),
        "qwen" | "qwen-code" => format!("qwen mcp add cua-driver {binary} mcp"),
        // Takes the command and its arguments as one quoted string.
        "droid" | "factory" => format!("droid mcp add cua-driver \"{binary} mcp\""),
        "zcode" => format!(
            "\
# ZCode (Z.ai) is a GUI app — add via Settings -> MCP Servers ->
# New MCP Server (type: stdio), or paste this under \"Full
# configuration\". If you use Z.ai's `zai` CLI instead, run:
#   zai mcp add cua-driver --transport stdio --command \"{binary}\" --args mcp
{:#}",
            json!({ "mcpServers": { "cua-driver": {
                "command": slashed, "args": ["mcp"], "type": "stdio",
            } } })
        ),
        // No skill row: its base bundle already scans ~/.agents/skills.
        "deepseek-harness" => format!(
            "\
# DeepSeek Harness: append this entry to $DSH_HOME/cordis.patch.yml (every
# profile) or $DSH_HOME/profiles/<profile>/cordis.patch.yml. DSH_HOME
# defaults to ~/.dsh. The file is a YAML list of patches: keep the entries
# already there, or replace a lone [] with this one.
- insert:
    - id: cua-driver
      name: '@deepseek-ai/dsh-mcp-client'
      config:
        serverName: cua-driver
        transport: stdio
        command: '{yaml}'
        args: [mcp]"
        ),
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    /// #7285: pasting the Hermes snippet under an existing `mcp_servers`
    /// mapping must leave one valid mapping holding both servers, not a
    /// duplicate top-level key that Hermes' YAML loader rejects.
    #[test]
    fn hermes_snippet_merges_into_existing_mcp_servers() {
        let binary = r"C:\Users\o'neil\cua-driver.exe";
        let snippet = super::config("hermes", binary).unwrap();
        let existing =
            "model: x\nmcp_servers:\n  telegram:\n    command: telegram-mcp\n    args: []\n";
        let fresh = "model: x\nmcp_servers:\n";

        for base in [existing, fresh] {
            let merged = format!("{base}{snippet}");
            let config: serde_yaml_ng::Value = serde_yaml_ng::from_str(&merged)
                .unwrap_or_else(|error| panic!("{error}\n{merged}"));
            let entry = &config["mcp_servers"]["cua-driver"];
            assert_eq!(entry["command"].as_str(), Some(binary), "{merged}");
            assert_eq!(entry["args"][0].as_str(), Some("mcp"), "{merged}");
            assert_eq!(config["model"].as_str(), Some("x"), "{merged}");
        }
        let merged: serde_yaml_ng::Value =
            serde_yaml_ng::from_str(&format!("{existing}{snippet}")).unwrap();
        assert_eq!(
            merged["mcp_servers"]["telegram"]["command"].as_str(),
            Some("telegram-mcp")
        );
        assert!(
            !snippet.lines().any(|line| line.starts_with("mcp_servers")),
            "snippet must not repeat the top-level key:\n{snippet}"
        );
    }
}
