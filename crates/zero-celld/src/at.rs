//! AT command engine for the QDC507 AT port.
//!
//! One reader thread owns the RX side and classifies incoming lines:
//! final results (OK / ERROR / +CME ERROR / +CMS ERROR), information
//! responses belonging to the pending command, the CMGS "> " prompt, and
//! unsolicited result codes (URCs), which are forwarded to the event loop
//! even while a command is in flight.
//!
//! Commands are strictly serialized (single-writer queue), as required by
//! the modem: callers block on a per-command channel.

use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::io::AsRawFd;
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[derive(Debug, Clone)]
pub enum Urc {
    /// +CMTI: "<storage>",<index> — new SMS stored on the module.
    Cmti { storage: String, index: u32 },
    /// RING — an incoming call is ringing.
    Ring,
    /// +CLIP: "<number>",... — caller id for the ringing call.
    Clip { number: String },
    /// NO CARRIER / BUSY / NO ANSWER / NO DIALTONE — a call attempt ended.
    CallEnded { reason: String },
    /// Any other unsolicited line, verbatim.
    Other(String),
}

#[derive(Debug)]
pub enum AtError {
    Io(std::io::Error),
    Timeout,
    /// Modem answered ERROR / +CME ERROR / +CMS ERROR; payload is the line.
    ModemError(String),
    Closed,
}

impl std::fmt::Display for AtError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AtError::Io(e) => write!(f, "io: {}", e),
            AtError::Timeout => write!(f, "timeout"),
            AtError::ModemError(s) => write!(f, "modem: {}", s),
            AtError::Closed => write!(f, "closed"),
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
    /// Set when the current port generation is known dead (reader EOF /
    /// error storm, write failure, repeated timeouts). The next command
    /// reopens the port instead of talking to a corpse — the module's
    /// USB re-enumerates from time to time (observed live: the AT tty
    /// moved from ttyUSB2 to ttyUSB3 mid-evening) and the old fd never
    /// recovers on its own.
    dead: std::sync::atomic::AtomicBool,
    /// Bumped on every successful reopen; only the reader of the
    /// current generation may declare the port dead.
    generation: std::sync::atomic::AtomicU64,
    /// Consecutive command timeouts on the current generation.
    timeouts: std::sync::atomic::AtomicU64,
}

/// Prefixes that are always unsolicited, even mid-command.
const URC_PREFIXES: &[&str] = &[
    "+CMTI:", "+CMT:", "RING", "+CLIP:", "+CRING:", "+QIND:", "NO CARRIER", "BUSY", "NO ANSWER",
    "NO DIALTONE", "+QINDCALL:",
];

/// Prefixes that are solicited responses to a pending query command
/// (AT+CEREG? etc.) but unsolicited when no command is waiting.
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
        // +CLIP: "<number>",<type>,"",0,"",0 — the number is the first
        // quoted field; it may be empty for withheld callers.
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
        // +CMTI: "ME",3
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

