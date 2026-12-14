//! Production [`DspGateway`]: bounded device reads for the DSP engine.
//!
//! Same client discipline as every other device read: plaintext LAN HTTP,
//! no redirects, no proxies, no retries, 4-second timeout and a 1 MiB body
//! bound enforced while streaming.
//!
//! The gateway proves nothing locally by default: exclusion stays
//! [`DeviceExclusion::Unknown`] and preset curves stay absent, so
//! state-dependent DSP writes and presets are denied by the engine rather
//! than bypassed by configuration. A device configured `permissive` reports
//! [`DeviceExclusion::Enforced`] instead — the test-mode waiver that lets DSP
//! writes be exercised on trusted LAN hardware. The simulated gateways in the
//! library tests carry the Enforced/curve cases.

use serde_json::Value;

use eversolo_rs_mcp::dsp::{DeviceExclusion, DspGateway};

use crate::device::fetch_json;

pub struct DeviceGateway {
    http: reqwest::Client,
    base: String,
    /// Test-mode waiver: when true the gateway reports enforced exclusion so
    /// the DSP engine permits state-dependent writes. False in production;
    /// set per device via `permissive` in the config.
    permissive: bool,
}

impl DeviceGateway {
    pub fn new(http: reqwest::Client, base: String, permissive: bool) -> Self {
        Self {
            http,
            base,
            permissive,
        }
    }
}

impl DspGateway for DeviceGateway {
    async fn get(&self, path: &str, query: &[(&str, &str)]) -> Result<Value, String> {
        let url = format!("{}{path}", self.base);
        fetch_json(&self.http, &url, query)
            .await
            .map_err(|e| format!("{}: {}", e.category(), e.message("dsp gateway read")))
    }

    fn exclusion(&self) -> DeviceExclusion {
        if self.permissive {
            DeviceExclusion::Enforced
        } else {
            DeviceExclusion::Unknown
        }
    }
}
