//! End-to-end behaviour of cua-agent-setup against fixture configs for every
//! agent format, always in a temporary HOME (never the real one).

mod common;

use cua_agent_setup::{
    AGENTS, AgentSetup, Change, Format, HostEnv, McpServer, Outcome, Parts, Target, registry,
};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

/// A sign-in already waiting in this process is not started twice, and
/// `cargo test` runs these tests in one process: they take turns.
#[cfg(unix)]
fn one_sign_in_test() -> std::sync::MutexGuard<'static, ()> {
    static ONE: std::sync::Mutex<()> = std::sync::Mutex::new(());
    ONE.lock().unwrap_or_else(|e| e.into_inner())
}

struct T {
    _dir: tempfile::TempDir,
    home: PathBuf,
    env: HostEnv,
}

impl T {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let env = HostEnv::isolated(&home);
        T {
            _dir: dir,
            home,
            env,
        }
    }
    fn setup(&self) -> AgentSetup {
        AgentSetup::new(self.env.clone())
    }
    fn write(&self, rel: &str, text: &str) -> PathBuf {
        let p = self.home.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, text).unwrap();
        common::native(p)
    }
    fn read(&self, p: &Path) -> String {
        std::fs::read_to_string(p).unwrap()
    }
    fn backups_of(&self, p: &Path) -> Vec<PathBuf> {
        let name = p.file_name().unwrap().to_string_lossy().to_string();
        let mut v: Vec<PathBuf> = std::fs::read_dir(p.parent().unwrap())
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .filter(|x| {
                x.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with(&format!("{name}.cua-backup-"))
            })
            .collect();
        v.sort();
        v
    }
}

#[test]
fn windows_gui_finds_claude_in_user_install_dirs_without_path() {
    use cua_agent_setup::Os;
    let mut t = T::new();
    t.env.os = Os::Windows;
    assert!(t.env.path.is_empty());
    let exe = t.write(".local/bin/claude.exe", "MZ");
    for suffix in ["exe", "cmd", "bat"] {
        let p = t.write(&format!(".local/bin/claude.{suffix}"), "MZ");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        assert!(p.is_file());
    }
    assert_eq!(
        t.env.well_known_bin_dirs(),
        vec![
            t.home.join(".local/bin"),
            t.home.join("AppData/Roaming/npm"),
            t.home.join(".bun/bin"),
            t.home.join(".cargo/bin"),
        ]
    );
    let roaming = t.home.join("roaming");
    t.env
        .vars
        .insert("APPDATA".into(), roaming.to_string_lossy().into_owned());
    assert_eq!(t.env.well_known_bin_dirs()[1], roaming.join("npm"));
    t.env.path.extend(t.env.well_known_bin_dirs());
    let claude = t
        .setup()
        .detect()
        .into_iter()
        .find(|a| a.id == "claude-code")
        .unwrap();
    assert!(claude.evidence.contains(&format!("bin:{}", exe.display())));
    assert_eq!(t.env.which("claude"), Some(exe.clone()));
    std::fs::remove_file(exe).unwrap();
    assert_eq!(
        t.env.which("claude"),
        Some(t.home.join(".local/bin/claude.cmd"))
    );
    std::fs::remove_file(t.home.join(".local/bin/claude.cmd")).unwrap();
    assert_eq!(
        t.env.which("claude"),
        Some(t.home.join(".local/bin/claude.bat"))
    );
    t.env.path.insert(0, t.home.join("inherited"));
    let inherited = t.write("inherited/claude.exe", "MZ");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&inherited, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    assert_eq!(t.env.which("claude"), Some(inherited));
}

fn server() -> McpServer {
    McpServer::new("/opt/cua/bin/cua")
}

fn ids(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| s.to_string()).collect()
}

fn one(out: Vec<Outcome>) -> Outcome {
    assert_eq!(out.len(), 1, "{out:#?}");
    out.into_iter().next().unwrap()
}

/// A stand-in cua-driver at `path`: `mcp` answers one MCP `initialize`
/// (or, when `answers` is false, reads it and never answers).
#[cfg(unix)]
fn fake_driver(path: &Path, answers: bool) -> PathBuf {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let body = if answers {
        "read line\nprintf '%s\\n' 'not json: a log line'\nprintf '%s\\n' '{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"protocolVersion\":\"2025-06-18\",\"capabilities\":{},\"serverInfo\":{\"name\":\"cua-driver\",\"version\":\"9.9.9\"}}}'\n"
    } else {
        "read line\nexit 3\n"
    };
    common::write_executable(
        path,
        format!("#!/bin/sh\n[ \"$1\" = mcp ] || exit 2\n{body}"),
    );
    path.to_path_buf()
}

/// A user config for `agent` holding one unrelated server (and comments
/// where the format has them), plus the parsed path to the servers object.
fn fixture(agent: &str) -> (&'static str, String) {
    match agent {
        "claude-code" => (
            ".claude.json",
            "{\n  \"numStartups\": 12,\n  \"mcpServers\": {\n    \"other\": {\"type\": \"stdio\", \"command\": \"other-mcp\", \"args\": []}\n  },\n  \"projects\": {}\n}\n".into(),
        ),
        "codex" | "t3code" => (
            ".codex/config.toml",
            "# my codex config\nmodel = \"gpt-5\" # pinned\n\n[mcp_servers.other]\ncommand = \"other-mcp\" # keep\nargs = []\n".into(),
        ),
        "cursor" => (".cursor/mcp.json", jsonc("mcpServers", "\"type\": \"stdio\", \"command\": \"other-mcp\"")),
        "gemini-cli" => (".gemini/settings.json", jsonc("mcpServers", "\"command\": \"other-mcp\"")),
        "cline" => (".cline/data/settings/cline_mcp_settings.json", jsonc("mcpServers", "\"command\": \"other-mcp\", \"disabled\": false")),
        "kiro" => (".kiro/settings/mcp.json", jsonc("mcpServers", "\"command\": \"other-mcp\"")),
        "openclaw" => (
            ".openclaw/openclaw.json",
            "{\n  // JSON5 config\n  agents: { defaults: { model: 'x' } },\n  mcp: {\n    servers: {\n      other: { command: 'other-mcp', args: [] },\n    },\n  },\n}\n".into(),
        ),
        "opencode" => (
            ".config/opencode/opencode.json",
            "{\n  \"$schema\": \"https://opencode.ai/config.json\",\n  // mine\n  \"mcp\": {\n    \"other\": {\"type\": \"local\", \"command\": [\"other-mcp\"], \"enabled\": true}\n  }\n}\n".into(),
        ),
        "windsurf" => (".config/devin/mcp_config.json", jsonc("mcpServers", "\"command\": \"other-mcp\"")),
        "copilot-cli" => (".copilot/mcp-config.json", jsonc("mcpServers", "\"type\": \"local\", \"command\": \"other-mcp\", \"tools\": [\"*\"]")),
        "amp" => (
            ".config/amp/settings.json",
            "{\n  // amp\n  \"amp.notifications.enabled\": true,\n  \"amp.mcpServers\": {\n    \"other\": {\"command\": \"other-mcp\"}\n  }\n}\n".into(),
        ),
        "goose" => (
            ".config/goose/config.yaml",
            "# goose config\nGOOSE_PROVIDER: anthropic\nextensions:\n  other:\n    type: stdio\n    name: other\n    cmd: other-mcp\n    args: []\n    enabled: true\n".into(),
        ),
        "hermes" => (hermes_rel("config.yaml"), HERMES_CONFIG.into()),
        "zed" => (
            ".config/zed/settings.json",
            "// Zed settings\n{\n  \"theme\": \"One Dark\",\n  \"context_servers\": {\n    \"other\": {\"command\": \"other-mcp\", \"args\": []}\n  }\n}\n".into(),
        ),
        "vscode" => (vscode_rel(), jsonc("servers", "\"type\": \"stdio\", \"command\": \"other-mcp\"")),
        "antigravity" => (".gemini/config/mcp_config.json", jsonc("mcpServers", "\"command\": \"other-mcp\"")),
        other => panic!("no fixture for {other}"),
    }
}

/// A Hermes config.yaml as `hermes setup` leaves it: the seeded template's
/// comments (including a commented-out `mcp_servers` example), live
/// settings, and one MCP server of the user's.
const HERMES_CONFIG: &str = "# Hermes Agent configuration\nmodel:\n  default: anthropic/claude-opus-4.6  # pick one\n  provider: openrouter\n\n# mcp_servers:\n#   time:\n#     command: uvx\n#     args: [\"mcp-server-time\"]\nmcp_servers:\n  other:\n    command: other-mcp  # mine\n    args: []\n\napprovals:\n  mode: smart\n";

/// `rel` under the default Hermes home of this OS.
fn hermes_rel(rel: &str) -> &'static str {
    let base = if cfg!(windows) {
        "AppData/Local/hermes"
    } else {
        ".hermes"
    };
    Box::leak(format!("{base}/{rel}").into_boxed_str())
}

fn vscode_rel() -> &'static str {
    if cfg!(target_os = "macos") {
        "Library/Application Support/Code/User/mcp.json"
    } else if cfg!(windows) {
        "AppData/Roaming/Code/User/mcp.json"
    } else {
        ".config/Code/User/mcp.json"
    }
}

fn jsonc(key: &str, other_fields: &str) -> String {
    format!(
        "{{\n  // user comment\n  \"{key}\": {{\n    /* other server */\n    \"other\": {{{other_fields}}},\n  }},\n  \"unrelated\": [1, 2, 3],\n}}\n"
    )
}

fn has_comment(format: Format, agent: &str) -> Option<&'static str> {
    match (format, agent) {
        (Format::Yaml, "goose") => Some("# goose config"),
        (Format::Yaml, _) => Some("# mcp_servers:\n#   time:"),
        (_, "claude-code") => None,
        (Format::Toml, _) => Some("# my codex config"),
        (_, "openclaw") => Some("// JSON5 config"),
        (_, "opencode") => Some("// mine"),
        (_, "amp") => Some("// amp"),
        (_, "zed") => Some("// Zed settings"),
        _ => Some("/* other server */"),
    }
}

