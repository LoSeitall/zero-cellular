//! DJOneHub agent backend.
//!
//! Some QDC507 builds (CardDock / mac-control) expose no USB serial AT
//! interface; the DJOneHub agent still runs on the module and serves a small
//! HTTP API.  The CardputerZero can reach it through an ADB port forward:
//!
//!   adb forward tcp:17575 tcp:7575
//!
//! Only the SMS/status subset used by the UI is implemented.  No new crates:
//! a tiny HTTP/1.1 client over TcpStream (localhost only, no TLS).

use serde_json::{json, Value};
use std::collections::HashSet;
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
const READ_TIMEOUT: Duration = Duration::from_secs(6);

#[derive(Clone, Debug)]
pub struct AgentSms {
    pub sender: String,
    pub content: String,
    pub timestamp: String,
    pub delivery_id: String,
    pub ts: i64,
}

pub struct Agent {
    host: String,
    local_port: u16,
    remote_port: u16,
}

impl Agent {
    pub fn new(local_port: u16, remote_port: u16) -> Agent {
        Agent {
            host: "127.0.0.1".into(),
            local_port,
            remote_port,
        }
    }

    pub fn local_port(&self) -> u16 {
        self.local_port
    }

    fn address(&self) -> Result<std::net::SocketAddr, String> {
        (self.host.as_str(), self.local_port)
            .to_socket_addrs()
            .map_err(|e| format!("resolve agent: {}", e))?
            .next()
            .ok_or_else(|| "agent address unavailable".to_string())
    }

    fn raw(&self, method: &str, path: &str, body: Option<&str>) -> Result<(u16, Vec<u8>), String> {
        let addr = self.address()?;
        let mut stream = TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT)
            .map_err(|e| format!("connect {}:{}: {}", self.host, self.local_port, e))?;
        let _ = stream.set_read_timeout(Some(READ_TIMEOUT));
        let _ = stream.set_write_timeout(Some(READ_TIMEOUT));

        let mut req = format!(
            "{} {} HTTP/1.1\r\nHost: {}:{}\r\nConnection: close\r\n",
            method, path, self.host, self.local_port
        );
        if let Some(b) = body {
            req.push_str("Content-Type: application/json\r\n");
            req.push_str(&format!("Content-Length: {}\r\n", b.as_bytes().len()));
        }
        req.push_str("\r\n");
        if let Some(b) = body {
            req.push_str(b);
        }
        stream
            .write_all(req.as_bytes())
            .map_err(|e| format!("write agent request: {}", e))?;

        let mut data = Vec::new();
        let mut buf = [0u8; 4096];
        loop {
            match stream.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => data.extend_from_slice(&buf[..n]),
                Err(e)
                    if e.kind() == std::io::ErrorKind::WouldBlock
                        || e.kind() == std::io::ErrorKind::TimedOut =>
                {
                    break;
                }
                Err(e) => return Err(format!("read agent response: {}", e)),
            }
        }
        parse_http(&data)
    }

    fn json(&self, method: &str, path: &str, body: Option<&Value>) -> Result<Value, String> {
        self.ensure()?;
        let body_text = body.map(|v| v.to_string());
        let (status, data) = self.raw(method, path, body_text.as_deref())?;
        if status != 200 {
            let text = String::from_utf8_lossy(&data);
            return Err(format!("agent {} {}: {} {}", method, path, status, text.trim()));
        }
        if data.is_empty() {
            return Ok(Value::Null);
        }
        serde_json::from_slice(&data)
            .map_err(|e| format!("agent {} {} bad json: {}", method, path, e))
    }

    /// Ensure a reachable backend, adding the ADB forward when needed.
    pub fn ensure(&self) -> Result<(), String> {
        if self.health_raw().is_ok() {
            return Ok(());
        }
        let local = format!("tcp:{}", self.local_port);
        let remote = format!("tcp:{}", self.remote_port);
        let out = crate::run_output(
            "adb",
            &["forward", local.as_str(), remote.as_str()],
            Duration::from_secs(5),
        );
        match out {
            Some(o) if o.status.success() => {}
            Some(o) => {
                let err = String::from_utf8_lossy(&o.stderr).trim().to_string();
                return Err(format!(
                    "adb forward {} -> {} failed: {}",
                    local,
                    remote,
                    if err.is_empty() { "unknown error" } else { &err }
                ));
            }
            None => {
                return Err(
                    "adb forward timed out or adb is not installed (install the Debian adb package)"
                        .into(),
                )
            }
        }
        std::thread::sleep(Duration::from_millis(250));
        self.health_raw()
            .map(|_| ())
            .map_err(|e| format!("agent not reachable after adb forward: {}", e))
    }

    fn health_raw(&self) -> Result<Value, String> {
        let (status, data) = self.raw("GET", "/api/health", None)?;
        if status != 200 {
            return Err(format!("health HTTP {}", status));
        }
        let v: Value = serde_json::from_slice(&data).map_err(|e| e.to_string())?;
        if v.get("ok").and_then(|x| x.as_bool()) == Some(true) {
            Ok(v)
        } else {
            Err("health ok=false".into())
        }
    }

    pub fn health(&self) -> Result<Value, String> {
        self.ensure()?;
        self.health_raw()
    }

    pub fn status(&self) -> Result<Value, String> {
        self.json("GET", "/api/status", None)
    }

    pub fn list_sms(&self) -> Result<Vec<AgentSms>, String> {
        let v = self.json("GET", "/api/sms", None)?;
        let arr = v
            .as_array()
            .ok_or_else(|| "agent /api/sms did not return an array".to_string())?;
        let mut out = Vec::with_capacity(arr.len());
        for (i, item) in arr.iter().enumerate() {
            let sender = item
                .get("sender")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string();
            let content = item
                .get("content")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string();
            let timestamp = item
                .get("timestamp")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string();
            let delivery_id = item
                .get("delivery_id")
                .and_then(|x| x.as_str())
                .map(|s| s.to_string())
                .unwrap_or_else(|| format!("idx-{}", i));
            let ts = parse_rfc3339(&timestamp).unwrap_or_else(now_unix);
            out.push(AgentSms {
                sender,
                content,
                timestamp,
                delivery_id,
                ts,
            });
        }
        Ok(out)
    }

    pub fn send_sms(&self, phone: &str, content: &str) -> Result<Value, String> {
        // The agent's SMS composer uses `phone` + `content`; fall back to
        // `number` + `message` if an older build rejects the first shape.
        let body = json!({"phone": phone, "content": content});
        match self.json("POST", "/api/sms/send", Some(&body)) {
            Ok(v) => Ok(v),
            Err(e) if e.contains(" 400 ") => {
                let alt = json!({"number": phone, "message": content});
                self.json("POST", "/api/sms/send", Some(&alt))
            }
            Err(e) => Err(e),
        }
    }

    pub fn refresh(&self) -> Result<Value, String> {
        self.json("POST", "/api/sms/refresh", Some(&json!({})))
    }

    pub fn ack(&self, ids: &[String]) -> Result<Value, String> {
        self.json("POST", "/api/sms/ack", Some(&json!({"ids": ids})))
    }

    #[allow(dead_code)]
    pub fn clear_module(&self) -> Result<Value, String> {
        self.json("POST", "/api/sms/clear-module", Some(&json!({})))
    }
}

