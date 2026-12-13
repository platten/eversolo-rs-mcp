//! Typed MCP tools: read-only device discovery for Hermes.
//!
//! Tools accept configured device names only — never URLs, hosts or paths.
//! Results are JSON text payloads so the agent sees one consistent shape;
//! failures carry a category and a message of ours, not raw transport errors.

use rmcp::ServerHandler;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{CallToolResult, Implementation, ServerCapabilities, ServerConfig};
use rmcp::{tool, tool_handler, tool_router};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};

use eversolo_rs_mcp::dsp::{
    ApplyOutcome, Changes, Dsp, DspError, Plan, PresetOutcome, RollbackOutcome, SwitchOutcome,
    snapshots_json,
};

use crate::device::controls::{Command, ControlError};
use crate::device::{Device, ReadError, Status};
use crate::dsp_gateway::DeviceGateway;

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DeviceArg {
    /// Name of a configured device (see eversolo_list_devices).
    // Wire name is `device_name`: Hermes Desktop pops any `device` argument for its
    // agent/user execution routing, so the exposed schema must not use `device`.
    // `device` still deserializes as an alias for other MCP clients.
    #[serde(rename = "device_name", alias = "device")]
    pub device: String,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GetArg {
    /// Name of a configured device (see eversolo_list_devices).
    // Wire name is `device_name`: Hermes Desktop pops any `device` argument for its
    // agent/user execution routing, so the exposed schema must not use `device`.
    // `device` still deserializes as an alias for other MCP clients.
    #[serde(rename = "device_name", alias = "device")]
    pub device: String,
    /// Named read: model, playback, io, power_option, system,
    /// dsp_bindings, dsp_configs or dsp_presets.
    pub query: String,
}

/// Clone shares the device pool (Arc-backed engines, locks and audit logs),
/// which the future HTTP transport needs.
#[derive(Clone)]
// --- control argument shapes ----------------------------------------------------
#[derive(Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub struct TransportArg {
    // Wire name is `device_name`: Hermes Desktop pops any `device` argument for its
    // agent/user execution routing, so the exposed schema must not use `device`.
    // `device` still deserializes as an alias for other MCP clients.
    #[serde(rename = "device_name", alias = "device")]
    pub device: String,
    pub action: TransportAction,
}

#[derive(Clone, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum TransportAction {
    PlayPause,
    Next,
    Previous,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SeekArg {
    // Wire name is `device_name`: Hermes Desktop pops any `device` argument for its
    // agent/user execution routing, so the exposed schema must not use `device`.
    // `device` still deserializes as an alias for other MCP clients.
    #[serde(rename = "device_name", alias = "device")]
    pub device: String,
    /// Position in seconds within the current track.
    pub seconds: f64,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct VolumeArg {
    // Wire name is `device_name`: Hermes Desktop pops any `device` argument for its
    // agent/user execution routing, so the exposed schema must not use `device`.
    // `device` still deserializes as an alias for other MCP clients.
    #[serde(rename = "device_name", alias = "device")]
    pub device: String,
    pub action: VolumeAction,
    /// Required for `set`; the device scale is 0-200 (0.5 dB per step).
    #[serde(default)]
    pub value: Option<i32>,
}

#[derive(Clone, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum VolumeAction {
    Set,
    Up,
    Down,
    Mute,
    Unmute,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SourceArg {
    // Wire name is `device_name`: Hermes Desktop pops any `device` argument for its
    // agent/user execution routing, so the exposed schema must not use `device`.
    // `device` still deserializes as an alias for other MCP clients.
    #[serde(rename = "device_name", alias = "device")]
    pub device: String,
    /// Tag or unique name fragment from eversolo_status.
    pub source: String,
}

#[derive(Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub struct DisplayArg {
    // Wire name is `device_name`: Hermes Desktop pops any `device` argument for its
    // agent/user execution routing, so the exposed schema must not use `device`.
    // `device` still deserializes as an alias for other MCP clients.
    #[serde(rename = "device_name", alias = "device")]
    pub device: String,
    pub action: DisplayAction,
    /// Required for the ranged actions; bounds are enforced locally.
    #[serde(default)]
    pub value: Option<i32>,
}

