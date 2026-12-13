//! Pipe-level tests: launch the server binary and speak MCP over stdio.
//!
//! Covers the Task 1 read-only surface: initialize, tools/list and tools/call,
//! config validation before any network I/O, and device reads against
//! simulated HTTP devices (success, offline, partial, redirect refusal,
//! timeout, oversized and malformed responses).

use std::io::{BufRead, BufReader, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use serde_json::{Value, json};

const BIN: &str = env!("CARGO_BIN_EXE_eversolo-rs-mcp");

// --- simulated device payloads (shapes from the reference server on a DMP-A6) --

const MODEL_BODY: &str = r#"{"model":"DMP-T10","deviceName":"Eversolo T10","firmware":"2.1.7","net_mac":"AA:BB:CC:DD:EE:FF","ip":"192.168.1.64"}"#;
const STATE_BODY: &str = r#"{"state":"play","everSoloPlayInfo":{"playStatus":1,"currentPosition":60000,"duration":240000,"everSoloPlayAudioInfo":{"songName":"Test Track","artistName":"Test Artist","albumName":"Test Album","audioDecodec":"flac","audioSampleRate":44100,"audioBitsPerSample":16,"audioChannels":2},"everSoloPlayOutputInfo":{"outPutDecodec":"pcm","outPutSampleRate":44100}},"volumeData":{"currenttVolume":120,"minVolume":0,"maxVolume":200,"display":"-40.0dB","isMute":false,"isVolumeEnable":true,"isLock":false},"dspActive":true,"eqActive":false}"#;
const IO_BODY: &str = r#"{"inputIndex":0,"inputData":[{"tag":"HDMI","name":"HDMI"},{"tag":"ROON","name":"Roon"}],"outputIndex":0,"outputData":[{"tag":"XLRRCAOUT","name":"XLR/RCA","enable":true}]}"#;
const DSP_CONFIGS_BODY: &str = r#"{"status":"200","dspConfig":[]}"#;

fn full_mock(path: &str) -> String {
    let body = match path.split('?').next().unwrap_or("/") {
        "/ZidooControlCenter/getModel" => MODEL_BODY,
        "/ZidooMusicControl/v2/getState" => STATE_BODY,
        "/ZidooMusicControl/v2/getInputAndOutputList" => IO_BODY,
        "/ZidooMusicControl/v2/getDSPConfigList" => DSP_CONFIGS_BODY,
        _ => "{}",
    };
    http_json(200, body)
}

// --- minimal HTTP/1.1 mock device ---------------------------------------------

fn http_json(status: u16, body: &str) -> String {
    http_response(status, "", body)
}

fn http_response(status: u16, extra_headers: &str, body: &str) -> String {
    format!(
        "HTTP/1.1 {status} Response\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n{extra_headers}\r\n{body}",
        body.len()
    )
}

struct Mock {
    port: u16,
    stop: Arc<AtomicBool>,
}

impl Mock {
    fn addr(&self) -> (String, u16) {
        ("127.0.0.1".to_string(), self.port)
    }
}

impl Drop for Mock {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        // Unblock the accept loop so the mock thread can exit.
        let _ = TcpStream::connect(("127.0.0.1", self.port));
    }
}

fn mock(handler: impl Fn(&str) -> String + Send + 'static) -> Mock {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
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
    Mock { port, stop }
}

// --- MCP client over pipes ------------------------------------------------------

static CONFIG_SEQ: AtomicU32 = AtomicU32::new(0);

fn write_config(contents: &Value) -> PathBuf {
    let seq = CONFIG_SEQ.fetch_add(1, Ordering::SeqCst);
    let path = std::env::temp_dir().join(format!(
        "eversolo-stdio-test-{}-{seq}.json",
        std::process::id()
    ));
    std::fs::write(&path, contents.to_string()).unwrap();
    path
}

fn device_config(host: &str, port: u16) -> Value {
    json!({"devices": [{"name": "mock", "host": host, "port": port, "permissive": false}]})
}

fn example_config() -> Value {
    json!({"devices": [
        {"name": "t10", "host": "192.168.1.64"},
        {"name": "play", "host": "192.168.1.65"}
    ]})
}

struct Mcp {
    child: Child,
    stdout: BufReader<std::process::ChildStdout>,
    next_id: i64,
}

impl Mcp {
    fn start(config: &Value) -> Mcp {
        Mcp::start_args(&[write_config(config).to_str().unwrap()])
    }

    fn start_args(args: &[&str]) -> Mcp {
        let mut child = Command::new(BIN)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn server binary");
        let stdout = child.stdout.take().unwrap();
        Mcp {
            child,
            stdout: BufReader::new(stdout),
            next_id: 0,
        }
    }

    /// Handshake: `initialize` request followed by the `initialized` notification.
    fn initialize(&mut self) -> Value {
        let response = self.request(
            json!({
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": {"name": "stdio-test", "version": "0.0.1"}
            }),
            "initialize",
        );
        let mut payload = json!({"method": "notifications/initialized"});
        payload["jsonrpc"] = json!("2.0");
        self.send(&payload);
        response
    }