#[test]
fn every_mcp_agent_merges_idempotently_backs_up_and_removes_only_its_entry() {
    let with_mcp: Vec<&registry::AgentSpec> = AGENTS.iter().filter(|a| a.mcp.is_some()).collect();
    assert!(with_mcp.len() >= 14, "registry lost agents");
    for a in with_mcp {
        let t = T::new();
        let (rel, text) = fixture(a.id);
        let file = t.write(rel, &text);
        let m = a.mcp.unwrap();
        let s = t.setup();

        // Configure.
        let o = one(s.configure_mcp(&ids(&[a.id]), &server()).unwrap());
        assert_eq!(o.change, Change::Created, "{}: {o:?}", a.id);
        assert_eq!(o.path, file, "{}", a.id);
        let after = t.read(&file);
        let entry = cua_agent_setup_get(m.format, &file, &after, m.key_path, "cua");
        assert_eq!(
            entry,
            Some(cua_agent_setup::edit_value(&m.shape.fields(&server()))),
            "{}:\n{after}",
            a.id
        );
        assert!(
            cua_agent_setup_get(m.format, &file, &after, m.key_path, "other").is_some(),
            "{} lost the other server:\n{after}",
            a.id
        );
        if let Some(c) = has_comment(m.format, a.id) {
            assert!(after.contains(c), "{} lost comment {c:?}:\n{after}", a.id);
        }
        // Backup of the original, once.
        let backups = t.backups_of(&file);
        assert_eq!(backups.len(), 1, "{}", a.id);
        assert_eq!(t.read(&backups[0]), text, "{}", a.id);
        assert_eq!(o.backup.as_deref(), Some(backups[0].as_path()));

        // Idempotent: unchanged, no new backup, same bytes.
        let o = one(s.configure_mcp(&ids(&[a.id]), &server()).unwrap());
        assert_eq!(o.change, Change::Unchanged, "{}", a.id);
        assert_eq!(t.read(&file), after, "{}", a.id);
        assert_eq!(t.backups_of(&file).len(), 1);

        // Status.
        let st = s.detect().into_iter().find(|x| x.id == a.id).unwrap();
        assert!(st.cua_configured && st.cua_managed, "{}: {st:?}", a.id);
        assert_eq!(st.mcp_config.as_deref(), Some(file.as_path()));
        // T3 Code's config is Codex's: it doesn't mark T3 Code installed.
        assert!(
            st.installed || a.id == "t3code",
            "{}: the config marks it installed",
            a.id
        );

        // A new command updates the entry (still one backup).
        let o = one(s
            .configure_mcp(&ids(&[a.id]), &McpServer::new("/new/cua"))
            .unwrap());
        assert_eq!(o.change, Change::Updated, "{}", a.id);
        assert_eq!(t.backups_of(&file).len(), 1);

        // Remove: only ours goes, the other server and comments stay.
        let o = one(s
            .remove(
                &ids(&[a.id]),
                Parts {
                    skills: false,
                    mcp: true,
                },
            )
            .unwrap());
        assert_eq!(o.change, Change::Removed, "{}: {o:?}", a.id);
        let removed = t.read(&file);
        assert!(
            cua_agent_setup_get(m.format, &file, &removed, m.key_path, "cua").is_none(),
            "{}",
            a.id
        );
        assert!(
            cua_agent_setup_get(m.format, &file, &removed, m.key_path, "other").is_some(),
            "{}",
            a.id
        );
        if let Some(c) = has_comment(m.format, a.id) {
            assert!(removed.contains(c), "{}", a.id);
        }
        if matches!(m.format, Format::Toml | Format::Yaml) {
            assert_eq!(removed, text, "{}: round-trips byte for byte", a.id);
        }
        // Removing again is a no-op.
        let o = one(s.remove(&ids(&[a.id]), Parts::ALL).unwrap());
        assert_eq!(o.change, Change::Skipped, "{}", a.id);
        assert_eq!(t.read(&file), removed);
    }
}

// Thin wrappers over the crate's public test helpers.
fn cua_agent_setup_get(
    f: Format,
    file: &Path,
    text: &str,
    key: &[&str],
    name: &str,
) -> Option<Value> {
    cua_agent_setup::edit_get(f, file, text, key, name).unwrap()
}

#[test]
fn missing_configs_are_created_with_private_permissions() {
    let t = T::new();
    let s = t.setup();
    let out = s
        .configure_mcp(&ids(&["codex", "cursor", "opencode", "goose"]), &server())
        .unwrap();
    for o in &out {
        assert_eq!(o.change, Change::Created, "{o:?}");
        assert!(o.backup.is_none(), "nothing to back up");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&o.path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600, "{}", o.path.display());
        }
    }
    let codex = t.read(&t.home.join(".codex/config.toml"));
    assert_eq!(
        codex,
        "[mcp_servers.cua]\ncommand = \"/opt/cua/bin/cua\"\nargs = [\"mcp\"]\n"
    );
    let oc: Value =
        serde_json::from_str(&t.read(&t.home.join(".config/opencode/opencode.json"))).unwrap();
    assert_eq!(
        oc["mcp"]["cua"],
        json!({"type": "local", "command": ["/opt/cua/bin/cua", "mcp"], "enabled": true})
    );
}

#[test]
fn malformed_configs_fail_clearly_and_are_not_touched() {
    let t = T::new();
    let broken_json = t.write(".cursor/mcp.json", "{ \"mcpServers\": { \"other\": ");
    let broken_toml = t.write(".codex/config.toml", "[mcp_servers.other\ncommand = 1\n");
    let wrong_shape = t.write(".kiro/settings/mcp.json", "{\"mcpServers\": [1]}");
    // A commented YAML file whose servers are a flow mapping: the splice
    // does not handle it, and a serde round trip would drop the comment.
    let commented_yaml = t.write(
        ".config/goose/config.yaml",
        "# mine\nextensions: {other: {cmd: x}}\n",
    );
    let s = t.setup();
    let out = s
        .configure_mcp(
            &ids(&["cursor", "codex", "kiro", "goose", "gemini-cli"]),
            &server(),
        )
        .unwrap();
    for (o, p) in out
        .iter()
        .zip([&broken_json, &broken_toml, &wrong_shape, &commented_yaml])
    {
        assert_eq!(o.change, Change::Failed, "{o:?}");
        assert!(o.detail.contains(&p.display().to_string()), "{}", o.detail);
        assert!(o.detail.contains("left unchanged"), "{}", o.detail);
        assert!(t.backups_of(p).is_empty());
    }
    assert_eq!(t.read(&broken_json), "{ \"mcpServers\": { \"other\": ");
    assert_eq!(t.read(&broken_toml), "[mcp_servers.other\ncommand = 1\n");
    assert_eq!(
        t.read(&commented_yaml),
        "# mine\nextensions: {other: {cmd: x}}\n"
    );
    // The healthy agent in the same batch still got configured.
    assert_eq!(out[4].change, Change::Created);
    // Detection reports the error instead of guessing.
    let st = s.detect().into_iter().find(|a| a.id == "cursor").unwrap();
    assert!(
        st.error.as_deref().unwrap().contains("left unchanged"),
        "{st:?}"
    );
    assert!(!st.cua_configured);
}

#[test]
fn a_foreign_cua_entry_is_restored_on_remove_and_user_edits_are_respected() {
    let t = T::new();
    let file = t.write(
        ".cursor/mcp.json",
        "{\"mcpServers\": {\"cua\": {\"command\": \"python\", \"args\": [\"my_cua.py\"]}}}",
    );
    let s = t.setup();
    assert_eq!(
        one(s.configure_mcp(&ids(&["cursor"]), &server()).unwrap()).change,
        Change::Updated
    );
    let o = one(s.remove(&ids(&["cursor"]), Parts::ALL).unwrap());
    assert_eq!(o.detail, "restored the previous entry");
    let v: Value = serde_json::from_str(&t.read(&file)).unwrap();
    assert_eq!(
        v["mcpServers"]["cua"],
        json!({"command": "python", "args": ["my_cua.py"]})
    );

    // An old cua registration (for example `cua daemon mcp` from the Spaces
    // app) is replaced, and remove deletes it rather than restoring it.
    let t = T::new();
    let file = t.write(
        ".cursor/mcp.json",
        "{\"mcpServers\": {\"cua\": {\"command\": \"/usr/local/bin/cua\", \"args\": [\"daemon\", \"mcp\"]}}}",
    );
    let s = t.setup();
    s.configure_mcp(&ids(&["cursor"]), &server()).unwrap();
    s.remove(&ids(&["cursor"]), Parts::ALL).unwrap();
    let v: Value = serde_json::from_str(&t.read(&file)).unwrap();
    assert!(v["mcpServers"].get("cua").is_none(), "{v}");

    // The user edits our entry afterwards: remove leaves it alone.
    let t = T::new();
    let s = t.setup();
    s.configure_mcp(&ids(&["gemini-cli"]), &server()).unwrap();
    let file = t.home.join(".gemini/settings.json");
    let edited = "{\"mcpServers\": {\"cua\": {\"command\": \"/opt/cua/bin/cua\", \"args\": [\"mcp\", \"--permissions\", \"sandbox:all\"]}}}";
    std::fs::write(&file, edited).unwrap();
    let o = one(s.remove(&ids(&["gemini-cli"]), Parts::ALL).unwrap());
    assert_eq!(o.change, Change::Skipped);
    assert!(
        o.detail.contains("changed since cua wrote it"),
        "{}",
        o.detail
    );
    assert_eq!(t.read(&file), edited);
}