fn reader_loop(mut rx: File, shared: Arc<Shared>, gen: u64) {
    let mut buf: Vec<u8> = Vec::with_capacity(4096);
    let mut chunk = [0u8; 1024];
    let mut read_errors: u32 = 0;
    loop {
        match rx.read(&mut chunk) {
            Ok(0) => {
                // Port closed (module unplugged / reset / USB
                // re-enumeration). Fail pending work and mark the port
                // dead so the next command reopens it.
                if shared.generation.load(std::sync::atomic::Ordering::SeqCst) == gen {
                    shared.dead.store(true, std::sync::atomic::Ordering::SeqCst);
                }
                let mut slot = shared.slot.lock().unwrap();
                if let Slot::Waiting { reply, .. } = std::mem::replace(&mut *slot, Slot::Idle) {
                    let _ = reply.send(Err(AtError::Closed));
                }
                return;
            }
            Ok(n) => {
                read_errors = 0;
                buf.extend_from_slice(&chunk[..n]);
                loop {
                    // CMGS prompt: "\r\n> " arrives with no trailing newline.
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
                        // Response to a pending query if one is waiting,
                        // otherwise a genuine registration update.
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
            Err(_) => {
                // A disconnected tty reads as an endless error storm
                // rather than EOF; after ~1 s of it, call the port dead.
                read_errors += 1;
                if read_errors >= 20 {
                    if shared.generation.load(std::sync::atomic::Ordering::SeqCst) == gen {
                        shared.dead.store(true, std::sync::atomic::Ordering::SeqCst);
                    }
                    let mut slot = shared.slot.lock().unwrap();
                    if let Slot::Waiting { reply, .. } = std::mem::replace(&mut *slot, Slot::Idle) {
                        let _ = reply.send(Err(AtError::Closed));
                    }
                    return;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    }
}

/// Configure the tty: 115200 8N1, raw, CLOCAL (ignore carrier detect).
fn configure_tty(file: &File) {
    unsafe {
        let fd = file.as_raw_fd();
        let mut tio: libc::termios = std::mem::zeroed();
        libc::tcgetattr(fd, &mut tio);
        tio.c_iflag = 0;
        tio.c_oflag = 0;
        tio.c_lflag = 0;
        tio.c_cflag = libc::B115200 | libc::CS8 | libc::CREAD | libc::CLOCAL;
        // Blocking read: at least 1 byte. (VMIN=0/VTIME>0 would make
        // read() return 0 on idle timeouts, masquerading as EOF.)
        tio.c_cc[libc::VMIN] = 1;
        tio.c_cc[libc::VTIME] = 0;
        libc::tcsetattr(fd, libc::TCSANOW, &tio);
        let flags = libc::fcntl(fd, libc::F_GETFL);
        libc::fcntl(fd, libc::F_SETFL, flags & !libc::O_NONBLOCK);
    }
}

pub struct At {
    tx: Mutex<File>,
    shared: Arc<Shared>,
    /// Serializes whole commands (incl. the two phases of CMGS).
    session: Mutex<()>,
    path: String,
}

impl At {
    fn open_port(path: &str) -> std::io::Result<(File, File)> {
        let port = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NOCTTY | libc::O_NONBLOCK)
            .open(path)?;
        configure_tty(&port);
        let rx = port.try_clone()?;
        Ok((port, rx))
    }

    /// Open the AT port and spawn the reader thread.
    /// Returns the At handle plus the URC receiver for the event loop.
    pub fn open(path: &str) -> std::io::Result<(At, Receiver<Urc>)> {
        let (port, rx) = Self::open_port(path)?;
        let (urc_tx, urc_rx) = channel::<Urc>();
        let shared = Arc::new(Shared {
            slot: Mutex::new(Slot::Idle),
            urc_tx,
            dead: std::sync::atomic::AtomicBool::new(false),
            generation: std::sync::atomic::AtomicU64::new(0),
            timeouts: std::sync::atomic::AtomicU64::new(0),
        });
        let shared2 = shared.clone();
        std::thread::Builder::new()
            .name("at-reader".into())
            .spawn(move || reader_loop(rx, shared2, 0))?;
        Ok((
            At {
                tx: Mutex::new(port),
                shared,
                session: Mutex::new(()),
                path: path.to_string(),
            },
            urc_rx,
        ))
    }

    /// How many times the port has been reopened since startup. The
    /// event loop watches this to re-run module init after a reopen
    /// (a fresh AT session loses ATE0/CNMI/CLIP settings).
    pub fn reopen_count(&self) -> u64 {
        self.shared.generation.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// If the port is known dead, reopen it (waiting up to ~25 s for
    /// the module to re-enumerate) and spawn a fresh reader on the
    /// same shared state, so URC subscribers never notice the swap.
    fn ensure_alive(&self) -> Result<(), AtError> {
        use std::sync::atomic::Ordering;
        if !self.shared.dead.load(Ordering::SeqCst) {
            return Ok(());
        }
        let deadline = std::time::Instant::now() + Duration::from_secs(25);
        loop {
            match Self::open_port(&self.path) {
                Ok((port, rx)) => {
                    let gen = self.shared.generation.fetch_add(1, Ordering::SeqCst) + 1;
                    *self.tx.lock().unwrap() = port;
                    let shared2 = self.shared.clone();
                    let spawned = std::thread::Builder::new()
                        .name("at-reader".into())
                        .spawn(move || reader_loop(rx, shared2, gen));
                    if spawned.is_ok() {
                        self.shared.timeouts.store(0, Ordering::SeqCst);
                        self.shared.dead.store(false, Ordering::SeqCst);
                        eprintln!("[celld] AT port reopened: {}", self.path);
                        return Ok(());
                    }
                }
                Err(_) => {}
            }
            if std::time::Instant::now() >= deadline {
                return Err(AtError::Closed);
            }
            std::thread::sleep(Duration::from_secs(1));
        }
    }

    fn note_timeout(&self) {
        use std::sync::atomic::Ordering;
        // Three silent commands in a row: the session is wedged even
        // if the fd looks open. Reopen on the next command.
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
        let res = tx.write_all(data).and_then(|_| tx.flush());
        match res {
            Ok(()) => Ok(()),
            Err(e) => {
                self.shared.dead.store(true, std::sync::atomic::Ordering::SeqCst);
                Err(AtError::Io(e))
            }
        }
    }

    /// Run a simple AT command; returns its information lines (final OK
    /// stripped, command echo dropped).
    pub fn cmd(&self, command: &str, timeout: Duration) -> CmdResult {
        let _guard = self.session.lock().unwrap();
        self.ensure_alive()?;
        let (reply_rx, _) = self.begin(false);
        self.write_raw(format!("{}\r", command).as_bytes())?;
        match reply_rx.recv_timeout(timeout) {
            Ok(res) => {
                self.shared.timeouts.store(0, std::sync::atomic::Ordering::SeqCst);
                res.map(|lines| lines.into_iter().filter(|l| l != command).collect())
            }
            Err(_) => {
                self.abort();
                self.note_timeout();
                Err(AtError::Timeout)
            }
        }
    }

    /// Run a prompt-style command (AT+CMGS): wait for "> ", write the
    /// payload (PDU hex + Ctrl-Z), then collect the final result.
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
