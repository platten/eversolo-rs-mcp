//! Local device configuration: named LAN devices with fixed addresses plus an
//! optional, deny-unknown write policy.
//!
//! Validation runs before any network I/O: unique non-empty names, IP-literal
//! private addresses, no duplicate hosts, known fields only, and a per-device
//! policy that must construct a valid write engine.
//!
//! The device object is a strict flat wire form: every key is declared, so
//! unknown keys (a removed claim, a typo) fail closed instead of being
//! absorbed by serde flatten.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::fs;
use std::net::IpAddr;
use std::path::Path;
use std::time::Duration;

use serde::Deserialize;

use eversolo_rs_mcp::dsp::DspOptions;

use crate::device::controls::{
    CommandKind, Controls, ControlsConfig, DeviceIdentity, VOLUME_MAX, VolumePolicy, WolConfig,
};

pub const DEFAULT_PORT: u16 = 9529;
/// Reference-server safety default when a policy allows writes but pins no
/// volume limits.
pub const DEFAULT_MAX_STEP_UP: i32 = 5;
/// Reference hard boost cap (dB); the DSP policy default.
pub const DEFAULT_MAX_BOOST_DB: f64 = 3.0;
/// Single-use DSP preview lifetime.
const PLAN_TTL: Duration = Duration::from_secs(5 * 60);

/// One device's identity plus its optional local write policy.
///
/// Absent policy means read-only: an empty allowlist, no pinned identity, so
/// every write fails closed.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeviceBinding {
    pub name: String,
    /// Pinned device identity; writes are denied until the device reports it.
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub firmware: Option<String>,
    /// Verified action allowlist; only these command kinds may write.
    #[serde(default)]
    pub allow: Vec<CommandKind>,
    /// Local volume ceiling and single-call step limit.
    #[serde(default)]
    pub volume: Option<VolumePolicy>,
    /// Wake-on-LAN; only configured MACs are woken.
    #[serde(default)]
    pub wol: Option<WolConfig>,
    /// Local DSP policy.
    #[serde(default)]
    pub dsp: Option<DspPolicy>,
    /// Operator hardware-verification records: commands independently
    /// observed on hardware, pinned to one exact model+firmware pair. The
    /// server never infers or certifies them; absent records mean no
    /// verified writes.
    #[serde(default)]
    pub verified: Vec<VerifiedRecord>,
    /// Permissive/test mode: disables the allowlist, exclusivity, power-approval
    /// and input/output/DSP-exclusion safety gates for this device. The safety
    /// checks remain in the code and apply when this is explicitly false; the
    /// field defaults to true.
    #[serde(default = "default_permissive")]
    pub permissive: bool,
}

/// One operator-recorded set of hardware-verified commands for one exact
/// model+firmware pair. Written by the operator after observing each
/// command on the physical device; the wire form is strict.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VerifiedRecord {
    /// Exact pinned model this record was observed on. No wildcards.
    pub model: String,
    /// Exact pinned firmware this record was observed on. No wildcards.
    pub firmware: String,
    /// The commands observed to behave as documented on that pair.
    pub actions: Vec<CommandKind>,
}

/// Local DSP limits; defaults to the reference hard boost cap.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DspPolicy {
    /// Hard cap on the largest audible positive gain (dB). No override.
    #[serde(default = "default_max_boost_db")]
    pub max_boost_db: f64,
}

fn default_max_boost_db() -> f64 {
    DEFAULT_MAX_BOOST_DB
}

impl DeviceBinding {
    /// Build the DSP instance options for this device.
    pub fn dsp_options(&self) -> DspOptions {
        DspOptions {
            max_boost_db: self
                .dsp
                .as_ref()
                .map(|policy| policy.max_boost_db)
                .unwrap_or(DEFAULT_MAX_BOOST_DB),
            plan_ttl: PLAN_TTL,
        }
    }
}

impl DeviceBinding {
    /// Build the write-engine configuration for this device.
    pub fn controls_config(&self, host: &str, port: u16) -> ControlsConfig {
        ControlsConfig {
            host: host.to_string(),
            port,
            identity: DeviceIdentity {
                model: self.model.clone().unwrap_or_default(),
                firmware: self.firmware.clone().unwrap_or_default(),
            },
            volume: self.volume.unwrap_or(VolumePolicy {
                ceiling: VOLUME_MAX,
                max_step_up: DEFAULT_MAX_STEP_UP,
            }),
            allow: self.effective_allow(),
            wol: self.wol.clone(),
            permissive: self.permissive,
        }
    }

    /// The permission allowlist intersected with the operator's hardware
    /// verification for the pinned identity, before any I/O. Missing pins or
    /// a record mismatch verify nothing; the whole set fails closed.
    ///
    /// Wake keeps its MAC-only semantics: a sleeping device answers no
    /// identity or round trip, so the configured MAC — not a hardware
    /// record — is its evidence.
    fn effective_allow(&self) -> Vec<CommandKind> {
        let verified: Vec<CommandKind> = self
            .verified
            .iter()
            .filter(|record| {
                self.model.as_deref() == Some(record.model.as_str())
                    && self.firmware.as_deref() == Some(record.firmware.as_str())
            })
            .flat_map(|record| record.actions.iter().copied())
            .collect();
        self.allow
            .iter()
            .copied()
            .filter(|kind| *kind == CommandKind::Wake || verified.contains(kind))
            .collect()
    }
}

