mod at;
mod ipc;
mod pdu;
mod ratebridge;
mod store;
mod voice;

use at::{At, AtError, Urc};
use ipc::{IpcServer, Job};
use serde_json::{json, Value};
use std::sync::mpsc::{channel, Receiver};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const T: Duration = Duration::from_secs(15);

const RINGTONE_PATH: &str = "/var/lib/zero-cellular/ringtone.wav";

/// Synthesize the ringtone wav if it is missing: a 4 s cycle at
/// 8 kHz mono — 1.2 s of 440+480 Hz dual tone with 100 ms fades, then
/// silence. Written once into the state dir; delete the file to
/// regenerate.
fn ensure_ringtone() {
    let path = std::path::Path::new(RINGTONE_PATH);
    if path.exists() {
        return;
    }
    let rate: u32 = 8000;
    let total = (rate * 4) as usize;
    let tone = (rate as f32 * 1.2) as usize;
    let fade = rate as f32 * 0.1;
    let mut data: Vec<u8> = Vec::with_capacity(44 + total * 2);
    data.extend_from_slice(b"RIFF");
    data.extend_from_slice(&(36 + (total * 2) as u32).to_le_bytes());
    data.extend_from_slice(b"WAVEfmt ");
    data.extend_from_slice(&16u32.to_le_bytes());
    data.extend_from_slice(&1u16.to_le_bytes()); // PCM
    data.extend_from_slice(&1u16.to_le_bytes()); // mono
    data.extend_from_slice(&rate.to_le_bytes());
    data.extend_from_slice(&(rate * 2).to_le_bytes());
    data.extend_from_slice(&2u16.to_le_bytes());
    data.extend_from_slice(&16u16.to_le_bytes());
    data.extend_from_slice(b"data");
    data.extend_from_slice(&((total * 2) as u32).to_le_bytes());
    for i in 0..total {
        let s: i16 = if i < tone {
            let t = i as f32 / rate as f32;
            let env = ((i as f32 / fade).min(1.0) * ((tone - i) as f32 / fade).min(1.0)).clamp(0.0, 1.0);
            let v = ((t * 440.0 * std::f32::consts::TAU).sin()
                + (t * 480.0 * std::f32::consts::TAU).sin())
                * 0.25
                * env;
            (v * 32767.0) as i16
        } else {
            0
        };
        data.extend_from_slice(&s.to_le_bytes());
    }
    match std::fs::write(path, &data) {
        Ok(()) => log("ringtone synthesized"),
        Err(e) => log(&format!("ringtone write failed: {}", e)),
    }
}

/// Per-session AT setup. A fresh AT session (daemon start, or a port
/// reopen after USB re-enumeration) loses all of these, so they are
/// re-run whenever the AT layer reports a reopen. At startup the two
/// fatal entries exit so systemd retries; on a mid-run re-init we
/// only log — the next status poll surfaces real trouble anyway.
fn init_module(at: &At, fatal_enabled: bool) {
    for (cmdline, fatal) in [
        ("ATE0", true),
        ("AT+CMEE=2", false),
        ("AT+CMGF=0", false),
        ("AT+CPMS=\"ME\",\"ME\",\"ME\"", false),
        ("AT+CNMI=2,1,0,0,0", false),
        ("AT+CEREG=2", false),
        ("AT+CLIP=1", false),
    ] {
        match at.cmd(cmdline, Duration::from_secs(8)) {
            Ok(_) => {}
            Err(e) => {
                log(&format!("init {} failed: {}", cmdline, e));
                if fatal && fatal_enabled {
                    std::process::exit(1);
                }
            }
        }
    }
}

fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn log(msg: &str) {
    eprintln!("[celld {}] {}", now_unix(), msg);
}

/// Days-from-civil (Howard Hinnant's algorithm) for SCTS -> unix time.
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

fn scts_to_unix(ts: (u16, u8, u8, u8, u8, u8, i16)) -> i64 {
    let (y, mo, d, h, mi, s, tzq) = ts;
    let days = days_from_civil(y as i64, mo as i64, d as i64);
    days * 86400 + h as i64 * 3600 + mi as i64 * 60 + s as i64 - tzq as i64 * 900
}

// ---------- network interface info (sysfs + getifaddrs) ----------

fn read_sysfs(iface: &str, name: &str) -> Option<String> {
    std::fs::read_to_string(format!("/sys/class/net/{}/{}", iface, name))
        .ok()
        .map(|s| s.trim().to_string())
}

fn iface_addrs(iface: &str) -> (Vec<String>, Vec<String>) {
    let mut v4 = Vec::new();
    let mut v6 = Vec::new();
    unsafe {
        let mut head: *mut libc::ifaddrs = std::ptr::null_mut();
        if libc::getifaddrs(&mut head) != 0 {
            return (v4, v6);
        }
        let mut cur = head;
        while !cur.is_null() {
            let ifa = &*cur;
            let name = std::ffi::CStr::from_ptr(ifa.ifa_name).to_string_lossy();
            if name == iface && !ifa.ifa_addr.is_null() {
                let fam = (*ifa.ifa_addr).sa_family as i32;
                if fam == libc::AF_INET {
                    let a = &*(ifa.ifa_addr as *const libc::sockaddr_in);
                    let ip = std::net::Ipv4Addr::from(a.sin_addr.s_addr.to_ne_bytes());
                    v4.push(ip.to_string());
                } else if fam == libc::AF_INET6 {
                    let a = &*(ifa.ifa_addr as *const libc::sockaddr_in6);
                    let ip = std::net::Ipv6Addr::from(a.sin6_addr.s6_addr);
                    v6.push(ip.to_string());
                }
            }
            cur = ifa.ifa_next;
        }
        libc::freeifaddrs(head);
    }
    (v4, v6)
}

fn net_info(at: &At, iface: &str) -> Value {
    let (v4, v6) = iface_addrs(iface);
    let operstate = read_sysfs(iface, "operstate").unwrap_or_else(|| "unknown".into());
    let carrier = read_sysfs(iface, "carrier").unwrap_or_else(|| "0".into()) == "1";
    let modem_pdp = at
        .cmd("AT+CGACT?", T)
        .map(|lines| lines.iter().any(|l| l.starts_with("+CGACT: 1,1")))
        .unwrap_or(false);
    // On LTE, CID 1 is the default attach bearer and stays active for VoLTE/IMS
    // even when mobile data is toggled off on the host ECM interface. Note that
    // Linux cdc_ether reports operstate="unknown" even when UP+LOWER_UP with
    // carrier=1, so require carrier && operstate != "down" && a global IP.
    let has_ip = !v4.is_empty() || v6.iter().any(|ip| !ip.starts_with("fe80:"));
    let link_up = carrier && operstate != "down";
    let pdp_active = modem_pdp && link_up && has_ip;
    json!({
        "iface": iface,
        "operstate": operstate,
        "carrier": carrier,
        "ipv4": v4,
        "ipv6": v6,
        "rx_bytes": read_sysfs(iface, "statistics/rx_bytes").and_then(|s| s.parse::<u64>().ok()).unwrap_or(0),
        "tx_bytes": read_sysfs(iface, "statistics/tx_bytes").and_then(|s| s.parse::<u64>().ok()).unwrap_or(0),
        "pdp_active": pdp_active,
    })
}

