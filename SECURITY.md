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
   - Non-loopback bindings are automatically refused and downgraded to `127.0.0.1` unless a non-empty `agent_remote_token` (or `SPACEWIN_MCP_TOKEN`) is configured.
2. **Browser CSRF & DNS-Rebinding Defense:**
   - Every HTTP route validates the `Host` header against an allowlist and answers anything else with `403 Forbidden` (`host_not_allowed`). Accepted values, always with the listening port: `127.0.0.1:<port>`, `localhost:<port>`, `[::1]:<port>`, an IP literal equal to the address the connection arrived on, or the configured `agent_bind_host` name. This is what stops DNS rebinding: a rebound page's same-origin `GET` carries `Host: attacker.example:<port>` and no `Origin` header.
   - Every HTTP route rejects any request containing a browser `Origin:` header with `403 Forbidden` (`browser_origin_forbidden`), and any request containing the browser-only `Sec-Fetch-Site:` header (`browser_request_forbidden`).
   - Remote clients must therefore address the server by IP literal or by the exact `agent_bind_host` name; other DNS aliases of the machine are refused.
   - All HTTP responses include `Cache-Control: no-store` and `X-Content-Type-Options: nosniff`.
3. **Constant-Time Bearer Authentication & Secret Redaction:**
   - When `agent_remote_token` or `SPACEWIN_MCP_TOKEN` is set, operational routes require `Authorization: Bearer <token>` verified via constant-time comparison (`constant_time_eq` in Rust, `hmac.compare_digest` in Python).
   - `spacewin://config`, `GET /api/v1/config`, and `spacewin_config(action="get")` automatically redact `agent_remote_token` as `"***REDACTED***"`.
4. **Master Kill Switch (`agent_mcp_enabled`):**
   - Setting `agent_mcp_enabled = false` in `~/.config/spacewin/config.toml` immediately returns `503 Service Unavailable` for `/mcp` and `/api/v1/*` without requiring a restart.
5. **Local Named Pipe Isolation (`\\.\pipe\SpaceWin_v1`):**
   - Created with `PIPE_REJECT_REMOTE_CLIENTS`, blocking SMB/network pipe access.
6. **Documented Win32 APIs Only:**
   - SpaceWin does not install `WH_KEYBOARD_LL` / `WH_MOUSE_LL` low-level input hooks, kernel drivers, DLL injections, or undocumented COM virtual-desktop cloaking.

## Reporting a Vulnerability

Please **do not** open a public GitHub issue for security vulnerabilities.

Instead, report vulnerabilities privately via [**GitHub Security Advisories**](https://github.com/mischa-thisness/spacewin/security/advisories/new) on `mischa-thisness/spacewin`. Include:

- A clear description of the issue and affected component (`spacewin-daemon`, `src/agent_server.rs`, `mcp/spacewin_mcp.py`, Named Pipe IPC, etc.)
- Minimal reproduction steps or proof-of-concept
- Expected vs. actual behavior and potential impact

We aim to acknowledge reports within 72 hours and ship a verified fix promptly.