fn parse_http(data: &[u8]) -> Result<(u16, Vec<u8>), String> {
    let sep = data
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| "agent response missing headers".to_string())?;
    let head = String::from_utf8_lossy(&data[..sep]);
    let mut lines = head.split("\r\n");
    let status_line = lines.next().unwrap_or("");
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| format!("bad HTTP status line: {}", status_line))?;
    let mut chunked = false;
    let mut content_length: Option<usize> = None;
    for line in lines {
        let Some((k, v)) = line.split_once(':') else {
            continue;
        };
        let key = k.trim().to_ascii_lowercase();
        let val = v.trim();
        if key == "transfer-encoding" && val.eq_ignore_ascii_case("chunked") {
            chunked = true;
        } else if key == "content-length" {
            content_length = val.parse().ok();
        }
    }
    let body = &data[sep + 4..];
    let body = if chunked {
        dechunk(body)?
    } else if let Some(n) = content_length {
        body[..n.min(body.len())].to_vec()
    } else {
        body.to_vec()
    };
    Ok((status, body))
}

fn dechunk(data: &[u8]) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    loop {
        let line_end = data[pos..]
            .windows(2)
            .position(|w| w == b"\r\n")
            .ok_or_else(|| "chunked response truncated (size line)".to_string())?
            + pos;
        let line = String::from_utf8_lossy(&data[pos..line_end]);
        let size_text = line.split(';').next().unwrap_or("").trim();
        let size = usize::from_str_radix(size_text, 16)
            .map_err(|_| format!("bad chunk size: {}", size_text))?;
        pos = line_end + 2;
        if size == 0 {
            break;
        }
        if pos + size > data.len() {
            return Err("chunked response truncated (body)".into());
        }
        out.extend_from_slice(&data[pos..pos + size]);
        pos += size;
        if data.get(pos..pos + 2) == Some(b"\r\n") {
            pos += 2;
        }
    }
    Ok(out)
}

pub fn stable_id(key: &str) -> i64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in key.as_bytes() {
        h ^= *b as u64;
        h = h.wrapping_mul(0x100_0000_01b3);
    }
    let v = h & 0x7fff_ffff_ffff_ffff;
    if v == 0 {
        -1
    } else {
        -(v as i64)
    }
}

pub fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

