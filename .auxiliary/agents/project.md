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

## Delegated Authority

- Standing grant (Operator, 2026-12-13): the MCP Revolver Owner may
  push commits to non-`master`, non-`release-*` feature branches and
  dispatch `tester.yaml` on those branches
  (`gh workflow run tester.yaml --ref <branch>`) so macOS/Windows CI
  can run before/during review. This does not authorize merging to or
  pushing `master`/`release-*`, deleting remote branches, tagging, or
  releasing — those still require explicit Operator approval.
  `.auxiliary/agents/procedures/reviews.md` otherwise governs (hash-stable
  reviewed stacks, fixup workflow, Tier routing); never rewrite
  published/reviewed commits.

## Notes

- Design direction and background: `home:ideas/projects/15`
- Prior `reloaderoo` findings and alternatives surveyed: `home:todos/infrastructure/3`
- Delegated review seats: Tier-1 `reviewer@infrastructure`, Tier-2 `advisor@infrastructure`
- Crate shape: library + executable (`src/lib.rs` + `src/bin/mcp-revolver.rs`)