/// Toggle mobile data on the ECM interface without detaching LTE (detaching
/// CID 1 via AT+CGACT=0,1 is rejected on LTE and would break VoLTE/SMS).
fn net_set(at: &At, iface: &str, on: bool) -> Result<Value, String> {
    if on {
        // Best-effort ensure PDP CID 1 is active on the modem.
        let _ = at.cmd("AT+CGACT=1,1", T);
        let out = std::process::Command::new("nmcli")
            .args(["dev", "connect", iface])
            .output();
        match out {
            Ok(o) if o.status.success() => {}
            Ok(o) => {
                let err = String::from_utf8_lossy(&o.stderr).trim().to_string();
                if !err.contains("already") {
                    return Err(format!("nmcli connect {}: {}", iface, err));
                }
            }
            Err(_) => {
                // Fallback when NetworkManager is not installed.
                let st = std::process::Command::new("ip")
                    .args(["link", "set", iface, "up"])
                    .status()
                    .map_err(|e| format!("ip link up {}: {}", iface, e))?;
                if !st.success() {
                    return Err(format!("ip link set {} up failed", iface));
                }
            }
        }
        // Wait briefly for DHCP/SLAAC to populate an address so the immediate
        // net.info response reflects the new connected state.
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while std::time::Instant::now() < deadline {
            let (v4, v6) = iface_addrs(iface);
            if !v4.is_empty() || v6.iter().any(|ip| !ip.starts_with("fe80:")) {
                break;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    } else {
        let out = std::process::Command::new("nmcli")
            .args(["dev", "disconnect", iface])
            .output();
        match out {
            Ok(o) if o.status.success() => {}
            Ok(o) => {
                let err = String::from_utf8_lossy(&o.stderr).trim().to_string();
                if !err.contains("not active") && !err.contains("disconnected") {
                    return Err(format!("nmcli disconnect {}: {}", iface, err));
                }
            }
            Err(_) => {
                let st = std::process::Command::new("ip")
                    .args(["link", "set", iface, "down"])
                    .status()
                    .map_err(|e| format!("ip link down {}: {}", iface, e))?;
                if !st.success() {
                    return Err(format!("ip link set {} down failed", iface));
                }
            }
        }
        std::thread::sleep(Duration::from_millis(300));
    }
    Ok(net_info(at, iface))
}

// ---------- USB / Diagnostics / Factory Provisioning ----------

/// Detect the QDC507 USB VID:PID directly from sysfs ("2c7c:0125", "2ca3:4006", or "none").
fn detect_modem_usb_id() -> String {
    let Ok(entries) = std::fs::read_dir("/sys/bus/usb/devices") else {
        return "none".into();
    };
    for entry in entries.flatten() {
        let p = entry.path();
        let vid = std::fs::read_to_string(p.join("idVendor"))
            .map(|s| s.trim().to_ascii_lowercase())
            .unwrap_or_default();
        let pid = std::fs::read_to_string(p.join("idProduct"))
            .map(|s| s.trim().to_ascii_lowercase())
            .unwrap_or_default();
        if (vid == "2c7c" && pid == "0125") || (vid == "2ca3" && pid == "4006") {
            return format!("{}:{}", vid, pid);
        }
    }
    "none".into()
}

/// Install the per-user WirePlumber drop-in from /usr/share/zero-cellular/ into
/// ~/.config/wireplumber/wireplumber.conf.d/ so PipeWire leaves the QDC507 UAC
/// card ("Baiwang") exclusively for zero-cellular-daemon (zero root /etc writes).
fn ensure_user_wireplumber_rule() {
    let src = std::path::Path::new("/usr/share/zero-cellular/51-ignore-qdc507-uac.conf");
    if !src.exists() {
        return;
    }
    let home = std::env::var("HOME").unwrap_or_else(|_| "/home/pi".into());
    let dst_dir = std::path::PathBuf::from(home)
        .join(".config")
        .join("wireplumber")
        .join("wireplumber.conf.d");
    let dst = dst_dir.join("51-ignore-qdc507-uac.conf");
    if dst.exists() {
        return;
    }
    if std::fs::create_dir_all(&dst_dir).is_ok() && std::fs::copy(src, &dst).is_ok() {
        log("installed user WirePlumber UAC rule");
        let _ = std::process::Command::new("systemctl")
            .args(["--user", "restart", "wireplumber"])
            .env("XDG_RUNTIME_DIR", "/run/user/1000")
            .env(
                "DBUS_SESSION_BUS_ADDRESS",
                "unix:path=/run/user/1000/bus",
            )
            .status();
    }
}

/// If a factory 2ca3:4006 modem is attached and running with root privilege,
/// bind the Linux `option` driver; when running unprivileged, this is a no-op.
fn ensure_factory_serial_bound() {
    if unsafe { libc::geteuid() } != 0 || detect_modem_usb_id() != "2ca3:4006" {
        return;
    }
    let _ = std::process::Command::new("modprobe").arg("option").status();
    let _ = std::fs::write("/sys/bus/usb-serial/drivers/option1/new_id", "2ca3 4006\n");
}

fn check_adb_online() -> bool {
    std::process::Command::new("adb")
        .arg("devices")
        .output()
        .ok()
        .map(|o| {
            String::from_utf8_lossy(&o.stdout)
                .lines()
                .skip(1)
                .any(|l| l.trim().ends_with("device"))
        })
        .unwrap_or(false)
}

fn check_uac_card() -> bool {
    std::fs::read_to_string("/proc/asound/cards")
        .map(|s| s.contains("Baiwang"))
        .unwrap_or(false)
}

fn compute_qadbkey_pwd(challenge: &str) -> Result<String, String> {
    let out = std::process::Command::new("openssl")
        .args(["passwd", "-1", "-salt", challenge, "SH_adb_quectel"])
        .output()
        .map_err(|e| format!("openssl failed: {}", e))?;
    if !out.status.success() {
        return Err(format!(
            "openssl error: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    let full = String::from_utf8_lossy(&out.stdout).trim().to_string();
    full.rsplit('$')
        .next()
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .ok_or_else(|| "unexpected openssl passwd output".into())
}

// ---------- daemon ----------

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Phase {
    Dialing,
    Alerting,
    Incoming,
    Active,
}

impl Phase {
    fn as_str(&self) -> &'static str {
        match self {
            Phase::Dialing => "dialing",
            Phase::Alerting => "alerting",
            Phase::Incoming => "incoming",
            Phase::Active => "active",
        }
    }
}

/// One voice call as tracked by the daemon. The modem's own view
/// (AT+CLCC, polled once a second while a call exists) plus the call
/// URCs are the source of truth; this struct is the reconciled state
/// the frontends render.
struct Call {
    direction: &'static str, // "in" | "out"
    number: String,
    phase: Phase,
    /// Unix time the call was set up (dial command / first ring).
    started: i64,
    /// Unix time the call connected, once it has.
    active_since: Option<i64>,
    end_reason: Option<String>,
    user_hangup: bool,
    hangup_polls: u32,
    mic_muted: bool,
}

struct Daemon {
    at: At,
    store: store::Store,
    ipc: Option<IpcServer>,
    iface: String,
    last_status: String,
    call: Option<Call>,
    audio: Option<voice::AudioRoute>,
    last_call_json: String,
    ring: Option<std::process::Child>,
    empty_polls: u32,
    last_audio_try: i64,
    mic_gain: u8,
    reboot_pending: bool,
    stop_pending: bool,
    at_gen: u64,
}

impl Daemon {
    fn poll_status(&mut self) -> Value {
        let mut st = json!({
            "registered": false,
            "operator": Value::Null,
            "tech": Value::Null,
            "band": Value::Null,
            "csq": Value::Null,
            "rsrp": Value::Null,
            "rsrq": Value::Null,
            "sinr": Value::Null,
        });
        if let Ok(lines) = self.at.cmd("AT+CEREG?", T) {
            if let Some(l) = lines.iter().find(|l| l.starts_with("+CEREG:")) {
                let parts: Vec<&str> = l.trim_start_matches("+CEREG:").split(',').collect();
                if parts.len() >= 2 {
                    let stat = parts[1].trim();
                    st["registered"] = json!(stat == "1" || stat == "5");
                }
            }
        }
        if let Ok(lines) = self.at.cmd("AT+QNWINFO", T) {
            if let Some(l) = lines.iter().find(|l| l.starts_with("+QNWINFO:")) {
                let parts: Vec<&str> = l
                    .trim_start_matches("+QNWINFO:")
                    .split(',')
                    .map(|p| p.trim().trim_matches('"'))
                    .collect();
                if parts.len() >= 3 {
                    st["tech"] = json!(parts[0]);
                    st["operator"] = json!(parts[1]);
                    st["band"] = json!(parts[2]);
                }
            }
        }
        if let Ok(lines) = self.at.cmd("AT+CSQ", T) {
            if let Some(l) = lines.iter().find(|l| l.starts_with("+CSQ:")) {
                if let Some(v) = l
                    .trim_start_matches("+CSQ:")
                    .split(',')
                    .next()
                    .and_then(|p| p.trim().parse::<i32>().ok())
                {
                    if v < 99 {
                        st["csq"] = json!(-113 + 2 * v);
                    }
                }
            }
        }
        if let Ok(lines) = self.at.cmd("AT+QENG=\"servingcell\"", T) {
            if let Some(l) = lines.iter().find(|l| l.starts_with("+QENG:")) {
                let toks: Vec<&str> = l
                    .trim_start_matches("+QENG:")
                    .split(',')
                    .map(|p| p.trim().trim_matches('"'))
                    .collect();
                if toks.len() >= 6 {
                    let n = toks.len();
                    let get = |i: usize| toks[i].parse::<i32>().ok();
                    st["rsrp"] = json!(get(n - 5));
                    st["rsrq"] = json!(get(n - 4));
                    st["sinr"] = json!(get(n - 2));
                }
            }
        }
        st
    }

    fn broadcast_status_if_changed(&mut self) {
        let st = self.poll_status();
        let s = st.to_string();
        if s != self.last_status {
            self.last_status = s;
            if let Some(ipc) = &self.ipc {
                ipc.broadcast("status", &st);
            }
        }
    }

    /// Process one stored SMS (by module index): read, store, delete.
    fn handle_stored_sms(&mut self, index: u32) {
        match self.at.cmd(&format!("AT+CMGR={}", index), T) {
            Ok(lines) => {
                if let Some(pos) = lines.iter().position(|l| l.starts_with("+CMGR:")) {
                    if let Some(hex) = lines.get(pos + 1) {
                        self.process_pdu(hex);
                    }
                }
            }
            Err(e) => log(&format!("CMGR {} failed: {}", index, e)),
        }
        if let Err(e) = self.at.cmd(&format!("AT+CMGD={}", index), T) {
            log(&format!("CMGD {} failed: {}", index, e));
        }
    }

    fn process_pdu(&mut self, hex: &str) {
        match pdu::decode_deliver_hex(hex) {
            Ok(d) => {
                let ts = scts_to_unix(d.timestamp);
                if let Some(c) = &d.concat {
                    match self.store.add_part(&d.sender, c.ref_id, c.total, c.seq, &d.text, ts) {
                        Ok(Some(msg)) => {
                            log(&format!("sms assembled from {} ({} parts)", d.sender, c.total));
                            if let Some(ipc) = &self.ipc {
                                ipc.broadcast("sms.received", &serde_json::to_value(&msg).unwrap());
                            }
                        }
                        Ok(None) => {
                            log(&format!(
                                "sms part {}/{} from {} stored",
                                c.seq, c.total, d.sender
                            ));
                        }
                        Err(e) => log(&format!("store part failed: {}", e)),
                    }
                } else {
                    match self.store.insert_message("in", &d.sender, &d.text, ts, "received") {
                        Ok(id) => {
                            log(&format!("sms from {} stored as #{}", d.sender, id));
                            if let Some(ipc) = &self.ipc {
                                ipc.broadcast(
                                    "sms.received",
                                    &json!({"id": id, "address": d.sender, "body": d.text, "ts": ts}),
                                );
                            }
                        }
                        Err(e) => log(&format!("store sms failed: {}", e)),
                    }
                }
            }
            Err(e) => {
                // Keep the raw PDU rather than losing the message, then free the slot.
                log(&format!("undecodable PDU ({:?}), archiving raw", e));
                let _ = self.store.insert_message(
                    "in",
                    "unknown",
                    &format!("[raw PDU] {}", hex),
                    now_unix(),
                    "received",
                );
            }
        }
    }

    /// Drain every SMS currently stored on the module (CMGL=4).
    fn sweep(&mut self) {
        match self.at.cmd("AT+CMGL=4", Duration::from_secs(30)) {
            Ok(lines) => {
                let mut i = 0;
                while i < lines.len() {
                    if lines[i].starts_with("+CMGL:") {
                        let idx: Option<u32> = lines[i]
                            .trim_start_matches("+CMGL:")
                            .split(',')
                            .next()
                            .and_then(|p| p.trim().parse().ok());
                        if let (Some(idx), Some(hex)) = (idx, lines.get(i + 1)) {
                            self.process_pdu(hex);
                            if let Err(e) = self.at.cmd(&format!("AT+CMGD={}", idx), T) {
                                log(&format!("CMGD {} failed: {}", idx, e));
                            }
                        }
                        i += 2;
                    } else {
                        i += 1;
                    }
                }
            }
            Err(e) => log(&format!("CMGL sweep failed: {}", e)),
        }
    }

    fn send_sms(&mut self, to: &str, text: &str) -> Result<Value, String> {
        if to.is_empty() || text.is_empty() {
            return Err("to/text must be non-empty".into());
        }
        let cref = self.store.next_concat_ref().map_err(|e| e.to_string())?;
        let parts = pdu::encode_submit(to, text, 0, cref).map_err(|e| format!("{:?}", e))?;
        let total = parts.len();
        for (i, part) in parts.iter().enumerate() {
            let mut payload = pdu::to_hex(&part.pdu).into_bytes();
            payload.push(0x1A); // Ctrl-Z
            let lines = self
                .at
                .cmd_prompt(
                    &format!("AT+CMGS={}", part.cmgs_len),
                    &payload,
                    Duration::from_secs(60),
                )
                .map_err(|e| format!("CMGS part {}/{}: {}", i + 1, total, e))?;
            if !lines.iter().any(|l| l.starts_with("+CMGS:")) {
                return Err(format!("CMGS part {}/{}: no +CMGS response", i + 1, total));
            }
        }
        let id = self
            .store
            .insert_message("out", to, text, now_unix(), "sent")
            .map_err(|e| e.to_string())?;
        if let Some(ipc) = &self.ipc {
            ipc.broadcast("sms.sent", &json!({"id": id, "address": to, "body": text}));
        }
        Ok(json!({"id": id, "parts": total}))
    }

    // ---------- voice calls ----------

    fn call_state_json(&self) -> Value {
        match &self.call {
            None => json!({"phase": "idle"}),
            Some(c) => json!({
                "phase": c.phase.as_str(),
                "direction": c.direction,
                "number": c.number,
                "started": c.started,
                "duration": c.active_since.map(|t| (now_unix() - t).max(0)).unwrap_or(0),
            }),
        }
    }

    fn broadcast_call(&mut self) {
        let st = self.call_state_json();
        let s = st.to_string();
        if s != self.last_call_json {
            self.last_call_json = s;
            if let Some(ipc) = &self.ipc {
                ipc.broadcast("call.state", &st);
            }
        }
    }

    /// Ring while an incoming call is unanswered. The player is a
    /// plain `aplay` of a synthesized wav (see write_ringtone); it is
    /// respawned whenever it exits mid-ring and killed the moment the
    /// call leaves the Incoming phase. This is what makes an incoming
    /// call noticeable while the Cellular app is not open.
    fn update_ring(&mut self) {
        let ringing = matches!(&self.call, Some(c) if c.phase == Phase::Incoming);
        if ringing {
            let alive = self
                .ring
                .as_mut()
                .map(|ch| matches!(ch.try_wait(), Ok(None)))
                .unwrap_or(false);
            if !alive {
                self.ring = voice::spawn_ringtone(RINGTONE_PATH);
            }
        } else {
            self.stop_ring();
        }
    }

    fn stop_ring(&mut self) {
        if let Some(mut ch) = self.ring.take() {
            let _ = ch.kill();
            let _ = ch.wait();
        }
    }

    fn start_audio(&mut self) {
        if self.audio.is_some() {
            return;
        }
        self.last_audio_try = now_unix();
        let muted = self.call.as_ref().map(|c| c.mic_muted).unwrap_or(false);
        match voice::AudioRoute::start(muted, self.mic_gain) {
            Ok(route) => {
                log("audio route up");
                self.audio = Some(route);
            }
            Err(e) => log(&format!("audio route failed: {}", e)),
        }
    }

    fn stop_audio(&mut self) {
        if let Some(route) = self.audio.take() {
            route.stop();
            log("audio route down");
        }
    }

    /// The call is over (modem says so, a URC said so, or the hangup
    /// never took effect): tear down audio, log it, tell the frontends.
    fn finalize_call(&mut self) {
        let Some(c) = self.call.take() else { return };
        self.update_ring();
        self.stop_audio();
        let duration = c.active_since.map(|t| (now_unix() - t).max(0)).unwrap_or(0);
        let outcome = if c.active_since.is_some() {
            "answered"
        } else if c.direction == "in" {
            if c.user_hangup { "rejected" } else { "missed" }
        } else {
            match c.end_reason.as_deref() {
                Some(r) if r.contains("BUSY") => "busy",
                _ if c.user_hangup => "cancelled",
                _ => "failed",
            }
        };
        match self.store.insert_call(c.direction, &c.number, c.started, duration, outcome) {
            Ok(id) => {
                log(&format!(
                    "call #{} {} {} {}s outcome={}",
                    id, c.direction, c.number, duration, outcome
                ));
                if let Some(ipc) = &self.ipc {
                    ipc.broadcast(
                        "call.ended",
                        &json!({
                            "id": id, "direction": c.direction, "number": c.number,
                            "duration": duration, "outcome": outcome,
                        }),
                    );
                }
            }
            Err(e) => log(&format!("store call failed: {}", e)),
        }
        self.broadcast_call();
    }

    /// Reconcile our call state with the modem's (AT+CLCC). Runs once a
    /// second while a call exists.
    fn poll_call(&mut self) {
        let lines = match self.at.cmd("AT+CLCC", Duration::from_secs(5)) {
            Ok(l) => l,
            Err(_) => return,
        };
        // +CLCC: <id>,<dir>,<stat>,<mode>,<mpty>,"<number>",<type>
        // This module also lists its data bearers as mode=1 "calls"
        // (stat 0, empty number, permanently present). Taking the first
        // +CLCC line regardless of mode made every call read as active
        // the moment it appeared — an incoming call never got to ring
        // in the UI. Only mode=0 voice entries describe the phone call;
        // prefer the one matching the tracked number.
        let mut voice_entries: Vec<(i32, String)> = Vec::new();
        for l in &lines {
            if !l.starts_with("+CLCC:") {
                continue;
            }
            let body = l.trim_start_matches("+CLCC:");
            let fields: Vec<&str> = body.split(',').collect();
            if fields.len() < 6 || fields[3].trim() != "0" {
                continue;
            }
            if let Ok(stat) = fields[2].trim().parse::<i32>() {
                voice_entries.push((stat, fields[5].trim().trim_matches('"').to_string()));
            }
        }
        let tracked = self.call.as_ref().map(|c| c.number.clone()).unwrap_or_default();
        let entry = voice_entries
            .iter()
            .find(|(_, n)| !tracked.is_empty() && *n == tracked)
            .or_else(|| voice_entries.first())
            .cloned();
        let mut to_active = false;
        let mut to_alerting = false;
        let mut gone = false;
        let mut force = false;
        match (entry, self.call.as_mut()) {
            (None, Some(_)) => {
                // Confirmed absence only after two polls: the voice
                // entry can lag the RING that created the call object,
                // and one glitchy read must not end a live call.
                self.empty_polls += 1;
                gone = self.empty_polls >= 2;
            }
            (Some((stat, number)), Some(c)) => {
                self.empty_polls = 0;
                if c.number.is_empty() && !number.is_empty() {
                    c.number = number;
                }
                match stat {
                    0 => {
                        if c.phase != Phase::Active {
                            c.phase = Phase::Active;
                            c.active_since = Some(now_unix());
                            to_active = true;
                        }
                    }
                    2 => c.phase = Phase::Dialing,
                    3 => {
                        if c.phase != Phase::Active {
                            c.phase = Phase::Alerting;
                            to_alerting = true;
                        }
                    }
                    4 | 5 => {
                        if c.phase != Phase::Active {
                            c.phase = Phase::Incoming;
                        }
                    }
                    _ => {}
                }
                if c.user_hangup {
                    c.hangup_polls += 1;
                    if c.hangup_polls >= 4 {
                        force = true;
                    }
                }
            }
            _ => {}
        }
        if gone || force {
            self.finalize_call();
            return;
        }
        if to_active {
            self.stop_ring();
        }
        if to_active || to_alerting {
            self.start_audio();
        }
        // Detect mid-call audio route death (e.g. PipeWire restart or USB
        // hiccup) and tear it down cleanly so self-heal restarts it.
        if let Some(a) = self.audio.as_mut() {
            if !a.is_alive() {
                log("audio route died mid-call — restarting");
                self.stop_audio();
            }
        }
        // Self-heal a failed audio start (transient adb/USB hiccup):
        // retry every few seconds while the call is connected.
        let needs_audio = matches!(&self.call, Some(c) if c.phase == Phase::Active || c.phase == Phase::Alerting);
        if needs_audio && self.audio.is_none() && now_unix() - self.last_audio_try >= 3 {
            self.start_audio();
        }
        self.broadcast_call();
    }

    fn call_dial(&mut self, number: &str) -> Result<Value, String> {
        if number.is_empty()
            || number.len() > 32
            || !number.chars().all(|ch| ch.is_ascii_digit() || "+*#".contains(ch))
        {
            return Err("invalid number".into());
        }
        if self.call.is_some() {
            return Err("call already in progress".into());
        }
        // Voice audio needs the module-side runtime; load it now so the
        // call does not wait for it when it connects.
        if let Err(e) = voice::ensure_runtime() {
            log(&format!("voice runtime not ready: {}", e));
        }
        self.call = Some(Call {
            direction: "out",
            number: number.to_string(),
            phase: Phase::Dialing,
            started: now_unix(),
            active_since: None,
            end_reason: None,
            user_hangup: false,
            hangup_polls: 0,
            mic_muted: false,
        });
        let res = self.at.cmd(&format!("ATD{};", number), Duration::from_secs(8));
        self.broadcast_call();
        match res {
            Ok(_) => Ok(json!({"dialing": number})),
            Err(AtError::ModemError(e)) => {
                // The modem rejected the attempt outright. (A timeout is
                // not an error here: BUSY/NO CARRIER arrive as URCs and
                // the state machine finalizes from those.)
                if let Some(c) = self.call.as_mut() {
                    c.end_reason = Some(e.clone());
                }
                self.finalize_call();
                Err(format!("dial: {}", e))
            }
            Err(_) => Ok(json!({"dialing": number})),
        }
    }

    fn call_answer(&mut self) -> Result<Value, String> {
        match &self.call {
            Some(c) if c.phase == Phase::Incoming => {}
            _ => return Err("no incoming call".into()),
        }
        self.stop_ring();
        let _ = self.at.cmd("ATA", Duration::from_secs(8));
        Ok(self.call_state_json())
    }

    fn call_hangup(&mut self) -> Result<Value, String> {
        match &mut self.call {
            Some(c) => c.user_hangup = true,
            None => return Err("no call".into()),
        }
        let _ = self.at.cmd("AT+CHUP", Duration::from_secs(5));
        Ok(self.call_state_json())
    }

    fn call_dtmf(&mut self, digits: &str) -> Result<Value, String> {
        match &self.call {
            Some(c) if c.phase == Phase::Active => {}
            _ => return Err("no active call".into()),
        }
        for ch in digits.chars().take(16) {
            if !(ch.is_ascii_digit() || "*#ABCD".contains(ch)) {
                return Err(format!("invalid dtmf digit: {}", ch));
            }
            self.at
                .cmd(&format!("AT+VTS={}", ch), Duration::from_secs(3))
                .map_err(|e| format!("VTS {}: {}", ch, e))?;
        }
        Ok(json!({"sent": digits}))
    }

    fn debug_diag(&mut self) -> Value {
        let usb_id = detect_modem_usb_id();
        let at_port = std::path::Path::new("/dev/cell-at").exists();
        let model = self
            .at
            .cmd("ATI", Duration::from_secs(4))
            .map(|lines| {
                lines
                    .into_iter()
                    .filter(|l| !l.is_empty() && l != "OK")
                    .collect::<Vec<_>>()
                    .join(" / ")
            })
            .unwrap_or_default();
        let sim = self
            .at
            .cmd("AT+CPIN?", Duration::from_secs(4))
            .ok()
            .and_then(|lines| {
                lines
                    .into_iter()
                    .find(|l| l.starts_with("+CPIN:"))
                    .map(|l| l.trim_start_matches("+CPIN:").trim().to_string())
            })
            .unwrap_or_else(|| "UNKNOWN".into());
        let ims_raw = self
            .at
            .cmd("AT+QCFG=\"ims\"", Duration::from_secs(4))
            .ok()
            .and_then(|lines| lines.into_iter().find(|l| l.contains("\"ims\"")))
            .unwrap_or_default();
        let ims_on = ims_raw.contains("\"ims\",1");
        let volte_raw = self
            .at
            .cmd("AT+QCFG=\"volte_disable\"", Duration::from_secs(4))
            .ok()
            .and_then(|lines| lines.into_iter().find(|l| l.contains("\"volte_disable\"")))
            .unwrap_or_default();
        let volte_disabled = volte_raw.contains("\"volte_disable\",1");
        let usbnet_raw = self
            .at
            .cmd("AT+QCFG=\"usbnet\"", Duration::from_secs(4))
            .ok()
            .and_then(|lines| lines.into_iter().find(|l| l.contains("\"usbnet\"")))
            .unwrap_or_default();
        let usbnet_ecm = usbnet_raw.ends_with(",1");
        let usbcfg_raw = self
            .at
            .cmd("AT+QCFG=\"usbcfg\"", Duration::from_secs(4))
            .ok()
            .and_then(|lines| lines.into_iter().find(|l| l.contains("\"usbcfg\"")))
            .unwrap_or_default();
        let adb_online = check_adb_online();
        let uac_card = check_uac_card();
        let voice_pcm = voice::drivers_loaded();
        let net = net_info(&self.at, &self.iface);
        let usb0_ip = net
            .get("ipv4")
            .and_then(|a| a.as_array())
            .and_then(|a| a.first())
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let pdp_active = net
            .get("pdp_active")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);

        json!({
            "usb_id": usb_id,
            "at_port": at_port,
            "model": model,
            "sim": sim,
            "ims_raw": ims_raw,
            "ims_on": ims_on,
            "volte_disabled": volte_disabled,
            "usbnet_raw": usbnet_raw,
            "usbnet_ecm": usbnet_ecm,
            "usbcfg_raw": usbcfg_raw,
            "adb_online": adb_online,
            "uac_card": uac_card,
            "voice_pcm": voice_pcm,
            "usb0_ip": usb0_ip,
            "pdp_active": pdp_active,
        })
    }

    fn provision_ims(&mut self, logs: &mut Vec<String>) -> bool {
        let r1 = self.at.cmd("AT+QCFG=\"ims\",1", Duration::from_secs(5));
        let r2 = self
            .at
            .cmd("AT+QCFG=\"volte_disable\",0", Duration::from_secs(5));
        match (r1, r2) {
            (Ok(_), Ok(_)) => {
                logs.push("IMS + VoLTE enabled (OK)".into());
                true
            }
            (e1, e2) => {
                logs.push(format!("IMS err: {:?} / {:?}", e1.err(), e2.err()));
                false
            }
        }
    }

    fn provision_adb(&mut self, logs: &mut Vec<String>) -> bool {
        let lines = match self.at.cmd("AT+QADBKEY?", Duration::from_secs(5)) {
            Ok(l) => l,
            Err(e) => {
                logs.push(format!("QADBKEY? err: {}", e));
                return false;
            }
        };
        let chal = lines.iter().find_map(|l| {
            let rest = l.strip_prefix("+QADBKEY:")?.trim();
            let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
            if digits.is_empty() {
                None
            } else {
                Some(digits)
            }
        });
        let Some(chal) = chal else {
            logs.push("ADB key: no challenge (already unlocked?)".into());
            return true;
        };
        let pwd = match compute_qadbkey_pwd(&chal) {
            Ok(p) => p,
            Err(e) => {
                logs.push(e);
                return false;
            }
        };
        let short_pwd = &pwd[..pwd.len().min(15)];
        if self
            .at
            .cmd(&format!("AT+QADBKEY=\"{}\"", short_pwd), Duration::from_secs(5))
            .is_ok()
        {
            logs.push("Root ADB unlocked (15-char key OK)".into());
            return true;
        }
        match self
            .at
            .cmd(&format!("AT+QADBKEY=\"{}\"", pwd), Duration::from_secs(5))
        {
            Ok(_) => {
                logs.push("Root ADB unlocked (full key OK)".into());
                true
            }
            Err(e) => {
                logs.push(format!("ADB unlock failed: {}", e));
                false
            }
        }
    }

    fn provision_usb(&mut self, force: bool, logs: &mut Vec<String>) -> (bool, bool) {
        let usb_id = detect_modem_usb_id();
        let uac_ok = check_uac_card();
        let adb_ok = check_adb_online();
        let usbnet_ok = self
            .at
            .cmd("AT+QCFG=\"usbnet\"", Duration::from_secs(4))
            .map(|l| l.iter().any(|s| s.ends_with(",1")))
            .unwrap_or(false);
        if !force && usb_id == "2c7c:0125" && uac_ok && adb_ok && usbnet_ok {
            logs.push("USB 2c7c:0125 + ECM + ADB + UAC already OK".into());
            return (true, false);
        }
        let r1 = self.at.cmd(
            "AT+QCFG=\"usbcfg\",0x2C7C,0x0125,1,1,1,1,1,1,1",
            Duration::from_secs(5),
        );
        let r2 = self.at.cmd("AT+QCFG=\"usbnet\",1", Duration::from_secs(5));
        match (r1, r2) {
            (Ok(_), Ok(_)) => {
                logs.push("USB 2C7C:0125 + ECM + ADB + UAC written; rebooting...".into());
                self.reboot_pending = true;
                (true, true)
            }
            (e1, e2) => {
                logs.push(format!("USB cfg err: {:?} / {:?}", e1.err(), e2.err()));
                (false, false)
            }
        }
    }

    fn handle_provision(&mut self, step: &str) -> Result<Value, String> {
        let mut logs = Vec::new();
        let mut ok = true;
        let mut rebooting = false;

        match step {
            "ims" => {
                ok = self.provision_ims(&mut logs);
            }
            "adb" => {
                ok = self.provision_adb(&mut logs);
            }
            "usb" => {
                let (u_ok, reb) = self.provision_usb(true, &mut logs);
                ok = u_ok;
                rebooting = reb;
            }
            "voice" => match voice::ensure_runtime() {
                Ok(()) => logs.push("Voice drivers injected into /tmp (PCM 00-04 OK)".into()),
                Err(e) => {
                    logs.push(format!("Voice inject failed: {}", e));
                    ok = false;
                }
            },
            "all" => {
                ok &= self.provision_ims(&mut logs);
                if !check_adb_online() {
                    ok &= self.provision_adb(&mut logs);
                } else {
                    logs.push("Root ADB already online".into());
                }
                let (u_ok, reb) = self.provision_usb(false, &mut logs);
                ok &= u_ok;
                rebooting = reb;
                if !rebooting {
                    match voice::ensure_runtime() {
                        Ok(()) => logs.push("Voice drivers ready (PCM 00-04 OK)".into()),
                        Err(e) => {
                            logs.push(format!("Voice inject: {}", e));
                            ok = false;
                        }
                    }
                }
            }
            other => return Err(format!("unknown provision step: {}", other)),
        }

        Ok(json!({
            "ok": ok,
            "rebooting": rebooting,
            "logs": logs,
        }))
    }

    fn handle_job(&mut self, job: Job) {
        let result = match job.method.as_str() {
            "ping" => Ok(json!({"pong": true})),
            "status" => Ok(self.poll_status()),
            "net.info" => Ok(net_info(&self.at, &self.iface)),
            "net.set" => {
                let on = job.params.get("on").and_then(|v| v.as_bool()).unwrap_or(true);
                net_set(&self.at, &self.iface, on)
            }
            "sms.list" => {
                let limit = job.params.get("limit").and_then(|v| v.as_i64()).unwrap_or(50);
                let offset = job.params.get("offset").and_then(|v| v.as_i64()).unwrap_or(0);
                match self.store.list_messages(limit, offset) {
                    Ok(msgs) => Ok(json!({"messages": serde_json::to_value(msgs).unwrap()})),
                    Err(e) => Err(e.to_string()),
                }
            }
            "sms.send" => {
                let to = job.params.get("to").and_then(|v| v.as_str()).unwrap_or("");
                let text = job.params.get("text").and_then(|v| v.as_str()).unwrap_or("");
                self.send_sms(to, text)
            }
            "sms.delete" => {
                let id = job.params.get("id").and_then(|v| v.as_i64()).unwrap_or(-1);
                match self.store.delete_message(id) {
                    Ok(deleted) => Ok(json!({"deleted": deleted})),
                    Err(e) => Err(e.to_string()),
                }
            }
            "sms.sweep" => {
                self.sweep();
                Ok(json!({"swept": true}))
            }
            "call.dial" => {
                let number = job.params.get("number").and_then(|v| v.as_str()).unwrap_or("");
                self.call_dial(number)
            }
            "call.answer" => self.call_answer(),
            "call.hangup" => self.call_hangup(),
            "call.dtmf" => {
                let digits = job.params.get("digits").and_then(|v| v.as_str()).unwrap_or("");
                self.call_dtmf(digits)
            }
            "call.state" => Ok(self.call_state_json()),
            "call.list" => {
                let limit = job.params.get("limit").and_then(|v| v.as_i64()).unwrap_or(50);
                let offset = job.params.get("offset").and_then(|v| v.as_i64()).unwrap_or(0);
                match self.store.list_calls(limit, offset) {
                    Ok(calls) => Ok(json!({"calls": serde_json::to_value(calls).unwrap()})),
                    Err(e) => Err(e.to_string()),
                }
            }
            "call.set_volume" => {
                let pct = job.params.get("percent").and_then(|v| v.as_u64()).unwrap_or(70) as u8;
                match voice::set_speaker_volume(pct) {
                    Ok(()) => Ok(json!({"percent": pct})),
                    Err(e) => Err(e),
                }
            }
            "call.set_mute" => {
                let muted = job.params.get("muted").and_then(|v| v.as_bool()).unwrap_or(false);
                if let Some(c) = self.call.as_mut() {
                    c.mic_muted = muted;
                }
                if let Some(a) = self.audio.as_mut() {
                    a.set_mic_muted(muted);
                }
                Ok(json!({"muted": muted}))
            }
            "call.set_mic_gain" => {
                let pct = job.params.get("percent").and_then(|v| v.as_u64()).unwrap_or(100).min(200) as u8;
                self.mic_gain = pct;
                if let Some(a) = self.audio.as_mut() {
                    a.set_mic_gain(pct);
                }
                Ok(json!({"percent": pct}))
            }
            "call.delete" => {
                let id = job.params.get("id").and_then(|v| v.as_i64()).unwrap_or(0);
                match self.store.delete_call(id) {
                    Ok(deleted) => Ok(json!({"deleted": deleted})),
                    Err(e) => Err(e.to_string()),
                }
            }
            "sms.delete_address" => {
                let address = job.params.get("address").and_then(|v| v.as_str()).unwrap_or("");
                match self.store.delete_messages_by_address(address) {
                    Ok(n) => Ok(json!({"deleted": n})),
                    Err(e) => Err(e.to_string()),
                }
            }
            "modem.reboot" => {
                // The reset itself runs in the main loop right after
                // this reply is sent (see reboot_pending).
                self.reboot_pending = true;
                Ok(json!({"rebooting": true}))
            }
            "daemon.stop" => {
                if self.call.is_some() {
                    Err("cannot stop daemon during an active call".into())
                } else {
                    self.stop_pending = true;
                    Ok(json!({"stopping": true}))
                }
            }
            "voice.status" => Ok(json!({
                "drivers_loaded": voice::drivers_loaded(),
                "audio_active": self.audio.is_some(),
                "in_call": self.call.is_some(),
            })),
            "voice.load" => match voice::ensure_runtime() {
                Ok(()) => Ok(json!({"loaded": true})),
                Err(e) => Err(e),
            },
            "at.raw" => {
                let cmd = job
                    .params
                    .get("cmd")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim();
                if cmd.is_empty() {
                    Err("empty AT command".into())
                } else {
                    match self.at.cmd(cmd, Duration::from_secs(8)) {
                        Ok(lines) => Ok(json!({"ok": true, "lines": lines})),
                        Err(e) => Ok(json!({"ok": false, "lines": [e.to_string()]})),
                    }
                }
            }
            "debug.diag" => Ok(self.debug_diag()),
            "modem.provision" => {
                let step = job
                    .params
                    .get("step")
                    .and_then(|v| v.as_str())
                    .unwrap_or("all");
                self.handle_provision(step)
            }
            other => Err(format!("unknown method: {}", other)),
        };
        let _ = job.reply.send(result);
    }
}

enum Ev {
    Urc(Urc),
    Job(Job),
    Tick,
    TickFast,
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    // ---- ctl subcommand ----
    if args.len() >= 2 && args[1] == "ctl" {
        let sock = arg_value(&args, "--sock")
            .unwrap_or_else(|| "/var/lib/zero-cellular/cell.sock".into());
        let method = args.get(2).cloned().unwrap_or_else(|| "ping".into());
        let params: Value = args
            .get(3)
            .and_then(|s| serde_json::from_str(s).ok())
            .unwrap_or(json!({}));
        match ipc::ctl(&sock, &method, &params) {
            Ok(resp) => println!("{}", resp),
            Err(e) => {
                eprintln!("ctl failed: {}", e);
                std::process::exit(1);
            }
        }
        return;
    }
    // ---- daemon ----
    let device = arg_value(&args, "--device").unwrap_or_else(|| "/dev/cell-at".into());
    let sock = arg_value(&args, "--sock")
        .unwrap_or_else(|| "/var/lib/zero-cellular/cell.sock".into());
    let db = arg_value(&args, "--db").unwrap_or_else(|| "/var/lib/zero-cellular/cell.db".into());
    let iface = arg_value(&args, "--iface").unwrap_or_else(|| "usb0".into());
    if let Some(parent) = std::path::Path::new(&db).parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Some(parent) = std::path::Path::new(&sock).parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    ensure_user_wireplumber_rule();
    let store = store::Store::open(&db).expect("open store");
    // Wait for the module to answer (it may still be enumerating, or a brand-new
    // factory 2ca3:4006 modem may need `option` bound first).
    let (at, urc_rx) = loop {
        if !std::path::Path::new(&device).exists() {
            ensure_factory_serial_bound();
        }
        match At::open(&device) {
            Ok(pair) => {
                let ok = pair
                    .0
                    .cmd("ATI", Duration::from_secs(5))
                    .map(|l| l.iter().any(|x| x.contains("QDC507")))
                    .unwrap_or(false);
                if ok {
                    break pair;
                }
                log("AT port open but module not answering yet, retrying");
                std::thread::sleep(Duration::from_secs(3));
            }
            Err(e) => {
                log(&format!("open {} failed: {}, retrying", device, e));
                std::thread::sleep(Duration::from_secs(3));
            }
        }
    };
    log("module online");
    init_module(&at, true);
    let (job_tx, job_rx) = channel::<Job>();
    let ipc_server = match IpcServer::start(&sock, job_tx) {
        Ok(s) => {
            log(&format!("ipc listening on {}", sock));
            Some(s)
        }
        Err(e) => {
            log(&format!("ipc start failed: {}", e));
            None
        }
    };
    ensure_ringtone();
    let mut daemon = Daemon {
        at,
        store,
        ipc: ipc_server,
        iface,
        last_status: String::new(),
        call: None,
        audio: None,
        last_call_json: String::new(),
        ring: None,
        empty_polls: 0,
        last_audio_try: 0,
        mic_gain: 100,
        reboot_pending: false,
        stop_pending: false,
        at_gen: 0,
    };
    daemon.sweep();
    daemon.store.prune_parts(now_unix(), 7 * 24 * 3600).ok();
    daemon.broadcast_status_if_changed();
    // Merge URCs, IPC jobs and the 30 s tick into one event stream.
    let (ev_tx, ev_rx) = channel::<Ev>();
    {
        let ev_tx = ev_tx.clone();
        std::thread::spawn(move || {
            while let Ok(u) = urc_rx.recv() {
                if ev_tx.send(Ev::Urc(u)).is_err() {
                    break;
                }
            }
        });
    }
    {
        let ev_tx = ev_tx.clone();
        std::thread::spawn(move || {
            while let Ok(j) = job_rx.recv() {
                if ev_tx.send(Ev::Job(j)).is_err() {
                    break;
                }
            }
        });
    }
    {
        let ev_tx = ev_tx.clone();
        std::thread::spawn(move || loop {
            std::thread::sleep(Duration::from_secs(30));
            if ev_tx.send(Ev::Tick).is_err() {
                break;
            }
        });
    }
    {
        let ev_tx = ev_tx.clone();
        std::thread::spawn(move || loop {
            std::thread::sleep(Duration::from_secs(1));
            if ev_tx.send(Ev::TickFast).is_err() {
                break;
            }
        });
    }
    let ev_rx: Receiver<Ev> = ev_rx;
    log("daemon ready");
    while let Ok(ev) = ev_rx.recv() {
        match ev {
            Ev::Urc(Urc::Cmti { index, .. }) => {
                log(&format!("+CMTI index {}", index));
                daemon.handle_stored_sms(index);
            }
            Ev::Urc(Urc::Ring) => {
                if daemon.call.is_none() {
                    log("incoming call (RING)");
                    daemon.call = Some(Call {
                        direction: "in",
                        number: String::new(),
                        phase: Phase::Incoming,
                        started: now_unix(),
                        active_since: None,
                        end_reason: None,
                        user_hangup: false,
                        hangup_polls: 0,
                        mic_muted: false,
                    });
                }
                daemon.broadcast_call();
                daemon.update_ring();
            }
            Ev::Urc(Urc::Clip { number }) => {
                if let Some(c) = daemon.call.as_mut() {
                    if c.direction == "in" && c.number.is_empty() && !number.is_empty() {
                        c.number = number;
                    }
                }
                daemon.broadcast_call();
            }
            Ev::Urc(Urc::CallEnded { reason }) => {
                log(&format!("call ended by modem: {}", reason));
                if daemon.call.is_some() {
                    if let Some(c) = daemon.call.as_mut() {
                        c.end_reason = Some(reason);
                    }
                    daemon.finalize_call();
                }
            }
            Ev::Urc(Urc::Other(line)) => {
                log(&format!("URC: {}", line));
            }
            Ev::Job(job) => {
                daemon.handle_job(job);
                if daemon.stop_pending {
                    log("daemon stop requested — exiting cleanly");
                    daemon.stop_ring();
                    daemon.stop_audio();
                    let _ = std::fs::remove_file(&sock);
                    std::thread::sleep(Duration::from_millis(120));
                    std::process::exit(0);
                }
                if daemon.reboot_pending {
                    // The reply is already on its way to the client.
                    // Reset the module, then exit: the AT fd is dead
                    // once the module re-enumerates, and systemd
                    // (Restart=on-failure) brings us back; main()
                    // waits for the module to answer again.
                    log("modem reboot requested — resetting module and restarting daemon");
                    std::thread::sleep(std::time::Duration::from_millis(300));
                    let _ = daemon.at.cmd("AT+CFUN=1,1", Duration::from_secs(3));
                    std::thread::sleep(std::time::Duration::from_millis(500));
                    std::process::exit(1);
                }
            }
            Ev::Tick => {
                daemon.broadcast_status_if_changed();
                let _ = daemon.store.prune_parts(now_unix(), 7 * 24 * 3600);
            }
            Ev::TickFast => {
                let gen = daemon.at.reopen_count();
                if gen != daemon.at_gen {
                    daemon.at_gen = gen;
                    log("AT port re-established — re-running module init");
                    init_module(&daemon.at, false);
                    daemon.sweep();
                }
                if daemon.call.is_some() {
                    daemon.poll_call();
                }
                daemon.update_ring();
            }
        }
    }
}

fn arg_value(args: &[String], name: &str) -> Option<String> {
    args.windows(2)
        .find(|w| w[0] == name)
        .map(|w| w[1].clone())
}
