//! DSP tests against a simulated device: the gateway trait is implemented
//! over an in-memory Zidoo v2 device with a write log, failure injection and
//! an exclusion knob, so preview/apply/switch/preset/rollback guards run
//! without hardware.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};

use eversolo_rs_mcp::dsp::{
    Changes, DeviceExclusion, DeviceIdentity, Dsp, DspError, DspGateway, DspOptions, FILTER_TYPES,
    MAX_PENDING_PLANS,
};
use eversolo_rs_mcp::snapshots::SnapshotStore;

const FREQS: [i64; 15] = [
    20, 25, 31, 40, 50, 63, 80, 100, 125, 160, 200, 250, 315, 400, 500,
];

// --- simulated device -----------------------------------------------------------

#[derive(Default)]
struct SimState {
    configs: Vec<Value>,
    dsp: Vec<Value>,
    eq: Vec<Value>,
    presets: Value,
    /// Preset id -> (freq, gain) curve the device loads on setDSPPresetEQ.
    curves: Vec<(i64, Vec<(i64, f64)>)>,
    /// Every attempted write, in order, for assertions.
    writes: Vec<String>,
    /// When set, the Nth write attempt fails (1-based); writes stop there.
    fail_nth_write: Option<usize>,
    /// When set, every read fails at the transport level.
    fail_reads: bool,
    /// The device-side control guarantee this simulation offers.
    exclusion: DeviceExclusion,
}

/// In-memory Eversolo speaking the verified Zidoo v2 DSP endpoints.
#[derive(Clone, Default)]
struct Sim(Arc<Mutex<SimState>>);

impl Sim {
    fn writes(&self) -> Vec<String> {
        self.0.lock().unwrap().writes.clone()
    }
    fn write_count(&self) -> usize {
        self.0.lock().unwrap().writes.len()
    }
    fn set_fail_nth(&self, n: Option<usize>) {
        self.0.lock().unwrap().fail_nth_write = n;
    }
    fn set_fail_reads(&self, fail: bool) {
        self.0.lock().unwrap().fail_reads = fail;
    }
    fn set_exclusion(&self, exclusion: DeviceExclusion) {
        self.0.lock().unwrap().exclusion = exclusion;
    }
    /// Hide one preset's curve, as a transport that cannot establish it would.
    fn drop_curve(&self, preset_id: i64) {
        self.0
            .lock()
            .unwrap()
            .curves
            .retain(|(pid, _)| *pid != preset_id);
    }
    fn edit_config(&self, id: i64, f: impl FnOnce(&mut Value)) {
        let mut st = self.0.lock().unwrap();
        if let Some(c) = st.configs.iter_mut().find(|c| c["id"].as_i64() == Some(id)) {
            f(c);
        }
    }
    fn remove_config(&self, id: i64) {
        self.0
            .lock()
            .unwrap()
            .configs
            .retain(|c| c["id"].as_i64() != Some(id));
    }
    fn config(&self, id: i64) -> Value {
        let st = self.0.lock().unwrap();
        st.configs
            .iter()
            .find(|c| c["id"].as_i64() == Some(id))
            .unwrap()
            .clone()
    }
    fn binding_on(&self, kind: &str, name: &str) -> bool {
        let st = self.0.lock().unwrap();
        let list = if kind == "dsp" { &st.dsp } else { &st.eq };
        list.iter()
            .find(|s| s["name"].as_str() == Some(name))
            .and_then(|s| s["enable"].as_bool())
            .unwrap_or(false)
    }
    fn seed() -> Sim {
        let peq: Vec<Value> = (0..10)
            .map(|_| json!({"type": 6, "fc": 1000, "gain": 0.0, "q": 1.0, "bypass": false}))
            .collect();
        let geq: Vec<Value> = FREQS
            .iter()
            .map(|f| json!({"freq": f, "gain": 0.0}))
            .collect();
        let config = |id: i64, name: &str, boosted: bool| {
            json!({
                "id": id,
                "name": name,
                "enableEQ": true, "enableEQRight": true,
                "audioTunningEQList": peq,
                "audioTunningEQListRight": peq,
                "enableGeq": true, "enableGeqRight": true,
                "eqGeqGainBeans": geq,
                "eqGeqGainBeansRight": geq,
                "enableLoudness": false, "loudness": 0,
                "enableLoudnessRight": false, "loudnessRight": 0,
                "enableHpf": true, "highFrequency": 20,
                "enableHpfRight": true, "highFrequencyRight": 20,
                "enableLpf": true, "lowFrequency": 20000,
                "enableLpfRight": true, "lowFrequencyRight": 20000,
                "balance": 0, "leftDelay": 0.0, "rightDelay": 0.0,
                "eqPresetType": 0, "eqPresetTypeRight": 0,
                "enableLHPF": false, "enableLHPFRight": false,
                "enableFir": false, "enableCompress": false, "enableCompressRight": false,
                "boosted_geq": boosted,
            })
        };
        let sim = Sim::default();
        {
            let mut st = sim.0.lock().unwrap();
            let mut loud = config(2, "Loud", true);
            loud["eqGeqGainBeans"][0] = json!({"freq": 20, "gain": 6.0});
            st.configs = vec![config(1, "Default", false), loud];
            st.dsp = vec![
                json!({"id": 11, "name": "XMOS", "sourceType": "XMOS", "enable": true, "eqId": 1}),
                json!({"id": 12, "name": "BT", "sourceType": "BT", "enable": false, "eqId": 1}),
            ];
            st.eq = vec![
                json!({"id": 21, "name": "XLR/RCA", "sourceType": "XLRRCAOUT", "enable": true, "eqId": 1}),
                json!({"id": 22, "name": "HDMI", "sourceType": "HDMIOUT", "enable": false, "eqId": 2}),
            ];
            st.presets = json!({"status": "200", "list": [
                {"id": 1, "name": "Flat"},
                {"id": 2, "name": "Bass Booster"},
            ]});
            st.curves = vec![
                (1, FREQS.iter().map(|f| (*f, 0.0)).collect()),
                (2, vec![(25, 6.0), (63, 4.0)]),
            ];
            st.exclusion = DeviceExclusion::Enforced;
        }
        sim
    }
}

