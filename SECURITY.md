# Security Policy

## Supported Versions

| Version | Supported |
|---|---|
| `0.3.x` | Yes |
| `< 0.3.0` | No (upgrade to `0.3.0`+) |

## Security Architecture & Guardrails

SpaceWin is a standalone native Rust Windows 11 daemon with strict loopback and local Named Pipe IPC boundaries:

1. **Loopback-Only Embedded MCP/REST/SSE Server (`127.0.0.1:18439`):**
   - By default, `spacewin-daemon.exe` and `mcp/spacewin_mcp.py --http` bind strictly to `127.0.0.1`.
   - Non-loopback bindings are automatically refused and downgraded to `127.0.0.1` unless a non-empty `agent_remote_token` (or `SPACEWIN_MCP_TOKEN`) is configured.
2. **Browser CSRF & DNS-Rebinding Defense:**
   - Every HTTP route rejects any request containing a browser `Origin:` header with `403 Forbidden` (`browser_origin_forbidden`).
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
