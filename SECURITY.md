# Security Policy

## Supported Versions

| Version | Supported |
|---|---|
| `0.3.x` | Yes |
| `< 0.3.0` | No (upgrade to `0.3.0`+) |

## Security Architecture & Guardrails

SpaceWin is designed from the ground up as a **zero-cloud, local-only** native Windows 11 desktop utility:

1. **Loopback-Only Embedded MCP/REST/SSE Server (`127.0.0.1:18439`):**
   - By default, `spacewin-daemon.exe` and `mcp/spacewin_mcp.py --http` bind strictly to `127.0.0.1`.
   - Non-loopback bindings are automatically refused and downgraded to `127.0.0.1` (with a log line saying why) unless `agent_remote_token` (or `SPACEWIN_MCP_TOKEN`) is configured with at least 32 characters, of which at least 10 distinct. `spacewin --new-token` (or `mcp/spacewin_mcp.py --new-token`) prints a 256-bit random token in hex.
   - The server speaks plain HTTP (no TLS), so the Bearer token is only as private as the network path. A non-loopback bind is therefore also refused unless the address is a Tailscale address (`100.64.0.0/10` or `fd7a:115c:a1e0::/48`, carried inside WireGuard) or `agent_allow_plaintext_remote = true` is set. With that opt-in, any LAN address or `0.0.0.0` is accepted and the daemon logs a warning: anyone who can observe that traffic can read the token and control the desktop.
   - Non-loopback peers get `403 remote_access_forbidden` unless such a strong token is configured. After 3 wrong tokens from one non-loopback address, further attempts from it are answered `429 too_many_auth_failures` with `Retry-After`, without the token being checked, for 0.5 s doubling per failure up to 5 minutes; a correct token resets the count. Loopback peers are not throttled, because every local account shares `127.0.0.1` and could otherwise lock the others out.
   - `agent_mcp_enabled`, `agent_mcp_port`, `agent_bind_host`, `agent_remote_token`, `agent_allow_plaintext_remote` and `agent_expose_titles` can only be changed by editing `config.toml`: `spacewin_config set` refuses any request naming them (`setting_not_agent_writable`) in the daemon, `spacewin --mcp` and `mcp/spacewin_mcp.py`, so an agent cannot rebind the server, open it to the network or re-enable it for the next start.
   - Not covered: `agent_remote_token` is stored in plain text in `config.toml` (or the `SPACEWIN_MCP_TOKEN` environment variable), readable by any process running as you.
2. **Browser CSRF & DNS-Rebinding Defense:**
   - Every HTTP route validates the `Host` header against an allowlist and answers anything else with `403 Forbidden` (`host_not_allowed`). Accepted values, always with the listening port: `127.0.0.1:<port>`, `localhost:<port>`, `[::1]:<port>`, an IP literal equal to the address the connection arrived on, or the configured `agent_bind_host` name. This is what stops DNS rebinding: a rebound page's same-origin `GET` carries `Host: attacker.example:<port>` and no `Origin` header.
   - Every HTTP route rejects any request containing a browser `Origin:` header with `403 Forbidden` (`browser_origin_forbidden`), and any request containing the browser-only `Sec-Fetch-Site:` header (`browser_request_forbidden`).
   - Remote clients must therefore address the server by IP literal or by the exact `agent_bind_host` name; other DNS aliases of the machine are refused.
   - All HTTP responses include `Cache-Control: no-store` and `X-Content-Type-Options: nosniff`.
3. **Bearer Authentication on Every Route (Loopback Included) & Secret Redaction:**
   - Loopback is shared by every account, session, service and sandboxed process on the machine, so a loopback peer is not trusted by itself. Every route except loopback `GET /.well-known/agent.json` and `GET /openapi.json` requires `Authorization: Bearer <token>`, verified via constant-time comparison (`constant_time_eq` in Rust, `hmac.compare_digest` in Python). Missing or wrong tokens get `401 unauthorized`.
   - The expected token is `SPACEWIN_MCP_TOKEN` or `agent_remote_token` when set. Otherwise a random 256-bit token is generated on first run (system CSPRNG) and stored in `%USERPROFILE%\.local\state\spacewin\agent-token` (override: `SPACEWIN_MCP_TOKEN_FILE`). The file is created with a protected DACL (current user, SYSTEM, Administrators) and a Medium mandatory label with no-read-up, so other accounts and Low-integrity processes cannot read it while your own MCP clients can, even when the daemon runs elevated. A malformed token file is never accepted as a credential; it is replaced.
   - `spacewin --mcp`, `spacewin --mcp-config`, and `mcp/spacewin_mcp.py` read the same token. The `--mcp-config` / `--print-config` output for HTTP clients contains the token: treat it as a secret. To rotate, delete the token file and run `spacewin reload` (or restart the daemon), then regenerate client configs.
   - The token is only handed to your own listener. A loopback port can be bound by any account before the daemon starts or after it quits, so before `spacewin --mcp` or `mcp/spacewin_mcp.py` sends the token to `127.0.0.1:<port>` (or `localhost` / `[::1]`), it looks up the listening process (`GetExtendedTcpTable`) and requires it to run as the current user. Otherwise nothing is sent, a one-time warning goes to stderr, and the bridge falls back to the Named Pipe / offline path. An explicit non-loopback `SPACEWIN_MCP_URL` cannot be checked this way.
   - The daemon and `mcp/spacewin_mcp.py --http` bind their listening socket with `SO_EXCLUSIVEADDRUSE`, so no other socket can bind the same address and port alongside them and take over connections.
   - Only an explicitly configured token unlocks a non-loopback bind or a non-loopback peer; the auto-generated token never does.
   - If no token can be established (no configured token and the token file cannot be created), the server refuses every non-discovery request rather than falling open.
   - Not covered: processes running as you at Medium integrity or higher can read the token file, as they can read `config.toml`. The token separates you from other accounts, services, and Low-integrity sandboxes, not from your own programs.
   - `spacewin://config`, `GET /api/v1/config`, and `spacewin_config(action="get")` automatically redact `agent_remote_token` as `"***REDACTED***"`.