impl DspGateway for Sim {
    fn exclusion(&self) -> DeviceExclusion {
        self.0.lock().unwrap().exclusion
    }

    fn preset_curve(&self, preset_id: i64) -> Option<Vec<(i64, f64)>> {
        self.0
            .lock()
            .unwrap()
            .curves
            .iter()
            .find(|(pid, _)| *pid == preset_id)
            .map(|(_, curve)| curve.clone())
    }

    async fn get(&self, path: &str, query: &[(&str, &str)]) -> Result<Value, String> {
        let mut st = self.0.lock().unwrap();
        if st.fail_reads {
            return Err("simulated offline device".into());
        }
        let param = |name: &str| {
            query
                .iter()
                .find(|(k, _)| *k == name)
                .map(|(_, v)| *v)
                .unwrap_or("")
        };
        let attempt = |st: &mut SimState, desc: String| -> Result<(), String> {
            st.writes.push(desc.clone());
            if st.fail_nth_write == Some(st.writes.len()) {
                Err(format!("simulated failure at write {desc}"))
            } else {
                Ok(())
            }
        };
        match path {
            "/ZidooMusicControl/v2/getDSPConfigList" => {
                let mut configs = st.configs.clone();
                configs.sort_by_key(|c| c["id"].as_i64().unwrap_or(0));
                Ok(json!({"status": "200", "dspConfig": configs}))
            }
            "/ZidooMusicControl/v2/getDSPSourceInList" => {
                let list = if param("isDSP") == "1" {
                    st.dsp.clone()
                } else {
                    st.eq.clone()
                };
                Ok(json!({"status": "200", "eqSourceList": list}))
            }
            "/ZidooMusicControl/v2/getDSPPresetList" => Ok(st.presets.clone()),
            "/ZidooMusicControl/v2/saveDSPConfig" => {
                let cfg: Value = serde_json::from_str(param("dspConfig"))
                    .map_err(|e| format!("bad dspConfig payload: {e}"))?;
                let id = cfg["id"].as_i64().unwrap_or(0);
                attempt(&mut st, format!("saveDSPConfig id={id}"))?;
                match st.configs.iter_mut().find(|c| c["id"].as_i64() == Some(id)) {
                    Some(slot) => *slot = cfg,
                    None => st.configs.push(cfg),
                }
                Ok(json!({"status": "200"}))
            }
            "/ZidooMusicControl/v2/setDSPSource" => {
                let id: i64 = param("id")
                    .parse()
                    .map_err(|e: std::num::ParseIntError| e.to_string())?;
                let enable = param("enable") == "1";
                let eq_id: i64 = param("eqId")
                    .parse()
                    .map_err(|e: std::num::ParseIntError| e.to_string())?;
                let is_dsp = param("isDSP") == "1";
                attempt(&mut st, format!("setDSPSource id={id} enable={enable}"))?;
                let list = if is_dsp { &mut st.dsp } else { &mut st.eq };
                let slot = list
                    .iter_mut()
                    .find(|s| s["id"].as_i64() == Some(id))
                    .ok_or("binding vanished")?;
                slot["enable"] = json!(enable);
                slot["eqId"] = json!(eq_id);
                Ok(json!({"status": "200"}))
            }
            "/ZidooMusicControl/v2/setDSPPresetEQ" => {
                let id: i64 = param("id")
                    .parse()
                    .map_err(|e: std::num::ParseIntError| e.to_string())?;
                let preset: i64 = param("type")
                    .parse()
                    .map_err(|e: std::num::ParseIntError| e.to_string())?;
                let right = param("isRight") == "1";
                attempt(
                    &mut st,
                    format!("setDSPPresetEQ id={id} preset={preset} right={right}"),
                )?;
                let curve = st
                    .curves
                    .iter()
                    .find(|(pid, _)| *pid == preset)
                    .map(|(_, c)| c.clone());
                let Some(curve) = curve else {
                    return Err(format!("preset {preset} unknown"));
                };
                let beans_key = if right {
                    "eqGeqGainBeansRight"
                } else {
                    "eqGeqGainBeans"
                };
                if let Some(cfg) = st.configs.iter_mut().find(|c| c["id"].as_i64() == Some(id))
                    && let Some(beans) = cfg[beans_key].as_array_mut()
                {
                    for bean in beans.iter_mut() {
                        if let Some((_, gain)) = curve
                            .iter()
                            .find(|(f, _)| *f == bean["freq"].as_i64().unwrap_or(-1))
                        {
                            bean["gain"] = json!(gain);
                        }
                    }
                }
                Ok(json!({"status": "200"}))
            }
            other => Err(format!("unexpected path {other}")),
        }
    }
}

// --- harness ----------------------------------------------------------------------