    fn list_tools(&mut self) -> Vec<String> {
        let response = self.request(json!({}), "tools/list");
        let tools = response["result"]["tools"].as_array().unwrap_or_else(|| {
            panic!("tools/list failed: {response}");
        });
        tools
            .iter()
            .map(|tool| {
                tool["name"]
                    .as_str()
                    .unwrap_or_else(|| panic!("tool without name: {tool}"))
                    .to_string()
            })
            .collect()
    }

    fn call_tool(&mut self, name: &str, arguments: Value) -> Value {
        let response = self.request(json!({"name": name, "arguments": arguments}), "tools/call");
        assert!(
            response.get("error").is_none(),
            "tools/call {name} returned a JSON-RPC error: {response}"
        );
        response["result"].clone()
    }

    /// Parse the tool's JSON payload out of its first text content block.
    fn payload(result: &Value) -> Value {
        let text = result["content"][0]["text"]
            .as_str()
            .unwrap_or_else(|| panic!("tool result without text content: {result}"));
        serde_json::from_str(text).unwrap_or_else(|e| panic!("tool text is not JSON ({e}): {text}"))
    }

    fn request(&mut self, params: Value, method: &str) -> Value {
        self.next_id += 1;
        let id = self.next_id;
        let payload = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        self.send(&payload);
        self.response_for(id)
    }

    fn send(&mut self, payload: &Value) {
        let stdin = self.child.stdin.as_mut().expect("stdin");
        serde_json::to_writer(&mut *stdin, payload).unwrap();
        stdin.write_all(b"\n").unwrap();
        stdin.flush().unwrap();
    }

    fn response_for(&mut self, id: i64) -> Value {
        loop {
            let mut line = String::new();
            let read = self.stdout.read_line(&mut line).unwrap_or_else(|e| {
                panic!("server closed stdout while waiting for response {id}: {e}")
            });
            assert!(
                read > 0,
                "server closed stdout while waiting for response {id}"
            );
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let message: Value = serde_json::from_str(trimmed)
                .unwrap_or_else(|e| panic!("server sent non-JSON line ({e}): {trimmed}"));
            if message["id"].as_i64() == Some(id) {
                return message;
            }
        }
    }
}

