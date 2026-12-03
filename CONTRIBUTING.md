# Contributing to SpaceWin

Thank you for contributing to SpaceWin! We welcome bug fixes, layout improvements, multi-monitor hardening, and AI/MCP enhancements.

## Prerequisites

- **Windows 11 (x64)**
- **Rust 1.88+** (MSVC toolchain via [rustup.rs](https://rustup.rs/)) with `clippy` installed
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

`.github/workflows/ci.yml` runs the four steps above on `windows-latest` plus a zero-PII/secret scan, and a separate `cargo deny check advisories` job checks `Cargo.lock` against the RustSec advisory database. The workflow token is read-only, and every action is pinned to a full commit SHA with its version in a comment; `.github/dependabot.yml` proposes weekly updates for those pins and for Cargo crates. CI installs the exact Rust version in `RUST_TOOLCHAIN` (kept at or above `rust-version` in `Cargo.toml`); bump it in its own PR and fix any new Clippy lints there. A separate `msrv` job runs `cargo check --locked --all-targets` on the toolchain in `RUST_MSRV`, which must equal `rust-version` (currently 1.88, the first release with let-chains in edition 2024); raise both together when the code starts using a newer language feature or std API (Clippy's `incompatible_msrv` lint flags the latter). To save runner time, pull requests build the release profile without thin LTO (`--config profile.release.lto=false --config profile.release.codegen-units=16`); pushes to `main` build the exact shipping profile.

`build.rs` embeds `app.manifest` (PerMonitorV2 DPI awareness, `asInvoker`) and a VERSIONINFO block, and writes the manifest's `assemblyIdentity` version from the `Cargo.toml` version, so neither needs a hand edit at release time. If the resources cannot be embedded (for example `rc.exe` from the Windows SDK is missing), release-profile builds and any build with `CI` set fail; debug builds only warn. `SPACEWIN_ALLOW_MISSING_RESOURCES=1` turns the failure back into a warning for a local experiment; never ship such a build.

## Releasing

Release files are built only by `.github/workflows/release.yml`, never on a developer machine:

1. In a normal PR, set the new `version` in `Cargo.toml`, run `cargo build` once so `Cargo.lock` follows, and merge it to `main` after CI passes.
2. Tag that commit on `main` and push the tag: `git tag -s vX.Y.Z && git push origin vX.Y.Z` (the tag must equal `v` + the `Cargo.toml` version).
3. The workflow refuses a tag that does not match the version or is not on `main`, runs the unit tests, builds with `cargo build --release --locked` from a clean `target/`, and packs `spacewin.exe`, `spacewin-daemon.exe`, `LICENSE`, `THIRD_PARTY_LICENSES.md` and `README.md` into `spacewin-vX.Y.Z-x86_64-pc-windows-msvc.zip`. It writes `SHA256SUMS` (the zip and both executables), records a signed build-provenance attestation for the same three files with `actions/attest-build-provenance`, and opens a **draft** GitHub release with the zip and `SHA256SUMS` attached. The build job, which runs crate build scripts and tests, gets no secrets and no OIDC token; signing, hashing and attesting happen in a separate job that runs no project code.
4. Review the draft (notes, assets) and publish it by hand. A rerun of the workflow replaces the assets of a draft but refuses to touch a published release.

Running the workflow by hand (**Actions -> Release -> Run workflow**) builds and uploads the same files as a workflow artifact for inspection, without an attestation or a release.

**Authenticode signing (optional).** Tag builds sign `spacewin.exe` and `spacewin-daemon.exe` with `signtool` (SHA-256 digest, RFC 3161 timestamp) before hashing and attesting them, but only when the repository secret `WINDOWS_SIGNING_CERT_PFX_BASE64` (a base64-encoded code-signing `.pfx`) is set; `WINDOWS_SIGNING_CERT_PASSWORD` holds its password, and the repository variable `SIGNING_TIMESTAMP_URL` overrides the default timestamp server (`http://timestamp.digicert.com`). Without the secret the step is skipped and the draft release notes say the build is unsigned. This covers a certificate exported as a `.pfx`; HSM-bound certificates and signing services (Azure Trusted Signing, SignPath Foundation for OSS) need their own action in place of this step, still before the hashing step. A self-signed certificate does not satisfy SmartScreen. Keep `README.md`'s *Verifying a release* section in step with what the releases actually provide.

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
