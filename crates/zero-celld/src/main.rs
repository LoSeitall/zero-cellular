mod agent;
mod at;
mod ipc;
mod md5crypt;
mod pdu;
mod ratebridge;
mod store;
mod usb;
mod voice;

use at::{At, AtError, AutoTransport, Urc};
use ipc::{IpcServer, Job};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::io::AsRawFd;
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const T: Duration = Duration::from_secs(15);
const STATE_DIR: &str = "/var/lib/zero-cellular";
const INIT_TIMEOUT: Duration = Duration::from_secs(3);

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
        match at.cmd(cmdline, INIT_TIMEOUT) {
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
    let line = format!("[celld {}] {}", now_unix(), msg);
    eprintln!("{}", line);
    log_to_file(&line);
}

/// The UI spawns the daemon with stderr set to /dev/null, so keep a file
/// copy for field diagnostics.  Rotate once at 256 KiB; failure to log is
/// never fatal.
fn log_to_file(line: &str) {
    use std::io::Write;
    let dir = std::path::Path::new(STATE_DIR);
    let path = if dir.is_dir() {
        dir.join("daemon.log")
    } else {
        std::path::PathBuf::from("/tmp/zero-cellular-daemon.log")
    };
    if let Ok(meta) = std::fs::metadata(&path) {
        if meta.len() > 256 * 1024 {
            let _ = std::fs::rename(&path, path.with_extension("log.1"));
        }
    }
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
    {
        let _ = writeln!(f, "{}", line);
    }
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

fn net_info_offline(iface: &str) -> Value {
    let (v4, v6) = iface_addrs(iface);
    json!({
        "iface": iface,
        "operstate": read_sysfs(iface, "operstate").unwrap_or_else(|| "unknown".into()),
        "carrier": read_sysfs(iface, "carrier").unwrap_or_else(|| "0".into()) == "1",
        "ipv4": v4,
        "ipv6": v6,
        "rx_bytes": read_sysfs(iface, "statistics/rx_bytes").and_then(|s| s.parse::<u64>().ok()).unwrap_or(0),
        "tx_bytes": read_sysfs(iface, "statistics/tx_bytes").and_then(|s| s.parse::<u64>().ok()).unwrap_or(0),
        "pdp_active": false,
    })
}

fn offline_status() -> Value {
    json!({
        "registered": false,
        "operator": Value::Null,
        "tech": Value::Null,
        "band": Value::Null,
        "csq": Value::Null,
        "rsrp": Value::Null,
        "rsrq": Value::Null,
        "sinr": Value::Null,
    })
}

/// Same field set as `Daemon::debug_diag`, without touching an AT port.
fn offline_diag() -> Value {
    json!({
        "usb_id": detect_modem_usb_id(),
        "at_port": false,
        "model": "",
        "sim": "UNKNOWN",
        "ims_raw": "",
        "ims_on": false,
        "volte_disabled": false,
        "usbnet_raw": "",
        "usbnet_ecm": false,
        "usbcfg_raw": "",
        "adb_online": check_adb_online(),
        "uac_card": check_uac_card(),
        "voice_pcm": false,
        "usb0_ip": "",
        "pdp_active": false,
    })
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
#[allow(dead_code)]
fn ensure_factory_serial_bound() {
    if unsafe { libc::geteuid() } != 0 || detect_modem_usb_id() != "2ca3:4006" {
        return;
    }
    let _ = std::process::Command::new("modprobe").arg("option").status();
    let _ = std::fs::write("/sys/bus/usb-serial/drivers/option1/new_id", "2ca3 4006\n");
}

fn check_adb_online() -> bool {
    run_output("adb", &["devices"], Duration::from_secs(5))
        .map(|o| {
            String::from_utf8_lossy(&o.stdout)
                .lines()
                .skip(1)
                .any(|l| l.trim().ends_with("device"))
        })
        .unwrap_or(false)
}

/// Run a command with a hard timeout; returns its output when it finished.
/// Used only for short diagnostic probes (never for AT/voice streaming).
pub(crate) fn run_output(prog: &str, args: &[&str], timeout: Duration) -> Option<std::process::Output> {
    use std::process::{Command, Stdio};
    let mut child = Command::new(prog)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .ok()?;
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return child.wait_with_output().ok(),
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(50));
            }
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
            Err(_) => return None,
        }
    }
}

fn check_uac_card() -> bool {
    std::fs::read_to_string("/proc/asound/cards")
        .map(|s| s.contains("Baiwang"))
        .unwrap_or(false)
}