fn temp_dir(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("eversolo-dsp-test-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

fn identity(device: &str) -> DeviceIdentity {
    DeviceIdentity {
        device: device.into(),
        model: "DMP-T10".into(),
        firmware: "2.1.7".into(),
    }
}

fn harness(name: &str) -> (Dsp<Sim>, Sim, std::path::PathBuf) {
    harness_with(name, DspOptions::default())
}

fn harness_with(name: &str, options: DspOptions) -> (Dsp<Sim>, Sim, std::path::PathBuf) {
    let sim = Sim::seed();
    let dir = temp_dir(name);
    let store = SnapshotStore::new(dir.clone());
    let dsp = Dsp::new(sim.clone(), store, identity(name), options);
    (dsp, sim, dir)
}

fn store_at(dir: std::path::PathBuf) -> SnapshotStore {
    SnapshotStore::new(dir)
}

// --- tests -------------------------------------------------------------------------

#[tokio::test]
async fn status_reads_without_writes() {
    let (dsp, sim, _dir) = harness("status");
    let status = dsp.status(None).await.unwrap();
    assert_eq!(sim.write_count(), 0, "status must not write");
    assert_eq!(status["live_configs"], json!([1]));
    assert_eq!(status["bindings"]["dsp"][0]["on"], json!(true));
    assert_eq!(status["bindings"]["eq"][1]["config"], json!(2));
    assert_eq!(status["configs"][0]["name"], "Default");
    assert_eq!(status["configs"][1]["max_boost_db"], json!(6.0));
    assert_eq!(status["presets"]["2"], "Bass Booster");
    assert_eq!(status["filter_types"]["6"], "PEAK");
    assert_eq!(status["filter_types"]["14"], "1STAPF");
    assert_eq!(status["limits"]["boost_cap_db"], json!(3.0));
    assert_eq!(FILTER_TYPES.len(), 14);
}

#[tokio::test]
async fn preview_reports_diff_and_boost() {
    let (mut dsp, sim, _dir) = harness("preview");
    let plan = dsp
        .preview(
            1,
            &Changes::new().set("both:audioTunningEQList[0].gain", -2.0),
        )
        .await
        .unwrap();
    assert!(
        plan.diff
            .iter()
            .any(|d| d.contains("audioTunningEQList[0].gain") && d.contains("-2"))
    );
    assert!(plan.live);
    assert_eq!(plan.max_boost_db, 0.0);
    assert_eq!(sim.write_count(), 0, "preview writes nothing");
    assert_eq!(
        dsp.snapshots().unwrap().len(),
        0,
        "preview snapshots nothing"
    );
}

#[tokio::test]
async fn preview_rejects_bad_keys_and_ranges() {
    let (mut dsp, _sim, _dir) = harness("preview-bad");
    let err = dsp
        .preview(1, &Changes::new().set("nonsense", 1))
        .await
        .unwrap_err();
    assert!(matches!(err, DspError::Invalid(_)), "{err}");
    let err = dsp
        .preview(
            1,
            &Changes::new().set("both:audioTunningEQList[99].gain", 1.0),
        )
        .await
        .unwrap_err();
    assert!(matches!(err, DspError::Invalid(_)), "{err}");
    let err = dsp
        .preview(
            1,
            &Changes::new().set("both:audioTunningEQList[0].gain", 30.0),
        )
        .await
        .unwrap_err();
    assert!(matches!(err, DspError::Invalid(_)), "{err}");
    // A no-op edit is rejected like any other invalid plan.
    let err = dsp
        .preview(1, &Changes::new().set("audioTunningEQList[0].gain", 0.0))
        .await
        .unwrap_err();
    assert!(matches!(err, DspError::Invalid(_)), "{err}");
}

#[tokio::test]
async fn apply_writes_once_snapshots_and_consumes_plan() {
    let (mut dsp, sim, dir) = harness("apply-ok");
    let plan = dsp
        .preview(
            1,
            &Changes::new().set("both:audioTunningEQList[0].gain", -2.0),
        )
        .await
        .unwrap();
    let outcome = dsp.apply(&plan.id).await.unwrap();
    assert!(outcome.ok(), "{outcome:?}");
    assert!(outcome.written);
    assert_eq!(sim.writes(), vec!["saveDSPConfig id=1".to_string()]);
    assert_eq!(sim.config(1)["audioTunningEQList"][0]["gain"], json!(-2.0));
    assert_eq!(
        sim.config(1)["audioTunningEQListRight"][0]["gain"],
        json!(-2.0)
    );
    let snaps = dsp.snapshots().unwrap();
    assert_eq!(snaps.len(), 1);
    assert_eq!(snaps[0].reason, format!("apply {}", plan.id));
    assert!(dir.join(format!("{}.json", snaps[0].id)).exists());
    // Replay is rejected: the plan is single-use.
    let err = dsp.apply(&plan.id).await.unwrap_err();
    assert!(matches!(err, DspError::UnknownPlan(_)), "{err}");
    assert_eq!(sim.write_count(), 1, "replay writes nothing");
}

#[tokio::test]
async fn apply_rejected_after_external_edit() {
    let (mut dsp, sim, _dir) = harness("apply-stale");
    let plan = dsp
        .preview(
            1,
            &Changes::new().set("both:audioTunningEQList[0].gain", -2.0),
        )
        .await
        .unwrap();
    sim.edit_config(1, |c| c["balance"] = json!(2));
    let err = dsp.apply(&plan.id).await.unwrap_err();
    assert!(matches!(err, DspError::Stale(_)), "{err}");
    assert_eq!(sim.write_count(), 0, "stale apply writes nothing");
}

#[tokio::test]
async fn apply_rejected_after_expiry() {
    let (mut dsp, sim, _dir) = harness_with(
        "apply-expired",
        DspOptions::default().with_plan_ttl(Duration::ZERO),
    );
    let plan = dsp
        .preview(
            1,
            &Changes::new().set("both:audioTunningEQList[0].gain", -2.0),
        )
        .await
        .unwrap();
    let err = dsp.apply(&plan.id).await.unwrap_err();
    assert!(matches!(err, DspError::Expired(_)), "{err}");
    assert_eq!(sim.write_count(), 0);
}

#[tokio::test]
async fn apply_rejected_on_wrong_device() {
    let sim = Sim::seed();
    let dir = temp_dir("wrong-device");
    let mut a = Dsp::new(
        sim.clone(),
        store_at(dir.join("a")),
        identity("a"),
        DspOptions::default(),
    );
    let mut b = Dsp::new(
        sim.clone(),
        store_at(dir.join("b")),
        DeviceIdentity {
            device: "b".into(),
            model: "PLAY".into(),
            firmware: "1.0.0".into(),
        },
        DspOptions::default(),
    );
    let plan = a
        .preview(1, &Changes::new().set("balance", 1.0))
        .await
        .unwrap();
    assert_eq!(plan.device, "a");
    let err = b.apply(&plan.id).await.unwrap_err();
    assert!(matches!(err, DspError::UnknownPlan(_)), "{err}");
    assert_eq!(sim.write_count(), 0, "wrong-device apply writes nothing");
    // The owning device still applies it.
    assert!(a.apply(&plan.id).await.unwrap().ok());
    assert_eq!(sim.config(1)["balance"], json!(1.0));
}

#[tokio::test]
async fn boost_cap_is_hard_with_no_override() {
    let (mut dsp, sim, _dir) = harness("boost-hard");
    let plan = dsp
        .preview(
            1,
            &Changes::new().set("both:audioTunningEQList[0].gain", 6.0),
        )
        .await
        .unwrap();
    assert_eq!(plan.max_boost_db, 6.0);
    assert!(!plan.boosts.is_empty());
    let err = dsp.apply(&plan.id).await.unwrap_err();
    assert!(matches!(err, DspError::Policy(_)), "{err}");
    assert_eq!(sim.write_count(), 0, "policy denial writes nothing");
    // Exactly at the cap passes: the limit is inclusive.
    let plan = dsp
        .preview(
            1,
            &Changes::new().set("both:audioTunningEQList[0].gain", 3.0),
        )
        .await
        .unwrap();
    let outcome = dsp.apply(&plan.id).await.unwrap();
    assert!(outcome.ok(), "{outcome:?}");
    assert_eq!(sim.config(1)["audioTunningEQList"][0]["gain"], json!(3.0));
}

#[tokio::test]
async fn apply_fails_when_snapshot_cannot_persist() {
    let sim = Sim::seed();
    let blocker = temp_dir("snapshot-blocked");
    std::fs::write(&blocker, "i am a file, not a directory").unwrap();
    let mut dsp = Dsp::new(
        sim.clone(),
        store_at(blocker),
        identity("blocked"),
        DspOptions::default(),
    );
    let plan = dsp
        .preview(
            1,
            &Changes::new().set("both:audioTunningEQList[0].gain", -2.0),
        )
        .await
        .unwrap();
    let err = dsp.apply(&plan.id).await.unwrap_err();
    assert!(matches!(err, DspError::Storage(_)), "{err}");
    assert_eq!(
        sim.write_count(),
        0,
        "snapshot failure aborts before writes"
    );
}

#[tokio::test]
async fn apply_reports_partial_failure_without_auto_rollback() {
    let (mut dsp, sim, _dir) = harness("apply-partial");
    let plan = dsp
        .preview(
            1,
            &Changes::new().set("both:audioTunningEQList[0].gain", -2.0),
        )
        .await
        .unwrap();
    sim.set_fail_nth(Some(1));
    let outcome = dsp.apply(&plan.id).await.unwrap();
    assert!(!outcome.ok());
    assert!(!outcome.written);
    assert_eq!(outcome.errors.len(), 1);
    // The failed write is still logged; nothing else followed (no auto-rollback).
    assert_eq!(sim.writes(), vec!["saveDSPConfig id=1".to_string()]);
    // The device still holds the old value, so readback reports the mismatch.
    assert!(
        outcome
            .readback_mismatch
            .iter()
            .any(|m| m.contains("audioTunningEQList[0].gain"))
    );
    // The pre-apply snapshot exists and can undo the (unwritten) change.
    assert_eq!(dsp.snapshots().unwrap().len(), 1);
}

#[tokio::test]
async fn balance_loudness_and_delay_route_through_same_validation() {
    let (mut dsp, sim, _dir) = harness("scalar-keys");
    let plan = dsp
        .preview(
            1,
            &Changes::new()
                .set("balance", 3.0)
                .set("both:enableLoudness", true)
                .set("both:loudness", 1),
        )
        .await
        .unwrap();
    assert!(plan.diff.iter().any(|d| d.starts_with("balance")));
    let outcome = dsp.apply(&plan.id).await.unwrap();
    assert!(outcome.ok(), "{outcome:?}");
    assert_eq!(sim.config(1)["balance"], json!(3.0));
    assert_eq!(sim.config(1)["loudnessRight"], json!(1));
    // Out of range on the same path family is refused at preview.
    let err = dsp
        .preview(1, &Changes::new().set("balance", 9.0))
        .await
        .unwrap_err();
    assert!(matches!(err, DspError::Invalid(_)), "{err}");
}

#[tokio::test]
async fn state_dependent_writes_need_device_guarantee() {
    let (mut dsp, sim, _dir) = harness("exclusion");
    sim.set_exclusion(DeviceExclusion::Unknown);
    // Reads still work without any guarantee.
    assert!(dsp.status(None).await.is_ok());
    let plan = dsp
        .preview(1, &Changes::new().set("balance", 1.0))
        .await
        .unwrap();
    assert!(matches!(
        dsp.apply(&plan.id).await.unwrap_err(),
        DspError::Unsupported(_)
    ));
    assert!(matches!(
        dsp.switch("dsp", "XMOS", false, None).await.unwrap_err(),
        DspError::Unsupported(_)
    ));
    assert!(matches!(
        dsp.preset(1, "Flat", "both", true).await.unwrap_err(),
        DspError::Unsupported(_)
    ));
    assert!(matches!(
        dsp.rollback(None).await.unwrap_err(),
        DspError::Unsupported(_)
    ));
    assert_eq!(sim.write_count(), 0, "denied mutations write nothing");
    // The plan survives the denial; a guarantee unblocks it.
    sim.set_exclusion(DeviceExclusion::ConditionalWrites);
    assert!(dsp.apply(&plan.id).await.unwrap().ok());
    assert_eq!(sim.write_count(), 1);
}

#[tokio::test]
async fn switch_sets_binding_with_snapshot_and_readback() {
    let (mut dsp, sim, _dir) = harness("switch");
    let outcome = dsp.switch("dsp", "XMOS", false, None).await.unwrap();
    assert!(outcome.ok(), "{outcome:?}");
    assert_eq!(
        sim.writes(),
        vec!["setDSPSource id=11 enable=false".to_string()]
    );
    assert_eq!(outcome.changed[0].name, "XMOS");
    assert!(!outcome.changed[0].on);
    assert!(!sim.binding_on("dsp", "XMOS"));
    assert_eq!(dsp.snapshots().unwrap().len(), 1);
    // Unknown target is a not-found with the available names.
    let err = dsp.switch("dsp", "SPDIF", true, None).await.unwrap_err();
    assert!(matches!(err, DspError::NotFound(_)), "{err}");
    let err = dsp.switch("midi", "XMOS", true, None).await.unwrap_err();
    assert!(matches!(err, DspError::Invalid(_)), "{err}");
}

#[tokio::test]
async fn switch_stops_at_first_failure() {
    let (mut dsp, sim, _dir) = harness("switch-stop");
    sim.set_fail_nth(Some(1));
    let outcome = dsp.switch("dsp", "all", false, None).await.unwrap();
    assert!(!outcome.ok());
    assert_eq!(outcome.errors.len(), 1);
    // The failed attempt is logged; the second binding is never tried.
    assert_eq!(
        sim.writes(),
        vec!["setDSPSource id=11 enable=false".to_string()]
    );
    // Readback shows XMOS still on: reported, not retried.
    assert!(outcome.mismatch.iter().any(|m| m.contains("XMOS")));
    assert!(!sim.binding_on("dsp", "BT"));
}

#[tokio::test]
async fn switch_enable_denies_boosted_config_hard() {
    let (mut dsp, sim, _dir) = harness("switch-boost");
    // Config 2 carries +6 dB GEQ, over the +3 dB hard cap.
    let err = dsp.switch("eq", "HDMIOUT", true, None).await.unwrap_err();
    assert!(matches!(err, DspError::Policy(_)), "{err}");
    assert_eq!(sim.write_count(), 0);
    // Disabling is safe at any gain.
    let outcome = dsp.switch("dsp", "XMOS", false, None).await.unwrap();
    assert!(outcome.ok(), "{outcome:?}");
}

#[tokio::test]
async fn preset_enforces_confirm_and_hard_cap_before_any_write() {
    let (mut dsp, sim, _dir) = harness("preset");
    // Live config with GEQ on: the audible-at-once confirm gate holds first.
    let err = dsp
        .preset(1, "Bass Booster", "both", false)
        .await
        .unwrap_err();
    assert!(matches!(err, DspError::Policy(_)), "{err}");
    assert_eq!(sim.write_count(), 0);
    // Confirm granted, but Bass Booster peaks at +6 dB over the +3 dB hard
    // cap: denied before any snapshot or write, not repaired afterwards.
    let err = dsp
        .preset(1, "bass booster", "both", true)
        .await
        .unwrap_err();
    assert!(matches!(err, DspError::Policy(_)), "{err}");
    assert_eq!(sim.write_count(), 0, "over-cap preset writes nothing");
    assert_eq!(
        dsp.snapshots().unwrap().len(),
        0,
        "over-cap preset snapshots nothing"
    );
    // A transport that cannot establish the curve denies the preset outright.
    sim.drop_curve(2);
    let err = dsp
        .preset(1, "Bass Booster", "both", true)
        .await
        .unwrap_err();
    assert!(matches!(err, DspError::Unsupported(_)), "{err}");
    assert_eq!(sim.write_count(), 0, "unknown curve writes nothing");
    assert_eq!(dsp.snapshots().unwrap().len(), 0);
    // A known flat curve passes every check and lands on both sides.
    let outcome = dsp.preset(1, "Flat", "both", true).await.unwrap();
    assert!(outcome.ok(), "{outcome:?}");
    assert_eq!(outcome.preset, "Flat");
    assert_eq!(outcome.max_boost_db, 0.0);
    assert_eq!(outcome.geq_enabled, vec![true, true]);
    assert_eq!(sim.write_count(), 2, "one write per channel side");
    assert_eq!(sim.config(1)["eqGeqGainBeans"][1]["gain"], json!(0.0));
    assert_eq!(sim.config(1)["eqGeqGainBeansRight"][1]["gain"], json!(0.0));
    let err = dsp.preset(1, "Nope", "both", true).await.unwrap_err();
    assert!(matches!(err, DspError::NotFound(_)), "{err}");
    let err = dsp.preset(1, "Flat", "surround", true).await.unwrap_err();
    assert!(matches!(err, DspError::Invalid(_)), "{err}");
}

#[tokio::test]
async fn switch_enable_denies_missing_or_rebound_configs() {
    let (mut dsp, sim, _dir) = harness("switch-missing");
    // XMOS points at config 1; delete it and enabling must be denied.
    sim.remove_config(1);
    let err = dsp.switch("dsp", "XMOS", true, None).await.unwrap_err();
    assert!(matches!(err, DspError::NotFound(_)), "{err}");
    // Rebinding to an absent config is denied the same way.
    let err = dsp
        .switch("eq", "HDMIOUT", true, Some(9))
        .await
        .unwrap_err();
    assert!(matches!(err, DspError::NotFound(_)), "{err}");
    assert_eq!(sim.write_count(), 0, "denied switches write nothing");
    assert_eq!(
        dsp.snapshots().unwrap().len(),
        0,
        "denied switches snapshot nothing"
    );
}

#[tokio::test]
async fn rollback_restores_configs_and_bindings() {
    let (mut dsp, sim, _dir) = harness("rollback");
    let plan = dsp
        .preview(
            1,
            &Changes::new().set("both:audioTunningEQList[0].gain", -2.0),
        )
        .await
        .unwrap();
    dsp.apply(&plan.id).await.unwrap();
    // External edits after the apply: config drift plus a switched-off input.
    sim.edit_config(1, |c| c["balance"] = json!(4));
    sim.0.lock().unwrap().dsp[0]["enable"] = json!(false);
    let outcome = dsp.rollback(None).await.unwrap();
    assert!(outcome.ok(), "{outcome:?}");
    // Only the drifted config is rewritten; untouched ones are left alone.
    assert_eq!(outcome.restored, vec![1]);
    // The latest snapshot predates the apply, so the rollback undoes it.
    assert_eq!(sim.config(1)["audioTunningEQList"][0]["gain"], json!(0.0));
    assert_eq!(sim.config(1)["balance"], json!(0));
    assert!(sim.binding_on("dsp", "XMOS"), "binding must be restored");
    // The pre-rollback snapshot makes the rollback itself undoable.
    let snaps = dsp.snapshots().unwrap();
    assert_eq!(snaps.len(), 2);
    assert!(
        snaps
            .iter()
            .any(|s| s.reason == format!("before rollback to {}", outcome.restored_to))
    );
    let undo = dsp.rollback(Some(&outcome.pre_snapshot)).await.unwrap();
    assert!(undo.ok(), "{undo:?}");
    assert_eq!(sim.config(1)["balance"], json!(4));
    assert_eq!(sim.config(1)["audioTunningEQList"][0]["gain"], json!(-2.0));
    assert!(!sim.binding_on("dsp", "XMOS"));
}

#[tokio::test]
async fn rollback_reports_missing_configs_and_stops_on_write_failure() {
    let (mut dsp, sim, _dir) = harness("rollback-partial");
    let plan = dsp
        .preview(1, &Changes::new().set("balance", 1.0))
        .await
        .unwrap();
    dsp.apply(&plan.id).await.unwrap(); // snapshot now holds configs 1 and 2
    sim.remove_config(2);
    sim.set_fail_nth(Some(2)); // write #1 was the apply; the restore write fails
    let outcome = dsp.rollback(None).await.unwrap();
    assert!(!outcome.ok());
    assert_eq!(outcome.missing_now, vec![2]);
    assert_eq!(outcome.errors.len(), 1, "one failed restore, then stop");
    assert!(outcome.restored.is_empty());
    assert_eq!(
        sim.writes().len(),
        2,
        "apply save + failed restore, no auto-rollback"
    );
    // Config 1 still carries the post-apply edit because its restore failed.
    assert_eq!(sim.config(1)["balance"], json!(1.0));
    assert_eq!(
        dsp.snapshots().unwrap().len(),
        2,
        "restore state + pre-rollback"
    );
}

#[tokio::test]
async fn rollback_denies_over_cap_restore_before_any_write() {
    let (mut dsp, sim, _dir) = harness("rollback-overcap");
    let plan = dsp
        .preview(1, &Changes::new().set("balance", 1.0))
        .await
        .unwrap();
    dsp.apply(&plan.id).await.unwrap();
    // Drift the boosted config (its snapshot version peaks at +6 dB) so the
    // rollback would have to rewrite it.
    sim.edit_config(2, |c| c["balance"] = json!(2));
    let err = dsp.rollback(None).await.unwrap_err();
    assert!(matches!(err, DspError::Policy(_)), "{err}");
    assert_eq!(sim.write_count(), 1, "denied before any further write");
    assert_eq!(
        dsp.snapshots().unwrap().len(),
        1,
        "not even a pre-rollback snapshot"
    );
}

#[tokio::test]
async fn rollback_checks_snapshot_identity() {
    let sim = Sim::seed();
    let dir = temp_dir("identity");
    let mut a = Dsp::new(
        sim.clone(),
        store_at(dir.clone()),
        identity("a"),
        DspOptions::default(),
    );
    let plan = a
        .preview(1, &Changes::new().set("balance", 1.0))
        .await
        .unwrap();
    a.apply(&plan.id).await.unwrap();
    let mut b = Dsp::new(
        sim.clone(),
        store_at(dir.clone()),
        DeviceIdentity {
            device: "b".into(),
            model: "PLAY".into(),
            firmware: "1.0.0".into(),
        },
        DspOptions::default(),
    );
    // Another device sharing the store cannot restore its snapshots.
    let err = b.rollback(None).await.unwrap_err();
    assert!(matches!(err, DspError::Policy(_)), "{err}");
    assert_eq!(sim.write_count(), 1, "only the apply wrote");
    // A legacy snapshot without an identity binding is refused too.
    std::fs::write(
        dir.join("0000000000001-000000.json"),
        json!({
            "ts_ms": 1,
            "reason": "legacy",
            "state": {"configs": [], "bindings": {"dsp": [], "eq": []}}
        })
        .to_string(),
    )
    .unwrap();
    let err = b.rollback(Some("0000000000001-000000")).await.unwrap_err();
    assert!(matches!(err, DspError::Policy(_)), "{err}");
    // The owning device still rolls back.
    let outcome = a.rollback(None).await.unwrap();
    assert!(outcome.ok(), "{outcome:?}");
    assert_eq!(sim.config(1)["balance"], json!(0));
}

#[tokio::test]
async fn rollback_without_snapshots_is_not_found() {
    let (mut dsp, _sim, _dir) = harness("rollback-empty");
    let err = dsp.rollback(None).await.unwrap_err();
    assert!(matches!(err, DspError::NotFound(_)), "{err}");
    let err = dsp.rollback(Some("9999")).await.unwrap_err();
    assert!(matches!(err, DspError::Storage(_)), "{err}");
}

#[tokio::test]
async fn snapshot_retention_is_bounded() {
    let sim = Sim::seed();
    let dir = temp_dir("retention");
    let store = SnapshotStore::new(dir.clone()).with_retention(2);
    let mut dsp = Dsp::new(
        sim.clone(),
        store,
        identity("retention"),
        DspOptions::default(),
    );
    for i in 0..3 {
        let plan = dsp
            .preview(1, &Changes::new().set("balance", i as f64 + 1.0))
            .await
            .unwrap();
        dsp.apply(&plan.id).await.unwrap();
    }
    let snaps = dsp.snapshots().unwrap();
    assert_eq!(snaps.len(), 2, "oldest snapshot pruned");
    assert_eq!(sim.writes().len(), 3);
    // Malformed leftover files are ignored, not fatal.
    std::fs::write(dir.join("junk.json"), "{not json").unwrap();
    std::fs::write(dir.join("notanid.json"), "{}").unwrap();
    assert_eq!(dsp.snapshots().unwrap().len(), 2);
}

#[tokio::test]
async fn snapshot_store_is_private_and_rejects_symlinks() {
    let sim = Sim::seed();
    let dir = temp_dir("private-store");
    let store = SnapshotStore::new(dir.clone());
    let mut dsp = Dsp::new(
        sim.clone(),
        store,
        identity("private"),
        DspOptions::default(),
    );
    let plan = dsp
        .preview(1, &Changes::new().set("balance", 1.0))
        .await
        .unwrap();
    dsp.apply(&plan.id).await.unwrap();
    use std::os::unix::fs::PermissionsExt;
    let dir_mode = std::fs::metadata(&dir).unwrap().permissions().mode();
    assert_eq!(dir_mode & 0o777, 0o700);
    let snap = dsp.snapshots().unwrap().remove(0);
    let file_mode = std::fs::metadata(dir.join(format!("{}.json", snap.id)))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(file_mode & 0o777, 0o600);
}

#[tokio::test]
async fn preview_prunes_expired_and_evicts_oldest_plans() {
    // Expiry: with zero TTL every plan is dead on arrival, so the second
    // insertion prunes the first — it is unknown, not merely expired.
    let (mut dsp, _sim, _dir) = harness_with(
        "plan-prune",
        DspOptions::default().with_plan_ttl(Duration::ZERO),
    );
    let first = dsp
        .preview(1, &Changes::new().set("balance", 1.0))
        .await
        .unwrap();
    let second = dsp
        .preview(1, &Changes::new().set("balance", 2.0))
        .await
        .unwrap();
    let err = dsp.apply(&first.id).await.unwrap_err();
    assert!(matches!(err, DspError::UnknownPlan(_)), "{err}");
    let err = dsp.apply(&second.id).await.unwrap_err();
    assert!(matches!(err, DspError::Expired(_)), "{err}");
    // Cap: one preview past the hard cap evicts the oldest plan; the newest
    // survives the eviction (proven below by a stale-but-known apply).
    // Balances stay within the ±6 range via modulo; collisions are fine
    // because every plan still diffs against the unchanged config.
    let (mut dsp, sim, _dir) = harness("plan-cap");
    let mut plans = Vec::new();
    for i in 0..=MAX_PENDING_PLANS {
        plans.push(
            dsp.preview(1, &Changes::new().set("balance", (i % 6) as f64 + 1.0))
                .await
                .unwrap(),
        );
    }
    let err = dsp.apply(&plans[0].id).await.unwrap_err();
    assert!(matches!(err, DspError::UnknownPlan(_)), "{err}");
    // The oldest survivor still applies cleanly.
    let outcome = dsp.apply(&plans[1].id).await.unwrap();
    assert!(outcome.ok(), "{outcome:?}");
    assert_eq!(sim.config(1)["balance"], json!(2.0));
    // The newest plan survived eviction too — it is merely stale after that
    // apply, which still proves it was never dropped.
    let err = dsp.apply(&plans[MAX_PENDING_PLANS].id).await.unwrap_err();
    assert!(matches!(err, DspError::Stale(_)), "{err}");
}

#[tokio::test]
async fn rollback_stops_binding_writes_after_config_failure() {
    let (mut dsp, sim, _dir) = harness("rollback-stop");
    let plan = dsp
        .preview(1, &Changes::new().set("balance", 1.0))
        .await
        .unwrap();
    dsp.apply(&plan.id).await.unwrap(); // write #1
    // Drift both a config and a binding so the rollback must write both.
    sim.edit_config(1, |c| c["balance"] = json!(5));
    sim.0.lock().unwrap().dsp[0]["enable"] = json!(false);
    sim.set_fail_nth(Some(2)); // the restore save fails
    let outcome = dsp.rollback(None).await.unwrap();
    assert!(!outcome.ok());
    assert_eq!(outcome.errors.len(), 1);
    // apply save + failed restore save; the drifted binding is never written.
    assert_eq!(
        sim.writes().len(),
        2,
        "config failure stops binding writes too"
    );
    assert!(!sim.binding_on("dsp", "XMOS"), "binding stays drifted");
    assert!(outcome.mismatch.iter().any(|m| m.contains("XMOS")));
    assert_eq!(
        sim.config(1)["balance"],
        json!(5),
        "config restore failed and stood"
    );
}

#[tokio::test]
async fn rollback_denies_reenabling_over_cap_binding() {
    let (mut dsp, sim, _dir) = harness("rollback-reenable");
    // An external editor turns HDMIOUT (config 2, +6 dB GEQ) on.
    sim.0.lock().unwrap().eq[1]["enable"] = json!(true);
    // A legitimate switch then disables it, snapshotting the on-state.
    let outcome = dsp.switch("eq", "HDMIOUT", false, None).await.unwrap();
    assert!(outcome.ok(), "{outcome:?}");
    assert_eq!(sim.write_count(), 1);
    // Rolling back to that snapshot would re-enable the over-cap binding:
    // the same hard cap switch enforces, denied before any write.
    let err = dsp.rollback(None).await.unwrap_err();
    assert!(matches!(err, DspError::Policy(_)), "{err}");
    // Only the disable wrote; the denied rollback issued no setDSPSource.
    assert_eq!(
        sim.writes(),
        vec!["setDSPSource id=22 enable=false".to_string()]
    );
    assert!(!sim.binding_on("eq", "HDMI"));
    assert_eq!(
        dsp.snapshots().unwrap().len(),
        1,
        "denial takes no pre-rollback snapshot"
    );
}

#[tokio::test]
async fn rollback_denies_reenabling_binding_with_missing_config() {
    let (mut dsp, sim, _dir) = harness("rollback-dangling");
    // An external editor turns HDMIOUT (config 2) on; a legitimate switch
    // disables it, snapshotting the on-state while config 2 still exists.
    sim.0.lock().unwrap().eq[1]["enable"] = json!(true);
    let outcome = dsp.switch("eq", "HDMIOUT", false, None).await.unwrap();
    assert!(outcome.ok(), "{outcome:?}");
    sim.remove_config(2);
    // Rolling back would re-enable a binding whose config is gone: the
    // device's answer is unverified, so the rollback denies with zero writes.
    let err = dsp.rollback(None).await.unwrap_err();
    assert!(matches!(err, DspError::Policy(_)), "{err}");
    assert_eq!(
        sim.writes(),
        vec!["setDSPSource id=22 enable=false".to_string()]
    );
    assert_eq!(
        dsp.snapshots().unwrap().len(),
        1,
        "denial takes no pre-rollback snapshot"
    );
    assert!(!sim.binding_on("eq", "HDMI"));
}

#[tokio::test]
async fn snapshots_list_is_newest_first_and_bounded() {
    let (mut dsp, sim, _dir) = harness("snap-list");
    for i in 0..3 {
        let plan = dsp
            .preview(1, &Changes::new().set("balance", i as f64 + 1.0))
            .await
            .unwrap();
        dsp.apply(&plan.id).await.unwrap();
    }
    let metas = dsp.snapshots().unwrap();
    assert_eq!(metas.len(), 3);
    assert!(metas[0].taken_at_ms >= metas[1].taken_at_ms, "newest first");
    assert!(metas[1].taken_at_ms >= metas[2].taken_at_ms, "newest first");
    // The tool contract: limit 1 keeps the newest, not the oldest.
    let out = eversolo_rs_mcp::dsp::snapshots_json(&metas, 1);
    let arr = out.as_array().unwrap();
    assert_eq!(arr.len(), 1);
    assert_eq!(arr[0]["id"], json!(metas[0].id));
    assert_eq!(arr[0]["reason"], json!(metas[0].reason));
    // A limit beyond the store returns all, still newest-first.
    let out = eversolo_rs_mcp::dsp::snapshots_json(&metas, 10);
    assert_eq!(out.as_array().unwrap().len(), 3);
    assert_eq!(sim.write_count(), 3, "listing wrote nothing extra");
}

#[tokio::test]
async fn gateway_transport_error_surfaces_as_error() {
    let sim = Sim::seed();
    sim.set_fail_reads(true);
    let dir = temp_dir("transport");
    let dsp = Dsp::new(
        sim.clone(),
        store_at(dir),
        identity("t"),
        DspOptions::default(),
    );
    // A failing read is a transport error, not a silent empty state.
    let err = dsp.status(None).await.unwrap_err();
    assert!(matches!(err, DspError::Transport(_)), "{err}");
}