#[test]
fn agent_overrides_and_xdg_are_honored() {
    let mut t = T::new();
    let codex_home = t.home.join("elsewhere/codex");
    let claude_dir = t.home.join("elsewhere/claude");
    let xdg = t.home.join("xdg");
    t.env
        .vars
        .insert("CODEX_HOME".into(), codex_home.display().to_string());
    t.env
        .vars
        .insert("CLAUDE_CONFIG_DIR".into(), claude_dir.display().to_string());
    t.env
        .vars
        .insert("XDG_CONFIG_HOME".into(), xdg.display().to_string());
    let s = t.setup();
    let out = s
        .configure_mcp(
            &ids(&["codex", "claude-code", "opencode", "amp"]),
            &server(),
        )
        .unwrap();
    let paths: Vec<PathBuf> = out.iter().map(|o| o.path.clone()).collect();
    assert_eq!(
        paths,
        [
            codex_home.join("config.toml"),
            claude_dir.join(".claude.json"),
            xdg.join("opencode/opencode.json"),
            xdg.join("amp/settings.json"),
        ]
    );
    let skills = s
        .install_skills(&ids(&["claude-code"]), &ids(&["cua-spaces"]), false)
        .unwrap();
    assert_eq!(one(skills).path, claude_dir.join("skills/cua-spaces"));
    // CUA_HOME moves the state file.
    t.env.vars.insert(
        "CUA_HOME".into(),
        t.home.join("cuahome").display().to_string(),
    );
    assert_eq!(
        t.setup().state_path(),
        t.home.join("cuahome/agent-setup.json")
    );
}

#[test]
fn opencode_prefers_an_existing_jsonc_file() {
    let t = T::new();
    let file = t.write(".config/opencode/opencode.jsonc", "{\n  // keep\n}\n");
    let o = one(t
        .setup()
        .configure_mcp(&ids(&["opencode"]), &server())
        .unwrap());
    assert_eq!(o.path, file);
    assert!(t.read(&file).contains("// keep"));
    assert!(!t.home.join(".config/opencode/opencode.json").exists());
}

