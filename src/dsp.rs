//! Guarded DSP / EQ surface for one Eversolo device.
//!
//! One [`Dsp`] instance per device. The caller owns serialization: hold the
//! device lock across `preview`/`apply`/`switch`/`preset`/`rollback` so each
//! read-check-write sequence runs exclusively. All device I/O goes through the
//! [`DspGateway`] trait — HTTP in production, simulation in tests. Only the
//! endpoints verified by the reference server (ZidooMusicControl v2) are used;
//! nothing here invents hardware capability.
//!
//! Safety model (design spec + reference server):
//! - `preview` writes nothing. The plan binds device identity, firmware, the
//!   resulting config and the full DSP state fingerprint, is single-use, and
//!   expires after `DspOptions::plan_ttl` (five minutes by default).
//! - `apply` re-reads state and refuses on drift (stale), expiry, unknown or
//!   consumed plans, the hard boost cap (no override), and snapshot
//!   persistence failure — all before any write. It writes, then reads back
//!   and reports.
//! - Switches, presets and rollback route through identical checks; the boost
//!   cap and gain ranges are hard limits on every mutation. A preset whose
//!   curve the gateway cannot establish is denied before any write.
//! - State-dependent writes require a device-side guarantee (enforced
//!   exclusion or atomic conditional writes) via [`DspGateway::exclusion`];
//!   without it every mutation is denied.
//! - Snapshots bind device, model and firmware; rollback refuses a snapshot
//!   taken by another identity.
//! - Failure stops at the first failed write, reconciles by readback and
//!   reports; rollback is explicit, never automatic.

use std::collections::HashMap;
use std::fmt;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::snapshots::{SnapshotMeta, SnapshotStore};

const V2: &str = "/ZidooMusicControl/v2";
/// Hard per-device cap on pending single-use plans. Expired plans are pruned
/// on every insertion; beyond the cap the oldest is evicted.
pub const MAX_PENDING_PLANS: usize = 8;
const GAIN_TYPES: [i64; 5] = [6, 7, 8, 12, 13];
const BAND_FIELDS: [&str; 5] = ["fc", "gain", "q", "type", "bypass"];
const EDITABLE: [&str; 25] = [
    "enableEQ",
    "enableEQRight",
    "enableGeq",
    "enableGeqRight",
    "enableLoudness",
    "enableLoudnessRight",
    "loudness",
    "loudnessRight",
    "enableHpf",
    "enableHpfRight",
    "enableLpf",
    "enableLpfRight",
    "highFrequency",
    "highFrequencyRight",
    "lowFrequency",
    "lowFrequencyRight",
    "enableLHPF",
    "enableLHPFRight",
    "balance",
    "leftDelay",
    "rightDelay",
    "audioTunningEQList",
    "audioTunningEQListRight",
    "eqGeqGainBeans",
    "eqGeqGainBeansRight",
];

/// PEQ filter type codes, as verified on the reference DMP-A6.
pub const FILTER_TYPES: [(i64, &str); 14] = [
    (1, "THR"),
    (2, "LPF"),
    (3, "HPF"),
    (4, "BPF"),
    (5, "NOTCH"),
    (6, "PEAK"),
    (7, "LSHELF"),
    (8, "HSHELF"),
    (9, "APF"),
    (10, "1STLPF"),
    (11, "1STHPF"),
    (12, "1STSHL"),
    (13, "1STSHH"),
    (14, "1STAPF"),
];

fn filter_type_name(t: i64) -> Option<&'static str> {
    FILTER_TYPES
        .iter()
        .find(|(id, _)| *id == t)
        .map(|(_, name)| *name)
}

// --- errors -------------------------------------------------------------------

#[derive(Debug)]
pub enum DspError {
    /// The device transport failed (offline, timeout, bad status).
    Transport(String),
    /// A private snapshot could not be persisted; no writes were attempted.
    Storage(String),
    /// The device reply was not the expected JSON shape.
    Malformed(String),
    /// A named config, preset, snapshot or binding target does not exist.
    NotFound(String),
    /// The DSP state changed after preview; preview again.
    Stale(String),
    /// The single-use plan expired.
    Expired(String),
    /// The plan id is unknown here (other device, applied, or restart).
    UnknownPlan(String),
    /// A policy denial: boost cap, missing confirmation, bad argument.
    Policy(String),
    /// Changes or values outside the device's documented ranges.
    Invalid(Vec<String>),
    /// The device offers no exclusion or conditional-write guarantee.
    Unsupported(String),
}

impl fmt::Display for DspError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DspError::Transport(m) => write!(f, "device: {m}"),
            DspError::Storage(m) => write!(f, "snapshot store: {m}"),
            DspError::Malformed(m) => write!(f, "malformed reply: {m}"),
            DspError::NotFound(m) => write!(f, "not found: {m}"),
            DspError::Stale(m) => write!(f, "stale state: {m}"),
            DspError::Expired(m) => write!(f, "expired: {m}"),
            DspError::UnknownPlan(m) => write!(f, "unknown plan: {m}"),
            DspError::Policy(m) => write!(f, "policy: {m}"),
            DspError::Invalid(errs) => write!(f, "invalid: {}", errs.join("; ")),
            DspError::Unsupported(m) => write!(f, "unsupported: {m}"),
        }
    }
}

impl std::error::Error for DspError {}

// --- gateway -------------------------------------------------------------------

/// Transport for the verified DSP endpoints. `get` requests `path` with
/// urlencoded query pairs and returns the parsed JSON body; transport-level
/// failures (offline, timeout, non-200 HTTP) become `Err`. Interpretation of
/// the `status` field inside the body belongs to [`Dsp`].
pub trait DspGateway: Send + Sync {
    fn get(
        &self,
        path: &str,
        query: &[(&str, &str)],
    ) -> impl Future<Output = Result<Value, String>> + Send;

    /// Device-side guarantee that state-dependent writes cannot race an
    /// external editor. A process mutex alone does not exclude other hosts,
    /// the vendor app or the physical controller, so mutations are denied
    /// while this is [`DeviceExclusion::Unknown`].
    fn exclusion(&self) -> DeviceExclusion {
        DeviceExclusion::Unknown
    }

    /// The gain curve a preset loads: `(freq_hz, gain_db)` pairs, as the
    /// device will write them into the GEQ beans. `None` means the transport
    /// cannot establish the curve before any write; the preset is then denied,
    /// because the hard cap cannot be pre-checked against an unknown curve.
    /// No extra endpoint is invented for it — a transport answers from
    /// knowledge it already has, or stays silent.
    fn preset_curve(&self, _preset_id: i64) -> Option<Vec<(i64, f64)>> {
        None
    }
}

