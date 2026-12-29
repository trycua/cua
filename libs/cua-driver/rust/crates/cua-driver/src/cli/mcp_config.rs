// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! `cua-driver mcp-config`: the setup each MCP client expects.

/// The Hermes `~/.hermes/config.yaml` snippet: the `cua-driver` entry only,
/// indented to sit under the existing top-level `mcp_servers` mapping.
///
/// Hermes configs normally already have `mcp_servers`, and its loader rejects
/// a second top-level key of the same name, so the snippet never repeats the
/// key itself; the comment says to add it when the file has none. The command
/// is single-quoted so a Windows path's backslashes stay literal in YAML.
fn hermes_mcp_config_snippet(binary: &str) -> String {
    let command = binary.replace('\'', "''");
    format!(
        "# Hermes: add this entry under the existing top-level mcp_servers key in\n\
         # ~/.hermes/config.yaml, keeping its indentation. If the file has no\n\
         # mcp_servers key yet, add a line `mcp_servers:` above it first. Then\n\
         # run /reload-mcp inside Hermes.\n\
         \x20 cua-driver:\n\
         \x20   command: '{command}'\n\
         \x20   args: [mcp]\n"
    )
}

/// Print client-specific connection guidance (MCP config where supported).
///
/// Without a client, prints the generic JSON snippet.
///
/// A named client also gets the skill pack for its agent, because agents
/// connected over MCP rarely read the skill resource on their own. One line
/// on stderr (stdout stays the pasteable config) says where it went; pass
/// `no_skills` (`--no-skills`) to leave the agent's skills folder alone. Only a
/// failure to print the config exits nonzero: a skill pack that cannot be
/// installed is reported and does not fail the command.
pub(super) fn run(client: Option<&str>, no_skills: bool) {
    let binary = std::env::current_exe()
        .ok()
        .and_then(|p| p.to_str().map(str::to_owned))
        .unwrap_or_else(|| "cua-driver".to_owned());
    // Quoted and escaped: a Windows path has backslashes.
    let json_binary = serde_json::to_string(&binary).expect("a string serializes");

    match client {
        None | Some("") => {
            println!(
                r#"{{
  "mcpServers": {{
    "cua-driver": {{
      "command": {json_binary},
      "args": ["mcp"]
    }}
  }}
}}"#
            );
        }
        Some("claude") | Some("claude-code") => {
            // The server is registered as `cua-driver`, the same name every
            // other client uses (older versions used `cua-computer-use`;
            // `cua-driver connect` still recognises it). We emit `--scope user` so the entry lands in
            // `~/.claude.json` and is visible from every Claude Code
            // session regardless of cwd. Without it, `claude mcp add`
            // defaults to the per-project config (`<cwd>/.claude.json`),
            // which is the source of the "registered cua-driver but
            // Claude Code doesn't see it" surprise users hit.
            //
            // Why `add-json` instead of `add -- BIN --flag`? PowerShell's
            // native-command arg parser mangles long flags after a bare
            // `--`, so the canonical `claude mcp add NAME -- BIN mcp
            // --extra-flag` form errors with "unknown option …" on
            // Windows. `add-json` takes the whole config as one JSON
            // string, sidestepping the bare-dash issue.
            //
            // Why a per-OS escape on the JSON literal? PowerShell 5.1's
            // native-command arg passing strips the inner `"` characters
            // when crossing the PS → exe boundary unless they're
            // backslash-escaped inside the single-quoted literal. The
            // bash form keeps the raw quotes. The two escapings are
            // mutually exclusive — verified by piping each into the
            // other shell — so we emit per-host.
            //
            // Forward slashes in the binary path because Windows accepts
            // them and avoid backslash-soup inside the JSON literal.
            let normalised = binary.replace('\\', "/");
            let cfg = serde_json::json!({
                "command": normalised,
                "args": ["mcp"],
            });
            let json = cfg.to_string();
            #[cfg(windows)]
            let json = json.replace('"', "\\\"");
            println!("claude mcp add-json --scope user cua-driver '{}'", json);
        }
        Some("codex") => {
            println!("codex mcp add cua-driver -- {binary} mcp");
        }
        Some("cursor") => {
            println!(
                r#"{{
  "mcpServers": {{
    "cua-driver": {{
      "command": {json_binary},
      "args": ["mcp"],
      "type": "stdio"
    }}
  }}
}}"#
            );
        }
        Some("openclaw") => {
            println!(
                "openclaw mcp set cua-driver '{{\"command\":{json_binary},\"args\":[\"mcp\"]}}'"
            );
        }
        Some("opencode") => {
            println!(
                r#"// add to "mcp.servers" in opencode.json (OpenCode V2):
// Native Wayland is on by default on Hyprland, GNOME, KDE, Sway and niri. To change that, add
// "environment": {{"CUA_DRIVER_RS_ENABLE_WAYLAND": "0"}} to turn it off, or "1" on another compositor.
{{
  "$schema": "https://opencode.ai/config.json",
  "mcp": {{
    "servers": {{
      "cua-driver": {{
        "type": "local",
        "command": [{json_binary}, "mcp"],
        "codemode": false,
        "disabled": false
      }}
    }}
  }}
}}"#
            );
        }
        Some("hermes") => {
            print!("{}", hermes_mcp_config_snippet(&binary));
        }
        Some("antigravity") | Some("gemini") => {
            // Google Antigravity CLI (the `agy` binary, successor to Gemini
            // CLI as of May 2026 — Gemini CLI support sunsets 2026-06-18 for
            // consumers per the developers.googleblog.com transition post)
            // has no `agy mcp add` subcommand: MCP servers are registered by
            // editing JSON directly. Both Antigravity CLI and Antigravity
            // IDE read from the SAME mcp_config.json at:
            //
            //   Unix:    ~/.gemini/config/mcp_config.json
            //   Windows: %USERPROFILE%\.gemini\config\mcp_config.json
            //
            // (Antigravity inherited the `.gemini` directory tree from the
            // old Gemini CLI install path on purpose — same config carries
            // over.) An additional CLI-only path at
            // ~/.gemini/antigravity-cli/mcp_config.json takes precedence
            // for CLI when present; we register at the shared path so the
            // IDE picks the same server up.
            //
            // Reload after edit: restart `agy` (Antigravity CLI has no
            // mid-session config-reload hook).
            //
            // The `gemini` client alias points at the same instructions
            // so anyone with old muscle memory typing `--client gemini`
            // gets the right (forward-compatible) config.
            let normalised = binary.replace('\\', "/");
            // Emit the full mcp_config.json envelope so the user can paste
            // it verbatim into a fresh file (or merge under "mcpServers" in
            // an existing one). Single pretty-printed JSON object keeps
            // both shapes — full file and merge fragment — useful.
            let full = serde_json::json!({
                "mcpServers": {
                    "cua-driver": {
                        "command": normalised,
                        "args": ["mcp"],
                    }
                }
            });
            let pretty = serde_json::to_string_pretty(&full).unwrap_or_else(|_| full.to_string());
            println!(
                "# Antigravity CLI (the `agy` binary) reads MCP server configs from:\n\
                 #   ~/.gemini/config/mcp_config.json   (Unix)\n\
                 #   %USERPROFILE%\\.gemini\\config\\mcp_config.json   (Windows)\n\
                 #\n\
                 # No `agy` subcommand for this — drop the JSON below into that file (or\n\
                 # merge under the existing top-level \"mcpServers\" object if it already\n\
                 # exists), then restart `agy` to pick up the change.\n\
                 #\n\
                 # The same file is shared with the Antigravity IDE.\n\
                 {pretty}",
            );
        }
        Some("pi") => {
            println!(
                "Pi (badlogic/pi-mono) does not support MCP natively — the author\n\
                 has stated MCP support will not be added for context-budget reasons.\n\n\
                 Use cua-driver as a plain CLI from inside Pi instead:\n\n\
                     {binary} list_apps\n\
                     {binary} click  '{{\"pid\": 1234, \"x\": 100, \"y\": 200}}'\n\
                     {binary} --help        # full tool catalog\n\n\
                 Each call is one-shot and returns JSON / text on stdout, which is\n\
                 exactly the shape Pi is designed around."
            );
        }
        Some("prime-agent") => {
            println!(
                "Prime Agent loads Agent Skills and can call cua-driver directly from its\n\
                 persistent IPython control environment. No MCP registration is required.\n\n\
                 Install and verify the Cua Driver skill pack:\n\n\
                     {binary} skills install\n\
                     {binary} skills status\n\n\
                 Then run /reload in Prime Agent (or start a new session) and ask it to\n\
                 use the Cua Driver skill. Use /skill:cua-driver to invoke it explicitly.\n\
                 The skill calls the cua-driver CLI with a snapshot/action/verify workflow."
            );
        }
        Some("qwen") | Some("qwen-code") => {
            // Qwen Code (Alibaba's open-source coding CLI, a Gemini-CLI fork).
            // Config: ~/.qwen/settings.json (user) or .qwen/settings.json
            // (project), top-level "mcpServers" keyed by name. It also ships a
            // CLI: `qwen mcp add <name> <command> [args...]`.
            println!("qwen mcp add cua-driver {binary} mcp");
        }
        Some("droid") | Some("factory") => {
            // Factory Droid CLI. Config: ~/.factory/mcp.json (user) or
            // .factory/mcp.json (folder/project), top-level "mcpServers" with
            // "type":"stdio". The CLI takes command+args as one quoted string.
            println!("droid mcp add cua-driver \"{binary} mcp\"");
        }
        Some("zcode") => {
            // ZCode by Z.ai (GLM coding harness) — a GUI app. MCP servers are
            // added in Settings -> MCP Servers -> New MCP Server (type: stdio),
            // or by pasting JSON under "Full configuration". No CLI and no
            // documented config-file path, so emit the JSON to paste. (Z.ai's
            // separate `zai` CLI does have `zai mcp add` — noted below.)
            let normalised = binary.replace('\\', "/");
            let full = serde_json::json!({
                "mcpServers": {
                    "cua-driver": {
                        "command": normalised,
                        "args": ["mcp"],
                        "type": "stdio",
                    }
                }
            });
            let pretty = serde_json::to_string_pretty(&full).unwrap_or_else(|_| full.to_string());
            println!(
                "# ZCode (Z.ai) is a GUI app — add via Settings -> MCP Servers ->\n\
                 # New MCP Server (type: stdio), or paste this under \"Full\n\
                 # configuration\". If you use Z.ai's `zai` CLI instead, run:\n\
                 #   zai mcp add cua-driver --transport stdio --command \"{binary}\" --args mcp\n\
                 {pretty}",
            );
        }
        Some("deepseek-harness") => {
            // DeepSeek Harness composes Cordis patch layers. A user layer is a
            // top-level YAML list; this inserts one generic MCP client row.
            // No skill-filesystem row: DSH's base bundle already mounts that
            // provider, and it scans ~/.agents/skills, where the pack lands.
            let command = binary.replace('\'', "''");
            println!("# DeepSeek Harness: append this entry to $DSH_HOME/cordis.patch.yml (every");
            println!("# profile) or $DSH_HOME/profiles/<profile>/cordis.patch.yml. DSH_HOME");
            println!("# defaults to ~/.dsh. The file is a YAML list of patches: keep the entries");
            println!("# already there, or replace a lone [] with this one.");
            println!("- insert:");
            println!("    - id: cua-driver");
            println!("      name: '@deepseek-ai/dsh-mcp-client'");
            println!("      config:");
            println!("        serverName: cua-driver");
            println!("        transport: stdio");
            println!("        command: '{command}'");
            println!("        args: [mcp]");
        }
        Some(other) => {
            eprintln!("Unknown client '{other}'. Valid: claude, codex, cursor, antigravity, openclaw, opencode, hermes, pi, prime-agent, qwen, droid, zcode, deepseek-harness.");
            super::exit(2);
        }
    }

    // A client that got past the match above is a known one.
    if let Some(client) = client.filter(|client| !client.is_empty()) {
        if !no_skills {
            if let Some(line) = crate::skills::install_for_client_line(client) {
                eprintln!("{line}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    /// #7285: pasting the Hermes snippet under an existing `mcp_servers`
    /// mapping must leave one valid mapping holding both servers, not a
    /// duplicate top-level key that Hermes' YAML loader rejects.
    #[test]
    fn hermes_snippet_merges_into_existing_mcp_servers() {
        let binary = r"C:\Users\o'neil\cua-driver.exe";
        let snippet = super::hermes_mcp_config_snippet(binary);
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