fn compute_qadbkey_pwd(challenge: &str) -> Result<String, String> {
    let full = md5crypt::md5crypt(b"SH_adb_quectel", challenge);
    if !full.starts_with("$1$") || full.len() < 27 {
        return Err("unexpected md5crypt output".into());
    }
    Ok(full)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct UsbProfile {
    vid: u16,
    pid: u16,
    flags: [u8; 7],
}

fn parse_usb_profile(lines: &[String]) -> Result<UsbProfile, String> {
    for line in lines {
        let Some((_, rest)) = line.split_once(':') else {
            continue;
        };
        let fields: Vec<&str> = rest.split(',').map(|s| s.trim()).collect();
        if fields.len() != 10 || !fields[0].trim_matches('"').eq_ignore_ascii_case("usbcfg") {
            continue;
        }
        let number = |s: &str| -> Result<u16, String> {
            if let Some(hex) = s.trim().strip_prefix("0x").or_else(|| s.trim().strip_prefix("0X")) {
                u16::from_str_radix(hex, 16).map_err(|_| format!("bad hex: {}", s))
            } else {
                s.trim().parse::<u16>().map_err(|_| format!("bad number: {}", s))
            }
        };
        let vid = number(fields[1])?;
        let pid = number(fields[2])?;
        let mut flags = [0u8; 7];
        for (i, f) in fields[3..].iter().enumerate() {
            flags[i] = match f.trim() {
                "0" => 0,
                "1" => 1,
                other => return Err(format!("bad usbcfg flag: {}", other)),
            };
        }
        return Ok(UsbProfile { vid, pid, flags });
    }
    Err("no +QCFG: \"usbcfg\" line in response".into())
}

fn format_usb_profile(p: &UsbProfile) -> String {
    format!(
        "AT+QCFG=\"USBCFG\",0x{:04X},0x{:04X},{},{},{},{},{},{},{}",
        p.vid,
        p.pid,
        p.flags[0],
        p.flags[1],
        p.flags[2],
        p.flags[3],
        p.flags[4],
        p.flags[5],
        p.flags[6]
    )
}

fn parse_usbnet(lines: &[String]) -> Result<u8, String> {
    for line in lines {
        let Some((_, rest)) = line.split_once(':') else {
            continue;
        };
        let fields: Vec<&str> = rest.split(',').map(|s| s.trim()).collect();
        if fields.len() == 2 && fields[0].trim_matches('"').eq_ignore_ascii_case("usbnet") {
            let n = fields[1]
                .parse::<u8>()
                .map_err(|_| format!("bad usbnet value: {}", fields[1]))?;
            return if n <= 3 {
                Ok(n)
            } else {
                Err(format!("usbnet out of range: {}", n))
            };
        }
    }
    Err("no +QCFG: \"usbnet\" value".into())
}

/// `None` = no call in progress.  Mirrors DJOneHub: mode 1 is a data
/// session and is exempt; any voice/fax/unknown mode blocks the change.
fn qcfg_value(lines: &[String], name: &str) -> Option<u8> {
    for line in lines {
        let Some((_, rest)) = line.split_once(':') else {
            continue;
        };
        let fields: Vec<&str> = rest.split(',').map(|s| s.trim()).collect();
        if fields.len() >= 2 && fields[0].trim_matches('"').eq_ignore_ascii_case(name) {
            if let Ok(v) = fields[1].parse::<u8>() {
                return Some(v);
            }
        }
    }
    None
}

fn active_voice_session(lines: &[String]) -> Option<String> {
    for line in lines {
        if !line.starts_with("+CLCC:") {
            continue;
        }
        let fields: Vec<&str> = line
            .trim_start_matches("+CLCC:")
            .split(',')
            .map(|s| s.trim())
            .collect();
        if fields.len() < 5 {
            return Some(format!("unparsable CLCC line: {}", line));
        }
        let parsed: Vec<i32> = fields[..5]
            .iter()
            .filter_map(|f| f.parse::<i32>().ok())
            .collect();
        if parsed.len() != 5 {
            return Some(format!("unparsable CLCC line: {}", line));
        }
        if parsed[3] != 1 {
            return Some(line.clone());
        }
    }
    None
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
        let at_port = true; // an AT transport is live (tty or raw USB)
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
        if r1.is_err() || r2.is_err() {
            logs.push(format!(
                "IMS/VoLTE write err: {:?} / {:?}",
                r1.err(),
                r2.err()
            ));
            return false;
        }
        let ims = self
            .at
            .cmd("AT+QCFG=\"ims\"", Duration::from_secs(4))
            .ok()
            .and_then(|l| qcfg_value(&l, "ims"));
        let vol = self
            .at
            .cmd("AT+QCFG=\"volte_disable\"", Duration::from_secs(4))
            .ok()
            .and_then(|l| qcfg_value(&l, "volte_disable"));
        logs.push(format!(
            "IMS readback: ims={:?}, volte_disable={:?}",
            ims, vol
        ));
        ims == Some(1) && vol == Some(0)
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
            if digits.len() >= 8 {
                Some(digits[..8].to_string())
            } else {
                None
            }
        });
        let Some(chal) = chal else {
            logs.push("ADB key: no 8-digit legacy challenge (already unlocked?)".into());
            return true;
        };
        let pwd = match compute_qadbkey_pwd(&chal) {
            Ok(p) => p,
            Err(e) => {
                logs.push(e);
                return false;
            }
        };
        if pwd.len() < 27 {
            logs.push("ADB key: md5crypt output too short".into());
            return false;
        }
        // DJOneHub sends characters 12..27 of "$1$<salt>$<22>", i.e. the
        // 15-character legacy key.  One attempt only: the module enforces
        // a small attempt budget on vendor firmware.
        match self
            .at
            .cmd(&format!("AT+QADBKEY=\"{}\"", &pwd[12..27]), Duration::from_secs(5))
        {
            Ok(_) => {
                logs.push("Root ADB unlocked (legacy 15-char key OK)".into());
                true
            }
            Err(e) => {
                logs.push(format!("ADB unlock failed: {}", e));
                false
            }
        }
    }

    fn read_usb_profile(&self) -> Result<UsbProfile, String> {
        let lines = self
            .at
            .cmd("AT+QCFG=\"USBCFG\"?", Duration::from_secs(4))
            .map_err(|e| e.to_string())?;
        parse_usb_profile(&lines)
    }

    fn read_usbnet(&self) -> Result<u8, String> {
        let lines = self
            .at
            .cmd("AT+QCFG=\"usbnet\"", Duration::from_secs(4))
            .map_err(|e| e.to_string())?;
        parse_usbnet(&lines)
    }

    fn rollback_usb(&self, original: &UsbProfile, old_net: u8, logs: &mut Vec<String>) {
        logs.push(format!("rolling back USB profile to {}", format_usb_profile(original)));
        match self
            .at
            .cmd(&format_usb_profile(original), Duration::from_secs(5))
        {
            Ok(_) => {}
            Err(e) => logs.push(format!("rollback USBCFG failed: {}", e)),
        }
        match self
            .at
            .cmd(&format!("AT+QCFG=\"usbnet\",{}", old_net), Duration::from_secs(5))
        {
            Ok(_) => {}
            Err(e) => logs.push(format!("rollback usbnet failed: {}", e)),
        }
        match self.read_usb_profile() {
            Ok(p) if p == *original => logs.push("rollback readback OK".into()),
            Ok(p) => logs.push(format!(
                "rollback readback MISMATCH: {}",
                format_usb_profile(&p)
            )),
            Err(e) => logs.push(format!("rollback readback failed: {}", e)),
        }
    }

    fn provision_usb(&mut self, force: bool, logs: &mut Vec<String>) -> (bool, bool) {
        let target = UsbProfile {
            vid: 0x2c7c,
            pid: 0x0125,
            flags: [1, 1, 1, 1, 1, 1, 1],
        };
        let adb_locked = UsbProfile {
            vid: target.vid,
            pid: target.pid,
            flags: [1, 1, 1, 1, 1, 0, 1],
        };
        let usb_id = detect_modem_usb_id();
        if let Ok(lines) = self.at.cmd("AT+QGMR", Duration::from_secs(4)) {
            logs.push(format!("firmware: {}", lines.join(" / ")));
        }
        let original = match self.read_usb_profile() {
            Ok(p) => p,
            Err(e) => {
                logs.push(format!("USBCFG read failed: {}", e));
                return (false, false);
            }
        };
        let old_net = match self.read_usbnet() {
            Ok(n) => n,
            Err(e) => {
                logs.push(format!("usbnet read failed: {}", e));
                return (false, false);
            }
        };
        logs.push(format!("USB profile before: {}", format_usb_profile(&original)));

        if !force
            && usb_id == "2c7c:0125"
            && original == target
            && old_net == 1
            && check_adb_online()
            && check_uac_card()
        {
            logs.push("USB 2c7c:0125 + ECM + ADB + UAC already OK".into());
            return (true, false);
        }

        // Never change the USB composition during a voice call.
        match self.at.cmd("AT+CLCC", Duration::from_secs(4)) {
            Ok(lines) => {
                if let Some(reason) = active_voice_session(&lines) {
                    logs.push(format!("refusing USB change: active session {}", reason));
                    return (false, false);
                }
            }
            Err(e) => {
                logs.push(format!("CLCC check failed, refusing USB change: {}", e));
                return (false, false);
            }
        }

        // Persistent backup before touching NVRAM.
        let backup_dir = std::path::Path::new(STATE_DIR).join("backup");
        if let Err(e) = std::fs::create_dir_all(&backup_dir) {
            logs.push(format!("create backup dir failed: {}", e));
            return (false, false);
        }
        let backup = backup_dir.join(format!("usb-{}-{}.json", now_unix(), std::process::id()));
        let record = json!({
            "original_command": format_usb_profile(&original),
            "target_command": format_usb_profile(&target),
            "original_usbnet": old_net,
            "captured_at": now_unix(),
        });
        match std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&backup)
            .and_then(|mut f| {
                use std::io::Write;
                writeln!(f, "{}", serde_json::to_string_pretty(&record).unwrap_or_default())
            }) {
            Ok(()) => logs.push(format!("backup: {}", backup.display())),
            Err(e) => {
                logs.push(format!("backup write failed, refusing USB change: {}", e));
                return (false, false);
            }
        }

        // Write target and read back.
        if let Err(e) = self
            .at
            .cmd(&format_usb_profile(&target), Duration::from_secs(5))
        {
            logs.push(format!("USBCFG write failed: {}", e));
            self.rollback_usb(&original, old_net, logs);
            return (false, false);
        }
        let mut actual = match self.read_usb_profile() {
            Ok(p) => p,
            Err(e) => {
                logs.push(format!("USBCFG readback failed: {}", e));
                self.rollback_usb(&original, old_net, logs);
                return (false, false);
            }
        };
        logs.push(format!("USB profile after write: {}", format_usb_profile(&actual)));

        // Some firmware reports the ADB-locked variant until the legacy
        // QADBKEY authorization is issued; DJOneHub writes target a second
        // time after the unlock.
        if actual == adb_locked {
            match self.at.cmd("AT+QADBKEY?", Duration::from_secs(5)) {
                Ok(lines) => {
                    let challenge = lines.iter().find_map(|l| {
                        let rest = l.strip_prefix("+QADBKEY:")?.trim();
                        let digits: String =
                            rest.chars().take_while(|c| c.is_ascii_digit()).collect();
                        (digits.len() >= 8).then(|| digits[..8].to_string())
                    });
                    if let Some(chal) = challenge {
                        match compute_qadbkey_pwd(&chal) {
                            Ok(pwd) if pwd.len() >= 27 => {
                                match self.at.cmd(
                                    &format!("AT+QADBKEY=\"{}\"", &pwd[12..27]),
                                    Duration::from_secs(5),
                                ) {
                                    Ok(_) => logs.push("legacy ADB authorization OK".into()),
                                    Err(e) => logs.push(format!(
                                        "legacy ADB authorization failed: {}",
                                        e
                                    )),
                                }
                            }
                            Ok(_) => logs.push("md5crypt output too short".into()),
                            Err(e) => logs.push(e),
                        }
                    } else {
                        logs.push("no 8-digit QADBKEY challenge".into());
                    }
                    if let Err(e) = self
                        .at
                        .cmd(&format_usb_profile(&target), Duration::from_secs(5))
                    {
                        logs.push(format!("USBCFG second write failed: {}", e));
                    }
                    match self.read_usb_profile() {
                        Ok(p) => actual = p,
                        Err(e) => logs.push(format!("USBCFG second readback failed: {}", e)),
                    }
                }
                Err(e) => logs.push(format!("QADBKEY? failed: {}", e)),
            }
        }

        if actual != target {
            logs.push(format!(
                "USB profile readback mismatch: got {}",
                format_usb_profile(&actual)
            ));
            self.rollback_usb(&original, old_net, logs);
            return (false, false);
        }

        if let Err(e) = self.at.cmd("AT+QCFG=\"usbnet\",1", Duration::from_secs(5)) {
            logs.push(format!("usbnet write failed: {}", e));
            self.rollback_usb(&original, old_net, logs);
            return (false, false);
        }
        match self.read_usbnet() {
            Ok(1) => {}
            Ok(n) => {
                logs.push(format!("usbnet readback mismatch: {}", n));
                self.rollback_usb(&original, old_net, logs);
                return (false, false);
            }
            Err(e) => {
                logs.push(format!("usbnet readback failed: {}", e));
                self.rollback_usb(&original, old_net, logs);
                return (false, false);
            }
        }

        logs.push("USB 2C7C:0125 + ECM + ADB + UAC written and read back; rebooting...".into());
        self.reboot_pending = true;
        (true, true)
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
    ModemUp {
        at: At,
        urc_rx: Receiver<Urc>,
    },
}

