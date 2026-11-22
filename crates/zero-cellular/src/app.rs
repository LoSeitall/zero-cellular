//! Application state machine and keyboard interaction logic for Zero Cellular.

use crate::client::{
    CallRecord, CallState, DaemonCmd, DaemonEvent, DebugDiag, ModemStatus, NetInfo, SmsMessage,
    VoiceStatus,
};
use crate::config::AppConfig;
use crate::input::InputEvent;
use std::collections::{HashMap, HashSet};
use std::sync::mpsc::Sender;
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tab {
    Phone,
    Sms,
    Settings,
    Debug,
}

#[allow(dead_code)]
impl Tab {
    pub fn next(self) -> Self {
        match self {
            Tab::Phone => Tab::Sms,
            Tab::Sms => Tab::Settings,
            Tab::Settings => Tab::Debug,
            Tab::Debug => Tab::Phone,
        }
    }

    pub fn index(self) -> usize {
        match self {
            Tab::Phone => 0,
            Tab::Sms => 1,
            Tab::Settings => 2,
            Tab::Debug => 3,
        }
    }

    pub fn from_index(i: usize) -> Self {
        match i % 4 {
            0 => Tab::Phone,
            1 => Tab::Sms,
            2 => Tab::Settings,
            _ => Tab::Debug,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DebugSubView {
    Status,
    At,
    Setup,
}

impl DebugSubView {
    pub fn next(self) -> Self {
        match self {
            DebugSubView::Status => DebugSubView::At,
            DebugSubView::At => DebugSubView::Setup,
            DebugSubView::Setup => DebugSubView::Status,
        }
    }

    pub fn prev(self) -> Self {
        match self {
            DebugSubView::Status => DebugSubView::Setup,
            DebugSubView::At => DebugSubView::Status,
            DebugSubView::Setup => DebugSubView::At,
        }
    }
}

#[derive(Clone, Debug)]
pub struct AtLogLine {
    pub text: String,
    pub kind: u8, // 0=cmd (> ...), 1=ok, 2=err, 3=info
}

pub const AT_PRESETS: &[&str] = &[
    "ATI",
    "AT+CPIN?",
    "AT+CSQ",
    "AT+CEREG?",
    "AT+QNWINFO",
    "AT+QCFG=\"ims\"",
    "AT+QCFG=\"volte_disable\"",
    "AT+QCFG=\"usbnet\"",
    "AT+QCFG=\"usbcfg\"",
    "AT+QADBKEY?",
    "AT+QENG=\"servingcell\"",
];

pub const DIAG_ROWS_COUNT: usize = 7;
pub const SETUP_ROWS_COUNT: usize = 5;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PhoneFocus {
    Dialer,
    Recents,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SmsView {
    Threads,
    Thread(String),
    Compose,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ComposeField {
    To,
    Body,
}

#[allow(dead_code)]
#[derive(Clone, Debug)]
pub struct SmsThread {
    pub address: String,
    pub last_body: String,
    pub last_ts: i64,
    pub count: usize,
    pub unread: usize,
}

#[derive(Clone, Debug)]
pub struct Toast {
    pub text: String,
    pub is_err: bool,
    pub expires: Instant,
}

pub const SETTINGS_COUNT: usize = 7;

pub struct AppState {
    pub tab: Tab,
    pub config: AppConfig,
    pub connected: bool,
    pub status: ModemStatus,
    pub net: NetInfo,
    pub voice: VoiceStatus,
    pub call: CallState,
    pub calls: Vec<CallRecord>,
    pub messages: Vec<SmsMessage>,
    pub unread_by_addr: HashMap<String, usize>,

    // Phone state
    pub phone_focus: PhoneFocus,
    pub dial_input: String,
    pub call_sel: usize,
    pub call_scroll: usize,
    pub mic_muted: bool,
    pub dtmf_log: String,
    pub call_connected_at: Option<Instant>,

    // SMS state
    pub sms_view: SmsView,
    pub thread_sel: usize,
    pub thread_scroll: usize,
    pub msg_scroll: usize,
    pub reply_input: String,
    pub compose_to: String,
    pub compose_body: String,
    pub compose_field: ComposeField,

    // Settings state
    pub set_sel: usize,
    pub set_scroll: usize,
    pub confirm_reboot: bool,

    // Debug tab state
    pub debug_sub: DebugSubView,
    pub diag: DebugDiag,
    pub diag_sel: usize,
    pub diag_scroll: usize,
    pub at_input: String,
    pub at_logs: Vec<AtLogLine>,
    pub at_scroll: usize,
    pub at_preset_idx: usize,
    pub setup_sel: usize,
    pub setup_scroll: usize,
    pub confirm_provision: Option<(&'static str, &'static str)>, // (step_id, title)

    // Global overlays & telemetry
    pub show_help: bool,
    pub esc_hold_pct: u8,
    pub toast: Option<Toast>,
    pub battery_pct: Option<u8>,
    pub battery_charging: bool,
    pub tick: u64,
    pub should_quit: bool,
    pub dirty: bool,
}

impl AppState {
    pub fn new(config: AppConfig) -> Self {
        Self {
            tab: Tab::Phone,
            config,
            connected: false,
            status: ModemStatus::default(),
            net: NetInfo::default(),
            voice: VoiceStatus::default(),
            call: CallState::idle(),
            calls: Vec::new(),
            messages: Vec::new(),
            unread_by_addr: HashMap::new(),

            phone_focus: PhoneFocus::Dialer,
            dial_input: String::new(),
            call_sel: 0,
            call_scroll: 0,
            mic_muted: false,
            dtmf_log: String::new(),
            call_connected_at: None,

            sms_view: SmsView::Threads,
            thread_sel: 0,
            thread_scroll: 0,
            msg_scroll: 0,
            reply_input: String::new(),
            compose_to: String::new(),
            compose_body: String::new(),
            compose_field: ComposeField::To,

            set_sel: 0,
            set_scroll: 0,
            confirm_reboot: false,

            debug_sub: DebugSubView::Status,
            diag: DebugDiag::default(),
            diag_sel: 0,
            diag_scroll: 0,
            at_input: String::new(),
            at_logs: vec![AtLogLine {
                text: "Enter AT cmd or Up/Dn for presets".into(),
                kind: 3,
            }],
            at_scroll: 0,
            at_preset_idx: 0,
            setup_sel: 0,
            setup_scroll: 0,
            confirm_provision: None,

            show_help: false,
            esc_hold_pct: 0,
            toast: None,
            battery_pct: read_battery().0,
            battery_charging: read_battery().1,
            tick: 0,
            should_quit: false,
            dirty: true,
        }
    }

    pub fn set_toast(&mut self, text: impl Into<String>, is_err: bool) {
        self.toast = Some(Toast {
            text: text.into(),
            is_err,
            expires: Instant::now() + Duration::from_secs(3),
        });
        self.dirty = true;
    }

    pub fn total_unread(&self) -> usize {
        self.unread_by_addr.values().sum()
    }

    pub fn threads(&self) -> Vec<SmsThread> {
        let mut order: Vec<String> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();
        let mut map: HashMap<String, (String, i64, usize)> = HashMap::new();

        // Messages from daemon are ordered newest-first; sort defensively by (ts, id) desc
        let mut sorted: Vec<&SmsMessage> = self.messages.iter().collect();
        sorted.sort_by(|a, b| b.ts.cmp(&a.ts).then_with(|| b.id.cmp(&a.id)));

        for m in sorted {
            let addr = if m.address.is_empty() {
                "Unknown".to_string()
            } else {
                m.address.clone()
            };
            if seen.insert(addr.clone()) {
                order.push(addr.clone());
                map.insert(addr, (m.body.clone(), m.ts, 1));
            } else if let Some(entry) = map.get_mut(&addr) {
                entry.2 += 1;
            }
        }

        order
            .into_iter()
            .filter_map(|addr| {
                let (last_body, last_ts, count) = map.remove(&addr)?;
                let unread = *self.unread_by_addr.get(&addr).unwrap_or(&0);
                Some(SmsThread {
                    address: addr,
                    last_body,
                    last_ts,
                    count,
                    unread,
                })
            })
            .collect()
    }

    pub fn thread_messages(&self, address: &str) -> Vec<&SmsMessage> {
        let mut list: Vec<&SmsMessage> = self
            .messages
            .iter()
            .filter(|m| {
                let a = if m.address.is_empty() {
                    "Unknown"
                } else {
                    m.address.as_str()
                };
                a == address
            })
            .collect();
        // Oldest first for chat view
        list.sort_by(|a, b| a.ts.cmp(&b.ts).then_with(|| a.id.cmp(&b.id)));
        list
    }

    pub fn active_call_seconds(&self) -> i64 {
        if self.call.phase != "active" {
            return 0;
        }
        if let Some(t) = self.call_connected_at {
            t.elapsed().as_secs() as i64
        } else {
            self.call.duration
        }
    }

    pub fn is_text_input_mode(&self) -> bool {
        if self.show_help || self.confirm_reboot || self.confirm_provision.is_some() || self.call.is_live() {
            return false;
        }
        (matches!(self.tab, Tab::Sms)
            && matches!(self.sms_view, SmsView::Thread(_) | SmsView::Compose))
            || (self.tab == Tab::Debug && self.debug_sub == DebugSubView::At)
    }

    pub fn refresh_battery(&mut self) {
        let (pct, chg) = read_battery();
        if pct != self.battery_pct || chg != self.battery_charging {
            self.battery_pct = pct;
            self.battery_charging = chg;
            self.dirty = true;
        }
    }

    pub fn on_tick(&mut self) {
        self.tick = self.tick.wrapping_add(1);
        if let Some(t) = &self.toast {
            if Instant::now() >= t.expires {
                self.toast = None;
                self.dirty = true;
            }
        }
        if self.call.phase == "active" || self.call.is_live() {
            self.dirty = true;
        }
        if self.tick % 60 == 0 {
            self.refresh_battery();
            self.dirty = true; // update clock minute
        }
    }

    pub fn on_daemon_event(&mut self, ev: DaemonEvent, cmd_tx: &Sender<DaemonCmd>) {
        match ev {
            DaemonEvent::Connected(c) => {
                let became_up = !self.connected && c;
                self.connected = c;
                if became_up {
                    let _ = cmd_tx.send(DaemonCmd::RefreshAll);
                    let _ = cmd_tx.send(DaemonCmd::SetVolume(self.config.speaker_volume));
                    let _ = cmd_tx.send(DaemonCmd::SetMicGain(self.config.mic_gain));
                }
            }
            DaemonEvent::Status(s) => self.status = s,
            DaemonEvent::Net(n) => self.net = n,
            DaemonEvent::Voice(v) => self.voice = v,
            DaemonEvent::Call(c) => {
                let was_active = self.call.phase == "active";
                let now_active = c.phase == "active";
                if !c.is_live() {
                    self.mic_muted = false;
                    self.dtmf_log.clear();
                    self.call_connected_at = None;
                } else if !was_active && now_active {
                    self.call_connected_at = Some(Instant::now());
                    let _ = cmd_tx.send(DaemonCmd::SetVolume(self.config.speaker_volume));
                    let _ = cmd_tx.send(DaemonCmd::SetMicGain(self.config.mic_gain));
                }
                if c.phase == "incoming" {
                    self.tab = Tab::Phone;
                }
                self.call = c;
            }
            DaemonEvent::Calls(list) => {
                self.calls = list;
                if self.call_sel >= self.calls.len() && !self.calls.is_empty() {
                    self.call_sel = self.calls.len() - 1;
                }
            }
            DaemonEvent::Messages(list) => {
                self.messages = list;
                let tlen = self.threads().len();
                if self.thread_sel >= tlen && tlen > 0 {
                    self.thread_sel = tlen - 1;
                }
            }
            DaemonEvent::SmsReceived { address, body } => {
                let viewing_same = self.tab == Tab::Sms
                    && matches!(&self.sms_view, SmsView::Thread(a) if a == &address);
                if !viewing_same {
                    *self.unread_by_addr.entry(address.clone()).or_insert(0) += 1;
                    let preview: String = body.chars().take(18).collect();
                    self.set_toast(format!("SMS {}: {}", address, preview), false);
                }
            }
            DaemonEvent::SmsSentOk { to } => {
                if self.sms_view == SmsView::Compose {
                    self.compose_body.clear();
                    self.sms_view = SmsView::Thread(to);
                    self.msg_scroll = 0;
                } else if matches!(&self.sms_view, SmsView::Thread(_)) {
                    self.reply_input.clear();
                    self.msg_scroll = 0;
                }
            }
            DaemonEvent::Toast { text, is_err } => {
                self.set_toast(text, is_err);
            }
            DaemonEvent::Diag(d) => {
                self.diag = d;
            }
            DaemonEvent::AtResult { cmd, ok, lines } => {
                self.push_at_log(format!("> {}", cmd), 0);
                if lines.is_empty() {
                    self.push_at_log(if ok { "OK".into() } else { "ERROR".into() }, if ok { 1 } else { 2 });
                } else {
                    for l in lines {
                        self.push_at_log(l, if ok { 1 } else { 2 });
                    }
                    if ok {
                        self.push_at_log("OK".into(), 1);
                    }
                }
                self.at_scroll = 0;
            }
            DaemonEvent::ProvisionDone {
                step,
                ok,
                rebooting,
                logs,
            } => {
                self.push_at_log(format!("[Setup: {}]", step), 0);
                for l in &logs {
                    self.push_at_log(l.clone(), if ok { 1 } else { 2 });
                }
                self.at_scroll = 0;
                let msg = if rebooting {
                    "USB saved — modem rebooting (~15s)..."
                } else if ok {
                    "Setup step completed OK"
                } else {
                    "Setup completed with errors (see AT log)"
                };
                self.set_toast(msg, !ok);
            }
        }
        self.dirty = true;
    }

    fn push_at_log(&mut self, text: String, kind: u8) {
        self.at_logs.push(AtLogLine { text, kind });
        if self.at_logs.len() > 80 {
            let drop_n = self.at_logs.len() - 80;
            self.at_logs.drain(0..drop_n);
        }
    }

    pub fn on_input(&mut self, ev: InputEvent, cmd_tx: &Sender<DaemonCmd>) {
        match ev {
            InputEvent::ExitRequested => {
                self.should_quit = true;
                self.dirty = true;
                return;
            }
            InputEvent::EscHoldProgress(pct) => {
                self.esc_hold_pct = pct;
                self.dirty = true;
                return;
            }
            InputEvent::BrightnessUp => {
                if let Some(pct) = adjust_brightness(10) {
                    self.set_toast(format!("Brightness {}%", pct), false);
                }
                return;
            }
            InputEvent::BrightnessDown => {
                if let Some(pct) = adjust_brightness(-10) {
                    self.set_toast(format!("Brightness {}%", pct), false);
                }
                return;
            }
            InputEvent::VolumeUp => {
                self.adjust_volume(5, cmd_tx);
                return;
            }
            InputEvent::VolumeDown => {
                self.adjust_volume(-5, cmd_tx);
                return;
            }
            InputEvent::MuteToggle => {
                if self.call.is_live() {
                    self.toggle_mic_mute(cmd_tx);
                } else {
                    self.set_toast("Mute active during calls", false);
                }
                return;
            }
            InputEvent::HelpToggle => {
                self.show_help = !self.show_help;
                self.dirty = true;
                return;
            }
            _ => {}
        }

        // Help modal swallows keys
        if self.show_help {
            if matches!(ev, InputEvent::Esc | InputEvent::Enter | InputEvent::Char('?')) {
                self.show_help = false;
                self.dirty = true;
            }
            return;
        }

        // Reboot confirmation modal
        if self.confirm_reboot {
            match ev {
                InputEvent::Enter | InputEvent::Char('y') | InputEvent::Char('Y') => {
                    self.confirm_reboot = false;
                    let _ = cmd_tx.send(DaemonCmd::RebootModem);
                    self.dirty = true;
                }
                InputEvent::Esc | InputEvent::Char('n') | InputEvent::Char('N') => {
                    self.confirm_reboot = false;
                    self.dirty = true;
                }
                _ => {}
            }
            return;
        }

        // Provisioning confirmation modal
        if let Some((step, _)) = self.confirm_provision {
            match ev {
                InputEvent::Enter | InputEvent::Char('y') | InputEvent::Char('Y') => {
                    self.confirm_provision = None;
                    self.set_toast("Running setup...", false);
                    let _ = cmd_tx.send(DaemonCmd::Provision(step.to_string()));
                    self.dirty = true;
                }
                InputEvent::Esc | InputEvent::Char('n') | InputEvent::Char('N') => {
                    self.confirm_provision = None;
                    self.dirty = true;
                }
                _ => {}
            }
            return;
        }

        // Live call takes priority on screen
        if self.call.is_live() {
            self.handle_call_input(ev, cmd_tx);
            self.dirty = true;
            return;
        }

        // Per CP0_keys.md: in non-text-input modes, map F/Z/X/C directly to arrows!
        let ev = if !self.is_text_input_mode() {
            match ev {
                InputEvent::Char('f') | InputEvent::Char('F') => InputEvent::Up,
                InputEvent::Char('x') | InputEvent::Char('X') => InputEvent::Down,
                InputEvent::Char('z') | InputEvent::Char('Z') => InputEvent::Left,
                InputEvent::Char('c') | InputEvent::Char('C') => InputEvent::Right,
                InputEvent::Char('?') => {
                    self.show_help = true;
                    self.dirty = true;
                    return;
                }
                other => other,
            }
        } else {
            ev
        };

        // Direct F1..F3 tab jump (when not composing)
        if let InputEvent::TabSelect(idx) = ev {
            self.tab = Tab::from_index(idx);
            self.dirty = true;
            return;
        }

        match self.tab {
            Tab::Phone => self.handle_phone_input(ev, cmd_tx),
            Tab::Sms => self.handle_sms_input(ev, cmd_tx),
            Tab::Settings => self.handle_settings_input(ev, cmd_tx),
            Tab::Debug => self.handle_debug_input(ev, cmd_tx),
        }
        self.dirty = true;
    }

    fn adjust_volume(&mut self, delta: i16, cmd_tx: &Sender<DaemonCmd>) {
        let next = (self.config.speaker_volume as i16 + delta).clamp(0, 100) as u8;
        if next != self.config.speaker_volume {
            self.config.speaker_volume = next;
            self.config.save();
            let _ = cmd_tx.send(DaemonCmd::SetVolume(next));
        }
        self.set_toast(format!("Speaker {}%", next), false);
    }

    fn toggle_mic_mute(&mut self, cmd_tx: &Sender<DaemonCmd>) {
        self.mic_muted = !self.mic_muted;
        let _ = cmd_tx.send(DaemonCmd::SetMute(self.mic_muted));
        self.set_toast(
            if self.mic_muted {
                "Microphone muted"
            } else {
                "Microphone unmuted"
            },
            false,
        );
    }

    fn handle_call_input(&mut self, ev: InputEvent, cmd_tx: &Sender<DaemonCmd>) {
        let ev = match ev {
            InputEvent::Char('f') | InputEvent::Char('F') => InputEvent::Up,
            InputEvent::Char('x') | InputEvent::Char('X') => InputEvent::Down,
            other => other,
        };
        if self.call.phase == "incoming" {
            match ev {
                InputEvent::Enter | InputEvent::Char('a') | InputEvent::Char('A') => {
                    let _ = cmd_tx.send(DaemonCmd::Answer);
                }
                InputEvent::Esc | InputEvent::Char('r') | InputEvent::Char('R') => {
                    let _ = cmd_tx.send(DaemonCmd::Hangup);
                }
                _ => {}
            }
            return;
        }

        match ev {
            InputEvent::Esc | InputEvent::Char('h') | InputEvent::Char('H') => {
                let _ = cmd_tx.send(DaemonCmd::Hangup);
            }
            InputEvent::Char('m') | InputEvent::Char('M') | InputEvent::Char(' ') => {
                self.toggle_mic_mute(cmd_tx);
            }
            InputEvent::Up | InputEvent::Right => self.adjust_volume(5, cmd_tx),
            InputEvent::Down | InputEvent::Left => self.adjust_volume(-5, cmd_tx),
            InputEvent::Char(ch)
                if self.call.phase == "active" && (ch.is_ascii_digit() || ch == '*' || ch == '#') =>
            {
                if self.dtmf_log.len() >= 14 {
                    self.dtmf_log.remove(0);
                }
                self.dtmf_log.push(ch);
                let _ = cmd_tx.send(DaemonCmd::Dtmf(ch.to_string()));
            }
            _ => {}
        }
    }

    fn handle_phone_input(&mut self, ev: InputEvent, cmd_tx: &Sender<DaemonCmd>) {
        match ev {
            InputEvent::Tab => {
                self.tab = self.tab.next();
            }
            InputEvent::Left => {
                self.phone_focus = PhoneFocus::Dialer;
            }
            InputEvent::Right => {
                if !self.calls.is_empty() {
                    self.phone_focus = PhoneFocus::Recents;
                }
            }
            InputEvent::Up => {
                if !self.calls.is_empty() {
                    self.phone_focus = PhoneFocus::Recents;
                    self.call_sel = self.call_sel.saturating_sub(1);
                    self.sync_call_scroll();
                }
            }
            InputEvent::Down => {
                if !self.calls.is_empty() {
                    if self.phone_focus == PhoneFocus::Dialer {
                        self.phone_focus = PhoneFocus::Recents;
                        self.call_sel = 0;
                    } else if self.call_sel + 1 < self.calls.len() {
                        self.call_sel += 1;
                    }
                    self.sync_call_scroll();
                }
            }
            InputEvent::Char(ch) if ch.is_ascii_digit() || ch == '+' || ch == '*' || ch == '#' => {
                self.phone_focus = PhoneFocus::Dialer;
                if self.dial_input.len() < 24 {
                    self.dial_input.push(ch);
                }
            }
            InputEvent::Backspace => {
                self.phone_focus = PhoneFocus::Dialer;
                self.dial_input.pop();
            }
            InputEvent::Esc => {
                if !self.dial_input.is_empty() {
                    self.dial_input.clear();
                    self.phone_focus = PhoneFocus::Dialer;
                } else if self.phone_focus == PhoneFocus::Recents {
                    self.phone_focus = PhoneFocus::Dialer;
                } else {
                    self.set_toast("Hold Esc to exit to APPLaunch", false);
                }
            }
            InputEvent::Char('d') | InputEvent::Char('D') | InputEvent::Delete => {
                if self.phone_focus == PhoneFocus::Recents {
                    if let Some(rec) = self.calls.get(self.call_sel) {
                        let _ = cmd_tx.send(DaemonCmd::DeleteCall(rec.id));
                    }
                } else {
                    self.dial_input.clear();
                }
            }
            InputEvent::Char('r') | InputEvent::Char('R') => {
                let _ = cmd_tx.send(DaemonCmd::RefreshAll);
                self.set_toast("Refreshed", false);
            }
            InputEvent::Enter => {
                let target = match self.phone_focus {
                    PhoneFocus::Dialer => {
                        if !self.dial_input.is_empty() {
                            Some(self.dial_input.clone())
                        } else {
                            self.calls.get(self.call_sel).map(|c| c.number.clone())
                        }
                    }
                    PhoneFocus::Recents => self.calls.get(self.call_sel).map(|c| c.number.clone()),
                };
                if let Some(num) = target {
                    if !num.is_empty() {
                        self.dial_input = num.clone();
                        let _ = cmd_tx.send(DaemonCmd::Dial(num));
                    }
                } else {
                    self.set_toast("Enter a number to dial", true);
                }
            }
            _ => {}
        }
    }

    fn sync_call_scroll(&mut self) {
        const VISIBLE: usize = 4;
        if self.call_sel < self.call_scroll {
            self.call_scroll = self.call_sel;
        } else if self.call_sel >= self.call_scroll + VISIBLE {
            self.call_scroll = self.call_sel + 1 - VISIBLE;
        }
    }

    fn handle_sms_input(&mut self, ev: InputEvent, cmd_tx: &Sender<DaemonCmd>) {
        match self.sms_view.clone() {
            SmsView::Threads => {
                let threads = self.threads();
                match ev {
                    InputEvent::Tab => self.tab = self.tab.next(),
                    InputEvent::Up => {
                        self.thread_sel = self.thread_sel.saturating_sub(1);
                        self.sync_thread_scroll();
                    }
                    InputEvent::Down => {
                        if self.thread_sel + 1 < threads.len() {
                            self.thread_sel += 1;
                            self.sync_thread_scroll();
                        }
                    }
                    InputEvent::Enter | InputEvent::Right => {
                        if let Some(t) = threads.get(self.thread_sel) {
                            self.unread_by_addr.remove(&t.address);
                            self.sms_view = SmsView::Thread(t.address.clone());
                            self.msg_scroll = 0;
                            self.reply_input.clear();
                        } else {
                            self.open_compose(String::new());
                        }
                    }
                    InputEvent::Char('n') | InputEvent::Char('N') => {
                        self.open_compose(String::new());
                    }
                    InputEvent::Char('d') | InputEvent::Char('D') | InputEvent::Delete => {
                        if let Some(t) = threads.get(self.thread_sel) {
                            let _ = cmd_tx.send(DaemonCmd::DeleteThread(t.address.clone()));
                        }
                    }
                    InputEvent::Char('r') | InputEvent::Char('R') => {
                        let _ = cmd_tx.send(DaemonCmd::RefreshLists);
                        self.set_toast("SMS refreshed", false);
                    }
                    _ => {}
                }
            }
            SmsView::Thread(addr) => match ev {
                InputEvent::Esc => {
                    self.sms_view = SmsView::Threads;
                    self.reply_input.clear();
                }
                InputEvent::Up | InputEvent::PageUp => {
                    self.msg_scroll = self.msg_scroll.saturating_add(1);
                }
                InputEvent::Down | InputEvent::PageDown => {
                    self.msg_scroll = self.msg_scroll.saturating_sub(1);
                }
                InputEvent::Backspace => {
                    self.reply_input.pop();
                }
                InputEvent::Char(ch) => {
                    if self.reply_input.chars().count() < 320 {
                        self.reply_input.push(ch);
                    }
                }
                InputEvent::Enter | InputEvent::CtrlEnter => {
                    let body = self.reply_input.trim().to_string();
                    if !body.is_empty() {
                        self.set_toast("Sending SMS...", false);
                        let _ = cmd_tx.send(DaemonCmd::SendSms {
                            to: addr,
                            text: body,
                        });
                    }
                }
                _ => {}
            },
            SmsView::Compose => match ev {
                InputEvent::Esc => {
                    self.sms_view = SmsView::Threads;
                }
                InputEvent::Tab | InputEvent::Up | InputEvent::Down => {
                    self.compose_field = match self.compose_field {
                        ComposeField::To => ComposeField::Body,
                        ComposeField::Body => ComposeField::To,
                    };
                }
                InputEvent::Backspace => match self.compose_field {
                    ComposeField::To => {
                        self.compose_to.pop();
                    }
                    ComposeField::Body => {
                        self.compose_body.pop();
                    }
                },
                InputEvent::Char(ch) => match self.compose_field {
                    ComposeField::To => {
                        if (ch.is_ascii_digit() || ch == '+') && self.compose_to.len() < 24 {
                            self.compose_to.push(ch);
                        }
                    }
                    ComposeField::Body => {
                        if self.compose_body.chars().count() < 320 {
                            self.compose_body.push(ch);
                        }
                    }
                },
                InputEvent::Enter => match self.compose_field {
                    ComposeField::To => {
                        self.compose_field = ComposeField::Body;
                    }
                    ComposeField::Body => {
                        self.submit_compose(cmd_tx);
                    }
                },
                InputEvent::CtrlEnter => {
                    self.submit_compose(cmd_tx);
                }
                _ => {}
            },
        }
    }

    fn open_compose(&mut self, to: String) {
        self.compose_to = to;
        self.compose_body.clear();
        self.compose_field = if self.compose_to.is_empty() {
            ComposeField::To
        } else {
            ComposeField::Body
        };
        self.sms_view = SmsView::Compose;
    }

    fn submit_compose(&mut self, cmd_tx: &Sender<DaemonCmd>) {
        let to = self.compose_to.trim().to_string();
        let text = self.compose_body.trim().to_string();
        if to.is_empty() {
            self.set_toast("Recipient number required", true);
            self.compose_field = ComposeField::To;
            return;
        }
        if text.is_empty() {
            self.set_toast("Message body required", true);
            self.compose_field = ComposeField::Body;
            return;
        }
        self.set_toast("Sending SMS...", false);
        let _ = cmd_tx.send(DaemonCmd::SendSms { to, text });
    }

    fn sync_thread_scroll(&mut self) {
        const VISIBLE: usize = 4;
        if self.thread_sel < self.thread_scroll {
            self.thread_scroll = self.thread_sel;
        } else if self.thread_sel >= self.thread_scroll + VISIBLE {
            self.thread_scroll = self.thread_sel + 1 - VISIBLE;
        }
    }

    fn handle_settings_input(&mut self, ev: InputEvent, cmd_tx: &Sender<DaemonCmd>) {
        match ev {
            InputEvent::Tab => {
                self.tab = self.tab.next();
                if self.tab == Tab::Debug && !self.diag.loaded && self.connected {
                    let _ = cmd_tx.send(DaemonCmd::RunDiag);
                }
            }
            InputEvent::Up => {
                self.set_sel = self.set_sel.saturating_sub(1);
                self.sync_settings_scroll();
            }
            InputEvent::Down => {
                if self.set_sel + 1 < SETTINGS_COUNT {
                    self.set_sel += 1;
                    self.sync_settings_scroll();
                }
            }
            InputEvent::Left => self.activate_setting(-1, cmd_tx),
            InputEvent::Right => self.activate_setting(1, cmd_tx),
            InputEvent::Enter | InputEvent::Char(' ') => self.activate_setting(0, cmd_tx),
            InputEvent::Char('r') | InputEvent::Char('R') => {
                let _ = cmd_tx.send(DaemonCmd::RefreshAll);
                self.set_toast("Status refreshed", false);
            }
            _ => {}
        }
    }

    fn sync_settings_scroll(&mut self) {
        const VISIBLE: usize = 5;
        if self.set_sel < self.set_scroll {
            self.set_scroll = self.set_sel;
        } else if self.set_sel >= self.set_scroll + VISIBLE {
            self.set_scroll = self.set_sel + 1 - VISIBLE;
        }
    }

    fn activate_setting(&mut self, dir: i8, cmd_tx: &Sender<DaemonCmd>) {
        match self.set_sel {
            // 0: Mobile Data (usb0)
            0 => {
                let target = if dir == 0 {
                    !self.net.pdp_active
                } else {
                    dir > 0
                };
                self.set_toast(
                    if target {
                        "Enabling mobile data..."
                    } else {
                        "Disabling mobile data..."
                    },
                    false,
                );
                let _ = cmd_tx.send(DaemonCmd::SetNet(target));
            }
            // 1: VoLTE Voice Runtime
            1 => {
                if dir == 0 {
                    self.set_toast("Loading VoLTE runtime...", false);
                    let _ = cmd_tx.send(DaemonCmd::LoadVoice);
                }
            }
            // 2: Speaker Volume
            2 => {
                let step = if dir == 0 { 5 } else { dir as i16 * 5 };
                let next = if dir == 0 && self.config.speaker_volume >= 100 {
                    20
                } else {
                    (self.config.speaker_volume as i16 + step).clamp(0, 100) as u8
                };
                self.config.speaker_volume = next;
                self.config.save();
                let _ = cmd_tx.send(DaemonCmd::SetVolume(next));
            }
            // 3: Mic Gain
            3 => {
                let step = if dir == 0 { 10 } else { dir as i16 * 10 };
                let next = if dir == 0 && self.config.mic_gain >= 200 {
                    60
                } else {
                    (self.config.mic_gain as i16 + step).clamp(50, 200) as u8
                };
                self.config.mic_gain = next;
                self.config.save();
                let _ = cmd_tx.send(DaemonCmd::SetMicGain(next));
            }
            // 4: Cellular Daemon
            4 => {
                let start = if dir == 0 { !self.connected } else { dir > 0 };
                if start {
                    self.set_toast("Starting zero-celld...", false);
                    let _ = cmd_tx.send(DaemonCmd::StartDaemon);
                } else {
                    self.set_toast("Stopping zero-celld...", false);
                    let _ = cmd_tx.send(DaemonCmd::StopDaemon);
                }
            }
            // 5: Stop Daemon on Exit
            5 => {
                self.config.stop_daemon_on_exit = if dir == 0 {
                    !self.config.stop_daemon_on_exit
                } else {
                    dir > 0
                };
                self.config.save();
            }
            // 6: Reboot 4G Modem
            6 => {
                if dir == 0 {
                    self.confirm_reboot = true;
                }
            }
            _ => {}
        }
    }

    fn handle_debug_input(&mut self, ev: InputEvent, cmd_tx: &Sender<DaemonCmd>) {
        match self.debug_sub {
            DebugSubView::Status => match ev {
                InputEvent::Tab => self.tab = self.tab.next(),
                InputEvent::Left => self.debug_sub = self.debug_sub.prev(),
                InputEvent::Right => self.debug_sub = self.debug_sub.next(),
                InputEvent::Up => {
                    self.diag_sel = self.diag_sel.saturating_sub(1);
                    self.sync_diag_scroll();
                }
                InputEvent::Down => {
                    if self.diag_sel + 1 < DIAG_ROWS_COUNT {
                        self.diag_sel += 1;
                        self.sync_diag_scroll();
                    }
                }
                InputEvent::Enter | InputEvent::Char('r') | InputEvent::Char('R') => {
                    self.set_toast("Checking module status...", false);
                    let _ = cmd_tx.send(DaemonCmd::RunDiag);
                }
                InputEvent::Esc => {
                    self.set_toast("Hold Esc to exit to APPLaunch", false);
                }
                _ => {}
            },
            DebugSubView::At => match ev {
                InputEvent::Tab => self.tab = self.tab.next(),
                InputEvent::Left => {
                    if self.at_input.is_empty() {
                        self.debug_sub = self.debug_sub.prev();
                    }
                }
                InputEvent::Right => {
                    if self.at_input.is_empty() {
                        self.debug_sub = self.debug_sub.next();
                    }
                }
                InputEvent::Esc => {
                    if !self.at_input.is_empty() {
                        self.at_input.clear();
                    } else {
                        self.debug_sub = DebugSubView::Status;
                    }
                }
                InputEvent::Up => {
                    // Cycle built-in AT presets into the input bar
                    self.at_input = AT_PRESETS[self.at_preset_idx].to_string();
                    self.at_preset_idx = (self.at_preset_idx + 1) % AT_PRESETS.len();
                }
                InputEvent::Down => {
                    self.at_preset_idx = if self.at_preset_idx == 0 {
                        AT_PRESETS.len() - 1
                    } else {
                        self.at_preset_idx - 1
                    };
                    self.at_input = AT_PRESETS[self.at_preset_idx].to_string();
                }
                InputEvent::PageUp => {
                    self.at_scroll = self.at_scroll.saturating_add(2);
                }
                InputEvent::PageDown => {
                    self.at_scroll = self.at_scroll.saturating_sub(2);
                }
                InputEvent::Backspace => {
                    self.at_input.pop();
                }
                InputEvent::Char(ch) => {
                    if self.at_input.len() < 80 {
                        self.at_input.push(ch);
                    }
                }
                InputEvent::Enter | InputEvent::CtrlEnter => {
                    let cmd = self.at_input.trim().to_string();
                    if !cmd.is_empty() {
                        self.at_input.clear();
                        let _ = cmd_tx.send(DaemonCmd::SendAt(cmd));
                    }
                }
                _ => {}
            },
            DebugSubView::Setup => match ev {
                InputEvent::Tab => self.tab = self.tab.next(),
                InputEvent::Left => self.debug_sub = self.debug_sub.prev(),
                InputEvent::Right => self.debug_sub = self.debug_sub.next(),
                InputEvent::Up => {
                    self.setup_sel = self.setup_sel.saturating_sub(1);
                    self.sync_setup_scroll();
                }
                InputEvent::Down => {
                    if self.setup_sel + 1 < SETUP_ROWS_COUNT {
                        self.setup_sel += 1;
                        self.sync_setup_scroll();
                    }
                }
                InputEvent::Enter | InputEvent::Char(' ') => match self.setup_sel {
                    0 => self.confirm_provision = Some(("all", "Run 1-Click Full Setup?")),
                    1 => self.confirm_provision = Some(("ims", "Enable VoLTE & IMS (NVRAM)?")),
                    2 => self.confirm_provision = Some(("adb", "Unlock Root ADB (QADBKEY)?")),
                    3 => {
                        self.confirm_provision =
                            Some(("usb", "Set USB 2C7C+ECM+UAC & Reboot?"))
                    }
                    4 => {
                        self.set_toast("Injecting voice drivers...", false);
                        let _ = cmd_tx.send(DaemonCmd::Provision("voice".into()));
                    }
                    _ => {}
                },
                InputEvent::Esc => {
                    self.debug_sub = DebugSubView::Status;
                }
                _ => {}
            },
        }
    }

    fn sync_diag_scroll(&mut self) {
        const VISIBLE: usize = 4;
        if self.diag_sel < self.diag_scroll {
            self.diag_scroll = self.diag_sel;
        } else if self.diag_sel >= self.diag_scroll + VISIBLE {
            self.diag_scroll = self.diag_sel + 1 - VISIBLE;
        }
    }

    fn sync_setup_scroll(&mut self) {
        const VISIBLE: usize = 4;
        if self.setup_sel < self.setup_scroll {
            self.setup_scroll = self.setup_sel;
        } else if self.setup_sel >= self.setup_scroll + VISIBLE {
            self.setup_scroll = self.setup_sel + 1 - VISIBLE;
        }
    }
}

pub fn sms_segment_info(text: &str) -> (usize, usize, usize, bool) {
    let chars = text.chars().count();
    let is_ucs2 = text.chars().any(|c| !c.is_ascii());
    if is_ucs2 {
        if chars <= 70 {
            (chars, 70, 1, true)
        } else {
            let segs = (chars + 66) / 67;
            (chars, segs * 67, segs, true)
        }
    } else if chars <= 160 {
        (chars, 160, 1, false)
    } else {
        let segs = (chars + 152) / 153;
        (chars, segs * 153, segs, false)
    }
}

fn read_battery() -> (Option<u8>, bool) {
    let candidates = [
        "/sys/class/power_supply/bq27220-0",
        "/sys/class/power_supply/BAT0",
        "/sys/class/power_supply/battery",
    ];
    for base in candidates {
        let cap = std::fs::read_to_string(format!("{}/capacity", base))
            .ok()
            .and_then(|s| s.trim().parse::<u8>().ok());
        if let Some(pct) = cap {
            let status = std::fs::read_to_string(format!("{}/status", base)).unwrap_or_default();
            let charging = status.trim().eq_ignore_ascii_case("charging");
            return (Some(pct.min(100)), charging);
        }
    }
    (None, false)
}

fn adjust_brightness(delta_pct: i32) -> Option<i32> {
    let base = "/sys/class/backlight/backlight";
    let max: i32 = std::fs::read_to_string(format!("{}/max_brightness", base))
        .ok()?
        .trim()
        .parse()
        .ok()?;
    if max <= 0 {
        return None;
    }
    let cur: i32 = std::fs::read_to_string(format!("{}/brightness", base))
        .ok()?
        .trim()
        .parse()
        .ok()?;
    let cur_pct = (cur * 100 + max / 2) / max;
    let next_pct = (cur_pct + delta_pct).clamp(5, 100);
    let next_raw = ((next_pct * max + 50) / 100).clamp(1, max);
    std::fs::write(format!("{}/brightness", base), format!("{}\n", next_raw)).ok()?;
    Some(next_pct)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sms_segment_counts_ascii_and_cjk() {
        assert_eq!(sms_segment_info("Hello"), (5, 160, 1, false));
        assert_eq!(sms_segment_info(&"a".repeat(161)), (161, 306, 2, false));
        assert_eq!(sms_segment_info("你好世界"), (4, 70, 1, true));
        assert_eq!(sms_segment_info(&"中".repeat(71)), (71, 134, 2, true));
    }
}
