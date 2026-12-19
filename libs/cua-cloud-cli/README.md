# `cua-cloud-cli`

Standalone, MIT-licensed Rust CLI (`cua`) for managing **Dedicated macOS environments** on Cua Cloud via the `/v1` HTTP/WebSocket API and `/mcp` Streamable HTTP endpoint.

## Commands

- `cua login` — Sign in with OIDC (PKCE `S256` loopback or RFC 8628 device flow).
- `cua create [IMAGE]` — Create one or more macOS desktops or headless macOS environments.
- `cua ls` (`list`, `ps`) — List environments.
- `cua fork <IMAGE>` — Fork environments from an image or snapshot.
- `cua ssh <ENV>` — Open an interactive terminal over the authenticated WebSocket attach stream.
- `cua exec <ENV> -- <CMD...>` — Run a command (JSON, SSE with `--stream`, or live piped stdio with `-i`).
- `cua view <ENV>` (`vnc`) — Forward a desktop viewer or published port to a loopback TCP listener.
- `cua snapshot <ENV> <NAME>` — Save a snapshot or published image (`--commit`).
- `cua rm <ENV>...` (`destroy`) — Delete one or more environments concurrently.
- `cua mcp` — Bridge stdio JSON-RPC to the remote `/mcp` Streamable HTTP endpoint or print client config.

## Plugins

Unknown subcommands dispatch to `cua-<subcmd>` binaries resolved from absolute entries in `PATH` without injecting Cua Cloud credentials into the child environment. For example, `cua driver status` invokes `cua-driver status` and `cua spaces ...` invokes `cua-spaces ...`.

## License

MIT — see [LICENSE](LICENSE).
