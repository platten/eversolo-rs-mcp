# eversolo-rs-mcp

MCP server for Eversolo streamers (T10, PLAY) on a trusted home LAN.
One Rust binary; this milestone serves read-only tools over stdio for Hermes.

Design and architecture: [DESIGN.md](DESIGN.md).

Unofficial; not affiliated with Eversolo / Zidoo. Endpoint shapes follow the
reference server [linyunchieh/eversolo-mcp](https://github.com/linyunchieh/eversolo-mcp)
(verified there on a DMP-A6, firmware v1.6.15 — not on these models).

## Tools

Reads:

| Tool | Purpose |
| --- | --- |
| `eversolo_list_devices` | Configured devices, offline (no network). |
| `eversolo_status` | Model, firmware, playback, volume, input/output. `online: false` when off/standby; side reads degrade to `playback_error` / `io_error` (partial). |
| `eversolo_get` | Raw JSON of one named read: `model`, `playback`, `io`, `power_option`, `system`, `dsp_bindings`, `dsp_configs`, `dsp_presets`. |

Controls (write engine, locally policy-gated):

| Tool | Purpose |
| --- | --- |
| `eversolo_transport` | `play_pause` \| `next` \| `previous`. Play/pause reconciles by readback; a lost reply never repeats the toggle. |
| `eversolo_seek` | Seek within the current track; readback must confirm within tolerance. |
| `eversolo_volume` | `set` \| `up` \| `down` \| `mute` \| `unmute`. Local ceiling and step limit, no agent override. `set`, `up`, `unmute` and `set_output` are state-dependent gain writes: denied in production until the device proves exclusivity or conditional writes (see below). |
| `eversolo_set_input` / `eversolo_set_output` | Switch by tag or unique name fragment; routing reports the level against the ceiling. `set_input` is denied outright: an input switch can rebind DSP and no evidence covers the destination gain or the transition. |
| `eversolo_display` | `screen_on` \| `screen_off` \| `screen_brightness` (0-115) \| `knob_brightness` (0-255) \| `vu_mode` \| `spectrum_mode`. |
| `eversolo_power` | `wake` (Wake-on-LAN, never reported ready) \| `standby` \| `off` \| `reboot`. |

DSP (guarded by the same policy and the same per-device lock):

| Tool | Purpose |
| --- | --- |
| `eversolo_dsp_status` | Bindings, live configs, config summaries (gains, filters, boost), preset names, device limits. Read-only. |
| `eversolo_dsp_plan` | Preview reference-style edits to one config without writing; returns a single-use plan id bound to device identity, config and state. |
| `eversolo_dsp_apply` | Apply a plan id: refuses on drift, expiry, consumed plans and over-cap boosts before any write; writes, reads back, snapshots first. |
| `eversolo_dsp_switch` | Turn a `dsp`/`eq` binding on or off by tag, name fragment or `all`; optional rebind. Over-cap enables are denied. |
| `eversolo_dsp_preset` | Apply a named EQ preset (`both`/`l`/`r`). Exclusion is checked first, then the cap against the preset curve; the production transport proves neither, so presets answer `unsupported` until the device provides both. |
| `eversolo_dsp_snapshots` | List private DSP snapshots (id, taken-at, reason), newest first, `limit` default 15. Metadata only, no network. |
| `eversolo_dsp_rollback` | Restore DSP state from a private snapshot (newest by default); the rollback is itself snapshotted, so it is undoable. |

Plans are single-use and expire after five minutes; the hard boost cap
(3 dB by default, `dsp.max_boost_db`) has no override.

State-dependent writes need a device-side guarantee the production transport
cannot prove: no configuration claim substitutes for it. Until the device
grants exclusive control or conditional writes, DSP `apply`/`switch`/
`preset`/`rollback` and the gain writes (volume `set`/`up`, `unmute`, output
routing) are denied — status and plans stay fully available, and the
simulated library tests carry the enforced cases.

Error payloads carry a `category` of ours, never a raw transport error:
`unknown_device`, `invalid_device` (a URL was passed), `invalid`,
`unsupported` (unknown query or action not allowlisted; unproven exclusion
or preset curve), `denied` (identity drift, unsafe volume, missing owner
approval, unconfirmed audible preset), `not_found`, `stale` (plan expired,
consumed or out of date),
`storage`, `offline`, `timeout`, `redirect`, `too_large`, `malformed`,
`http_status`.

Successful control writes return `{"status": "verified" | "unverified",
"detail": ...}`; unverified means the write was sent but the readback could
not confirm it. DSP writes return their outcome with an `ok` flag, errors and
readback mismatches, plus the snapshot name to roll back to.

## Configuration

`eversolo-rs-mcp <config path>` — the JSON config path is required.

```json
{
  "devices": [
    { "name": "t10", "host": "192.168.1.64", "port": 9529 },
    {
      "name": "play",
      "host": "192.168.1.65",
      "model": "Eversolo PLAY",
      "firmware": "1.0.0",
      "allow": ["play_pause", "volume_set", "mute", "unmute", "wake"],
      "volume": { "ceiling": 160, "max_step_up": 5 },
      "wol": { "mac": "AA:BB:CC:DD:EE:FF" }
    }
  ]
}
```

See [devices.example.json](devices.example.json). `port` defaults to 9529.

Per-device write policy (all optional; absent means read-only):

- `model`, `firmware` — pinned identity. Writes are denied until the device
  reports exactly these; firmware drift invalidates write permissions.
- `allow` — the permitted action allowlist (`play_pause`, `next`,
  `previous`, `seek`, `volume_set`, `volume_up`, `volume_down`, `mute`,
  `unmute`, `set_input`, `set_output`, `screen_on`, `screen_off`,
  `screen_brightness`, `knob_brightness`, `vu_mode`, `spectrum_mode`,
  `standby`, `shutdown`, `reboot`, `wake`). Unknown action names fail the
  config. Permission alone writes nothing: the effective set is `allow`
  intersected with the hardware verification below.
- `verified` — operator hardware-verification records:
  `[{"model": "...", "firmware": "...", "actions": ["..."]}]`. Each record
  pins one exact model+firmware pair and lists the commands independently
  observed behaving as documented on it. The effective write set is
  `allow` ∩ the records matching the pinned `model`+`firmware`; missing
  pins, a mismatch or absent records verify nothing and every write fails
  closed before any I/O. Wake is exempt: a sleeping device answers no
  identity or round trip, so its configured MAC is the evidence.
- `volume` — local `ceiling` (device scale max 200) and `max_step_up` per
  call. Defaults when omitted: ceiling 200, max step 5.
- `wol` — Wake-on-LAN MAC (and optional broadcast); only configured MACs are
  woken.
- `dsp` — `{ "max_boost_db": 3.0 }`: the local hard cap on audible positive
  gain. Default 3.0 dB (the reference default); must be positive.

### Recording hardware verification

Verification is operator evidence, not inference:

1. Run the command on the physical device at exactly one model+firmware
   pair (the same pair as the device's `model`/`firmware` pins).
2. Observe the documented behaviour end to end (write lands, readback
   confirms, side effects bounded).
3. Add or extend the record: `{ "model", "firmware", "actions": [...] }`.
   One record per pair; duplicate pins fail the config.

Limits: no wildcards, no version ranges, no auto-certification — the server
never fabricates or infers a record, and firmware drift invalidates the
matching permissions (the runtime identity gate denies the write anyway).
`set_input` stays denied even when listed: input switching can rebind DSP
with no evidence for the transition. The example config therefore ships
read-only; records accumulate as hardware verification happens.

Validation fails the process before any network I/O on:

- unknown fields (fail closed),
- empty or duplicate names,
- hosts that are not IP literals (no hostnames, no URLs),
- public IP addresses (private, loopback and link-local only),
- duplicate hosts (one address, one alias, so one serialized device),
- an allowlist, verification record or volume policy the write engine
  rejects (records also need exact, non-duplicate pins).

## Install into Hermes (stdio)

The server speaks MCP over stdio: it owns stdout for the protocol, logs go to
stderr, and no network listener is opened.

1. **Build** the binary (see [Build](#build)): `./scripts/build.sh` produces
   `target/release/eversolo-rs-mcp`.
2. **Configure devices**: copy [devices.example.json](devices.example.json) to
   `devices.json` and set each device's `name`, `host` (and optional `port`,
   write policy). The config path is a required argument.
3. **Register** it in Hermes as a stdio MCP server:

   ```json
   {
     "mcpServers": {
       "eversolo": {
         "command": "/absolute/path/to/target/release/eversolo-rs-mcp",
         "args": ["/absolute/path/to/devices.json"],
         "type": "stdio"
       }
     }
   }
   ```

4. **Verify**: call `eversolo_status` for a configured device. `online: true`
   with model and firmware means it works. `offline` while the device is on
   usually means the process was spawned from a context lacking macOS Local
   Network permission — see the deployment note in [DESIGN.md](DESIGN.md).

## Safety

- Tools accept configured device names only — never URLs, hosts or paths;
  named reads map to fixed endpoints.
- Writes fail closed: allowlisted actions only, pinned identity required,
  and every write is reconciled by readback (uncertain failures reconcile
  instead of replaying).
- Volume ceiling and step limits, display ranges and the DSP boost cap are
  local; no agent flag overrides them.
- Disruptive power (standby, off, reboot) needs a fresh single-use owner
  approval granted outside agent control; until that channel exists, these
  stay denied.
- One serialized device per address: controls and DSP hold one shared
  per-device lock across preflight, dispatch and reconciliation; DSP plans
  re-verify state at apply and refuse on drift.
- DSP snapshots are private state in a per-device directory under
  `EVERSOLO_DATA_DIR` (default: a per-process directory in the system temp
  dir); nothing else is persisted.
- Writes land bounded, redacted audit records (in-memory, capped, oldest
  evicted; whitelisted fields only, no raw device payloads).
- Plaintext HTTP on the LAN; redirects and proxies disabled; metadata treated
  as untrusted.
- Every read is bounded to 4 seconds and 1 MiB, enforced while streaming.

## Support

| Surface | State |
| --- | --- |
| Reads (status, named gets) | Reference parity; exercised against simulated devices. |
| Controls (transport, volume, io, display, power) | Policy-gated; disruptive power stays denied until the owner approval channel lands. |
| DSP (status, plan, apply, switch, preset, snapshots, rollback) | Guarded plan/apply over reference endpoints; writes deny until the device proves exclusivity, presets until a curve is verifiable. Hardware verification pending. |
| Transports | stdio (default); loopback HTTP (`--http`). |
| Devices | Eversolo T10 and PLAY reference endpoints; both simulated in tests, hardware unverified. |

## Build

Deploy on macOS with one signed build:

```sh
./scripts/build.sh        # or: just release
```

`scripts/build.sh` runs `cargo build --release --locked` then signs the binary
with Developer ID + hardened runtime, giving it the stable identity macOS needs
to persist its Local Network permission grant. Plain `cargo build --release`
stays ad-hoc signed (fine for dev/test); re-sign an existing build with
`just sign` (`scripts/sign.sh`).

### Test and lint

```sh
cargo test --locked
cargo clippy --all-targets -- -D warnings
```

Automated tests run against simulated devices (success, offline, partial,
redirect refusal, timeout, oversized and malformed responses). Hardware
verification is separate and requires owner consent.

HTTP mode, the token/port environment and the four portable build targets
(macOS ARM64/AMD64, Linux musl ARM64/AMD64):
[docs/http-and-builds.md](docs/http-and-builds.md).
