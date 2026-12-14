//! AT command engine for the QDC507 AT port.
//!
//! The transport is pluggable: a kernel tty (`/dev/cell-at`, ttyUSB) or the
//! raw vendor-specific USB bulk interface selected in [`crate::usb`].  The
//! command layer below is transport-agnostic and keeps the field-tested
//! behaviour of the original tty implementation:
//!
//! * one reader thread classifies final results, information responses,
//!   the CMGS "> " prompt and URCs;
//! * commands are strictly serialized (the modem requires one writer);
//! * a dead port is reopened on the next command (60 s window, enough for
//!   a `AT+CFUN=1,1` reset / USB re-enumeration).

use crate::usb;
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::io::AsRawFd;
use std::path::Path;
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Result of one transport read.  USB timeouts (`ETIMEDOUT`) are `NoData`,
/// not EOF: treating them as death makes an idle modem reconnect forever.
#[derive(Debug)]
pub enum ReadError {
    NoData,
    Dead,
    Stall,
    Other(std::io::Error),
}

pub trait AtPort: Send {
    fn write_all(&mut self, data: &[u8]) -> std::io::Result<()>;
    fn read(&mut self, buf: &mut [u8]) -> Result<usize, ReadError>;
    fn try_clone(&self) -> std::io::Result<Box<dyn AtPort>>;
}

pub trait AtTransport: Send + Sync {
    /// Open a port and return it with a human-readable description.
    fn open(&self) -> Result<(Box<dyn AtPort>, String), String>;
    fn describe(&self) -> String;
}

#[derive(Debug, Clone)]
pub enum Urc {
    Cmti { storage: String, index: u32 },
    Ring,
    Clip { number: String },
    CallEnded { reason: String },
    Other(String),
}

#[derive(Debug)]
pub enum AtError {
    Io(std::io::Error),
    Timeout,
    ModemError(String),
    Closed,
    Transport(String),
}

impl std::fmt::Display for AtError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AtError::Io(e) => write!(f, "io: {}", e),
            AtError::Timeout => write!(f, "timeout"),
            AtError::ModemError(s) => write!(f, "modem: {}", s),
            AtError::Closed => write!(f, "closed"),
            AtError::Transport(s) => write!(f, "transport: {}", s),
        }
    }
}
impl std::error::Error for AtError {}

pub type CmdResult = Result<Vec<String>, AtError>;

enum Slot {
    Idle,
    Waiting {
        lines: Vec<String>,
        reply: Sender<CmdResult>,
        want_prompt: bool,
        prompt_reply: Option<Sender<()>>,
        prompt_seen: bool,
    },
}

struct Shared {
    slot: Mutex<Slot>,
    urc_tx: Sender<Urc>,
    dead: AtomicBool,
    generation: AtomicU64,
    timeouts: AtomicU64,
    stop: AtomicBool,
}

const URC_PREFIXES: &[&str] = &[
    "+CMTI:", "+CMT:", "RING", "+CLIP:", "+CRING:", "+QIND:", "NO CARRIER", "BUSY", "NO ANSWER",
    "NO DIALTONE", "+QINDCALL:",
];

const QUERYABLE_PREFIXES: &[&str] = &["+CREG:", "+CEREG:", "+CGREG:"];

fn is_urc(line: &str) -> bool {
    URC_PREFIXES.iter().any(|p| line.starts_with(p))
}

fn is_queryable(line: &str) -> bool {
    QUERYABLE_PREFIXES.iter().any(|p| line.starts_with(p))
}

fn final_result(line: &str) -> Option<Result<(), String>> {
    if line == "OK" {
        Some(Ok(()))
    } else if line == "ERROR" || line.starts_with("+CME ERROR") || line.starts_with("+CMS ERROR") {
        Some(Err(line.to_string()))
    } else {
        None
    }
}

fn classify_urc(line: &str) -> Urc {
    if line == "RING" {
        return Urc::Ring;
    }
    if let Some(rest) = line.strip_prefix("+CLIP:") {
        if let Some(start) = rest.find('"') {
            if let Some(end) = rest[start + 1..].find('"') {
                return Urc::Clip {
                    number: rest[start + 1..start + 1 + end].to_string(),
                };
            }
        }
        return Urc::Clip { number: String::new() };
    }
    match line {
        "NO CARRIER" | "BUSY" | "NO ANSWER" | "NO DIALTONE" => {
            return Urc::CallEnded { reason: line.to_string() };
        }
        _ => {}
    }
    if let Some(rest) = line.strip_prefix("+CMTI:") {
        let parts: Vec<&str> = rest.split(',').collect();
        if parts.len() == 2 {
            let storage = parts[0].trim().trim_matches('"').to_string();
            if let Ok(index) = parts[1].trim().parse::<u32>() {
                return Urc::Cmti { storage, index };
            }
        }
    }
    Urc::Other(line.to_string())
}

