//! Named LAN devices and their bounded, read-only HTTP reads.
//!
//! Every read goes to a fixed endpoint chosen by a local name; tool input
//! never supplies a URL or path. Reads are bounded to 4 seconds and 1 MiB.
//! Device HTTP is plaintext and its payloads are untrusted metadata.
//!
//! One `Device` owns the write engine, the DSP instance, the shared
//! per-device lock and the audit log; clones share all of them.

use std::net::IpAddr;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;
use tokio::sync::Mutex;

use eversolo_rs_mcp::dsp::{DeviceIdentity as DspIdentity, Dsp};
use eversolo_rs_mcp::snapshots::SnapshotStore;

use crate::config::DeviceBinding;
use crate::dsp_gateway::DeviceGateway;

#[path = "audit.rs"]
pub mod audit;

use audit::{AuditLog, AuditRecord};

/// The Task 2 write engine, compiled into this module tree without editing
/// the file its owner controls.
#[path = "controls.rs"]
pub mod controls;

pub use controls::{Command, ControlError, Controls, Outcome};

pub const READ_TIMEOUT: Duration = Duration::from_secs(4);
pub const READ_MAX_BYTES: usize = 1024 * 1024;

const MODEL_PATH: &str = "/ZidooControlCenter/getModel";
const STATE_PATH: &str = "/ZidooMusicControl/v2/getState";
const IO_PATH: &str = "/ZidooMusicControl/v2/getInputAndOutputList";

type QueryParams = &'static [(&'static str, &'static str)];

/// Named reads, mapped to fixed endpoints. Order is the order the names are
/// listed in error messages.
pub const QUERIES: &[(&str, &str, QueryParams)] = &[
    ("model", MODEL_PATH, &[]),
    ("playback", STATE_PATH, &[]),
    ("io", IO_PATH, &[]),
    ("power_option", "/ZidooMusicControl/v2/getPowerOption", &[]),
    ("system", "/SystemSettings/getSystemSettings", &[]),
    (
        "dsp_configs",
        "/ZidooMusicControl/v2/getDSPConfigList",
        &[("offset", "0"), ("count", "50")],
    ),
    (
        "dsp_presets",
        "/ZidooMusicControl/v2/getDSPPresetList",
        &[("isEQ", "1")],
    ),
];

const DSP_BINDINGS_PATH: &str = "/ZidooMusicControl/v2/getDSPSourceInList";

/// Anticipated read failure, classified for the caller. Messages stay ours;
/// raw transport errors are not surfaced to the agent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReadError {
    /// The read name is not in the local allowlist (checked before I/O).
    Unsupported,
    /// No answer: refused, unreachable or standby.
    Offline,
    /// Exceeded [`READ_TIMEOUT`].
    Timeout,
    /// A redirect was returned; redirects are disabled and not followed.
    Redirect,
    /// Body exceeded [`READ_MAX_BYTES`].
    TooLarge,
    /// Answered, but not JSON.
    Malformed,
    /// Answered with a non-success HTTP status.
    HttpStatus(u16),
}

impl ReadError {
    pub fn category(&self) -> &'static str {
        match self {
            ReadError::Unsupported => "unsupported",
            ReadError::Offline => "offline",
            ReadError::Timeout => "timeout",
            ReadError::Redirect => "redirect",
            ReadError::TooLarge => "too_large",
            ReadError::Malformed => "malformed",
            ReadError::HttpStatus(_) => "http_status",
        }
    }

    pub fn message(&self, what: &str) -> String {
        match self {
            ReadError::Unsupported => {
                let names = QUERIES
                    .iter()
                    .map(|(name, _, _)| *name)
                    .chain(["dsp_bindings"])
                    .collect::<Vec<_>>()
                    .join(", ");
                format!("unknown query: expected one of {names}")
            }
            ReadError::Offline => {
                format!("{what}: device did not answer the connection (off or in standby?)")
            }
            ReadError::Timeout => {
                format!(
                    "{what}: device did not answer within {} s",
                    READ_TIMEOUT.as_secs()
                )
            }
            ReadError::Redirect => {
                format!("{what}: device returned a redirect; redirects are not followed")
            }
            ReadError::TooLarge => {
                format!("{what}: response exceeds {} KiB", READ_MAX_BYTES / 1024)
            }
            ReadError::Malformed => format!("{what}: device answered with invalid JSON"),
            ReadError::HttpStatus(status) => {
                format!("{what}: device answered HTTP {status}")
            }
        }
    }
}

