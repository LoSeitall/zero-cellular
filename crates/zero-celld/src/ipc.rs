//! Unix-socket IPC: NDJSON JSON-RPC-ish protocol on /run/cell.sock.
//!
//! Request:  {"id":1,"method":"sms.send","params":{...}}
//! Response: {"id":1,"result":...} | {"id":1,"error":"..."}
//! Events:   after {"method":"events.subscribe"}, the server pushes
//!           {"event":"sms.received","data":{...}} lines on that connection.

use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::mpsc::{channel, Sender};
use std::sync::{Arc, Mutex};

pub struct Job {
    pub method: String,
    pub params: Value,
    pub reply: Sender<Result<Value, String>>,
}

#[derive(Clone)]
pub struct IpcServer {
    subs: Arc<Mutex<Vec<Sender<String>>>>,
}

impl IpcServer {
    pub fn start(path: &str, job_tx: Sender<Job>) -> std::io::Result<IpcServer> {
        let _ = std::fs::remove_file(path);
        let listener = UnixListener::bind(path)?;
        // 0660 — owned by the unprivileged service user (pi) so the UI can connect.
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o660))?;
        if unsafe { libc::geteuid() } == 0 {
            set_socket_group(path, "dialout");
        }
        let server = IpcServer {
            subs: Arc::new(Mutex::new(Vec::new())),
        };
        let srv = server.clone();
        std::thread::Builder::new()
            .name("ipc-accept".into())
            .spawn(move || {
                for stream in listener.incoming() {
                    match stream {
                        Ok(s) => {
                            let srv = srv.clone();
                            let job_tx = job_tx.clone();
                            std::thread::spawn(move || srv.handle(s, job_tx));
                        }
                        Err(_) => break,
                    }
                }
            })?;
        Ok(server)
    }

    pub fn broadcast(&self, event: &str, data: &Value) {
        let line = json!({"event": event, "data": data}).to_string();
        let mut subs = self.subs.lock().unwrap();
        subs.retain(|tx| tx.send(line.clone()).is_ok());
    }

    fn handle(&self, stream: UnixStream, job_tx: Sender<Job>) {
        let mut writer = match stream.try_clone() {
            Ok(w) => w,
            Err(_) => return,
        };
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        loop {
            line.clear();
            match reader.read_line(&mut line) {
                Ok(0) | Err(_) => return,
                Ok(_) => {}
            }
            let req: Value = match serde_json::from_str(line.trim()) {
                Ok(v) => v,
                Err(e) => {
                    let _ = writeln!(writer, "{}", json!({"id": Value::Null, "error": format!("bad json: {}", e)}));
                    continue;
                }
            };
            let id = req.get("id").cloned().unwrap_or(Value::Null);
            let method = req.get("method").and_then(|m| m.as_str()).unwrap_or("");
            if method == "events.subscribe" {
                let (tx, rx) = channel::<String>();
                self.subs.lock().unwrap().push(tx);
                let mut w2 = match writer.try_clone() {
                    Ok(w) => w,
                    Err(_) => return,
                };
                std::thread::spawn(move || {
                    while let Ok(l) = rx.recv() {
                        if writeln!(w2, "{}", l).is_err() {
                            break;
                        }
                    }
                });
                let _ = writeln!(writer, "{}", json!({"id": id, "result": {"subscribed": true}}));
                continue;
            }
            let (reply_tx, reply_rx) = channel();
            let job = Job {
                method: method.to_string(),
                params: req.get("params").cloned().unwrap_or(json!({})),
                reply: reply_tx,
            };
            if job_tx.send(job).is_err() {
                let _ = writeln!(writer, "{}", json!({"id": id, "error": "daemon busy"}));
                continue;
            }
            match reply_rx.recv_timeout(std::time::Duration::from_secs(120)) {
                Ok(Ok(result)) => {
                    let _ = writeln!(writer, "{}", json!({"id": id, "result": result}));
                }
                Ok(Err(e)) => {
                    let _ = writeln!(writer, "{}", json!({"id": id, "error": e}));
                }
                Err(_) => {
                    let _ = writeln!(writer, "{}", json!({"id": id, "error": "timeout"}));
                }
            }
        }
    }
}

fn set_socket_group(path: &str, group: &str) {
    unsafe {
        let gname = std::ffi::CString::new(group).unwrap();
        let gr = libc::getgrnam(gname.as_ptr());
        if gr.is_null() {
            return;
        }
        let gid = (*gr).gr_gid;
        let cpath = std::ffi::CString::new(path).unwrap();
        libc::chown(cpath.as_ptr(), u32::MAX, gid);
    }
}

/// One-shot client used by `zero-celld ctl ...` and for testing.
pub fn ctl(sock_path: &str, method: &str, params: &Value) -> std::io::Result<String> {
    let mut stream = UnixStream::connect(sock_path)?;
    stream.set_read_timeout(Some(std::time::Duration::from_secs(120)))?;
    let req = json!({"id": 1, "method": method, "params": params});
    writeln!(stream, "{}", req)?;
    let mut reader = BufReader::new(stream);
    let mut out = String::new();
    reader.read_line(&mut out)?;
    Ok(out.trim().to_string())
}
