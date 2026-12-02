# stdio-relay Specification

## Purpose

Defines the raw newline-delimited JSON-RPC 2.0 stdio relay, adaptive SEP-2575 `server/discover` bridging, stateful `initialize` handshake caching and replay compatibility checks, disjoint internal request IDs, resource bounds, and buffered exit draining.

## Requirements

### Requirement: Raw JSON-RPC 2.0 Newline-Delimited Stdio Relay
The proxy SHALL relay newline-delimited UTF-8 JSON-RPC 2.0 messages
bidirectionally between upstream `stdin`/`stdout` and the child server's
`stdin`/`stdout` without requiring an MCP SDK. All non-intercepted client
requests, client notifications, server-to-client requests, client responses to
server-initiated requests, and server notifications (including arbitrary
`_meta` fields, `progressToken`, and `notifications/cancelled`) SHALL be
forwarded verbatim.

#### Scenario: Non-intercepted method passes through verbatim
- **WHEN** the upstream client sends a `resources/read`, `prompts/get`,
  `completion/complete`, or unknown future method with custom `_meta` fields
- **THEN** the proxy forwards the JSON-RPC message intact to the child and
  relays the child's response verbatim to upstream `stdout`

#### Scenario: Server-initiated request and client response pass through
- **WHEN** the child sends a server-to-client JSON-RPC request (such as
  `sampling/createMessage` or `roots/list`) with an `id` and `method`, and the
  upstream client replies with a matching `id` and `result`
- **THEN** the proxy forwards the request to upstream `stdout` and forwards the
  client's response back to the child without treating it as a client request

#### Scenario: Child stderr forwarded without polluting stdout
- **WHEN** the child writes diagnostic text to its `stderr`
- **THEN** the proxy forwards those bytes to proxy `stderr` and writes nothing
  to proxy `stdout`

### Requirement: Adaptive SEP-2575 `server/discover` Bridging
The proxy SHALL handle SEP-2575 `server/discover` requests according to
`--discover-mode`:
- In `reject` mode, the proxy SHALL answer `server/discover` immediately with
  JSON-RPC error `-32601` (`Method not found`) without forwarding to the child.
- In `passthrough` mode, the proxy SHALL forward `server/discover` to the
  child, ensure `result.capabilities.tools.listChanged` is `true` on success,
  mark the session as stateless, and cache the full initial advertised
  `supportedVersions` set and effective advertised capabilities.