struct Offline {
    store: Option<store::Store>,
    iface: String,
    last_error: Arc<Mutex<String>>,
    stop_pending: bool,
    ipc: IpcServer,
    agent: agent::Agent,
    agent_cache: Vec<Value>,
    agent_seen: HashSet<String>,
    agent_seen_init: bool,
    agent_status: Option<Value>,
    last_status: String,
    last_agent_poll: Instant,
    agent_retry_after: Instant,
    agent_last_error: String,
}

impl Offline {
    fn offline_reason(&self) -> String {
        self.last_error
            .lock()
            .map(|e| e.clone())
            .unwrap_or_else(|_| "unknown".into())
    }

    /// Prefer the DJOneHub agent's telemetry when it is reachable (mobile /
    /// CardDock mode has no AT transport but the agent still knows the radio).
    fn modem_status(&mut self) -> Value {
        if let Ok(v) = self.agent.status() {
            let st = agent::agent_status_json(&v);
            self.last_status = st.to_string();
            self.agent_status = Some(v);
            return st;
        }
        if let Some(v) = &self.agent_status {
            return agent::agent_status_json(v);
        }
        offline_status()
    }

    fn refresh_agent_cache(&mut self) {
        match self.agent.list_sms() {
            Ok(list) => {
                self.agent_cache = list.iter().map(agent::agent_sms_json).collect();
                self.agent_seen = agent::seen_ids(&list);
                self.agent_seen_init = true;
                self.agent_last_error.clear();
            }
            Err(e) => {
                if e != self.agent_last_error {
                    log(&format!("agent sms unavailable: {}", e));
                    self.agent_last_error = e;
                }
            }
        }
    }

