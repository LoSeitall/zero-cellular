//! Direct Linux evdev keyboard reader for CardputerZero (TCA8418C).
//!
//! Implements CardputerZero keyboard conventions (CP0_keys.md):
//!   - Full TCA8418C `KEY_SYM = 383` symbol layer support
//!   - Short `Esc` (back/cancel) vs Long-press `Esc` (>= 850ms exit to APPLaunch)
//!   - `Fn+H` (`KEY_HELP = 138`) toggle help overlay
//!   - Hardware volume (`Fn+A/S/D`) and brightness (`Fn+U/I`) keys

use std::fs::File;
use std::io::{self, Read};
use std::os::fd::AsRawFd;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::Arc;
use std::time::{Duration, Instant};

const EV_KEY: u16 = 1;

pub const KEY_ESC: u16 = 1;
pub const KEY_BACKSPACE: u16 = 14;
pub const KEY_TAB: u16 = 15;
pub const KEY_ENTER: u16 = 28;
pub const KEY_LEFTCTRL: u16 = 29;
pub const KEY_LEFTSHIFT: u16 = 42;
pub const KEY_RIGHTSHIFT: u16 = 54;
pub const KEY_LEFTALT: u16 = 56;
pub const KEY_F1: u16 = 59;
pub const KEY_F2: u16 = 60;
pub const KEY_F3: u16 = 61;
pub const KEY_KPENTER: u16 = 96;
pub const KEY_RIGHTCTRL: u16 = 97;
pub const KEY_RIGHTALT: u16 = 100;
pub const KEY_HOME: u16 = 102;
pub const KEY_UP: u16 = 103;
pub const KEY_PAGEUP: u16 = 104;
pub const KEY_LEFT: u16 = 105;
pub const KEY_RIGHT: u16 = 106;
pub const KEY_END: u16 = 107;
pub const KEY_DOWN: u16 = 108;
pub const KEY_PAGEDOWN: u16 = 109;
pub const KEY_DELETE: u16 = 111;
pub const KEY_MUTE: u16 = 113;
pub const KEY_VOLUMEDOWN: u16 = 114;
pub const KEY_VOLUMEUP: u16 = 115;
pub const KEY_HELP: u16 = 138;
pub const KEY_HOMEPAGE: u16 = 172;
pub const KEY_BRIGHTNESSDOWN: u16 = 224;
pub const KEY_BRIGHTNESSUP: u16 = 225;
pub const KEY_SYM: u16 = 383;

pub const ESC_EXIT_HOLD: Duration = Duration::from_millis(850);

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InputEvent {
    Up,
    Down,
    Left,
    Right,
    PageUp,
    PageDown,
    Enter,
    Tab,
    Backspace,
    Delete,
    Esc,
    EscHoldProgress(u8), // 0..=100 (0 = released/cancelled)
    ExitRequested,
    HelpToggle,
    TabSelect(usize), // F1..F3
    Char(char),
    CtrlEnter,
    VolumeUp,
    VolumeDown,
    MuteToggle,
    BrightnessUp,
    BrightnessDown,
}

#[derive(Default)]
struct Modifiers {
    lshift: bool,
    rshift: bool,
    lctrl: bool,
    rctrl: bool,
    lalt: bool,
    ralt: bool,
    sym: bool,
}

impl Modifiers {
    fn shift(&self) -> bool {
        self.lshift || self.rshift
    }
    fn ctrl(&self) -> bool {
        self.lctrl || self.rctrl
    }
    fn alt(&self) -> bool {
        self.lalt || self.ralt
    }
    fn update(&mut self, code: u16, down: bool) -> bool {
        match code {
            KEY_LEFTSHIFT => self.lshift = down,
            KEY_RIGHTSHIFT => self.rshift = down,
            KEY_LEFTCTRL => self.lctrl = down,
            KEY_RIGHTCTRL => self.rctrl = down,
            KEY_LEFTALT => self.lalt = down,
            KEY_RIGHTALT => self.ralt = down,
            KEY_SYM => self.sym = down,
            _ => return false,
        }
        true
    }
}

