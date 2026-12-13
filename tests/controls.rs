//! Task 2 write-engine tests: a loopback fake device exercises per-device
//! policy, readback reconciliation, fail-closed denials and Wake-on-LAN.
//!
//! The controls module is pulled in with `#[path]` so it can be developed and
//! verified before `src/device.rs` / `src/tools.rs` wiring lands.

#[path = "../src/controls.rs"]
mod controls;

use std::io::{BufRead, BufReader, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicI64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::thread;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::join;

use controls::{
    Approval, Command, CommandKind, ControlError, Controls, ControlsConfig, DeviceIdentity,
    Outcome, VolumePolicy, WolConfig, query_param, wol_packet,
};

// --- loopback fake device --------------------------------------------------------------------

/// getModel behavior override, for the transport edge cases.
#[derive(Clone, Copy, PartialEq)]
enum ModelMode {
    Normal,
    Redirect,
    Malformed,
    TooLarge,
    /// Oversize body without content-length: the bound must hold mid-stream.
    TooLargeChunked,
}

struct Fake {
    model: &'static str,
    firmware: &'static str,
    model_mode: ModelMode,
    /// Drop the HTTP reply for write paths to simulate a lost response.
    drop_writes: bool,
    /// Omit `volumeData` from getState.
    no_volume: bool,
    /// Serve getState as non-JSON.
    malformed_state: bool,
    /// Power option tags the device reports.
    power_tags: Vec<&'static str>,
    requests: StdMutex<Vec<String>>,
    play_status: AtomicI32,
    position: AtomicI64,
    volume: AtomicI32,
    is_mute: AtomicBool,
    input_index: AtomicI32,
    output_index: AtomicI32,
}

impl Fake {
    fn now() -> Arc<Fake> {
        Arc::new(Fake::new())
    }

    fn now_with(setup: impl FnOnce(&mut Fake)) -> Arc<Fake> {
        let mut fake = Fake::new();
        setup(&mut fake);
        Arc::new(fake)
    }

    fn new() -> Fake {
        Fake {
            model: "DMP-T10",
            firmware: "2.1.7",
            model_mode: ModelMode::Normal,
            drop_writes: false,
            no_volume: false,
            malformed_state: false,
            power_tags: vec!["screen", "poweroff", "reboot"],
            requests: StdMutex::new(Vec::new()),
            play_status: AtomicI32::new(1),
            position: AtomicI64::new(60_000),
            volume: AtomicI32::new(120),
            is_mute: AtomicBool::new(false),
            input_index: AtomicI32::new(0),
            output_index: AtomicI32::new(0),
        }
    }

    fn state_json(&self) -> Value {
        let muted = self.is_mute.load(Ordering::SeqCst);
        let volume = if self.no_volume {
            Value::Null
        } else {
            // The device reports 0 while muted; the hidden level only
            // becomes visible after unmute.
            let current = if muted {
                0
            } else {
                self.volume.load(Ordering::SeqCst)
            };
            json!({
                "currenttVolume": current,
                "minVolume": 0,
                "maxVolume": 200,
                "isMute": muted,
            })
        };
        json!({
            "state": "play",
            "everSoloPlayInfo": {
                "playStatus": self.play_status.load(Ordering::SeqCst),
                "currentPosition": self.position.load(Ordering::SeqCst),
            },
            "volumeData": volume,
        })
    }

    /// Handle one request target (path plus query); returns the raw HTTP
    /// response, or "" to drop the connection without replying.
    fn serve(&self, path: &str) -> String {
        self.requests.lock().unwrap().push(path.to_string());
        let route = path.split('?').next().unwrap_or("/");
        let is_write = !route.rsplit('/').next().unwrap_or("get").starts_with("get");
        if self.malformed_state && route == "/ZidooMusicControl/v2/getState" {
            return http_response(200, "{not json");
        }

        let body: Value = match route {
            "/ZidooControlCenter/getModel" => match self.model_mode {
                ModelMode::Normal => json!({
                    "model": self.model,
                    "deviceName": "Eversolo T10",
                    "firmware": self.firmware,
                    "net_mac": "AA:BB:CC:DD:EE:FF",
                    "ip": "192.168.1.64",
                }),
                ModelMode::Malformed | ModelMode::TooLarge | ModelMode::TooLargeChunked => {
                    Value::Null
                }
                ModelMode::Redirect => Value::Null,
            },
            "/ZidooMusicControl/v2/getState" => self.state_json(),
            "/ZidooMusicControl/v2/getInputAndOutputList" => json!({
                "inputIndex": self.input_index.load(Ordering::SeqCst),
                "inputData": [
                    {"tag": "HDMI", "name": "HDMI"},
                    {"tag": "ROON", "name": "Roon"},
                    {"tag": "OPT", "name": "Optical"},
                    {"tag": "COAX", "name": "Coaxial"}
                ],
                "outputIndex": self.output_index.load(Ordering::SeqCst),
                "outputData": [
                    {"tag": "AAA", "name": "Alpha", "enable": 1},
                    {"tag": "BBB", "name": "Beta", "enable": true},
                    {"tag": "CCC", "name": "Gamma", "enable": 0}
                ],
            }),
            "/ZidooMusicControl/v2/getPowerOption" => json!({
                "data": self.power_tags.iter().map(|tag| json!({
                    "tag": tag,
                    "name": if *tag == "screen" { "Turn off screen" } else { tag },
                })).collect::<Vec<_>>(),
            }),
            "/ZidooMusicControl/v2/playOrPause" => {
                let next = if self.play_status.load(Ordering::SeqCst) == 1 {
                    2
                } else {
                    1
                };
                self.play_status.store(next, Ordering::SeqCst);
                json!({})
            }
            "/ZidooMusicControl/v2/seekTo" => {
                let ms: i64 = query_param(path, "time")
                    .expect("seek carries time")
                    .parse()
                    .expect("numeric time");
                self.position.store(ms, Ordering::SeqCst);
                json!({})
            }
            "/ZidooMusicControl/v2/setDevicesVolume" => {
                let v: i32 = query_param(path, "volume")
                    .expect("volume write carries volume")
                    .parse()
                    .expect("numeric volume");
                self.volume.store(v, Ordering::SeqCst);
                json!({})
            }
            "/ZidooMusicControl/v2/setMuteVolume" => {
                let mute = query_param(path, "isMute").as_deref() == Some("1");
                self.is_mute.store(mute, Ordering::SeqCst);
                json!({})
            }
            "/ZidooMusicControl/v2/setInputList" => {
                let i: i32 = query_param(path, "index")
                    .expect("index")
                    .parse()
                    .expect("numeric");
                self.input_index.store(i, Ordering::SeqCst);
                json!({})
            }
            "/ZidooMusicControl/v2/setOutInputList" => {
                let i: i32 = query_param(path, "index")
                    .expect("index")
                    .parse()
                    .expect("numeric");
                self.output_index.store(i, Ordering::SeqCst);
                json!({})
            }
            "/ZidooControlCenter/RemoteControl/sendkey" => {
                match query_param(path, "key").as_deref() {
                    Some("Key.VolumeUp") => {
                        let v = (self.volume.load(Ordering::SeqCst) + 2).min(200);
                        self.volume.store(v, Ordering::SeqCst);
                    }
                    Some("Key.VolumeDown") => {
                        let v = (self.volume.load(Ordering::SeqCst) - 2).max(0);
                        self.volume.store(v, Ordering::SeqCst);
                    }
                    _ => {}
                }
                json!({})
            }
            _ => json!({}),
        };

        if is_write && self.drop_writes {
            return String::new(); // connection closes with no response
        }
        match self.model_mode {
            ModelMode::Redirect if route == "/ZidooControlCenter/getModel" => {
                "HTTP/1.1 302 Found\r\nlocation: http://example.invalid/model\r\ncontent-length: 0\r\nconnection: close\r\n\r\n".to_string()
            }
            ModelMode::Malformed if route == "/ZidooControlCenter/getModel" => {
                http_response(200, "<html>not json</html>")
            }
            ModelMode::TooLarge if route == "/ZidooControlCenter/getModel" => {
                http_response(200, &"x".repeat(2 * 1024 * 1024))
            }
            ModelMode::TooLargeChunked if route == "/ZidooControlCenter/getModel" => format!(
                "HTTP/1.1 200 Response\r\ncontent-type: application/json\r\nconnection: close\r\n\r\n{}",
                "x".repeat(2 * 1024 * 1024)
            ),
            _ => http_response(200, &body.to_string()),
        }
    }
}

fn http_response(status: u16, body: &str) -> String {
    format!(
        "HTTP/1.1 {status} Response\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    )
}

struct Mock {
    host: String,
    port: u16,
    stop: Arc<AtomicBool>,
}

impl Drop for Mock {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect((self.host.as_str(), self.port));
    }
}

fn mock(handler: impl Fn(&str) -> String + Send + 'static) -> Mock {
    mock_on("127.0.0.1", handler)
}

fn mock_on(host: &str, handler: impl Fn(&str) -> String + Send + 'static) -> Mock {
    let listener = TcpListener::bind(format!("{host}:0")).unwrap();
    let port = listener.local_addr().unwrap().port();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_for_thread = Arc::clone(&stop);
    thread::spawn(move || {
        for stream in listener.incoming() {
            if stop_for_thread.load(Ordering::SeqCst) {
                break;
            }
            let Ok(mut stream) = stream else { continue };
            if stop_for_thread.load(Ordering::SeqCst) {
                break;
            }
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            if reader.read_line(&mut line).is_ok() {
                let path = line.split_whitespace().nth(1).unwrap_or("/").to_string();
                let response = handler(&path);
                let _ = stream.write_all(response.as_bytes());
                let _ = stream.flush();
                let _ = stream.shutdown(Shutdown::Write);
            }
        }
    });
    Mock {
        host: host.to_string(),
        port,
        stop,
    }
}

fn spawn_fake(fake: Arc<Fake>) -> Mock {
    mock(move |path| fake.serve(path))
}

// --- helpers ---------------------------------------------------------------------------------

fn all_kinds() -> Vec<CommandKind> {
    CommandKind::ALL.to_vec()
}

fn controls_config(port: u16) -> ControlsConfig {
    ControlsConfig {
        host: "127.0.0.1".into(),
        port,
        identity: DeviceIdentity {
            model: "DMP-T10".into(),
            firmware: "2.1.7".into(),
        },
        volume: VolumePolicy {
            ceiling: 160,
            max_step_up: 5,
        },
        allow: all_kinds(),
        wol: Some(WolConfig {
            mac: "AA:BB:CC:DD:EE:FF".into(),
            broadcast: Some("127.0.0.1".into()),
        }),
        permissive: false,
    }
}

fn controls(port: u16) -> Controls {
    Controls::new(controls_config(port))
        .expect("valid config")
        .require_exclusive_access(true)
}

/// Recorded write requests (anything whose last path segment is not a `get*`).
fn writes(fake: &Fake) -> Vec<String> {
    fake.requests
        .lock()
        .unwrap()
        .iter()
        .filter(|p| {
            let route = p.split('?').next().unwrap_or("/");
            !route.rsplit('/').next().unwrap_or("get").starts_with("get")
        })
        .cloned()
        .collect()
}

fn detail(outcome: &Outcome) -> &Value {
    match outcome {
        Outcome::Verified { detail } | Outcome::Unverified { detail } => detail,
    }
}

// --- transport and readback --------------------------------------------------------------------

#[tokio::test]
async fn play_pause_verifies_via_readback() {
    let fake = Fake::now();
    let m = spawn_fake(Arc::clone(&fake));
    let c = controls(m.port);
    let outcome = c.execute(Command::PlayPause).await.expect("executes");
    assert!(outcome.is_verified(), "{outcome:?}");
    assert_eq!(fake.play_status.load(Ordering::SeqCst), 2);
    assert_eq!(writes(&fake).len(), 1);
    assert!(writes(&fake)[0].starts_with("/ZidooMusicControl/v2/playOrPause"));
}

#[tokio::test]
async fn lost_toggle_reply_is_reconciled_not_replayed() {
    let fake = Fake::now_with(|f| f.drop_writes = true);
    let m = spawn_fake(Arc::clone(&fake));
    let c = controls(m.port);
    let outcome = c.execute(Command::PlayPause).await.expect("executes");
    // Exactly one toggle reached the device; the lost reply was reconciled
    // with a readback instead of replaying.
    assert_eq!(writes(&fake).len(), 1);
    assert!(
        outcome.is_verified(),
        "readback confirmed the toggle: {outcome:?}"
    );
    assert_eq!(detail(&outcome)["reconciled"], json!(true));
}

#[tokio::test]
async fn lost_reply_without_effect_reports_unverified() {
    let fake = Fake::now_with(|f| f.drop_writes = true);
    // The device applies the toggle but the reply is lost, and the status
    // snaps back (external controller): reconciliation must not invent a win.
    let reset_fake = Arc::clone(&fake);
    let m = mock(move |path| {
        let out = reset_fake.serve(path);
        if path.contains("playOrPause") {
            reset_fake.play_status.store(1, Ordering::SeqCst);
        }
        out
    });
    let c = controls(m.port);
    let outcome = c.execute(Command::PlayPause).await.expect("executes");
    assert!(
        !outcome.is_verified(),
        "unchanged status is unverified: {outcome:?}"
    );
    assert_eq!(writes(&fake).len(), 1);
}

#[tokio::test]
async fn seek_verifies_position_readback() {
    let fake = Fake::now();
    let m = spawn_fake(Arc::clone(&fake));
    let c = controls(m.port);
    let outcome = c
        .execute(Command::Seek { seconds: 120.0 })
        .await
        .expect("executes");
    assert!(outcome.is_verified(), "{outcome:?}");
    assert_eq!(detail(&outcome)["seek_ms"], json!(120_000));
    let write = &writes(&fake)[0];
    assert!(write.starts_with("/ZidooMusicControl/v2/seekTo"));
    assert_eq!(query_param(write, "time").as_deref(), Some("120000"));
}

// --- volume policy -----------------------------------------------------------------------------

#[tokio::test]
async fn seek_survives_extreme_untrusted_positions() {
    // The device position is untrusted metadata: extreme values must not
    // overflow the readback comparison, they simply stay unverified.
    for extreme in [i64::MAX, i64::MIN] {
        let fake = Fake::now();
        let f = Arc::clone(&fake);
        let m = mock(move |path| {
            let out = f.serve(path);
            if path.contains("seekTo") {
                f.position.store(extreme, Ordering::SeqCst);
            }
            out
        });
        let c = controls(m.port);
        let outcome = c
            .execute(Command::Seek { seconds: 60.0 })
            .await
            .expect("no overflow");
        assert!(
            !outcome.is_verified(),
            "extreme {extreme} is unverified: {outcome:?}"
        );
    }
}

#[tokio::test]
async fn volume_set_within_limits_verifies() {
    let fake = Fake::now(); // current volume 120
    let m = spawn_fake(Arc::clone(&fake));
    let c = controls(m.port);
    let outcome = c
        .execute(Command::VolumeSet { value: 124 }) // +4 steps, under ceiling 160
        .await
        .expect("executes");
    assert!(outcome.is_verified(), "{outcome:?}");
    assert_eq!(detail(&outcome)["after"], json!(124));
    assert_eq!(fake.volume.load(Ordering::SeqCst), 124);
}

#[tokio::test]
async fn unsafe_gain_is_denied_with_zero_writes() {
    // Above the local ceiling.
    let fake = Fake::now();
    let m = spawn_fake(Arc::clone(&fake));
    let c = controls(m.port);
    let err = c
        .execute(Command::VolumeSet { value: 165 })
        .await
        .expect_err("ceiling denies");
    assert_eq!(err.category(), "denied");
    assert!(err.message().contains("ceiling"), "{}", err.message());
    assert_eq!(writes(&fake).len(), 0);

    // Above the single-call step limit (ceiling fine).
    let err = c
        .execute(Command::VolumeSet { value: 140 })
        .await
        .expect_err("step denies");
    assert_eq!(err.category(), "denied");
    assert!(err.message().contains("steps"), "{}", err.message());
    assert_eq!(writes(&fake).len(), 0);

    // Outside the device scale.
    let err = c
        .execute(Command::VolumeSet { value: 250 })
        .await
        .expect_err("scale denies");
    assert_eq!(err.category(), "denied");
    assert_eq!(writes(&fake).len(), 0);
}

#[tokio::test]
async fn volume_set_denied_without_known_current() {
    let fake = Fake::now_with(|f| f.no_volume = true);
    let m = spawn_fake(Arc::clone(&fake));
    let c = controls(m.port);
    let err = c
        .execute(Command::VolumeSet { value: 100 })
        .await
        .expect_err("unknown current denies");
    assert_eq!(err.category(), "denied");
    assert_eq!(writes(&fake).len(), 0);
}

#[tokio::test]
async fn volume_key_steps_verify() {
    let fake = Fake::now(); // 120
    let m = spawn_fake(Arc::clone(&fake));
    let c = controls(m.port);
    let outcome = c.execute(Command::VolumeUp).await.expect("executes");
    assert!(outcome.is_verified(), "{outcome:?}");
    assert_eq!(fake.volume.load(Ordering::SeqCst), 122);
    let outcome = c.execute(Command::VolumeDown).await.expect("executes");
    assert!(outcome.is_verified(), "{outcome:?}");
    assert_eq!(fake.volume.load(Ordering::SeqCst), 120);
}

#[tokio::test]
async fn mute_and_unmute_readback_and_level_gate() {
    let fake = Fake::now();
    let m = spawn_fake(Arc::clone(&fake));
    let c = controls(m.port);
    c.execute(Command::VolumeSet { value: 122 })
        .await
        .expect("set within limits");
    let outcome = c.execute(Command::Mute).await.expect("executes");
    assert!(outcome.is_verified(), "{outcome:?}");
    assert_eq!(detail(&outcome)["is_mute"], json!(true));

    // Muted, the device hides the level and nothing cached proves it:
    // unmute denies with zero additional writes.
    let err = c.execute(Command::Unmute).await.expect_err("hidden level");
    assert_eq!(err.category(), "denied");
    assert!(err.message().contains("authoritative"), "{}", err.message());
    assert_eq!(writes(&fake).len(), 2);
}

#[tokio::test]
async fn unmute_requires_fresh_authoritative_level() {
    // Already unmuted: the device itself reports the audible level, so the
    // idempotent unmute is provable.
    let fake = Fake::now();
    let m = spawn_fake(Arc::clone(&fake));
    let c = controls(m.port);
    let outcome = c.execute(Command::Unmute).await.expect("executes");
    assert!(outcome.is_verified(), "{outcome:?}");
    assert_eq!(writes(&fake).len(), 1);

    // An authoritative level above the ceiling denies before any write.
    let fake = Fake::now_with(|f| f.volume = AtomicI32::new(170));
    let m = spawn_fake(Arc::clone(&fake));
    let c = controls(m.port);
    let err = c.execute(Command::Unmute).await.expect_err("above ceiling");
    assert_eq!(err.category(), "denied");
    assert!(err.message().contains("ceiling"), "{}", err.message());
    assert_eq!(writes(&fake).len(), 0);

    // No volumeData at all: unprovable even while unmuted.
    let fake = Fake::now_with(|f| f.no_volume = true);
    let m = spawn_fake(Arc::clone(&fake));
    let c = controls(m.port);
    let err = c.execute(Command::Unmute).await.expect_err("unprovable");
    assert_eq!(err.category(), "denied");
    assert_eq!(writes(&fake).len(), 0);
}

#[tokio::test]
async fn volume_up_cannot_bypass_the_ceiling() {
    let fake = Fake::now_with(|f| f.volume = AtomicI32::new(160));
    let m = spawn_fake(Arc::clone(&fake));
    let c = controls(m.port);
    let err = c.execute(Command::VolumeUp).await.expect_err("no headroom");
    assert_eq!(err.category(), "denied");
    assert!(err.message().contains("ceiling"), "{}", err.message());
    assert_eq!(writes(&fake).len(), 0);

    // With headroom the same key is fine: 158 + 2 = 160 <= ceiling.
    fake.volume.store(158, Ordering::SeqCst);
    let outcome = c.execute(Command::VolumeUp).await.expect("executes");
    assert!(outcome.is_verified(), "{outcome:?}");
    assert_eq!(fake.volume.load(Ordering::SeqCst), 160);
}

#[tokio::test]
async fn state_dependent_gain_denied_without_exclusive_access() {
    let fake = Fake::now();
    let m = spawn_fake(Arc::clone(&fake));
    let c = Controls::new(controls_config(m.port))
        .expect("valid config")
        .require_exclusive_access(false);
    for command in [
        Command::VolumeSet { value: 122 },
        Command::VolumeUp,
        Command::Unmute,
        Command::SetOutput {
            output: "AAA".into(),
        },
    ] {
        let err = c
            .execute(command.clone())
            .await
            .expect_err("needs exclusion");
        assert_eq!(err.category(), "denied", "{command:?}: {}", err.message());
        assert!(err.message().contains("exclusion"), "{}", err.message());
    }
    assert_eq!(writes(&fake).len(), 0);

    // Unconditional mutations survive: mute, volume down, transport.
    c.execute(Command::Mute).await.expect("mute stays safe");
    c.execute(Command::VolumeDown)
        .await
        .expect("down stays safe");
    c.execute(Command::PlayPause)
        .await
        .expect("transport stays safe");
    assert_eq!(writes(&fake).len(), 3);
}

#[tokio::test]
async fn routing_needs_authoritative_destination_evidence() {
    // Audible routing: no verified API reports a per-output level, so the
    // current volume is not evidence of the destination gain. Deny.
    let fake = Fake::now();
    let m = spawn_fake(Arc::clone(&fake));
    let c = controls(m.port);
    let err = c
        .execute(Command::SetOutput {
            output: "AAA".into(),
        })
        .await
        .expect_err("no destination evidence");
    assert_eq!(err.category(), "denied");
    assert!(
        err.message().contains("destination gain"),
        "{}",
        err.message()
    );
    assert_eq!(writes(&fake).len(), 0);

    // While muted the device itself proves zero audible gain: proceed, and
    // report the honest readback (the device reports 0 while muted).
    let fake = Fake::now();
    fake.volume.store(170, Ordering::SeqCst);
    let m = spawn_fake(Arc::clone(&fake));
    let c = controls(m.port);
    c.execute(Command::Mute)
        .await
        .expect("mute is unconditional");
    let outcome = c
        .execute(Command::SetOutput {
            output: "AAA".into(),
        })
        .await
        .expect("silent routing is safe");
    assert!(outcome.is_verified(), "{outcome:?}");
    assert_eq!(writes(&fake).len(), 2);
    assert_eq!(detail(&outcome)["volume_after"], json!(0));
}

#[tokio::test]
async fn volume_up_enforces_the_step_limit() {
    let fake = Fake::now();
    let m = spawn_fake(Arc::clone(&fake));
    let mut config = controls_config(m.port);
    config.volume.max_step_up = 1; // one press is 2 steps
    let c = Controls::new(config)
        .expect("valid config")
        .require_exclusive_access(true);
    let err = c.execute(Command::VolumeUp).await.expect_err("step limit");
    assert_eq!(err.category(), "denied");
    assert!(err.message().contains("step limit"), "{}", err.message());
    assert_eq!(writes(&fake).len(), 0);
    // Volume down stays unconditional.
    c.execute(Command::VolumeDown).await.expect("down is safe");
    assert_eq!(writes(&fake).len(), 1);
}

#[tokio::test]
async fn identity_drift_denies_every_write() {
    let fake = Fake::now_with(|f| f.firmware = "9.9.9"); // firmware drift
    let m = spawn_fake(Arc::clone(&fake));
    let c = controls(m.port);
    let err = c
        .execute(Command::PlayPause)
        .await
        .expect_err("drift denies");
    match &err {
        ControlError::Denied { reason, .. } => {
            assert!(reason.contains("identity drift"), "{reason}")
        }
        other => panic!("expected denial, got {other:?}"),
    }
    assert_eq!(writes(&fake).len(), 0);
}

#[tokio::test]
async fn command_outside_allowlist_is_unsupported() {
    let fake = Fake::now();
    let m = spawn_fake(Arc::clone(&fake));
    let mut config = controls_config(m.port);
    config.allow.retain(|k| *k != CommandKind::VolumeSet);
    let c = Controls::new(config).expect("valid config");
    let err = c
        .execute(Command::VolumeSet { value: 100 })
        .await
        .expect_err("allowlist denies");
    assert_eq!(err.category(), "unsupported");
    assert_eq!(writes(&fake).len(), 0);
}

// --- disruptive power ----------------------------------------------------------------------------

#[tokio::test]
async fn standby_requires_fresh_single_use_approval() {
    let fake = Fake::now_with(|f| f.power_tags = vec!["screen", "poweroff", "reboot", "standby"]);
    let m = spawn_fake(Arc::clone(&fake));
    let c = controls(m.port);

    // No approval yet: denied with zero writes.
    let err = c
        .execute(Command::Standby)
        .await
        .expect_err("needs approval");
    assert_eq!(err.category(), "denied");
    assert!(err.message().contains("approval"), "{}", err.message());
    assert_eq!(writes(&fake).len(), 0);

    // Owner grants a single-use ticket bound to standby.
    let _approval: Approval = c.grant_approval(CommandKind::Standby);
    let outcome = c.execute(Command::Standby).await.expect("executes");
    assert!(!outcome.is_verified(), "power action stays unverified");
    let write = writes(&fake);
    assert_eq!(write.len(), 1);
    assert!(write[0].starts_with("/ZidooMusicControl/v2/setPowerOption"));
    assert_eq!(query_param(&write[0], "tag").as_deref(), Some("standby"));

    // The ticket is spent: a second standby denies without a new approval.
    let err = c.execute(Command::Standby).await.expect_err("single use");
    assert_eq!(err.category(), "denied");
    assert_eq!(writes(&fake).len(), 1);
}

#[tokio::test]
async fn shutdown_approval_is_action_bound() {
    let fake = Fake::now();
    let m = spawn_fake(Arc::clone(&fake));
    let c = controls(m.port);
    // A standby grant does not cover shutdown.
    let _ = c.grant_approval(CommandKind::Standby);
    let err = c
        .execute(Command::Shutdown)
        .await
        .expect_err("bound to action");
    assert_eq!(err.category(), "denied");
    assert_eq!(writes(&fake).len(), 0);
    let _ = c.grant_approval(CommandKind::Shutdown);
    c.execute(Command::Shutdown).await.expect("executes");
    let write = writes(&fake);
    assert_eq!(write.len(), 1);
    assert_eq!(query_param(&write[0], "tag").as_deref(), Some("poweroff"));
}

#[tokio::test]
async fn approvals_expire() {
    let fake = Fake::now_with(|f| f.power_tags = vec!["screen", "poweroff", "reboot", "standby"]);
    let m = spawn_fake(Arc::clone(&fake));
    let c = controls(m.port);
    // A zero-window grant is already stale.
    let _ = c.grant_approval_with(CommandKind::Standby, Duration::ZERO);
    let err = c.execute(Command::Standby).await.expect_err("expired");
    assert_eq!(err.category(), "denied");
    assert_eq!(writes(&fake).len(), 0);
    // A fresh grant works.
    let _ = c.grant_approval_with(CommandKind::Standby, Duration::from_secs(60));
    c.execute(Command::Standby).await.expect("fresh approval");
    assert_eq!(writes(&fake).len(), 1);
}

#[tokio::test]
async fn unreported_power_tag_is_unsupported() {
    let fake = Fake::now(); // no standby tag on this device
    let m = spawn_fake(Arc::clone(&fake));
    let c = controls(m.port);
    let _ = c.grant_approval(CommandKind::Standby);
    let err = c.execute(Command::Standby).await.expect_err("tag unknown");
    assert_eq!(err.category(), "unsupported");
    assert_eq!(writes(&fake).len(), 0);
}

// --- display --------------------------------------------------------------------------------------

#[tokio::test]
async fn brightness_range_is_checked_before_writing() {
    let fake = Fake::now();
    let m = spawn_fake(Arc::clone(&fake));
    let c = controls(m.port);
    let err = c
        .execute(Command::ScreenBrightness { value: 200 }) // scale is 0-115
        .await
        .expect_err("range denies");
    assert_eq!(err.category(), "denied");
    assert_eq!(writes(&fake).len(), 0);
    let outcome = c
        .execute(Command::ScreenBrightness { value: 100 })
        .await
        .expect("executes");
    assert!(!outcome.is_verified(), "no verified getter exists");
    let write = writes(&fake);
    assert_eq!(write.len(), 1);
    assert!(write[0].contains("setScreenBrightness"));
    assert_eq!(query_param(&write[0], "index").as_deref(), Some("100"));
}

#[tokio::test]
async fn screen_on_is_verified_and_screen_off_separately_reported() {
    let fake = Fake::now(); // menu offers "Turn off screen": screen is on
    let m = spawn_fake(Arc::clone(&fake));
    let c = controls(m.port);
    let outcome = c.execute(Command::ScreenOn).await.expect("executes");
    assert!(outcome.is_verified(), "{outcome:?}");
    assert_eq!(detail(&outcome)["screen_on"], json!(true));
    // The fake cannot turn the screen off, so screen_off stays unverified:
    // distinct outcomes for distinct actions.
    let outcome = c.execute(Command::ScreenOff).await.expect("executes");
    assert!(!outcome.is_verified(), "{outcome:?}");
}

// --- routing ---------------------------------------------------------------------------------------

#[tokio::test]
async fn set_input_denies_without_destination_evidence() {
    let fake = Fake::now();
    let m = spawn_fake(Arc::clone(&fake));
    let c = controls(m.port);
    // A unique selector match (ROON = index 1) is found, then the gate
    // fails closed: an input switch can rebind DSP and nothing verified
    // covers the destination gain. Zero writes.
    let err = c
        .execute(Command::SetInput {
            source: "ROON".into(),
        })
        .await
        .expect_err("no destination evidence");
    assert_eq!(err.category(), "denied");
    assert!(
        err.message().contains("destination gain"),
        "{}",
        err.message()
    );
    assert_eq!(writes(&fake).len(), 0);
    assert_eq!(fake.input_index.load(Ordering::SeqCst), 0);

    // Muted does not rescue it: the DSP binding changes the chain itself.
    c.execute(Command::Mute).await.expect("mute");
    let err = c
        .execute(Command::SetInput {
            source: "ROON".into(),
        })
        .await
        .expect_err("muted input still denies");
    assert_eq!(err.category(), "denied");
    assert_eq!(writes(&fake).len(), 1); // the mute only
}

#[tokio::test]
async fn ambiguous_input_is_denied() {
    let fake = Fake::now();
    let m = spawn_fake(Arc::clone(&fake));
    let c = controls(m.port);
    let err = c
        .execute(Command::SetInput { source: "o".into() }) // matches many names
        .await
        .expect_err("ambiguous denies");
    assert_eq!(err.category(), "denied");
    assert!(err.message().contains("options"), "{}", err.message());
    assert_eq!(writes(&fake).len(), 0);
}

#[tokio::test]
async fn set_output_indexes_the_enabled_pool_only() {
    let fake = Fake::now();
    let m = spawn_fake(Arc::clone(&fake));
    let c = controls(m.port);
    // Routing while audible has no destination evidence; mute first so the
    // device itself proves zero audible gain.
    c.execute(Command::Mute).await.expect("mute");
    // BBB is the second entry overall but the second entry among enabled
    // ones is index 1 (AAA=0, BBB=1); CCC is disabled and unselectable.
    let outcome = c
        .execute(Command::SetOutput {
            output: "BBB".into(),
        })
        .await
        .expect("executes");
    assert!(outcome.is_verified(), "{outcome:?}");
    let write = writes(&fake);
    assert_eq!(write.len(), 2);
    assert_eq!(query_param(&write[1], "tag").as_deref(), Some("BBB"));
    assert_eq!(query_param(&write[1], "index").as_deref(), Some("1"));

    let err = c
        .execute(Command::SetOutput {
            output: "CCC".into(),
        }) // disabled
        .await
        .expect_err("disabled output denies");
    assert_eq!(err.category(), "denied");
    assert_eq!(writes(&fake).len(), 2);
}

#[tokio::test]
async fn wake_sends_wol_and_never_claims_readiness() {
    // UDP ports 9/7 sit below 1024 and are reserved on macOS, so the packet
    // shape is asserted directly; the real send to 127.0.0.1:9/7 is exercised
    // by the run itself.
    let fake = Fake::now_with(|f| f.firmware = "9.9.9"); // drift is fine: wake skips the identity gate
    let m = spawn_fake(Arc::clone(&fake));
    let c = controls(m.port);
    let outcome = c.execute(Command::Wake).await.expect("executes");
    assert!(
        outcome.is_verified(),
        "packet send is verified, readiness is not claimed"
    );
    let detail = detail(&outcome);
    assert_eq!(detail["sent"], json!(true));
    assert!(
        detail["online"].is_null(),
        "wake is never reported as readiness"
    );
    // Wake writes nothing over HTTP.
    assert_eq!(writes(&fake).len(), 0);

    let packet = wol_packet("AA:BB:CC:DD:EE:FF").expect("valid mac");
    assert_eq!(packet.len(), 6 + 16 * 6);
    assert!(packet[..6].iter().all(|b| *b == 0xFF));
    for i in 0..16 {
        assert_eq!(
            &packet[6 + i * 6..12 + i * 6],
            &[0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0xFF]
        );
    }
    // Separator and case insensitive.
    assert_eq!(wol_packet("aa-bb-cc-dd-ee-ff").expect("hyphens ok"), packet);
    assert!(wol_packet("nope").is_err(), "bad mac rejected");
}

#[tokio::test]
async fn wake_without_configured_mac_is_denied() {
    let fake = Fake::now();
    let m = spawn_fake(Arc::clone(&fake));
    let mut config = controls_config(m.port);
    config.wol = None;
    let c = Controls::new(config).expect("valid config");
    let err = c.execute(Command::Wake).await.expect_err("no mac");
    assert_eq!(err.category(), "denied");
}

// --- transport edges, serialization --------------------------------------------------------------------

#[tokio::test]
async fn transport_edges_map_to_stable_categories() {
    let fake = Fake::now_with(|f| f.model_mode = ModelMode::Redirect);
    let m = spawn_fake(Arc::clone(&fake));
    let c = controls(m.port);
    let err = c.execute(Command::PlayPause).await.expect_err("redirect");
    assert_eq!(err.category(), "redirect");

    let fake = Fake::now_with(|f| f.model_mode = ModelMode::Malformed);
    let m = spawn_fake(Arc::clone(&fake));
    let c = controls(m.port);
    let err = c.execute(Command::PlayPause).await.expect_err("malformed");
    assert_eq!(err.category(), "malformed");

    let fake = Fake::now_with(|f| f.model_mode = ModelMode::TooLarge);
    let m = spawn_fake(Arc::clone(&fake));
    let c = controls(m.port);
    let err = c.execute(Command::PlayPause).await.expect_err("too large");
    assert_eq!(err.category(), "too_large");
}

#[tokio::test]
async fn malformed_state_is_malformed_with_zero_writes() {
    let fake = Fake::now_with(|f| f.malformed_state = true);
    let m = spawn_fake(Arc::clone(&fake));
    let c = controls(m.port);
    let err = c
        .execute(Command::VolumeSet { value: 100 })
        .await
        .expect_err("malformed state");
    assert_eq!(err.category(), "malformed");
    assert_eq!(writes(&fake).len(), 0);
}

#[tokio::test]
async fn chunked_oversized_response_is_rejected_mid_stream() {
    let fake = Fake::now_with(|f| f.model_mode = ModelMode::TooLargeChunked);
    let m = spawn_fake(Arc::clone(&fake));
    let c = controls(m.port);
    let err = c.execute(Command::PlayPause).await.expect_err("too large");
    assert_eq!(err.category(), "too_large");
    assert_eq!(writes(&fake).len(), 0);
}

#[tokio::test]
async fn ipv6_literal_hosts_get_a_bracketed_base_url() {
    // ::1 loopback proves the bracketed base URL actually connects.
    let fake = Fake::now();
    let f = Arc::clone(&fake);
    let m = mock_on("::1", move |path| f.serve(path));
    let mut config = controls_config(m.port);
    config.host = "::1".to_string();
    let c = Controls::new(config)
        .expect("valid config")
        .require_exclusive_access(true);
    let outcome = c.execute(Command::PlayPause).await.expect("executes");
    assert!(outcome.is_verified(), "{outcome:?}");
    assert_eq!(writes(&fake).len(), 1);

    // A non-literal host fails at construction, not at request time.
    let mut config = controls_config(m.port);
    config.host = "t10.lan".to_string();
    let err = match Controls::new(config) {
        Ok(_) => panic!("literal required"),
        Err(err) => err,
    };
    assert_eq!(err.category(), "setup");
}

#[tokio::test]
async fn offline_device_is_reported_offline() {
    let port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let c = controls(port);
    let err = c.execute(Command::PlayPause).await.expect_err("offline");
    assert_eq!(err.category(), "offline");
}

#[tokio::test]
async fn concurrent_writes_serialize_per_device() {
    let fake = Fake::now();
    let m = spawn_fake(Arc::clone(&fake));
    let c = controls(m.port);
    let c = Arc::new(c);
    let (a, b, d) = join!(
        c.execute(Command::VolumeUp),
        c.execute(Command::VolumeUp),
        c.execute(Command::VolumeUp),
    );
    for outcome in [&a, &b, &d] {
        assert!(outcome.as_ref().expect("each call succeeds").is_verified());
    }
    // Serialized: the lock never interleaves a second write between a write
    // and its reconciliation reads, and all three key presses landed.
    assert_eq!(writes(&fake).len(), 3);
    assert_eq!(fake.volume.load(Ordering::SeqCst), 126);
}

#[test]
fn policy_structs_reject_unknown_fields() {
    let base = json!({
        "host": "192.168.1.64",
        "identity": {"model": "DMP-T10", "firmware": "2.1.7"},
        "volume": {"ceiling": 160, "max_step_up": 5},
        "allow": ["volume_set"],
        "wol": {"mac": "AA:BB:CC:DD:EE:FF"},
    });
    serde_json::from_value::<ControlsConfig>(base.clone()).expect("known fields parse");
    let mut bad = base.clone();
    bad["volume"]["ceiling_db"] = json!(1.0);
    assert!(
        serde_json::from_value::<ControlsConfig>(bad).is_err(),
        "unknown volume field rejected"
    );
    let mut bad = base;
    bad["wol"]["port"] = json!(9);
    assert!(
        serde_json::from_value::<ControlsConfig>(bad).is_err(),
        "unknown wol field rejected"
    );
}

#[test]
fn command_params_deserialize_from_flat_tool_arguments() {
    // The MCP tool layer passes {"device": ..., ...flat action params}.
    let v: Value = json!({"device": "t10", "action": "volume_set", "value": 120});
    let cmd: Command = serde_json::from_value(v).expect("flat args parse");
    assert_eq!(cmd, Command::VolumeSet { value: 120 });
    let v: Value = json!({"device": "t10", "action": "seek", "seconds": 12.5});
    let cmd: Command = serde_json::from_value(v).expect("seek parses");
    assert_eq!(cmd.kind(), CommandKind::Seek);
    let v: Value = json!({"device": "t10", "action": "play_pause"});
    let cmd: Command = serde_json::from_value(v).expect("unit parses");
    assert_eq!(cmd.kind(), CommandKind::PlayPause);
}