    fn sms_list(&mut self, limit: i64, offset: i64) -> Result<Value, String> {
        self.refresh_agent_cache();
        let mut vals = self.agent_cache.clone();
        if let Some(store) = &self.store {
            let want = (limit.max(1) + offset.max(0) + 200).min(4000);
            if let Ok(msgs) = store.list_messages(want, 0) {
                vals.extend(msgs.iter().map(|m| json!(m)));
            }
        }
        vals.sort_by(|a, b| {
            b.get("ts")
                .and_then(|v| v.as_i64())
                .unwrap_or(0)
                .cmp(&a.get("ts").and_then(|v| v.as_i64()).unwrap_or(0))
        });
        let limit = limit.max(1) as usize;
        let offset = offset.max(0) as usize;
        let out: Vec<Value> = vals.into_iter().skip(offset).take(limit).collect();
        Ok(json!({"messages": out}))
    }

    fn sms_send(&mut self, to: &str, text: &str) -> Result<Value, String> {
        if to.trim().is_empty() || text.is_empty() {
            return Err("recipient and message are required".into());
        }
        self.agent.send_sms(to, text)?;
        self.agent_last_error.clear();
        let id = match &self.store {
            Some(store) => store
                .insert_message("out", to, text, now_unix(), "sent")
                .map_err(|e| e.to_string())?,
            None => -1,
        };
        self.ipc.broadcast(
            "sms.sent",
            &json!({"id": id, "address": to, "body": text}),
        );
        Ok(json!({"id": id, "parts": 1}))
    }