/// Aggregated status. `playback`/`io` may fail independently of `model`;
/// a status with side errors is partial, not offline.
pub struct Status {
    pub model: Value,
    pub playback: Option<Value>,
    pub playback_error: Option<ReadError>,
    pub io: Option<Value>,
    pub io_error: Option<ReadError>,
}

/// One configured device: read paths, the write engine, the guarded DSP
/// surface and the shared per-device lock every writer must hold.
///
/// Cloning shares the engine, DSP, lock and audit log (Arc fields), so
/// duplicate aliases of one address and the HTTP transport see one
/// serialized device.
#[derive(Clone)]
pub struct Device {
    pub name: String,
    pub host: IpAddr,
    pub port: u16,
    http: reqwest::Client,
    controls: Arc<Controls>,
    /// Shared per-device serialization: hold across any read-check-write
    /// sequence, controls or DSP, that must not interleave.
    lock: Arc<Mutex<()>>,
    audit: Arc<AuditLog>,
    dsp: Arc<Mutex<Dsp<DeviceGateway>>>,
}

/// Snapshots live in a private per-device directory under the data dir.
///
/// The name contributes only `[A-Za-z0-9._-]` (nothing else, so no separator
/// or traversal can escape the root) and the unique host suffix keeps two
/// devices from colliding even when their sanitized names merge. Dot-only
/// names (`.`, `..`) fall back to `device`.
fn snapshot_dir(data_dir: &Path, name: &str, host: IpAddr) -> std::path::PathBuf {
    let safe: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let safe = if safe.is_empty() || safe.chars().all(|c| c == '.') {
        "device".to_string()
    } else {
        safe
    };
    let host_key = host.to_string().replace([':', '.'], "-");
    data_dir.join(format!("{safe}-{host_key}"))
}

impl Device {
    /// Build a device from its validated binding. The policy is validated at
    /// config load, so engine construction cannot fail here. `data_dir` is
    /// the private root for DSP snapshots (one subdirectory per device).
    pub fn new(binding: DeviceBinding, host: IpAddr, port: u16, data_dir: &Path) -> Self {
        let http = reqwest::Client::builder()
            .timeout(READ_TIMEOUT)
            // Device reads are plaintext on the LAN: no redirects, no proxies.
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .build()
            .expect("reqwest client builds without configuration");
        let base = url_base(host, port);
        let controls = Controls::new(binding.controls_config(&host.to_string(), port))
            .expect("device policy validated during config load");
        let gateway = DeviceGateway::new(http.clone(), base, binding.permissive);
        let dsp = Dsp::new(
            gateway,
            SnapshotStore::new(snapshot_dir(data_dir, &binding.name, host)),
            DspIdentity {
                device: binding.name.clone(),
                model: binding.model.clone().unwrap_or_default(),
                firmware: binding.firmware.clone().unwrap_or_default(),
            },
            binding.dsp_options(),
        );
        Self {
            name: binding.name.clone(),
            host,
            port,
            http,
            controls: Arc::new(controls),
            lock: Arc::new(Mutex::new(())),
            audit: Arc::new(AuditLog::new()),
            dsp: Arc::new(Mutex::new(dsp)),
        }
    }

    /// The per-device lock. Hold it across any read-check-write sequence that
    /// must not interleave with controls or DSP changes.
    pub fn lock(&self) -> &Arc<Mutex<()>> {
        &self.lock
    }

    /// The guarded DSP surface. Lock the device first, then this; the order
    /// is always device-then-DSP.
    pub fn dsp(&self) -> &Arc<Mutex<Dsp<DeviceGateway>>> {
        &self.dsp
    }