#[derive(Clone, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum DisplayAction {
    ScreenOn,
    ScreenOff,
    ScreenBrightness,
    KnobBrightness,
    VuMode,
    SpectrumMode,
}

#[derive(Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub struct PowerArg {
    // Wire name is `device_name`: Hermes Desktop pops any `device` argument for its
    // agent/user execution routing, so the exposed schema must not use `device`.
    // `device` still deserializes as an alias for other MCP clients.
    #[serde(rename = "device_name", alias = "device")]
    pub device: String,
    pub action: PowerAction,
}

// --- DSP argument shapes -----------------------------------------------------------

#[derive(Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DspStatusArg {
    // Wire name is `device_name`: Hermes Desktop pops any `device` argument for its
    // agent/user execution routing, so the exposed schema must not use `device`.
    // `device` still deserializes as an alias for other MCP clients.
    #[serde(rename = "device_name", alias = "device")]
    pub device: String,
    /// Summarize one config instead of all.
    #[serde(default)]
    pub config: Option<i64>,
}

#[derive(Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ChangeArg {
    /// Reference-style edit key: a field name (`"balance"`), a list element
    /// (`"eqGeqGainBeans[2].gain"`) or a `"both:"` prefix mirroring the
    /// value into the Right twin.
    pub key: String,
    pub value: Value,
}

#[derive(Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DspPlanArg {
    // Wire name is `device_name`: Hermes Desktop pops any `device` argument for its
    // agent/user execution routing, so the exposed schema must not use `device`.
    // `device` still deserializes as an alias for other MCP clients.
    #[serde(rename = "device_name", alias = "device")]
    pub device: String,
    pub config: i64,
    pub changes: Vec<ChangeArg>,
}

#[derive(Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DspApplyArg {
    // Wire name is `device_name`: Hermes Desktop pops any `device` argument for its
    // agent/user execution routing, so the exposed schema must not use `device`.
    // `device` still deserializes as an alias for other MCP clients.
    #[serde(rename = "device_name", alias = "device")]
    pub device: String,
    /// Plan id from eversolo_dsp_plan; single-use.
    pub plan_id: String,
}

#[derive(Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DspSwitchArg {
    // Wire name is `device_name`: Hermes Desktop pops any `device` argument for its
    // agent/user execution routing, so the exposed schema must not use `device`.
    // `device` still deserializes as an alias for other MCP clients.
    #[serde(rename = "device_name", alias = "device")]
    pub device: String,
    /// `"dsp"` (per input) or `"eq"` (per output).
    pub kind: String,
    /// sourceType tag, unique name fragment or `"all"`.
    pub target: String,
    pub enable: bool,
    /// Rebind to this config instead of keeping the current one.
    #[serde(default)]
    pub config: Option<i64>,
}

#[derive(Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DspPresetArg {
    // Wire name is `device_name`: Hermes Desktop pops any `device` argument for its
    // agent/user execution routing, so the exposed schema must not use `device`.
    // `device` still deserializes as an alias for other MCP clients.
    #[serde(rename = "device_name", alias = "device")]
    pub device: String,
    pub config: i64,
    /// Preset name or id from eversolo_dsp_status.
    pub preset: String,
    /// `"both"` | `"l"` | `"r"`.
    pub channel: String,
    /// Required when the config is live with GEQ on: the preset is audible
    /// at once.
    pub confirm: bool,
}

/// Default and reference bound for `eversolo_dsp_snapshots`.
pub const SNAPSHOT_LIMIT: usize = 15;

#[derive(Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DspSnapshotsArg {
    // Wire name is `device_name`: Hermes Desktop pops any `device` argument for its
    // agent/user execution routing, so the exposed schema must not use `device`.
    // `device` still deserializes as an alias for other MCP clients.
    #[serde(rename = "device_name", alias = "device")]
    pub device: String,
    /// How many newest snapshots to list; defaults to 15.
    #[serde(default)]
    pub limit: Option<usize>,
}

