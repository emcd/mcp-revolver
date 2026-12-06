//! End-to-end integration test suite for `mcp-revolver`.

mod integration {
    mod binary_cli;
    mod bounds;
    mod harness;
    mod inventory_and_policy;
    mod lifecycle_and_teardown;
    mod protocol_bridge;
    mod runtime_cd;
    mod unconfirmed;
    #[cfg(windows)]
    mod windows_native;
}