    fn sms_delete_thread(&mut self, address: &str) -> Result<Value, String> {
        let ids: Vec<String> = self
            .agent_cache
            .iter()
            .filter(|v| v.get("address").and_then(|x| x.as_str()) == Some(address))
            .filter_map(|v| v.get("delivery_id").and_then(|x| x.as_str()).map(|s| s.to_string()))
            .collect();
        let mut agent_err = None;
        if !ids.is_empty() {
            if let Err(e) = self.agent.ack(&ids) {
                agent_err = Some(e);
            }
        }
        let deleted = match &self.store {
            Some(store) => store.delete_messages_by_address(address).unwrap_or(0),
            None => 0,
        };
        self.agent_cache
            .retain(|v| v.get("address").and_then(|x| x.as_str()) != Some(address));
        if let Some(e) = agent_err {
            return Err(format!("agent ack failed: {}", e));
        }
        Ok(json!({"deleted": deleted}))
    }

    fn poll_agent(&mut self) {
        let now = Instant::now();
        if now < self.agent_retry_after || now.duration_since(self.last_agent_poll) < Duration::from_secs(5)
        {
            return;
        }
        self.last_agent_poll = now;

        let prev_seen = self.agent_seen.clone();
        let seen_init = self.agent_seen_init;
        match self.agent.list_sms() {
            Ok(list) => {
                let mut fresh = Vec::new();
                for s in &list {
                    if !prev_seen.contains(&s.delivery_id) {
                        fresh.push(s.clone());
                    }
                }
                self.agent_seen = agent::seen_ids(&list);
                self.agent_seen_init = true;
                self.agent_cache = list.iter().map(agent::agent_sms_json).collect();
                self.agent_last_error.clear();
                if seen_init {
                    for s in fresh {
                        self.ipc.broadcast(
                            "sms.received",
                            &json!({"address": s.sender, "body": s.content}),
                        );
                    }
                }
            }
            Err(e) => {
                if e != self.agent_last_error {
                    log(&format!("agent poll failed: {}", e));
                    self.agent_last_error = e;
                }
                self.agent_retry_after = now + Duration::from_secs(15);
                return;
            }
        }

        if let Ok(v) = self.agent.status() {
            let st = agent::agent_status_json(&v);
            let s = st.to_string();
            if s != self.last_status {
                self.last_status = s;
                self.agent_status = Some(v);
                self.ipc.broadcast("status", &st);
            }
        }
    }

