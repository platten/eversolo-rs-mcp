# HTTP transport and portable builds

## Streamable HTTP mode

Stdio is the default transport. HTTP is opt-in with `--http` and serves the
same tools over Streamable HTTP on loopback only:

```sh
EVERSOLO_HTTP_TOKEN=$(openssl rand -hex 16) \
EVERSOLO_HTTP_PORT=8420 \
  eversolo-rs-mcp ~/path/to/devices.json --http
```

| Setting | Env var | Rule |
| --- | --- | --- |
| Bearer token | `EVERSOLO_HTTP_TOKEN` | Required; at least 16 characters. Checked on every request, constant time. |
| Listen port | `EVERSOLO_HTTP_PORT` | Optional; default `8420`. `0` picks an ephemeral port. Always bound to `127.0.0.1`. |

Both transports share one runtime setting: `EVERSOLO_DATA_DIR` names the
private root for DSP snapshots (one subdirectory per device). Default: a
per-process directory in the system temp dir, so snapshots do not survive a
restart unless a directory is configured.

Startup prints `listening on http://127.0.0.1:<port>/mcp` on stderr; the MCP
endpoint is that URL with path `/mcp`.

Security model, in order of enforcement:

1. **Loopback bind.** No public or direct LAN listener. Remote clients tunnel:
   `ssh -L 8420:127.0.0.1:8420 <host>`, then use `http://127.0.0.1:8420/mcp`.
2. **Bearer token.** `Authorization: Bearer <token>` on every request, before
   any MCP handling; otherwise `401` with `WWW-Authenticate: Bearer`.
3. **Exact Host/Origin allowlist.** `Host` must be `localhost`, `127.0.0.1`
   or `[::1]` **on the bound port** — no wildcard ports, so a second local
   service on another port cannot ride the tunnel. Any present `Origin` must
   match the same exact authority (RFC 6454); mismatches get `403`.
4. **Bounded bodies.** Request bodies over 1 MiB get `413`.

Wire flow is standard MCP Streamable HTTP: `initialize` returns SSE events
with an `mcp-session-id` response header; send `notifications/initialized`,
then requests with that header. `Accept: application/json, text/event-stream`.

## Portable builds

Four distribution targets:

| Target | Platform |
| --- | --- |
| `aarch64-apple-darwin` | macOS, Apple Silicon |
| `x86_64-apple-darwin` | macOS, Intel |
| `aarch64-unknown-linux-musl` | static Linux, ARM64 |
| `x86_64-unknown-linux-musl` | static Linux, AMD64 |

macOS targets build natively with Cargo. Linux musl targets cross-compile with
[cargo-zigbuild](https://github.com/rust-cross/cargo-zigbuild) using Zig as
the linker — no musl toolchain or Docker needed:

```sh
# One-time setup (the CI pins Zig 0.15.1 with cargo-zigbuild 0.25.0).
cargo install --locked cargo-zigbuild   # or the prebuilt release tarball
# Install Zig 0.15.x from https://ziglang.org and keep it on PATH.

rustup target add x86_64-unknown-linux-musl
rustup target add aarch64-unknown-linux-musl

cargo zigbuild --release --locked --target x86_64-unknown-linux-musl
cargo zigbuild --release --locked --target aarch64-unknown-linux-musl
```

musl binaries are fully static; verify with
`file target/<target>/release/eversolo-rs-mcp` ("statically linked") and
checksum for release:

```sh
( cd target/x86_64-unknown-linux-musl/release && sha256sum eversolo-rs-mcp )
```

`.github/workflows/ci.yml` runs the checks job (fmt, clippy `-D warnings`,
tests, release build), then builds all four targets, verifies static linkage
on Linux, smoke-runs each release artifact (native, or `qemu-aarch64` for the
ARM64 Linux target; the x86_64 macOS binary runs under Rosetta on the ARM
runner), and uploads every binary with its SHA-256 checksum.
