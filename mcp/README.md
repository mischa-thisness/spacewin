# MCP & AI Agent Integration (`spacewin` v0.3.0)

SpaceWin ships as a **first-class, AI-agent-native Windows 11 window reframer** with zero cloud dependencies. Whenever `spacewin-daemon.exe` is running, it exposes:

- **Embedded Streamable HTTP MCP:** `POST http://127.0.0.1:18439/mcp` (built natively in Rust — zero Python/Node runtime required; `GET /mcp` answers `405` because the server sends no unsolicited messages, and `HEAD` requests get headers only)
- **Native Zero-Python Stdio MCP:** `spacewin.exe --mcp` (Windows native proxy + Named Pipe + standalone fallback)
- **Universal Python Stdio & HTTP MCP:** `python mcp/spacewin_mcp.py` (Python 3.9+ stdlib only, zero `pip` installs, `--http` standalone server, `--self-test`)
- **Local REST API v1 + OpenAPI 3.1:** `GET http://127.0.0.1:18439/openapi.json` & `/api/v1/*`
- **Real-Time Server-Sent Events (SSE):** `GET http://127.0.0.1:18439/api/v1/events`
- **Agent Discovery Manifest:** `GET http://127.0.0.1:18439/.well-known/agent.json`

---

## 1-Step Client Setup

### Option A — Embedded Streamable HTTP MCP (Recommended · Zero Dependencies)

Works with **Antigravity, Cursor, Claude Code, Codex, Windsurf, OpenAI Agents SDK**. Every HTTP request must carry `Authorization: Bearer <token>`, loopback included; `spacewin.exe --mcp-config http` prints this block with your token filled in:
```json
{
  "mcpServers": {
    "spacewin": {
      "url": "http://127.0.0.1:18439/mcp",
      "headers": { "Authorization": "Bearer <token>" }
    }
  }
}
```

**VS Code (`.vscode/mcp.json`, printed by `spacewin.exe --mcp-config vscode`):**
```json
{
  "servers": {
    "spacewin": {
      "type": "http",
      "url": "http://127.0.0.1:18439/mcp",
      "headers": { "Authorization": "Bearer <token>" }
    }
  }
}
```

The token is `agent_remote_token` / `SPACEWIN_MCP_TOKEN` when set, otherwise the auto-generated per-user token in `%USERPROFILE%\.local\state\spacewin\agent-token`. Clients set up before this requirement existed get `401 unauthorized` until their config carries the header; the stdio servers below read the token themselves and need no change.

### Option B — Stdio MCP (Claude Desktop / Offline Config Fallback)

**Windows native (zero Python required):**
```json
{
  "mcpServers": {
    "spacewin": {
      "command": "C:\\path\\to\\spacewin.exe",
      "args": ["--mcp"]
    }
  }
}
```

**Cross-platform Python 3.9+ stdlib (zero pip packages):**
```json
{
  "mcpServers": {
    "spacewin": {
      "command": "python",
      "args": ["C:\\path\\to\\spacewin\\mcp\\spacewin_mcp.py"]
    }
  }
}
```

**Config Generators:**
```powershell
spacewin.exe --mcp-config http          # http | stdio | claude | cursor | antigravity | codex | vscode
python mcp/spacewin_mcp.py --print-config vscode
```
The `http`, `cursor`, `antigravity`, `codex` and `vscode` variants embed your Bearer token (generating the per-user token file if needed), so do not paste their output into shared places. The `stdio` and `claude` variants contain no secret.

---

## MCP Capabilities

Supports MCP JSON-RPC 2.0 protocol versions `2024-11-05`, `2025-03-26`, `2025-06-18`, and `2025-11-25`, with tool annotations (`readOnlyHint`, `destructiveHint`, `idempotentHint`, `openWorldHint`), `structuredContent`, `ping`, and `notifications/initialized`. These are the published handshake-based revisions; an `initialize` asking for any other version (including the stateless `2026-07-28` revision, which is not implemented) is answered with `2025-11-25`.

