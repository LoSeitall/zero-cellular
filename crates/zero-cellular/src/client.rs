//! Non-blocking IPC client for `zero-celld` over `/run/cell.sock`
//! plus unprivileged `systemctl` helpers for starting/stopping `zero-celld.service`.

use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::time::Duration;

pub const DEFAULT_SOCK: &str = "/var/lib/zero-cellular/cell.sock";
const DAEMON_BIN: &str = "/usr/bin/zero-cellular-daemon";

#[allow(dead_code)]
#[derive(Clone, Debug, Default)]
pub struct ModemStatus {
    pub registered: bool,
    pub operator: String,
    pub tech: String,
    pub band: String,
    pub csq: Option<i32>,
    pub rsrp: Option<i32>,
    pub rsrq: Option<i32>,
    pub sinr: Option<i32>,
}

impl ModemStatus {
    pub fn from_json(v: &Value) -> Self {
        Self {
            registered: v.get("registered").and_then(|x| x.as_bool()).unwrap_or(false),
            operator: v
                .get("operator")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string(),
            tech: v
                .get("tech")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string(),
            band: v
                .get("band")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string(),
            csq: v.get("csq").and_then(|x| x.as_i64()).map(|n| n as i32),
            rsrp: v.get("rsrp").and_then(|x| x.as_i64()).map(|n| n as i32),
            rsrq: v.get("rsrq").and_then(|x| x.as_i64()).map(|n| n as i32),
            sinr: v.get("sinr").and_then(|x| x.as_i64()).map(|n| n as i32),
        }
    }

    /// 0..=4 signal bars derived from LTE RSRP (preferred) or CSQ fallback.
    pub fn bars(&self) -> u8 {
        if !self.registered {
            return 0;
        }
        if let Some(rsrp) = self.rsrp {
            if rsrp >= -85 {
                4
            } else if rsrp >= -98 {
                3
            } else if rsrp >= -108 {
                2
            } else {
                1
            }
        } else if let Some(csq) = self.csq {
            if csq >= -75 {
                4
            } else if csq >= -87 {
                3
            } else if csq >= -99 {
                2
            } else {
                1
            }
        } else {
            1
        }
    }

    pub fn short_tech(&self) -> &'static str {
        if !self.registered {
            return "NO SVC";
        }
        let t = self.tech.to_uppercase();
        if t.contains("LTE") || t.contains("4G") {
            "4G"
        } else if t.contains("WCDMA") || t.contains("UMTS") || t.contains("3G") {
            "3G"
        } else if t.contains("GSM") || t.contains("EDGE") {
            "2G"
        } else {
            "LTE"
        }
    }
}

#[allow(dead_code)]
#[derive(Clone, Debug, Default)]
pub struct NetInfo {
    pub iface: String,
    pub operstate: String,
    pub ipv4: Vec<String>,
    pub pdp_active: bool,
    pub rx_bytes: u64,
    pub tx_bytes: u64,
}

impl NetInfo {
    pub fn from_json(v: &Value) -> Self {
        Self {
            iface: v
                .get("iface")
                .and_then(|x| x.as_str())
                .unwrap_or("usb0")
                .to_string(),
            operstate: v
                .get("operstate")
                .and_then(|x| x.as_str())
                .unwrap_or("down")
                .to_string(),
            ipv4: v
                .get("ipv4")
                .and_then(|x| x.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|s| s.as_str().map(|st| st.to_string()))
                        .collect()
                })
                .unwrap_or_default(),
            pdp_active: v.get("pdp_active").and_then(|x| x.as_bool()).unwrap_or(false),
            rx_bytes: v.get("rx_bytes").and_then(|x| x.as_u64()).unwrap_or(0),
            tx_bytes: v.get("tx_bytes").and_then(|x| x.as_u64()).unwrap_or(0),
        }
    }
}

#[allow(dead_code)]
#[derive(Clone, Debug, Default)]
pub struct VoiceStatus {
    pub drivers_loaded: bool,
    pub audio_active: bool,
    pub in_call: bool,
}