fn fail_waiting(shared: &Shared) {
    let mut slot = shared.slot.lock().unwrap();
    if let Slot::Waiting { reply, .. } = std::mem::replace(&mut *slot, Slot::Idle) {
        let _ = reply.send(Err(AtError::Closed));
    }
}

fn reader_loop(mut rx: Box<dyn AtPort>, shared: Arc<Shared>, gen: u64) {
    let mut buf: Vec<u8> = Vec::with_capacity(4096);
    let mut chunk = [0u8; 1024];
    let mut read_errors: u32 = 0;
    loop {
        if shared.stop.load(Ordering::SeqCst) || shared.generation.load(Ordering::SeqCst) != gen {
            return;
        }
        match rx.read(&mut chunk) {
            Ok(0) => {
                if shared.generation.load(Ordering::SeqCst) == gen {
                    shared.dead.store(true, Ordering::SeqCst);
                    fail_waiting(&shared);
                }
                return;
            }
            Ok(n) => {
                read_errors = 0;
                buf.extend_from_slice(&chunk[..n]);
                loop {
                    if buf.ends_with(b"> ") {
                        let mut slot = shared.slot.lock().unwrap();
                        if let Slot::Waiting {
                            want_prompt,
                            prompt_reply,
                            prompt_seen,
                            ..
                        } = &mut *slot
                        {
                            if *want_prompt && !*prompt_seen {
                                *prompt_seen = true;
                                if let Some(tx) = prompt_reply.take() {
                                    let _ = tx.send(());
                                }
                            }
                        }
                        buf.clear();
                        break;
                    }
                    let nl = match buf.iter().position(|&b| b == b'\n') {
                        Some(p) => p,
                        None => break,
                    };
                    let raw: Vec<u8> = buf.drain(..=nl).collect();
                    let line = String::from_utf8_lossy(&raw)
                        .trim_matches(|c| c == '\r' || c == '\n' || c == ' ')
                        .to_string();
                    if line.is_empty() {
                        continue;
                    }
                    if is_urc(&line) {
                        let _ = shared.urc_tx.send(classify_urc(&line));
                        continue;
                    }
                    if is_queryable(&line) {
                        let mut slot = shared.slot.lock().unwrap();
                        if let Slot::Waiting { lines, .. } = &mut *slot {
                            lines.push(line);
                        } else {
                            drop(slot);
                            let _ = shared.urc_tx.send(classify_urc(&line));
                        }
                        continue;
                    }
                    if let Some(res) = final_result(&line) {
                        let mut slot = shared.slot.lock().unwrap();
                        if let Slot::Waiting { lines, reply, .. } =
                            std::mem::replace(&mut *slot, Slot::Idle)
                        {
                            let out = match res {
                                Ok(()) => Ok(lines),
                                Err(e) => Err(AtError::ModemError(e)),
                            };
                            drop(slot);
                            let _ = reply.send(out);
                        }
                        continue;
                    }
                    let mut slot = shared.slot.lock().unwrap();
                    if let Slot::Waiting { lines, .. } = &mut *slot {
                        lines.push(line);
                    }
                }
            }
            Err(ReadError::NoData) | Err(ReadError::Stall) => {
                // Healthy but silent (or a recovered USB stall): do not
                // count this as a read error.
                read_errors = 0;
            }
            Err(ReadError::Dead) => {
                if shared.generation.load(Ordering::SeqCst) == gen {
                    shared.dead.store(true, Ordering::SeqCst);
                    fail_waiting(&shared);
                }
                return;
            }
            Err(ReadError::Other(e)) => {
                read_errors += 1;
                if read_errors >= 20 {
                    if shared.generation.load(Ordering::SeqCst) == gen {
                        shared.dead.store(true, Ordering::SeqCst);
                        fail_waiting(&shared);
                    }
                    return;
                }
                eprintln!("[celld] AT read error: {}", e);
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    }
}

fn configure_tty(file: &File) {
    unsafe {
        let fd = file.as_raw_fd();
        let mut tio: libc::termios = std::mem::zeroed();
        if libc::tcgetattr(fd, &mut tio) != 0 {
            return;
        }
        tio.c_iflag = 0;
        tio.c_oflag = 0;
        tio.c_lflag = 0;
        tio.c_cflag = libc::B115200 | libc::CS8 | libc::CREAD | libc::CLOCAL;
        tio.c_cc[libc::VMIN] = 1;
        tio.c_cc[libc::VTIME] = 0;
        let _ = libc::tcsetattr(fd, libc::TCSANOW, &tio);
        let flags = libc::fcntl(fd, libc::F_GETFL);
        if flags >= 0 {
            libc::fcntl(fd, libc::F_SETFL, flags & !libc::O_NONBLOCK);
        }
    }
}

pub struct TtyPort {
    file: File,
}

impl TtyPort {
    fn open(path: &str) -> std::io::Result<TtyPort> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NOCTTY | libc::O_NONBLOCK)
            .open(path)?;
        configure_tty(&file);
        Ok(TtyPort { file })
    }
}

