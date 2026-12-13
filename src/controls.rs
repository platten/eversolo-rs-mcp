//! Task 2 write engine: per-device controls, typed local policy and safe transport.
//!
//! Self-contained on purpose: this module compiles and is exercised by
//! `tests/controls.rs` (via `#[path]`) before `src/device.rs`, `src/tools.rs`
//! and `src/main.rs` wiring land.
//!
//! Design rules from the spec:
//! - One `Controls` per device. An internal lock serializes each device's
//!   read-check-write-reconcile sequences across preflight, dispatch and
//!   reconciliation; duplicate aliases of one address share one `Controls`.
//! - Writes fail closed. Commands outside the locally configured, verified
//!   allowlist, identity drift, unsafe volume, missing single-use owner
//!   approval for disruptive power, and capability tags the device does not
//!   report are denied before or without writes.
//! - Transport is reqwest against fixed addresses only: no proxies, no
//!   redirects, bounded connect/total timeout, bounded response body.
//! - Every write is reconciled by readback. Uncertain failures (timeout,
//!   lost connection) are reconciled with one readback instead of being
//!   replayed, so a lost reply never causes a repeated toggle.
#![allow(dead_code)] // Consumed by tests here and by src/tools.rs after wiring.

use std::collections::HashMap;
use std::fmt;
use std::net::{IpAddr, UdpSocket};
use std::sync::Mutex as StdMutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use reqwest::redirect::Policy as RedirectPolicy;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::Mutex;

// --- bounds ---------------------------------------------------------------------------

/// Device HTTP API port (reference server default).
pub const DEFAULT_PORT: u16 = 9529;
/// Wake-on-LAN broadcast address when the config does not override it.
pub const DEFAULT_BROADCAST: &str = "255.255.255.255";
/// Reads and writes share the 4 s deadline established in Task 1.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(4);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
/// Response bodies are capped at 1 MiB, matching the read-side bound.
const MAX_BODY: usize = 1024 * 1024;
const WOL_PORTS: [u16; 2] = [9, 7];
/// A seek readback within this many milliseconds of the target counts as verified.
const SEEK_TOLERANCE_MS: i64 = 2_000;
/// Fresh single-use window for owner approvals. Agent flags cannot prove
/// human consent, so a grant only authorizes one matching action inside it.
const APPROVAL_TTL: Duration = Duration::from_secs(60);
/// One VolumeUp/VolumeDown key press moves the device by this many steps
/// (reference server: "up/down = 1 dB = 2 steps").
const KEY_VOLUME_STEP: i64 = 2;
/// Documented device scale: 0..=200, 0.5 dB per step, 200 = 0 dB.
pub const VOLUME_MAX: i32 = 200;
const VOLUME_SCALE: &str = "scale 0-200, 0.5 dB per step, 200 = 0 dB";

// --- fixed endpoints (from ref-eversolo-mcp/server.py, verified on DMP-A6 1.6.15) --------

const GET_MODEL: &str = "/ZidooControlCenter/getModel";
const GET_STATE: &str = "/ZidooMusicControl/v2/getState";
const GET_IO: &str = "/ZidooMusicControl/v2/getInputAndOutputList";
const GET_POWER_OPTION: &str = "/ZidooMusicControl/v2/getPowerOption";
const PLAY_OR_PAUSE: &str = "/ZidooMusicControl/v2/playOrPause";
const PLAY_NEXT: &str = "/ZidooMusicControl/v2/playNext";
const PLAY_LAST: &str = "/ZidooMusicControl/v2/playLast";
const SEEK_TO: &str = "/ZidooMusicControl/v2/seekTo";
const SET_VOLUME: &str = "/ZidooMusicControl/v2/setDevicesVolume";
const SET_MUTE: &str = "/ZidooMusicControl/v2/setMuteVolume";
const SET_INPUT: &str = "/ZidooMusicControl/v2/setInputList";
const SET_OUTPUT: &str = "/ZidooMusicControl/v2/setOutInputList";
const SET_POWER_OPTION: &str = "/ZidooMusicControl/v2/setPowerOption";
const SEND_KEY: &str = "/ZidooControlCenter/RemoteControl/sendkey";
const SET_SCREEN_BRIGHTNESS: &str = "/SystemSettings/displaySettings/setScreenBrightness";
const SET_KNOB_BRIGHTNESS: &str = "/SystemSettings/displaySettings/setKnobBrightness";
const SET_VU_MODE: &str = "/SystemSettings/displaySettings/setVUMode";
const SET_SP_PLAY_MODE: &str = "/SystemSettings/displaySettings/setSpPlayModeList";

/// Screen-off wording the menu offers while the screen is on (reference
/// server: the menu offers "turn screen off" while it is on).
const SCREEN_OFF_WORDS: [&str; 4] = ["關閉", "关闭", "off", "aus"];

// --- command surface ----------------------------------------------------------------------

/// Command families gated by the local allowlist. A command may write only
/// when its kind appears in [`ControlsConfig::allow`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CommandKind {
    PlayPause,
    Next,
    Previous,
    Seek,
    VolumeSet,
    VolumeUp,
    VolumeDown,
    Mute,
    Unmute,
    SetInput,
    SetOutput,
    ScreenOn,
    ScreenOff,
    ScreenBrightness,
    KnobBrightness,
    VuMode,
    SpectrumMode,
    Standby,
    Shutdown,
    Reboot,
    Wake,
}

impl CommandKind {
    /// Every kind this module can dispatch, in tool-registration order.
    pub const ALL: &'static [CommandKind] = &[
        CommandKind::PlayPause,
        CommandKind::Next,
        CommandKind::Previous,
        CommandKind::Seek,
        CommandKind::VolumeSet,
        CommandKind::VolumeUp,
        CommandKind::VolumeDown,
        CommandKind::Mute,
        CommandKind::Unmute,
        CommandKind::SetInput,
        CommandKind::SetOutput,
        CommandKind::ScreenOn,
        CommandKind::ScreenOff,
        CommandKind::ScreenBrightness,
        CommandKind::KnobBrightness,
        CommandKind::VuMode,
        CommandKind::SpectrumMode,
        CommandKind::Standby,
        CommandKind::Shutdown,
        CommandKind::Reboot,
        CommandKind::Wake,
    ];
}