#[derive(Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DspRollbackArg {
    // Wire name is `device_name`: Hermes Desktop pops any `device` argument for its
    // agent/user execution routing, so the exposed schema must not use `device`.
    // `device` still deserializes as an alias for other MCP clients.
    #[serde(rename = "device_name", alias = "device")]
    pub device: String,
    /// Snapshot name; defaults to the newest.
    #[serde(default)]
    pub snapshot: Option<String>,
}

#[derive(Clone, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PowerAction {
    /// Wake-on-LAN; configured MACs only, never reported as ready.
    Wake,
    Standby,
    /// Full power off; interrupts playback.
    Off,
    Reboot,
}

/// Map a DspError onto the shared category vocabulary.
fn dsp_error(device: &str, error: &DspError) -> CallToolResult {
    let category = match error {
        DspError::Transport(message) => {
            if message.starts_with("offline") {
                "offline"
            } else if message.starts_with("timeout") {
                "timeout"
            } else {
                "malformed"
            }
        }
        DspError::Storage(_) => "storage",
        DspError::Malformed(_) => "malformed",
        DspError::NotFound(_) => "not_found",
        DspError::Stale(_) | DspError::Expired(_) | DspError::UnknownPlan(_) => "stale",
        DspError::Policy(_) => "denied",
        DspError::Invalid(_) => "invalid",
        DspError::Unsupported(_) => "unsupported",
    };
    CallToolResult::structured_error(json!({
        "device": device,
        "category": category,
        "message": error.to_string(),
    }))
}

fn plan_json(plan: &Plan) -> Value {
    json!({
        "id": plan.id,
        "config_id": plan.config_id,
        "config_name": plan.config_name,
        "device": plan.device,
        "model": plan.model,
        "firmware": plan.firmware,
        "diff": plan.diff,
        "live": plan.live,
        "max_boost_db": plan.max_boost_db,
        "boosts": plan.boosts,
        "apply_with": "eversolo_dsp_apply",
    })
}

fn apply_json(outcome: &ApplyOutcome) -> Value {
    json!({
        "plan_id": outcome.plan_id,
        "snapshot": outcome.snapshot,
        "config_id": outcome.config_id,
        "written": outcome.written,
        "ok": outcome.ok(),
        "errors": outcome.errors,
        "readback_mismatch": outcome.readback_mismatch,
    })
}

fn switch_json(outcome: &SwitchOutcome) -> Value {
    json!({
        "snapshot": outcome.snapshot,
        "changed": outcome.changed.iter().map(|b| json!({
            "name": b.name, "on": b.on, "config": b.config,
        })).collect::<Vec<_>>(),
        "ok": outcome.ok(),
        "errors": outcome.errors,
        "mismatch": outcome.mismatch,
    })
}

fn preset_json(outcome: &PresetOutcome) -> Value {
    json!({
        "snapshot": outcome.snapshot,
        "preset": outcome.preset,
        "diff": outcome.diff,
        "ok": outcome.ok(),
        "errors": outcome.errors,
        "max_boost_db": outcome.max_boost_db,
        "geq_enabled": outcome.geq_enabled,
    })
}

fn rollback_json(outcome: &RollbackOutcome) -> Value {
    json!({
        "restored_to": outcome.restored_to,
        "reason": outcome.reason,
        "pre_snapshot": outcome.pre_snapshot,
        "restored": outcome.restored,
        "missing_now": outcome.missing_now,
        "ok": outcome.ok(),
        "errors": outcome.errors,
        "mismatch": outcome.mismatch,
    })
}

/// Map a ControlError onto the shared category vocabulary.
fn control_category(error: &ControlError) -> &'static str {
    if error.category() == "http" {
        "http_status"
    } else {
        error.category()
    }
}

pub struct EversoloTools {
    devices: Vec<Device>,
}

impl EversoloTools {
    pub fn new(devices: Vec<Device>) -> Self {
        Self { devices }
    }