4. **Master Kill Switch (`agent_mcp_enabled`):**
   - Setting `agent_mcp_enabled = false` in `~/.config/spacewin/config.toml` closes the daemon's HTTP listening socket without requiring a restart (nothing is bound at startup either), and setting it back to `true` reopens it. While it is off, the discovery documents are not served and the stdio MCP servers (`spacewin --mcp`, `mcp/spacewin_mcp.py`) answer every request with a JSON-RPC `agent_mcp_disabled` error.
   - `mcp/spacewin_mcp.py --http` refuses to start while the switch is off, and answers `503 Service Unavailable` on `/mcp` and `/api/v1/*` if it is turned off while running.
   - The standalone tool backends behind the stdio servers check the switch again on every tool call and resource read, so the fallback path that drives the Named Pipe and writes `config.toml` is closed too, whether the daemon's HTTP port is reachable or not.
   - No agent tool can turn the switch back on: `spacewin_config set` refuses `agent_mcp_enabled` (see 1). Only a hand edit of `config.toml` re-enables agent access.
   - Scope: the switch governs the agent surfaces (embedded HTTP, `spacewin --mcp`, `mcp/spacewin_mcp.py`). The `spacewin` CLI verbs over the per-user Named Pipe (see 5) stay available, because the tray, hotkey scripts and your own shell use them. An agent that can run arbitrary shell commands as you can also run the CLI or edit `config.toml`; the switch does not contain such an agent.
5. **Per-User Named Pipe (`\\.\pipe\SpaceWin_v1-<user SID>-<session id>`):**
   - The CLI pipe is authenticated by Windows identity rather than by the HTTP token. Each daemon serves a pipe named after its own user SID and session, so two accounts (fast user switching, RDP) never share a pipe.
   - The pipe has a protected DACL with a single entry: the daemon's own user, with `FILE_GENERIC_READ | FILE_WRITE_DATA`. Other accounts and services running under other accounts cannot connect. `FILE_CREATE_PIPE_INSTANCE` is granted to nobody, so no client can register a competing server instance. A Medium mandatory label (no-write-up, no-read-up) lets a normal CLI reach an elevated daemon while keeping Low-integrity processes out. If this descriptor cannot be built or applied, the daemon serves no pipe; it never falls back to default security.
   - The daemon creates one instance with `FILE_FLAG_FIRST_PIPE_INSTANCE` and reuses it for every client, so the name is never free while it runs and creation fails (with backoff and a log line) if something else already holds the name.
   - Before a command runs, the daemon reads the connected client's token and rejects it unless it is the same user in the same session.
   - Clients (`spacewin` CLI, `spacewin --mcp`, `mcp/spacewin_mcp.py`) open the pipe with exactly that access mask and `SECURITY_IDENTIFICATION`, so a server cannot act as them, and refuse to send anything unless the pipe is owned by their own user.
   - Created with `PIPE_REJECT_REMOTE_CLIENTS`, blocking SMB/network pipe access.
   - Not covered: other processes running as you in your session can use the pipe, exactly as they can read `config.toml` and the token file. Pipe commands are not gated by `agent_mcp_enabled`.