/// Strict flat wire form of one device: the binding keys and the address
/// keys are all declared fields, so `deny_unknown_fields` actually bites
/// (a flattened inner struct silently absorbs unknown keys).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeviceConfig {
    pub name: String,
    /// Pinned device identity; writes are denied until the device reports it.
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub firmware: Option<String>,
    /// Verified action allowlist; only these command kinds may write.
    #[serde(default)]
    pub allow: Vec<CommandKind>,
    /// Local volume ceiling and single-call step limit.
    #[serde(default)]
    pub volume: Option<VolumePolicy>,
    /// Wake-on-LAN; only configured MACs are woken.
    #[serde(default)]
    pub wol: Option<WolConfig>,
    /// Local DSP policy.
    #[serde(default)]
    pub dsp: Option<DspPolicy>,
    /// Operator hardware-verification records (see `DeviceBinding`).
    #[serde(default)]
    pub verified: Vec<VerifiedRecord>,
    /// Permissive/test mode: disables the allowlist, exclusivity, power-approval
    /// and input/output/DSP-exclusion safety gates for this device; it defaults
    /// to true.
    #[serde(default = "default_permissive")]
    pub permissive: bool,
    pub host: String,
    #[serde(default = "default_port")]
    pub port: u16,
}

impl DeviceConfig {
    /// The internal binding for engine construction.
    pub fn binding(&self) -> DeviceBinding {
        DeviceBinding {
            name: self.name.clone(),
            model: self.model.clone(),
            firmware: self.firmware.clone(),
            allow: self.allow.clone(),
            volume: self.volume,
            wol: self.wol.clone(),
            dsp: self.dsp.clone(),
            verified: self.verified.clone(),
            permissive: self.permissive,
        }
    }
}

fn default_port() -> u16 {
    DEFAULT_PORT
}

fn default_permissive() -> bool {
    true
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub devices: Vec<DeviceConfig>,
}

#[derive(Debug)]
pub struct ConfigError(pub String);

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ConfigError {}

impl Config {
    /// Load and fully validate the config at `path`.
    pub fn load(path: &Path) -> Result<Config, ConfigError> {
        let text = fs::read_to_string(path)
            .map_err(|e| ConfigError(format!("cannot read {}: {e}", path.display())))?;
        let config: Config = serde_json::from_str(&text)
            .map_err(|e| ConfigError(format!("invalid config {}: {e}", path.display())))?;
        config.validate()?;
        Ok(config)
    }

    fn validate(&self) -> Result<(), ConfigError> {
        let mut names: HashMap<String, &DeviceConfig> = HashMap::new();
        let mut hosts: HashMap<IpAddr, &DeviceConfig> = HashMap::new();
        for device in &self.devices {
            let binding = device.binding();
            if binding.name.trim().is_empty() {
                return Err(ConfigError("device name must not be empty".into()));
            }
            if device.port == 0 {
                return Err(ConfigError(format!(
                    "device {}: port must be 1-65535",
                    binding.name
                )));
            }
            if names.insert(binding.name.clone(), device).is_some() {
                return Err(ConfigError(format!(
                    "duplicate device name {:?}",
                    binding.name
                )));
            }
            let ip = device.host.parse::<IpAddr>().map_err(|_| {
                ConfigError(format!(
                    "device {}: host {:?} must be an IP address, not a hostname or URL",
                    binding.name, device.host
                ))
            })?;
            if !is_private(&ip) {
                return Err(ConfigError(format!(
                    "device {}: address {ip} is public; only private LAN addresses are allowed",
                    binding.name
                )));
            }
            if let Some(other) = hosts.insert(ip, device) {
                return Err(ConfigError(format!(
                    "duplicate device host {ip}: {:?} and {:?}",
                    other.name, binding.name
                )));
            }
            let mut seen_pins: HashSet<(&str, &str)> = HashSet::new();
            for record in &binding.verified {
                if record.model.trim().is_empty() || record.firmware.trim().is_empty() {
                    return Err(ConfigError(format!(
                        "device {}: verification records need an exact model and firmware",
                        binding.name
                    )));
                }
                if !seen_pins.insert((record.model.as_str(), record.firmware.as_str())) {
                    return Err(ConfigError(format!(
                        "device {}: duplicate verification record for {:?}/{}",
                        binding.name, record.model, record.firmware
                    )));
                }
            }
            let bad_cap = binding.dsp.as_ref().is_some_and(|policy| {
                !(policy.max_boost_db.is_finite() && policy.max_boost_db > 0.0)
            });
            if bad_cap {
                return Err(ConfigError(format!(
                    "device {}: dsp ceiling must be a positive number of dB",
                    binding.name
                )));
            }
            // The policy must construct a valid write engine at load time;
            // unknown action names already failed serde above.
            Controls::new(binding.controls_config(&device.host, device.port))
                .map_err(|e| ConfigError(format!("device {}: {e}", binding.name)))?;
        }
        Ok(())
    }
}

/// Private, loopback or link-local only: the server must never dial the internet.
fn is_private(ip: &IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            v4.is_private() || v4.is_loopback() || v4.is_link_local() || v4.is_unspecified()
        }
        IpAddr::V6(v6) => v6.is_unique_local() || v6.is_loopback(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn permissive_defaults_to_true_when_omitted() {
        let json = r#"{"devices":[{"name":"dev","host":"192.168.1.50"}]}"#;
        let cfg: Config = serde_json::from_str(json).expect("minimal config parses");
        let dev = &cfg.devices[0];
        assert!(
            dev.permissive,
            "DeviceConfig.permissive should default to true"
        );
        assert!(
            dev.binding().permissive,
            "derived binding should stay permissive"
        );
    }

    #[test]
    fn permissive_honors_explicit_false() {
        let json = r#"{"devices":[{"name":"dev","host":"192.168.1.50","permissive":false}]}"#;
        let cfg: Config = serde_json::from_str(json).expect("config parses");
        assert!(!cfg.devices[0].permissive, "explicit false must be honored");
    }
}
