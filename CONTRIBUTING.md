# Contributing to SpaceWin

Thank you for contributing to SpaceWin! We welcome bug fixes, layout improvements, multi-monitor hardening, and AI/MCP enhancements.

## Prerequisites

- **Windows 11 (x64)**
- **Rust 1.85+** (MSVC toolchain via [rustup.rs](https://rustup.rs/)) with `clippy` installed
- **Python 3.9+** (only stdlib needed — zero `pip` installs) for running `mcp/spacewin_mcp.py --self-test`

## Local Development Workflow

```powershell
git clone https://github.com/mischa-thisness/spacewin.git
cd spacewin

# 1. Run all Rust unit tests (layout core, config, session, Win32 helpers, embedded MCP/REST/SSE)
cargo test --locked

# 2. Enforce zero Clippy warnings across all targets
cargo clippy --all-targets --locked -- -D warnings

# 3. Build release binaries
cargo build --release --locked

# 4. Run isolated Python MCP & HTTP self-tests (zero mutation to your real config.toml)
python -m py_compile mcp/spacewin_mcp.py
python mcp/spacewin_mcp.py --self-test
```

## Continuous Integration

`.github/workflows/ci.yml` runs the four steps above on `windows-latest` plus a zero-PII/secret scan, and a separate `cargo deny check advisories` job checks `Cargo.lock` against the RustSec advisory database. The workflow token is read-only, and every action is pinned to a full commit SHA with its version in a comment; `.github/dependabot.yml` proposes weekly updates for those pins and for Cargo crates. CI installs the exact Rust version in `RUST_TOOLCHAIN` (kept at or above `rust-version` in `Cargo.toml`); bump it in its own PR and fix any new Clippy lints there. To save runner time, pull requests build the release profile without thin LTO (`--config profile.release.lto=false --config profile.release.codegen-units=16`); pushes to `main` build the exact shipping profile.

## Architecture Principles

1. **Zero Custom Virtual Workspaces & Public Win32 APIs Only:** Keep SpaceWin free of undocumented COM cloaking, `SW_HIDE` ghost windows, and `WH_KEYBOARD_LL`/`WH_MOUSE_LL` hooks.
2. **Zero Idle CPU & VRR/OLED Safety:** Event-driven timers must disarm cleanly when idle, and transient overlays (Action HUD, drag preview) must stay `SW_HIDE` at rest.
3. **Lean Dependencies:** Avoid adding new crates to `Cargo.toml` unless strictly necessary. The embedded HTTP/MCP/SSE server (`src/agent_server.rs`) uses `std::net::TcpListener` + `serde_json` only, and `mcp/spacewin_mcp.py` uses Python 3.9+ stdlib only.
4. **Security Guardrails:** Preserve loopback-only defaults, the `Host` header allowlist and browser `Origin:` / `Sec-Fetch-Site:` rejection (`403`), `Cache-Control: no-store`, Bearer token auth on every non-discovery route (loopback included, constant-time comparison, user-only token file), secret redaction, and `PIPE_REJECT_REMOTE_CLIENTS`.
5. **Zero Personal Data (PII):** Never commit personal hostnames, private LAN/Tailscale IPs, device serials, user home paths, or tokens. Use generic documentation examples (e.g., `Primary 4K`, `Built-in`, `127.0.0.1`).

## Pull Request Checklist

- [ ] `cargo test --locked` passes
- [ ] `cargo clippy --all-targets --locked -- -D warnings` passes with zero warnings
- [ ] `cargo build --release --locked` succeeds
- [ ] `python mcp/spacewin_mcp.py --self-test` passes
- [ ] Docs (`README.md`, `mcp/README.md`, `llms.txt`, `AGENTS.md`) updated if CLI flags, config keys, or MCP tools changed