    fn handle_job(&mut self, job: Job) {
        let s = |params: &Value, key: &str, default: i64| {
            params.get(key).and_then(|v| v.as_i64()).unwrap_or(default)
        };
        let text = |params: &Value, key: &str| {
            params
                .get(key)
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string()
        };
        let result = match job.method.as_str() {
            "ping" => Ok(json!({"pong": true})),
            "status" => Ok(self.modem_status()),
            "net.info" => Ok(net_info_offline(&self.iface)),
            "call.state" => Ok(json!({"phase": "idle"})),
            "call.list" => {
                let limit = s(&job.params, "limit", 50);
                let offset = s(&job.params, "offset", 0);
                match self.store.as_ref() {
                    Some(store) => match store.list_calls(limit, offset) {
                        Ok(calls) => Ok(json!({"calls": serde_json::to_value(calls).unwrap()})),
                        Err(e) => Err(e.to_string()),
                    },
                    None => Err("store unavailable".into()),
                }
            }
            "sms.list" => {
                let limit = s(&job.params, "limit", 50);
                let offset = s(&job.params, "offset", 0);
                self.sms_list(limit, offset)
            }
            "sms.send" => {
                let to = text(&job.params, "to");
                let body = text(&job.params, "text");
                self.sms_send(&to, &body)
            }
            "sms.delete_address" => {
                let address = text(&job.params, "address");
                self.sms_delete_thread(&address)
            }
            "sms.delete" => {
                let id = s(&job.params, "id", -1);
                match self.store.as_ref() {
                    Some(store) => store
                        .delete_message(id)
                        .map(|deleted| json!({"deleted": deleted}))
                        .map_err(|e| e.to_string()),
                    None => Err("store unavailable".into()),
                }
            }
            "sms.sweep" => {
                let _ = self.agent.refresh();
                self.refresh_agent_cache();
                Ok(json!({"swept": true}))
            }
            "voice.status" => Ok(json!({
                "drivers_loaded": false,
                "audio_active": false,
                "in_call": false,
            })),
            "debug.diag" => Ok(offline_diag()),
            "daemon.stop" => {
                self.stop_pending = true;
                Ok(json!({"stopping": true}))
            }
            other => Err(format!("modem offline: {} ({})", other, self.offline_reason())),
        };
        let _ = job.reply.send(result);
    }
}

enum Engine {
    Offline(Offline),
    Online(Daemon),
}

fn acquire_instance_lock(dir: &std::path::Path) -> Result<std::fs::File, String> {
    let path = dir.join("daemon.lock");
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let fallback = std::path::PathBuf::from("/tmp/zero-cellular-daemon.lock");
    let path = if std::fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .open(&path)
        .is_ok()
    {
        path
    } else {
        fallback
    };
    let file = std::fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .open(&path)
        .map_err(|e| format!("open lock {}: {}", path.display(), e))?;
    let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if rc == 0 {
        Ok(file)
    } else {
        Err(format!(
            "another daemon holds {}: {}",
            path.display(),
            std::io::Error::last_os_error()
        ))
    }
}