`spacewin_rules`, `spacewin_config`, `spacewin_reframe` (`restore_frames`) and `spacewin_window_action` (`remember=true` writes a rule) are annotated `destructiveHint: true`, so MCP clients that honour annotations ask before running them. `spacewin_list_windows`, `spacewin_layout_tree` and `spacewin_window_action` are `openWorldHint: true` because they return executable, class or (opt-in) title text chosen by other programs.

### 10 Intent-Shaped Tools

| Tool | Read-Only | What It Controls |
|---|---|---|
| `spacewin_status` | Yes | Live daemon status, active monitors, layout mode per display, paused state, managed window count, gaps/padding, and MCP security guardrails |
| `spacewin_list_windows` | Yes | All managed, floating, and visible windows with HWND, hex HWND, executable, class, monitor, geometry, tiled/floating state, focus state, and matched rule; titles only with `agent_expose_titles = true`, as sanitised `untrusted_title` |
| `spacewin_layout_tree` | Yes | Live Dwindle/Columns binary/n-ary split tree, weights, split ratios, fitted minimum-size overrides, and per-leaf window bindings per monitor |
| `spacewin_focus_or_swap` | No | Focus or swap windows directionally (`left`/`right`/`up`/`down`/`next`/`prev`), focus/swap by HWND or app name, focus monitors, or rotate tiles |
| `spacewin_window_action` | No | `float`, `unfloat`, `toggle_float`, `move_to_monitor`, `resize_ratio` (ratio/DIPs/step), `promote_master`, `toggle_fullscreen`, or non-destructive `close_excluded_check` |
| `spacewin_layout_mode` | No | Switch `dwindle`/`columns`/`toggle` globally or per monitor, `flip_axis`, `equalize` splits, adjust inner/outer/edge gaps and `single_window_max_width` |
| `spacewin_reframe` | No | Force immediate exact re-tile on `all`, `active`, or a specific `monitor` (or restore original pre-tiling frames) |
| `spacewin_pause_resume` | No | `pause`, `resume`, `toggle`, or query automatic window reframing |
| `spacewin_rules` | No | `list`, `add_ignore`, `remove_ignore`, `set_float_rule`, `add_rule`, `remove_rule` in `~/.config/spacewin/config.toml` |
| `spacewin_config` | No | `get` (secret tokens redacted), `set` settings (`single_window_max_width`, gaps, `show_hud`, `auto_pause_fullscreen`, etc.), or `reload`. The `agent_*` access settings are refused (`setting_not_agent_writable`): edit `config.toml` by hand |

If the daemon is too busy to pick a request up within 5 s (4 s for `spacewin` CLI commands), the reply is `daemon_timeout` with `"applied": false`: the request was cancelled and is never run later, so retrying is safe. `"applied": null` means the daemon had already started it; check `spacewin_status` before retrying. Prefer explicit actions (`pause`/`resume`, `float`/`unfloat`) over `toggle` when you may retry.

### 4 Live Resources (`resources/read`)

- `spacewin://status` — Live daemon, monitor, layout, gap, and guardrail telemetry JSON
- `spacewin://windows` — All managed, floating, and visible windows JSON
- `spacewin://displays` — Active CCD displays, per-monitor overrides, and live split trees JSON
- `spacewin://config` — Active `~/.config/spacewin/config.toml` JSON *(secret tokens automatically redacted)*

### 3 Built-In Prompts (`prompts/get`)

- `organize-coding-workspace` (`primary_app`, `secondary_app`, `layout`)
- `focus-single-window` (`app`, `max_width`)
- `diagnose-window-rules` (`app`)

---

## Local REST API v1 & Real-Time SSE

All read endpoints and tool actions are also accessible over standard HTTP on `http://127.0.0.1:18439`:

```bash
# Discovery & OpenAPI 3.1 (the only routes served to loopback without a token)
curl -s http://127.0.0.1:18439/.well-known/agent.json
curl -s http://127.0.0.1:18439/openapi.json

# Everything else needs the Bearer token
TOKEN=$(cat ~/.local/state/spacewin/agent-token)   # PowerShell: $TOKEN = Get-Content "$env:USERPROFILE\.local\state\spacewin\agent-token"
AUTH="Authorization: Bearer $TOKEN"

# Read live status, windows, displays, and redacted config
curl -s -H "$AUTH" http://127.0.0.1:18439/api/v1/status
curl -s -H "$AUTH" "http://127.0.0.1:18439/api/v1/windows?state=tiled"
curl -s -H "$AUTH" http://127.0.0.1:18439/api/v1/displays
curl -s -H "$AUTH" http://127.0.0.1:18439/api/v1/config

# Invoke any MCP tool over REST
curl -s -X POST http://127.0.0.1:18439/api/v1/tool/spacewin_layout_mode \
  -H "$AUTH" \
  -H "Content-Type: application/json" \
  -d '{"mode":"columns","inner_gap":8,"outer_gap":8}'

# Subscribe to real-time SSE state updates (or add ?once=1 for a single frame)
curl -N -H "$AUTH" http://127.0.0.1:18439/api/v1/events
```

`python mcp/spacewin_mcp.py --http` serves the same routes. While a daemon listens on the configured port (another port than the one `--http` binds), it forwards `POST /mcp` and the `/api/v1/*` calls to it, so MCP and REST clients see the same live results. When the daemon is unreachable, both answer through the Named Pipe or `config.toml` instead; when it refuses the bridge (`401`/`403`), REST calls take that local path too, while `POST /mcp` answers each request with JSON-RPC error `-32001` naming the refusal. Its SSE stream stays open like the daemon's: it polls the status every second (the offline status, which starts `spacewin.exe inspect`, only every 15 s while neither the daemon nor the Named Pipe answers) and sends a new `status` frame when it changes, `: ping` every 15 s while idle, and a final `event: disabled` when the kill switch is turned off (at most 8 streams, `503 too_many_sse_clients` beyond that).

---

## Security Guardrails & Environment Variables

| Setting / Env Var | Default | Description |
|---|---|---|
| `agent_mcp_enabled` | `true` | Master kill switch — setting `false` closes the daemon's HTTP listening socket (no restart needed) and makes the stdio servers (including their Named Pipe / config fallback) refuse requests; agents cannot switch it back on; a running `spacewin_mcp.py --http` answers `503` and will not start while it is off |
| `agent_mcp_port` / `SPACEWIN_MCP_PORT` | `18439` | Loopback HTTP port. Editing it (or `agent_bind_host`) in `config.toml` moves the daemon's listener on the next auto-reload, no restart needed; if the new address cannot be bound the daemon keeps the old one, logs why, and status reports the live `mcp_addr` |
| `agent_bind_host` / `SPACEWIN_MCP_HOST` | `127.0.0.1` | Bind host; non-loopback is refused unless `agent_remote_token` has at least 32 varied characters and the host is a Tailscale address (or `agent_allow_plaintext_remote = true`) |
| `agent_allow_plaintext_remote` | `false` | Allow a non-loopback bind outside the Tailscale ranges (LAN IP, `0.0.0.0`). The server speaks plain HTTP, so the token is then readable by anyone who can see the traffic |
| `agent_remote_token` / `SPACEWIN_MCP_TOKEN` | `""` | Your own constant-time `Authorization: Bearer <token>` secret. When empty, the per-user token file is used instead; a Bearer token is required either way, loopback included |
| `agent_expose_titles` | `false` | Include window titles in window listings, sanitised (control and invisible characters removed, whitespace folded, max 120 characters) under `untrusted_title`. Config file only; `spacewin_config` cannot change it |
| `SPACEWIN_LOG_FILE` | `%USERPROFILE%\.local\state\spacewin\spacewin.log` | Where this bridge appends its `audit:` lines for state-changing tool calls (bridge only; the Rust binaries always use the default log) |
| `SPACEWIN_MCP_TOKEN_FILE` | `%USERPROFILE%\.local\state\spacewin\agent-token` | Location of the auto-generated per-user token (random 256-bit, user-only ACL, created on first run) |
| `SPACEWIN_MCP_URL` | `http://127.0.0.1:<port>` | Daemon base URL this bridge proxies to. Must be `http://` or `https://` to a loopback host (`127.0.0.1`, `localhost`, `[::1]`); anything else is ignored with a stderr warning. Daemon calls never use `HTTP_PROXY` / system proxies and never follow redirects |
| `SPACEWIN_CLI` | unset | Absolute path to `spacewin.exe`, used for the offline `inspect --json` fallback when the daemon is not running. Without it the bridge looks next to this script, in the repo's `publish\` and `target\` builds, then in the absolute folders on `PATH`; it never searches the current directory and only runs a file named exactly `spacewin.exe` |
| `SPACEWIN_MCP_URL_ALLOW_REMOTE` | unset | Set to `1` to let `SPACEWIN_MCP_URL` name another machine; that URL must then use `https://`, so the token is never sent in cleartext |