/// What the device itself guarantees about concurrent control.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DeviceExclusion {
    /// No device-side guarantee known; state-dependent writes are denied.
    #[default]
    Unknown,
    /// The device grants exclusive control to this session.
    Enforced,
    /// Writes are atomic compare-and-set against the checked state.
    ConditionalWrites,
}

// --- options and identity ------------------------------------------------------

#[derive(Debug, Clone)]
pub struct DspOptions {
    /// Hard cap on the largest audible positive gain of any mutation;
    /// exceeding it is denied with no override (reference default 3.0 dB).
    pub max_boost_db: f64,
    /// How long a single-use preview stays applicable.
    pub plan_ttl: Duration,
}

impl Default for DspOptions {
    fn default() -> Self {
        DspOptions {
            max_boost_db: 3.0,
            plan_ttl: Duration::from_secs(5 * 60),
        }
    }
}

impl DspOptions {
    pub fn with_max_boost_db(mut self, db: f64) -> Self {
        self.max_boost_db = db;
        self
    }
    pub fn with_plan_ttl(mut self, ttl: Duration) -> Self {
        self.plan_ttl = ttl;
        self
    }
}

/// Which device and firmware a [`Dsp`] instance guards; baked into every plan.
#[derive(Debug, Clone)]
pub struct DeviceIdentity {
    pub device: String,
    pub model: String,
    pub firmware: String,
}

// --- changes -------------------------------------------------------------------

/// Ordered set of config edits keyed like the reference: a field name
/// (`"balance"`), a list element (`"eqGeqGainBeans[2].gain"`), or a `both:`
/// prefix mirroring the value into the `Right` twin.
#[derive(Debug, Clone, Default)]
pub struct Changes(Vec<(String, Value)>);

impl Changes {
    pub fn new() -> Self {
        Changes(Vec::new())
    }