impl VoiceStatus {
    pub fn from_json(v: &Value) -> Self {
        Self {
            drivers_loaded: v
                .get("drivers_loaded")
                .and_then(|x| x.as_bool())
                .unwrap_or(false),
            audio_active: v
                .get("audio_active")
                .and_then(|x| x.as_bool())
                .unwrap_or(false),
            in_call: v.get("in_call").and_then(|x| x.as_bool()).unwrap_or(false),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CallState {
    pub phase: String, // "idle" | "dialing" | "alerting" | "incoming" | "active"
    pub direction: String,
    pub number: String,
    pub duration: i64,
}

impl CallState {
    pub fn idle() -> Self {
        Self {
            phase: "idle".into(),
            ..Default::default()
        }
    }

    pub fn is_live(&self) -> bool {
        !self.phase.is_empty() && self.phase != "idle"
    }

    pub fn from_json(v: &Value) -> Self {
        Self {
            phase: v
                .get("phase")
                .and_then(|x| x.as_str())
                .unwrap_or("idle")
                .to_string(),
            direction: v
                .get("direction")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string(),
            number: v
                .get("address")
                .or_else(|| v.get("number"))
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string(),
            duration: v.get("duration").and_then(|x| x.as_i64()).unwrap_or(0),
        }
    }
}

#[allow(dead_code)]
#[derive(Clone, Debug)]
pub struct CallRecord {
    pub id: i64,
    pub direction: String, // "in" | "out"
    pub number: String,
    pub ts: i64,
    pub duration: i64,
    pub outcome: String, // "answered" | "missed" | "rejected" | "cancelled" | "busy" | "failed"
}

impl CallRecord {
    pub fn from_json(v: &Value) -> Self {
        Self {
            id: v.get("id").and_then(|x| x.as_i64()).unwrap_or(0),
            direction: v
                .get("direction")
                .and_then(|x| x.as_str())
                .unwrap_or("out")
                .to_string(),
            number: v
                .get("address")
                .or_else(|| v.get("number"))
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string(),
            ts: v.get("ts").and_then(|x| x.as_i64()).unwrap_or(0),
            duration: v.get("duration").and_then(|x| x.as_i64()).unwrap_or(0),
            outcome: v
                .get("outcome")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string(),
        }
    }
}

#[derive(Clone, Debug)]
pub struct SmsMessage {
    pub id: i64,
    pub direction: String, // "in" | "out"
    pub address: String,
    pub body: String,
    pub ts: i64,
}

impl SmsMessage {
    pub fn from_json(v: &Value) -> Self {
        Self {
            id: v.get("id").and_then(|x| x.as_i64()).unwrap_or(0),
            direction: v
                .get("direction")
                .and_then(|x| x.as_str())
                .unwrap_or("in")
                .to_string(),
            address: v
                .get("address")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string(),
            body: v
                .get("body")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string(),
            ts: v.get("ts").and_then(|x| x.as_i64()).unwrap_or(0),
        }
    }
}

#[allow(dead_code)]
#[derive(Clone, Debug, Default)]
pub struct DebugDiag {
    pub loaded: bool,
    pub usb_id: String,
    pub at_port: bool,
    pub model: String,
    pub sim: String,
    pub ims_raw: String,
    pub ims_on: bool,
    pub volte_disabled: bool,
    pub usbnet_raw: String,
    pub usbnet_ecm: bool,
    pub usbcfg_raw: String,
    pub adb_online: bool,
    pub uac_card: bool,
    pub voice_pcm: bool,
    pub usb0_ip: String,
    pub pdp_active: bool,
}

impl DebugDiag {
    pub fn from_json(v: &Value) -> Self {
        let s = |k: &str| {
            v.get(k)
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string()
        };
        let b = |k: &str| v.get(k).and_then(|x| x.as_bool()).unwrap_or(false);
        Self {
            loaded: true,
            usb_id: s("usb_id"),
            at_port: b("at_port"),
            model: s("model"),
            sim: s("sim"),
            ims_raw: s("ims_raw"),
            ims_on: b("ims_on"),
            volte_disabled: b("volte_disabled"),
            usbnet_raw: s("usbnet_raw"),
            usbnet_ecm: b("usbnet_ecm"),
            usbcfg_raw: s("usbcfg_raw"),
            adb_online: b("adb_online"),
            uac_card: b("uac_card"),
            voice_pcm: b("voice_pcm"),
            usb0_ip: s("usb0_ip"),
            pdp_active: b("pdp_active"),
        }
    }
}

#[derive(Debug)]
pub enum DaemonCmd {
    EnsureStarted,
    RefreshAll,
    RefreshLists,
    RunDiag,
    SendAt(String),
    Provision(String),
    Dial(String),
    Answer,
    Hangup,
    Dtmf(String),
    SetVolume(u8),
    SetMute(bool),
    SetMicGain(u8),
    DeleteCall(i64),
    SendSms { to: String, text: String },
    DeleteThread(String),
    SetNet(bool),
    LoadVoice,
    RebootModem,
    StartDaemon,
    StopDaemon,
}

#[derive(Debug)]
pub enum DaemonEvent {
    Connected(bool),
    Status(ModemStatus),
    Net(NetInfo),
    Voice(VoiceStatus),
    Call(CallState),
    Calls(Vec<CallRecord>),
    Messages(Vec<SmsMessage>),
    SmsReceived { address: String, body: String },
    Toast { text: String, is_err: bool },
    SmsSentOk { to: String },
    Diag(DebugDiag),
    AtResult { cmd: String, ok: bool, lines: Vec<String> },
    ProvisionDone { step: String, ok: bool, rebooting: bool, logs: Vec<String> },
}

pub struct DaemonHandle {
    pub tx: Sender<DaemonCmd>,
    pub rx: Receiver<DaemonEvent>,
}

pub fn spawn_client(sock: String, quit: Arc<AtomicBool>) -> DaemonHandle {
    let (cmd_tx, cmd_rx) = mpsc::channel::<DaemonCmd>();
    let (ev_tx, ev_rx) = mpsc::channel::<DaemonEvent>();

    // Thread 1: Event subscriber (real-time call.state / sms.received / status)
    {
        let sock = sock.clone();
        let ev_tx = ev_tx.clone();
        let quit = quit.clone();
        std::thread::Builder::new()
            .name("ipc-sub".into())
            .spawn(move || {
                let mut was_connected = false;
                while !quit.load(Ordering::Relaxed) {
                    match UnixStream::connect(&sock) {
                        Ok(mut stream) => {
                            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                            let sub = json!({"id": 1, "method": "events.subscribe"});
                            if writeln!(stream, "{}", sub).is_err() {
                                std::thread::sleep(Duration::from_secs(2));
                                continue;
                            }
                            if !was_connected {
                                was_connected = true;
                                let _ = ev_tx.send(DaemonEvent::Connected(true));
                            }
                            let mut reader = BufReader::new(stream);
                            let mut line = String::new();
                            while !quit.load(Ordering::Relaxed) {
                                line.clear();
                                match reader.read_line(&mut line) {
                                    Ok(0) => break,
                                    Ok(_) => {
                                        if let Ok(v) = serde_json::from_str::<Value>(line.trim()) {
                                            if let Some(ev) = v.get("event").and_then(|e| e.as_str()) {
                                                let data = v.get("data").unwrap_or(&Value::Null);
                                                match ev {
                                                    "status" => {
                                                        let _ = ev_tx.send(DaemonEvent::Status(
                                                            ModemStatus::from_json(data),
                                                        ));
                                                    }
                                                    "call.state" => {
                                                        let _ = ev_tx.send(DaemonEvent::Call(
                                                            CallState::from_json(data),
                                                        ));
                                                    }
                                                    "call.ended" => {
                                                        let _ = ev_tx.send(DaemonEvent::Call(
                                                            CallState::idle(),
                                                        ));
                                                        if let Ok(res) = rpc(&sock, "call.list", &json!({"limit": 40})) {
                                                            let calls = parse_calls(&res);
                                                            let _ = ev_tx.send(DaemonEvent::Calls(calls));
                                                        }
                                                    }
                                                    "sms.received" => {
                                                        let addr = data
                                                            .get("address")
                                                            .and_then(|s| s.as_str())
                                                            .unwrap_or("")
                                                            .to_string();
                                                        let body = data
                                                            .get("body")
                                                            .and_then(|s| s.as_str())
                                                            .unwrap_or("")
                                                            .to_string();
                                                        let _ = ev_tx.send(DaemonEvent::SmsReceived {
                                                            address: addr,
                                                            body,
                                                        });
                                                        if let Ok(res) = rpc(&sock, "sms.list", &json!({"limit": 200})) {
                                                            let msgs = parse_messages(&res);
                                                            let _ = ev_tx.send(DaemonEvent::Messages(msgs));
                                                        }
                                                    }
                                                    "sms.sent" => {
                                                        if let Ok(res) = rpc(&sock, "sms.list", &json!({"limit": 200})) {
                                                            let msgs = parse_messages(&res);
                                                            let _ = ev_tx.send(DaemonEvent::Messages(msgs));
                                                        }
                                                    }
                                                    _ => {}
                                                }
                                            }
                                        }
                                    }
                                    Err(e)
                                        if e.kind() == std::io::ErrorKind::WouldBlock
                                            || e.kind() == std::io::ErrorKind::TimedOut =>
                                    {
                                        continue;
                                    }
                                    Err(_) => break,
                                }
                            }
                            if was_connected {
                                was_connected = false;
                                let _ = ev_tx.send(DaemonEvent::Connected(false));
                            }
                        }
                        Err(_) => {
                            if was_connected {
                                was_connected = false;
                                let _ = ev_tx.send(DaemonEvent::Connected(false));
                            }
                            std::thread::sleep(Duration::from_millis(500));
                        }
                    }
                }
            })
            .ok();
    }

    // Thread 2: Command worker (never blocks UI rendering!)
    {
        let ev_tx = ev_tx.clone();
        std::thread::Builder::new()
            .name("ipc-cmd".into())
            .spawn(move || {
                while let Ok(cmd) = cmd_rx.recv() {
                    if quit.load(Ordering::Relaxed) {
                        break;
                    }
                    handle_cmd(&sock, cmd, &ev_tx);
                }
            })
            .ok();
    }

    DaemonHandle {
        tx: cmd_tx,
        rx: ev_rx,
    }
}

fn handle_cmd(sock: &str, cmd: DaemonCmd, ev_tx: &Sender<DaemonEvent>) {
    match cmd {
        DaemonCmd::EnsureStarted => {
            if UnixStream::connect(sock).is_ok() {
                handle_cmd(sock, DaemonCmd::RefreshAll, ev_tx);
                return;
            }
            send_toast(ev_tx, "Starting cellular daemon...".into(), false);
            if let Err(e) = start_daemon(sock) {
                send_toast(ev_tx, e, true);
                return;
            }
            let deadline = std::time::Instant::now() + Duration::from_secs(8);
            while std::time::Instant::now() < deadline {
                if UnixStream::connect(sock).is_ok() {
                    handle_cmd(sock, DaemonCmd::RefreshAll, ev_tx);
                    return;
                }
                std::thread::sleep(Duration::from_millis(300));
            }
            send_toast(ev_tx, "Daemon starting slowly...".into(), false);
        }
        DaemonCmd::RefreshAll => {
            // Query fast local DB/state endpoints first so UI populates in <100ms,
            // then query AT/net/ADB endpoints.
            let mut connected = false;
            if let Ok(v) = rpc(sock, "call.state", &json!({})) {
                connected = true;
                let _ = ev_tx.send(DaemonEvent::Connected(true));
                let _ = ev_tx.send(DaemonEvent::Call(CallState::from_json(&v)));
            }
            if let Ok(v) = rpc(sock, "call.list", &json!({"limit": 40})) {
                connected = true;
                let _ = ev_tx.send(DaemonEvent::Calls(parse_calls(&v)));
            }
            if let Ok(v) = rpc(sock, "sms.list", &json!({"limit": 200})) {
                connected = true;
                let _ = ev_tx.send(DaemonEvent::Messages(parse_messages(&v)));
            }
            if let Ok(v) = rpc(sock, "status", &json!({})) {
                connected = true;
                let _ = ev_tx.send(DaemonEvent::Status(ModemStatus::from_json(&v)));
            }
            if let Ok(v) = rpc(sock, "net.info", &json!({})) {
                connected = true;
                let _ = ev_tx.send(DaemonEvent::Net(NetInfo::from_json(&v)));
            }
            if let Ok(v) = rpc(sock, "voice.status", &json!({})) {
                connected = true;
                let _ = ev_tx.send(DaemonEvent::Voice(VoiceStatus::from_json(&v)));
            }
            let _ = ev_tx.send(DaemonEvent::Connected(connected));
        }
        DaemonCmd::RefreshLists => {
            if let Ok(v) = rpc(sock, "call.list", &json!({"limit": 40})) {
                let _ = ev_tx.send(DaemonEvent::Calls(parse_calls(&v)));
            }
            if let Ok(v) = rpc(sock, "sms.list", &json!({"limit": 200})) {
                let _ = ev_tx.send(DaemonEvent::Messages(parse_messages(&v)));
            }
        }
        DaemonCmd::RunDiag => match rpc_timeout(sock, "debug.diag", &json!({}), 25) {
            Ok(v) => {
                let _ = ev_tx.send(DaemonEvent::Diag(DebugDiag::from_json(&v)));
            }
            Err(e) => send_toast(ev_tx, format!("Diag: {}", e), true),
        },
        DaemonCmd::SendAt(cmd) => match rpc_timeout(sock, "at.raw", &json!({"cmd": cmd}), 15) {
            Ok(v) => {
                let ok = v.get("ok").and_then(|x| x.as_bool()).unwrap_or(false);
                let lines = v
                    .get("lines")
                    .and_then(|x| x.as_array())
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|s| s.as_str().map(|st| st.to_string()))
                            .collect()
                    })
                    .unwrap_or_default();
                let _ = ev_tx.send(DaemonEvent::AtResult { cmd, ok, lines });
            }
            Err(e) => {
                let _ = ev_tx.send(DaemonEvent::AtResult {
                    cmd,
                    ok: false,
                    lines: vec![e],
                });
            }
        },
        DaemonCmd::Provision(step) => {
            match rpc_timeout(sock, "modem.provision", &json!({"step": step}), 45) {
                Ok(v) => {
                    let ok = v.get("ok").and_then(|x| x.as_bool()).unwrap_or(false);
                    let rebooting = v.get("rebooting").and_then(|x| x.as_bool()).unwrap_or(false);
                    let logs = v
                        .get("logs")
                        .and_then(|x| x.as_array())
                        .map(|arr| {
                            arr.iter()
                                .filter_map(|s| s.as_str().map(|st| st.to_string()))
                                .collect()
                        })
                        .unwrap_or_default();
                    let _ = ev_tx.send(DaemonEvent::ProvisionDone {
                        step,
                        ok,
                        rebooting,
                        logs,
                    });
                    if !rebooting {
                        if let Ok(dv) = rpc_timeout(sock, "debug.diag", &json!({}), 25) {
                            let _ = ev_tx.send(DaemonEvent::Diag(DebugDiag::from_json(&dv)));
                        }
                        if let Ok(vv) = rpc(sock, "voice.status", &json!({})) {
                            let _ = ev_tx.send(DaemonEvent::Voice(VoiceStatus::from_json(&vv)));
                        }
                    } else {
                        let _ = ev_tx.send(DaemonEvent::Connected(false));
                    }
                }
                Err(e) => send_toast(ev_tx, format!("Setup err: {}", e), true),
            }
        }
        DaemonCmd::Dial(number) => match rpc(sock, "call.dial", &json!({"number": number})) {
            Ok(_) => {
                if let Ok(v) = rpc(sock, "call.state", &json!({})) {
                    let _ = ev_tx.send(DaemonEvent::Call(CallState::from_json(&v)));
                }
            }
            Err(e) => send_toast(ev_tx, format!("Dial failed: {}", e), true),
        },
        DaemonCmd::Answer => match rpc(sock, "call.answer", &json!({})) {
            Ok(v) => {
                let _ = ev_tx.send(DaemonEvent::Call(CallState::from_json(&v)));
            }
            Err(e) => send_toast(ev_tx, format!("Answer failed: {}", e), true),
        },
        DaemonCmd::Hangup => match rpc(sock, "call.hangup", &json!({})) {
            Ok(v) => {
                let _ = ev_tx.send(DaemonEvent::Call(CallState::from_json(&v)));
            }
            Err(e) => send_toast(ev_tx, format!("Hangup failed: {}", e), true),
        },
        DaemonCmd::Dtmf(digits) => {
            if let Err(e) = rpc(sock, "call.dtmf", &json!({"digits": digits})) {
                send_toast(ev_tx, format!("DTMF: {}", e), true);
            }
        }
        DaemonCmd::SetVolume(pct) => {
            if let Err(e) = rpc(sock, "call.set_volume", &json!({"percent": pct})) {
                send_toast(ev_tx, format!("Volume: {}", e), true);
            }
        }
        DaemonCmd::SetMute(muted) => {
            if let Err(e) = rpc(sock, "call.set_mute", &json!({"muted": muted})) {
                send_toast(ev_tx, format!("Mute: {}", e), true);
            }
        }
        DaemonCmd::SetMicGain(pct) => {
            if let Err(e) = rpc(sock, "call.set_mic_gain", &json!({"percent": pct})) {
                send_toast(ev_tx, format!("Mic gain: {}", e), true);
            }
        }
        DaemonCmd::DeleteCall(id) => match rpc(sock, "call.delete", &json!({"id": id})) {
            Ok(_) => {
                if let Ok(v) = rpc(sock, "call.list", &json!({"limit": 40})) {
                    let _ = ev_tx.send(DaemonEvent::Calls(parse_calls(&v)));
                }
                send_toast(ev_tx, "Call log deleted".into(), false);
            }
            Err(e) => send_toast(ev_tx, format!("Delete failed: {}", e), true),
        },
        DaemonCmd::SendSms { to, text } => {
            match rpc_timeout(sock, "sms.send", &json!({"to": to, "text": text}), 65) {
                Ok(_) => {
                    let _ = ev_tx.send(DaemonEvent::SmsSentOk { to });
                    if let Ok(v) = rpc(sock, "sms.list", &json!({"limit": 200})) {
                        let _ = ev_tx.send(DaemonEvent::Messages(parse_messages(&v)));
                    }
                    send_toast(ev_tx, "SMS sent".into(), false);
                }
                Err(e) => send_toast(ev_tx, format!("SMS failed: {}", e), true),
            }
        }
        DaemonCmd::DeleteThread(address) => {
            match rpc(sock, "sms.delete_address", &json!({"address": address})) {
                Ok(_) => {
                    if let Ok(v) = rpc(sock, "sms.list", &json!({"limit": 200})) {
                        let _ = ev_tx.send(DaemonEvent::Messages(parse_messages(&v)));
                    }
                    send_toast(ev_tx, "Conversation deleted".into(), false);
                }
                Err(e) => send_toast(ev_tx, format!("Delete failed: {}", e), true),
            }
        }
        DaemonCmd::SetNet(on) => {
            // Run nmcli directly from the local active UI session first (authorized
            // by stock Polkit rules for user pi in group netdev/sudo without root),
            // falling back to daemon RPC if unavailable.
            let local_ok = toggle_usb0_local(on);
            if local_ok.is_ok() {
                let deadline = std::time::Instant::now() + Duration::from_secs(4);
                while on && std::time::Instant::now() < deadline {
                    if let Ok(v) = rpc(sock, "net.info", &json!({})) {
                        let info = NetInfo::from_json(&v);
                        if info.pdp_active {
                            let _ = ev_tx.send(DaemonEvent::Net(info));
                            send_toast(ev_tx, "Mobile data ON".into(), false);
                            return;
                        }
                    }
                    std::thread::sleep(Duration::from_millis(250));
                }
                if !on {
                    std::thread::sleep(Duration::from_millis(300));
                }
                if let Ok(v) = rpc(sock, "net.info", &json!({})) {
                    let info = NetInfo::from_json(&v);
                    let msg = if info.pdp_active {
                        "Mobile data ON"
                    } else {
                        "Mobile data OFF"
                    };
                    let _ = ev_tx.send(DaemonEvent::Net(info));
                    send_toast(ev_tx, msg.into(), false);
                    return;
                }
            }
            match rpc(sock, "net.set", &json!({"on": on})) {
                Ok(v) => {
                    let info = NetInfo::from_json(&v);
                    let msg = if info.pdp_active {
                        "Mobile data ON"
                    } else {
                        "Mobile data OFF"
                    };
                    let _ = ev_tx.send(DaemonEvent::Net(info));
                    send_toast(ev_tx, msg.into(), false);
                }
                Err(e) => send_toast(ev_tx, format!("Data error: {}", e), true),
            }
        }
        DaemonCmd::LoadVoice => match rpc_timeout(sock, "voice.load", &json!({}), 30) {
            Ok(_) => {
                if let Ok(v) = rpc(sock, "voice.status", &json!({})) {
                    let _ = ev_tx.send(DaemonEvent::Voice(VoiceStatus::from_json(&v)));
                }
                send_toast(ev_tx, "VoLTE runtime ready".into(), false);
            }
            Err(e) => send_toast(ev_tx, format!("Voice load: {}", e), true),
        },
        DaemonCmd::RebootModem => match rpc(sock, "modem.reboot", &json!({})) {
            Ok(_) => {
                let _ = ev_tx.send(DaemonEvent::Connected(false));
                send_toast(ev_tx, "Modem rebooting (~15s)...".into(), false);
            }
            Err(e) => send_toast(ev_tx, format!("Reboot: {}", e), true),
        },
        DaemonCmd::StartDaemon => match start_daemon(sock) {
            Ok(()) => {
                send_toast(ev_tx, "Starting daemon...".into(), false);
                std::thread::sleep(Duration::from_millis(1200));
                handle_cmd(sock, DaemonCmd::RefreshAll, ev_tx);
            }
            Err(e) => send_toast(ev_tx, e, true),
        },
        DaemonCmd::StopDaemon => match stop_daemon(sock) {
            Ok(()) => {
                let _ = ev_tx.send(DaemonEvent::Connected(false));
                send_toast(ev_tx, "Daemon stopped".into(), false);
            }
            Err(e) => send_toast(ev_tx, e, true),
        },
    }
}