fn start_connector(ev_tx: Sender<Ev>, preferred: String, last_error: Arc<Mutex<String>>) {
    std::thread::Builder::new()
        .name("modem-connector".into())
        .spawn(move || loop {
            let transport = AutoTransport::new(Some(preferred.clone()));
            match At::open(Box::new(transport)) {
                Ok((at, urc_rx)) => {
                    log(&format!("AT online via {}", at.describe()));
                    // Configure the fresh AT session while the offline
                    // engine keeps serving IPC; non-fatal on failure.
                    init_module(&at, false);
                    if at.is_dead() {
                        log("module accepted ATI but did not complete init; retrying");
                        std::thread::sleep(Duration::from_secs(3));
                        continue;
                    }
                    if ev_tx.send(Ev::ModemUp { at, urc_rx }).is_err() {
                        return;
                    }
                    return;
                }
                Err(e) => {
                    if let Ok(mut last) = last_error.lock() {
                        *last = e.clone();
                    }
                    log(&format!("modem connect failed: {}", e));
                    std::thread::sleep(Duration::from_secs(3));
                }
            }
        })
        .ok();
}

fn start_urc_forwarder(urc_rx: Receiver<Urc>, ev_tx: Sender<Ev>) {
    std::thread::Builder::new()
        .name("urc-forward".into())
        .spawn(move || {
            while let Ok(u) = urc_rx.recv() {
                if ev_tx.send(Ev::Urc(u)).is_err() {
                    break;
                }
            }
        })
        .ok();
}