    pub fn set(mut self, key: &str, value: impl Into<Value>) -> Self {
        self.0.push((key.to_string(), value.into()));
        self
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

// --- plans and outcomes ---------------------------------------------------------

/// A previewed, single-use, expiring change to one DSP config.
#[derive(Clone, Debug)]
pub struct Plan {
    pub id: String,
    pub config_id: i64,
    pub config_name: String,
    pub device: String,
    pub model: String,
    pub firmware: String,
    /// Human-readable `path: old → new` lines.
    pub diff: Vec<String>,
    /// True when some binding currently uses this config (change is audible).
    pub live: bool,
    pub max_boost_db: f64,
    pub boosts: Vec<String>,
    after: Value,
    state_fingerprint: String,
    created: Instant,
}

#[derive(Debug)]
pub struct ApplyOutcome {
    pub plan_id: String,
    pub snapshot: String,
    pub config_id: i64,
    pub written: bool,
    /// Write or readback failures; empty on a clean apply.
    pub errors: Vec<String>,
    /// Diff between the planned config and the device after readback.
    pub readback_mismatch: Vec<String>,
}

impl ApplyOutcome {
    pub fn ok(&self) -> bool {
        self.errors.is_empty() && self.readback_mismatch.is_empty()
    }
}

#[derive(Debug)]
pub struct SwitchedBinding {
    pub name: String,
    pub on: bool,
    pub config: i64,
}

#[derive(Debug)]
pub struct SwitchOutcome {
    pub snapshot: String,
    pub changed: Vec<SwitchedBinding>,
    pub errors: Vec<String>,
    /// Readback lines where the binding did not reach the requested state.
    pub mismatch: Vec<String>,
}

impl SwitchOutcome {
    pub fn ok(&self) -> bool {
        self.errors.is_empty() && self.mismatch.is_empty()
    }
}

#[derive(Debug)]
pub struct PresetOutcome {
    pub snapshot: String,
    pub preset: String,
    /// What the readback shows changed on the device.
    pub diff: Vec<String>,
    pub errors: Vec<String>,
    pub max_boost_db: f64,
    pub geq_enabled: Vec<bool>,
}

impl PresetOutcome {
    pub fn ok(&self) -> bool {
        self.errors.is_empty()
    }
}

#[derive(Debug)]
pub struct RollbackOutcome {
    pub restored_to: String,
    pub reason: Option<String>,
    /// Snapshot of the state taken before the rollback, itself undoable.
    pub pre_snapshot: String,
    pub restored: Vec<i64>,
    /// Config ids present in the snapshot but deleted on the device now.
    pub missing_now: Vec<i64>,
    pub errors: Vec<String>,
    pub mismatch: Vec<String>,
}

impl RollbackOutcome {
    pub fn ok(&self) -> bool {
        self.errors.is_empty() && self.mismatch.is_empty() && self.missing_now.is_empty()
    }
}

// --- the device DSP surface ------------------------------------------------------

pub struct Dsp<G: DspGateway> {
    gateway: G,
    store: SnapshotStore,
    identity: DeviceIdentity,
    options: DspOptions,
    plans: HashMap<String, Plan>,
    plan_seq: u64,
}

#[derive(Default)]
struct Bindings {
    dsp: Vec<Value>,
    eq: Vec<Value>,
}

impl Bindings {
    fn all(&self) -> impl Iterator<Item = &Value> {
        self.dsp.iter().chain(self.eq.iter())
    }
    fn get(&self, kind: &str) -> &[Value] {
        match kind {
            "dsp" => &self.dsp,
            _ => &self.eq,
        }
    }
    fn live_config_ids(&self) -> Vec<i64> {
        let mut ids: Vec<i64> = self
            .all()
            .filter(|s| on(s, "enable"))
            .filter_map(|s| s.get("eqId").and_then(Value::as_i64))
            .collect();
        ids.sort_unstable();
        ids.dedup();
        ids
    }
}

fn state_json(configs: &[Value], bindings: &Bindings) -> Value {
    json!({"configs": configs, "bindings": {"dsp": bindings.dsp, "eq": bindings.eq}})
}

/// Snapshot payload: the DSP state plus the identity that took it, so
/// rollback can refuse a snapshot from another device, model or firmware.
fn snapshot_state(configs: &[Value], bindings: &Bindings, identity: &DeviceIdentity) -> Value {
    let mut state = state_json(configs, bindings);
    state["identity"] = json!({
        "device": identity.device,
        "model": identity.model,
        "firmware": identity.firmware,
    });
    state
}

/// Stable string for state comparison; serde_json maps serialize sorted, so
/// equal DSP state always fingerprints equal.
fn fingerprint(configs: &[Value], bindings: &Bindings) -> String {
    state_json(configs, bindings).to_string()
}

impl<G: DspGateway> Dsp<G> {
    pub fn new(
        gateway: G,
        store: SnapshotStore,
        identity: DeviceIdentity,
        options: DspOptions,
    ) -> Self {
        Dsp {
            gateway,
            store,
            identity,
            options,
            plans: HashMap::new(),
            plan_seq: 0,
        }
    }

    pub fn identity(&self) -> &DeviceIdentity {
        &self.identity
    }

    pub fn options(&self) -> &DspOptions {
        &self.options
    }

    pub fn snapshots(&self) -> Result<Vec<SnapshotMeta>, DspError> {
        self.store
            .list()
            .map_err(|e| DspError::Storage(e.to_string()))
    }

    /// State-dependent writes need a device-side guarantee; the caller lock
    /// alone does not exclude other hosts or controllers.
    fn require_exclusion(&self) -> Result<(), DspError> {
        match self.gateway.exclusion() {
            DeviceExclusion::Enforced | DeviceExclusion::ConditionalWrites => Ok(()),
            DeviceExclusion::Unknown => Err(DspError::Unsupported(
                "device grants no exclusive control or conditional writes;                  state-dependent DSP writes denied".to_string(),
            )),
        }
    }

    // -- reads ----------------------------------------------------------------

    /// DSP/EQ overview: bindings per input/output, live configs, a summary of
    /// each config, preset names, filter type codes and device limits.
    /// Read-only; performs no writes.
    pub async fn status(&self, config_id: Option<i64>) -> Result<Value, DspError> {
        let bindings = self.fetch_bindings().await?;
        let all = self.fetch_configs().await?;
        let configs: Vec<Value> = match config_id {
            None => all,
            Some(cid) => vec![find_config(&all, cid)?],
        };
        let live = bindings.live_config_ids();
        let presets = self
            .call(&format!("{V2}/getDSPPresetList"), &[("isEQ", "1")])
            .await?;
        let preset_map: Option<Value> = presets.get("list").and_then(Value::as_array).map(|list| {
            let mut map = serde_json::Map::new();
            for p in list {
                if let (Some(id), Some(name)) = (p.get("id"), p.get("name").and_then(Value::as_str))
                {
                    map.insert(id.to_string(), json!(name));
                }
            }
            Value::Object(map)
        });
        let filter_types: Value = json!(
            FILTER_TYPES
                .iter()
                .map(|(id, name)| (id.to_string(), json!(name)))
                .collect::<serde_json::Map<_, _>>()
        );
        Ok(json!({
            "bindings": {
                "dsp": bindings.dsp.iter().map(binding_summary).collect::<Vec<_>>(),
                "eq": bindings.eq.iter().map(binding_summary).collect::<Vec<_>>(),
            },
            "live_configs": live,
            "configs": configs.iter().map(summarize_cfg).collect::<Vec<_>>(),
            "presets": preset_map,
            "filter_types": filter_types,
            "limits": {
                "peq_gain": "±15 dB",
                "geq_gain": "±20 dB",
                "q": "0.1–100",
                "fc": "20–20000 Hz",
                "boost_cap_db": self.options.max_boost_db,
            },
        }))
    }

    // -- preview / apply --------------------------------------------------------

    /// Plan edits to one config without writing. Applies the changes to a copy,
    /// validates the result against the device ranges, computes the diff and
    /// the audible boost, and binds the plan to the current full state.
    pub async fn preview(&mut self, config_id: i64, changes: &Changes) -> Result<Plan, DspError> {
        // One configs read feeds both the plan's `before` and the state
        // fingerprint, so the two can never disagree.
        let configs = self.fetch_configs().await?;
        let before = find_config(&configs, config_id)?;
        let mut after = before.clone();
        for (key, value) in &changes.0 {
            apply_change(&mut after, key, value).map_err(|e| DspError::Invalid(vec![e]))?;
        }
        let errs = validate(&after);
        if !errs.is_empty() {
            return Err(DspError::Invalid(errs));
        }
        let diff = diff_json(&before, &after, "");
        if diff.is_empty() {
            return Err(DspError::Invalid(vec!["no changes".into()]));
        }
        let (boost, boosts) = max_boost(&after);
        let bindings = self.fetch_bindings().await?;
        let live = bindings.live_config_ids().contains(&config_id);
        let state = fingerprint(&configs, &bindings);
        self.plan_seq += 1;
        let id = format!("p{}-{}", self.plan_seq, self.identity.device);
        let plan = Plan {
            id: id.clone(),
            config_id,
            config_name: before
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            device: self.identity.device.clone(),
            model: self.identity.model.clone(),
            firmware: self.identity.firmware.clone(),
            diff,
            live,
            max_boost_db: boost,
            boosts,
            after,
            state_fingerprint: state,
            created: Instant::now(),
        };
        // Prune expired plans, then enforce the hard cap by evicting oldest.
        self.plans
            .retain(|_, p| p.created.elapsed() < self.options.plan_ttl);
        while self.plans.len() >= MAX_PENDING_PLANS {
            let oldest = self
                .plans
                .values()
                .min_by_key(|p| p.created)
                .map(|p| p.id.clone())
                .expect("non-empty while over the cap");
            self.plans.remove(&oldest);
        }
        self.plans.insert(id, plan.clone());
        Ok(plan)
    }

    /// Apply a previewed plan: verify (exclusion, single-use, expiry, state
    /// match, hard boost cap), persist an identity-bound snapshot, write,
    /// read back. Refuses before any write; never rolls back automatically.
    pub async fn apply(&mut self, plan_id: &str) -> Result<ApplyOutcome, DspError> {
        self.require_exclusion()?;
        let plan = self.plans.remove(plan_id).ok_or_else(|| {
            DspError::UnknownPlan(format!(
                "{plan_id} was applied, expired-consumed or never made here"
            ))
        })?;
        if plan.created.elapsed() >= self.options.plan_ttl {
            return Err(DspError::Expired(format!("plan {plan_id}")));
        }
        let (configs, bindings) = self.fetch_state().await?;
        if fingerprint(&configs, &bindings) != plan.state_fingerprint {
            return Err(DspError::Stale(format!(
                "DSP state changed after planning {plan_id}; preview again"
            )));
        }
        let (boost, where_) = max_boost(&plan.after);
        if boost > self.options.max_boost_db {
            return Err(DspError::Policy(format!(
                "positive gain +{boost} dB exceeds the hard +{} dB cap: {where_:?}",
                self.options.max_boost_db
            )));
        }
        let snapshot = self
            .store
            .save(
                &format!("apply {}", plan.id),
                &snapshot_state(&configs, &bindings, &self.identity),
            )
            .map_err(|e| DspError::Storage(format!("{}: {e}", self.store.dir().display())))?;
        let payload = serde_json::to_string(&plan.after)
            .map_err(|e| DspError::Malformed(format!("config serialization: {e}")))?;
        let mut errors = Vec::new();
        let mut written = false;
        match self
            .call(
                &format!("{V2}/saveDSPConfig"),
                &[("dspConfig", payload.as_str())],
            )
            .await
        {
            Ok(_) => written = true,
            Err(e) => errors.push(format!("saveDSPConfig: {e}")),
        }
        let readback_mismatch = match self.fetch_config(plan.config_id).await {
            Ok(now) => diff_json(&plan.after, &now, ""),
            Err(e) => {
                errors.push(format!("readback: {e}"));
                Vec::new()
            }
        };
        Ok(ApplyOutcome {
            plan_id: plan.id,
            snapshot,
            config_id: plan.config_id,
            written,
            errors,
            readback_mismatch,
        })
    }

    // -- switches, presets, rollback --------------------------------------------

    /// Turn a DSP binding on or off. `kind` is `"dsp"` (per input) or `"eq"`
    /// (per output); `target` matches a sourceType tag (case-insensitive), a
    /// name fragment, or `"all"`. `config_id` rebinds instead of keeping the
    /// current config. Enabling a config whose audible boost exceeds the hard
    /// cap is denied. Writes stop at the first failure; the snapshot is taken
    /// first and the result is verified by readback.
    pub async fn switch(
        &mut self,
        kind: &str,
        target: &str,
        enable: bool,
        config_id: Option<i64>,
    ) -> Result<SwitchOutcome, DspError> {
        self.require_exclusion()?;
        if kind != "dsp" && kind != "eq" {
            return Err(DspError::Invalid(vec![
                "kind must be \"dsp\" or \"eq\"".into(),
            ]));
        }
        let bindings = self.fetch_bindings().await?;
        let pool = bindings.get(kind);
        let t = target.to_lowercase();
        let exact: Vec<&Value> = pool
            .iter()
            .filter(|s| {
                s.get("sourceType")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_lowercase()
                    == t
            })
            .collect();
        let hits: Vec<&Value> = if t == "all" {
            pool.iter().collect()
        } else if !exact.is_empty() {
            exact
        } else {
            pool.iter()
                .filter(|s| {
                    s.get("name")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_lowercase()
                        .contains(&t)
                })
                .collect()
        };
        if hits.is_empty() {
            let options: Vec<&str> = pool
                .iter()
                .filter_map(|s| s.get("name").and_then(Value::as_str))
                .collect();
            return Err(DspError::NotFound(format!(
                "{target} not found; options: {options:?}"
            )));
        }
        if enable {
            for s in &hits {
                let cid = config_id
                    .or_else(|| s.get("eqId").and_then(Value::as_i64))
                    .unwrap_or(0);
                let cfg = self.fetch_config(cid).await?;
                let (boost, where_) = max_boost(&cfg);
                if boost > self.options.max_boost_db {
                    return Err(DspError::Policy(format!(
                        "config {cid} has +{boost} dB positive gain over the hard \
                         +{} dB cap: {where_:?}",
                        self.options.max_boost_db
                    )));
                }
            }
        }
        let (configs, bindings) = self.fetch_state().await?;
        let snapshot = self
            .store
            .save(
                &format!("switch {kind} {target} {enable}"),
                &snapshot_state(&configs, &bindings, &self.identity),
            )
            .map_err(|e| DspError::Storage(format!("{}: {e}", self.store.dir().display())))?;
        let mut errors = Vec::new();
        for s in &hits {
            let cid = config_id
                .or_else(|| s.get("eqId").and_then(Value::as_i64))
                .unwrap_or(0);
            if let Err(e) = self.set_binding(kind, s, enable, cid).await {
                errors.push(format!(
                    "setDSPSource {}: {e}",
                    s.get("name").and_then(Value::as_str).unwrap_or("?")
                ));
                break; // stop at the first failure; every written binding is safe on its own
            }
        }
        let after = self.fetch_bindings().await?;
        let mut changed = Vec::new();
        let mut mismatch = Vec::new();
        for s in &hits {
            let name = s
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let Some(now) = after
                .get(kind)
                .iter()
                .find(|n| n.get("id") == s.get("id"))
                .cloned()
            else {
                mismatch.push(format!("{name}: binding vanished after switch"));
                continue;
            };
            let on = on(&now, "enable");
            let config = now.get("eqId").and_then(Value::as_i64).unwrap_or(0);
            if on != enable {
                mismatch.push(format!("{name}: expected {enable}, read back {on}"));
            }
            changed.push(SwitchedBinding { name, on, config });
        }
        Ok(SwitchOutcome {
            snapshot,
            changed,
            errors,
            mismatch,
        })
    }

    /// Load a preset EQ curve into a config's GEQ (the device saves it at
    /// once). `channel` is `both`, `l` or `r`. When the config is live with
    /// GEQ on the curve is audible immediately, so `confirm` is required.
    /// The hard boost cap is enforced before dispatch: [`DspGateway::preset_curve`]
    /// must establish the curve, else the preset is denied as
    /// [`DspError::Unsupported`] — before any snapshot or write. A known curve
    /// is applied to the target sides' GEQ beans and checked against the cap
    /// and the device ranges; curve frequencies absent from the beans are
    /// ignored, as the device addresses them the same way. Writes stop at the
    /// first failure. Undo with [`Dsp::rollback`].
    pub async fn preset(
        &mut self,
        config_id: i64,
        preset: &str,
        channel: &str,
        confirm: bool,
    ) -> Result<PresetOutcome, DspError> {
        self.require_exclusion()?;
        let sides: Vec<&str> = match channel.to_lowercase().as_str() {
            "both" => vec!["0", "1"],
            "l" => vec!["0"],
            "r" => vec!["1"],
            _ => {
                return Err(DspError::Invalid(vec![
                    "channel must be both | l | r".into(),
                ]));
            }
        };
        let presets = self
            .call(&format!("{V2}/getDSPPresetList"), &[("isEQ", "1")])
            .await?;
        let list = presets
            .get("list")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let wanted = preset.to_lowercase();
        let found = list.iter().find(|p| {
            p.get("id").and_then(Value::as_i64).map(|id| id.to_string()) == Some(preset.to_string())
                || p.get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_lowercase()
                    == wanted
        });
        let Some(found) = found else {
            let options: Vec<&str> = list
                .iter()
                .filter_map(|p| p.get("name").and_then(Value::as_str))
                .collect();
            return Err(DspError::NotFound(format!(
                "preset {preset} not found; options: {options:?}"
            )));
        };
        let preset_name = found
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let preset_type = found.get("id").and_then(Value::as_i64).unwrap_or_default();
        let before = self.fetch_config(config_id).await?;
        let live = self
            .fetch_bindings()
            .await?
            .live_config_ids()
            .contains(&config_id);
        let geq_live = live
            && ((sides.contains(&"0") && on(&before, "enableGeq"))
                || (sides.contains(&"1") && on(&before, "enableGeqRight")));
        if geq_live && !confirm {
            return Err(DspError::Policy(format!(
                "config {config_id} is in use with GEQ on, so the preset is audible at once \
                 (possibly +6 dB); ask the user, lower the volume, then confirm"
            )));
        }
        // Hard pre-dispatch cap: establish the curve, simulate it into the
        // beans the write will touch, then check ranges and the cap.
        let Some(curve) = self.gateway.preset_curve(preset_type) else {
            return Err(DspError::Unsupported(format!(
                "preset {preset_name} curve unknown; the hard cap cannot be pre-checked"
            )));
        };
        let mut candidate = before.clone();
        for is_right in &sides {
            let key = if *is_right == "1" {
                "eqGeqGainBeansRight"
            } else {
                "eqGeqGainBeans"
            };
            if let Some(beans) = candidate.get_mut(key).and_then(Value::as_array_mut) {
                for bean in beans.iter_mut() {
                    if let Some(freq) = bean.get("freq").and_then(Value::as_i64)
                        && let Some((_, gain)) = curve.iter().find(|(f, _)| *f == freq)
                    {
                        bean["gain"] = json!(gain);
                    }
                }
            }
        }
        let errs = validate(&candidate);
        if !errs.is_empty() {
            return Err(DspError::Invalid(errs));
        }
        let (boost, where_) = max_boost(&candidate);
        if boost > self.options.max_boost_db {
            return Err(DspError::Policy(format!(
                "preset {preset_name} would set +{boost} dB over the hard +{} dB cap: {where_:?}",
                self.options.max_boost_db
            )));
        }
        let (configs, bindings) = self.fetch_state().await?;
        let snapshot = self
            .store
            .save(
                &format!("preset {preset_name} -> config {config_id}"),
                &snapshot_state(&configs, &bindings, &self.identity),
            )
            .map_err(|e| DspError::Storage(format!("{}: {e}", self.store.dir().display())))?;
        let mut errors = Vec::new();
        for is_right in &sides {
            let q: Vec<(String, String)> = vec![
                ("id".into(), config_id.to_string()),
                ("isPeq".into(), "0".into()),
                ("type".into(), preset_type.to_string()),
                ("isRight".into(), (*is_right).to_string()),
            ];
            let qs: Vec<(&str, &str)> = q.iter().map(|(a, b)| (a.as_str(), b.as_str())).collect();
            if let Err(e) = self.call(&format!("{V2}/setDSPPresetEQ"), &qs).await {
                errors.push(format!("setDSPPresetEQ isRight={is_right}: {e}"));
                break; // stop at the first failure
            }
        }
        let now = self.fetch_config(config_id).await?;
        let diff = diff_json(&before, &now, "");
        let (boost, _) = max_boost(&now);
        Ok(PresetOutcome {
            snapshot,
            preset: preset_name,
            diff,
            errors,
            max_boost_db: boost,
            geq_enabled: vec![on(&now, "enableGeq"), on(&now, "enableGeqRight")],
        })
    }

    /// Restore configs and bindings from a snapshot (default: the latest,
    /// i.e. the state before the last change). The snapshot must be bound to
    /// this device, model and firmware. Only configs that actually drifted are
    /// rewritten; each restored version must pass the range and hard boost
    /// limits, else the rollback is denied before any write. Writes stop at
    /// the first failure and the result is verified by readback. No automatic
    /// undo.
    pub async fn rollback(&mut self, snapshot: Option<&str>) -> Result<RollbackOutcome, DspError> {
        self.require_exclusion()?;
        let id = match snapshot {
            Some(id) => id.to_string(),
            None => {
                let metas = self.snapshots()?;
                match metas.first() {
                    Some(m) => m.id.clone(),
                    None => return Err(DspError::NotFound("no snapshots".into())),
                }
            }
        };
        let data = self
            .store
            .load(&id)
            .map_err(|e| DspError::Storage(format!("snapshot {id}: {e}")))?;
        let state = &data["state"];
        let reason = data
            .get("reason")
            .and_then(Value::as_str)
            .map(str::to_string);
        // Identity binding: a snapshot from another device, model or firmware
        // (or one predating the binding) is refused, not guessed at.
        let mine = json!({
            "device": self.identity.device,
            "model": self.identity.model,
            "firmware": self.identity.firmware,
        });
        match state.get("identity") {
            Some(ident) if ident == &mine => {}
            _ => {
                return Err(DspError::Policy(format!(
                    "snapshot {id} is not bound to {} {}/{}; refusing to restore",
                    self.identity.device, self.identity.model, self.identity.firmware
                )));
            }
        }
        let wanted_configs = state
            .get("configs")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let current = self.fetch_configs().await?;
        let current_ids: Vec<i64> = current
            .iter()
            .filter_map(|c| c.get("id").and_then(Value::as_i64))
            .collect();
        // Classify: restore only drifted configs; report deleted ones.
        let mut to_restore: Vec<Value> = Vec::new();
        let mut missing_now = Vec::new();
        for c in &wanted_configs {
            let Some(cid) = c.get("id").and_then(Value::as_i64) else {
                continue;
            };
            if !current_ids.contains(&cid) {
                missing_now.push(cid);
            } else if find_config_opt(&current, cid) != Some(c.clone()) {
                to_restore.push(c.clone());
            }
        }
        // Hard limits on every restored version, before any write.
        for c in &to_restore {
            let cid = c.get("id").and_then(Value::as_i64).unwrap_or(0);
            let errs = validate(c);
            if !errs.is_empty() {
                return Err(DspError::Invalid(
                    errs.into_iter()
                        .map(|e| format!("restoring config {cid}: {e}"))
                        .collect(),
                ));
            }
            let (boost, where_) = max_boost(c);
            if boost > self.options.max_boost_db {
                return Err(DspError::Policy(format!(
                    "restoring config {cid} exceeds the hard +{} dB cap: {where_:?}",
                    self.options.max_boost_db
                )));
            }
        }
        // Collect binding changes before any write so a re-enable can be
        // cap-checked: switching a binding on enforces the hard cap, and
        // rollback must not smuggle the same mutation through. The bound
        // config is checked against the current configs: drifted ones were
        // just validated above in their restored (snapshot) form, undrifted
        // ones are identical to it.
        let mut restored_bindings = Vec::new();
        for kind in ["dsp", "eq"] {
            let now = self.fetch_bindings().await?;
            for s in state
                .get("bindings")
                .and_then(|b| b.get(kind))
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                let Some(n) = now.get(kind).iter().find(|n| n.get("id") == s.get("id")) else {
                    continue;
                };
                let changed = on(n, "enable") != on(s, "enable") || n.get("eqId") != s.get("eqId");
                if !changed {
                    continue;
                }
                let cid = s.get("eqId").and_then(Value::as_i64).unwrap_or(0);
                restored_bindings.push((kind.to_string(), s.clone(), cid));
            }
        }
        for (kind, s, cid) in &restored_bindings {
            if !on(s, "enable") {
                continue; // disabling is safe at any gain
            }
            // A dangling config id is denied too: the device's response to
            // enabling a binding whose config no longer exists is unverified,
            // and switch refuses the same shape.
            let Some(cfg) = find_config_opt(&current, *cid) else {
                return Err(DspError::Policy(format!(
                    "restoring {kind} binding {} would enable missing config {cid}; \
                     the device's response to a dangling config id is unverified",
                    s.get("name").and_then(Value::as_str).unwrap_or("?")
                )));
            };
            let (boost, where_) = max_boost(&cfg);
            if boost > self.options.max_boost_db {
                return Err(DspError::Policy(format!(
                    "restoring {kind} binding {} would enable config {cid} with \
                     +{boost} dB over the hard +{} dB cap: {where_:?}",
                    s.get("name").and_then(Value::as_str).unwrap_or("?"),
                    self.options.max_boost_db
                )));
            }
        }
        let (configs, bindings) = self.fetch_state().await?;
        let pre_snapshot = self
            .store
            .save(
                &format!("before rollback to {id}"),
                &snapshot_state(&configs, &bindings, &self.identity),
            )
            .map_err(|e| DspError::Storage(format!("{}: {e}", self.store.dir().display())))?;
        let mut restored = Vec::new();
        let mut errors = Vec::new();
        for c in &to_restore {
            let cid = c.get("id").and_then(Value::as_i64).unwrap_or(0);
            let Ok(payload) = serde_json::to_string(c) else {
                continue;
            };
            match self
                .call(
                    &format!("{V2}/saveDSPConfig"),
                    &[("dspConfig", payload.as_str())],
                )
                .await
            {
                Ok(_) => restored.push(cid),
                Err(e) => {
                    errors.push(format!("saveDSPConfig {cid}: {e}"));
                    break; // stop at the first failure; each written config stands alone
                }
            }
        }
        // Any failed write stops every later write, bindings included; the
        // readback below reports where the device actually stands.
        if errors.is_empty() {
            for (kind, s, cid) in &restored_bindings {
                if let Err(e) = self.set_binding(kind, s, on(s, "enable"), *cid).await {
                    errors.push(format!(
                        "setDSPSource {kind} {}: {e}",
                        s.get("name").and_then(Value::as_str).unwrap_or("?")
                    ));
                    break; // stop at the first failure
                }
            }
        }
        let after_configs = self.fetch_configs().await?;
        let mut mismatch = Vec::new();
        for c in &wanted_configs {
            let Some(cid) = c.get("id").and_then(Value::as_i64) else {
                continue;
            };
            if let Some(now) = find_config_opt(&after_configs, cid) {
                mismatch.extend(diff_json(c, &now, &format!("config {cid}")));
            }
        }
        let after_bindings = self.fetch_bindings().await?;
        for kind in ["dsp", "eq"] {
            for s in state
                .get("bindings")
                .and_then(|b| b.get(kind))
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                let Some(n) = after_bindings
                    .get(kind)
                    .iter()
                    .find(|n| n.get("id") == s.get("id"))
                else {
                    continue;
                };
                if on(n, "enable") != on(s, "enable") || n.get("eqId") != s.get("eqId") {
                    mismatch.push(format!(
                        "{} {}: expected on={} config={}, read back on={} config={}",
                        kind,
                        s.get("name").and_then(Value::as_str).unwrap_or("?"),
                        on(s, "enable"),
                        s.get("eqId").and_then(Value::as_i64).unwrap_or(0),
                        on(n, "enable"),
                        n.get("eqId").and_then(Value::as_i64).unwrap_or(0)
                    ));
                }
            }
        }
        Ok(RollbackOutcome {
            restored_to: id,
            reason,
            pre_snapshot,
            restored,
            missing_now,
            errors,
            mismatch,
        })
    }