    /// Resolve a device and run one command through the shared per-device
    /// lock; audit happens inside. No agent flag overrides policy.
    async fn dispatch(&self, device: &str, command: Command) -> CallToolResult {
        let device = match self.resolve(device) {
            Ok(device) => device,
            Err(payload) => return CallToolResult::structured_error(payload),
        };
        match device.execute(command).await {
            Ok(outcome) => CallToolResult::structured(
                serde_json::to_value(&outcome).expect("Outcome serializes to JSON"),
            ),
            Err(error) => CallToolResult::structured_error(json!({
                "device": device.name,
                "category": control_category(&error),
                "message": error.message(),
            })),
        }
    }

    /// Resolve a device and take both locks in order: the shared per-device
    /// lock, then the DSP lock. Keeping all guards alive serializes every DSP
    /// operation against controls and other DSP operations for this device.
    async fn dsp_locked(
        &self,
        name: &str,
    ) -> Result<
        (
            tokio::sync::MutexGuard<'_, ()>,
            tokio::sync::MutexGuard<'_, Dsp<DeviceGateway>>,
        ),
        CallToolResult,
    > {
        let device = match self.resolve(name) {
            Ok(device) => device,
            Err(payload) => return Err(CallToolResult::structured_error(payload)),
        };
        let device_guard = device.lock().lock().await;
        let dsp_guard = device.dsp().lock().await;
        Ok((device_guard, dsp_guard))
    }

    /// Device by configured name, before any network I/O.
    fn resolve(&self, name: &str) -> Result<&Device, Value> {
        if name.contains("://") {
            return Err(json!({
                "category": "invalid_device",
                "message": format!("{name:?} is a URL: pass a configured device name, not a URL or host"),
            }));
        }
        self.devices
            .iter()
            .find(|device| device.name == name)
            .ok_or_else(|| {
                let known: Vec<&str> = self.devices.iter().map(|d| d.name.as_str()).collect();
                json!({
                    "category": "unknown_device",
                    "message": format!("unknown device {name:?}; configured devices: {}", known.join(", ")),
                })
            })
    }
}