    /// Execute one command under the shared per-device lock, then record a
    /// bounded, redacted audit entry.
    pub async fn execute(&self, command: Command) -> Result<Outcome, ControlError> {
        let _guard = self.lock.lock().await;
        let kind = command.kind();
        let result = self.controls.execute(command).await;
        self.audit
            .record(AuditRecord::from_outcome(&self.name, kind, &result));
        result
    }

    /// Recent audit records, newest first.
    #[allow(dead_code)] // consumed by the future audit surface and HTTP transport
    pub fn audit_records(&self) -> Vec<AuditRecord> {
        self.audit.recent()
    }

    fn url(&self, path: &str) -> String {
        format!("{}{path}", url_base(self.host, self.port))
    }

    async fn get_json(&self, path: &str, query: &[(&str, &str)]) -> Result<Value, ReadError> {
        fetch_json(&self.http, &self.url(path), query).await
    }

    /// Named read: fixed endpoint per local name.
    pub async fn read(&self, query: &str) -> Result<Value, ReadError> {
        if query == "dsp_bindings" {
            let dsp = self.get_json(DSP_BINDINGS_PATH, &[("isDSP", "1")]).await?;
            let eq = self.get_json(DSP_BINDINGS_PATH, &[("isDSP", "0")]).await?;
            return Ok(serde_json::json!({ "dsp": dsp, "eq": eq }));
        }
        let (_, path, params) = QUERIES
            .iter()
            .find(|(name, _, _)| *name == query)
            .ok_or(ReadError::Unsupported)?;
        self.get_json(path, params).await
    }

    /// Status for `eversolo_status`: model first (it decides online/offline),
    /// then playback and io independently so one bad read stays partial.
    pub async fn status(&self) -> Result<Status, ReadError> {
        let model = self.get_json(MODEL_PATH, &[]).await?;
        let (playback, playback_error) = match self.get_json(STATE_PATH, &[]).await {
            Ok(value) => (Some(value), None),
            Err(error) => (None, Some(error)),
        };
        let (io, io_error) = match self.get_json(IO_PATH, &[]).await {
            Ok(value) => (Some(value), None),
            Err(error) => (None, Some(error)),
        };
        Ok(Status {
            model,
            playback,
            playback_error,
            io,
            io_error,
        })
    }
}

/// The base URL of one device; shared with the DSP gateway.
fn url_base(host: IpAddr, port: u16) -> String {
    let host = match host {
        IpAddr::V6(v6) => format!("[{v6}]"),
        IpAddr::V4(v4) => v4.to_string(),
    };
    format!("http://{host}:{port}")
}

/// One bounded GET against a full URL: no redirects or proxies (the client
/// forbids them), 4-second timeout, size bound enforced while streaming.
pub(crate) async fn fetch_json(
    http: &reqwest::Client,
    url: &str,
    query: &[(&str, &str)],
) -> Result<Value, ReadError> {
    let request = http.get(url);
    let request = if query.is_empty() {
        request
    } else {
        request.query(query)
    };
    let response = request.send().await.map_err(classify)?;
    if response.status().is_redirection() {
        return Err(ReadError::Redirect);
    }
    if !response.status().is_success() {
        return Err(ReadError::HttpStatus(response.status().as_u16()));
    }
    // Enforce the size bound while streaming; a huge body must not be
    // buffered whole.
    let mut body = Vec::new();
    let mut response = response;
    while let Some(chunk) = response.chunk().await.map_err(classify)? {
        body.extend_from_slice(&chunk);
        if body.len() > READ_MAX_BYTES {
            return Err(ReadError::TooLarge);
        }
    }
    let text = String::from_utf8(body).map_err(|_| ReadError::Malformed)?;
    serde_json::from_str(&text).map_err(|_| ReadError::Malformed)
}

fn classify(error: reqwest::Error) -> ReadError {
    if error.is_timeout() {
        ReadError::Timeout
    } else if error.is_connect() {
        // Only connection failures prove offline; invalid HTTP or a
        // truncated body means the device answered but the answer is bad.
        ReadError::Offline
    } else {
        ReadError::Malformed
    }
}