#[cfg(unix)]
#[test]
fn a_symlinked_config_is_edited_through_the_link() {
    let t = T::new();
    let real = t.write("dotfiles/mcp.json", "{\"mcpServers\": {}}");
    std::fs::create_dir_all(t.home.join(".cursor")).unwrap();
    let link = t.home.join(".cursor/mcp.json");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    t.setup()
        .configure_mcp(&ids(&["cursor"]), &server())
        .unwrap();
    assert!(
        std::fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert!(t.read(&real).contains("/opt/cua/bin/cua"));
}

#[test]
fn detection_uses_path_markers_and_app_bundles() {
    let mut t = T::new();
    let s = t.setup();
    assert!(
        s.detect().iter().all(|a| !a.installed),
        "empty home detects nothing"
    );
    assert_eq!(s.select("all").unwrap(), Vec::<String>::new());

    let bin = t.home.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let codex = bin.join(if cfg!(windows) { "codex.exe" } else { "codex" });
    #[cfg(unix)]
    {
        common::write_executable(&codex, "#!/bin/sh\n");
        // A non-executable file is not a binary.
        std::fs::write(bin.join("claude"), "").unwrap();
    }
    // Windows has no executable bit: any `codex.exe` file is a binary.
    #[cfg(not(unix))]
    std::fs::write(&codex, "MZ").unwrap();
    t.env.path = vec![bin.clone()];
    std::fs::create_dir_all(t.home.join(".kiro")).unwrap();
    std::fs::create_dir_all(t.home.join("Applications/Cursor.app")).unwrap();
    let s = t.setup();
    let st = s.detect();
    let get = |id: &str| st.iter().find(|a| a.id == id).unwrap();
    assert!(get("codex").installed);
    assert_eq!(get("codex").evidence, [format!("bin:{}", codex.display())]);
    assert!(get("kiro").installed);
    assert!(!get("claude-code").installed);
    assert_eq!(get("cursor").installed, cfg!(target_os = "macos"));
    assert!(get("pi").mcp_config.is_none(), "Pi has no MCP");
    let mut all = s.select("all").unwrap();
    all.sort();
    let mut want = vec!["codex".to_string(), "kiro".to_string()];
    if cfg!(target_os = "macos") {
        want.push("cursor".into());
    }
    want.sort();
    assert_eq!(all, want);
    assert_eq!(
        s.select("claude, openai-codex,claude").unwrap(),
        ["claude-code", "codex"]
    );
    assert!(
        s.select("nope")
            .unwrap_err()
            .to_string()
            .contains("unknown agent")
    );
    assert!(s.select("none").unwrap().is_empty());
}

#[test]
fn skills_install_once_per_shared_dir_and_remove_only_when_unused() {
    let t = T::new();
    let s = t.setup();
    let bundled = s.bundled_skills();
    let n = bundled.len();
    assert!(n >= 4);
    let agents = ids(&["codex", "gemini-cli", "claude-code", "pi"]);
    let out = s.install_skills(&agents, &[], false).unwrap();
    // ~/.agents/skills (codex, gemini, pi) + ~/.claude/skills.
    assert_eq!(out.len(), 2 * n, "{out:#?}");
    assert!(
        out.iter()
            .all(|o| o.change == Change::Created && o.target == Target::Skill)
    );
    let shared = t.home.join(".agents/skills");
    for sk in &bundled {
        assert!(shared.join(&sk.name).join("SKILL.md").is_file());
        assert!(
            t.home
                .join(".claude/skills")
                .join(&sk.name)
                .join("SKILL.md")
                .is_file()
        );
    }
    let st = s.detect();
    let codex = st.iter().find(|a| a.id == "codex").unwrap();
    assert_eq!(codex.skills_installed.len(), n);
    assert!(codex.skills_outdated.is_empty());

    // Idempotent.
    let again = s.install_skills(&agents, &[], false).unwrap();
    assert!(again.iter().all(|o| o.change == Change::Unchanged));

    // Removing codex keeps the shared copies for gemini and pi.
    let out = s.remove(&ids(&["codex"]), Parts::ALL).unwrap();
    assert!(
        out.iter()
            .filter(|o| o.target == Target::Skill && o.item != "cua-driver")
            .all(|o| o.change == Change::Skipped && o.detail.starts_with("kept for"))
    );
    assert!(shared.join("cua-volume").is_dir());

    // A user edit survives removal.
    std::fs::write(shared.join("cua-spaces/NOTES.md"), "mine").unwrap();
    s.remove(&ids(&["gemini-cli", "pi"]), Parts::ALL).unwrap();
    assert!(!shared.join("cua-volume").exists());
    assert!(shared.join("cua-spaces/NOTES.md").is_file());
    // Cua Driver's skill is not Cua Spaces': removing Spaces' entries leaves
    // it, here and in Claude's copies (untouched by removing other agents).
    assert!(shared.join("cua-driver").is_dir());
    assert!(t.home.join(".claude/skills/cua-volume").is_dir());
    assert!(t.home.join(".claude/skills/cua-driver").is_dir());
}

#[test]
fn agents_that_also_read_claude_skills_are_served_from_there() {
    let t = T::new();
    let s = t.setup();
    let n = s.bundled_skills().len();
    let claude = t.home.join(".claude/skills");
    let shared = t.home.join(".agents/skills");

    // Claude Code + Cursor: one copy, in ~/.claude/skills (Cursor loads it).
    let out = s
        .install_skills(&ids(&["claude-code", "cursor"]), &[], false)
        .unwrap();
    assert_eq!(out.len(), n, "{out:#?}");
    assert!(
        out.iter()
            .all(|o| o.path.starts_with(&claude) && o.agents == ids(&["claude-code", "cursor"]))
    );
    assert!(!shared.exists(), "no second copy for Cursor to list twice");
    let st = s.detect();
    let cursor = st.iter().find(|a| a.id == "cursor").unwrap();
    assert_eq!(cursor.skills_installed.len(), n);

    // Later, OpenCode alone: already served by cua's ~/.claude/skills copies.
    let out = s.install_skills(&ids(&["opencode"]), &[], false).unwrap();
    assert!(
        out.iter()
            .all(|o| o.path.starts_with(&claude) && o.change == Change::Unchanged)
    );
    assert!(!shared.exists());

    // Codex does not read ~/.claude/skills: it gets the shared directory.
    s.install_skills(&ids(&["codex"]), &[], false).unwrap();
    assert!(shared.join("cua-driver/SKILL.md").is_file());

    // Removing Claude Code keeps the copies Cursor and OpenCode use.
    s.remove(&ids(&["claude-code"]), Parts::ALL).unwrap();
    assert!(claude.join("cua-volume").is_dir());
    s.remove(&ids(&["cursor", "opencode"]), Parts::ALL).unwrap();
    assert!(!claude.join("cua-volume").exists());
    assert!(claude.join("cua-driver").is_dir(), "Cua Driver's stays");
}

#[test]
fn stale_spaces_python_mcp_entries_are_removed_and_others_kept() {
    let t = T::new();
    let s = t.setup();
    let cursor = t.write(
        ".cursor/mcp.json",
        r#"{"mcpServers": {"cua-spaces": {"command": "python3", "args": ["/x/apps/cua-spaces/mcp/spaces_mcp.py"]}, "other": {"command": "o"}}}"#,
    );
    let gemini = t.write(
        ".gemini/settings.json",
        r#"{"mcpServers": {"cua-spaces": {"command": "my-own-spaces-server"}}}"#,
    );
    let out = s
        .configure_mcp(&ids(&["cursor", "gemini-cli"]), &server())
        .unwrap();
    let removed: Vec<&Outcome> = out.iter().filter(|o| o.item == "cua-spaces").collect();
    assert_eq!(removed.len(), 1, "{out:#?}");
    assert_eq!(removed[0].change, Change::Removed);
    assert_eq!(removed[0].agents, ids(&["cursor"]));
    let c: Value = serde_json::from_str(&t.read(&cursor)).unwrap();
    assert!(c["mcpServers"].get("cua-spaces").is_none());
    assert_eq!(c["mcpServers"]["other"]["command"], "o");
    assert!(c["mcpServers"]["cua"].is_object());
    let g: Value = serde_json::from_str(&t.read(&gemini)).unwrap();
    assert_eq!(
        g["mcpServers"]["cua-spaces"]["command"],
        "my-own-spaces-server"
    );
    // Idempotent: nothing more to remove.
    let again = s.configure_mcp(&ids(&["cursor"]), &server()).unwrap();
    assert!(again.iter().all(|o| o.item != "cua-spaces"));
}

#[test]
fn an_entry_the_user_put_in_place_of_cuas_is_backed_up_and_restored() {
    let t = T::new();
    let s = t.setup();
    let cursor = ids(&["cursor"]);
    let file = t.write(".cursor/mcp.json", OTHER_SERVER);
    let first = one(s.configure_mcp(&cursor, &server()).unwrap())
        .backup
        .unwrap();

    let mine =
        r#"{"mcpServers":{"cua":{"command":"python","args":["my_cua.py"],"env":{"K":"v"}}}}"#;
    t.write(".cursor/mcp.json", mine);
    let o = one(s.configure_mcp(&cursor, &server()).unwrap());
    assert_eq!(o.change, Change::Updated);
    let second = o.backup.expect("a backup that holds the user's entry");
    assert_eq!(t.read(&second), mine);
    assert_eq!(t.read(&first), OTHER_SERVER, "the first backup stays");

    // Applying again does not forget it.
    s.configure_mcp(&cursor, &McpServer::new("/new/cua"))
        .unwrap();
    let o = one(s.remove(&cursor, Parts::ALL).unwrap());
    assert_eq!(o.detail, "restored the previous entry");
    let v: Value = serde_json::from_str(&t.read(&file)).unwrap();
    assert_eq!(
        v["mcpServers"]["cua"],
        json!({"command": "python", "args": ["my_cua.py"], "env": {"K": "v"}})
    );
}

/// The backup the state file records for `file`.
fn recorded_backup(t: &T, s: &AgentSetup, file: &Path) -> Option<PathBuf> {
    let state: Value = serde_json::from_str(&t.read(s.state_path())).unwrap();
    state["backups"][file.display().to_string()]
        .as_str()
        .map(PathBuf::from)
}

const OTHER_SERVER: &str = r#"{"mcpServers":{"other":{"command":"o"}}}"#;

#[test]
fn a_deleted_backup_is_taken_again_before_the_next_write() {
    let t = T::new();
    let s = t.setup();
    let file = t.write(".cursor/mcp.json", OTHER_SERVER);
    let cursor = ids(&["cursor"]);
    let first = one(s.configure_mcp(&cursor, &server()).unwrap())
        .backup
        .unwrap();
    std::fs::remove_file(&first).unwrap();

    let before = t.read(&file);
    let o = one(s
        .configure_mcp(&cursor, &McpServer::new("/new/cua"))
        .unwrap());
    assert_eq!(o.change, Change::Updated);
    let second = o.backup.expect("a new backup");
    assert_eq!(t.read(&second), before);
    assert_eq!(recorded_backup(&t, &s, &file), Some(second.clone()));

    // Removing writes the file too.
    std::fs::remove_file(&second).unwrap();
    let before = t.read(&file);
    let o = one(s.remove(&cursor, Parts::ALL).unwrap());
    assert_eq!(o.change, Change::Removed);
    assert_eq!(t.read(&o.backup.expect("a new backup")), before);
}

#[test]
fn the_original_backup_survives_repeated_applies() {
    let t = T::new();
    let s = t.setup();
    let file = t.write(".cursor/mcp.json", OTHER_SERVER);
    let cursor = ids(&["cursor"]);
    let first = one(s.configure_mcp(&cursor, &server()).unwrap())
        .backup
        .unwrap();
    for command in ["/a/cua", "/a/cua", "/b/cua", "/c/cua"] {
        let o = one(s.configure_mcp(&cursor, &McpServer::new(command)).unwrap());
        assert!(o.backup.is_none(), "{o:?}");
    }
    assert_eq!(t.backups_of(&file), std::slice::from_ref(&first));
    assert_eq!(t.read(&first), OTHER_SERVER);
    assert_eq!(recorded_backup(&t, &s, &file), Some(first));
}

#[test]
fn removing_the_last_entry_forgets_the_backup_so_later_edits_get_their_own() {
    let t = T::new();
    let s = t.setup();
    let original = r#"{"mcpServers":{"cua":{"command":"mine"}}}"#;
    let file = t.write(".cursor/mcp.json", original);
    let cursor = ids(&["cursor"]);
    let first = one(s.configure_mcp(&cursor, &server()).unwrap())
        .backup
        .unwrap();
    let driver = McpServer {
        name: "cua-driver".into(),
        ..server()
    };
    s.configure_mcp(&cursor, &driver).unwrap();

    // Cua Driver's entry is still in the file, so the backup is still tracked.
    s.remove(&cursor, Parts::ALL).unwrap();
    assert_eq!(recorded_backup(&t, &s, &file), Some(first.clone()));
    let all = cua_agent_setup::RemoveOptions {
        include_cua_driver: true,
        ..Default::default()
    };
    s.remove_with(&cursor, Parts::ALL, all).unwrap();
    let restored: Value = serde_json::from_str(&t.read(&file)).unwrap();
    assert_eq!(restored["mcpServers"], json!({"cua": {"command": "mine"}}));
    assert_eq!(recorded_backup(&t, &s, &file), None);
    assert_eq!(t.read(&first), original, "the user's copy stays on disk");

    t.write(".cursor/mcp.json", OTHER_SERVER);
    let second = one(s.configure_mcp(&cursor, &server()).unwrap())
        .backup
        .unwrap();
    assert_ne!(first, second);
    assert_eq!(t.read(&second), OTHER_SERVER);
}

#[test]
fn a_backup_an_older_version_left_recorded_after_remove_is_not_reused() {
    let t = T::new();
    let s = t.setup();
    let file = t.write(".cursor/mcp.json", OTHER_SERVER);
    let cursor = ids(&["cursor"]);
    let first = one(s.configure_mcp(&cursor, &server()).unwrap())
        .backup
        .unwrap();
    s.remove(&cursor, Parts::ALL).unwrap();
    let mut state: Value = serde_json::from_str(&t.read(s.state_path())).unwrap();
    state["backups"][file.display().to_string()] = json!(first);
    std::fs::write(s.state_path(), state.to_string()).unwrap();

    let edited = r#"{"mcpServers":{"newer":{"command":"n"}}}"#;
    t.write(".cursor/mcp.json", edited);
    let o = one(s.configure_mcp(&cursor, &server()).unwrap());
    assert_eq!(t.read(&o.backup.expect("a new backup")), edited);
}

#[cfg(unix)]
#[test]
fn a_symlink_in_place_of_the_backup_is_refused() {
    use std::os::unix::fs::PermissionsExt;
    let t = T::new();
    let s = t.setup();
    let file = t.write(".cursor/mcp.json", OTHER_SERVER);
    let cursor = ids(&["cursor"]);
    let first = one(s.configure_mcp(&cursor, &server()).unwrap())
        .backup
        .unwrap();
    let victim = t.write("victim", "keep");
    std::fs::remove_file(&first).unwrap();
    std::os::unix::fs::symlink(&victim, &first).unwrap();

    let before = t.read(&file);
    let o = one(s
        .configure_mcp(&cursor, &McpServer::new("/new/cua"))
        .unwrap());
    let second = o.backup.expect("a new backup");
    assert_ne!(first, second);
    let meta = std::fs::symlink_metadata(&second).unwrap();
    assert!(meta.is_file());
    assert_eq!(meta.permissions().mode() & 0o777, 0o600);
    assert_eq!(t.read(&second), before);
    assert_eq!(t.read(&victim), "keep");
}

#[cfg(unix)]
#[test]
fn a_symlinked_config_pointed_at_another_file_gets_a_backup_of_that_file() {
    let t = T::new();
    let s = t.setup();
    let one_file = t.write("dotfiles/one.json", OTHER_SERVER);
    let two_file = t.write("dotfiles/two.json", OTHER_SERVER);
    let link = t.home.join(".cursor/mcp.json");
    std::fs::create_dir_all(link.parent().unwrap()).unwrap();
    std::os::unix::fs::symlink(&one_file, &link).unwrap();
    let cursor = ids(&["cursor"]);
    s.configure_mcp(&cursor, &server()).unwrap();
    std::fs::remove_file(&link).unwrap();
    std::os::unix::fs::symlink(&two_file, &link).unwrap();

    s.configure_mcp(&cursor, &server()).unwrap();
    let backups = t.backups_of(&two_file);
    assert_eq!(backups.len(), 1);
    assert_eq!(t.read(&backups[0]), OTHER_SERVER);
}

#[test]
fn foreign_skill_folders_are_skipped_unless_forced() {
    let t = T::new();
    let mine = t.write(
        ".kiro/skills/cua-driver/SKILL.md",
        "---\nname: cua-driver\ndescription: my fork\n---\n",
    );
    let s = t.setup();
    let o = one(s
        .install_skills(&ids(&["kiro"]), &ids(&["cua-driver"]), false)
        .unwrap());
    assert_eq!(o.change, Change::Skipped);
    assert!(o.detail.contains("not installed by cua"), "{}", o.detail);
    assert!(t.read(&mine).contains("my fork"));
    let o = one(s
        .install_skills(&ids(&["kiro"]), &ids(&["cua-driver"]), true)
        .unwrap());
    assert_eq!(o.change, Change::Updated);
    let bak = o.backup.unwrap();
    assert!(t.read(&bak.join("SKILL.md")).contains("my fork"));
    assert!(!t.read(&mine).contains("my fork"));
    assert!(
        s.install_skills(&ids(&["kiro"]), &ids(&["nope"]), false)
            .is_err()
    );
}

#[test]
fn update_refreshes_outdated_copies_cua_wrote() {
    let t = T::new();
    let s = t.setup();
    s.install_skills(&ids(&["cline"]), &ids(&["cua-sandboxes"]), false)
        .unwrap();
    let dest = common::native(t.home.join(".cline/skills/cua-sandboxes"));
    // Pretend an older cua wrote an older version: change the content and
    // record its hash as the one cua wrote.
    std::fs::write(
        dest.join("SKILL.md"),
        "---\nname: cua-sandboxes\ndescription: old\n---\n",
    )
    .unwrap();
    let old_hash = cua_agent_setup::hash_dir(&dest).unwrap();
    let state_path = s.state_path().to_path_buf();
    let mut state: Value = serde_json::from_str(&t.read(&state_path)).unwrap();
    state["skills"][dest.display().to_string()]["hash"] = json!(old_hash);
    std::fs::write(&state_path, state.to_string()).unwrap();
    let st = s.detect().into_iter().find(|a| a.id == "cline").unwrap();
    assert_eq!(st.skills_outdated, ["cua-sandboxes"]);

    let out = s.update(None).unwrap();
    assert_eq!(one(out).change, Change::Updated);
    assert!(!t.read(&dest.join("SKILL.md")).contains("description: old"));

    // MCP: update re-points managed entries to the new command.
    s.configure_mcp(&ids(&["cline"]), &server()).unwrap();
    let out = s.update(Some(&McpServer::new("/new/cua"))).unwrap();
    assert!(
        out.iter()
            .any(|o| o.target == Target::Mcp && o.change == Change::Updated),
        "{out:#?}"
    );
}

#[test]
fn update_refreshes_a_copy_its_agent_would_now_be_served_elsewhere() {
    let t = T::new();
    let s = t.setup();
    let skill = ids(&["cua-sandboxes"]);
    // Cursor alone gets its own folder; Claude Code, set up later, gets one
    // that Cursor reads too.
    s.install_skills(&ids(&["cursor"]), &skill, false).unwrap();
    s.install_skills(&ids(&["claude-code"]), &skill, false)
        .unwrap();
    let dest = common::native(t.home.join(".agents/skills/cua-sandboxes"));
    let old = "---\nname: cua-sandboxes\ndescription: old\n---\n";
    std::fs::write(dest.join("SKILL.md"), old).unwrap();
    let state_path = s.state_path().to_path_buf();
    let mut state: Value = serde_json::from_str(&t.read(&state_path)).unwrap();
    state["skills"][dest.display().to_string()]["hash"] =
        json!(cua_agent_setup::hash_dir(&dest).unwrap());
    std::fs::write(&state_path, state.to_string()).unwrap();

    let out = s.update(None).unwrap();
    assert!(!t.read(&dest.join("SKILL.md")).contains("description: old"));
    let row = |dir: &str| {
        let dir = t.home.join(dir);
        let o = out.iter().find(|o| o.path.starts_with(&dir)).unwrap();
        (o.change, o.agents.clone())
    };
    assert_eq!(out.len(), 2, "{out:#?}");
    assert_eq!(row(".agents/skills"), (Change::Updated, ids(&["cursor"])));
    assert_eq!(
        row(".claude/skills"),
        (Change::Unchanged, ids(&["claude-code"]))
    );
    let st = s.detect().into_iter().find(|a| a.id == "cursor").unwrap();
    assert!(st.skills_outdated.is_empty(), "{st:?}");
}

#[test]
fn a_skill_the_user_installed_another_way_is_not_outdated() {
    let t = T::new();
    let s = t.setup();
    s.install_skills(&ids(&["cline"]), &ids(&["cua-sandboxes"]), false)
        .unwrap();
    let dest = t.home.join(".cline/skills/cua-sandboxes");
    // Another installer replaced it with different content that cua never
    // wrote: setup skips it without --force, so it can never match the
    // bundled copy and must not keep the agent in "not set up".
    std::fs::write(
        dest.join("SKILL.md"),
        "---\nname: cua-sandboxes\ndescription: newer from its own installer\n---\n",
    )
    .unwrap();
    let st = s.detect().into_iter().find(|a| a.id == "cline").unwrap();
    assert_eq!(st.skills_installed, ["cua-sandboxes"]);
    assert!(st.skills_outdated.is_empty(), "{st:?}");
}

#[cfg(unix)]
#[test]
fn claude_code_is_configured_through_its_own_cli_when_present() {
    let mut t = T::new();
    let bin = t.home.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let log = t.home.join("claude-argv.log");
    let config = t.home.join(".claude.json");
    let entry = "{\"mcpServers\":{\"cua\":{\"type\":\"stdio\",\"command\":\"/opt/cua/bin/cua\",\"args\":[\"mcp\"]}}}";
    // The fake writes only inside the temp home (absolute paths baked in).
    let script = format!(
        "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\ncase \"$2\" in\n  add-json) printf '%s' '{}' > '{}' ;;\n  remove) printf '%s' '{{\"mcpServers\":{{}}}}' > '{}' ;;\nesac\n",
        log.display(),
        entry,
        config.display(),
        config.display()
    );
    let claude = bin.join("claude");
    common::write_executable(&claude, script);
    t.env.path = vec![bin];
    t.env.run_agent_clis = true;
    let s = t.setup();
    let o = one(s.configure_mcp(&ids(&["claude"]), &server()).unwrap());
    assert_eq!(o.change, Change::Created, "{o:?}");
    assert!(o.detail.contains("claude mcp add-json"));
    let argv = t.read(&log);
    assert!(
        argv.starts_with("mcp add-json --scope user cua {\"type\":\"stdio\",\"command\":\"/opt/cua/bin/cua\",\"args\":[\"mcp\"]}"),
        "{argv}"
    );
    let o = one(s
        .remove(
            &ids(&["claude"]),
            Parts {
                skills: false,
                mcp: true,
            },
        )
        .unwrap());
    assert_eq!(o.change, Change::Removed, "{o:?}");
    assert!(t.read(&log).contains("mcp remove --scope user cua"));
}

#[test]
fn state_file_records_what_cua_wrote() {
    let t = T::new();
    let s = t.setup();
    s.configure_mcp(&ids(&["kiro"]), &server()).unwrap();
    s.install_skills(&ids(&["kiro"]), &ids(&["cua-spaces"]), false)
        .unwrap();
    let state: Value = serde_json::from_str(&t.read(s.state_path())).unwrap();
    assert_eq!(state["version"], 1);
    let file = common::native(t.home.join(".kiro/settings/mcp.json"))
        .display()
        .to_string();
    assert_eq!(state["mcp"][&file]["value"]["command"], "/opt/cua/bin/cua");
    assert_eq!(state["mcp"][&file]["agents"], json!(["kiro"]));
    let dir = common::native(t.home.join(".kiro/skills/cua-spaces"))
        .display()
        .to_string();
    assert_eq!(state["skills"][&dir]["skill"], "cua-spaces");
    // Pi supports skills only; MCP is skipped with a reason.
    let o = one(s.configure_mcp(&ids(&["pi"]), &server()).unwrap());
    assert_eq!(o.change, Change::Skipped);
    assert!(o.detail.contains("does not support MCP"));
}

#[cfg(unix)]
#[test]
fn cua_driver_setup_adds_its_skill_and_server_beside_cua_and_removes_both() {
    let t = T::new();
    let (rel, text) = fixture("claude-code");
    let file = t.write(rel, &text);
    let s = t.setup();
    let agents = ids(&["claude-code", "codex", "pi"]);
    s.configure_mcp(&ids(&["claude-code"]), &server()).unwrap();

    let exe = fake_driver(&t.home.join("opt/drv/bin/cua-driver"), true);
    let exe_s = exe.display().to_string();
    let driver = McpServer::driver(exe_s.as_str());
    assert_eq!(driver.name, cua_agent_setup::DRIVER_MCP_SERVER_NAME);
    assert_eq!(driver.args, ["mcp"]);
    let out = s
        .setup_cua_driver(&agents, &driver, Parts::ALL, false)
        .unwrap();
    // Only the cua-driver skill, one copy per skills directory.
    let skills: Vec<&Outcome> = out.iter().filter(|o| o.target == Target::Skill).collect();
    assert!(
        skills
            .iter()
            .filter(|o| !o.item.is_empty())
            .all(|o| o.item == "cua-driver" && o.change == Change::Created),
        "{skills:#?}"
    );
    assert!(t.home.join(".claude/skills/cua-driver/SKILL.md").is_file());
    assert!(!t.home.join(".claude/skills/cua-spaces").exists());
    // The MCP server for the agents that have MCP (Pi has none: no row).
    let mcp: Vec<&Outcome> = out.iter().filter(|o| o.target == Target::Mcp).collect();
    assert_eq!(mcp.len(), 2, "{mcp:#?}");
    assert!(
        mcp.iter()
            .all(|o| o.item == "cua-driver" && o.change == Change::Created)
    );
    let after = t.read(&file);
    let m = registry::find("claude-code").unwrap().mcp.unwrap();
    let entry = cua_agent_setup_get(m.format, &file, &after, m.key_path, "cua-driver").unwrap();
    assert_eq!(entry["command"], exe_s.as_str());
    assert!(cua_agent_setup_get(m.format, &file, &after, m.key_path, "cua").is_some());

    // Status sees both; idempotent.
    let st = s
        .detect()
        .into_iter()
        .find(|x| x.id == "claude-code")
        .unwrap();
    assert!(
        st.cua_configured && st.cua_managed && st.cua_driver_configured,
        "{st:?}"
    );
    let again = s
        .setup_cua_driver(&agents, &driver, Parts::ALL, false)
        .unwrap();
    assert!(
        again.iter().all(|o| o.change == Change::Unchanged),
        "{again:#?}"
    );

    // The state keeps the two servers apart.
    let state: Value = serde_json::from_str(&t.read(s.state_path())).unwrap();
    let key = file.display().to_string();
    assert_eq!(state["mcp"][&key]["name"], "cua");
    assert_eq!(
        state["servers"]["cua-driver"][&key]["value"]["command"],
        exe_s.as_str()
    );

    // Plain remove undoes Cua Spaces' entry only: Cua Driver's server and
    // skill stay, with a row each that says so.
    let removed = s
        .remove(&ids(&["claude-code", "codex"]), Parts::ALL)
        .unwrap();
    let names: Vec<(&str, Change)> = removed
        .iter()
        .filter(|o| o.target == Target::Mcp && o.agents == ["claude-code"])
        .map(|o| (o.item.as_str(), o.change))
        .collect();
    assert_eq!(
        names,
        [("cua", Change::Removed), ("cua-driver", Change::Skipped)]
    );
    assert!(
        removed
            .iter()
            .filter(|o| o.item == "cua-driver")
            .all(|o| o.change == Change::Skipped && o.detail == cua_agent_setup::KEPT_CUA_DRIVER),
        "{removed:#?}"
    );
    let left = t.read(&file);
    assert!(cua_agent_setup_get(m.format, &file, &left, m.key_path, "cua").is_none());
    assert!(cua_agent_setup_get(m.format, &file, &left, m.key_path, "cua-driver").is_some());
    assert!(cua_agent_setup_get(m.format, &file, &left, m.key_path, "other").is_some());
    assert!(t.home.join(".claude/skills/cua-driver/SKILL.md").is_file());
    let state: Value = serde_json::from_str(&t.read(s.state_path())).unwrap();
    assert!(state["servers"]["cua-driver"][&key].is_object(), "{state}");

    // Asked for, remove undoes Cua Driver's entries and skill as well.
    let removed = s
        .remove_with(
            &ids(&["claude-code", "codex"]),
            Parts::ALL,
            cua_agent_setup::RemoveOptions {
                include_cua_driver: true,
                dry_run: false,
            },
        )
        .unwrap();
    // (Codex's shared skills folder is also Pi's, who is not being removed.)
    assert!(
        removed
            .iter()
            .filter(|o| o.item == "cua-driver"
                && (o.target == Target::Mcp || o.agents == ["claude-code"]))
            .all(|o| o.change == Change::Removed),
        "{removed:#?}"
    );
    let left = t.read(&file);
    assert!(cua_agent_setup_get(m.format, &file, &left, m.key_path, "cua-driver").is_none());
    assert!(cua_agent_setup_get(m.format, &file, &left, m.key_path, "other").is_some());
    assert!(!t.home.join(".claude/skills/cua-driver").exists());
    let state: Value = serde_json::from_str(&t.read(s.state_path())).unwrap();
    assert!(state.get("servers").is_none(), "{state}");

    // A misnamed server is refused.
    assert!(
        s.setup_cua_driver(&agents, &server(), Parts::ALL, false)
            .is_err()
    );
}

#[test]
fn the_driver_command_resolves_from_path_then_local_bin() {
    let t = T::new();
    assert_eq!(McpServer::driver_for(&t.env).command, "cua-driver");
    let bin = common::native(t.home.join(".local/bin"));
    std::fs::create_dir_all(&bin).unwrap();
    let exe = bin.join(if cfg!(windows) {
        "cua-driver.exe"
    } else {
        "cua-driver"
    });
    #[cfg(unix)]
    common::write_executable(&exe, "#!/bin/sh\n");
    #[cfg(not(unix))]
    std::fs::write(&exe, "#!/bin/sh\n").unwrap();
    assert_eq!(
        McpServer::driver_for(&t.env).command,
        exe.display().to_string()
    );
    let mut env = t.env.clone();
    let other = t.home.join("opt");
    std::fs::create_dir_all(&other).unwrap();
    let on_path = other.join(exe.file_name().unwrap());
    std::fs::copy(&exe, &on_path).unwrap();
    env.path = vec![other];
    assert_eq!(
        McpServer::driver_for(&env).command,
        on_path.display().to_string()
    );
}

/// The reported bug: no cua-driver on the machine. Set up must not write a
/// server agents can't start, and must say why.
#[test]
fn a_missing_cua_driver_fails_with_a_reason_and_leaves_configs_alone() {
    let t = T::new();
    let (rel, text) = fixture("claude-code");
    let file = t.write(rel, &text);
    let s = t.setup();
    let driver = McpServer::driver_for(&t.env);
    assert_eq!(driver.command, "cua-driver");
    let out = s
        .setup_cua_driver(&ids(&["claude-code", "pi"]), &driver, Parts::ALL, false)
        .unwrap();
    let mcp: Vec<&Outcome> = out.iter().filter(|o| o.target == Target::Mcp).collect();
    assert_eq!(mcp.len(), 1, "{mcp:#?}");
    assert_eq!(mcp[0].change, Change::Failed);
    assert_eq!(mcp[0].agents, ["claude-code"]);
    assert!(mcp[0].detail.contains("isn't installed"), "{mcp:#?}");
    assert_eq!(t.read(&file), text);
    // The skill still installs.
    assert!(t.home.join(".claude/skills/cua-driver/SKILL.md").is_file());
    // An absolute path that doesn't exist fails the same way.
    let gone = McpServer::driver(t.home.join("nope/cua-driver").display().to_string());
    let out = s
        .setup_cua_driver(
            &ids(&["claude-code"]),
            &gone,
            Parts {
                skills: false,
                mcp: true,
            },
            false,
        )
        .unwrap();
    assert_eq!(one(out).change, Change::Failed);
    assert_eq!(t.read(&file), text);
}

/// A cua-driver that never answers MCP is not "done" either.
#[cfg(unix)]
#[test]
fn a_cua_driver_that_does_not_answer_mcp_fails() {
    let t = T::new();
    let (rel, text) = fixture("claude-code");
    let file = t.write(rel, &text);
    let exe = fake_driver(&t.home.join(".local/bin/cua-driver"), false);
    let o = one(t
        .setup()
        .setup_cua_driver(
            &ids(&["claude-code"]),
            &McpServer::driver(exe.display().to_string()),
            Parts {
                skills: false,
                mcp: true,
            },
            false,
        )
        .unwrap());
    assert_eq!(o.change, Change::Failed);
    assert!(o.detail.contains("didn't answer"), "{o:#?}");
    assert_eq!(t.read(&file), text);
}

/// Re-running set up repairs an entry an older build wrote with the bare
/// `cua-driver` name: it now points at the installed binary's absolute path.
#[cfg(unix)]
#[test]
fn set_up_again_repairs_a_bare_cua_driver_entry() {
    let t = T::new();
    let (rel, text) = fixture("claude-code");
    let file = t.write(rel, &text);
    let s = t.setup();
    let m = registry::find("claude-code").unwrap().mcp.unwrap();
    // What 0.9.x wrote with no cua-driver installed.
    s.configure_mcp(&ids(&["claude-code"]), &McpServer::driver("cua-driver"))
        .unwrap();
    let before = t.read(&file);
    let entry = cua_agent_setup_get(m.format, &file, &before, m.key_path, "cua-driver").unwrap();
    assert_eq!(entry["command"], "cua-driver");

    let exe = fake_driver(&t.home.join(".local/bin/cua-driver"), true);
    let mut env = t.env.clone();
    env.path = vec![t.home.join(".local/bin")];
    let s = AgentSetup::new(env.clone());
    // The bare name resolves to the installed binary, checked, then written.
    for driver in [McpServer::driver("cua-driver"), McpServer::driver_for(&env)] {
        let o = one(s
            .setup_cua_driver(
                &ids(&["claude-code"]),
                &driver,
                Parts {
                    skills: false,
                    mcp: true,
                },
                false,
            )
            .unwrap());
        assert!(
            matches!(o.change, Change::Updated | Change::Unchanged),
            "{o:#?}"
        );
        let after = t.read(&file);
        let entry = cua_agent_setup_get(m.format, &file, &after, m.key_path, "cua-driver").unwrap();
        assert_eq!(entry["command"], exe.display().to_string());
        assert_eq!(entry["args"], json!(["mcp"]));
    }
    assert_eq!(cua_agent_setup::driver::check(&exe).unwrap(), "9.9.9");
}

/// On macOS the binary inside CuaDriver.app counts when no link exists.
#[test]
fn cua_driver_is_found_inside_its_app_on_macos() {
    let t = T::new();
    let mut env = t.env.clone();
    env.os = cua_agent_setup::Os::MacOs;
    let exe = common::native(
        t.home
            .join("Applications/CuaDriver.app/Contents/MacOS/cua-driver"),
    );
    std::fs::create_dir_all(exe.parent().unwrap()).unwrap();
    #[cfg(unix)]
    common::write_executable(&exe, "#!/bin/sh\n");
    #[cfg(not(unix))]
    std::fs::write(&exe, "#!/bin/sh\n").unwrap();
    assert_eq!(cua_agent_setup::driver::locate(&env), Some(exe.clone()));
    assert_eq!(
        McpServer::driver_for(&env).command,
        exe.display().to_string()
    );
}

#[test]
fn hermes_is_detected_from_its_bin_home_or_app() {
    let mut t = T::new();
    let get = |s: &AgentSetup| s.detect().into_iter().find(|a| a.id == "hermes").unwrap();
    let st = get(&t.setup());
    assert!(!st.installed, "not installed in an empty home: {st:?}");
    assert_eq!(st.name, "Hermes");
    assert_eq!(st.mcp_format, Some(Format::Yaml));
    assert_eq!(
        st.mcp_config.as_deref(),
        Some(t.home.join(hermes_rel("config.yaml")).as_path())
    );
    assert_eq!(
        st.skills_dir.as_deref(),
        Some(t.home.join(hermes_rel("skills")).as_path())
    );
    assert_eq!(registry::find("hermes-agent").unwrap().id, "hermes");

    // The `hermes` launcher on PATH (the installer's ~/.local/bin/hermes).
    let bin = t.home.join(".local/bin");
    std::fs::create_dir_all(&bin).unwrap();
    let exe = bin.join(if cfg!(windows) {
        "hermes.exe"
    } else {
        "hermes"
    });
    #[cfg(unix)]
    common::write_executable(&exe, "#!/bin/sh\n");
    #[cfg(not(unix))]
    std::fs::write(&exe, "#!/bin/sh\n").unwrap();
    t.env.path = vec![bin];
    let st = get(&t.setup());
    assert_eq!(st.evidence, [format!("bin:{}", exe.display())]);
    t.env.path.clear();

    // The Hermes home.
    std::fs::create_dir_all(t.home.join(hermes_rel(""))).unwrap();
    let st = get(&t.setup());
    assert!(
        st.installed && st.evidence[0].starts_with("path:"),
        "{st:?}"
    );
    std::fs::remove_dir_all(t.home.join(hermes_rel(""))).unwrap();

    // Hermes.app (macOS only).
    std::fs::create_dir_all(t.home.join("Applications/Hermes.app")).unwrap();
    assert_eq!(get(&t.setup()).installed, cfg!(target_os = "macos"));
}

#[test]
fn hermes_follows_hermes_home_and_the_windows_default() {
    let mut t = T::new();
    let hh = t.home.join("profiles/work");
    t.env
        .vars
        .insert("HERMES_HOME".into(), hh.display().to_string());
    let s = t.setup();
    let o = one(s.configure_mcp(&ids(&["hermes"]), &server()).unwrap());
    assert_eq!(o.path, hh.join("config.yaml"));
    assert_eq!(o.change, Change::Created);
    let skills = s
        .install_skills(&ids(&["hermes"]), &ids(&["cua-spaces"]), false)
        .unwrap();
    assert_eq!(one(skills).path, hh.join("skills/cua-spaces"));
    let st = s.detect().into_iter().find(|a| a.id == "hermes").unwrap();
    assert!(st.installed, "HERMES_HOME exists now: {st:?}");

    // Windows: %LOCALAPPDATA%\hermes, else ~/AppData/Local/hermes.
    let spec = registry::find("hermes").unwrap();
    let mut win = HostEnv::isolated("/u");
    win.os = cua_agent_setup::Os::Windows;
    let mcp = spec.mcp.unwrap().file;
    assert_eq!(
        mcp.resolve(&win),
        Path::new("/u/AppData/Local/hermes/config.yaml")
    );
    win.vars.insert("LOCALAPPDATA".into(), "/l".into());
    assert_eq!(mcp.resolve(&win), Path::new("/l/hermes/config.yaml"));
    assert_eq!(
        spec.skills.unwrap().resolve(&win),
        Path::new("/l/hermes/skills")
    );
    win.vars.insert("HERMES_HOME".into(), "/h".into());
    assert_eq!(mcp.resolve(&win), Path::new("/h/config.yaml"));
    // Other OSes ignore LOCALAPPDATA.
    let mut linux = HostEnv::isolated("/u");
    linux.os = cua_agent_setup::Os::Linux;
    linux.vars.insert("LOCALAPPDATA".into(), "/l".into());
    assert_eq!(mcp.resolve(&linux), Path::new("/u/.hermes/config.yaml"));
}

#[test]
fn hermes_mcp_update_and_remove_touch_only_cuas_entry() {
    let t = T::new();
    let file = t.write(hermes_rel("config.yaml"), HERMES_CONFIG);
    let s = t.setup();
    let srv = server().with_env("CUA_TELEMETRY", "0");
    let o = one(s.configure_mcp(&ids(&["hermes"]), &srv).unwrap());
    assert_eq!(o.change, Change::Created, "{o:?}");
    let after = t.read(&file);
    // Appended to the live mcp_servers block, everything else as it was.
    assert_eq!(
        after,
        HERMES_CONFIG.replace(
            "    args: []\n\napprovals:",
            "    args: []\n  cua:\n    command: /opt/cua/bin/cua\n    args:\n      - mcp\n    env:\n      CUA_TELEMETRY: '0'\n\napprovals:"
        )
    );
    let parsed: Value = serde_yaml_ng::from_str(&after).unwrap();
    assert_eq!(
        parsed["mcp_servers"]["cua"],
        json!({"command": "/opt/cua/bin/cua", "args": ["mcp"], "env": {"CUA_TELEMETRY": "0"}})
    );
    assert_eq!(parsed["approvals"]["mode"], "smart");

    // The user adds a server after cua's; update re-points only cua's.
    let edited = after.replace(
        "\napprovals:",
        "  notion:\n    url: https://mcp.notion.com/mcp\n\napprovals:",
    );
    std::fs::write(&file, &edited).unwrap();
    let out = s.update(Some(&McpServer::new("/new/bin/cua"))).unwrap();
    let o = out.iter().find(|o| o.agents == ["hermes"]).unwrap();
    assert_eq!(o.change, Change::Updated, "{o:?}");
    let updated = t.read(&file);
    assert!(
        updated.contains("  cua:\n    command: /new/bin/cua\n    args:\n      - mcp\n  notion:"),
        "{updated}"
    );
    assert!(updated.contains("command: other-mcp  # mine"));
    assert!(updated.starts_with("# Hermes Agent configuration\n"));

    // Remove: cua's entry goes; the user's servers and comments stay.
    let o = one(s
        .remove(
            &ids(&["hermes"]),
            Parts {
                skills: false,
                mcp: true,
            },
        )
        .unwrap());
    assert_eq!(o.change, Change::Removed, "{o:?}");
    assert_eq!(
        t.read(&file),
        HERMES_CONFIG.replace(
            "\napprovals:",
            "  notion:\n    url: https://mcp.notion.com/mcp\n\napprovals:"
        )
    );

    // An entry the user changed after cua wrote it is left alone.
    s.configure_mcp(&ids(&["hermes"]), &server()).unwrap();
    let mine = t.read(&file).replace(
        "      - mcp\n",
        "      - mcp\n      - --sandbox\n      - dev\n",
    );
    std::fs::write(&file, &mine).unwrap();
    assert!(
        s.update(Some(&McpServer::new("/x/cua")))
            .unwrap()
            .iter()
            .all(|o| o.target != Target::Mcp)
    );
    let o = one(s.remove(&ids(&["hermes"]), Parts::ALL).unwrap());
    assert!(o.detail.contains("changed since cua wrote it"), "{o:?}");
    assert_eq!(t.read(&file), mine);
}

#[test]
fn hermes_gets_its_own_skill_copies() {
    let t = T::new();
    let s = t.setup();
    let n = s.bundled_skills().len();
    let out = s
        .install_skills(&ids(&["hermes", "codex"]), &[], false)
        .unwrap();
    // ~/.hermes/skills (Hermes reads ~/.agents/skills only when configured
    // as an external dir) + ~/.agents/skills.
    assert_eq!(out.len(), 2 * n, "{out:#?}");
    let dir = t.home.join(hermes_rel("skills"));
    for sk in s.bundled_skills() {
        let md = std::fs::read_to_string(dir.join(&sk.name).join("SKILL.md")).unwrap();
        // Hermes requires agentskills.io front matter: name and description.
        assert!(md.starts_with("---\n"), "{}", sk.name);
        assert!(
            md.contains(&format!("\nname: {}\n", sk.name)),
            "{}",
            sk.name
        );
        assert!(md.contains("\ndescription:"), "{}", sk.name);
    }
    let st = s.detect().into_iter().find(|a| a.id == "hermes").unwrap();
    assert_eq!(st.skills_installed.len(), n);
    // Removing Hermes deletes only its copies.
    let out = s.remove(&ids(&["hermes"]), Parts::ALL).unwrap();
    assert!(
        out.iter()
            .filter(|o| o.target == Target::Skill && o.item != "cua-driver")
            .all(|o| o.change == Change::Removed)
    );
    assert!(!dir.join("cua-spaces").exists());
    assert!(dir.join("cua-driver").is_dir(), "Cua Driver's stays");
    assert!(t.home.join(".agents/skills/cua-spaces/SKILL.md").is_file());
}

#[test]
fn the_docs_and_readme_list_every_agent() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let docs = std::fs::read_to_string(
        root.join("../../../../docs/content/docs/cua-cli/guides/mcp-server.mdx"),
    )
    .unwrap();
    let readme = std::fs::read_to_string(root.join("README.md")).unwrap();
    for a in AGENTS {
        assert!(
            docs.contains(&format!(" | `{}` | ", a.id)),
            "docs/content/docs/cua-cli/guides/mcp-server.mdx misses {}",
            a.id
        );
        assert!(
            readme.contains(&format!("\n| {} | ", a.name)),
            "README.md misses {}",
            a.name
        );
    }
}

