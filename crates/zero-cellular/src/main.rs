//! Zero Cellular — Standalone 4G LTE Phone, SMS, and Mobile Data app for CardputerZero.
//!
//! Pure-Rust native `/dev/fb0` + `evdev` application:
//!   - Runs as unprivileged user `pi` (native pure-Rust `/dev/fb_lcd` UI)
//!   - Talks to `zero-celld` over `/run/cell.sock`
//!   - Supports `--headless --script "..."` for automated 320×170 PNG Store screenshots

mod app;
mod client;
mod config;
mod fb;
mod font;
mod input;
mod ui;

use app::{AppState, Tab};
use client::{
    CallRecord, CallState, DaemonCmd, DebugDiag, ModemStatus, NetInfo, SmsMessage, VoiceStatus,
    DEFAULT_SOCK,
};
use config::AppConfig;
use fb::Canvas;
use font::FontEngine;
use input::InputEvent;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

static SIG_QUIT: AtomicBool = AtomicBool::new(false);

extern "C" fn handle_sig(_: libc::c_int) {
    SIG_QUIT.store(true, Ordering::Relaxed);
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let headless = args.iter().any(|a| a == "--headless");
    let sock = arg_value(&args, "--sock").unwrap_or_else(|| DEFAULT_SOCK.to_string());
    let script = arg_value(&args, "--script")
        .or_else(|| std::env::var("ZERO_CELLULAR_SCRIPT").ok());

    unsafe {
        libc::signal(libc::SIGINT, handle_sig as *const () as usize);
        libc::signal(libc::SIGTERM, handle_sig as *const () as usize);
    }

    let quit = Arc::new(AtomicBool::new(false));
    let config = AppConfig::load();
    let mut state = AppState::new(config);
    let mut canvas = Canvas::open(headless);
    let mut fonts = FontEngine::load();

    // Connect to zero-cellular-daemon in background threads (never blocks UI startup).
    // If the daemon was previously stopped (e.g. via "Stop Daemon on Exit"),
    // auto-start zero-cellular-daemon when launching interactively.
    let daemon = client::spawn_client(sock.clone(), quit.clone());
    if headless {
        let _ = daemon.tx.send(DaemonCmd::RefreshAll);
    } else {
        let _ = daemon.tx.send(DaemonCmd::EnsureStarted);
    }

    // Input channel (evdev on device, or script driver in headless/test mode)
    let (in_tx, in_rx) = mpsc::channel::<InputEvent>();
    if !headless {
        if let Some(dev) = input::find_keyboard() {
            if let Err(e) = input::spawn_evdev(dev.clone(), in_tx.clone(), quit.clone()) {
                eprintln!("[zero-cellular] evdev open {} failed: {}", dev, e);
            }
        } else {
            eprintln!("[zero-cellular] no keyboard evdev device found");
        }
    }

    if let Some(script_str) = script {
        run_script(
            &script_str,
            &mut state,
            &mut canvas,
            &mut fonts,
            &daemon.tx,
            &daemon.rx,
        );
        quit.store(true, Ordering::Relaxed);
        return;
    }

    // Event-driven main loop (low CPU, smooth 20Hz tick when blinking/in-call).
    // Also force full-frame refreshes at 200ms / 500ms / 900ms after launch so
    // APPLaunch's "Loading..." splash can never race and overwrite our first frame.
    let started_at = Instant::now();
    let mut splash_guards = [false; 3];
    let guard_ms: [u128; 3] = [200, 500, 900];

    let mut last_tick = Instant::now();
    while !state.should_quit && !SIG_QUIT.load(Ordering::Relaxed) {
        let elapsed_ms = started_at.elapsed().as_millis();
        for (done, &ms) in splash_guards.iter_mut().zip(guard_ms.iter()) {
            if !*done && elapsed_ms >= ms {
                *done = true;
                canvas.invalidate();
                state.dirty = true;
            }
        }

        while let Ok(ev) = daemon.rx.try_recv() {
            state.on_daemon_event(ev, &daemon.tx);
        }
        while let Ok(ev) = in_rx.try_recv() {
            state.on_input(ev, &daemon.tx);
        }

        if last_tick.elapsed() >= Duration::from_millis(80) {
            last_tick = Instant::now();
            state.on_tick();
            // Blink dialer / composer cursor gently every ~640ms
            if state.tick % 8 == 0
                && ((state.tab == Tab::Phone && !state.dial_input.is_empty())
                    || state.is_text_input_mode())
            {
                state.dirty = true;
            }
        }

        if state.dirty {
            ui::render(&mut canvas, &mut fonts, &state);
            canvas.present();
            state.dirty = false;
        }

        std::thread::sleep(Duration::from_millis(20));
    }

    quit.store(true, Ordering::Relaxed);
    if state.config.stop_daemon_on_exit && !state.call.is_live() {
        let _ = client::stop_daemon(&sock);
    }
}