#[tool_router]
impl EversoloTools {
    #[tool(
        description = "List the configured Eversolo devices by name, address and port. \
                       Offline: answers from local configuration without contacting devices."
    )]
    fn eversolo_list_devices(&self) -> CallToolResult {
        let devices: Vec<Value> = self
            .devices
            .iter()
            .map(|device| {
                json!({"name": device.name, "host": device.host.to_string(), "port": device.port})
            })
            .collect();
        CallToolResult::structured(json!({"devices": devices}))
    }

    #[tool(
        description = "Current state of one device: model, firmware, playback, volume, \
                       input and output selection. Reports online=false when the device is \
                       off or in standby; playback or io may degrade to *_error (partial)."
    )]
    async fn eversolo_status(&self, Parameters(args): Parameters<DeviceArg>) -> CallToolResult {
        let device = match self.resolve(&args.device) {
            Ok(device) => device,
            Err(payload) => return CallToolResult::structured_error(payload),
        };
        match device.status().await {
            Ok(status) => CallToolResult::structured(status_payload(device, &status)),
            // Offline is a state, not a failure: report it as a normal result.
            Err(error @ ReadError::Offline) => CallToolResult::structured(json!({
                "device": device.name,
                "online": false,
                "category": error.category(),
                "message": error.message("status"),
            })),
            Err(error) => {
                let mut payload = json!({
                    "device": device.name,
                    "category": error.category(),
                    "message": error.message("status"),
                });
                // A timeout proves neither online nor offline; any HTTP
                // answer proves the device answered.
                if !matches!(error, ReadError::Timeout) {
                    payload["online"] = json!(true);
                }
                CallToolResult::structured_error(payload)
            }
        }
    }

    #[tool(
        description = "Read one named, allowlisted endpoint of a device and return its \
                       raw JSON. Queries: model, playback, io, power_option, system, \
                       dsp_bindings, dsp_configs, dsp_presets. Bounded to 4 s and 1 MiB."
    )]
    async fn eversolo_get(&self, Parameters(args): Parameters<GetArg>) -> CallToolResult {
        let device = match self.resolve(&args.device) {
            Ok(device) => device,
            Err(payload) => return CallToolResult::structured_error(payload),
        };
        match device.read(&args.query).await {
            Ok(result) => CallToolResult::structured(json!({
                "device": device.name,
                "query": args.query,
                "result": result,
            })),
            Err(error) => CallToolResult::structured_error(json!({
                "device": device.name,
                "query": args.query,
                "category": error.category(),
                "message": error.message(&format!("read {:?}", args.query)),
            })),
        }
    }

    #[tool(
        description = "Playback transport on one device: action = play_pause | next | \
                       previous. Play/pause reconciles by readback, so a lost reply \
                       never repeats the toggle."
    )]
    async fn eversolo_transport(
        &self,
        Parameters(TransportArg { device, action }): Parameters<TransportArg>,
    ) -> CallToolResult {
        let command = match action {
            TransportAction::PlayPause => Command::PlayPause,
            TransportAction::Next => Command::Next,
            TransportAction::Previous => Command::Previous,
        };
        self.dispatch(&device, command).await
    }

    #[tool(
        description = "Seek to a position in seconds within the current track; the \
                       readback must confirm the position within tolerance."
    )]
    async fn eversolo_seek(&self, Parameters(args): Parameters<SeekArg>) -> CallToolResult {
        self.dispatch(
            &args.device,
            Command::Seek {
                seconds: args.seconds,
            },
        )
        .await
    }

    #[tool(
        description = "Volume on one device: action = set | up | down | mute | unmute. \
                       `set` needs value on the 0-200 scale (0.5 dB per step). The local \
                       ceiling and single-call step limit are enforced with no agent \
                       override; while muted the device reports 0, so unmute before set."
    )]
    async fn eversolo_volume(&self, Parameters(args): Parameters<VolumeArg>) -> CallToolResult {
        let command = match args.action {
            VolumeAction::Set => match args.value {
                Some(value) => Command::VolumeSet { value },
                None => {
                    return CallToolResult::structured_error(json!({
                        "device": args.device,
                        "category": "invalid",
                        "message": "set needs value",
                    }));
                }
            },
            VolumeAction::Up => Command::VolumeUp,
            VolumeAction::Down => Command::VolumeDown,
            VolumeAction::Mute => Command::Mute,
            VolumeAction::Unmute => Command::Unmute,
        };
        self.dispatch(&args.device, command).await
    }

    #[tool(
        description = "Switch input on one device. source = a tag or unique name \
                       fragment from eversolo_status."
    )]
    async fn eversolo_set_input(&self, Parameters(args): Parameters<SourceArg>) -> CallToolResult {
        self.dispatch(
            &args.device,
            Command::SetInput {
                source: args.source,
            },
        )
        .await
    }

    #[tool(
        description = "Switch output (XLR / RCA / HDMI / USB DAC ...) on one device. \
                       The resulting level is reported against the local ceiling; \
                       changing output can change what reaches headphones."
    )]
    async fn eversolo_set_output(&self, Parameters(args): Parameters<SourceArg>) -> CallToolResult {
        self.dispatch(
            &args.device,
            Command::SetOutput {
                output: args.source,
            },
        )
        .await
    }

    #[tool(
        description = "Screen and knob light: action = screen_on | screen_off | \
                       screen_brightness (0-115) | knob_brightness (0-255) | \
                       vu_mode (index) | spectrum_mode (index). Ranged actions need \
                       value; ranges are checked locally before any write."
    )]
    async fn eversolo_display(&self, Parameters(args): Parameters<DisplayArg>) -> CallToolResult {
        let value = args.value;
        let command = match args.action {
            DisplayAction::ScreenOn => Command::ScreenOn,
            DisplayAction::ScreenOff => Command::ScreenOff,
            DisplayAction::ScreenBrightness => match value {
                Some(value) => Command::ScreenBrightness { value },
                None => return missing_value(&args.device, "screen_brightness"),
            },
            DisplayAction::KnobBrightness => match value {
                Some(value) => Command::KnobBrightness { value },
                None => return missing_value(&args.device, "knob_brightness"),
            },
            DisplayAction::VuMode => match value {
                Some(value) => Command::VuMode { index: value },
                None => return missing_value(&args.device, "vu_mode"),
            },
            DisplayAction::SpectrumMode => match value {
                Some(value) => Command::SpectrumMode { index: value },
                None => return missing_value(&args.device, "spectrum_mode"),
            },
        };
        self.dispatch(&args.device, command).await
    }

    #[tool(
        description = "Power on one device: action = wake | standby | off | reboot. \
                       Wake sends Wake-on-LAN to the configured MAC and is never \
                       reported as ready. Standby, off and reboot are disruptive: they \
                       need a fresh single-use owner approval granted outside agent \
                       control, and stay denied until one exists."
    )]
    async fn eversolo_power(&self, Parameters(args): Parameters<PowerArg>) -> CallToolResult {
        let command = match args.action {
            PowerAction::Wake => Command::Wake,
            PowerAction::Standby => Command::Standby,
            PowerAction::Off => Command::Shutdown,
            PowerAction::Reboot => Command::Reboot,
        };
        self.dispatch(&args.device, command).await
    }

    #[tool(
        description = "DSP/EQ overview for one device: bindings per input and output, \
                       live config ids, a summary of each config (gains, filters, boost), \
                       preset names and the device's documented limits. Read-only; \
                       `config` narrows to one config summary."
    )]
    async fn eversolo_dsp_status(
        &self,
        Parameters(args): Parameters<DspStatusArg>,
    ) -> CallToolResult {
        let (_device_guard, dsp) = match self.dsp_locked(&args.device).await {
            Ok(guards) => guards,
            Err(result) => return result,
        };
        match dsp.status(args.config).await {
            Ok(status) => CallToolResult::structured(status),
            Err(error) => dsp_error(&args.device, &error),
        }
    }

    #[tool(
        description = "Preview edits to one DSP config without writing. `changes` is an \
                       ordered list of {key, value} edits keyed like the reference: a \
                       field name (\"balance\"), a list element (\"eqGeqGainBeans[2].gain\") \
                       or a \"both:\" prefix mirroring the value into the Right twin. \
                       Returns a single-use plan id bound to the device identity, the \
                       config and the current state; preview again after any external \
                       change. The hard boost cap is enforced at apply, not here."
    )]
    async fn eversolo_dsp_plan(&self, Parameters(args): Parameters<DspPlanArg>) -> CallToolResult {
        let (_device_guard, mut dsp) = match self.dsp_locked(&args.device).await {
            Ok(guards) => guards,
            Err(result) => return result,
        };
        let mut changes = Changes::new();
        for change in &args.changes {
            changes = changes.set(&change.key, change.value.clone());
        }
        match dsp.preview(args.config, &changes).await {
            Ok(plan) => CallToolResult::structured(plan_json(&plan)),
            Err(error) => dsp_error(&args.device, &error),
        }
    }

    #[tool(
        description = "Apply a previewed plan by id. Refuses before any write on drift, \
                       expiry, an unknown or consumed plan, or a boost above the local \
                       hard cap; then writes, reads back and reports, and returns the \
                       snapshot name of the pre-apply state (undoable via \
                       eversolo_dsp_rollback)."
    )]
    async fn eversolo_dsp_apply(
        &self,
        Parameters(args): Parameters<DspApplyArg>,
    ) -> CallToolResult {
        let (_device_guard, mut dsp) = match self.dsp_locked(&args.device).await {
            Ok(guards) => guards,
            Err(result) => return result,
        };
        match dsp.apply(&args.plan_id).await {
            Ok(outcome) => CallToolResult::structured(apply_json(&outcome)),
            Err(error) => dsp_error(&args.device, &error),
        }
    }

    #[tool(
        description = "Turn a DSP or EQ binding on or off. kind = dsp (per input) or eq \
                       (per output); target = a sourceType tag, a unique name fragment \
                       or \"all\"; config optionally rebinds instead of keeping the \
                       current one. Enabling a config whose audible boost exceeds the \
                       local hard cap is denied."
    )]
    async fn eversolo_dsp_switch(
        &self,
        Parameters(args): Parameters<DspSwitchArg>,
    ) -> CallToolResult {
        let (_device_guard, mut dsp) = match self.dsp_locked(&args.device).await {
            Ok(guards) => guards,
            Err(result) => return result,
        };
        match dsp
            .switch(&args.kind, &args.target, args.enable, args.config)
            .await
        {
            Ok(outcome) => CallToolResult::structured(switch_json(&outcome)),
            Err(error) => dsp_error(&args.device, &error),
        }
    }

    #[tool(
        description = "Apply a named EQ preset to one config on the \"both\" | \"l\" | \"r\" channels. \
                       Exclusion is checked first, then the hard cap against the preset \
                       curve: the production transport proves neither, so presets answer \
                       \"unsupported\" until the device provides both. confirm = true \
                       when the config is live with GEQ on."
    )]
    async fn eversolo_dsp_preset(
        &self,
        Parameters(args): Parameters<DspPresetArg>,
    ) -> CallToolResult {
        let (_device_guard, mut dsp) = match self.dsp_locked(&args.device).await {
            Ok(guards) => guards,
            Err(result) => return result,
        };
        match dsp
            .preset(args.config, &args.preset, &args.channel, args.confirm)
            .await
        {
            Ok(outcome) => CallToolResult::structured(preset_json(&outcome)),
            Err(error) => dsp_error(&args.device, &error),
        }
    }

    #[tool(
        description = "List a device's private DSP snapshots, newest first: id, \
                       taken-at time and reason. Metadata only — no network. \
                       `limit` defaults to 15. eversolo_dsp_rollback accepts a snapshot id."
    )]
    async fn eversolo_dsp_snapshots(
        &self,
        Parameters(args): Parameters<DspSnapshotsArg>,
    ) -> CallToolResult {
        let device = match self.resolve(&args.device) {
            Ok(device) => device,
            Err(payload) => return CallToolResult::structured_error(payload),
        };
        // Store-only read: the DSP lock suffices, the device is not touched.
        let dsp = device.dsp().lock().await;
        match dsp.snapshots() {
            Ok(metas) => {
                // metas is already newest-first; the helper bounds it.
                let limit = args.limit.unwrap_or(SNAPSHOT_LIMIT);
                CallToolResult::structured(json!({
                    "snapshots": snapshots_json(&metas, limit),
                }))
            }
            Err(error) => dsp_error(&args.device, &error),
        }
    }

    #[tool(
        description = "Restore the device DSP state from a private snapshot (default: \
                       the newest). The state before the rollback is itself snapshotted, \
                       so the rollback is undoable."
    )]
    async fn eversolo_dsp_rollback(
        &self,
        Parameters(args): Parameters<DspRollbackArg>,
    ) -> CallToolResult {
        let (_device_guard, mut dsp) = match self.dsp_locked(&args.device).await {
            Ok(guards) => guards,
            Err(result) => return result,
        };
        match dsp.rollback(args.snapshot.as_deref()).await {
            Ok(outcome) => CallToolResult::structured(rollback_json(&outcome)),
            Err(error) => dsp_error(&args.device, &error),
        }
    }
}

