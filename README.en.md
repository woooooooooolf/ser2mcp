# ser2mcp

[![CI](https://github.com/woooooooooolf/ser2mcp/actions/workflows/ci.yml/badge.svg)](https://github.com/woooooooooolf/ser2mcp/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/woooooooooolf/ser2mcp?sort=semver)](https://github.com/woooooooooolf/ser2mcp/releases)
[![License: MIT OR Apache-2.0](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg)](LICENSE-MIT)

**English** | [简体中文](README.md)

ser2mcp is a local MCP server for UART serial ports. AI clients can use it over stdio to capture boot logs, exchange commands with embedded devices and send files. The client handles device-specific protocols.

## Core capabilities

- Use multiple ports independently. One port can wait for a device to boot while another exchanges data.
- Send and receive UTF-8 text or hexadecimal bytes. Wait for a specific response and optionally reply as soon as it arrives.
- Capture output in the background. Read long logs one page at a time and retrieve missing pages from the latest snapshot without resending a command.
- Stream files by path without including their contents in a prompt. Estimate transfer time, track progress and cancel transfers.

## Install and connect

[Releases](https://github.com/woooooooooolf/ser2mcp/releases/latest) include prebuilt packages and SHA-256 checksums for Windows x64, Linux x64 and macOS ARM64. No Rust installation is required. Choose one of the following options.

### DeepSeek Harness (DSH)

#### Copy an installation prompt to your DSH Agent (recommended)

<details>
<summary>Install from GitHub Releases</summary>

<!-- dsh-install-release -->
```text
Install ser2mcp in this DSH profile.
Check all list_bundles pages in plugin_manager, mcp__ser2mcp__* tools, server settings (including disabled entries)
and user and workspace skills. Stop and report conflicts, unknown sources or unavailable checks.
Request per-action approval. Do not delete, overwrite or bypass checks.

Get the latest stable archive for the DSH host OS and CPU and its .sha256 only from
https://github.com/woooooooooolf/ser2mcp/releases. Stop on filename or SHA-256 mismatch or an existing destination.
Extract to a new permanent versioned directory. Avoid temporary paths and directories writable by untrusted users. Keep it in place.
Check package.json for dsh-ser2mcp, the release version, platform and engines.dsh. Verify cordis.patch.yml,
the executable and both skills. If any check fails or no compatible package exists, stop and report. No substitutes.

Use plugin_manager with action=install_bundle, the absolute directory path as target and enabled=true.
No separate MCP registration or skill copies. Check application and any nextStep.
On restart-required, report the pending restart and stop. I’ll verify separately after restarting DSH.
Stop and report other failures.

Once active, verify one ser2mcp server with 14 tools and bundled skills ser2mcp-usage and ser2mcp-file-transfer.
Call only mcp__ser2mcp__uart_available with {"port":"SER2MCP_TEST_UNOPENED"} on this server.
Expect ok=true and result.open=false. Do not operate real ports. Report version, path, results and unverified items.
```

</details>

<details>
<summary>Install from a local directory</summary>

Replace `<absolute path>` with the path to the verified, extracted directory containing `package.json` and `cordis.patch.yml`.

<!-- dsh-install-local -->
```text
Install ser2mcp in this DSH profile only from my verified directory "<absolute path>". No downloads.
Check all list_bundles pages in plugin_manager, mcp__ser2mcp__* tools, server settings (including disabled entries)
and user and workspace skills. Stop and report conflicts, unknown sources or unavailable checks.
Request per-action approval. Do not delete, overwrite or bypass checks.

Stop if the directory is temporary or writable by untrusted users. Keep it in place after installation.
Verify package.json names dsh-ser2mcp. Check OS and CPU compatibility, engines.dsh,
cordis.patch.yml, native executable and both skills. Stop and report failed checks.
If this directory's bundle is active without conflicts, skip to verification.

Use plugin_manager with action=install_bundle, the absolute directory path as target and enabled=true.
No separate MCP registration or skill copies. Check application and any nextStep.
On restart-required, report the pending restart and stop. I’ll verify separately after restarting DSH.
Stop and report other failures.

Once active, verify one ser2mcp server with 14 tools and bundled skills ser2mcp-usage and ser2mcp-file-transfer.
Call only mcp__ser2mcp__uart_available with {"port":"SER2MCP_TEST_UNOPENED"} on this server.
Expect ok=true and result.open=false. Do not operate real ports. Report version, path, results and unverified items.
```

</details>

#### Manual installation (alternative)

Verify and extract the package. In **Plugins → Add plugin**, enter the absolute path to the bundle directory, then install and enable `dsh-ser2mcp`. Keep the directory in place. See the [DSH integration guide](docs/DSH_INTEGRATION.md).

### ZCode

Go to **Settings → Plugins → Create → Add Marketplace**, enter `https://github.com/woooooooooolf/ser2mcp`, then install and enable `ser2mcp`.

### Generic stdio setup

Verify and extract the package. Configure your MCP client to run the executable by its absolute path with no arguments. This example uses `mcpServers`.

```json
{
  "mcpServers": {
    "ser2mcp": { "command": "/absolute/path/to/ser2mcp", "args": [] }
  }
}
```

An example Windows path in JSON is `"C:\\tools\\ser2mcp.exe"`.

## Usage

List ports with `uart_list_ports`. To capture a boot log, substitute your port name (such as `/dev/ttyUSB0`) and serial settings in the example below.

> Open COM3 at 115200 baud, 8N1. Capture the boot log until `login:` appears or 10 seconds elapse. Return the log and close the port. Do not send any data.

DSH and ZCode load the [serial I/O](skills/ser2mcp-usage/SKILL.md) and [file transfer](skills/ser2mcp-file-transfer/SKILL.md) skills automatically. Other compatible clients can load them from `skills/`.

## MCP tools

| Tool | Purpose |
|---|---|
| `uart_list_ports` | List serial ports and USB device information |
| `uart_open`, `uart_configure`, `uart_close` | Open, reconfigure and close a port |
| `uart_read`, `uart_write` | Read or write data |
| `uart_exchange` | Send a command and read the response |
| `uart_expect`, `uart_expect_send` | Wait for specific output and optionally reply on a match |
| `uart_available`, `uart_clear` | Check port status and transfer progress, or clear the receive buffer and snapshot |
| `uart_send_estimate`, `uart_send_file`, `uart_send_cancel` | Estimate transfer size and duration, send a file or cancel a transfer |

See the [MCP contract](docs/MCP_CONTRACT.md) for parameters, return values and error codes for all 14 tools.

## Uninstall

Finish active transfers and close the ports before removing the server.

- In **DSH**, disable and remove the entire `dsh-ser2mcp` bundle.
- In **ZCode**, uninstall `ser2mcp` from the plugin manager.
- For **stdio**, remove the `ser2mcp` entry from the client configuration.

Delete the extracted directory and any manually installed skills once no other client uses them.

## Build and test

- Building from source requires Rust 1.88+ and Cargo. See [Cargo.toml](https://github.com/woooooooooolf/ser2mcp/blob/main/Cargo.toml) for dependencies.
- Linux requires the libudev development package. On Debian or Ubuntu, run `sudo apt-get install -y libudev-dev`.
- The Python tests require Python 3.8+ and use only the standard library.

Run these commands from the repository root. On Windows, replace `python3` with `python`.

```bash
cargo build --locked --release
cargo test --locked --all-features
cargo test --locked --all-features --example latency_probe
python3 -B -m unittest discover -s scripts -v
```

The executable is in `target/release/`. See [CONTRIBUTING.md](https://github.com/woooooooooolf/ser2mcp/blob/main/CONTRIBUTING.md) for additional checks.

## Security

The server uses local stdio and does not listen on a network port. Clients can read and write serial ports and send any regular file the server process can read. Limit the process's permissions and confirm the destination device and file path before sending. See [SECURITY.md](SECURITY.md).

## License

Licensed under [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), at your option.
