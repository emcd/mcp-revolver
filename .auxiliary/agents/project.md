# Project Guidance

Project-owned knowledge the generated `AGENTS.md` entrypoint must not own.
Structured tracking stays in `nb`.

## Purpose

`mcp-revolver` is a restartable stdio proxy for Model Context Protocol (MCP)
servers (replacing `reloaderoo` for MCP development workflows). It relays
JSON-RPC over stdio, exposes a `restart_server` capability without dropping the
upstream client connection, supports SEP-2575 `server/discover` from day one,
and stays backwards-compatible with `initialize`-first MCP clients.

## Tech Stack

- **Language:** Rust (edition 2024, MSRV 1.98)
- **Templates:** `emcd/rust-project-common` + `emcd/agents-common`
- **Testing & QA:** `cargo-nextest`, `clippy`, `rustfmt`, `linecheck`, `pre-commit`

## Notes

- Design direction and background: `home:ideas/projects/15`
- Prior `reloaderoo` findings and alternatives surveyed: `home:todos/infrastructure/3`
- Delegated review seats: Tier-1 `reviewer@rust-foundation`, Tier-2 `advisor@infrastructure`
- Crate shape: library + executable (`src/lib.rs` + `src/bin/mcp-revolver.rs`)