fn missing_value(device: &str, action: &str) -> CallToolResult {
    CallToolResult::structured_error(json!({
        "device": device,
        "category": "invalid",
        "message": format!("{action} needs value"),
    }))
}

#[tool_handler]
impl ServerHandler for EversoloTools {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new(
                env!("CARGO_PKG_NAME"),
                env!("CARGO_PKG_VERSION"),
            ))
            .with_instructions(
                "Control of named Eversolo devices on a trusted home LAN. Reads are \
                 always available; writes need a locally allowlisted action on a device \
                 whose pinned model and firmware match. Select devices by configured \
                 name; URLs and raw paths are never accepted.",
            )
    }
}

// --- payload shaping ------------------------------------------------------------

fn status_payload(device: &Device, status: &Status) -> Value {
    let mut out = json!({"device": device.name, "online": true});
    out["model"] = pick_model(&status.model);
    match &status.playback {
        Some(state) => out["playback"] = summarize_playback(state),
        None => {
            out["playback_error"] =
                json!(status.playback_error.as_ref().unwrap().message("playback"))
        }
    }
    match &status.io {
        Some(io) => {
            out["input"] = json!({
                "selected_index": io.get("inputIndex"),
                "options": io.get("inputData").and_then(Value::as_array).map(|entries| {
                    entries.iter().map(|entry| json!({"tag": entry.get("tag"), "name": entry.get("name")})).collect::<Vec<_>>()
                }).unwrap_or_default(),
            });
            out["output"] = json!({
                "selected_index": io.get("outputIndex"),
                "options": io.get("outputData").and_then(Value::as_array).map(|entries| {
                    entries.iter().map(|entry| json!({"tag": entry.get("tag"), "name": entry.get("name"), "enable": entry.get("enable")})).collect::<Vec<_>>()
                }).unwrap_or_default(),
            });
        }
        None => out["io_error"] = json!(status.io_error.as_ref().unwrap().message("io")),
    }
    out
}

