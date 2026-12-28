# cua-agent-setup

Agent onboarding for cua. Detects installed AI coding agents, installs the
bundled cua skills into their skills directories, and registers the cua MCP
server (`cua mcp`) in their MCP configs. Used by `cua agents ...`,
`cua auth login` onboarding, the SDK (`Cua.agent_setup()`) and the Spaces app.

## Behavior

- **Detect** (read-only): an agent is installed when one of its binaries is on
  PATH, one of its config dirs exists, or (macOS) its app bundle is in
  `/Applications` or `~/Applications`.
- **Skills**: each bundled skill is copied to `<skills dir>/<name>/`. Agents
  that read the cross-agent `~/.agents/skills` share one copy. A folder cua
  did not write, or one edited since, is skipped unless forced (the old folder
  is then kept as `<name>.cua-backup-<time>`). A new copy is written in full to
  a hidden folder next to the old one and then swapped in, so a failed or killed
  run leaves the old copy or the new one, and the next run cleans up after it.
- **MCP**: the config is parsed and edited structurally. JSON, JSONC and
  JSON5-style files go through a concrete syntax tree (comments, trailing
  commas and formatting kept); TOML through `toml_edit`; YAML (Goose,
  Hermes) by splicing the entry's lines under its top-level mapping, so
  comments and every other line stay byte for byte (the result must parse
  back to exactly the expected document; other layouts are edited only when
  the file has no comments to lose). Other servers are never touched. A
  malformed file is reported and left as is. The first write to each file
  takes `<file>.cua-backup-<time>` (0600), kept across later writes and taken
  again if it is no longer there; writes are atomic, keep the file mode
  (new files are 0600) and go through symlinks. Removing cua's last entry from
  a file leaves the backup on disk but stops tracking it, so the next setup
  backs up the file as it is then. A config the user or the agent saves while
  cua is editing it is read and edited again, never overwritten; one that keeps
  changing is reported and left as is.
- **State**: `~/.cua/agent-setup.json` (or `$CUA_HOME`) records each entry and
  skill folder cua wrote. `remove` deletes only entries that still hold the
  value cua wrote (restoring a pre-existing non-cua entry of the same name)
  and only skill folders nobody edited. It removes Cua Spaces' entries only
  (the `cua` server, `cua-local` for Local, and the Cua Spaces skills): Cua
  Driver's `cua-driver` server and skill (`cua-driver-local` for Local) stay
  unless `remove_with` is given `include_cua_driver`, and `dry_run` returns
  the rows a real run would produce without writing. `update` refreshes skill
  folders cua owns and re-points managed MCP entries. Every run that changes
  the state holds `agent-setup.json.lock` from before it reads the state until
  it has saved it, so runs at the same time follow one another.
- **Host safety**: everything resolves from a `HostEnv` (HOME, XDG and agent
  override variables, PATH, app folders). `HostEnv::isolated(home)` is fully
  hermetic; all tests use it with a temporary home.

## Connection status

`connection.rs` is the one status the app (`agents.status`), the CLI
(`cua connect status --json`) and MCP (`connect_status`) show: installed
(a binary or app, not a leftover folder) and `--version`; signed in, from
read-only checks of the agent's own sign-in files (`signin.rs`; `unknown`
where Cua can't tell); Cua's MCP entry present, its command there and
answering an MCP `initialize`; and the sign-in Connect copied to Keyvault
on This Mac (a `SignInVault`: the Keychain-backed agent keys in the app and
CLI, a fake in tests). Every broken state is `attention` with one line and
one action. `connect` / `disconnect` are Connect and Disconnect: the
backup-aware config edit plus the sign-in copy (Codex's device-code sign-in,
the access token of the sign-in Claude Code already has, Hermes' `.env` key),
and both undone.
`tests/connection_matrix.rs` runs every state against fake harness homes.

## Claude Code's sign-in

`claude_login.rs` finds the sign-in Claude Code already has and Connect copies
its access token (never the refresh token) into Keyvault:

- the tokens: the macOS Keychain item `Claude Code-credentials` (with
  `CLAUDE_CONFIG_DIR` the service is `Claude Code-credentials-<8 hex of
  sha256(dir)>`, and `CLAUDE_SECURESTORAGE_CONFIG_DIR` overrides which dir is
  hashed), else `<config dir>/.credentials.json` (`CLAUDE_CONFIG_DIR` or
  `~/.claude`); when both exist the later expiry wins;
- who it is: `oauthAccount.emailAddress` in the global config
  (`<config dir>/.config.json` when Claude Code still uses that legacy file,
  else `$CLAUDE_CONFIG_DIR/.claude.json` or `~/.claude.json`). That file holds
  no tokens;
- the Keychain sits behind the `Keychain` trait: the real one is
  `/usr/bin/security`, and it refuses in a test process; tests use a fake and
  an isolated home.

A refresh token works once, so Cua never refreshes: when its copy runs out it
reads Claude Code's newer one, and asks Claude Code itself to refresh (a
one-line `claude -p`) when there is none.