impl AtPort for TtyPort {
    fn write_all(&mut self, data: &[u8]) -> std::io::Result<()> {
        self.file.write_all(data)?;
        self.file.flush()
    }

    fn read(&mut self, buf: &mut [u8]) -> Result<usize, ReadError> {
        // poll() before the blocking VMIN=1 read so the reader thread can
        // notice At::drop / a generation change even on an idle tty.
        let mut pfd = libc::pollfd {
            fd: self.file.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let rc = unsafe { libc::poll(&mut pfd, 1, 500) };
        if rc == 0 {
            return Err(ReadError::NoData);
        }
        if rc < 0 {
            return Err(ReadError::Other(std::io::Error::last_os_error()));
        }
        if pfd.revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0 {
            return Err(ReadError::Dead);
        }
        match self.file.read(buf) {
            Ok(n) => Ok(n),
            Err(e)
                if e.kind() == std::io::ErrorKind::WouldBlock
                    || e.kind() == std::io::ErrorKind::TimedOut =>
            {
                Err(ReadError::NoData)
            }
            Err(e) => Err(ReadError::Other(e)),
        }
    }

    fn try_clone(&self) -> std::io::Result<Box<dyn AtPort>> {
        Ok(Box::new(TtyPort {
            file: self.file.try_clone()?,
        }))
    }
}

pub struct TtyTransport {
    pub path: String,
}

impl AtTransport for TtyTransport {
    fn open(&self) -> Result<(Box<dyn AtPort>, String), String> {
        let port = TtyPort::open(&self.path).map_err(|e| format!("{}: {}", self.path, e))?;
        Ok((Box::new(port), format!("tty {}", self.path)))
    }

    fn describe(&self) -> String {
        format!("tty {}", self.path)
    }
}

/// Tries the preferred tty, then every tty whose sysfs interface number
/// matches the AT interface, then the raw USB bulk interface.  Each
/// candidate is verified with a real `ATI` before it is accepted, so a
/// wrong tty (DM/DIAG) cannot win.
pub struct AutoTransport {
    preferred: Option<String>,
}

impl AutoTransport {
    pub fn new(preferred: Option<String>) -> AutoTransport {
        AutoTransport { preferred }
    }

    fn candidates(&self) -> Vec<Box<dyn AtTransport>> {
        let mut out: Vec<Box<dyn AtTransport>> = Vec::new();
        let mut seen_tty: Vec<String> = Vec::new();
        if let Some(p) = &self.preferred {
            if Path::new(p).exists() && !seen_tty.contains(p) {
                seen_tty.push(p.clone());
                out.push(Box::new(TtyTransport { path: p.clone() }));
            }
        }
        for ap in usb::discover_at_paths() {
            if let Some(tty) = ap.tty {
                let s = tty.display().to_string();
                if !seen_tty.contains(&s) {
                    seen_tty.push(s.clone());
                    out.push(Box::new(TtyTransport { path: s }));
                }
            }
            out.push(Box::new(usb::UsbTransport {
                device: ap.device,
                selection: ap.selection,
            }));
        }
        out
    }
}

impl AtTransport for AutoTransport {
    fn open(&self) -> Result<(Box<dyn AtPort>, String), String> {
        let mut errors = Vec::new();
        for candidate in self.candidates() {
            match candidate.open() {
                Ok((mut port, desc)) => match probe_port(&mut *port, Duration::from_secs(2)) {
                    Ok(()) => return Ok((port, desc)),
                    Err(e) => errors.push(format!("{}: {}", desc, e)),
                },
                Err(e) => errors.push(format!("{}: {}", candidate.describe(), e)),
            }
        }
        if errors.is_empty() {
            Err("no QDC507 AT interface (no tty and no matching USB device)".into())
        } else {
            Err(errors.join("; "))
        }
    }