    // -- device access ------------------------------------------------------------

    async fn call(&self, path: &str, query: &[(&str, &str)]) -> Result<Value, DspError> {
        let body = self
            .gateway
            .get(path, query)
            .await
            .map_err(DspError::Transport)?;
        match body.get("status") {
            Some(Value::String(s)) if s == "200" => Ok(body),
            Some(Value::Number(n)) if n.as_i64() == Some(200) => Ok(body),
            other => Err(DspError::Malformed(format!(
                "{path} returned status {other:?}"
            ))),
        }
    }

    async fn fetch_configs(&self) -> Result<Vec<Value>, DspError> {
        let body = self
            .call(
                &format!("{V2}/getDSPConfigList"),
                &[("offset", "0"), ("count", "50")],
            )
            .await?;
        Ok(body
            .get("dspConfig")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default())
    }

    async fn fetch_config(&self, cid: i64) -> Result<Value, DspError> {
        find_config(&self.fetch_configs().await?, cid)
    }

    async fn fetch_bindings(&self) -> Result<Bindings, DspError> {
        let dsp = self
            .call(&format!("{V2}/getDSPSourceInList"), &[("isDSP", "1")])
            .await?
            .get("eqSourceList")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let eq = self
            .call(&format!("{V2}/getDSPSourceInList"), &[("isDSP", "0")])
            .await?
            .get("eqSourceList")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        Ok(Bindings { dsp, eq })
    }

