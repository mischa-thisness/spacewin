# Changelog

All notable changes to **SpaceWin** are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Changed
- **OLED × Google Neon Visual Rebrand & Technical Copy Polish (`README.md`, `docs/assets/`, `llms.txt`, `SECURITY.md`, `mcp/README.md`, `skills/`):** Regenerated hero banner, GitHub social preview, luminous vector icon, architecture blueprint, and showcase frames in true `#000000` OLED Neon styling, and refined repo descriptions, badges, and docs to focus on concrete engineering specifications and technical differentiators.
- **Changelog Alignment (`2026-12-05`):** Aligned `v0.5.0` release entries with tag `v0.5.0` (`8811f47`) and GitHub Release metadata.

## [v0.5.0] — 2026-12-04

### Added
- **Native Windows 11 Virtual Desktops & Numbered Workspaces (`6035ed4`):** Added native Windows 11 Virtual Desktop integration, numbered workspaces, per-workspace window memory, and the `Hold-Alt+Shift` workspace overlay.
- **Animated Walkthrough & CI Hygiene (`8811f47`):** Added 56 KB WebP workspace demo (`docs/assets/demo-workspaces.webp`), upgraded CI to `@v7`/`@v6` Actions with concurrency/timeouts, normalized `.gitattributes`, and added Dependabot & Issue/PR templates.

### Changed
- **Documentation & Showcase Refresh (`8cd4f9b`):** Refreshed the `v0.5.0` tray flyout showcase, SDF icon matrix, architecture diagram, and GitHub social preview.

## [v0.4.0] — 2026-12-03

### Added
- **Spaceman Live-Layout Tray Icon & Feature Parity (`9fe0e8d`):** Added dynamic live-layout tray icon rendering and full feature parity with Spaceman's tiling workflow.

### Changed
- **Documentation & Sovereign Studio Visuals (`5e8ab96`, `21d6748`):** Added Sovereign Studio hero art, hardware icons, schematics, cross-OS screenshots, and an evergreen README hero banner.

## [v0.3.0] — 2026-11-29

### Added
- **Native Embedded Rust MCP/REST/OpenAPI/SSE Server (`f09d088`, `940d1e2`):** Added loopback-first HTTP MCP, REST v1, OpenAPI 3.1, and SSE server (`127.0.0.1:18439`), native stdio CLI, Python MCP bridge, browser CSRF/origin defense, `llms.txt`, `AGENTS.md`, `skills/spacewin/SKILL.md`, `SECURITY.md`, and `CONTRIBUTING.md`.

## [v0.2.0] — 2026-11-29

### Added
- **Initial MIT Public Release (`7bf92ce`, `1866540`):** Native Rust Windows 11 automatic window reframer adapting Spaceman's Dwindle/Columns layout engine with Named Pipe IPC (`PIPE_REJECT_REMOTE_CLIENTS`), tray shell, HUD, and prebuilt release binaries.