    fn describe(&self) -> String {
        "auto".into()
    }
}

/// Send `ATI` and wait for the QDC507 identity plus a final `OK`.
pub fn probe_port(port: &mut dyn AtPort, timeout: Duration) -> Result<(), String> {
    port.write_all(b"ATI\r").map_err(|e| format!("write ATI: {}", e))?;
    let deadline = Instant::now() + timeout;
    let mut data: Vec<u8> = Vec::new();
    let mut buf = [0u8; 512];
    loop {
        match port.read(&mut buf) {
            Ok(0) => return Err("port closed during ATI".into()),
            Ok(n) => {
                data.extend_from_slice(&buf[..n]);
                let text = String::from_utf8_lossy(&data);
                if text.contains("QDC507") && text.contains("OK") {
                    return Ok(());
                }
            }
            Err(ReadError::NoData) | Err(ReadError::Stall) => {}
            Err(ReadError::Dead) => return Err("port died during ATI".into()),
            Err(ReadError::Other(e)) => return Err(format!("ATI read: {}", e)),
        }
        if Instant::now() >= deadline {
            let text = String::from_utf8_lossy(&data);
            return Err(format!(
                "ATI timeout ({} bytes: {:?})",
                data.len(),
                text.trim()
            ));
        }
    }
}

pub struct At {
    tx: Mutex<Box<dyn AtPort>>,
    shared: Arc<Shared>,
    session: Mutex<()>,
    transport: Box<dyn AtTransport>,
    describe: Mutex<String>,
}

impl Drop for At {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::SeqCst);
    }
}

impl At {
    pub fn open(transport: Box<dyn AtTransport>) -> Result<(At, Receiver<Urc>), String> {
        let (port, desc) = transport.open()?;
        Self::from_port(port, transport, desc)
    }

    fn from_port(
        port: Box<dyn AtPort>,
        transport: Box<dyn AtTransport>,
        desc: String,
    ) -> Result<(At, Receiver<Urc>), String> {
        let rx = port
            .try_clone()
            .map_err(|e| format!("clone AT port: {}", e))?;
        let (urc_tx, urc_rx) = channel::<Urc>();
        let shared = Arc::new(Shared {
            slot: Mutex::new(Slot::Idle),
            urc_tx,
            dead: AtomicBool::new(false),
            generation: AtomicU64::new(0),
            timeouts: AtomicU64::new(0),
            stop: AtomicBool::new(false),
        });
        let shared2 = shared.clone();
        std::thread::Builder::new()
            .name("at-reader".into())
            .spawn(move || reader_loop(rx, shared2, 0))
            .map_err(|e| format!("spawn at-reader: {}", e))?;
        Ok((
            At {
                tx: Mutex::new(port),
                shared,
                session: Mutex::new(()),
                transport,
                describe: Mutex::new(desc),
            },
            urc_rx,
        ))
    }

    pub fn describe(&self) -> String {
        self.describe.lock().unwrap().clone()
    }

    pub fn mark_dead(&self) {
        self.shared.dead.store(true, Ordering::SeqCst);
    }

    pub fn is_dead(&self) -> bool {
        self.shared.dead.load(Ordering::SeqCst)
    }

    pub fn reopen_count(&self) -> u64 {
        self.shared.generation.load(Ordering::SeqCst)
    }

    #[allow(unused_assignments)]
    fn ensure_alive(&self) -> Result<(), AtError> {
        if !self.shared.dead.load(Ordering::SeqCst) {
            return Ok(());
        }
        let deadline = Instant::now() + Duration::from_secs(60);
        let mut last = String::new();
        loop {
            match self.transport.open() {
                Ok((port, desc)) => {
                    let rx = match port.try_clone() {
                        Ok(rx) => rx,
                        Err(e) => {
                            last = format!("clone reopened port: {}", e);
                            std::thread::sleep(Duration::from_secs(1));
                            continue;
                        }
                    };
                    let gen = self.shared.generation.fetch_add(1, Ordering::SeqCst) + 1;
                    self.shared.stop.store(false, Ordering::SeqCst);
                    *self.tx.lock().unwrap() = port;
                    *self.describe.lock().unwrap() = desc.clone();
                    let shared2 = self.shared.clone();
                    if std::thread::Builder::new()
                        .name("at-reader".into())
                        .spawn(move || reader_loop(rx, shared2, gen))
                        .is_err()
                    {
                        last = "spawn at-reader failed".into();
                        std::thread::sleep(Duration::from_secs(1));
                        continue;
                    }
                    self.shared.timeouts.store(0, Ordering::SeqCst);
                    self.shared.dead.store(false, Ordering::SeqCst);
                    eprintln!("[celld] AT port reopened: {}", desc);
                    return Ok(());
                }
                Err(e) => last = e,
            }
            if Instant::now() >= deadline {
                return Err(AtError::Transport(last));
            }
            std::thread::sleep(Duration::from_secs(1));
        }
    }

