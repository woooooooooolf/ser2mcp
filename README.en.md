# ser2mcp

[![CI](https://github.com/woooooooooolf/ser2mcp/actions/workflows/ci.yml/badge.svg)](https://github.com/woooooooooolf/ser2mcp/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/woooooooooolf/ser2mcp?sort=semver)](https://github.com/woooooooooolf/ser2mcp/releases)
[![License: MIT OR Apache-2.0](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg)](LICENSE-MIT)

**English** | [简体中文](README.md)

ser2mcp is a local UART serial-port MCP server. It exposes port discovery, configuration, I/O, output matching, and file sending as standard MCP tools for AI clients that support stdio MCP servers.

**Keep the program and SKILLs together.** For a release, use the executable and both skills from one platform archive. For development, build the program and use `skills/` from the same checkout. If `bin/` still contains V1.0.2, keep it separate from the newer skills.

Development and release builds may report the same version. For this build, check `tools/list` for `outputSchema.title` equal to `Ser2McpResponseV1` and a required, nullable `device_error` field in the error object. Earlier development builds may share only the title. See the [MCP contract](docs/MCP_CONTRACT.md).

Prebuilt packages target Windows x64, Linux x64 and macOS ARM64. Build from source for other architectures.

## Core Capabilities

- 14 `uart_*` tools for concurrent operation on independent ports, runtime reconfiguration, write-and-read exchanges, and pattern-based timing workflows
- Continuous background reading, ring overflow counters, one replayable receive snapshot per open port and access to buffered data after a disconnect
- Hex, UTF-8 text, and receive-only text-escaped modes for binary protocols and terminal logs
- One-call local-file streaming through `uart_send_file`, with continuous base64, progress, estimation, and cancellation
- One executable per platform for Windows, Linux, and macOS; no Rust runtime installation required

## Install and Connect

### DeepSeek Harness (DSH) directory installation

#### Copy this prompt to your DSH Agent (recommended)

Copy the prompt below to install from a stable release. **The official V1.0.2 archives have no DSH bundle.** For a verified local build, expand “Install from a local directory” below and copy only that prompt.

If you already have a ser2mcp bundle, a server named `ser2mcp` or manually installed ser2mcp skills, read the [migration guide](docs/DSH_INTEGRATION.md#迁移和升级) first. To check an existing installation, use the [verification prompt](docs/DSH_INTEGRATION.md#3-验收与使用).

<!-- dsh-install-release -->
```text
Install ser2mcp in the current DSH profile.
First check for an older bundle, a server named ser2mcp and duplicate skills.
Stop and explain if you find a conflict, cannot verify a requirement or lack access to plugin_manager.
Request approval only for the current action. Do not remove old settings, overwrite files or bypass compatibility checks.

Use only the latest stable platform archive for the DSH host OS and CPU from
https://github.com/woooooooooolf/ser2mcp/releases and its matching .sha256 file.
Verify the archive filename and SHA-256 digest. Stop if verification fails or the destination exists.
Extract to a new, permanent versioned directory.
Check that package.json names dsh-ser2mcp and matches the release version.
Verify platform compatibility and check engines.dsh against the installed DSH version.
Check for cordis.patch.yml, the native executable and both skills under skills/ in the same directory.
If no compatible package exists or a check fails, stop and report it. Do not build a substitute or register MCP manually.

Use plugin_manager with action install_bundle, the directory's absolute path as target and enabled set to true.
Do not separately register MCP or copy skills. Check application and any nextStep.
If DSH needs a restart, tell me and wait for it. If the change did not take effect for another reason, stop and report it.
Once active, verify exactly one ser2mcp server with 14 tools.
Check that both ser2mcp-usage and ser2mcp-file-transfer come from this bundle.
For the serial service, call only mcp__ser2mcp__uart_available with {"port":"SER2MCP_TEST_UNOPENED"}.
Expect ok=true and result.open=false. Do not operate real ports. Report the version, path, results and any unverified items.
```

<details>
<summary>Install from a local directory (already verified and extracted to a permanent location)</summary>

Replace `<absolute path>` with the absolute path to the directory containing `package.json` and `cordis.patch.yml`.

<!-- dsh-install-local -->
```text
Install ser2mcp in the current DSH profile only from my verified local directory "<absolute path>". Do not download another version.
First check for an older bundle, a duplicate ser2mcp service or duplicate skills.
Check that package.json names dsh-ser2mcp, the platform matches and engines.dsh accepts the host version.
Confirm that the directory contains cordis.patch.yml, the native executable and both skills.
Stop if there is a conflict, anything is uncertain or plugin_manager is unavailable. Do not overwrite, delete or bypass checks.
Request approval only for the current action.
If the bundle from this directory is already active with no conflicts, skip to verification.
For a new install, use plugin_manager with action install_bundle, the absolute path as target and enabled set to true.
Do not separately register MCP or copy skills. Check application and any nextStep.
If DSH needs a restart, tell me and wait for it. If the change did not take effect for another reason, stop and report it.
Once active, verify exactly one ser2mcp server with 14 tools.
Check that both ser2mcp-usage and ser2mcp-file-transfer come from this bundle.
For the serial service, call only mcp__ser2mcp__uart_available with {"port":"SER2MCP_TEST_UNOPENED"}.
Expect ok=true and result.open=false. Do not operate real ports. Report the version, directory, results and any unverified items.
```

</details>

#### Manual installation (alternative)

1. Check for conflicts, verify and extract the package using the [DSH guide](docs/DSH_INTEGRATION.md). Keep the directory containing `package.json`, `cordis.patch.yml`, the native executable and `skills/` in place.
2. In **Plugins**, click **Add plugin** or use its arrow to choose **Install a third-party plugin**. Enter the absolute directory path, confirm `dsh-ser2mcp` and enable the whole bundle.
3. Restart if prompted, then [verify the installation](docs/DSH_INTEGRATION.md#3-验收与使用). Keep the extracted directory. Do not register an extra server or copy skills separately.

### Generic stdio setup

Download the prebuilt program for your platform from [Releases](https://github.com/woooooooooolf/ser2mcp/releases). Skip this section if the DSH bundle already provides the same server.

**Optional source build**

Use Rust 1.88 or later. The commands below build a standalone stdio server. To build an installable DSH directory package, follow the DSH instructions in `CONTRIBUTING.md` in the source checkout.

```bash
git clone https://github.com/woooooooooolf/ser2mcp.git
cd ser2mcp

# Debian/Ubuntu build dependency; skip on Windows/macOS
sudo apt-get install -y libudev-dev

cargo build --locked --release
target/release/ser2mcp --list-ports
```

Running `ser2mcp` without arguments starts the MCP stdio server. Generic client configuration:

```json
{
  "mcpServers": {
    "ser2mcp": {
      "command": "/absolute/path/to/ser2mcp",
      "args": []
    }
  }
}
```

Windows path example: `"command": "C:\\tools\\ser2mcp.exe"`. Logs go to stderr; set `RUST_LOG` to adjust the level (default: `info`).

### ZCode Plugin Marketplace Install

**Check the revision before installing.** For both online and offline installations, use a revision with [synchronized binaries and SKILLs](https://github.com/woooooooooolf/ser2mcp/blob/main/docs/RELEASE.md). Until synchronization is complete, use the stdio configuration above.

The root `marketplace.json` exposes this repository as a ZCode plugin marketplace, with the plugin manifest at `.zcode-plugin/plugin.json`. In ZCode, open **Settings → Plugins**, choose **Create → Add Marketplace**, enter the full repository URL `https://github.com/woooooooooolf/ser2mcp`, then install and enable `ser2mcp`.

Installation loads all `uart_*` MCP tools and both repository SKILLs. Verify with `uart_list_ports`; an empty `result.ports` array (`ports` on V1.0.2) is valid when no ports are enumerable. For offline installation, add a verified, synchronized plugin directory as a local marketplace source.

The ZCode manifest sets `timeoutMs=90000`. If the host applies this to a single call, 1 MiB at 115200 baud, 8N1, with zero inter-chunk delay will exceed that budget. Raw data takes about 91 seconds and Base64 about 123 seconds. Use `uart_send_estimate`, allow a margin and verify timeout behavior in your host.

## Tools

| Tool | Purpose |
|---|---|
| `uart_list_ports` | List port names, types, and USB descriptions |
| `uart_open` / `uart_configure` / `uart_close` | Open, reconfigure, and close a port |
| `uart_write` | Send data without waiting for a reply |
| `uart_read` | Wait for input, continue to the next page or replay by snapshot ID and byte offset |
| `uart_exchange` | Write a short command and wait for idle in one exclusive operation on the selected port |
| `uart_expect` | Optionally send data, then wait for an output pattern |
| `uart_expect_send` | Send a reply immediately after a pattern matches |
| `uart_available` / `uart_clear` | Inspect port, snapshot, overflow and send state, or discard buffered data and the snapshot |
| `uart_send_estimate` | Estimate file-send bytes and duration without opening a port |
| `uart_send_file` / `uart_send_cancel` | Stream a local file in one blocking call; request cancellation of an active transfer |

Every tool except `uart_list_ports` and `uart_send_estimate` requires `port`. The port name (for example, `COM3` or `/dev/ttyUSB0`) is the handle.

## Concurrent ports

While `COM3` waits for a boot marker or sends a file, `COM4` can exchange data, change settings and close independently. The host must support concurrent calls to the same server instance. Build from the current source or check that the `instructions` returned by `initialize` explicitly describe independent ports. `Ser2McpResponseV1` identifies the response structure only. Avoid using different names for the same physical port.

| Operation | Behavior on the selected session |
|---|---|
| Read and replay, write, exchange, expect and automatic reply, configure, send file | Each takes an exclusive turn in queue order. Other ordinary I/O cannot run between the write and read of an exchange or between file chunks |
| `uart_available`, `uart_clear`, `uart_send_cancel` | These bypass the queue. Clearing discards the snapshot and live unread data. Send cancellation targets only the currently active file |
| `uart_close` | Interrupts waiters and requests cancellation of the active file, then waits for in-flight driver calls and the reader thread to finish. Reopening the same name during cleanup returns `port_closing` |

Each open creates a new queue. Request IDs, submission order and response order cannot establish the actual order of entry. For dependent actions, wait for and verify the previous result before continuing. The receive timeout (`timeout_ms`) starts after queueing and any initial write. Budget for queueing, driver calls and response delivery in the host timeout. Ports still share process resources and the stdio transport, so there is no hard real-time guarantee.

## MCP contract

All 14 tools publish an `inputSchema`, an `outputSchema` and operation hints. Handle JSON-RPC protocol errors first, then inspect `structuredContent` on the MCP result. See the [contract reference and error codes](docs/MCP_CONTRACT.md).

| Tool response | Payload | What to check |
|---|---|---|
| `isError=false`, `ok=true` | `result` | Inspect `reason`, `matched`, `read_error` and actual progress |
| `isError=true`, `ok=false` | `error` | Use `code` for the cause, `stage` for the operation and `field` for the argument |

For example, `uart_list_ports` can return `{"ok":true,"result":{"ports":[]}}`. Result fields below are relative to `result`. Failure fields are relative to `error`. Unknown tools and malformed protocol requests still use JSON-RPC errors.

Use exact, lowercase enum values. Omit unused arguments. Unknown fields and explicit `null` are rejected. Supply at least one setting to `uart_configure`. Hex groups must contain complete bytes, so `0x1 0x2` is invalid. For snapshot reads use `port`, `snapshot_id` and `offset`, optionally with `limit_bytes` and `read_mode`.

## AI Usage Guides

The repository includes two portable Agent Skills:

- [`ser2mcp-usage`](skills/ser2mcp-usage/SKILL.md): complete interactive-tool parameters, selection, encoding, completion detection, buffering, and recovery
- [`ser2mcp-file-transfer`](skills/ser2mcp-file-transfer/SKILL.md): complete file-tool parameters, authorization, estimation, peer setup, EOF, cancellation, and end-to-end reconciliation

Both the DSH bundle and the ZCode plugin load these two SKILLs. Claude Code, Codex, and other agents can mount `skills/` into their respective skill directories.

Important semantic boundaries:

- `max_bytes` triggers capture for `uart_read` and `uart_exchange`. `limit_bytes` caps the raw bytes returned per page. Continue with `uart_read`.
- Open, configure and status results include `input_discarded` and `discard_error`. A failed attempt to clear driver input leaves the session open. Check for stale prompts before enabling automatic replies.
- Each stdio JSON request is limited to 16 MiB including the line ending. Tool arguments accept exact integers in the declared range, including `1.0`, `1e2` and full unsigned 64-bit values. Preserve precision in the client before transmission.
- `read_timeout_ms` controls driver timeouts. On Windows, open and configure use this value for the write timeout constant and cap the read fallback at 100 ms. Zero selects immediate reads and disables the total write timeout. Use `timeout_ms` on read or expect tools to control how long to wait for a reply.
- `reason="idle"` only means that the byte stream became quiet; it does not mean that a command completed. Use `uart_expect` when a prompt or end marker is available.
- `uart_exchange` returns pre-existing buffered data, but idle or byte-threshold completion is not allowed until at least one new ingress batch is observed after the current write.
- `new_data_observed` from `uart_read` / `uart_exchange` reports whether new ingress was observed after the call began; `pending` reports unread buffered data in the return-time snapshot. `pending=false` does not prove that the device will not produce later output or that the command completed.
- Both `timeout` and `device_error` can return either zero bytes or partial output from `uart_read` and `uart_exchange`.
- `matched=true` only proves that the pattern matched within the selected scope under raw-byte or ANSI-ignoring semantics; it does not prove transaction success. Use prompts/output markers for terminals, status codes or transaction IDs for AT/no-echo MCUs, and frame fields plus validation for binary protocols.
- `uart_expect.match_scope="buffer"` (the default) includes historical unread data. With `"new"`, the server records a byte position when the request gets its turn on this session, before the optional write. Only later bytes can start a match. On terminals with input echo, disable echo or use an output marker whose complete pattern does not occur contiguously in the command text.
- Patterns match raw bytes by default. On colorized terminals, explicitly set `ignore_ansi=true` to skip common CSI, OSC, and related ANSI control sequences while matching. This option does not modify the raw buffer or returned data; do not enable it for binary protocols.
- Both expect tools carry search progress across fragments within a single call. Use one wait for a marker. Clearing, consumption and overflow change the retained range and may require rescanning. Check `overflow_delta` and `overflow_total` for lost data.
- With `timeout_ms=0` both expect tools check only bytes already present at the start of the probe and still retained. For positive timeouts the server uses observation time. A match first observed after the deadline will not trigger a reply. If writing a reply fails after a match, check the reported consumption, write progress, and device state before retrying.
- `uart_expect_send.newline` applies to `reply`. For a terminal reply, use `reply_mode="text"` with `newline="crlf"` instead of embedding the line ending in the reply text.
- By default `uart_expect` captures through the end of a match. The marker can appear on a later page. Bytes after it stay in the live buffer.
- Tools with arguments reject unknown fields instead of silently ignoring them. `buffer_size` can only be set by `uart_open`; close and reopen the port to change it.
- Multiple COM entries with the same USB serial may be separate UART instances exposed by one chip. Do not merge them by serial alone; confirm each port name and function.
- Pending requests cannot carry over to a reopened port. After `uart_close` returns `closed=true`, explicitly call `uart_open` to use the port again.
- `overflow_delta > 0` means that ring-buffer data was overwritten, so the current read has a gap.
- The overflow fields from `uart_send_file` are return-time snapshots. Check the latest `overflow_total` with `uart_available` or `uart_read` afterward; zero is not final proof that no overflow occurred.
- `uart_send_file` returns synchronously. The `max_duration_ms` budget starts with the active transfer and is checked before every write, even within a chunk. Driver submissions target the smaller of 25 ms of wire time and the remaining budget, with a minimum of one byte. Expiry stops further writes and returns `reason="duration_limit"` with progress. A single byte or a blocking read, write or flush may take the call past its deadline.
- `gap_ms` applies only between nonempty output chunks. The 8N1 estimate is `est_time_ms = floor(est_sent_bytes × 10000 / baudrate) + max(est_chunks - 1, 0) × gap_ms`. The final Base64 newline may be a separate chunk. Internal driver submissions add no extra chunks or gaps.
- Before sending a file, have the peer emit a distinct readiness marker after opening the destination and applying its tty mode, immediately before entering the receiver; wait for it with `uart_expect`. Do not stream immediately after the receiver command's `uart_write` returns.
- For file transfers, `sent_bytes` counts bytes accepted by the driver. `chunks` counts fully written chunks with a successful flush. On error, check progress with `uart_available` and reconcile with the peer before retrying.
- After the final flush and source length and EOF checks succeed, the result is `completed` unless a reader failure is detected. A late cancellation or deadline cannot undo completion. A cancellation acknowledgement alone cannot confirm that a transfer stopped. Verify peer byte counts and a hash of the decoded content.
- For large output or file reconciliation, have the peer return only `wc -c` plus `sha256sum` (or `md5sum` when unavailable); do not pull the complete content into the agent context.

## Paging, recovery and disconnections

`uart_read`, `uart_exchange`, `uart_expect` and `uart_expect_send` accept `limit_bytes`, from 1 to 1048576 with a default of 8192. A read captures the full batch once a completion condition fires. An expect captures through the marker unless `consume=false`. Sizes and offsets count raw bytes.

For example, an exchange that receives 12000 bytes returns `offset=0`, `bytes=8192` and a `snapshot` object on its first page. If its ID is `123-4`, use these `uart_read` arguments to retrieve the last 3808 bytes in the same process and port session.

```json
{"port":"COM3","snapshot_id":"123-4","offset":8192,"read_mode":"hex"}
```

- A plain `uart_read` with just `port` serves pending pages first, with `reason="page"` while connected or `reason="device_error"` after a disconnect. Use offsets and byte counts in either case. Retrieving pages does not touch the device or resend commands. A new exchange or expect with pages still outstanding returns `code="snapshot_pending"` before writing.
- Only the latest nonempty capture is retained per port, including single-page results and final pages. For recovery, record `uart_available.snapshot.id` before issuing a command. After losing a response, check that the ID changed and verify `source` and `total_bytes`. An unmatched wait, an empty timeout or `consume=false` retains the old ID. A snapshot alone cannot confirm matching or write progress. Start at the first byte missing locally. Advance by `offset + bytes` until `total_bytes`. The server's `next_offset` tracks the longest contiguous prefix it has returned. You cannot skip undelivered bytes. Stale IDs or invalid offsets return `code="invalid_snapshot"` without falling back to live data.
- `buffered_bytes` combines `snapshot.remaining_bytes` with the live backlog and can exceed `buffer_size`. A fresh capture accounts for its overflow once. Top-level `overflow_delta` is zero on continuation and replay. Snapshot counters preserve the original `overflow_delta` and `overflow_total`, so do not add them across pages.
- `read_mode="text"` may fall back to `mode="hex"` on an individual page, including at split UTF-8 boundaries. Bidirectional controls, zero-width space, word joiner and BOM also trigger a hex fallback. `text-escaped` renders their individual UTF-8 bytes as `\xNN`. For byte-exact recovery, decode each hex page before joining the bytes. Matching uses the full pattern. The `pattern` echo previews up to 256 UTF-8 bytes, with `pattern_truncated` and the decoded `pattern_bytes` count.
- A new nonempty capture, clear, close or process exit invalidates the old ID. `uart_clear` discards the live buffer and snapshot. `cleared` counts unread bytes only. If an automatic reply fails, check the error's `snapshot` to recover the prefix without triggering another reply.

**Drain before closing after a disconnect.** Fatal reader errors wake input and file-gap waits. Inspect `reason="device_error"`, `read_error` and write progress. `open=true` means the session still exists. Known disconnections block new writes and configuration and stop pending automatic replies. Reads and exchanges that already wrote can return final bytes. Use `uart_read` to recover outstanding pages and any needed tail. While `draining=true`, final bytes may still arrive even after an empty read. Once that failed session reports both `draining=false` and `pending=false`, stop polling. Check the connection, close the old session and explicitly reopen.

## Cancellation, sessions, and write progress

- `uart_send_file` binds to a session and opens the source file only when it gets its turn. During file preparation, `send.active=false` and the previous progress remains visible. `max_duration_ms` excludes queueing and opening the file. Estimates and sends share eight concurrent file opens per service instance. Cancellation cannot release a slot until a running system call returns. Pass the estimated `file_size` as `expected_raw_bytes` to detect a length change while waiting.
- Once received, MCP `notifications/cancelled` interrupts that request's queue and input waits, including an automatic reply still waiting for its trigger. `uart_close` also wakes waiters on the target port. Writes already submitted to the driver cannot be undone. Active transfers stop at checkpoints. A client timeout does not guarantee cancellation was delivered. Cancelled calls may have no response. Check device state before retrying.
- Both expect tools reject a pattern outside `1..=min(65536, buffer_size)` decoded bytes before writing anything. With ANSI filtering, the actual stream may need additional room for control sequences.
- Every execution error has `code`, `stage`, `message`, `field`, `written`, `consumed_bytes`, `chunks`, `snapshot` and `device_error`. Optional details are null when unavailable. A `write_failed` or `flush_failed` error also reports an observed reader disconnect in `error.device_error`. For example, `stage="read", written=2` on `uart_exchange` means the driver accepted two bytes before a read failure. Peer delivery remains unknown. Never infer zero progress from a missing result or a validation message.
- For a stable source file, pass `uart_send_estimate.file_size` as `uart_send_file.expected_raw_bytes`, even for base64. A mismatch at open prevents any transmission. The initial raw length bounds the stream. Early EOF or a detected length change is an error. A `prepare` failure leaves the previous progress record intact. Mid-transfer errors report total accepted output in `written` and flushed chunks in `chunks`. Verify a peer hash to catch same-length edits. Plan a receiver timeout and terminal recovery for length-based receivers.

Async Rust applications can use `open_configured`, `available_async`, `clear_async` and `close_cancellable` to keep driver calls, status sampling and cleanup off Tokio workers. `open`, `available` and `clear` remain synchronous.

Rust callers obtain a single-use `PortRequest` with `manager.request(port, cancel)?`, then call its I/O, matching, configuration or transfer methods. Use `page_size(PageSize::try_from(n)?)` for the page size and `read_snapshot(id, offset)` for replay. Pass `Default::default()` when no external cancellation is needed. See [loopback](https://github.com/woooooooooolf/ser2mcp/blob/main/examples/loopback.rs).

## CLI and conditional execution (source checkout only)

Platform archives omit `scripts/mcp_cli.py`. Run the following commands from the matching source checkout.

The helper script runs its action list sequentially. Use a client that can submit concurrent requests to work on several ports in parallel.

For receive actions in `scripts/mcp_cli.py`, enable `"follow_pages": true` on builds advertising `Ser2McpResponseV1`, for example `{"tool":"uart_read","follow_pages":true,"args":{"port":"COM3","limit_bytes":4096}}`. By default only one page is printed. When enabled, the script reads to the end of this snapshot in the same process, prints one JSON line per page and labels continuations `uart_read`. It does not fetch the next live batch. Each request has its own timeout. A tool error or invalid page stops the sequence. The CLI checks the response title, required error fields and integer precision in `args` before executing the plan. The server checks field ranges at each call.

Run `python -B scripts/mcp_cli.py <server-path> '<JSON action array>'`. Place `require` on the action, outside `args`. Both expect tools require `matched=true` by default, and `uart_send_file` requires `reason="completed"`. A failed check returns `error.code="require_failed"`, preserves the first result and any write progress in `error.result`, stops pagination and subsequent actions, and exits with code 1. Ordinary reads still allow timeouts and recovery after disconnects. To explicitly expect a timeout, use `"require":{"reason":"timeout","read_error":null}`.

The example assumes a device that accepts `ARM`, replies with the complete line `\r\nREADY\r\n` and then accepts `GO`. A bare `READY` would also match `NOT_READY` or `ALREADY`. Adapt the port and commands to the actual protocol. The CLI checks tool contracts and result conditions for the whole plan before calling tools. Conditions apply to the first result only and cannot undo writes already submitted, including an automatic reply from `uart_expect_send`.

<!-- cli-guard-example -->
```json
[
  {"tool":"uart_open","args":{"port":"COM3"},"require":{"input_discarded":true,"read_error":null}},
  {"tool":"uart_expect","args":{"port":"COM3","data":"ARM","mode":"text","pattern":"\r\nREADY\r\n","pattern_mode":"text","match_scope":"new","read_mode":"text-escaped","timeout_ms":5000},"follow_pages":true,"require":{"read_error":null,"overflow_delta":0}},
  {"tool":"uart_write","args":{"port":"COM3","mode":"text","data":"GO"}},
  {"tool":"uart_close","args":{"port":"COM3"}}
]
```

## Validation and Development (source checkout only)

The Cargo commands, examples and tests below require `Cargo.toml`, `examples/` and the test files from the source repository.

```bash
cargo fmt --all --check
cargo clippy --locked --all-targets --all-features -- -D warnings
cargo test --locked --all-features
cargo test --locked --all-features --example latency_probe
python3 -B -m unittest discover -s scripts -v
cargo doc --locked --no-deps
```

The Python tests use only the standard library. On Windows, substitute `python` for `python3` if needed.

On Linux, `cargo test` also covers PTY hangups, a 3 MiB exchange over stdio and a software loopback. Build `target/debug/ser2mcp` before running the Python suite to exercise CLI paging and abort behavior over a real PTY. These tests do not access physical devices.

Run `cargo test --release --locked --lib ring::benchmark::fragmented_stream -- --ignored --exact --nocapture --test-threads=1` to measure fragmented matching in memory. See `docs/MATCHING.md` in the source tree for methodology.

`latency_probe` discards pending input and sends Linux shell commands. Only use it on an authorized device. All three modes require an explicit port. Build the service with `cargo build --locked --release` first. The probe prints the selected executable and version, then checks the tool contract and connection state before writing. It stops if the driver cannot confirm that it discarded pending input. Timeouts and echo-only trials count as unsuccessful samples and sampling continues. Overflow, a device error or unread snapshot pages stop further sends. `benchw` checks connection status outside each timed write.

Use a physical TX-RX loopback for hardware validation.

```bash
cargo run --locked --release --example loopback -- --list
cargo run --locked --release --example loopback -- COM3 115200
```

If Linux reports permission denied for `/dev/ttyUSB0`, run `sudo sh scripts/linux-serial-permissions.sh` from the account that needs serial access, then log out and back in. If Windows cannot enumerate a port, check the USB-to-serial driver, such as CH340 or CP210x.

## Security

ser2mcp gives AI clients direct serial I/O and local-file sending capabilities. `uart_send_file` can read any regular file accessible to the ser2mcp process and transmit it over the serial port; the server does not restrict paths to an allowlist. Run ser2mcp with a least-privileged account, connect only trusted devices, and verify that both the file path and destination device are within the user's authorized scope before sending. See [SECURITY.md](SECURITY.md) for details.

## License

MIT OR Apache-2.0 (see [LICENSE-MIT](LICENSE-MIT) and [LICENSE-APACHE](LICENSE-APACHE))