impl Drop for Mcp {
    fn drop(&mut self) {
        let _ = self.child.stdin.take();
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn status_malformed_primary_response_is_malformed_and_online() {
    let mock = mock(|path| match path.split('?').next().unwrap_or("/") {
        "/ZidooControlCenter/getModel" => http_json(200, "<html>not json</html>"),
        _ => http_json(200, "{}"),
    });
    let (host, port) = mock.addr();
    let mut mcp = Mcp::start(&device_config(&host, port));
    mcp.initialize();
    let result = mcp.call_tool("eversolo_status", json!({"device": "mock"}));
    assert_eq!(result["isError"], json!(true));
    let payload = Mcp::payload(&result);
    assert_eq!(payload["category"], "malformed");
    // An HTTP answer proves the device answered.
    assert_eq!(payload["online"], json!(true));
}

#[test]
fn status_truncated_body_is_malformed() {
    // Declared 0x1a bytes of chunked body, then the stream ends mid-chunk.
    let mock = mock(|path| {
        match path.split('?').next().unwrap_or("/") {
        "/ZidooControlCenter/getModel" => {
            "HTTP/1.1 200 Response\r\ntransfer-encoding: chunked\r\n\r\n1a\r\n{\"model\":\"DMP-T10\""
                .to_string()
        }
        _ => http_json(200, "{}"),
    }
    });
    let (host, port) = mock.addr();
    let mut mcp = Mcp::start(&device_config(&host, port));
    mcp.initialize();
    let result = mcp.call_tool("eversolo_status", json!({"device": "mock"}));
    assert_eq!(result["isError"], json!(true));
    let payload = Mcp::payload(&result);
    assert_eq!(payload["category"], "malformed");
    assert_eq!(payload["online"], json!(true));
}

#[test]
fn status_http_error_proves_online() {
    let mock = mock(|path| match path.split('?').next().unwrap_or("/") {
        "/ZidooControlCenter/getModel" => http_json(503, "{}"),
        _ => http_json(200, "{}"),
    });
    let (host, port) = mock.addr();
    let mut mcp = Mcp::start(&device_config(&host, port));
    mcp.initialize();
    let result = mcp.call_tool("eversolo_status", json!({"device": "mock"}));
    assert_eq!(result["isError"], json!(true));
    let payload = Mcp::payload(&result);
    assert_eq!(payload["category"], "http_status");
    assert_eq!(payload["online"], json!(true));
}

#[test]
fn status_timeout_neither_claims_online_nor_offline() {
    let mock = mock(|_path| {
        thread::sleep(Duration::from_millis(4500));
        http_json(200, MODEL_BODY)
    });
    let (host, port) = mock.addr();
    let mut mcp = Mcp::start(&device_config(&host, port));
    mcp.initialize();
    let result = mcp.call_tool("eversolo_status", json!({"device": "mock"}));
    assert_eq!(result["isError"], json!(true));
    let payload = Mcp::payload(&result);
    assert_eq!(payload["category"], "timeout");
    assert!(
        payload.get("online").is_none(),
        "timeout must not claim online: {payload}"
    );
}

// --- write-path helpers -----------------------------------------------------------------

fn policy_config(host: &str, port: u16, policy: Value) -> Value {
    let mut device = serde_json::Map::new();
    device.insert("name".into(), json!("mock"));
    device.insert("host".into(), json!(host));
    device.insert("port".into(), json!(port));
    device.insert("permissive".into(), json!(false));
    for (key, value) in policy.as_object().expect("policy object") {
        device.insert(key.clone(), value.clone());
    }
    json!({"devices": [Value::Object(device)]})
}

const WRITE_IDENTITY: &str =
    r#"{"model":"DMP-T10","deviceName":"Eversolo T10","firmware":"2.1.7"}"#;

fn state_with_volume(volume: i32, mute: bool) -> String {
    json!({
        "volumeData": {
            "currenttVolume": volume,
            "maxVolume": 200,
            "isMute": mute,
        },
        "everSoloPlayInfo": {
            "playStatus": 1,
            "currentPosition": 60000,
            "duration": 240000,
        },
    })
    .to_string()
}

/// A simulated device that records every request path and keeps one volume
/// value and one mute flag, updated by their writes, so readbacks verify.
struct VolumeMock {
    requests: Arc<Mutex<Vec<String>>>,
}

fn volume_mock(initial: i32) -> (VolumeMock, Mock) {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let volume = Arc::new(Mutex::new(initial));
    let mute = Arc::new(Mutex::new(false));
    let mock = mock({
        let requests = Arc::clone(&requests);
        let volume = Arc::clone(&volume);
        let mute = Arc::clone(&mute);
        move |path| {
            let (endpoint, query) = match path.split_once('?') {
                Some((endpoint, query)) => (endpoint, query),
                None => (path, ""),
            };
            let param = |name: &str| {
                query
                    .split('&')
                    .find_map(|pair| pair.strip_prefix(&format!("{name}=")))
                    .unwrap_or_default()
                    .to_string()
            };
            requests.lock().unwrap().push(endpoint.to_string());
            let body = match endpoint {
                "/ZidooControlCenter/getModel" => WRITE_IDENTITY.to_string(),
                "/ZidooMusicControl/v2/getState" => {
                    state_with_volume(*volume.lock().unwrap(), *mute.lock().unwrap())
                }
                "/ZidooMusicControl/v2/setDevicesVolume" => {
                    let value: i32 = param("volume").parse().unwrap_or(0);
                    *volume.lock().unwrap() = value;
                    "{}".to_string()
                }
                "/ZidooMusicControl/v2/setMuteVolume" => {
                    *mute.lock().unwrap() = param("isMute") == "1";
                    "{}".to_string()
                }
                "/ZidooMusicControl/v2/getPowerOption" => {
                    r#"{"data":[{"tag":"screen","name":"turn screen off"},{"tag":"poweroff","name":"off"},{"tag":"reboot","name":"reboot"}]}"#.to_string()
                }
                _ => "{}".to_string(),
            };
            http_json(200, &body)
        }
    });
    (VolumeMock { requests }, mock)
}

impl VolumeMock {
    fn requests(&self) -> Vec<String> {
        self.requests.lock().unwrap().clone()
    }
}

#[test]
fn default_policy_is_read_only_and_writes_nothing() {
    let (write_mock, mock) = volume_mock(120);
    let (host, port) = mock.addr();
    let mut mcp = Mcp::start(&policy_config(&host, port, json!({})));
    mcp.initialize();

    let volume = mcp.call_tool(
        "eversolo_volume",
        json!({"device": "mock", "action": "set", "value": 130}),
    );
    assert_eq!(volume["isError"], json!(true));
    assert_eq!(Mcp::payload(&volume)["category"], "unsupported");

    let transport = mcp.call_tool(
        "eversolo_transport",
        json!({"device": "mock", "action": "play_pause"}),
    );
    assert_eq!(Mcp::payload(&transport)["category"], "unsupported");

    let power = mcp.call_tool("eversolo_power", json!({"device": "mock", "action": "off"}));
    assert_eq!(Mcp::payload(&power)["category"], "unsupported");

    // Denials happen before any request: zero writes, zero reads.
    assert!(
        write_mock.requests().is_empty(),
        "unexpected requests: {:?}",
        write_mock.requests()
    );
}

#[test]
fn allowlisted_mute_write_verifies_against_simulated_device() {
    let (write_mock, mock) = volume_mock(120);
    let (host, port) = mock.addr();
    let config = policy_config(
        &host,
        port,
        json!({
            "model": "DMP-T10",
            "firmware": "2.1.7",
            "allow": ["mute"],
            "verified": [
                {"model": "DMP-T10", "firmware": "2.1.7", "actions": ["mute"]}
            ]
        }),
    );
    let mut mcp = Mcp::start(&config);
    mcp.initialize();
    let result = mcp.call_tool(
        "eversolo_volume",
        json!({"device": "mock", "action": "mute"}),
    );
    assert_ne!(result["isError"], json!(true), "result: {result}");
    let payload = Mcp::payload(&result);
    assert_eq!(payload["status"], "verified");
    assert_eq!(payload["detail"]["is_mute"], true);
    assert!(
        write_mock
            .requests()
            .contains(&"/ZidooMusicControl/v2/setMuteVolume".to_string())
    );
}

#[test]
fn allowed_write_without_verification_evidence_writes_nothing() {
    let (write_mock, mock) = volume_mock(120);
    let (host, port) = mock.addr();
    // Permission alone is not evidence: without an operator record pinned to
    // the exact model+firmware, the write fails closed before any I/O.
    let config = policy_config(
        &host,
        port,
        json!({
            "model": "DMP-T10",
            "firmware": "2.1.7",
            "allow": ["mute"]
        }),
    );
    let mut mcp = Mcp::start(&config);
    mcp.initialize();
    let result = mcp.call_tool(
        "eversolo_volume",
        json!({"device": "mock", "action": "mute"}),
    );
    assert_eq!(result["isError"], json!(true));
    let payload = Mcp::payload(&result);
    assert_eq!(payload["category"], "unsupported");
    assert!(
        write_mock.requests().is_empty(),
        "unexpected requests: {:?}",
        write_mock.requests()
    );
}

#[test]
fn gated_volume_increase_denied_without_exclusion_claim() {
    let (write_mock, mock) = volume_mock(120);
    let (host, port) = mock.addr();
    // State-dependent gain writes need the device to enforce exclusivity or
    // offer conditional writes; this deployment claims neither.
    let config = policy_config(
        &host,
        port,
        json!({
            "model": "DMP-T10",
            "firmware": "2.1.7",
            "allow": ["volume_set"],
            "verified": [
                {"model": "DMP-T10", "firmware": "2.1.7", "actions": ["volume_set"]}
            ],
            "volume": {"ceiling": 160, "max_step_up": 5}
        }),
    );
    let mut mcp = Mcp::start(&config);
    mcp.initialize();
    let result = mcp.call_tool(
        "eversolo_volume",
        json!({"device": "mock", "action": "set", "value": 124}),
    );
    assert_eq!(result["isError"], json!(true));
    let payload = Mcp::payload(&result);
    assert_eq!(payload["category"], "denied");
    let message = payload["message"].as_str().unwrap();
    assert!(message.contains("exclusion"), "message: {message}");
    // The identity read happened; the gain write did not.
    assert!(
        !write_mock
            .requests()
            .contains(&"/ZidooMusicControl/v2/setDevicesVolume".to_string()),
        "requests: {:?}",
        write_mock.requests()
    );
}

#[test]
fn identity_drift_writes_nothing() {
    let (write_mock, mock) = volume_mock(120);
    let (host, port) = mock.addr();
    // Config pins firmware the simulated device does not report.
    let config = policy_config(
        &host,
        port,
        json!({
            "model": "DMP-T10",
            "firmware": "9.9.9",
            "allow": ["volume_set"],
            "verified": [
                {"model": "DMP-T10", "firmware": "9.9.9", "actions": ["volume_set"]}
            ]
        }),
    );
    let mut mcp = Mcp::start(&config);
    mcp.initialize();
    let result = mcp.call_tool(
        "eversolo_volume",
        json!({"device": "mock", "action": "set", "value": 124}),
    );
    assert_eq!(result["isError"], json!(true));
    let payload = Mcp::payload(&result);
    assert_eq!(payload["category"], "denied");
    let message = payload["message"].as_str().unwrap();
    assert!(message.contains("identity drift"), "message: {message}");
    // The identity read happened; the write did not.
    assert!(
        !write_mock
            .requests()
            .contains(&"/ZidooMusicControl/v2/setDevicesVolume".to_string())
    );
}

#[test]
fn disruptive_power_denied_without_owner_approval() {
    let (write_mock, mock) = volume_mock(120);
    let (host, port) = mock.addr();
    let config = policy_config(
        &host,
        port,
        json!({
            "model": "DMP-T10",
            "firmware": "2.1.7",
            "allow": ["shutdown"],
            "verified": [
                {"model": "DMP-T10", "firmware": "2.1.7", "actions": ["shutdown"]}
            ],
            "volume": {"ceiling": 160, "max_step_up": 5}
        }),
    );
    let mut mcp = Mcp::start(&config);
    mcp.initialize();
    let result = mcp.call_tool("eversolo_power", json!({"device": "mock", "action": "off"}));
    assert_eq!(result["isError"], json!(true));
    let payload = Mcp::payload(&result);
    assert_eq!(payload["category"], "denied");
    let message = payload["message"].as_str().unwrap();
    assert!(message.contains("approval"), "message: {message}");
    assert!(
        !write_mock
            .requests()
            .contains(&"/ZidooMusicControl/v2/setPowerOption".to_string())
    );
}

// --- DSP simulated device ----------------------------------------------------------------

/// One full config in the reference shape: the validator checks every range,
/// so the fixture carries all documented fields (mirrors tests/dsp.rs).
fn dsp_config_fixture() -> Value {
    let peq: Vec<Value> = (0..10)
        .map(|_| json!({"type": 6, "fc": 1000, "gain": 0.0, "q": 1.0, "bypass": false}))
        .collect();
    let geq: Vec<Value> = [20, 63, 125, 250, 500, 1000, 2000, 4000, 8000, 16000]
        .iter()
        .map(|f| json!({"freq": f, "gain": 0.0}))
        .collect();
    json!({
        "id": 1,
        "name": "Default",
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
    })
}

/// A read-only simulated DSP device: bindings, one config and preset names.
struct DspMock {
    requests: Arc<Mutex<Vec<String>>>,
}

fn dsp_mock() -> (DspMock, Mock) {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let config = dsp_config_fixture();
    let mock = mock({
        let requests = Arc::clone(&requests);
        let config = config.clone();
        move |path| {
            let (endpoint, query) = match path.split_once('?') {
                Some((endpoint, query)) => (endpoint, query),
                None => (path, ""),
            };
            requests.lock().unwrap().push(endpoint.to_string());
            let is_dsp = query.contains("isDSP=1");
            let body = match endpoint {
                "/ZidooMusicControl/v2/getDSPSourceInList" => {
                    let list = if is_dsp {
                        json!([{"id": 11, "name": "XMOS", "sourceType": "XMOS", "enable": true, "eqId": 1}])
                    } else {
                        json!([{"id": 21, "name": "XLR/RCA", "sourceType": "XLRRCAOUT", "enable": true, "eqId": 1}])
                    };
                    json!({"status": "200", "eqSourceList": list}).to_string()
                }
                "/ZidooMusicControl/v2/getDSPConfigList" => {
                    json!({"status": "200", "dspConfig": [config]}).to_string()
                }
                "/ZidooMusicControl/v2/getDSPPresetList" => {
                    json!({"status": "200", "list": [{"id": 1, "name": "Flat"}]}).to_string()
                }
                _ => "{}".to_string(),
            };
            http_json(200, &body)
        }
    });
    (DspMock { requests }, mock)
}

impl DspMock {
    fn requests(&self) -> Vec<String> {
        self.requests.lock().unwrap().clone()
    }
}

#[test]
fn dsp_status_reports_bindings_configs_and_limits() {
    let (_dsp_mock, mock) = dsp_mock();
    let (host, port) = mock.addr();
    let mut mcp = Mcp::start(&policy_config(&host, port, json!({})));
    mcp.initialize();
    let result = mcp.call_tool("eversolo_dsp_status", json!({"device": "mock"}));
    assert_ne!(result["isError"], json!(true), "result: {result}");
    let payload = Mcp::payload(&result);
    assert_eq!(payload["configs"][0]["name"], "Default");
    assert_eq!(payload["live_configs"], json!([1]));
    assert_eq!(payload["presets"]["1"], "Flat");
    assert_eq!(payload["limits"]["boost_cap_db"], json!(3.0));
}

#[test]
fn dsp_plan_previews_without_writing() {
    let (dsp_mock, mock) = dsp_mock();
    let (host, port) = mock.addr();
    let mut mcp = Mcp::start(&policy_config(&host, port, json!({})));
    mcp.initialize();
    let result = mcp.call_tool(
        "eversolo_dsp_plan",
        json!({
            "device": "mock",
            "config": 1,
            "changes": [{"key": "balance", "value": -1}]
        }),
    );
    assert_ne!(result["isError"], json!(true), "result: {result}");
    let payload = Mcp::payload(&result);
    assert_eq!(payload["config_id"], 1);
    assert_eq!(payload["config_name"], "Default");
    assert_eq!(payload["live"], true);
    assert!(!payload["diff"].as_array().unwrap().is_empty());
    let id = payload["id"].as_str().unwrap().to_string();
    assert!(!id.is_empty());
    assert!(
        !dsp_mock.requests().iter().any(|r| r.contains("save")),
        "preview wrote: {:?}",
        dsp_mock.requests()
    );
}

#[test]
fn dsp_writes_denied_without_device_exclusion() {
    let (dsp_mock, mock) = dsp_mock();
    let (host, port) = mock.addr();
    // A plan within the cap previews fine, but the write itself is denied:
    // the production gateway proves no exclusivity and configuration cannot
    // bypass that (the cap coverage lives in the library's simulated tests).
    let mut mcp = Mcp::start(&policy_config(&host, port, json!({})));
    mcp.initialize();
    let planned = mcp.call_tool(
        "eversolo_dsp_plan",
        json!({
            "device": "mock",
            "config": 1,
            "changes": [{"key": "eqGeqGainBeans[0].gain", "value": 1.0}]
        }),
    );
    assert_ne!(planned["isError"], json!(true), "result: {planned}");
    let plan = Mcp::payload(&planned);
    assert_eq!(plan["max_boost_db"], json!(1.0));
    let plan_id = plan["id"].as_str().unwrap().to_string();

    let applied = mcp.call_tool(
        "eversolo_dsp_apply",
        json!({"device": "mock", "plan_id": plan_id}),
    );
    assert_eq!(applied["isError"], json!(true));
    let payload = Mcp::payload(&applied);
    assert_eq!(payload["category"], "unsupported");
    let message = payload["message"].as_str().unwrap();
    assert!(message.contains("exclusive"), "message: {message}");
    assert!(
        !dsp_mock.requests().iter().any(|r| r.contains("save")),
        "apply wrote: {:?}",
        dsp_mock.requests()
    );
}

#[test]
fn dsp_preset_denied_by_exclusion_before_curve() {
    let (dsp_mock, mock) = dsp_mock();
    let (host, port) = mock.addr();
    let mut mcp = Mcp::start(&policy_config(&host, port, json!({})));
    mcp.initialize();
    let result = mcp.call_tool(
        "eversolo_dsp_preset",
        json!({
            "device": "mock",
            "config": 1,
            "preset": "Flat",
            "channel": "both",
            "confirm": true
        }),
    );
    assert_eq!(result["isError"], json!(true));
    let payload = Mcp::payload(&result);
    assert_eq!(payload["category"], "unsupported");
    let message = payload["message"].as_str().unwrap();
    // Exclusion is the first check by design; the curve path is covered in
    // tests/dsp.rs with the simulated enforced gateway.
    assert!(message.contains("exclusive"), "message: {message}");
    assert!(
        !dsp_mock.requests().iter().any(|r| r.contains("save")),
        "preset wrote: {:?}",
        dsp_mock.requests()
    );
}

#[test]
fn dsp_snapshots_list_metadata_without_network() {
    let (dsp_mock, mock) = dsp_mock();
    let (host, port) = mock.addr();
    let mut mcp = Mcp::start(&policy_config(&host, port, json!({})));
    mcp.initialize();
    let result = mcp.call_tool("eversolo_dsp_snapshots", json!({"device": "mock"}));
    assert_ne!(result["isError"], json!(true), "result: {result}");
    let payload = Mcp::payload(&result);
    assert!(payload["snapshots"].is_array(), "payload: {payload}");
    assert!(
        dsp_mock.requests().is_empty(),
        "snapshots hit the network: {:?}",
        dsp_mock.requests()
    );
}

#[test]
fn exclusive_claim_config_is_rejected() {
    // The claim is a device-side guarantee, not a local setting: an
    // `exclusive` key fails the config instead of unlocking writes.
    let config = policy_config("127.0.0.1", 9529, json!({"exclusive": true}));
    let path = write_config(&config);
    startup_failure(&[path.to_str().unwrap()], "exclusive");
}

#[test]
fn typo_config_key_is_rejected() {
    // The wire form is strict flat: any unknown device key fails closed.
    let config = policy_config(
        "127.0.0.1",
        9529,
        json!({"volumne": {"ceiling": 160, "max_step_up": 5}}),
    );
    let path = write_config(&config);
    startup_failure(&[path.to_str().unwrap()], "volumne");
}

// --- startup failures -----------------------------------------------------------

fn startup_failure(args: &[&str], needle: &str) {
    let child = Command::new(BIN)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn server binary");
    let output = child.wait_with_output().unwrap();
    assert!(!output.status.success(), "expected failure, got {output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains(needle),
        "stderr did not mention {needle:?}: {stderr}"
    );
}

// --- tests -----------------------------------------------------------------------

#[test]
fn initialize_reports_server_identity_and_tools() {
    let mut mcp = Mcp::start(&example_config());
    let response = mcp.initialize();
    let result = &response["result"];
    assert_eq!(result["serverInfo"]["name"], "eversolo-rs-mcp");
    assert_eq!(result["serverInfo"]["version"], env!("CARGO_PKG_VERSION"));
    assert!(
        result["capabilities"]["tools"].is_object(),
        "missing tools capability: {result}"
    );
}

#[test]
fn tools_list_registers_the_control_surface() {
    let mut mcp = Mcp::start(&example_config());
    mcp.initialize();
    let tools = mcp.list_tools();
    for expected in [
        "eversolo_list_devices",
        "eversolo_status",
        "eversolo_get",
        "eversolo_transport",
        "eversolo_seek",
        "eversolo_volume",
        "eversolo_set_input",
        "eversolo_set_output",
        "eversolo_display",
        "eversolo_power",
        "eversolo_dsp_status",
        "eversolo_dsp_plan",
        "eversolo_dsp_apply",
        "eversolo_dsp_switch",
        "eversolo_dsp_preset",
        "eversolo_dsp_snapshots",
        "eversolo_dsp_rollback",
    ] {
        assert!(
            tools.contains(&expected.to_string()),
            "missing tool {expected}: {tools:?}"
        );
    }
}

#[test]
fn tool_schemas_expose_device_name_not_device() {
    // Hermes Desktop pops any `device` argument for its own agent/user
    // execution routing, so the exposed schema must use `device_name`.
    // `device` stays a deserialization alias for other MCP clients. This
    // pins schemars' handling of the serde rename/alias pair.
    let mut mcp = Mcp::start(&example_config());
    mcp.initialize();
    let response = mcp.request(json!({}), "tools/list");
    let tools = response["result"]["tools"]
        .as_array()
        .unwrap_or_else(|| panic!("tools/list failed: {response}"));
    assert!(!tools.is_empty());
    for tool in tools {
        let name = tool["name"].as_str().unwrap_or_default();
        let properties = &tool["inputSchema"]["properties"];
        assert!(
            properties.get("device").is_none(),
            "tool {name} exposes `device`; Hermes Desktop pops it"
        );
        if name != "eversolo_list_devices" {
            assert!(
                properties.get("device_name").is_some(),
                "tool {name} has no device_name property: {tool}"
            );
        }
    }
}

#[test]
fn device_name_is_accepted_and_ambiguous_keys_rejected() {
    let mock = mock(full_mock);
    let (host, port) = mock.addr();
    let mut mcp = Mcp::start(&device_config(&host, port));
    mcp.initialize();
    // The canonical wire name works like the alias.
    let result = mcp.call_tool("eversolo_status", json!({"device_name": "mock"}));
    assert_ne!(result["isError"], json!(true));
    assert_eq!(Mcp::payload(&result)["online"], json!(true));
    // Sending both spellings is ambiguous and must fail, never pick one.
    let response = mcp.request(
        json!({
            "name": "eversolo_status",
            "arguments": {"device": "mock", "device_name": "mock"}
        }),
        "tools/call",
    );
    assert_eq!(
        response["result"]["isError"],
        json!(true),
        "both device keys must be rejected: {response}"
    );
}

#[test]
fn list_devices_works_offline() {
    let mut mcp = Mcp::start(&example_config());
    mcp.initialize();
    let result = mcp.call_tool("eversolo_list_devices", json!({}));
    assert_ne!(result["isError"], json!(true));
    let payload = Mcp::payload(&result);
    let devices = payload["devices"].as_array().expect("devices array");
    assert_eq!(devices.len(), 2);
    assert_eq!(devices[0]["name"], "t10");
    assert_eq!(devices[0]["host"], "192.168.1.64");
    assert_eq!(devices[1]["name"], "play");
}

#[test]
fn status_reports_simulated_device() {
    let mock = mock(full_mock);
    let (host, port) = mock.addr();
    let mut mcp = Mcp::start(&device_config(&host, port));
    mcp.initialize();
    let result = mcp.call_tool("eversolo_status", json!({"device": "mock"}));
    assert_ne!(result["isError"], json!(true));
    let payload = Mcp::payload(&result);
    assert_eq!(payload["online"], json!(true));
    assert_eq!(payload["model"]["firmware"], "2.1.7");
    assert_eq!(payload["model"]["model"], "DMP-T10");
    assert_eq!(payload["playback"]["play_status"], "playing");
    assert_eq!(payload["playback"]["position_s"], 60);
    assert_eq!(payload["playback"]["playing"]["title"], "Test Track");
    assert_eq!(payload["playback"]["volume"]["value"], 120);
    assert_eq!(payload["input"]["options"].as_array().unwrap().len(), 2);
    assert_eq!(payload["output"]["options"][0]["tag"], "XLRRCAOUT");
}

#[test]
fn status_reports_offline_device() {
    // A free port with nothing listening behind it.
    let port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let mut mcp = Mcp::start(&device_config("127.0.0.1", port));
    mcp.initialize();
    let result = mcp.call_tool("eversolo_status", json!({"device": "mock"}));
    assert_ne!(result["isError"], json!(true));
    let payload = Mcp::payload(&result);
    assert_eq!(payload["online"], json!(false));
    assert_eq!(payload["category"], "offline");
    assert!(payload["message"].is_string());
}

#[test]
fn status_separates_partial_failures() {
    let mock = mock(|path| match path.split('?').next().unwrap_or("/") {
        "/ZidooControlCenter/getModel" => http_json(200, MODEL_BODY),
        "/ZidooMusicControl/v2/getState" => http_json(200, "{not json"),
        "/ZidooMusicControl/v2/getInputAndOutputList" => http_json(200, IO_BODY),
        _ => http_json(200, "{}"),
    });
    let (host, port) = mock.addr();
    let mut mcp = Mcp::start(&device_config(&host, port));
    mcp.initialize();
    let result = mcp.call_tool("eversolo_status", json!({"device": "mock"}));
    let payload = Mcp::payload(&result);
    assert_eq!(payload["online"], json!(true));
    assert!(
        payload["playback"].is_null(),
        "playback should be absent: {payload}"
    );
    assert!(
        payload["playback_error"].is_string(),
        "expected playback_error: {payload}"
    );
    assert!(
        payload["io_error"].is_null(),
        "io read should have succeeded: {payload}"
    );
    assert_eq!(payload["input"]["options"].as_array().unwrap().len(), 2);
}

#[test]
fn get_maps_named_reads_to_fixed_endpoints() {
    let mock = mock(full_mock);
    let (host, port) = mock.addr();
    let mut mcp = Mcp::start(&device_config(&host, port));
    mcp.initialize();
    let result = mcp.call_tool("eversolo_get", json!({"device": "mock", "query": "model"}));
    assert_ne!(result["isError"], json!(true));
    let payload = Mcp::payload(&result);
    assert_eq!(payload["query"], "model");
    assert_eq!(payload["result"]["firmware"], "2.1.7");
}

#[test]
fn unknown_device_name_is_rejected_before_network_io() {
    let mut mcp = Mcp::start(&example_config());
    mcp.initialize();
    let result = mcp.call_tool("eversolo_status", json!({"device": "kitchen"}));
    assert_eq!(result["isError"], json!(true));
    let payload = Mcp::payload(&result);
    assert_eq!(payload["category"], "unknown_device");
    let message = payload["message"].as_str().unwrap();
    assert!(
        message.contains("t10") && message.contains("play"),
        "message lists devices: {message}"
    );
}

#[test]
fn url_device_is_rejected() {
    let mut mcp = Mcp::start(&example_config());
    mcp.initialize();
    let result = mcp.call_tool(
        "eversolo_get",
        json!({"device": "http://192.168.1.64:9529", "query": "model"}),
    );
    assert_eq!(result["isError"], json!(true));
    let payload = Mcp::payload(&result);
    assert_eq!(payload["category"], "invalid_device");
    let message = payload["message"].as_str().unwrap();
    assert!(
        message.contains("name"),
        "message explains name requirement: {message}"
    );
}

#[test]
fn unknown_query_is_unsupported() {
    let mut mcp = Mcp::start(&example_config());
    mcp.initialize();
    let result = mcp.call_tool(
        "eversolo_get",
        json!({"device": "t10", "query": "brightness"}),
    );
    assert_eq!(result["isError"], json!(true));
    let payload = Mcp::payload(&result);
    assert_eq!(payload["category"], "unsupported");
    let message = payload["message"].as_str().unwrap();
    assert!(
        message.contains("model"),
        "message lists supported queries: {message}"
    );
}

#[test]
fn redirect_is_refused() {
    let mock = mock(|path| match path.split('?').next().unwrap_or("/") {
        "/ZidooControlCenter/getModel" => {
            http_response(302, "location: http://example.invalid/model\r\n", "")
        }
        _ => http_json(200, "{}"),
    });
    let (host, port) = mock.addr();
    let mut mcp = Mcp::start(&device_config(&host, port));
    mcp.initialize();
    let result = mcp.call_tool("eversolo_get", json!({"device": "mock", "query": "model"}));
    assert_eq!(result["isError"], json!(true));
    let payload = Mcp::payload(&result);
    assert_eq!(payload["category"], "redirect");
}

#[test]
fn slow_device_times_out() {
    let mock = mock(|_path| {
        thread::sleep(Duration::from_millis(4500));
        http_json(200, MODEL_BODY)
    });
    let (host, port) = mock.addr();
    let mut mcp = Mcp::start(&device_config(&host, port));
    mcp.initialize();
    let result = mcp.call_tool("eversolo_get", json!({"device": "mock", "query": "model"}));
    assert_eq!(result["isError"], json!(true));
    let payload = Mcp::payload(&result);
    assert_eq!(payload["category"], "timeout");
}

#[test]
fn oversized_response_is_rejected() {
    let mock = mock(|path| match path.split('?').next().unwrap_or("/") {
        "/ZidooControlCenter/getModel" => http_json(200, &"x".repeat(2 * 1024 * 1024)),
        _ => http_json(200, "{}"),
    });
    let (host, port) = mock.addr();
    let mut mcp = Mcp::start(&device_config(&host, port));
    mcp.initialize();
    let result = mcp.call_tool("eversolo_get", json!({"device": "mock", "query": "model"}));
    assert_eq!(result["isError"], json!(true));
    let payload = Mcp::payload(&result);
    assert_eq!(payload["category"], "too_large");
}

#[test]
fn malformed_response_is_malformed() {
    let mock = mock(|path| match path.split('?').next().unwrap_or("/") {
        "/ZidooControlCenter/getModel" => http_json(200, "<html>not json</html>"),
        _ => http_json(200, "{}"),
    });
    let (host, port) = mock.addr();
    let mut mcp = Mcp::start(&device_config(&host, port));
    mcp.initialize();
    let result = mcp.call_tool("eversolo_get", json!({"device": "mock", "query": "model"}));
    assert_eq!(result["isError"], json!(true));
    let payload = Mcp::payload(&result);
    assert_eq!(payload["category"], "malformed");
}

#[test]
fn config_requires_a_path() {
    startup_failure(&[], "config");
}

#[test]
fn config_rejects_duplicate_addresses() {
    let config = json!({"devices": [
        {"name": "one", "host": "192.168.1.64"},
        {"name": "two", "host": "192.168.1.64"}
    ]});
    let path = write_config(&config);
    startup_failure(&[path.to_str().unwrap()], "duplicate");
}

#[test]
fn config_rejects_public_ips() {
    let config = json!({"devices": [{"name": "far", "host": "8.8.8.8"}]});
    let path = write_config(&config);
    startup_failure(&[path.to_str().unwrap()], "public");
}