    async fn fetch_state(&self) -> Result<(Vec<Value>, Bindings), DspError> {
        Ok((self.fetch_configs().await?, self.fetch_bindings().await?))
    }

    async fn set_binding(
        &self,
        kind: &str,
        s: &Value,
        enable: bool,
        eq_id: i64,
    ) -> Result<(), DspError> {
        let q: Vec<(String, String)> = vec![
            (
                "id".into(),
                s.get("id").map(value_string).unwrap_or_default(),
            ),
            (
                "sourceType".into(),
                s.get("sourceType")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
            ),
            ("enable".into(), if enable { "1" } else { "0" }.into()),
            ("eqId".into(), eq_id.to_string()),
            ("isDSP".into(), if kind == "dsp" { "1" } else { "0" }.into()),
        ];
        let qs: Vec<(&str, &str)> = q.iter().map(|(a, b)| (a.as_str(), b.as_str())).collect();
        self.call(&format!("{V2}/setDSPSource"), &qs)
            .await
            .map(|_| ())
    }
}

/// Tool output for `eversolo_dsp_snapshots`. [`Dsp::snapshots`] is newest
/// first, so `limit` keeps the newest N snapshots.
pub fn snapshots_json(metas: &[SnapshotMeta], limit: usize) -> Value {
    Value::Array(
        metas
            .iter()
            .take(limit)
            .map(|meta| {
                json!({
                    "id": meta.id,
                    "taken_at_ms": meta.taken_at_ms,
                    "reason": meta.reason,
                })
            })
            .collect(),
    )
}