impl fmt::Display for CommandKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let name = serde_json::to_string(self).expect("CommandKind serializes to a string");
        f.write_str(name.trim_matches('"'))
    }
}

/// A control request with its parameters.
///
/// Internally tagged on `"action"`, so flat MCP tool arguments deserialize
/// directly: `{"action": "volume_set", "value": 120}`. A sibling `"device"`
/// key is ignored by serde.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum Command {
    PlayPause,
    Next,
    Previous,
    Seek { seconds: f64 },
    VolumeSet { value: i32 },
    VolumeUp,
    VolumeDown,
    Mute,
    Unmute,
    SetInput { source: String },
    SetOutput { output: String },
    ScreenOn,
    ScreenOff,
    ScreenBrightness { value: i32 },
    KnobBrightness { value: i32 },
    VuMode { index: i32 },
    SpectrumMode { index: i32 },
    Standby,
    Shutdown,
    Reboot,
    Wake,
}

impl Command {
    pub fn kind(&self) -> CommandKind {
        match self {
            Command::PlayPause => CommandKind::PlayPause,
            Command::Next => CommandKind::Next,
            Command::Previous => CommandKind::Previous,
            Command::Seek { .. } => CommandKind::Seek,
            Command::VolumeSet { .. } => CommandKind::VolumeSet,
            Command::VolumeUp => CommandKind::VolumeUp,
            Command::VolumeDown => CommandKind::VolumeDown,
            Command::Mute => CommandKind::Mute,
            Command::Unmute => CommandKind::Unmute,
            Command::SetInput { .. } => CommandKind::SetInput,
            Command::SetOutput { .. } => CommandKind::SetOutput,
            Command::ScreenOn => CommandKind::ScreenOn,
            Command::ScreenOff => CommandKind::ScreenOff,
            Command::ScreenBrightness { .. } => CommandKind::ScreenBrightness,
            Command::KnobBrightness { .. } => CommandKind::KnobBrightness,
            Command::VuMode { .. } => CommandKind::VuMode,
            Command::SpectrumMode { .. } => CommandKind::SpectrumMode,
            Command::Standby => CommandKind::Standby,
            Command::Shutdown => CommandKind::Shutdown,
            Command::Reboot => CommandKind::Reboot,
            Command::Wake => CommandKind::Wake,
        }
    }
}

// --- configuration ----------------------------------------------------------------------------

/// Expected device identity. Writes are denied when the device reports
/// something else: firmware drift invalidates write permissions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceIdentity {
    pub model: String,
    pub firmware: String,
}

/// Local, non-overridable volume safety limits. No tool flag relaxes these.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VolumePolicy {
    /// Highest volume index this deployment allows (device scale max is 200).
    pub ceiling: i32,
    /// Most steps one `volume_set` call may raise the level by.
    pub max_step_up: i32,
}

/// Wake-on-LAN settings; only configured MACs are woken.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WolConfig {
    pub mac: String,
    /// Broadcast address; defaults to [`DEFAULT_BROADCAST`].
    #[serde(default)]
    pub broadcast: Option<String>,
}

/// Everything the write engine needs about one device.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ControlsConfig {
    pub host: String,
    #[serde(default = "default_port")]
    pub port: u16,
    /// Identity the device must report for writes to be permitted.
    pub identity: DeviceIdentity,
    /// Local volume ceilings and step limits.
    pub volume: VolumePolicy,
    /// Verified action allowlist: only these command kinds may write.
    pub allow: Vec<CommandKind>,
    #[serde(default)]
    pub wol: Option<WolConfig>,
    /// Permissive/test mode: disables the allowlist, exclusivity, power-approval
    /// and input/output safety gates for this device.
    #[serde(default)]
    pub permissive: bool,
}

fn default_port() -> u16 {
    DEFAULT_PORT
}

impl ControlsConfig {
    /// Validate fixed invariants so bad policy fails at construction.
    fn validate(&self) -> Result<(), ControlError> {
        if self.host.trim().is_empty() {
            return Err(ControlError::Setup("host must not be empty".into()));
        }
        if !(0..=VOLUME_MAX).contains(&self.volume.ceiling) {
            return Err(ControlError::Setup(format!(
                "volume ceiling {} outside 0-{}",
                self.volume.ceiling, VOLUME_MAX
            )));
        }
        if self.volume.max_step_up < 0 {
            return Err(ControlError::Setup("negative max_step_up".into()));
        }
        if let Some(wol) = &self.wol {
            parse_mac(&wol.mac).map_err(ControlError::Setup)?;
        }
        Ok(())
    }
}

// --- results -----------------------------------------------------------------------------------

/// The result of an executed command.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum Outcome {
    /// The write was sent and a readback confirmed the effect.
    Verified { detail: Value },
    /// The write was sent but the effect could not be confirmed, or the
    /// device offers no verified readback endpoint for it.
    Unverified { detail: Value },
}

impl Outcome {
    fn verified(detail: Value) -> Outcome {
        Outcome::Verified { detail }
    }
    fn unverified(detail: Value) -> Outcome {
        Outcome::Unverified { detail }
    }
    pub fn is_verified(&self) -> bool {
        matches!(self, Outcome::Verified { .. })
    }
}

/// Anticipated failures, each with a stable MCP category string.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "category", rename_all = "snake_case")]
pub enum ControlError {
    /// Could not reach the device (also while a device sleeps).
    Offline {
        message: String,
    },
    Timeout,
    /// A 3xx response; redirects are never followed.
    Redirect {
        path: String,
    },
    TooLarge {
        path: String,
    },
    Malformed {
        path: String,
    },
    Http {
        path: String,
        status: u16,
    },
    /// Rejected by local policy: identity drift, unsafe volume, no approval.
    Denied {
        kind: CommandKind,
        reason: String,
    },
    /// The command is not in this device's verified allowlist.
    Unsupported {
        kind: CommandKind,
    },
    /// Construction-time configuration problem.
    Setup(String),
}