## Agents

User scope only. Sources checked 2026-09-22 (Hermes: 2026-09-30). "Unverified" items are best
effort and listed in `registry.rs`.

| Agent | Skills dir | MCP config (key) | Entry |
|---|---|---|---|
| Claude Code | `~/.claude/skills` (`$CLAUDE_CONFIG_DIR/skills`) | `~/.claude.json` (`mcpServers`); written with `claude mcp add-json --scope user` when `claude` is on PATH | `type: stdio`, command, args, env |
| OpenAI Codex | `~/.agents/skills` | `~/.codex/config.toml` (`$CODEX_HOME`), `[mcp_servers.cua]` | command, args, env |
| Cursor | `~/.agents/skills` | `~/.cursor/mcp.json` (`mcpServers`) | `type: stdio`, command, args, env |
| Gemini CLI | `~/.agents/skills` | `~/.gemini/settings.json` (`$GEMINI_CLI_HOME/.gemini`) (`mcpServers`) | command, args, env |
| Cline | `~/.cline/skills` | `~/.cline/data/settings/cline_mcp_settings.json` (`$CLINE_DATA_DIR`) (`mcpServers`) | command, args, env, `disabled: false` |
| Kiro | `~/.kiro/skills` | `~/.kiro/settings/mcp.json` (`mcpServers`) | command, args, env, `disabled: false` |
| OpenClaw | `~/.agents/skills` | `~/.openclaw/openclaw.json` JSON5 (`mcp.servers`) | command, args, env |
| OpenCode | `~/.agents/skills` | `~/.config/opencode/opencode.json[c]` (`mcp`) | `type: local`, `command: [cmd, ...args]`, environment, `enabled` |
| Pi | `~/.agents/skills` | none (Pi has no MCP) | |
| Windsurf (Devin Desktop) | `~/.agents/skills` | `~/.config/devin/mcp_config.json` (`mcpServers`) | command, args, env |
| GitHub Copilot CLI | `~/.agents/skills` | `~/.copilot/mcp-config.json` (`$COPILOT_HOME`) (`mcpServers`) | `type: local`, command, args, env, `tools: ["*"]` |
| Amp | `~/.agents/skills` | `~/.config/amp/settings.json` (`amp.mcpServers`, a literal key) | command, args, env |
| Goose | `~/.agents/skills` | `~/.config/goose/config.yaml` (`extensions`) | `type: stdio`, name, cmd, args, enabled, envs, timeout |
| Zed | `~/.agents/skills` | `~/.config/zed/settings.json` (`context_servers`) | command, args, env |
| VS Code (Copilot agent mode) | `~/.agents/skills` | `<Code user dir>/mcp.json` (`servers`) (path unverified) | `type: stdio`, command, args, env |
| Google Antigravity | `~/.gemini/config/skills` | `~/.gemini/config/mcp_config.json` (`mcpServers`) | command, args, env |
| Hermes | `~/.hermes/skills` (`$HERMES_HOME/skills`; `%LOCALAPPDATA%\hermes\skills` on Windows) | `~/.hermes/config.yaml` (`$HERMES_HOME`; `%LOCALAPPDATA%\hermes` on Windows) (`mcp_servers`) | command, args, env |
| T3 Code | `~/.agents/skills` | Codex's `~/.codex/config.toml` (`$CODEX_HOME`): T3 Code runs Codex's app-server with Codex's home (unverified that its sessions load the entry) | command, args, env |

Not supported: Continue (global MCP config is a YAML list; no documented
skills), Roo Code (global MCP file location undocumented).