#[test]
fn only_codex_has_a_sign_in_and_it_is_read_from_its_own_file() {
    let mut t = T::new();
    let s = t.setup();
    let with: Vec<_> = s
        .detect()
        .into_iter()
        .filter(|a| a.sign_in.is_some())
        .map(|a| (a.id, a.sign_in.unwrap(), a.signed_in))
        .collect();
    assert_eq!(with, [("codex".to_string(), "ChatGPT".to_string(), false)]);
    // An empty file is not a sign-in; a written one is.
    let auth = t.write(".codex/auth.json", "");
    let codex = |s: &AgentSetup| s.detect().into_iter().find(|a| a.id == "codex").unwrap();
    assert!(!codex(&t.setup()).signed_in);
    std::fs::write(&auth, "{\"tokens\":{}}").unwrap();
    assert!(codex(&t.setup()).signed_in);
    // CODEX_HOME moves it.
    t.env
        .vars
        .insert("CODEX_HOME".into(), t.home.join("ch").display().to_string());
    assert!(!codex(&t.setup()).signed_in);
    t.write("ch/auth.json", "{}");
    assert!(codex(&t.setup()).signed_in);
}

#[test]
fn sign_in_is_refused_without_a_sign_in_an_install_or_agent_commands() {
    let mut t = T::new();
    let err = |s: &AgentSetup, id: &str| s.sign_in(id).unwrap_err().to_string();
    assert!(err(&t.setup(), "nope").contains("unknown agent"));
    assert!(err(&t.setup(), "cursor").contains("no sign-in"));
    // Isolated environments never run an agent's CLI.
    assert!(err(&t.setup(), "codex").contains("off in this environment"));
    t.env.run_agent_clis = true;
    assert!(err(&t.setup(), "codex").contains("isn't installed"));
}