impl ControlError {
    /// Stable category for MCP tool results, matching the Task 1 vocabulary.
    pub fn category(&self) -> &'static str {
        match self {
            ControlError::Offline { .. } => "offline",
            ControlError::Timeout => "timeout",
            ControlError::Redirect { .. } => "redirect",
            ControlError::TooLarge { .. } => "too_large",
            ControlError::Malformed { .. } => "malformed",
            ControlError::Http { .. } => "http",
            ControlError::Denied { .. } => "denied",
            ControlError::Unsupported { .. } => "unsupported",
            ControlError::Setup(_) => "setup",
        }
    }

    pub fn message(&self) -> String {
        match self {
            ControlError::Offline { message } => format!("device offline: {message}"),
            ControlError::Timeout => "device timed out; it may be off or in standby".into(),
            ControlError::Redirect { path } => {
                format!("refused redirect from {path}; redirects are disabled")
            }
            ControlError::TooLarge { path } => {
                format!("response from {path} exceeds {MAX_BODY} bytes")
            }
            ControlError::Malformed { path } => format!("malformed response from {path}"),
            ControlError::Http { path, status } => format!("{path} returned HTTP {status}"),
            ControlError::Denied { kind, reason } => format!("{kind}: {reason}"),
            ControlError::Unsupported { kind } => {
                format!("{kind} is not in the verified allowlist for this device")
            }
            ControlError::Setup(reason) => format!("invalid configuration: {reason}"),
        }
    }

    /// True when the request was probably delivered but the reply was lost,
    /// so the write must be reconciled rather than replayed.
    fn uncertain(&self) -> bool {
        matches!(self, ControlError::Timeout | ControlError::Offline { .. })
    }
}

impl fmt::Display for ControlError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message())
    }
}