// --- value helpers ---------------------------------------------------------------

fn value_string(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

fn on(v: &Value, key: &str) -> bool {
    v.get(key).and_then(Value::as_bool) == Some(true)
}

fn num(v: &Value, key: &str, default: f64) -> f64 {
    v.get(key).and_then(Value::as_f64).unwrap_or(default)
}

fn band_list<'a>(v: &'a Value, key: &str) -> Vec<&'a Value> {
    v.get(key)
        .and_then(Value::as_array)
        .map(|l| l.iter().collect())
        .unwrap_or_default()
}

fn find_config(configs: &[Value], cid: i64) -> Result<Value, DspError> {
    find_config_opt(configs, cid)
        .ok_or_else(|| DspError::NotFound(format!("DSP config id={cid} not found")))
}

fn find_config_opt(configs: &[Value], cid: i64) -> Option<Value> {
    configs
        .iter()
        .find(|c| c.get("id").and_then(Value::as_i64) == Some(cid))
        .cloned()
}

/// Largest audible positive gain and where it is (ported from the reference).
fn max_boost(cfg: &Value) -> (f64, Vec<String>) {
    let mut hits: Vec<(f64, String)> = Vec::new();
    for (side, sfx) in [("L", ""), ("R", "Right")] {
        if on(cfg, &format!("enableEQ{sfx}")) {
            for (i, b) in band_list(cfg, &format!("audioTunningEQList{sfx}"))
                .into_iter()
                .enumerate()
            {
                let bypass = b.get("bypass").and_then(Value::as_bool).unwrap_or(false);
                let gain = num(b, "gain", 0.0);
                let is_gain_type = b
                    .get("type")
                    .and_then(Value::as_i64)
                    .is_some_and(|t| GAIN_TYPES.contains(&t));
                if !bypass && is_gain_type && gain > 0.0 {
                    hits.push((
                        gain,
                        format!("PEQ{side}[{i}] {}Hz +{gain}dB", num(b, "fc", 0.0)),
                    ));
                }
            }
        }
        if on(cfg, &format!("enableGeq{sfx}")) {
            for b in band_list(cfg, &format!("eqGeqGainBeans{sfx}")) {
                let gain = num(b, "gain", 0.0);
                if gain > 0.0 {
                    hits.push((
                        gain,
                        format!("GEQ{side} {}Hz +{gain}dB", num(b, "freq", 0.0)),
                    ));
                }
            }
        }
        if on(cfg, &format!("enableLoudness{sfx}"))
            && num(cfg, &format!("loudness{sfx}"), 0.0) > 0.0
        {
            hits.push((
                0.0,
                format!(
                    "loudness{side} Lv.{} (boosts bass)",
                    num(cfg, &format!("loudness{sfx}"), 0.0)
                ),
            ));
        }
    }
    let top = hits.iter().map(|(g, _)| *g).fold(0.0, f64::max);
    (top, hits.into_iter().map(|(_, w)| w).collect())
}