Hermes reads `~/.agents/skills` only when it is listed in
`skills.external_dirs`, so it gets its own copies in `~/.hermes/skills`. Its
`config.yaml` is seeded from a long commented template, which the YAML splice
keeps intact. Hermes passes stdio MCP servers a filtered environment (PATH,
HOME and a few others plus the entry's `env`); `cua mcp` reads its
credentials from `~/.cua`, so it needs nothing more. Named profiles
(`hermes profile use`) are not configured: only `$HERMES_HOME` or the
default home. Hermes picks up a new server in a new session (or
`/reload-mcp`).

Cursor, OpenCode and VS Code also load `~/.claude/skills`. When Claude Code is
set up too (or cua's copies are already there), they are served from
`~/.claude/skills` and get no second copy in `~/.agents/skills`. They can still
list a skill twice when another agent that reads only `~/.agents/skills`
(Codex, for example) is set up as well.

### Sources

- Claude Code: https://code.claude.com/docs/en/skills, https://code.claude.com/docs/en/mcp
- Codex: https://learn.chatgpt.com/docs/build-skills, https://learn.chatgpt.com/docs/extend/mcp?surface=cli, https://learn.chatgpt.com/docs/config-file/environment-variables
- Cursor: https://cursor.com/docs/context/skills, https://cursor.com/docs/context/mcp, https://cursor.com/docs/cli/mcp
- Gemini CLI: https://geminicli.com/docs/cli/skills/, https://geminicli.com/docs/tools/mcp-server/, https://geminicli.com/docs/reference/configuration/
- Cline: https://docs.cline.bot/customization/skills, https://docs.cline.bot/getting-started/config, https://docs.cline.bot/cli/cli-reference
- Kiro: https://kiro.dev/docs/skills/, https://kiro.dev/docs/mcp/configuration/
- OpenClaw: https://docs.openclaw.ai/tools/skills, https://docs.openclaw.ai/gateway/config-extensions, https://docs.openclaw.ai/help/environment
- OpenCode: https://opencode.ai/docs/skills/, https://opencode.ai/docs/mcp-servers/, https://opencode.ai/docs/config/
- Pi: https://github.com/badlogic/pi-mono/blob/main/packages/coding-agent/docs/skills.md
- Windsurf / Devin Desktop: https://docs.devin.ai/desktop/cascade/skills, https://docs.devin.ai/desktop/cascade/mcp
- Copilot CLI: https://docs.github.com/en/copilot/how-tos/copilot-cli/customize-copilot/add-skills, https://docs.github.com/en/copilot/how-tos/copilot-cli/customize-copilot/add-mcp-servers
- Amp: https://ampcode.com/docs/customize/skills, https://ampcode.com/docs/customize/mcp
- Goose: https://goose-docs.ai/docs/guides/context-engineering/using-skills/, https://goose-docs.ai/docs/guides/config-files/
- Zed: https://zed.dev/docs/ai/skills, https://zed.dev/docs/ai/mcp
- VS Code: https://code.visualstudio.com/docs/copilot/customization/agent-skills, https://code.visualstudio.com/docs/copilot/customization/mcp-servers
- Antigravity: https://antigravity.google/docs/skills/, https://antigravity.google/docs/mcp?app=antigravity-cli
- T3 Code: https://github.com/pingdotgg/t3code (README; `apps/server/src/provider/CodexManagedRuntime.ts`, v0.1.2, checked 2026-10-24)
- Hermes: https://hermes-agent.nousresearch.com/docs/user-guide/features/skills, https://hermes-agent.nousresearch.com/docs/reference/mcp-config-reference, https://hermes-agent.nousresearch.com/docs/getting-started/installation (install layout); the home and config path from `hermes_constants.py` (`_get_platform_default_hermes_home`) and `hermes_cli/config.py` (`get_config_path`), the `mcp_servers` loader from `tools/mcp_tool_config.py` (`_load_mcp_config`) in NousResearch/hermes-agent, checked 2026-09-30

## Bundled skills

`libs/cua/skills/` is bundled with `include_dir`, and so is `cua-driver`:

- `cua-driver` is bundled from `libs/cua-driver/rust/Skills/cua-driver`, the
  skill each cua-driver release versions (`build.rs`), so there is no copy to
  keep in step.
- `gui-automation` is a copy of `skills/gui-automation`.
  `scripts/sync-skills.sh` refreshes it; `--check` fails on drift.
- `cua-sandboxes`, `cua-spaces` and `cua-volume` live only here.

## Tests

```bash
cargo test -p cua-agent-setup
```

Every test runs in a temporary home with `HostEnv::isolated`.