// --- device state shapes -------------------------------------------------------------------------

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct State {
    #[serde(default)]
    volume_data: Option<VolumeData>,
    #[serde(default)]
    ever_solo_play_info: Option<PlayInfo>,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct VolumeData {
    /// Device spelling (yes, "currenttVolume").
    #[serde(rename = "currenttVolume")]
    current_volume: Option<i32>,
    #[serde(rename = "maxVolume")]
    max_volume: Option<i32>,
    #[serde(default, rename = "isMute")]
    is_mute: Option<bool>,
}

impl State {
    fn current_volume(&self) -> Option<i32> {
        self.volume_data.as_ref().and_then(|v| v.current_volume)
    }
    fn is_mute(&self) -> Option<bool> {
        self.volume_data.as_ref().and_then(|v| v.is_mute)
    }
    fn play_status(&self) -> Option<i32> {
        self.ever_solo_play_info
            .as_ref()
            .and_then(|p| p.play_status)
    }
    fn current_position(&self) -> Option<i64> {
        self.ever_solo_play_info
            .as_ref()
            .and_then(|p| p.current_position)
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PlayInfo {
    #[serde(default)]
    play_status: Option<i32>,
    #[serde(default)]
    current_position: Option<i64>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct IoList {
    #[serde(default)]
    input_index: Option<i32>,
    #[serde(default)]
    input_data: Vec<IoEntry>,
    #[serde(default)]
    output_index: Option<i32>,
    #[serde(default)]
    output_data: Vec<IoEntry>,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct IoEntry {
    #[serde(default)]
    tag: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    enable: Option<Value>,
}

impl IoEntry {
    /// Newer firmware reports `enable` as bool, older firmware used 1.
    /// A missing `enable` does not count as enabled (reference behavior).
    fn is_enabled(&self) -> bool {
        match &self.enable {
            Some(Value::Bool(true)) => true,
            Some(Value::Number(n)) => n.as_i64() == Some(1),
            _ => false,
        }
    }
}

/// Whether a `getPowerOption` entry offers "turn screen off" while the screen
/// is on (reference-server heuristic).
fn entry_offers_screen_off(entry: &Value) -> bool {
    entry.get("tag").and_then(Value::as_str) == Some("screen")
        && entry
            .get("name")
            .and_then(Value::as_str)
            .map(|name| {
                let lowered = name.to_lowercase();
                SCREEN_OFF_WORDS.iter().any(|w| lowered.contains(w))
            })
            .unwrap_or(false)
}

/// Find an entry by exact tag (case- and slash-insensitive) or by a name
/// fragment with exactly one hit; returns the index within the candidate pool
/// (enabled-only for outputs, as the device expects).
fn pick_option(
    entries: &[IoEntry],
    key: &str,
    only_enabled: bool,
    kind: CommandKind,
    what: &str,
) -> Result<(usize, IoEntry), ControlError> {
    let pool: Vec<IoEntry> = entries
        .iter()
        .filter(|e| !only_enabled || e.is_enabled())
        .cloned()
        .collect();
    if pool.is_empty() {
        return Err(ControlError::Denied {
            kind,
            reason: format!("device reports no {what} options"),
        });
    }
    let normalize = |s: &str| s.to_lowercase().replace('/', "");
    let k = normalize(key.trim());
    if let Some((i, e)) = pool
        .iter()
        .enumerate()
        .find(|(_, e)| e.tag.as_deref().map(normalize).as_deref() == Some(k.as_str()))
    {
        return Ok((i, e.clone()));
    }
    let hits: Vec<(usize, IoEntry)> = pool
        .iter()
        .enumerate()
        .filter(|(_, e)| {
            !k.is_empty()
                && e.name
                    .as_deref()
                    .map(|n| n.to_lowercase().contains(&k))
                    .unwrap_or(false)
        })
        .map(|(i, e)| (i, e.clone()))
        .collect();
    if hits.len() == 1 {
        return Ok(hits.into_iter().next().expect("one hit"));
    }
    let options: Vec<String> = pool
        .iter()
        .map(|e| format!("{:?}={:?}", e.tag, e.name))
        .collect();
    Err(ControlError::Denied {
        kind,
        reason: format!(
            "no unique {what} match for {key:?}; options: {}",
            options.join(", ")
        ),
    })
}

/// Parse a MAC address like "AA:BB:CC:DD:EE:FF" (or "aa-bb-...") into 12 bytes.
fn parse_mac(mac: &str) -> Result<[u8; 6], String> {
    let hex: String = mac
        .chars()
        .filter(|c| !c.is_whitespace() && *c != ':' && *c != '-')
        .collect();
    if hex.len() != 12 {
        return Err(format!("MAC {mac:?} is not 12 hex digits"));
    }
    let mut bytes = [0u8; 6];
    for (i, byte) in bytes.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16)
            .map_err(|_| format!("MAC {mac:?} contains non-hex characters"))?;
    }
    Ok(bytes)
}

pub(crate) fn wol_packet(mac: &str) -> Result<Vec<u8>, String> {
    let bytes = parse_mac(mac)?;
    let mut packet = vec![0xFF; 6];
    for _ in 0..16 {
        packet.extend_from_slice(&bytes);
    }
    Ok(packet)
}

/// Extract a query parameter value from a request target like "/a/b?x=1&y=2".
pub(crate) fn query_param(path: &str, key: &str) -> Option<String> {
    path.split_once('?')?.1.split('&').find_map(|pair| {
        let (k, v) = pair.split_once('=')?;
        (k == key).then(|| v.to_string())
    })
}

// --- the write engine ------------------------------------------------------------------------------

/// Per-device write engine. Share one instance per device address; every
/// [`Controls::execute`] call on it is serialized, including preflight reads,
/// dispatch and reconciliation.
pub struct Controls {
    client: reqwest::Client,
    base: String,
    config: ControlsConfig,
    /// Serializes read-check-write-reconcile per device.
    lock: Mutex<()>,
    /// Single-use owner approvals for disruptive power actions.
    approvals: StdMutex<HashMap<CommandKind, (u64, Instant, Duration)>>,
    next_approval: AtomicU64,
    /// Deployment claim: the device enforces single-controller access or
    /// offers conditional writes. State-dependent gain writes need it.
    exclusive: bool,
}

/// Opaque single-use owner approval for a disruptive power action.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Approval(u64);

impl Controls {
    /// Build the engine for one device; validates config invariants and
    /// builds the no-proxy, no-redirect, bounded client.
    pub fn new(config: ControlsConfig) -> Result<Controls, ControlError> {
        config.validate()?;
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(RedirectPolicy::none())
            // Writes are mutation GETs: never replay one over a recycled
            // pooled connection, or a lost reply could toggle twice.
            .pool_max_idle_per_host(0)
            // And never retry a delivered-but-unanswered mutation at all.
            .retry(reqwest::retry::never())
            .timeout(REQUEST_TIMEOUT)
            .connect_timeout(CONNECT_TIMEOUT)
            .user_agent(concat!("eversolo-rs-mcp/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|e| ControlError::Setup(format!("http client: {e}")))?;
        // Only IP literals are reachable (config validates before this);
        // IPv6 literals need brackets or the URL is invalid.
        let base = match config.host.parse::<IpAddr>() {
            Ok(IpAddr::V6(_)) => format!("http://[{}]:{}", config.host, config.port),
            Ok(IpAddr::V4(_)) => format!("http://{}:{}", config.host, config.port),
            Err(_) => {
                return Err(ControlError::Setup(format!(
                    "host {:?} is not an IP literal",
                    config.host
                )));
            }
        };
        Ok(Controls {
            client,
            base,
            // Permissive mode is the configuration source that proves
            // exclusivity; production stays false unless a device opts in.
            // Read before `config` is moved into the struct below.
            exclusive: config.permissive,
            config,
            lock: Mutex::new(()),
            approvals: StdMutex::new(HashMap::new()),
            next_approval: AtomicU64::new(0),
        })
    }

    pub fn config(&self) -> &ControlsConfig {
        &self.config
    }

    /// Deployment guarantee for state-dependent gain writes: the device
    /// enforces single-controller access or offers conditional writes.
    /// Absent it, [`CommandKind::VolumeSet`], `VolumeUp`, `Unmute`,
    /// `SetInput` and `SetOutput` are denied; unconditional mutations (mute,
    /// volume down, display and verified transport) stay available.
    /// `SetInput` denies even with exclusivity until authoritative
    /// destination-gain evidence for the source transition exists.
    ///
    /// Test-only for now: production asserts nothing locally, so the gated
    /// actions deny until a configuration source proves exclusivity.
    #[cfg(test)]
    pub fn require_exclusive_access(mut self, exclusive: bool) -> Controls {
        self.exclusive = exclusive;
        self
    }

    fn require_exclusive(&self, kind: CommandKind) -> Result<(), ControlError> {
        if self.exclusive {
            Ok(())
        } else {
            Err(ControlError::Denied {
                kind,
                reason: "state-dependent gain needs device-enforced exclusion or conditional writes; this deployment claims neither"
                    .into(),
            })
        }
    }

    /// The owner (outside agent control) grants a fresh single-use approval
    /// for a disruptive power action, valid for [`APPROVAL_TTL`]. Granting
    /// again replaces the old ticket; the ticket is consumed by the next
    /// matching [`Controls::execute`] inside its window.
    pub fn grant_approval(&self, kind: CommandKind) -> Approval {
        self.grant_approval_with(kind, APPROVAL_TTL)
    }

    /// Grant an approval with an explicit freshness window (tests use a
    /// zero window to prove expiry).
    pub fn grant_approval_with(&self, kind: CommandKind, ttl: Duration) -> Approval {
        let id = self.next_approval.fetch_add(1, Ordering::SeqCst) + 1;
        self.approvals
            .lock()
            .expect("approvals mutex uncontended")
            .insert(kind, (id, Instant::now(), ttl));
        Approval(id)
    }

    fn consume_approval(&self, kind: CommandKind) -> bool {
        self.approvals
            .lock()
            .expect("approvals mutex uncontended")
            .remove(&kind)
            .is_some_and(|(_, granted, ttl)| granted.elapsed() <= ttl)
    }

    /// Execute one command under this device's lock.
    pub async fn execute(&self, command: Command) -> Result<Outcome, ControlError> {
        let kind = command.kind();
        if !self.config.permissive && !self.config.allow.contains(&kind) {
            return Err(ControlError::Unsupported { kind });
        }
        let _guard = self.lock.lock().await;
        match command {
            Command::Wake => self.wake(kind).await,
            cmd => self.checked_write(cmd, kind).await,
        }
    }

    // -- preflight ------------------------------------------------------------------------------

    /// Identity gate: the device must report the configured model and
    /// firmware, otherwise every write is denied (zero writes on drift).
    async fn check_identity(&self, kind: CommandKind) -> Result<(), ControlError> {
        let model = self.get_json(GET_MODEL).await?;
        let got = (
            model.get("model").and_then(Value::as_str),
            model.get("firmware").and_then(Value::as_str),
        );
        match got {
            (Some(m), Some(f))
                if m == self.config.identity.model && f == self.config.identity.firmware =>
            {
                Ok(())
            }
            _ => Err(ControlError::Denied {
                kind,
                reason: format!(
                    "identity drift: device reports {:?}/{:?}, config expects {:?}/{:?}",
                    got.0, got.1, self.config.identity.model, self.config.identity.firmware
                ),
            }),
        }
    }

    async fn checked_write(
        &self,
        command: Command,
        kind: CommandKind,
    ) -> Result<Outcome, ControlError> {
        self.check_identity(kind).await?;
        match command {
            Command::PlayPause => self.transport(kind, PLAY_OR_PAUSE).await,
            Command::Next => self.transport(kind, PLAY_NEXT).await,
            Command::Previous => self.transport(kind, PLAY_LAST).await,
            Command::Seek { seconds } => self.seek(kind, seconds).await,
            Command::VolumeSet { value } => self.volume_set(kind, value).await,
            Command::VolumeUp => self.volume_key(kind, "Key.VolumeUp").await,
            Command::VolumeDown => self.volume_key(kind, "Key.VolumeDown").await,
            Command::Mute => self.set_mute(kind, true).await,
            Command::Unmute => self.set_mute(kind, false).await,
            Command::SetInput { source } => self.set_io(kind, &source, false).await,
            Command::SetOutput { output } => self.set_io(kind, &output, true).await,
            Command::ScreenOn => self.screen(kind, true).await,
            Command::ScreenOff => self.screen(kind, false).await,
            Command::ScreenBrightness { value } => {
                self.display_write(
                    kind,
                    SET_SCREEN_BRIGHTNESS,
                    value,
                    0,
                    115,
                    "screen brightness",
                )
                .await
            }
            Command::KnobBrightness { value } => {
                self.display_write(kind, SET_KNOB_BRIGHTNESS, value, 0, 255, "knob brightness")
                    .await
            }
            Command::VuMode { index } => {
                self.display_write(kind, SET_VU_MODE, index, 0, 99, "VU style index")
                    .await
            }
            Command::SpectrumMode { index } => {
                self.display_write(kind, SET_SP_PLAY_MODE, index, 0, 99, "spectrum style index")
                    .await
            }
            Command::Standby => self.power(kind, "standby").await,
            Command::Shutdown => self.power(kind, "poweroff").await,
            Command::Reboot => self.power(kind, "reboot").await,
            Command::Wake => unreachable!("Wake handled before the identity gate"),
        }
    }

    // -- transport --------------------------------------------------------------------------------

    /// play/pause toggles: reconcile the observed status instead of replaying.
    async fn transport(&self, kind: CommandKind, path: &str) -> Result<Outcome, ControlError> {
        let before_status = self.state().await.ok().and_then(|s| s.play_status());
        let write = self.send(path, &[]).await;
        match (&write, before_status) {
            (Err(e), _) if !e.uncertain() => Err(e.clone()),
            _ => {
                let after_status = self.state().await.ok().and_then(|s| s.play_status());
                match (before_status, after_status) {
                    (Some(b), Some(a)) if a != b => Ok(Outcome::verified(json!({
                        "action": kind.to_string(),
                        "reconciled": write.is_err(),
                        "play_status_before": b,
                        "play_status_after": a,
                    }))),
                    _ => Ok(Outcome::unverified(json!({
                        "action": kind.to_string(),
                        "reconciled": write.is_err(),
                        "play_status_before": before_status,
                        "play_status_after": after_status,
                        "note": "play status did not observably change",
                    }))),
                }
            }
        }
    }

    async fn seek(&self, kind: CommandKind, seconds: f64) -> Result<Outcome, ControlError> {
        if !seconds.is_finite() || seconds < 0.0 {
            return Err(ControlError::Denied {
                kind,
                reason: format!("seek needs a finite number of seconds >= 0, got {seconds}"),
            });
        }
        // Saturating cast: absurd second values clamp instead of wrapping.
        let ms = (seconds * 1000.0).round() as i64;
        let write = self.send(SEEK_TO, &[("time", ms.to_string())]).await;
        self.propagate(&write)?;
        let position = self.state().await.ok().and_then(|s| s.current_position());
        match position {
            Some(pos) if (pos as i128 - ms as i128).abs() <= SEEK_TOLERANCE_MS as i128 => {
                Ok(Outcome::verified(json!({
                    "seek_ms": ms,
                    "position_ms": pos,
                    "reconciled": write.is_err(),
                })))
            }
            _ => Ok(Outcome::unverified(json!({
                "seek_ms": ms,
                "position_ms": position,
                "reconciled": write.is_err(),
                "note": "position readback did not confirm the seek",
            }))),
        }
    }

    // -- volume -------------------------------------------------------------------------------------

    /// Local ceiling and single-call step limit; no agent override exists.
    fn check_volume_target(
        &self,
        current: i32,
        target: i32,
        device_max: Option<i32>,
    ) -> Result<(), ControlError> {
        let cap = device_max
            .unwrap_or(VOLUME_MAX)
            .min(self.config.volume.ceiling);
        if !(0..=VOLUME_MAX).contains(&target) {
            return Err(ControlError::Denied {
                kind: CommandKind::VolumeSet,
                reason: format!("volume {target} outside the 0-{VOLUME_MAX} scale"),
            });
        }
        if target > self.config.volume.ceiling {
            return Err(ControlError::Denied {
                kind: CommandKind::VolumeSet,
                reason: format!(
                    "volume {target} exceeds the local ceiling {}",
                    self.config.volume.ceiling
                ),
            });
        }
        if target > cap {
            return Err(ControlError::Denied {
                kind: CommandKind::VolumeSet,
                reason: format!("volume {target} exceeds the device maximum {cap}"),
            });
        }
        let jump = i64::from(target) - i64::from(current);
        if jump > i64::from(self.config.volume.max_step_up) {
            return Err(ControlError::Denied {
                kind: CommandKind::VolumeSet,
                reason: format!(
                    "raising {current} to {target} is {jump} steps, above the limit of {}; lower first or step up repeatedly",
                    self.config.volume.max_step_up
                ),
            });
        }
        Ok(())
    }

    async fn volume_set(&self, kind: CommandKind, value: i32) -> Result<Outcome, ControlError> {
        self.require_exclusive(kind)?;
        let state = self.state().await?;
        let current = state.current_volume().ok_or_else(|| ControlError::Denied {
            kind,
            reason: "device does not report the current volume; can't check the jump".into(),
        })?;
        let device_max = state.volume_data.as_ref().and_then(|v| v.max_volume);
        self.check_volume_target(current, value, device_max)?;
        let write = self
            .send(SET_VOLUME, &[("volume", value.to_string())])
            .await;
        self.propagate(&write)?;
        let after = self.state().await.ok().and_then(|s| s.current_volume());
        let detail = json!({
            "before": current,
            "after": after,
            "scale": VOLUME_SCALE,
            "reconciled": write.is_err(),
        });
        if after == Some(value) {
            Ok(Outcome::verified(detail))
        } else {
            Ok(Outcome::unverified(detail))
        }
    }

    async fn volume_key(&self, kind: CommandKind, key: &str) -> Result<Outcome, ControlError> {
        let raising = key == "Key.VolumeUp";
        if raising {
            // The raw up key would bypass the step policy, so the projection
            // is proven before dispatch: one press is KEY_VOLUME_STEP steps.
            self.require_exclusive(kind)?;
            if KEY_VOLUME_STEP > i64::from(self.config.volume.max_step_up) {
                return Err(ControlError::Denied {
                    kind,
                    reason: format!(
                        "one volume-up press is {KEY_VOLUME_STEP} steps, above the step limit of {}",
                        self.config.volume.max_step_up
                    ),
                });
            }
        }
        let before = self.state().await.ok().and_then(|s| s.current_volume());
        if raising {
            let current = before.ok_or_else(|| ControlError::Denied {
                kind,
                reason:
                    "device does not report the current volume; can't prove the up-step is safe"
                        .into(),
            })?;
            let projected = i64::from(current) + KEY_VOLUME_STEP;
            if projected > i64::from(self.config.volume.ceiling) {
                return Err(ControlError::Denied {
                    kind,
                    reason: format!(
                        "volume up would reach {projected}, above the local ceiling {}",
                        self.config.volume.ceiling
                    ),
                });
            }
        }
        let write = self.send(SEND_KEY, &[("key", key.to_string())]).await;
        self.propagate(&write)?;
        let after = self.state().await.ok().and_then(|s| s.current_volume());
        let detail = json!({
            "command": kind.to_string(),
            "action": key,
            "before": before,
            "after": after,
            "scale": VOLUME_SCALE,
            "reconciled": write.is_err(),
        });
        match (before, after) {
            (Some(b), Some(a)) if a != b => Ok(Outcome::verified(detail)),
            _ => Ok(Outcome::unverified(json!({
                "command": kind.to_string(),
                "action": key,
                "before": before,
                "after": after,
                "scale": VOLUME_SCALE,
                "reconciled": write.is_err(),
                "note": "volume did not observably change (already at a limit?)",
            }))),
        }
    }

    /// Mute is always safe. Unmute is gated on the resulting level: the device
    /// reports 0 while muted, so the real level only becomes visible after the
    /// write and is compared against the local ceiling.
    async fn set_mute(&self, kind: CommandKind, mute: bool) -> Result<Outcome, ControlError> {
        if !mute && !self.config.permissive {
            // Nothing cached proves the hidden level: the device reports 0
            // while muted and may have been edited externally. Only a fresh,
            // device-reported unmuted level is authoritative evidence.
            // The permissive test flag waives this evidence gate like the
            // other safety gates; the post-write ceiling report below still
            // flags an over-ceiling unmute level.
            self.require_exclusive(kind)?;
            let state = self.state().await?;
            match state.is_mute() {
                Some(false) => {
                    let level = state.current_volume().ok_or_else(|| ControlError::Denied {
                        kind,
                        reason: "device reports no volume; the unmute level is unprovable".into(),
                    })?;
                    if level > self.config.volume.ceiling {
                        return Err(ControlError::Denied {
                            kind,
                            reason: format!(
                                "unmute would reveal level {level}, above the local ceiling {}",
                                self.config.volume.ceiling
                            ),
                        });
                    }
                }
                _ => return Err(ControlError::Denied {
                    kind,
                    reason:
                        "no authoritative unmuted level from the device; unmute safety cannot be proven"
                            .into(),
                }),
            }
        }
        let write = self
            .send(
                SET_MUTE,
                &[("isMute", if mute { "1" } else { "0" }.to_string())],
            )
            .await;
        self.propagate(&write)?;
        let after = self.state().await.ok();
        let is_mute = after.as_ref().and_then(|s| s.is_mute());
        match is_mute {
            Some(actual) if actual == mute => {
                let mut detail = json!({
                    "command": kind.to_string(),
                    "is_mute": actual,
                    "reconciled": write.is_err(),
                    "scale": VOLUME_SCALE,
                });
                if !mute {
                    let volume = after.as_ref().and_then(|s| s.current_volume());
                    let over = volume.map(|v| v > self.config.volume.ceiling);
                    detail["volume_after"] = json!(volume);
                    detail["ceiling"] = json!(self.config.volume.ceiling);
                    detail["over_ceiling"] = json!(over);
                    if over == Some(true) {
                        detail["note"] = json!(format!(
                            "unmuted level {volume:?} exceeds the local ceiling {}; lower it",
                            self.config.volume.ceiling
                        ));
                    }
                }
                Ok(Outcome::verified(detail))
            }
            _ => Ok(Outcome::unverified(json!({
                "command": kind.to_string(),
                "is_mute": is_mute,
                "reconciled": write.is_err(),
                "note": "mute state readback did not confirm the write",
            }))),
        }
    }

    // -- input / output ------------------------------------------------------------------------------

    async fn set_io(
        &self,
        kind: CommandKind,
        key: &str,
        only_enabled: bool,
    ) -> Result<Outcome, ControlError> {
        let io: IoList = self.get_struct(GET_IO).await?;
        let (entries, path, what) = if only_enabled {
            (&io.output_data, SET_OUTPUT, "output")
        } else {
            (&io.input_data, SET_INPUT, "input")
        };
        let (index, entry) = pick_option(entries, key, only_enabled, kind, what)?;
        if only_enabled {
            // Routing can change the level reaching headphones or speakers,
            // and no verified API reports a per-output level: the current
            // volume is not evidence of the destination gain. While muted the
            // device itself proves zero audible gain. Permissive mode waives
            // the gain-evidence requirement for testing.
            if !self.config.permissive {
                self.require_exclusive(kind)?;
                let state = self.state().await?;
                if state.is_mute() != Some(true) {
                    return Err(ControlError::Denied {
                        kind,
                        reason: "no authoritative evidence for the destination gain while audible; output switching cannot be proven safe".into(),
                    });
                }
            }
        } else {
            // Inputs can switch DSP bindings, and nothing verified reports
            // the destination gain or the transition between sources: fail
            // closed before dispatch, muted or not, with no override.
            // Permissive mode waives this hard deny for testing.
            if !self.config.permissive {
                self.require_exclusive(kind)?;
                return Err(ControlError::Denied {
                    kind,
                    reason: "an input switch can rebind DSP, and no authoritative evidence covers the destination gain and the transition; input switching cannot be proven safe".into(),
                });
            }
        }
        let tag = entry.tag.clone().unwrap_or_default();
        let tag = tag.replace('/', "");
        let write = self
            .send(path, &[("tag", tag.clone()), ("index", index.to_string())])
            .await;
        self.propagate(&write)?;
        let after: Option<IoList> = self.get_struct::<IoList>(GET_IO).await.ok();
        let selected = after.as_ref().and_then(|io| match only_enabled {
            true => io.output_index,
            false => io.input_index,
        });
        // Routing can change the level reaching headphones or speakers: gate
        // the report on the resulting volume against the local ceiling.
        let volume = self.state().await.ok().and_then(|s| s.current_volume());
        let mut detail = json!({
            what: entry.name.clone().unwrap_or_else(|| tag.clone()),
            "tag": tag,
            "index": index,
            "reconciled": write.is_err(),
        });
        if selected == Some(index as i32) {
            detail["volume_after"] = json!(volume);
            detail["ceiling"] = json!(self.config.volume.ceiling);
            detail["over_ceiling"] = json!(volume.map(|v| v > self.config.volume.ceiling));
            Ok(Outcome::verified(detail))
        } else {
            detail["note"] = json!("io readback did not confirm the selection");
            Ok(Outcome::unverified(detail))
        }
    }

    // -- display -----------------------------------------------------------------------------------

    async fn screen(&self, kind: CommandKind, on: bool) -> Result<Outcome, ControlError> {
        let key = if on {
            "Key.Screen.ON"
        } else {
            "Key.Screen.OFF"
        };
        let write = self.send(SEND_KEY, &[("key", key.to_string())]).await;
        self.propagate(&write)?;
        let po: Option<Value> = self.get_json(GET_POWER_OPTION).await.ok();
        let screen_on: Option<bool> = po.as_ref().and_then(|po| {
            let entries = po.get("data")?.as_array()?;
            let entry = entries
                .iter()
                .find(|e| e.get("tag").and_then(Value::as_str) == Some("screen"))?;
            Some(entry_offers_screen_off(entry))
        });
        match screen_on {
            Some(actual) if actual == on => Ok(Outcome::verified(json!({
                "command": kind.to_string(),
                "screen_on": actual,
                "reconciled": write.is_err(),
            }))),
            observed => Ok(Outcome::unverified(json!({
                "command": kind.to_string(),
                "screen_on": observed,
                "reconciled": write.is_err(),
                "note": "screen state readback unavailable or unconfirmed",
            }))),
        }
    }

    /// Ranged display writes: the range is checked locally before any write;
    /// the device offers no verified getter for these, so results stay
    /// unverified by construction.
    async fn display_write(
        &self,
        kind: CommandKind,
        path: &str,
        value: i32,
        lo: i32,
        hi: i32,
        what: &str,
    ) -> Result<Outcome, ControlError> {
        if !(lo..=hi).contains(&value) {
            return Err(ControlError::Denied {
                kind,
                reason: format!("{what} {value} outside {lo}-{hi}"),
            });
        }
        self.send(path, &[("index", value.to_string())]).await?;
        Ok(Outcome::unverified(json!({
            "value": value,
            "note": "no verified readback endpoint for this setting",
        })))
    }

    // -- power ---------------------------------------------------------------------------------------

    /// Disruptive power: needs a fresh single-use owner approval, and the
    /// device must actually report the power tag (standby's tag is otherwise
    /// unverified). After the write the device may be unreachable, so the
    /// result is reported unverified unless the readback contradicts it.
    async fn power(&self, kind: CommandKind, tag: &str) -> Result<Outcome, ControlError> {
        if !self.config.permissive && !self.consume_approval(kind) {
            return Err(ControlError::Denied {
                kind,
                reason: "needs a fresh single-use owner approval for this device and action".into(),
            });
        }
        let po = self.get_json(GET_POWER_OPTION).await?;
        let tags: Vec<String> = po
            .get("data")
            .and_then(Value::as_array)
            .map(|entries| {
                entries
                    .iter()
                    .filter_map(|e| e.get("tag").and_then(Value::as_str).map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        if !tags.iter().any(|t| t == tag) {
            return Err(ControlError::Unsupported { kind });
        }
        let write = self
            .send(SET_POWER_OPTION, &[("tag", tag.to_string())])
            .await;
        self.propagate(&write)?;
        Ok(Outcome::unverified(json!({
            "action": kind.to_string(),
            "reconciled": write.is_err(),
            "note": "power action sent; the device may no longer be reachable",
        })))
    }

    // -- wake ------------------------------------------------------------------------------------------

    /// Wake-on-LAN: only configured MACs, and never reported as readiness.
    async fn wake(&self, kind: CommandKind) -> Result<Outcome, ControlError> {
        let wol = self
            .config
            .wol
            .as_ref()
            .ok_or_else(|| ControlError::Denied {
                kind,
                reason: "no Wake-on-LAN MAC configured for this device".into(),
            })?;
        let packet = wol_packet(&wol.mac).map_err(|e| ControlError::Denied { kind, reason: e })?;
        let broadcast = wol
            .broadcast
            .as_deref()
            .unwrap_or(DEFAULT_BROADCAST)
            .to_string();
        let socket = UdpSocket::bind("0.0.0.0:0")
            .map_err(|e| ControlError::Setup(format!("wake socket: {e}")))?;
        socket
            .set_broadcast(true)
            .map_err(|e| ControlError::Setup(format!("wake broadcast: {e}")))?;
        for port in WOL_PORTS {
            socket
                .send_to(&packet, (broadcast.as_str(), port))
                .map_err(|e| ControlError::Offline {
                    message: format!("wake-on-LAN to {broadcast}:{port}: {e}"),
                })?;
        }
        Ok(Outcome::verified(json!({
            "action": "wake",
            "sent": true,
            "online": Value::Null,
            "note": "Wake-on-LAN sent; readiness is unknown, re-check status in ~35 s",
        })))
    }

    // -- transport primitives ---------------------------------------------------------------------------

    /// GET a fixed path, bounding status, size and parse. Query params are
    /// part of the fixed request, never tool-supplied paths.
    async fn request(
        &self,
        path: &str,
        params: &[(&str, String)],
    ) -> Result<Vec<u8>, ControlError> {
        let url = format!("{}{}", self.base, path);
        let mut response = self
            .client
            .get(&url)
            .query(params)
            .send()
            .await
            .map_err(|e| {
                if e.is_timeout() {
                    ControlError::Timeout
                } else {
                    ControlError::Offline {
                        message: e.to_string(),
                    }
                }
            })?;
        let status = response.status();
        if status.as_u16() >= 300 && status.as_u16() < 400 {
            return Err(ControlError::Redirect {
                path: path.to_string(),
            });
        }
        if !status.is_success() {
            return Err(ControlError::Http {
                path: path.to_string(),
                status: status.as_u16(),
            });
        }
        if response.content_length().map(|n| n > MAX_BODY as u64) == Some(true) {
            return Err(ControlError::TooLarge {
                path: path.to_string(),
            });
        }
        // Stream the body, enforcing the bound chunk by chunk: a chunked
        // response has no content-length to pre-check.
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|e| {
            if e.is_timeout() {
                ControlError::Timeout
            } else {
                ControlError::Offline {
                    message: e.to_string(),
                }
            }
        })? {
            body.extend_from_slice(&chunk);
            if body.len() > MAX_BODY {
                return Err(ControlError::TooLarge {
                    path: path.to_string(),
                });
            }
        }
        Ok(body)
    }

    async fn get_json(&self, path: &str) -> Result<Value, ControlError> {
        let body = self.request(path, &[]).await?;
        serde_json::from_slice(&body).map_err(|_| ControlError::Malformed {
            path: path.to_string(),
        })
    }

    async fn get_struct<T: DeserializeOwned>(&self, path: &str) -> Result<T, ControlError> {
        let value = self.get_json(path).await?;
        serde_json::from_value(value).map_err(|_| ControlError::Malformed {
            path: path.to_string(),
        })
    }

    async fn state(&self) -> Result<State, ControlError> {
        self.get_struct::<State>(GET_STATE).await
    }

    /// Propagate a definitive write failure. Uncertain failures (delivered,
    /// reply lost) return `Ok` so callers reconcile with a readback instead
    /// of replaying the write.
    fn propagate(&self, write: &Result<(), ControlError>) -> Result<(), ControlError> {
        match write {
            Err(e) if !e.uncertain() => Err(e.clone()),
            _ => Ok(()),
        }
    }

    /// Fire a write. Errors that may mean "delivered, reply lost" are
    /// `uncertain()`; callers reconcile those instead of replaying.
    async fn send(&self, path: &str, params: &[(&str, String)]) -> Result<(), ControlError> {
        self.request(path, params).await.map(|_| ())
    }
}