/// Scripted runner for automated 320×170 PNG Store screenshot capture & UI tests.
/// Commands separated by `;`:
///   wait:<ms> | tab:phone|sms|settings | key:up|down|left|right|enter|esc|tab|help|n|m|d |
///   text:<chars> | mock_call:active|incoming|idle | shot:<path.png> | quit
fn run_script(
    script: &str,
    state: &mut AppState,
    canvas: &mut Canvas,
    fonts: &mut FontEngine,
    cmd_tx: &mpsc::Sender<DaemonCmd>,
    ev_rx: &mpsc::Receiver<client::DaemonEvent>,
) {
    let mut demo_mode = false;
    let drain = |st: &mut AppState, tx: &mpsc::Sender<DaemonCmd>, demo: bool| {
        while let Ok(ev) = ev_rx.try_recv() {
            if !demo {
                st.on_daemon_event(ev, tx);
            }
        }
    };

    for raw in script.split(';') {
        let step = raw.trim();
        if step.is_empty() {
            continue;
        }
        drain(state, cmd_tx, demo_mode);

        if let Some(ms) = step.strip_prefix("wait:") {
            let d = ms.trim().parse::<u64>().unwrap_or(100);
            let deadline = Instant::now() + Duration::from_millis(d);
            while Instant::now() < deadline {
                drain(state, cmd_tx, demo_mode);
                std::thread::sleep(Duration::from_millis(20));
            }
        } else if let Some(t) = step.strip_prefix("tab:") {
            state.tab = match t.trim() {
                "phone" => Tab::Phone,
                "sms" => Tab::Sms,
                "settings" => Tab::Settings,
                "debug" => {
                    if !demo_mode {
                        let _ = cmd_tx.send(DaemonCmd::RunDiag);
                    }
                    Tab::Debug
                }
                _ => state.tab,
            };
            state.dirty = true;
        } else if let Some(k) = step.strip_prefix("key:") {
            let ev = match k.trim().to_lowercase().as_str() {
                "up" => Some(InputEvent::Up),
                "down" => Some(InputEvent::Down),
                "left" => Some(InputEvent::Left),
                "right" => Some(InputEvent::Right),
                "enter" => Some(InputEvent::Enter),
                "esc" => Some(InputEvent::Esc),
                "tab" => Some(InputEvent::Tab),
                "backspace" => Some(InputEvent::Backspace),
                "help" => Some(InputEvent::HelpToggle),
                "n" => Some(InputEvent::Char('n')),
                "m" => Some(InputEvent::Char('m')),
                "d" => Some(InputEvent::Char('d')),
                _ => None,
            };
            if let Some(e) = ev {
                state.on_input(e, cmd_tx);
            }
        } else if let Some(txt) = step.strip_prefix("text:") {
            for ch in txt.chars() {
                state.on_input(InputEvent::Char(ch), cmd_tx);
            }
        } else if let Some(mode) = step.strip_prefix("mock_call:") {
            match mode.trim() {
                "active" => {
                    state.call = CallState {
                        phase: "active".into(),
                        direction: "out".into(),
                        number: "10010".into(),
                        duration: 42,
                    };
                    state.call_connected_at = None;
                }
                "incoming" => {
                    state.call = CallState {
                        phase: "incoming".into(),
                        direction: "in".into(),
                        number: "13800138000".into(),
                        duration: 0,
                    };
                }
                _ => {
                    state.call = CallState::idle();
                }
            }
            state.dirty = true;
        } else if let Some(path) = step.strip_prefix("shot:") {
            drain(state, cmd_tx, demo_mode);
            ui::render(canvas, fonts, state);
            canvas.present();
            if let Err(e) = canvas.save_png(Path::new(path.trim())) {
                eprintln!("[zero-cellular] shot {} failed: {}", path.trim(), e);
            }
        } else if step == "demo_data" {
            demo_mode = true;
            drain(state, cmd_tx, true);
            state.toast = None;
            state.connected = true;
            state.status = ModemStatus {
                registered: true,
                operator: "46001".into(),
                tech: "FDD LTE".into(),
                band: "LTE BAND 3".into(),
                csq: Some(-65),
                rsrp: Some(-86),
                rsrq: Some(-10),
                sinr: Some(16),
            };
            state.net = NetInfo {
                iface: "usb0".into(),
                operstate: "unknown".into(),
                ipv4: vec!["192.168.225.21".into()],
                pdp_active: true,
                rx_bytes: 0,
                tx_bytes: 0,
            };
            state.voice = VoiceStatus {
                drivers_loaded: true,
                audio_active: false,
                in_call: false,
            };
            state.calls = vec![
                CallRecord {
                    id: 1,
                    direction: "out".into(),
                    number: "10010".into(),
                    ts: 1795350000,
                    duration: 42,
                    outcome: "answered".into(),
                },
                CallRecord {
                    id: 2,
                    direction: "in".into(),
                    number: "+15550199".into(),
                    ts: 1795346000,
                    duration: 185,
                    outcome: "answered".into(),
                },
                CallRecord {
                    id: 3,
                    direction: "out".into(),
                    number: "10086".into(),
                    ts: 1795340000,
                    duration: 15,
                    outcome: "answered".into(),
                },
                CallRecord {
                    id: 4,
                    direction: "in".into(),
                    number: "+15550142".into(),
                    ts: 1795335000,
                    duration: 0,
                    outcome: "missed".into(),
                },
            ];
            state.messages = vec![
                SmsMessage {
                    id: 1,
                    direction: "in".into(),
                    address: "10010".into(),
                    body: "【中国联通】您的 4G VoLTE 高清语音与短信服务已就绪。".into(),
                    ts: 1795350100,
                },
                SmsMessage {
                    id: 2,
                    direction: "out".into(),
                    address: "+15550199".into(),
                    body: "Hello from CardputerZero! 4G LTE is online.".into(),
                    ts: 1795348200,
                },
                SmsMessage {
                    id: 3,
                    direction: "in".into(),
                    address: "+15550199".into(),
                    body: "Nice! Loud and clear on VoLTE.".into(),
                    ts: 1795348500,
                },
            ];
            state.diag = DebugDiag {
                loaded: true,
                usb_id: "2c7c:0125".into(),
                at_port: true,
                model: "Baiwang / QDC507".into(),
                sim: "READY".into(),
                ims_raw: "+QCFG: \"ims\",1,1".into(),
                ims_on: true,
                volte_disabled: false,
                usbnet_raw: "+QCFG: \"usbnet\",1".into(),
                usbnet_ecm: true,
                usbcfg_raw: "+QCFG: \"usbcfg\",0x2C7C,0x125,1,1,1,1,1,1,1".into(),
                adb_online: true,
                uac_card: true,
                voice_pcm: true,
                usb0_ip: "192.168.225.21".into(),
                pdp_active: true,
            };
            state.dirty = true;
        } else if step == "quit" {
            break;
        }

        ui::render(canvas, fonts, state);
        canvas.present();
    }
}

fn arg_value(args: &[String], name: &str) -> Option<String> {
    args.windows(2)
        .find(|w| w[0] == name)
        .map(|w| w[1].clone())
}
