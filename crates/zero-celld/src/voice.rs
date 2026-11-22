//! Voice plumbing for the QDC507.
//!
//! The module firmware strips the AT-layer audio routing, so VoLTE audio
//! is restored from the module's kernel side (the MaVo runtime, files in
//! /var/lib/zero-cellular/voice-runtime — hashes pinned by the upstream
//! manifest, runtime qdc507-3.18.44-voice-20260712.5):
//!
//!   * over ADB: push qdc507_aprv3.ko + qdc507_voice.ko to the module's
//!     /tmp and insmod them (RAM only — a module reboot clears them).
//!     That creates the module-side ALSA card whose device 4 is the
//!     VoLTE PCM path.
//!   * during a call: mavo-pcm-bridge --voice-route-session (also over
//!     ADB, long-running) routes device 4 to the USB UAC gadget, which
//!     the host sees as ALSA card "Baiwang" (8 kHz S16_LE mono).
//!     WirePlumber is configured via 51-ignore-qdc507-uac.conf to leave
//!     "Baiwang" untouched so zero-celld has exclusive ownership.
//!   * on the host, BOTH legs run through in-daemon RateBridge relays:
//!       - uplink:   PipeWire mic (fallback plughw:CARD=ES8389Audio)
//!                   -> RateBridge (software mute & gain)
//!                   -> hw:CARD=Baiwang,DEV=0
//!       - downlink: hw:CARD=Baiwang,DEV=0
//!                   -> RateBridge (USB 1 ms zero-packet PLC + sinc resample)
//!                   -> PipeWire speaker (fallback plughw:CARD=ES8389Audio)
//!     Using PipeWire for the ES8389 codec avoids "Device or resource busy"
//!     collisions with desktop/shell audio and ringtones.

use crate::ratebridge::RateBridge;
use std::io::{Read, Write};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

pub const RUNTIME_DIR: &str = "/var/lib/zero-cellular/voice-runtime";
const RUNTIME_ARCHIVE: &str = "/usr/share/zero-cellular/voice-runtime.tar.gz";
const STATE_DIR: &str = "/var/lib/zero-cellular";
const KO_APR: &str = "qdc507_aprv3.ko";
const KO_VOICE: &str = "qdc507_voice.ko";
const BRIDGE: &str = "mavo-pcm-bridge.armv7";

const UAC_DEV: &str = "hw:CARD=Baiwang,DEV=0";
const CODEC_DEV: &str = "plughw:CARD=ES8389Audio,DEV=0";
const CODEC_CARD: &str = "ES8389Audio";
const PW_SINK: &str = "alsa_output.platform-sound.stereo-fallback";
const PW_SOURCE: &str = "alsa_input.platform-sound.stereo-fallback";

/// Locate an active user PipeWire runtime directory (typically `/run/user/1000`).
fn pipewire_runtime_dir() -> Option<String> {
    let default = "/run/user/1000";
    if Path::new(default).join("pipewire-0").exists() {
        return Some(default.to_string());
    }
    let entries = std::fs::read_dir("/run/user").ok()?;
    for entry in entries.flatten() {
        let p = entry.path();
        if p.join("pipewire-0").exists() {
            if let Some(s) = p.to_str() {
                return Some(s.to_string());
            }
        }
    }
    None
}

fn has_prog(name: &str) -> bool {
    Command::new("which")
        .arg(name)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// Run a command to completion with a timeout; returns combined output.
fn run(prog: &str, args: &[&str], timeout: Duration) -> Result<String, String> {
    run_env(prog, args, &[], timeout)
}

fn run_env(
    prog: &str,
    args: &[&str],
    envs: &[(&str, &str)],
    timeout: Duration,
) -> Result<String, String> {
    let mut cmd = Command::new(prog);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (k, v) in envs {
        cmd.env(k, v);
    }
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("spawn {}: {}", prog, e))?;
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => {
                let out = child.wait_with_output().map_err(|e| e.to_string())?;
                let mut s = String::from_utf8_lossy(&out.stdout).into_owned();
                s.push_str(&String::from_utf8_lossy(&out.stderr));
                return Ok(s);
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!("{} timed out after {:?}", prog, timeout));
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(e) => return Err(format!("wait {}: {}", prog, e)),
        }
    }
}