fn toggle_usb0_local(on: bool) -> Result<(), String> {
    let sub = if on { "connect" } else { "disconnect" };
    let out = Command::new("nmcli")
        .args(["dev", sub, "usb0"])
        .output()
        .map_err(|e| format!("nmcli: {}", e))?;
    if out.status.success() {
        return Ok(());
    }
    let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
    if (on && err.contains("already"))
        || (!on && (err.contains("not active") || err.contains("disconnected")))
    {
        return Ok(());
    }
    Err(err)
}

/// Start `zero-cellular-daemon` as an unprivileged detached process (same user `pi`,
/// zero sudo required).
pub fn start_daemon(sock: &str) -> Result<(), String> {
    if UnixStream::connect(sock).is_ok() {
        return Ok(());
    }
    let mut cmd = Command::new(DAEMON_BIN);
    cmd.args([
        "--device",
        "/dev/cell-at",
        "--sock",
        sock,
        "--db",
        "/var/lib/zero-cellular/cell.db",
        "--iface",
        "usb0",
    ])
    .stdin(Stdio::null())
    .stdout(Stdio::null())
    .stderr(Stdio::null());
    unsafe {
        cmd.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    cmd.spawn()
        .map(|_| ())
        .map_err(|e| format!("start {}: {}", DAEMON_BIN, e))
}

/// Ask `zero-cellular-daemon` to exit cleanly via IPC (zero sudo required).
pub fn stop_daemon(sock: &str) -> Result<(), String> {
    rpc(sock, "daemon.stop", &json!({})).map(|_| ())
}

fn send_toast(tx: &Sender<DaemonEvent>, text: String, is_err: bool) {
    let _ = tx.send(DaemonEvent::Toast { text, is_err });
}

fn parse_calls(v: &Value) -> Vec<CallRecord> {
    v.get("calls")
        .and_then(|c| c.as_array())
        .map(|arr| arr.iter().map(CallRecord::from_json).collect())
        .unwrap_or_default()
}

fn parse_messages(v: &Value) -> Vec<SmsMessage> {
    v.get("messages")
        .and_then(|c| c.as_array())
        .map(|arr| arr.iter().map(SmsMessage::from_json).collect())
        .unwrap_or_default()
}

fn rpc(sock: &str, method: &str, params: &Value) -> Result<Value, String> {
    rpc_timeout(sock, method, params, 20)
}

fn rpc_timeout(sock: &str, method: &str, params: &Value, secs: u64) -> Result<Value, String> {
    let mut stream = UnixStream::connect(sock).map_err(|e| format!("daemon offline: {}", e))?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(secs)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
    let req = json!({"id": 1, "method": method, "params": params});
    writeln!(stream, "{}", req).map_err(|e| format!("ipc write: {}", e))?;
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader
        .read_line(&mut line)
        .map_err(|e| format!("ipc read: {}", e))?;
    let resp: Value =
        serde_json::from_str(line.trim()).map_err(|e| format!("ipc json: {}", e))?;
    if let Some(err) = resp.get("error").and_then(|e| e.as_str()) {
        return Err(err.to_string());
    }
    Ok(resp.get("result").cloned().unwrap_or(Value::Null))
}