#[cfg(unix)]
#[test]
fn sign_in_runs_the_agents_own_login_and_detect_sees_it() {
    let _one = one_sign_in_test();
    let mut t = T::new();
    let bin = t.home.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let auth = t.home.join(".codex/auth.json");
    let log = t.home.join("codex-argv.log");
    // A fake `codex`: records its argv and signs in inside the temp home.
    let script = format!(
        "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\nprintf '{{}}' > '{}'\n",
        log.display(),
        auth.display()
    );
    // Its PATH is only `bin` below: no mkdir there.
    std::fs::create_dir_all(auth.parent().unwrap()).unwrap();
    let codex = bin.join("codex");
    common::write_executable(&codex, script);
    t.env.path = vec![bin];
    t.env.run_agent_clis = true;
    let s = t.setup();
    s.sign_in("openai-codex").unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    // Done once the file is written (the fake truncates, then writes).
    let written = || std::fs::metadata(&auth).is_ok_and(|m| m.len() > 0);
    while !written() && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert_eq!(t.read(&log).trim(), "login");
    let a = s.detect().into_iter().find(|a| a.id == "codex").unwrap();
    assert!(a.installed && a.signed_in, "{a:?}");
}

#[cfg(unix)]
#[test]
fn claude_code_signs_in_with_its_own_login_and_a_failing_one_says_why() {
    let _one = one_sign_in_test();
    let mut t = T::new();
    let bin = t.home.join("bin");
    let log = t.home.join("claude-argv.log");
    common::write_script(
        &bin,
        "claude",
        &format!(
            "printf '%s\\n' \"$*\" >> '{}'\nsleep 0.3\nexit 0",
            log.display()
        ),
    );
    t.env.path = vec![bin.clone(), "/bin".into(), "/usr/bin".into()];
    t.env.run_agent_clis = true;
    t.setup().sign_in("claude-code").unwrap();
    assert_eq!(t.read(&log).trim(), "auth login");
    // A login that stops with an error at once: its own last line, in words.
    common::write_script(
        &bin,
        "claude",
        "echo 'opening the browser' >&2\necho '\x1b[31mNo browser found\x1b[0m' >&2\nexit 1",
    );
    let e = t.setup().sign_in("claude-code").unwrap_err().to_string();
    assert!(
        e.contains("Claude Code's sign-in stopped: No browser found"),
        "{e}"
    );
    // No output: the exit code.
    common::write_script(&bin, "claude", "exit 7");
    let e = t.setup().sign_in("claude-code").unwrap_err().to_string();
    assert!(e.contains("exit code 7"), "{e}");
    // One still waiting for the browser is not started twice (last: it stays
    // registered while it runs).
    let runs = t.home.join("claude-runs.log");
    common::write_script(
        &bin,
        "claude",
        &format!("echo run >> '{}'\nsleep 5", runs.display()),
    );
    t.setup().sign_in("claude-code").unwrap();
    t.setup().sign_in("claude-code").unwrap();
    std::thread::sleep(std::time::Duration::from_millis(300));
    assert_eq!(t.read(&runs).lines().count(), 1);
}