pub fn find_keyboard() -> Option<String> {
    if let Ok(p) = std::env::var("ZERO_CELLULAR_EVDEV") {
        return Some(p);
    }
    let by_path = "/dev/input/by-path/platform-3f804000.i2c-event";
    if std::path::Path::new(by_path).exists() {
        return Some(by_path.to_string());
    }
    for i in 0..16 {
        let name = std::fs::read_to_string(format!("/sys/class/input/event{i}/device/name"))
            .unwrap_or_default();
        let low = name.trim().to_lowercase();
        if low == "tca8418c" || low.contains("keyboard") || low.contains("keypad") {
            return Some(format!("/dev/input/event{i}"));
        }
    }
    None
}

pub fn spawn_evdev(path: String, tx: Sender<InputEvent>, quit: Arc<AtomicBool>) -> io::Result<()> {
    let mut file = File::open(&path)?;
    std::thread::Builder::new()
        .name("evdev".into())
        .spawn(move || {
            let fd = file.as_raw_fd();
            let mut mods = Modifiers::default();
            let mut esc_since: Option<Instant> = None;
            let mut last_pct: u8 = 0;
            let mut buf = [0u8; 24 * 16];

            while !quit.load(Ordering::Relaxed) {
                if let Some(t) = esc_since {
                    let elapsed = t.elapsed();
                    if elapsed >= ESC_EXIT_HOLD {
                        let _ = tx.send(InputEvent::ExitRequested);
                        return;
                    }
                    let pct = ((elapsed.as_millis() * 100) / ESC_EXIT_HOLD.as_millis())
                        .clamp(1, 99) as u8;
                    // Only show hold bar once held > 180ms so normal taps don't flicker.
                    if elapsed >= Duration::from_millis(180) && pct != last_pct {
                        last_pct = pct;
                        let _ = tx.send(InputEvent::EscHoldProgress(pct));
                    }
                }

                let mut pfd = libc::pollfd {
                    fd,
                    events: libc::POLLIN,
                    revents: 0,
                };
                let poll_ms = if esc_since.is_some() { 30 } else { 80 };
                let r = unsafe { libc::poll(&mut pfd, 1, poll_ms) };
                if r <= 0 {
                    continue;
                }
                let n = match file.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => n,
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                };

                for ev in buf[..n].chunks_exact(24) {
                    let etype = u16::from_ne_bytes([ev[16], ev[17]]);
                    let code = u16::from_ne_bytes([ev[18], ev[19]]);
                    let value = i32::from_ne_bytes([ev[20], ev[21], ev[22], ev[23]]);
                    if etype != EV_KEY {
                        continue;
                    }

                    if mods.update(code, value != 0) {
                        continue;
                    }

                    // Handle Esc short-press vs long-press exit
                    if code == KEY_ESC || code == KEY_HOMEPAGE {
                        match value {
                            1 => {
                                esc_since = Some(Instant::now());
                                last_pct = 0;
                            }
                            0 => {
                                if let Some(t) = esc_since.take() {
                                    if last_pct > 0 {
                                        last_pct = 0;
                                        let _ = tx.send(InputEvent::EscHoldProgress(0));
                                    }
                                    if t.elapsed() < ESC_EXIT_HOLD {
                                        let _ = tx.send(InputEvent::Esc);
                                    }
                                }
                            }
                            _ => {}
                        }
                        continue;
                    }

                    // Only process press (1) and key repeat (2) for other keys
                    if value == 0 {
                        continue;
                    }

                    // TCA8418C Sym-layer symbols
                    if mods.sym {
                        if let Some(ch) = sym_char(code) {
                            if !mods.ctrl() && !mods.alt() {
                                let _ = tx.send(InputEvent::Char(ch));
                            }
                            continue;
                        }
                    }

                    if let Some(evt) = translate_key(code, &mods) {
                        if tx.send(evt).is_err() {
                            return;
                        }
                    }
                }
            }
        })?;
    Ok(())
}