fn probe_main() {
    println!("== Zero Cellular probe (read-only) ==");
    println!("-- USB --");
    print!("{}", usb::probe_report());
    println!("-- tty --");
    print!("{}", usb::tty_report());
    println!("-- AT --");
    match At::open(Box::new(AutoTransport::new(Some("/dev/cell-at".into())))) {
        Ok((at, _urc)) => {
            println!("transport: {}", at.describe());
            for cmd in [
                "ATI",
                "AT+QGMR",
                "AT+QCFG=\"USBCFG\"?",
                "AT+QCFG=\"usbnet\"",
                "AT+QADBKEY?",
                "AT+CPIN?",
            ] {
                match at.cmd(cmd, Duration::from_secs(4)) {
                    Ok(lines) => println!("{} -> {:?}", cmd, lines),
                    Err(e) => println!("{} -> ERR {}", cmd, e),
                }
            }
        }
        Err(e) => println!("AT unavailable: {}", e),
    }
    println!("-- adb --");
    match run_output("adb", &["devices"], Duration::from_secs(5)) {
        Some(o) => println!("{}", String::from_utf8_lossy(&o.stdout).trim()),
        None => println!("adb not available or timed out"),
    }
    println!("-- alsa --");
    match std::fs::read_to_string("/proc/asound/cards") {
        Ok(s) => print!("{}", s),
        Err(e) => println!("{}", e),
    }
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
    if args.iter().any(|a| a == "--probe") {
        probe_main();
        return;
    }
    if args.iter().any(|a| a == "--agent-probe") {
        let a = agent::Agent::new(17575, 7575);
        print!("{}", agent::probe_text(&a));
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

    let _instance_lock = match acquire_instance_lock(std::path::Path::new(STATE_DIR)) {
        Ok(f) => f,
        Err(e) => {
            log(&format!("daemon not started: {}", e));
            std::process::exit(0);
        }
    };

    let store = match store::Store::open(&db) {
        Ok(s) => Some(s),
        Err(e) => {
            log(&format!("open store {} failed: {}", db, e));
            std::process::exit(1);
        }
    };

    let (job_tx, job_rx) = channel::<Job>();
    let ipc = match IpcServer::start(&sock, job_tx) {
        Ok(s) => s,
        Err(e) => {
            log(&format!("ipc start failed on {}: {}", sock, e));
            std::process::exit(1);
        }
    };
    log(&format!("ipc listening on {}", sock));

    // Best-effort user-session tweak; never blocks daemon startup.
    std::thread::spawn(|| ensure_user_wireplumber_rule());
    ensure_ringtone();

    let (ev_tx, ev_rx) = channel::<Ev>();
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

    let last_error = Arc::new(Mutex::new("not connected yet".to_string()));
    start_connector(ev_tx.clone(), device.clone(), Arc::clone(&last_error));

    let mut engine = Engine::Offline(Offline {
        store,
        iface: iface.clone(),
        last_error,
        stop_pending: false,
        ipc: ipc.clone(),
        agent: agent::Agent::new(17575, 7575),
        agent_cache: Vec::new(),
        agent_seen: HashSet::new(),
        agent_seen_init: false,
        agent_status: None,
        last_status: String::new(),
        last_agent_poll: Instant::now() - Duration::from_secs(10),
        agent_retry_after: Instant::now(),
        agent_last_error: String::new(),
    });
    log("daemon ready (waiting for modem)");

    while let Ok(ev) = ev_rx.recv() {
        match &mut engine {
            Engine::Offline(off) => match ev {
                Ev::Job(job) => {
                    off.handle_job(job);
                    if off.stop_pending {
                        log("daemon stop requested — exiting cleanly");
                        let _ = std::fs::remove_file(&sock);
                        std::thread::sleep(Duration::from_millis(120));
                        std::process::exit(0);
                    }
                }
                Ev::ModemUp { at, urc_rx } => {
                    let Some(store) = off.store.take() else {
                        log("store already taken; ignoring ModemUp");
                        continue;
                    };
                    start_urc_forwarder(urc_rx, ev_tx.clone());
                    let mut daemon = Daemon {
                        at,
                        store,
                        ipc: Some(ipc.clone()),
                        iface: iface.clone(),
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
                    log("module online");
                    engine = Engine::Online(daemon);
                }
                Ev::Tick => {}
                Ev::TickFast => off.poll_agent(),
                Ev::Urc(_) => {}
            },
            Engine::Online(daemon) => match ev {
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
                        daemon.reboot_pending = false;
                        log("modem reset requested — resetting module and reconnecting");
                        daemon.stop_ring();
                        daemon.stop_audio();
                        std::thread::sleep(Duration::from_millis(300));
                        // CFUN may reset without replying; do not wait for OK.
                        let _ = daemon.at.cmd("AT+CFUN=1,1", Duration::from_secs(3));
                        daemon.at.mark_dead();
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
                Ev::ModemUp { .. } => {}
            },
        }
    }
}

fn arg_value(args: &[String], name: &str) -> Option<String> {
    args.windows(2)
        .find(|w| w[0] == name)
        .map(|w| w[1].clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(s: &str) -> Vec<String> {
        s.lines().map(|l| l.to_string()).collect()
    }

    #[test]
    fn usb_profile_hex_and_decimal_roundtrip() {
        let expected = UsbProfile {
            vid: 0x2c7c,
            pid: 0x0125,
            flags: [1, 1, 1, 1, 1, 1, 1],
        };
        let hex = lines("+QCFG: \"usbcfg\",0x2C7C,0x0125,1,1,1,1,1,1,1");
        assert_eq!(parse_usb_profile(&hex).unwrap(), expected);
        assert_eq!(
            format_usb_profile(&expected),
            "AT+QCFG=\"USBCFG\",0x2C7C,0x0125,1,1,1,1,1,1,1"
        );
        let dec = lines("+QCFG: \"usbcfg\",11388,293,1,1,1,1,1,1,1");
        assert_eq!(parse_usb_profile(&dec).unwrap(), expected);
    }

    #[test]
    fn usb_profile_rejects_unknown_flags() {
        let bad = lines("+QCFG: \"usbcfg\",0x2C7C,0x0125,1,1,2,1,1,1,1");
        assert!(parse_usb_profile(&bad).is_err());
        let short = lines("+QCFG: \"usbcfg\",0x2C7C,0x0125,1,1,1");
        assert!(parse_usb_profile(&short).is_err());
    }

    #[test]
    fn usbnet_parse() {
        assert_eq!(parse_usbnet(&lines("+QCFG: \"usbnet\",1\r\nOK")).unwrap(), 1);
        assert!(parse_usbnet(&lines("+QCFG: \"usbnet\",9")).is_err());
    }

    #[test]
    fn voice_call_blocks_usb_change_but_data_session_does_not() {
        assert!(active_voice_session(&lines("+CLCC: 1,0,0,0,0,\"10086\",145")).is_some());
        assert!(active_voice_session(&lines("+CLCC: 1,1,4,1,0,\"10086\",145")).is_none());
        assert!(active_voice_session(&lines("OK")).is_none());
    }

    #[test]
    fn qcfg_value_extracts_ims_and_volte() {
        assert_eq!(qcfg_value(&lines("+QCFG: \"ims\",1,1"), "ims"), Some(1));
        assert_eq!(
            qcfg_value(&lines("+QCFG: \"volte_disable\",0"), "volte_disable"),
            Some(0)
        );
        assert_eq!(qcfg_value(&lines("OK"), "ims"), None);
    }

    #[test]
    fn offline_status_keeps_ui_field_set() {
        let st = offline_status();
        for key in [
            "registered", "operator", "tech", "band", "csq", "rsrp", "rsrq", "sinr",
        ] {
            assert!(st.get(key).is_some(), "missing {}", key);
        }
    }
}