#[cfg(target_os = "macos")]
#[test]
fn hermes_signs_in_in_terminal() {
    let _one = one_sign_in_test();
    let mut t = T::new();
    let bin = t.home.join("bin");
    let log = t.home.join("osascript.log");
    common::write_script(&bin, "hermes", "exit 0");
    common::write_script(
        &bin,
        "osascript",
        &format!("printf '%s' \"$*\" > '{}'", log.display()),
    );
    t.env.path = vec![bin];
    t.env.run_agent_clis = true;
    t.setup().sign_in("hermes").unwrap();
    let said = t.read(&log);
    assert!(
        said.contains("Terminal") && said.contains("hermes") && said.contains("model"),
        "{said}"
    );
}

/// An agent waiting on a person (Terminal's permission prompt) must not hold
/// up another one's sign-in.
#[cfg(target_os = "macos")]
#[test]
fn a_sign_in_that_waits_does_not_block_another_agents() {
    let _one = one_sign_in_test();
    let mut t = T::new();
    let bin = t.home.join("bin");
    let (asked, answered) = (t.home.join("asked"), t.home.join("answered"));
    common::write_script(&bin, "hermes", "exit 0");
    common::write_script(&bin, "codex", "exit 0");
    common::write_script(
        &bin,
        "osascript",
        &format!(
            "touch '{}'\ni=0\nwhile [ ! -e '{}' ] && [ $i -lt 100 ]; do sleep 0.1; i=$((i+1)); done",
            asked.display(),
            answered.display()
        ),
    );
    t.env.path = vec![bin, "/bin".into(), "/usr/bin".into()];
    t.env.run_agent_clis = true;
    let hermes = t.setup();
    let waiting = std::thread::spawn(move || hermes.sign_in("hermes"));
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(8);
    while !asked.exists() && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    t.setup().sign_in("codex").unwrap();
    assert!(!waiting.is_finished(), "codex waited for hermes");
    std::fs::write(&answered, "").unwrap();
    waiting.join().unwrap().unwrap();
}