fn translate_key(code: u16, mods: &Modifiers) -> Option<InputEvent> {
    match code {
        KEY_UP => Some(InputEvent::Up),
        KEY_DOWN => Some(InputEvent::Down),
        KEY_LEFT => Some(InputEvent::Left),
        KEY_RIGHT => Some(InputEvent::Right),
        KEY_PAGEUP => Some(InputEvent::PageUp),
        KEY_PAGEDOWN => Some(InputEvent::PageDown),
        KEY_ENTER | KEY_KPENTER => {
            if mods.ctrl() {
                Some(InputEvent::CtrlEnter)
            } else {
                Some(InputEvent::Enter)
            }
        }
        KEY_TAB => Some(InputEvent::Tab),
        KEY_BACKSPACE => Some(InputEvent::Backspace),
        KEY_DELETE => Some(InputEvent::Delete),
        KEY_HELP | KEY_F1 => Some(InputEvent::HelpToggle),
        KEY_F2 => Some(InputEvent::TabSelect(1)),
        KEY_F3 => Some(InputEvent::TabSelect(2)),
        KEY_VOLUMEUP => Some(InputEvent::VolumeUp),
        KEY_VOLUMEDOWN => Some(InputEvent::VolumeDown),
        KEY_MUTE => Some(InputEvent::MuteToggle),
        KEY_BRIGHTNESSUP => Some(InputEvent::BrightnessUp),
        KEY_BRIGHTNESSDOWN => Some(InputEvent::BrightnessDown),
        KEY_HOME | KEY_END => None,
        _ => {
            if mods.ctrl() || mods.alt() {
                return None;
            }
            text_for(code, mods.shift()).map(InputEvent::Char)
        }
    }
}

/// TCA8418C Sym-layer mapping (from /usr/share/keymaps/tca8418_keypad_m5stack_keymap.map).
pub fn sym_char(code: u16) -> Option<char> {
    Some(match code {
        26 => '!',
        27 => '@',
        39 => '#',
        40 => '$',
        41 => '%',
        43 => '^',
        51 => '&',
        52 => '*',
        53 => '(',
        94 => ')',
        55 => '~',
        69 => '`',
        70 => '_',
        71 => '-',
        72 => '+',
        73 => '=',
        74 => '[',
        75 => ']',
        76 => '{',
        77 => '}',
        79 => ';',
        80 => ':',
        81 => '\'',
        82 => '"',
        83 => '<',
        85 => '>',
        86 => '\\',
        89 => '|',
        90 => ',',
        91 => '.',
        92 => '/',
        93 => '?',
        _ => return None,
    })
}

pub fn text_for(code: u16, shift: bool) -> Option<char> {
    let (lo, hi) = match code {
        2 => ('1', '!'),
        3 => ('2', '@'),
        4 => ('3', '#'),
        5 => ('4', '$'),
        6 => ('5', '%'),
        7 => ('6', '^'),
        8 => ('7', '&'),
        9 => ('8', '*'),
        10 => ('9', '('),
        11 => ('0', ')'),
        12 => ('-', '_'),
        13 => ('=', '+'),
        16 => ('q', 'Q'),
        17 => ('w', 'W'),
        18 => ('e', 'E'),
        19 => ('r', 'R'),
        20 => ('t', 'T'),
        21 => ('y', 'Y'),
        22 => ('u', 'U'),
        23 => ('i', 'I'),
        24 => ('o', 'O'),
        25 => ('p', 'P'),
        26 => ('[', '{'),
        27 => (']', '}'),
        30 => ('a', 'A'),
        31 => ('s', 'S'),
        32 => ('d', 'D'),
        33 => ('f', 'F'),
        34 => ('g', 'G'),
        35 => ('h', 'H'),
        36 => ('j', 'J'),
        37 => ('k', 'K'),
        38 => ('l', 'L'),
        39 => (';', ':'),
        40 => ('\'', '"'),
        41 => ('`', '~'),
        43 => ('\\', '|'),
        44 => ('z', 'Z'),
        45 => ('x', 'X'),
        46 => ('c', 'C'),
        47 => ('v', 'V'),
        48 => ('b', 'B'),
        49 => ('n', 'N'),
        50 => ('m', 'M'),
        51 => (',', '<'),
        52 => ('.', '>'),
        53 => ('/', '?'),
        55 => ('*', '*'),
        57 => (' ', ' '),
        71 => ('7', '7'),
        72 => ('8', '8'),
        73 => ('9', '9'),
        74 => ('-', '-'),
        75 => ('4', '4'),
        76 => ('5', '5'),
        77 => ('6', '6'),
        78 => ('+', '+'),
        79 => ('1', '1'),
        80 => ('2', '2'),
        81 => ('3', '3'),
        82 => ('0', '0'),
        83 => ('.', '.'),
        _ => return None,
    };
    Some(if shift { hi } else { lo })
}