/// Device range validation (ported from the reference).
fn validate(cfg: &Value) -> Vec<String> {
    let mut errs = Vec::new();
    for sfx in ["", "Right"] {
        for (i, b) in band_list(cfg, &format!("audioTunningEQList{sfx}"))
            .into_iter()
            .enumerate()
        {
            if !(-15.0..=15.0).contains(&num(b, "gain", 0.0)) {
                errs.push(format!("PEQ{sfx}[{i}] gain outside ±15"));
            }
            if !(20.0..=20000.0).contains(&num(b, "fc", 20.0)) {
                errs.push(format!("PEQ{sfx}[{i}] fc outside 20–20000"));
            }
            if !(0.1..=100.0).contains(&num(b, "q", 1.0)) {
                errs.push(format!("PEQ{sfx}[{i}] q outside 0.1–100"));
            }
            if b.get("type")
                .and_then(Value::as_i64)
                .is_none_or(|t| filter_type_name(t).is_none())
            {
                errs.push(format!("PEQ{sfx}[{i}] invalid type"));
            }
        }
        for b in band_list(cfg, &format!("eqGeqGainBeans{sfx}")) {
            if !(-20.0..=20.0).contains(&num(b, "gain", 0.0)) {
                errs.push(format!("GEQ{sfx} {}Hz outside ±20", num(b, "freq", 0.0)));
            }
        }
        if !(0.0..=4.0).contains(&num(cfg, &format!("loudness{sfx}"), 0.0)) {
            errs.push(format!("loudness{sfx} must be 0–4"));
        }
    }
    if !(-6.0..=6.0).contains(&num(cfg, "balance", 0.0)) {
        errs.push("balance must be -6–6".into());
    }
    errs
}

