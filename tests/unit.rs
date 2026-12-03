//! Public-contract unit tests for `mcp-revolver`.

#[path = "unit/cli.rs"]
mod cli;
#[path = "unit/process.rs"]
mod process;
#[path = "unit/process_ownership.rs"]
mod process_ownership;
#[path = "unit/protocol.rs"]
mod protocol;
#[cfg(windows)]
#[path = "unit/windows_native.rs"]
mod windows_native;
#[path = "unit/windows_portable.rs"]
mod windows_portable;