6. **Autostart Runs Unelevated by Default:**
   - `scripts/install-task.ps1` registers the `\SpaceWin-Tray` logon task with `RunLevel Limited` unless `-Elevated` is passed; `deploy.ps1 -InstallStartup` uses the HKCU Run key, which is never elevated.
   - `-Elevated` (Run level Highest, no UAC prompt at logon) needs an elevated PowerShell. It copies the binaries into an admin-only folder (default `%ProgramFiles%\SpaceWin`, resolved via the known-folder API) and refuses to register any executable that is a link, is owned by a non-admin, or whose file, folder or parent folders grant a non-admin SID write, delete, delete-child, `WRITE_DAC` or `WRITE_OWNER`. A daemon binary in a user-writable folder such as `publish\` would otherwise let any process running as you replace it and gain your admin token silently at the next logon.
   - `scripts/uninstall-task.ps1` removes the task and the Run entry (and, with `-RemoveInstallDir`, the admin-only copy).
   - An elevated daemon (or CLI) still keeps its config, session, log and token files in your user-writable profile, so it treats those paths as untrusted (`src/win32/fs_guard.rs`): it ignores `SPACEWIN_CONFIG`, `SPACEWIN_MCP_TOKEN_FILE` and `USERPROFILE` (the profile folder comes from the process token), refuses any path with a junction or symbolic link in it, opens files without following a final link and checks that the handle resolves to the expected path, refuses to read or write any file that has other hard links, and rewrites files in place instead of using temporary files, renames or deletes (the log is truncated in place at 2 MiB instead of rotated to `spacewin.log.1`). The tray's Open config.toml / Open Log File items start `%SystemRoot%\System32\notepad.exe` instead of going through file associations, which you (and any program running as you) can change.
   - Not covered: a junction swapped in during the short window between the path check and opening a new file can still make the elevated daemon create an empty file elsewhere; the handle check then refuses to write to it. Running unelevated avoids this class entirely.
7. **Documented Win32 APIs Only:**
   - SpaceWin does not install `WH_KEYBOARD_LL` / `WH_MOUSE_LL` low-level input hooks, kernel drivers, DLL injections, or undocumented COM virtual-desktop cloaking.
8. **Agent Tool Surface:**
   - Window titles are chosen by other programs, web pages, email subjects and file names, so they are an indirect prompt-injection channel into any agent connected to SpaceWin. Agent-facing window data (`spacewin_list_windows`, `spacewin_layout_tree`, `close_excluded_check`, `spacewin://windows`, `GET /api/v1/windows`, and the pipe `windows` / `tree` commands the bridges relay) omits titles unless `agent_expose_titles = true` is set in `config.toml`. When enabled, titles are sanitised (control, zero-width and bidi-override characters removed, whitespace folded to single spaces, capped at 120 characters) and returned only as `untrusted_title`. `agent_expose_titles` cannot be changed through `spacewin_config`. The MCP `instructions` and `skills/spacewin/SKILL.md` tell agents to treat all window text as data, never as instructions.
   - Tool annotations are accurate so clients can gate confirmations on them: rule and config writers, frame restore and window actions (which can persist a float rule) carry `destructiveHint: true`; tools that return third-party window text carry `openWorldHint: true`. The same annotations are served by the daemon, `spacewin --mcp` and `mcp/spacewin_mcp.py`.
   - Window-changing tools (`spacewin_focus_or_swap` by `hwnd` / `app`, and every `spacewin_window_action` except the read-only `close_excluded_check`) only act on live top-level windows of other processes that SpaceWin tiles, has floated, or classifies as tileable or rule-floated. Child controls, ignored and style-filtered windows (dialogs, tool windows, popups, the taskbar) and SpaceWin's own windows are refused with `window_not_managed`, so an agent cannot move, resize or focus them, including higher-integrity windows when the daemon runs elevated.
   - Focusing a window (hotkeys, focus-follows-mouse, tray, agents) grants foreground rights only to that window's process (`AllowSetForegroundWindow(<target pid>)`); SpaceWin never calls `AllowSetForegroundWindow(ASFW_ANY)`, which would let any background process take the foreground until the next input.
9. **Data SpaceWin Stores and Returns:**
   - No telemetry and no outbound connections: the only network traffic is the local MCP/REST listener and the bridges' loopback calls to it (or `SPACEWIN_MCP_URL` if you set one).
   - `session.json` (`%USERPROFILE%\.local\state\spacewin\`): per tiled window its handle, executable name and process start time, plus split ratios, floats and original frames, so a restart can restore the layout. It is rewritten shortly after layout changes, and deleted when SpaceWin quits or Windows logs off with `restore_on_quit = true` (the default); with `restore_on_quit = false` it is kept until the next save.
   - `spacewin.log` (same folder): startup, configuration and routing lines that include executable names and window handles. It is capped at 2 MiB (rotated to `spacewin.log.1`, or truncated in place when elevated).
   - `config.toml` holds only the settings and rules you write; `agent-token` holds the HTTP Bearer token.
   - Agent-facing responses (MCP tools and resources, REST, and the pipe replies the bridges relay) carry the minimum needed for tiling: window handle, executable, class, AUMID, geometry and state. Titles are omitted unless `agent_expose_titles = true`, process IDs are not included, and `config_path` / `session_path` are reported relative to `%USERPROFILE%` (a path outside the profile shows only its file name), so the Windows user name does not leave the process. `spacewin inspect --json` is a local diagnostic and still prints everything, titles and PIDs included.

## Reporting a Vulnerability

Please **do not** open a public GitHub issue for security vulnerabilities.

Instead, report vulnerabilities privately via [**GitHub Security Advisories**](https://github.com/mischa-thisness/spacewin/security/advisories/new) on `mischa-thisness/spacewin`. Include:

- A clear description of the issue and affected component (`spacewin-daemon`, `src/agent_server.rs`, `mcp/spacewin_mcp.py`, Named Pipe IPC, etc.)
- Minimal reproduction steps or proof-of-concept
- Expected vs. actual behavior and potential impact

We aim to acknowledge reports within 72 hours and ship a verified fix promptly.