pub fn adb_shell(cmd: &str, timeout: Duration) -> Result<String, String> {
    run("adb", &["shell", cmd], timeout)
}

/// The modem's adb transport occasionally wedges in the "offline"
/// state (the USB device is present, adbd stops answering) and stays
/// there — every adb call fails until `adb reconnect` unwedges it.
fn adb_reconnect() {
    eprintln!("[celld] adb transport offline — reconnecting");
    let _ = run("adb", &["reconnect"], Duration::from_secs(10));
    std::thread::sleep(Duration::from_millis(1500));
}

fn looks_offline(err: &str) -> bool {
    err.contains("offline") || err.contains("no devices") || err.contains("not found")
}

fn adb_push(local: &str, remote: &str) -> Result<(), String> {
    let out = run("adb", &["push", local, remote], Duration::from_secs(30))?;
    if out.contains("file pushed") || out.contains("1 file pushed") {
        Ok(())
    } else {
        Err(format!("adb push {}: {}", local, out.trim()))
    }
}

/// Are the voice kernel modules loaded and the bridge helper present on the modem?
pub fn drivers_loaded() -> bool {
    adb_shell(
        &format!(
            "grep -q qdc507_voice /proc/modules && test -c /dev/snd/pcmC0D4p && test -x /tmp/{} && echo READY",
            BRIDGE
        ),
        Duration::from_secs(10),
    )
    .map(|o| o.lines().any(|l| l.trim() == "READY"))
    .unwrap_or(false)
}

/// Push the runtime files (if needed) and insmod the drivers, in order.
/// Idempotent; a no-op when the drivers and helper are already ready.
pub fn ensure_runtime() -> Result<(), String> {
    match ensure_runtime_once() {
        Err(e) if looks_offline(&e) => {
            adb_reconnect();
            ensure_runtime_once()
        }
        other => other,
    }
}