- In `auto` mode (default), the proxy SHALL forward `server/discover` to the
  child; if the child returns a `result`, the proxy SHALL ensure
  `result.capabilities.tools.listChanged` is `true`, mark the session as
  stateless, and cache the full initial advertised `supportedVersions` set
  (regardless of any preferred version carried in the probe request's `_meta`)
  and effective advertised capabilities; if the child returns `-32601`, the
  proxy SHALL forward that error; if the child exits or closes `stdout` before
  replying, the proxy SHALL transparently respawn a fresh child with startup
  defaults and reply to the client with JSON-RPC error `-32601` (`Method not
  found`).

#### Scenario: Stateless SEP-2575 child answers `server/discover`
- **WHEN** a client sends `server/discover` in `auto` mode and the child
  replies with a valid `result`
- **THEN** the proxy returns the child's `result` with
  `capabilities.tools.listChanged` set to `true` and records the session as
  stateless along with its full initial advertised `supportedVersions` set and
  effective capabilities

#### Scenario: Stateless replacement omitting an initially advertised version rejected despite probe preference match
- **WHEN** a client sends `server/discover` with preferred version
  `_meta["io.modelcontextprotocol/protocolVersion"] = "2026-07-28"`, the
  initial child advertises `supportedVersions: ["2026-07-28", "2026-03-01"]`
  (allowing the client to choose either version post-discovery), and on
  restart the replacement advertises only `supportedVersions: ["2026-07-28"]`
- **THEN** the proxy rejects promotion because the replacement omits the
  initially advertised version `"2026-03-01"`, tears down the incompatible
  replacement, and returns `isError: true` naming the missing version

#### Scenario: Legacy child returns `-32601` to `server/discover`
- **WHEN** a client sends `server/discover` in `auto` mode and the child
  replies with JSON-RPC error `-32601`
- **THEN** the proxy relays the `-32601` response so the client can fall back
  to `initialize`

#### Scenario: Legacy `rmcp` 1.x child crashes on `server/discover`
- **WHEN** a client sends `server/discover` in `auto` mode and the child exits
  immediately without replying
- **THEN** the proxy stays alive, transparently respawns a clean child, and
  sends JSON-RPC error `-32601` (`Method not found`) with the request's `id` so
  the client falls back cleanly to `initialize`

#### Scenario: Reject mode short-circuits `server/discover`
- **WHEN** `--discover-mode reject` is configured and a client sends
  `server/discover`
- **THEN** the proxy responds immediately with JSON-RPC error `-32601` without
  writing the probe to the child

### Requirement: Legacy `initialize` Handshake Caching, Replay, and Compatibility
The proxy SHALL forward an upstream client's `initialize` request verbatim,
cache its `params`, negotiated `protocolVersion`, and effective advertised
capabilities, augment the child's `InitializeResult` so
`capabilities.tools.listChanged` is `true` while preserving `serverInfo` and
all other child capabilities unchanged, and cache any subsequent
`notifications/initialized` notification. Because MCP does not renegotiate
protocol version or top-level capabilities mid-session (`list_changed`
notifications refresh item lists only), upon child restart in a stateful
session the proxy MUST replay the cached `initialize` request under
`--startup-timeout-ms`, MUST verify that the replacement child's
`protocolVersion` equals the negotiated `protocolVersion` AND that its
effective capabilities retain every top-level capability key and enabled
boolean sub-flag previously advertised to the upstream client (failing
promotion without silent translation on mismatch or dropped capability), and
MUST replay the cached `notifications/initialized` notification before
promoting the replacement generation.

#### Scenario: Initialize augments `tools.listChanged` and preserves identity
- **WHEN** an `initialize`-first client sends `initialize` and the child
  responds with `serverInfo: { name: "demo", version: "0.2.0" }` and
  `capabilities: { resources: { subscribe: true } }`
- **THEN** the proxy returns `serverInfo` unchanged and `capabilities`
  preserving `resources.subscribe: true` while adding `tools.listChanged: true`

#### Scenario: Restart replays upstream client's exact handshake
- **WHEN** a stateful session restarts its child server and the replacement
  negotiates the same `protocolVersion` and retains all previously advertised
  capabilities
- **THEN** the proxy sends the cached `initialize` params (with an internal
  disjoint request ID), verifies version and capability compatibility, and
  sends the cached `notifications/initialized` notification before completing
  the restart

#### Scenario: Replacement negotiating incompatible protocolVersion rejected
- **WHEN** a stateful session restarts its child server and the replacement
  responds to replayed `initialize` with a different `protocolVersion`
- **THEN** the proxy rejects promotion, tears down the incompatible
  replacement, and returns `isError: true` naming the negotiated vs
  replacement protocol versions

#### Scenario: Replacement dropping previously advertised capability rejected
- **WHEN** a session previously advertised `resources: { subscribe: true }`
  and a replacement child (stateful or stateless) drops `resources` or sets
  `resources.subscribe` to `false`
- **THEN** the proxy rejects promotion, tears down the incompatible
  replacement, and returns `isError: true` naming the dropped or downgraded
  capability

### Requirement: Disjoint Internal Request IDs, Resource Bounds, and Buffered Drain
The proxy MUST assign disjoint internal request IDs to all proxy-originated
JSON-RPC requests sent to the child (such as handshake replay, `server/discover`
re-probe, and internal `tools/list` queries) so they never collide with
in-flight client request IDs, and their responses MUST be consumed internally
without leaking to upstream `stdout`. All I/O and state buffers MUST enforce
explicit bounds: `16 MiB` maximum JSON-RPC frame size, `256`-frame bounded
inbound/outbound queues, `1024` maximum concurrent in-flight client requests
(rejecting excess requests immediately with JSON-RPC `-32000`), and bounded
drain on shutdown (`--shutdown-timeout-ms`, exiting `124` if a stalled client
or broken `stdout` prevents draining). When a child exits with complete
JSON-RPC lines still buffered on child `stdout`, the proxy MUST drain and
deliver those buffered replies before synthesizing `-32000` errors for any
remaining unanswered in-flight requests.

#### Scenario: Internal request response never leaks to client
- **WHEN** the proxy issues an internal `tools/list` request during restart
- **THEN** the child's response to that internal ID is consumed by the proxy
  and never emitted to upstream `stdout`

#### Scenario: Oversized child frame tears down child cleanly without OOM
- **WHEN** the child writes a line exceeding `16 MiB` to its `stdout`
- **THEN** the proxy tears down the child process group, synthesizes `-32000`
  errors for pending client requests, and transitions child state to `Stopped`

#### Scenario: Excess in-flight client requests rejected cleanly
- **WHEN** `1024` client requests are already pending and another client
  request arrives
- **THEN** the proxy immediately returns JSON-RPC error `-32000` for the
  excess request without unboundedly growing in-flight state

#### Scenario: Buffered complete reply delivered before child-exit error synthesis
- **WHEN** the child writes a complete JSON-RPC response for request `id=1`
  and immediately exits while request `id=2` remains unanswered
- **THEN** the proxy delivers the complete response for `id=1` to upstream
  `stdout` and synthesizes a JSON-RPC `-32000` error only for `id=2`