- **Browser CSRF / DNS-Rebinding Protection:** The `Host` header must be `127.0.0.1:<port>`, `localhost:<port>`, `[::1]:<port>`, the listener's own IP literal, or the configured `agent_bind_host` (otherwise `403 host_not_allowed`). Any request carrying a browser `Origin:` or `Sec-Fetch-Site:` header is rejected with `403 browser_origin_forbidden` / `browser_request_forbidden`, and every response sets `Cache-Control: no-store` and `X-Content-Type-Options: nosniff`.
- **Authenticated Loopback:** Every route except loopback `GET /.well-known/agent.json` and `GET /openapi.json` answers `401 unauthorized` without the right Bearer token, so other accounts, services and Low-integrity sandboxed processes on the same machine cannot read window titles or drive tools. The daemon, `spacewin.exe --mcp`, and `spacewin_mcp.py` (stdio proxy and `--http` server) all share the same token source.
- **Token Goes Only to Your Own Daemon:** Before a stdio server sends the token to a loopback port, it checks that the process listening there runs as your Windows user. If another account holds the port (for example a second user's SpaceWin on a shared machine), nothing is sent, a warning is printed to stderr once, and the server falls back to your per-user Named Pipe (`\\.\pipe\SpaceWin_v1-<user SID>-<session id>`) or the offline `config.toml` path. Give each user their own `agent_mcp_port` in that case.
- **Errors Stay JSON-RPC:** A stdio server (`spacewin.exe --mcp` or `spacewin_mcp.py`) whose daemon refuses a request with a non-JSON-RPC body (`401 unauthorized`, `403`, `503`) answers each request in the line with error `-32001` (`"HTTP 401: unauthorized ..."`) carrying the request's `id`, instead of printing the daemon's body. Malformed messages and arguments (a JSON `null` line, non-object `params` / `arguments`, a non-numeric gap or rule index) get `-32600` / `-32602`, any other failure `-32603`; the server keeps running. REST answers `400 invalid_argument`.
- **Bounded Requests:** A request must arrive completely within 10 s (`408` otherwise), at most 32 connections are served at once (`503 server_busy`), at most 8 from one non-loopback address (daemon), and a JSON-RPC batch may hold at most 16 requests (`400`, error `-32600`). Pipe clients wait up to 8 s for the daemon's busy pipe instead of reporting it as not running.
- **Window Titles Are Untrusted:** Any web page, email subject or file name can choose a window title, so titles are a prompt-injection channel. They are left out of `spacewin_list_windows`, `spacewin_layout_tree`, `close_excluded_check` and `spacewin://windows` unless `agent_expose_titles = true`, and are then returned only as sanitised `untrusted_title`. The MCP `instructions` tell clients to treat all window text as data. Targeting by `title_contains` still works either way.
- **Minimal Window Data:** Window objects carry handle, executable, class, AUMID, geometry and state; no process IDs, and titles only when opted in. `config_path` / `session_path` are reported as `%USERPROFILE%\...` so responses do not contain the Windows user name. See SECURITY.md for what SpaceWin stores on disk and for how long.
- **Automatic Secret Redaction:** `spacewin://config`, `GET /api/v1/config`, and `spacewin_config(action="get")` automatically mask `agent_remote_token` as `"***REDACTED***"`.
- **Config Warnings:** `spacewin_config get`, `spacewin://config` and `GET /api/v1/config` include a `warnings` list: keys SpaceWin does not read (for example a misspelt `layuot`, or `inner_gap` placed under `[settings]` instead of `[settings.gaps]`), which are ignored, and, from the daemon and `spacewin --mcp`, values outside their range, which are clamped. `spacewin_status` reports the same list as `config_warnings`.
- **Fallbacks Keep the Daemon's Meaning:** When the stdio servers cannot reach the daemon over HTTP and fall back to the Named Pipe or `config.toml`, they only do what those paths can do with the same meaning as the daemon. Requests they cannot honour exactly are refused before anything changes, with `requires_live_daemon_http` and an `unsupported` list: `float` / `unfloat` (the pipe only toggles; `float` with `remember=true` still works), any window target (`hwnd`, `target_hwnd`, `app`, `exe`, `title_contains`) on `spacewin_focus_or_swap` / `spacewin_window_action` (the pipe acts on the foreground window), a missing direction or tree-order `next`/`prev`, `move_to_monitor` / `resize_ratio`, `equalize`, and `flip_axis` with a `monitor`. `spacewin_config set` applies the same settings in every path (the daemon and `spacewin.exe --mcp` share one list, which `spacewin_mcp.py` mirrors).
- **Safe Offline Config Writes:** When `spacewin_mcp.py` changes `config.toml` itself (daemon not running), it edits the existing file instead of regenerating it: only the keys and `[[rules]]` / `[[monitors]]` entries that change are rewritten, so comments, key order and keys the bridge does not know are kept. The edited text is parsed again and must mean exactly the requested config before it replaces the file, through a uniquely named temp file, a retried rename and a `config.toml.lock` advisory lock shared with the Rust writers. The tool answers `config_write_refused`, and leaves the file untouched, when `config.toml` cannot be read or does not parse, when it uses a shape the bridge cannot edit safely (for example `rules = [ ... ]` written as an inline array), or on Python 3.9/3.10: without `tomllib` the bridge can read `config.toml` (comments, quoted keys such as `"alt+="`, multi-line arrays and inline tables) but never edits an existing file. Use Python 3.11+, keep the daemon running, or use `spacewin --mcp` there.

---

## Isolated Self-Test

Verify the Python MCP server, HTTP/REST/OpenAPI/SSE endpoints, CSRF `403`, `Host` allowlist `403`, default loopback Bearer `401`/`200` with an isolated token file, the Named Pipe client against a throwaway pipe (Windows), exclusive port binding, the listener-owner check, kill switch `503`, malformed-request handling, and `--http` proxying (no request loop to itself, `X-SpaceWin-Proxied` hop header, daemon refusals mapped to JSON-RPC errors) against a stub daemon, without touching your real `config.toml` or live desktop:

```powershell
python mcp/spacewin_mcp.py --self-test
```

The checks are `assert` statements, so `--self-test` refuses to run under `python -O` / `PYTHONOPTIMIZE`. In a source checkout it also checks that the bridge's version matches `Cargo.toml`.