/// `PATH=:/usr/bin` and `PATH=.` mean the current folder, which may be a
/// repository someone else wrote: nothing in it is run or written to a config.
#[cfg(unix)]
#[test]
fn programs_are_not_taken_from_the_current_folder() {
    let mut t = T::new();
    // Relative to the package's folder, where cargo runs tests.
    let here = tempfile::Builder::new()
        .prefix("path-test-")
        .tempdir_in(env!("CARGO_TARGET_TMPDIR"))
        .unwrap();
    common::write_script(here.path(), "claude", "exit 0");
    let up = "../".repeat(std::env::current_dir().unwrap().components().count());
    let relative = PathBuf::from(format!("{up}{}", here.path().display()));
    assert!(relative.is_relative() && relative.join("claude").exists());
    t.env.path = vec!["".into(), relative];
    assert_eq!(t.env.which("claude"), None);
    t.env.path.push(here.path().into());
    assert_eq!(t.env.which("claude"), Some(here.path().join("claude")));
}

/// `"cua": false` is the person's own way to turn a server off.
#[test]
fn an_entry_that_is_not_an_object_is_restored_on_remove() {
    let t = T::new();
    let file = t.write(".cursor/mcp.json", "{\"mcpServers\": {\"cua\": false}}");
    let s = t.setup();
    s.configure_mcp(&ids(&["cursor"]), &server()).unwrap();
    s.remove(&ids(&["cursor"]), Parts::ALL).unwrap();
    let v: Value = serde_json::from_str(&t.read(&file)).unwrap();
    assert_eq!(v, json!({"mcpServers": {"cua": false}}));
}

/// Cua's own setup (its entry in a new `~/.claude.json`, its skills under
/// `~/.claude/skills`) is no sign Claude Code is installed: the first run
/// showed "Ready" on a Mac without it (CUA-3063).
#[test]
fn what_cua_writes_does_not_make_an_agent_installed() {
    let t = T::new();
    let s = t.setup();
    let claude = |s: &AgentSetup| {
        s.detect()
            .into_iter()
            .find(|a| a.id == "claude-code")
            .unwrap()
    };
    assert!(!claude(&s).installed);
    s.configure_mcp(&ids(&["claude-code"]), &server()).unwrap();
    s.install_skills(&ids(&["claude-code"]), &[], false)
        .unwrap();
    let after = claude(&s);
    assert!(after.cua_configured, "{after:?}");
    assert!(!after.installed, "{:?}", after.evidence);
    // Codex: cua's config.toml alone is not Codex either.
    s.configure_mcp(&ids(&["codex"]), &server()).unwrap();
    let codex = s.detect().into_iter().find(|a| a.id == "codex").unwrap();
    assert!(!codex.installed, "{:?}", codex.evidence);
    // What the agent writes itself does count.
    t.write(".claude/settings.json", "{}");
    assert!(claude(&s).installed);
    let t = T::new();
    t.write(".claude.json", "{\"numStartups\": 3}");
    assert!(claude(&t.setup()).installed);
}

#[test]
fn runs_at_the_same_time_keep_each_others_records() {
    let t = T::new();
    let agents: Vec<&str> = AGENTS
        .iter()
        .filter(|a| a.mcp.is_some())
        .map(|a| a.id)
        .collect();
    // Each run is one agent, with a setup of its own as separate processes
    // have; one more keeps removing and adding a skill.
    std::thread::scope(|s| {
        for id in &agents {
            let setup = t.setup();
            s.spawn(move || {
                for command in ["/x/cua", "/y/cua"] {
                    let out = setup
                        .configure_mcp(&ids(&[id]), &McpServer::new(command))
                        .unwrap();
                    assert!(out.iter().all(|o| !o.failed()), "{out:?}");
                }
            });
        }
        let setup = t.setup();
        s.spawn(move || {
            for _ in 0..3 {
                let out = setup
                    .install_skills(&ids(&["claude-code"]), &ids(&["cua-spaces"]), false)
                    .unwrap();
                assert_eq!(out[0].change, Change::Created, "{out:?}");
                let skills = Parts {
                    skills: true,
                    mcp: false,
                };
                let out = setup.remove(&ids(&["claude-code"]), skills).unwrap();
                assert_eq!(out[0].change, Change::Removed, "{out:?}");
            }
        });
    });
    let state: Value =
        serde_json::from_str(&t.read(t.setup().state_path())).expect("a whole state file");
    for id in &agents {
        assert!(
            state["connections"][id].is_object(),
            "{id} was lost: {state}"
        );
    }
    let written: Vec<&Value> = state["mcp"].as_object().unwrap().values().collect();
    let recorded: Vec<&str> = written
        .iter()
        .flat_map(|r| r["agents"].as_array().unwrap())
        .map(|a| a.as_str().unwrap())
        .collect();
    for id in &agents {
        assert!(recorded.contains(id), "{id} was lost: {recorded:?}");
    }
    assert!(state["skills"].as_object().unwrap().is_empty());
}