/// Apply one change key to a config copy (ported from the reference
/// `_apply_change`, including the `both:` twin and editable-field rules).
fn apply_change(cfg: &mut Value, key: &str, value: &Value) -> Result<(), String> {
    let keys: Vec<String> = if let Some(rest) = key.strip_prefix("both:") {
        let twin = match rest.split_once('[') {
            Some((base, rest)) => format!("{base}Right[{rest}"),
            None => format!("{rest}Right"),
        };
        vec![rest.to_string(), twin]
    } else {
        vec![key.to_string()]
    };
    keys.iter().try_for_each(|k| apply_one(cfg, k, value))
}

fn apply_one(cfg: &mut Value, k: &str, value: &Value) -> Result<(), String> {
    let (base, rest) = match k.split_once('[') {
        Some((b, r)) => (b, Some(r)),
        None => (k, None),
    };
    if !EDITABLE.contains(&base) {
        let mut all = EDITABLE.to_vec();
        all.sort_unstable();
        return Err(format!("{base} is not editable; editable: {all:?}"));
    }
    let Some(rest) = rest else {
        if cfg.get(base).is_some_and(Value::is_array) {
            return Err(format!(
                "{base} is a list; address it as {base}[index].field"
            ));
        }
        cfg[base] = value.clone();
        return Ok(());
    };
    let (idx_s, field) = rest
        .split_once("].")
        .ok_or_else(|| format!("{k}: expected [index].field"))?;
    let idx: usize = idx_s
        .parse()
        .map_err(|_| format!("{k}: bad index {idx_s:?}"))?;
    let list = cfg.get(base).and_then(Value::as_array);
    let count = list.map(Vec::len).unwrap_or(0);
    {
        let item = list
            .and_then(|l| l.get(idx))
            .ok_or_else(|| format!("{k}: index out of range ({count} bands)"))?;
        if base.starts_with("audio") && !BAND_FIELDS.contains(&field) {
            return Err(format!("{k}: {field} is not a PEQ band field"));
        }
        if item.get(field).is_none() {
            return Err(format!(
                "{k}: field {field} does not exist or is not editable"
            ));
        }
    }
    cfg[base][idx][field] = value.clone();
    Ok(())
}

fn show(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// Structural diff of two JSON values (ported from the reference `_diff`).
pub fn diff_json(a: &Value, b: &Value, path: &str) -> Vec<String> {
    match (a, b) {
        (Value::Object(x), Value::Object(y)) => {
            let mut keys: Vec<&String> = x.keys().collect();
            for k in y.keys() {
                if !x.contains_key(k) {
                    keys.push(k);
                }
            }
            keys.sort();
            let mut out = Vec::new();
            for k in keys {
                let p = if path.is_empty() {
                    k.clone()
                } else {
                    format!("{path}.{k}")
                };
                out.extend(diff_json(
                    x.get(k).unwrap_or(&Value::Null),
                    y.get(k).unwrap_or(&Value::Null),
                    &p,
                ));
            }
            out
        }
        (Value::Array(x), Value::Array(y)) if x.len() == y.len() => x
            .iter()
            .zip(y)
            .enumerate()
            .flat_map(|(i, (p, r))| diff_json(p, r, &format!("{path}[{i}]")))
            .collect(),
        _ if a == b => Vec::new(),
        _ => vec![format!("{}. {} → {}", path, show(a), show(b))],
    }
}

fn binding_summary(s: &Value) -> Value {
    json!({
        "id": s.get("id"),
        "name": s.get("name"),
        "tag": s.get("sourceType"),
        "on": on(s, "enable"),
        "config": s.get("eqId"),
    })
}

fn peq_bands(list: &Value) -> Value {
    Value::Array(
        list.as_array()
            .map(|bands| {
                bands
                    .iter()
                    .enumerate()
                    .map(|(i, b)| {
                        let t = b.get("type").and_then(Value::as_i64);
                        json!({
                            "band": i,
                            "type": match t.and_then(filter_type_name) { Some(name) => json!(name), None => b.get("type").cloned().unwrap_or(Value::Null) },
                            "fc": b.get("fc"),
                            "gain": b.get("gain"),
                            "q": b.get("q"),
                            "bypass": b.get("bypass").and_then(Value::as_bool).unwrap_or(false),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default(),
    )
}

fn geq_map(list: &Value) -> Value {
    let mut map = serde_json::Map::new();
    for b in list.as_array().map(Vec::as_slice).unwrap_or_default() {
        if let Some(freq) = b.get("freq") {
            map.insert(
                value_string(freq),
                b.get("gain").cloned().unwrap_or(Value::Null),
            );
        }
    }
    Value::Object(map)
}

fn level(v: &Value, enabled_key: &str, value_key: &str) -> Value {
    if on(v, enabled_key) {
        v.get(value_key).cloned().unwrap_or(Value::Null)
    } else {
        Value::String("off".into())
    }
}

/// Summary of one config, mirroring the reference `dsp_status` output.
fn summarize_cfg(c: &Value) -> Value {
    let (boost, boosts) = max_boost(c);
    json!({
        "id": c.get("id"),
        "name": c.get("name"),
        "peq_on": [c.get("enableEQ"), c.get("enableEQRight")],
        "geq_on": [c.get("enableGeq"), c.get("enableGeqRight")],
        "loudness": [level(c, "enableLoudness", "loudness"), level(c, "enableLoudnessRight", "loudnessRight")],
        "eq_preset": [c.get("eqPresetType"), c.get("eqPresetTypeRight")],
        "hpf": [level(c, "enableHpf", "highFrequency"), level(c, "enableHpfRight", "highFrequencyRight")],
        "lpf": [level(c, "enableLpf", "lowFrequency"), level(c, "enableLpfRight", "lowFrequencyRight")],
        "balance": c.get("balance"),
        "delay": [c.get("leftDelay"), c.get("rightDelay")],
        "fir_on": c.get("enableFir"),
        "compressor_on": [c.get("enableCompress"), c.get("enableCompressRight")],
        "peq_L": peq_bands(c.get("audioTunningEQList").unwrap_or(&Value::Null)),
        "geq_L": geq_map(c.get("eqGeqGainBeans").unwrap_or(&Value::Null)),
        "peq_R": if c.get("audioTunningEQListRight") != c.get("audioTunningEQList") {
            peq_bands(c.get("audioTunningEQListRight").unwrap_or(&Value::Null))
        } else { Value::Null },
        "geq_R": if c.get("eqGeqGainBeansRight") != c.get("eqGeqGainBeans") {
            geq_map(c.get("eqGeqGainBeansRight").unwrap_or(&Value::Null))
        } else { Value::Null },
        "max_boost_db": boost,
        "boosts": boosts,
    })
}