fn ensure_runtime_once() -> Result<(), String> {
    if drivers_loaded() {
        return Ok(());
    }
    let dir = Path::new(RUNTIME_DIR);
    let missing = [KO_APR, KO_VOICE, BRIDGE]
        .iter()
        .any(|name| !dir.join(name).exists());
    if missing && Path::new(RUNTIME_ARCHIVE).exists() {
        let _ = std::fs::create_dir_all(dir);
        let _ = run(
            "tar",
            &["-xzf", RUNTIME_ARCHIVE, "-C", RUNTIME_DIR],
            Duration::from_secs(15),
        );
    }
    for name in [KO_APR, KO_VOICE, BRIDGE] {
        if !dir.join(name).exists() {
            return Err(format!("missing runtime asset: {}/{}", RUNTIME_DIR, name));
        }
    }
    for name in [KO_APR, KO_VOICE, BRIDGE] {
        adb_push(
            &format!("{}/{}", RUNTIME_DIR, name),
            &format!("/tmp/{}", name),
        )?;
    }
    let _ = adb_shell(
        &format!("chmod 755 /tmp/{}", BRIDGE),
        Duration::from_secs(5),
    );
    let out = adb_shell(
        &format!("insmod /tmp/{}", KO_APR),
        Duration::from_secs(15),
    )?;
    if out.contains("error") && !out.contains("File exists") {
        return Err(format!("insmod {}: {}", KO_APR, out.trim()));
    }
    let out = adb_shell(
        &format!("insmod /tmp/{}", KO_VOICE),
        Duration::from_secs(15),
    )?;
    if out.contains("error") && !out.contains("File exists") {
        return Err(format!("insmod {}: {}", KO_VOICE, out.trim()));
    }
    // Wait for mdev to create the VoLTE PCM and control device nodes.
    // Note: must use `test -c` rather than `ls ... | contains("pcmC0D4p")`,
    // because `ls`'s "No such file or directory" error also contains the name!
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let ok = adb_shell(
            "test -c /dev/snd/pcmC0D4p && test -c /dev/snd/pcmC0D4c && test -c /dev/snd/controlC0 && echo READY",
            Duration::from_secs(5),
        )
        .map(|o| o.lines().any(|l| l.trim() == "READY"))
        .unwrap_or(false);
        if ok {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err("voice ALSA device pcmC0D4p did not appear".into());
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

/// Spawn a non-blocking ringtone player using PipeWire if running, otherwise ALSA.
pub fn spawn_ringtone(path: &str) -> Option<Child> {
    if let Some(rt) = pipewire_runtime_dir() {
        if has_prog("pw-play") {
            if let Ok(ch) = Command::new("pw-play")
                .env("XDG_RUNTIME_DIR", &rt)
                .args(["--target", PW_SINK, path])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
            {
                return Some(ch);
            }
        }
    }
    Command::new("aplay")
        .args(["-q", "-D", CODEC_DEV, path])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .ok()
}

/// An in-process PCM relay connecting one capture subprocess to one playback
/// subprocess through `RateBridge` (8 kHz S16_LE mono).
pub struct PcmRelay {
    label: &'static str,
    cap: Child,
    play: Child,
    stop: Arc<AtomicBool>,
    muted: Arc<AtomicBool>,
    gain_pct: Arc<AtomicU32>,
    bridge: Arc<Mutex<RateBridge>>,
    reader: Option<JoinHandle<()>>,
    writer: Option<JoinHandle<()>>,
}

impl PcmRelay {
    fn is_alive(&mut self) -> bool {
        if matches!(self.cap.try_wait(), Ok(Some(_))) {
            return false;
        }
        if matches!(self.play.try_wait(), Ok(Some(_))) {
            return false;
        }
        if self.reader.as_ref().map(|h| h.is_finished()).unwrap_or(true) {
            return false;
        }
        if self.writer.as_ref().map(|h| h.is_finished()).unwrap_or(true) {
            return false;
        }
        true
    }

    fn set_muted(&self, muted: bool) {
        self.muted.store(muted, Ordering::SeqCst);
    }

    fn set_gain_pct(&self, pct: u8) {
        self.gain_pct.store(pct.min(200) as u32, Ordering::SeqCst);
    }

    fn kill_all(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = self.cap.kill();
        let _ = self.play.kill();
        let _ = self.cap.wait();
        let _ = self.play.wait();
        if let Some(h) = self.reader.take() {
            let _ = h.join();
        }
        if let Some(h) = self.writer.take() {
            let _ = h.join();
        }
        let b = self.bridge.lock().unwrap();
        eprintln!(
            "[celld] {} relay: in={} est={:.0} out={} starved={} dropped={} plc={}",
            self.label,
            b.in_total(),
            b.est_rate(),
            b.out_total,
            b.starved_blocks,
            b.dropped_frames,
            b.plc_holes
        );
    }
}

fn spawn_relay(
    label: &'static str,
    mut cap_cmd: Command,
    mut play_cmd: Command,
    log_name: &str,
    enable_plc: bool,
    target_depth: f64,
    initial_muted: bool,
    initial_gain_pct: u8,
) -> Result<PcmRelay, String> {
    let log_path = format!("{}/{}", STATE_DIR, log_name);
    let err_file = std::fs::File::create(&log_path)
        .map_err(|e| format!("open {}: {}", log_path, e))?;
    let err2 = err_file
        .try_clone()
        .map_err(|e| format!("clone {}: {}", log_path, e))?;

    let mut cap = cap_cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::from(err_file))
        .spawn()
        .map_err(|e| format!("spawn {} capture: {}", label, e))?;
    let mut rec_out = cap
        .stdout
        .take()
        .ok_or_else(|| format!("{} capture stdout not piped", label))?;

    let mut play = play_cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::from(err2))
        .spawn()
        .map_err(|e| format!("spawn {} playback: {}", label, e))?;
    let mut play_in = play
        .stdin
        .take()
        .ok_or_else(|| format!("{} playback stdin not piped", label))?;

    let bridge = Arc::new(Mutex::new(RateBridge::with_config(
        enable_plc,
        target_depth,
    )));
    let stop = Arc::new(AtomicBool::new(false));
    let muted = Arc::new(AtomicBool::new(initial_muted));
    let gain_pct = Arc::new(AtomicU32::new(initial_gain_pct.min(200) as u32));
    let t0 = Instant::now();

    let reader = {
        let bridge = bridge.clone();
        std::thread::spawn(move || {
            let mut pending: Vec<u8> = Vec::with_capacity(4096);
            let mut raw = [0u8; 2048];
            loop {
                match rec_out.read(&mut raw) {
                    Ok(0) => break,
                    Ok(n) => {
                        pending.extend_from_slice(&raw[..n]);
                        let even = pending.len() & !1;
                        if even == 0 {
                            continue;
                        }
                        let samples: Vec<i16> = pending[..even]
                            .chunks_exact(2)
                            .map(|c| i16::from_le_bytes([c[0], c[1]]))
                            .collect();
                        pending.drain(..even);
                        let t = t0.elapsed().as_secs_f64();
                        bridge.lock().unwrap().push(&samples, t);
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
        })
    };

    let writer = {
        let bridge = bridge.clone();
        let stop = stop.clone();
        let muted = muted.clone();
        let gain_pct = gain_pct.clone();
        std::thread::spawn(move || {
            let mut block = [0i16; 80];
            let mut bytes = [0u8; 160];
            let mut deadline = Instant::now();
            loop {
                if stop.load(Ordering::SeqCst) {
                    break;
                }
                {
                    let t = t0.elapsed().as_secs_f64();
                    bridge.lock().unwrap().pull_block(&mut block, t);
                }
                if muted.load(Ordering::Relaxed) {
                    bytes.fill(0);
                } else {
                    let g = gain_pct.load(Ordering::Relaxed);
                    if g == 100 {
                        for (i, s) in block.iter().enumerate() {
                            bytes[2 * i..2 * i + 2].copy_from_slice(&s.to_le_bytes());
                        }
                    } else {
                        let scale = g as f32 / 100.0;
                        for (i, &s) in block.iter().enumerate() {
                            let v = (s as f32 * scale).round().clamp(-32768.0, 32767.0) as i16;
                            bytes[2 * i..2 * i + 2].copy_from_slice(&v.to_le_bytes());
                        }
                    }
                }
                if play_in.write_all(&bytes).is_err() {
                    break;
                }
                deadline += Duration::from_millis(10);
                let now = Instant::now();
                if deadline > now {
                    std::thread::sleep(deadline - now);
                } else if now.duration_since(deadline) > Duration::from_millis(80) {
                    // Only resync after a genuine long stall; catch up small
                    // 1-5 ms scheduling overshoots so playback never drifts empty.
                    deadline = now;
                }
            }
        })
    };

    let mut relay = PcmRelay {
        label,
        cap,
        play,
        stop,
        muted,
        gain_pct,
        bridge,
        reader: Some(reader),
        writer: Some(writer),
    };

    // Fail fast if either endpoint died during startup (busy device, bad flag).
    std::thread::sleep(Duration::from_millis(400));
    if !relay.is_alive() {
        let tail = std::fs::read_to_string(&log_path)
            .unwrap_or_default()
            .lines()
            .filter(|l| !l.trim().is_empty())
            .take(4)
            .collect::<Vec<_>>()
            .join("; ");
        relay.kill_all();
        return Err(format!("{} relay exited early: {}", label, tail));
    }
    Ok(relay)
}

fn spawn_downlink() -> Result<PcmRelay, String> {
    let mut cap = Command::new("arecord");
    cap.args([
        "-D",
        UAC_DEV,
        "-r",
        "8000",
        "-f",
        "S16_LE",
        "-c",
        "1",
        "-t",
        "raw",
        "--buffer-time",
        "100000",
    ]);

    let play = if let Some(rt) = pipewire_runtime_dir() {
        if has_prog("pw-cat") {
            let mut c = Command::new("pw-cat");
            c.env("XDG_RUNTIME_DIR", &rt).args([
                "--playback",
                "--raw",
                "--target",
                PW_SINK,
                "--rate",
                "8000",
                "--channels",
                "1",
                "--format",
                "s16",
                "--latency",
                "40ms",
                "-",
            ]);
            c
        } else {
            let mut c = Command::new("aplay");
            c.args([
                "-D",
                CODEC_DEV,
                "-r",
                "8000",
                "-f",
                "S16_LE",
                "-c",
                "1",
                "-t",
                "raw",
                "--buffer-time",
                "120000",
            ]);
            c
        }
    } else {
        let mut c = Command::new("aplay");
        c.args([
            "-D",
            CODEC_DEV,
            "-r",
            "8000",
            "-f",
            "S16_LE",
            "-c",
            "1",
            "-t",
            "raw",
            "--buffer-time",
            "120000",
        ]);
        c
    };

    spawn_relay("downlink", cap, play, "downlink.log", true, 800.0, false, 100)
}

fn spawn_uplink(mic_muted: bool, mic_gain_pct: u8) -> Result<PcmRelay, String> {
    let cap = if let Some(rt) = pipewire_runtime_dir() {
        if has_prog("pw-cat") {
            let mut c = Command::new("pw-cat");
            c.env("XDG_RUNTIME_DIR", &rt).args([
                "--record",
                "--raw",
                "--target",
                PW_SOURCE,
                "--rate",
                "8000",
                "--channels",
                "1",
                "--format",
                "s16",
                "--latency",
                "40ms",
                "-",
            ]);
            c
        } else {
            let mut c = Command::new("arecord");
            c.args([
                "-D",
                CODEC_DEV,
                "-r",
                "8000",
                "-f",
                "S16_LE",
                "-c",
                "1",
                "-t",
                "raw",
                "--buffer-time",
                "100000",
            ]);
            c
        }
    } else {
        let mut c = Command::new("arecord");
        c.args([
            "-D",
            CODEC_DEV,
            "-r",
            "8000",
            "-f",
            "S16_LE",
            "-c",
            "1",
            "-t",
            "raw",
            "--buffer-time",
            "100000",
        ]);
        c
    };

    let mut play = Command::new("aplay");
    play.args([
        "-D",
        UAC_DEV,
        "-r",
        "8000",
        "-f",
        "S16_LE",
        "-c",
        "1",
        "-t",
        "raw",
        "--buffer-time",
        "120000",
    ]);

    spawn_relay(
        "uplink",
        cap,
        play,
        "uplink.log",
        false,
        1600.0,
        mic_muted,
        mic_gain_pct,
    )
}

/// Cleanly stop any running `mavo-pcm-bridge.armv7` on the modem by sending
/// SIGTERM so it closes VoLTE PCM handles, rolls back mixers, and resets
/// `/sys/class/android_usb/f_audio/audio_enable` to 0.
fn stop_modem_bridge(bridge: Option<Child>) {
    let _ = adb_shell(
        &format!("killall -TERM {} 2>/dev/null || true", BRIDGE),
        Duration::from_secs(5),
    );
    if let Some(mut b) = bridge {
        let deadline = Instant::now() + Duration::from_millis(1200);
        loop {
            match b.try_wait() {
                Ok(Some(_)) => break,
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(50));
                }
                _ => {
                    let _ = b.kill();
                    let _ = b.wait();
                    break;
                }
            }
        }
    } else {
        std::thread::sleep(Duration::from_millis(300));
    }
    // Safety net: ensure no orphaned helper remains and f_audio is disabled.
    let _ = adb_shell(
        &format!(
            "killall -9 {} 2>/dev/null || true; echo 0 > /sys/class/android_usb/f_audio/audio_enable 2>/dev/null || true",
            BRIDGE
        ),
        Duration::from_secs(5),
    );
}

/// A live audio route for one call: the module-side bridge session plus
/// host-side uplink and downlink RateBridge relays, all 8 kHz S16_LE mono.
pub struct AudioRoute {
    bridge: Option<Child>,
    spk: Option<PcmRelay>,
    mic: Option<PcmRelay>,
}

impl AudioRoute {
    pub fn start(mic_muted: bool, mic_gain_pct: u8) -> Result<AudioRoute, String> {
        match Self::start_once(mic_muted, mic_gain_pct) {
            Err(e) if looks_offline(&e) => {
                adb_reconnect();
                Self::start_once(mic_muted, mic_gain_pct)
            }
            other => other,
        }
    }

    fn start_once(mic_muted: bool, mic_gain_pct: u8) -> Result<AudioRoute, String> {
        ensure_runtime()?;
        // Clear any stale modem bridge before starting a fresh session.
        stop_modem_bridge(None);

        let bridge_log = format!("{}/bridge.log", STATE_DIR);
        let err_file = std::fs::File::create(&bridge_log)
            .map_err(|e| format!("open {}: {}", bridge_log, e))?;
        let out_file = err_file
            .try_clone()
            .map_err(|e| format!("clone {}: {}", bridge_log, e))?;
        let mut bridge = Command::new("adb")
            .args([
                "shell",
                &format!("/tmp/{} --voice-route-session", BRIDGE),
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::from(out_file))
            .stderr(Stdio::from(err_file))
            .spawn()
            .map_err(|e| format!("spawn bridge: {}", e))?;
        // Give the route a moment to open device 4 and enable f_audio.
        std::thread::sleep(Duration::from_millis(600));
        if let Ok(Some(status)) = bridge.try_wait() {
            let tail = std::fs::read_to_string(&bridge_log)
                .unwrap_or_default()
                .lines()
                .filter(|l| !l.trim().is_empty())
                .take(4)
                .collect::<Vec<_>>()
                .join("; ");
            return Err(format!("bridge exited {}: {}", status, tail));
        }
        let mut route = AudioRoute {
            bridge: Some(bridge),
            spk: None,
            mic: None,
        };
        // Start uplink (UAC playback) slightly before downlink (UAC capture):
        // empirical capture tests on dwc2 showed opening UAC playback first
        // avoids the initial 40 ms burst of dropped IN packets.
        match spawn_uplink(mic_muted, mic_gain_pct) {
            Ok(u) => route.mic = Some(u),
            Err(e) => {
                route.stop();
                return Err(e);
            }
        }
        std::thread::sleep(Duration::from_millis(150));
        match spawn_downlink() {
            Ok(d) => route.spk = Some(d),
            Err(e) => {
                route.stop();
                return Err(e);
            }
        }
        Ok(route)
    }

    pub fn is_alive(&mut self) -> bool {
        if let Some(b) = self.bridge.as_mut() {
            if matches!(b.try_wait(), Ok(Some(_))) {
                return false;
            }
        } else {
            return false;
        }
        if !self.spk.as_mut().map(|d| d.is_alive()).unwrap_or(false) {
            return false;
        }
        if !self.mic.as_mut().map(|u| u.is_alive()).unwrap_or(false) {
            return false;
        }
        true
    }

    /// Instant glitch-free software mute (keeps USB UAC stream running).
    pub fn set_mic_muted(&mut self, muted: bool) {
        if let Some(u) = self.mic.as_ref() {
            u.set_muted(muted);
        }
    }

    pub fn set_mic_gain(&mut self, pct: u8) {
        if let Some(u) = self.mic.as_ref() {
            u.set_gain_pct(pct);
        }
    }

    pub fn stop(mut self) {
        if let Some(mut d) = self.spk.take() {
            d.kill_all();
        }
        if let Some(mut u) = self.mic.take() {
            u.kill_all();
        }
        stop_modem_bridge(self.bridge.take());
    }
}

/// Speaker volume, percent 0..=100.
///
/// When PipeWire is running, adjust the built-in ES8389 sink directly via
/// `pactl` (or `wpctl`) so PipeWire's volume and the hardware DAC stay in sync.
/// On pure ALSA fallback, map 0..=100% onto ES8389 DACL/DACR raw 0..=217
/// (max +13 dB instead of +32 dB clipping).
pub fn set_speaker_volume(pct: u8) -> Result<(), String> {
    let pct = pct.min(100);
    if let Some(rt) = pipewire_runtime_dir() {
        if has_prog("pactl") {
            let arg = format!("{}%", pct);
            if let Ok(out) = run_env(
                "pactl",
                &["set-sink-volume", PW_SINK, &arg],
                &[("XDG_RUNTIME_DIR", &rt)],
                Duration::from_secs(5),
            ) {
                if !out.contains("Failure") && !out.contains("Connection refused") {
                    return Ok(());
                }
            }
        }
        if has_prog("wpctl") {
            let arg = format!("{:.2}", pct as f32 / 100.0);
            if let Ok(out) = run_env(
                "wpctl",
                &["set-volume", "@DEFAULT_AUDIO_SINK@", &arg],
                &[("XDG_RUNTIME_DIR", &rt)],
                Duration::from_secs(5),
            ) {
                if !out.contains("error") && !out.contains("Error") {
                    return Ok(());
                }
            }
        }
    }
    // Safe ALSA fallback: raw 0 = mute, 1..=100 -> 100..=217 (max +13 dB).
    let raw: u32 = if pct == 0 {
        0
    } else {
        100 + ((pct as u32 * 117) / 100)
    };
    let val = raw.to_string();
    for ctl in ["DACL", "DACR"] {
        run(
            "amixer",
            &["-q", "-c", CODEC_CARD, "sset", ctl, &val],
            Duration::from_secs(5),
        )?;
    }
    Ok(())
}