    fn note_timeout(&self) {
        if self.shared.timeouts.fetch_add(1, Ordering::SeqCst) + 1 >= 3 {
            self.shared.dead.store(true, Ordering::SeqCst);
            self.shared.timeouts.store(0, Ordering::SeqCst);
        }
    }

    fn begin(&self, want_prompt: bool) -> (Receiver<CmdResult>, Option<Receiver<()>>) {
        let (reply_tx, reply_rx) = channel();
        let (prompt_tx, prompt_rx) = if want_prompt {
            let (a, b) = channel();
            (Some(a), Some(b))
        } else {
            (None, None)
        };
        let mut slot = self.shared.slot.lock().unwrap();
        *slot = Slot::Waiting {
            lines: Vec::new(),
            reply: reply_tx,
            want_prompt,
            prompt_reply: prompt_tx,
            prompt_seen: false,
        };
        (reply_rx, prompt_rx)
    }

    fn abort(&self) {
        let mut slot = self.shared.slot.lock().unwrap();
        *slot = Slot::Idle;
    }

    fn write_raw(&self, data: &[u8]) -> Result<(), AtError> {
        let mut tx = self.tx.lock().unwrap();
        match tx.write_all(data) {
            Ok(()) => Ok(()),
            Err(e) => {
                self.shared.dead.store(true, Ordering::SeqCst);
                Err(AtError::Io(e))
            }
        }
    }

    pub fn cmd(&self, command: &str, timeout: Duration) -> CmdResult {
        let _guard = self.session.lock().unwrap();
        self.ensure_alive()?;
        let (reply_rx, _) = self.begin(false);
        self.write_raw(format!("{}\r", command).as_bytes())?;
        match reply_rx.recv_timeout(timeout) {
            Ok(res) => {
                self.shared.timeouts.store(0, Ordering::SeqCst);
                res.map(|lines| lines.into_iter().filter(|l| l != command).collect())
            }
            Err(_) => {
                self.abort();
                self.note_timeout();
                Err(AtError::Timeout)
            }
        }
    }

    pub fn cmd_prompt(&self, command: &str, payload: &[u8], timeout: Duration) -> CmdResult {
        let _guard = self.session.lock().unwrap();
        self.ensure_alive()?;
        let (reply_rx, prompt_rx) = self.begin(true);
        let prompt_rx = prompt_rx.unwrap();
        self.write_raw(format!("{}\r", command).as_bytes())?;
        match prompt_rx.recv_timeout(Duration::from_secs(10)) {
            Ok(()) => {}
            Err(_) => {
                if let Ok(res) = reply_rx.try_recv() {
                    return res;
                }
                self.abort();
                return Err(AtError::Timeout);
            }
        }
        self.write_raw(payload)?;
        match reply_rx.recv_timeout(timeout) {
            Ok(res) => res,
            Err(_) => {
                self.abort();
                Err(AtError::Timeout)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct MockPort {
        responses: Vec<u8>,
        writes: Vec<u8>,
        pos: usize,
    }

    impl AtPort for MockPort {
        fn write_all(&mut self, data: &[u8]) -> std::io::Result<()> {
            self.writes.extend_from_slice(data);
            Ok(())
        }

        fn read(&mut self, buf: &mut [u8]) -> Result<usize, ReadError> {
            if self.pos >= self.responses.len() {
                return Err(ReadError::NoData);
            }
            let n = (self.responses.len() - self.pos).min(buf.len());
            buf[..n].copy_from_slice(&self.responses[self.pos..self.pos + n]);
            self.pos += n;
            Ok(n)
        }

        fn try_clone(&self) -> std::io::Result<Box<dyn AtPort>> {
            Err(std::io::Error::new(std::io::ErrorKind::Other, "mock"))
        }
    }

    #[test]
    fn probe_requires_identity_and_final_ok() {
        let mut p = MockPort {
            responses: b"ATI\r\r\nQDC507\r\n\r\nOK\r\n".to_vec(),
            writes: Vec::new(),
            pos: 0,
        };
        probe_port(&mut p, Duration::from_secs(1)).unwrap();
        assert_eq!(p.writes, b"ATI\r");
    }

    #[test]
    fn probe_rejects_other_modem() {
        let mut p = MockPort {
            responses: b"ATI\r\r\nEC25\r\n\r\nOK\r\n".to_vec(),
            writes: Vec::new(),
            pos: 0,
        };
        assert!(probe_port(&mut p, Duration::from_secs(1)).is_err());
    }
}