fn pick_model(model: &Value) -> Value {
    let keys = ["model", "deviceName", "firmware", "net_mac", "ip"];
    keys.iter()
        .filter_map(|key| {
            model
                .get(*key)
                .map(|value| (key.to_string(), value.clone()))
        })
        .collect::<serde_json::Map<_, _>>()
        .into()
}

/// Mirrors the reference summarization: the live track lives under
/// everSoloPlayInfo.everSoloPlayAudioInfo; positions are milliseconds.
fn summarize_playback(state: &Value) -> Value {
    let info = state.get("everSoloPlayInfo");
    let audio = info.and_then(|info| info.get("everSoloPlayAudioInfo"));
    let output = info.and_then(|info| info.get("everSoloPlayOutputInfo"));
    let volume = state.get("volumeData");

    let play_status = match info
        .and_then(|info| info.get("playStatus"))
        .and_then(Value::as_i64)
    {
        Some(0) => json!("stopped"),
        Some(1) => json!("playing"),
        Some(2) => json!("paused"),
        Some(other) => json!(other),
        None => Value::Null,
    };
    let position_ms = info
        .and_then(|info| info.get("currentPosition"))
        .or_else(|| state.get("position"))
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let duration_ms = info
        .and_then(|info| info.get("duration"))
        .or_else(|| state.get("duration"))
        .and_then(Value::as_i64)
        .unwrap_or(0);

    let mut playing = serde_json::Map::new();
    for (key, source) in [
        ("title", audio.and_then(|a| a.get("songName"))),
        ("artist", audio.and_then(|a| a.get("artistName"))),
        ("album", audio.and_then(|a| a.get("albumName"))),
        ("codec", audio.and_then(|a| a.get("audioDecodec"))),
        ("sample_rate", audio.and_then(|a| a.get("audioSampleRate"))),
        ("bits", audio.and_then(|a| a.get("audioBitsPerSample"))),
        ("channels", audio.and_then(|a| a.get("audioChannels"))),
    ] {
        match source {
            Some(value) if !value.is_null() && value.as_str() != Some("") => {
                playing.insert(key.to_string(), value.clone());
            }
            _ => {}
        }
    }

    json!({
        "play_status": play_status,
        "state": state.get("state"),
        "position_s": (position_ms + 500) / 1000,
        "duration_s": (duration_ms + 500) / 1000,
        "playing": Value::Object(playing),
        "output_format": {
            "codec": output.and_then(|o| o.get("outPutDecodec")),
            "sample_rate": output.and_then(|o| o.get("outPutSampleRate")),
        },
        "volume": {
            "value": volume.and_then(|v| v.get("currenttVolume")),
            "min": volume.and_then(|v| v.get("minVolume")),
            "max": volume.and_then(|v| v.get("maxVolume")),
            "display": volume.and_then(|v| v.get("display")),
            "is_mute": volume.and_then(|v| v.get("isMute")),
            "enabled": volume.and_then(|v| v.get("isVolumeEnable")),
            "locked": volume.and_then(|v| v.get("isLock")),
        },
        "dsp_active": state.get("dspActive"),
        "eq_active": state.get("eqActive"),
    })
}
