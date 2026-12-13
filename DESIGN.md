# Eversolo MCP — Design

Canonical design document. User-facing build/install/config lives in
[README.md](README.md); HTTP transport and portable builds in
[docs/http-and-builds.md](docs/http-and-builds.md).

## Intent

One Rust binary for Hermes controlling Eversolo T10 and PLAY on a trusted home
LAN. Stdio alone excludes remote clients; HTTP alone requires a service even for
local use. Both are served over one tool registry and one policy layer; one mode
is selected per process. Default is stdio.

## Boundaries

- **Transports.** Default stdio opens no listener and reserves stdout for MCP
  (logs go to stderr). Explicit Streamable HTTP mode (`--http`) binds loopback
  only, requires a strong locally supplied bearer token on every request, and
  validates Host and any Origin against exact allowlists. Remote clients tunnel
  over SSH. No public hosting, no direct LAN listener.
- **Devices.** Named, locally configured LAN devices with fixed addresses,
  optional wake settings and independent safety limits. Tools require explicit
  device selection and never accept tool-supplied URLs, raw paths or
  destinations. Redirects and proxies are disabled; device HTTP is plaintext and
  metadata is untrusted. Private bounded audit logs keep no secrets or raw media.

## Scope

Match [linyunchieh/eversolo-mcp](https://github.com/linyunchieh/eversolo-mcp)
tool names and behavior where safe; document differences. The reference tested a
DMP-A6 Gen 2, not these models. Capabilities are tracked verified / unknown /
unsupported by model and firmware; unknown writes are rejected.

- Reads: list devices, status, firmware, audio format, named allowlisted queries.
- Controls: play, pause, next, previous, seek, volume (absolute/relative), mute,
  unmute, input/output switching.
- Display: screen, brightness, knob light, display styles.
- Power: distinct standby, Wake-on-LAN, shutdown, reboot. Never substitute
  shutdown or screen-off for standby; a sent wake does not mean online.
- DSP: status, switches, presets, PEQ, GEQ, filters, loudness, delay, balance,
  preview, apply, snapshots, rollback.

Excluded: destructive maintenance, arbitrary endpoint access, room correction,
FIR imports.

## Safety and recovery

- One controlling instance per device; each device's read-check-write sequences
  serialize under one shared per-device lock.
- Request/response sizes and deadlines are bounded (4 s, 1 MiB, enforced while
  streaming). Retry only safe reads. Reconcile uncertain writes without replaying
  them. Distinguish policy denial, unsupported capability, offline, stale state
  and unverified results.
- Local volume ceilings, upward step limits and the DSP boost cap (3 dB default,
  `dsp.max_boost_db`) have no agent override. Indirect gain changes (unmute,
  routing, presets, rollback) are checked too; denied when safety cannot be
  established. External controllers remain outside these guarantees.
- Disruptive power (standby, shutdown, reboot) requires fresh single-use owner
  approval through a channel outside agent control; until that exists they stay
  denied even with local opt-in.
- DSP previews bind to device, state, diff and expiry; stale plans are rejected.
  Before a write persists, a private bounded snapshot is taken or the write
  aborts. Verify by readback, report partial failures, restore only compatible
  snapshots under the same policy.
- Writes fail closed: the effective write set is the configured `allow` allowlist
  intersected with per-command hardware-verification records pinned to the exact
  model+firmware. Missing pins, a mismatch or absent records verify nothing and
  every write fails closed before any I/O. Wake is exempt — a sleeping device
  answers nothing, so its configured MAC is the evidence.

## Architecture

Single Rust binary, edition 2024. `src/lib.rs` re-exports the `dsp` and
`snapshots` modules (gateway-trait based, per device); `src/main.rs` wires
config → devices → tools → transport. Both transports share one tool registry
and policy layer.

| Module | Responsibility |
| --- | --- |
| `config.rs` | Strict flat device config (unknown fields fail closed); identity pins, allowlist, verification records, volume/DSP limits. Effective write set = `allow` ∩ verified records. |
| `device.rs` | Bounded device reads (fixed endpoint per named query), `ReadError` categories, the per-device `Device` handle (shared engine, lock, audit, DSP). |
| `controls.rs` | The write engine: typed commands, policy gating, pre-dispatch safety, readback reconciliation, approval TTL, Wake-on-LAN. |
| `dsp.rs` | Guarded DSP: preview/apply plans (single-use, TTL, state fingerprint, boost cap), switch/preset/rollback. `DspGateway` trait for transport. |
| `dsp_gateway.rs` | Production gateway: bounded reads; proves nothing locally (exclusion stays Unknown, no preset curve), so state-dependent DSP writes and presets deny by default. |
| `snapshots.rs` | Atomic private snapshot store (0700/0600, symlink rejection, tmp+rename, bounded retention). |
| `tools.rs` | The MCP tool registry (read, control, DSP); tools accept configured device names only. |
| `http.rs` | Bearer gate, bounded body buffering, exact Host/Origin pinning. |
| `audit.rs` | Bounded in-memory audit log with whitelist redaction. |

## Delivery and verification status

- Tested against simulated devices: success, offline, partial, redirect refusal,
  timeout, oversized, malformed, concurrent requests, stale plans, policy
  violations, auth failures. Mocks cannot prove hardware parity.
- **Reads: hardware-verified (2026-12-13)** against a physical T10 (v1.2.15) and
  PLAY (v1.6.40) — endpoint shapes and parsed fields match.
- **Writes: gated.** The production write set is limited to what each device's
  hardware-verification records prove; gain writes, input switching and all DSP
  writes deny until device-proven safety. Disruptive power stays denied until
  the owner-approval channel lands.
- Targets: macOS Apple Silicon + Intel (native), static Linux musl ARM64 + AMD64
  (cargo-zigbuild). See [docs/http-and-builds.md](docs/http-and-builds.md).

## Deployment note (macOS Local Network)

The deployed binary must carry a stable Developer ID identity so macOS TCC can
persist its Local Network grant; ad-hoc builds fall back to the launching app's
context and fail with errno 65 when spawned headless. Build and sign with
`./scripts/build.sh` (or `just release`). See README for the install steps.

## Historical artifacts

The brainstorming spec that produced this design was consolidated into this
file. The implementation plan remains in `docs/superpowers/plans/` as a record.