/// Parse the agent's RFC3339 timestamp (`2025-01-09T13:10:58+08:00`).
pub fn parse_rfc3339(s: &str) -> Option<i64> {
    let s = s.trim();
    if s.len() < 19 {
        return None;
    }
    let bytes = s.as_bytes();
    let num = |r: std::ops::Range<usize>| -> Option<i64> {
        std::str::from_utf8(&bytes[r]).ok()?.parse::<i64>().ok()
    };
    let year = num(0..4)?;
    let month = num(5..7)?;
    let day = num(8..10)?;
    let hour = num(11..13)?;
    let minute = num(14..16)?;
    let second = num(17..19)?;
    let mut offset = 0i64;
    if s.len() > 19 {
        let rest = &s[19..];
        if let Some(stripped) = rest.strip_prefix('Z') {
            let _ = stripped;
        } else if rest.len() >= 6 && (rest.starts_with('+') || rest.starts_with('-')) {
            let sign = if rest.starts_with('-') { -1 } else { 1 };
            let h = rest[1..3].parse::<i64>().ok()?;
            let m = rest[4..6].parse::<i64>().ok()?;
            offset = sign * (h * 3600 + m * 60);
        } else if rest.len() >= 3 && (rest.starts_with('+') || rest.starts_with('-')) {
            let sign = if rest.starts_with('-') { -1 } else { 1 };
            let h = rest[1..3].parse::<i64>().ok()?;
            offset = sign * h * 3600;
        }
    }
    let days = days_from_civil(year, month, day);
    Some(days * 86400 + hour * 3600 + minute * 60 + second - offset)
}

pub fn agent_status_json(v: &Value) -> Value {
    let reg_text = v
        .get("reg_status_text")
        .and_then(|x| x.as_str())
        .unwrap_or("");
    let operator = v.get("operator").cloned().unwrap_or(Value::Null);
    let registered = reg_text.contains("注册")
        || operator
            .as_str()
            .map(|s| !s.is_empty())
            .unwrap_or(false);
    json!({
        "registered": registered,
        "operator": operator,
        "tech": v.get("network_mode").cloned().unwrap_or(Value::Null),
        "band": v.get("radio_band").cloned().unwrap_or(Value::Null),
        "csq": Value::Null,
        "rsrp": v.get("signal_dbm").cloned().unwrap_or(Value::Null),
        "rsrq": Value::Null,
        "sinr": Value::Null,
    })
}

pub fn agent_sms_json(s: &AgentSms) -> Value {
    json!({
        "id": stable_id(&s.delivery_id),
        "direction": "in",
        "address": s.sender,
        "body": s.content,
        "ts": s.ts,
        "status": "received",
        "delivery_id": s.delivery_id,
    })
}

pub fn seen_ids(list: &[AgentSms]) -> HashSet<String> {
    list.iter().map(|s| s.delivery_id.clone()).collect()
}

/// Read-only probe used by `--agent-probe` / tests.
pub fn probe_text(a: &Agent) -> String {
    let mut out = String::new();
    match a.ensure() {
        Ok(()) => out.push_str(&format!("agent: reachable on 127.0.0.1:{}\n", a.local_port())),
        Err(e) => {
            out.push_str(&format!("agent: unavailable: {}\n", e));
            return out;
        }
    }
    match a.health() {
        Ok(v) => out.push_str(&format!("health: {}\n", v)),
        Err(e) => out.push_str(&format!("health: ERR {}\n", e)),
    }
    match a.status() {
        Ok(v) => out.push_str(&format!("status: {}\n", v)),
        Err(e) => out.push_str(&format!("status: ERR {}\n", e)),
    }
    match a.list_sms() {
        Ok(list) => {
            out.push_str(&format!("sms: {} messages\n", list.len()));
            if let Some(first) = list.first() {
                out.push_str(&format!(
                    "first: {} | {} | {}\n",
                    first.sender, first.timestamp, first.content.chars().take(40).collect::<String>()
                ));
            }
            if let Some(last) = list.last() {
                out.push_str(&format!(
                    "last:  {} | {} | {}\n",
                    last.sender, last.timestamp, last.content.chars().take(40).collect::<String>()
                ));
            }
        }
        Err(e) => out.push_str(&format!("sms: ERR {}\n", e)),
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dechunks_go_response() {
        let raw = b"5\r\nhello\r\n6\r\n world\r\n0\r\n\r\n";
        assert_eq!(dechunk(raw).unwrap(), b"hello world");
    }

    #[test]
    fn parses_chunked_http() {
        let raw = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n0\r\n\r\n";
        let (status, body) = parse_http(raw).unwrap();
        assert_eq!(status, 200);
        assert_eq!(body, b"hello");
    }

    #[test]
    fn parses_content_length_http() {
        let raw = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok";
        let (status, body) = parse_http(raw).unwrap();
        assert_eq!(status, 200);
        assert_eq!(body, b"ok");
    }

    #[test]
    fn parses_rfc3339() {
        assert_eq!(parse_rfc3339("2025-01-09T13:10:58+08:00"), Some(1736399458));
        assert_eq!(parse_rfc3339("2025-01-09T05:10:58Z"), Some(1736399458));
        assert_eq!(parse_rfc3339("bad"), None);
    }

    #[test]
    fn stable_ids_are_negative_and_stable() {
        let a = stable_id("ME-17-26d2f5b539b7a2cb");
        assert!(a < 0);
        assert_eq!(a, stable_id("ME-17-26d2f5b539b7a2cb"));
        assert_ne!(a, stable_id("ME-18-5745834c0b2852b9"));
    }
}