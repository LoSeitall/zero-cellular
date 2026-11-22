//! Native 320×170 CardputerZero dark-mode UI renderer for Zero Cellular.
//!
//! Color language mirrors the redesigned app icon: deep midnight-teal canvas,
//! crisp elevated cards, pure white typography (>=12px), and mint-cyan accent.

use crate::app::{
    sms_segment_info, AppState, ComposeField, DebugSubView, PhoneFocus, SmsView, Tab,
    DIAG_ROWS_COUNT, SETTINGS_COUNT, SETUP_ROWS_COUNT,
};
use crate::fb::{Canvas, Color, Rect, H, W};
use crate::font::FontEngine;

// Midnight-teal & mint-cyan brand palette
const BG: Color = Color::rgb(10, 19, 30);
const TOPBAR_BG: Color = Color::rgb(13, 25, 39);
const CARD_BG: Color = Color::rgb(19, 34, 52);
const CARD_SEL: Color = Color::rgb(26, 50, 73);
const CARD_BORDER: Color = Color::rgb(37, 59, 82);
const DIVIDER: Color = Color::rgb(31, 50, 70);
const BAR_BG: Color = Color::rgb(13, 24, 38);

const ACCENT: Color = Color::rgb(56, 232, 181); // Signature mint-cyan
const ACCENT_DARK: Color = Color::rgb(8, 22, 26);
const GREEN: Color = Color::rgb(46, 213, 115);
const AMBER: Color = Color::rgb(255, 179, 43);
const RED: Color = Color::rgb(255, 92, 108);
const CYAN_SOFT: Color = Color::rgb(112, 214, 255);

const TEXT_PRI: Color = Color::rgb(250, 252, 255);
const TEXT_SEC: Color = Color::rgb(184, 206, 228);
const TEXT_DIM: Color = Color::rgb(134, 158, 184);

const BUBBLE_IN: Color = Color::rgb(24, 41, 61);
const BUBBLE_IN_BD: Color = Color::rgb(43, 68, 96);
const BUBBLE_OUT: Color = Color::rgb(19, 68, 79);
const BUBBLE_OUT_BD: Color = Color::rgb(42, 126, 140);

const TOP_H: i32 = 22;
const BOT_Y: i32 = 148;
const CONTENT_Y: i32 = TOP_H + 1;
const CONTENT_H: i32 = BOT_Y - CONTENT_Y; // 125 px

pub fn render(canvas: &mut Canvas, font: &mut FontEngine, app: &AppState) {
    canvas.reset_clip();
    canvas.clear(BG);

    draw_top_bar(canvas, font, app);

    if app.call.is_live() {
        draw_call_screen(canvas, font, app);
    } else {
        match app.tab {
            Tab::Phone => draw_phone_view(canvas, font, app),
            Tab::Sms => draw_sms_view(canvas, font, app),
            Tab::Settings => draw_settings_view(canvas, font, app),
            Tab::Debug => draw_debug_view(canvas, font, app),
        }
    }

    draw_bottom_bar(canvas, font, app);

    if let Some(toast) = &app.toast {
        draw_toast(canvas, font, &toast.text, toast.is_err);
    }
    if app.confirm_reboot {
        draw_confirm_modal(
            canvas,
            font,
            "Reboot 4G Modem?",
            "Network & voice reconnect in ~15s.",
            "[Enter] Reboot",
            RED,
        );
    }
    if let Some((_, title)) = app.confirm_provision {
        draw_confirm_modal(
            canvas,
            font,
            title,
            "Writes QDC507 config (never flashes FW).",
            "[Enter] Run",
            ACCENT,
        );
    }
    if app.show_help {
        draw_help_modal(canvas, font);
    }
    if app.esc_hold_pct > 0 {
        draw_esc_hold_overlay(canvas, font, app.esc_hold_pct);
    }
}

// ---------- Top Status & Navigation Bar (y = 0..22) ----------

fn draw_top_bar(canvas: &mut Canvas, font: &mut FontEngine, app: &AppState) {
    canvas.fill_rect(0, 0, W as i32, TOP_H, TOPBAR_BG);
    canvas.hline(0, TOP_H, W as i32, DIVIDER);

    // Tab pills on the left (4 compact tabs: Phone | SMS | Set | Dbg)
    let unread = app.total_unread();
    let tabs = [
        (Tab::Phone, "Phone"),
        (Tab::Sms, "SMS"),
        (Tab::Settings, "Set"),
        (Tab::Debug, "Dbg"),
    ];
    let mut x = 3;
    for (tab, label) in tabs {
        let active = app.tab == tab && !app.call.is_live();
        let tw = font.measure(label, 12, active);
        let extra = if tab == Tab::Sms && unread > 0 { 9 } else { 0 };
        let pw = tw + 10 + extra;
        if active {
            canvas.fill_round_rect(x, 3, pw, 16, 4, ACCENT);
            font.draw(canvas, x + 5, 4, label, 12, true, ACCENT_DARK);
        } else {
            font.draw(canvas, x + 5, 4, label, 12, false, TEXT_SEC);
        }
        if tab == Tab::Sms && unread > 0 {
            let dot_col = if active { ACCENT_DARK } else { RED };
            canvas.fill_circle(x + pw - 5, 11, 3, dot_col);
        }
        x += pw + 1;
    }

    // Right side telemetry: [Signal bars] [4G/OFF] [Battery] [HH:MM]
    let clock = format_local_hhmm();
    let clk_w = font.measure(&clock, 12, true);
    let clk_x = W as i32 - clk_w - 5;
    font.draw(canvas, clk_x, 4, &clock, 12, true, TEXT_PRI);

    // Battery pill
    let mut rx = clk_x - 6;
    if let Some(pct) = app.battery_pct {
        let btxt = format!("{}%", pct);
        let bw = font.measure(&btxt, 12, false);
        rx -= bw;
        let bcol = if app.battery_charging {
            ACCENT
        } else if pct <= 15 {
            RED
        } else {
            TEXT_SEC
        };
        font.draw(canvas, rx, 4, &btxt, 12, false, bcol);
        rx -= 5;
    }

    // Network tech badge
    let tech = if !app.connected {
        "OFF"
    } else {
        app.status.short_tech()
    };
    let tech_col = if !app.connected {
        RED
    } else if app.status.registered {
        ACCENT
    } else {
        AMBER
    };
    let tech_w = font.measure(tech, 12, true);
    rx -= tech_w;
    font.draw(canvas, rx, 4, tech, 12, true, tech_col);

    // 4 signal bars immediately left of tech
    let bars = if app.connected { app.status.bars() } else { 0 };
    let bx = rx - 18;
    for i in 0..4u8 {
        let bh = 3 + i as i32 * 3;
        let by = 17 - bh;
        let col = if i < bars {
            if bars >= 3 {
                ACCENT
            } else {
                AMBER
            }
        } else {
            CARD_BORDER
        };
        canvas.fill_rect(bx + i as i32 * 4, by, 3, bh, col);
    }
}

// ---------- Phone View (Left Dialer + Modem Card | Right Recent Calls) ----------

fn draw_phone_view(canvas: &mut Canvas, font: &mut FontEngine, app: &AppState) {
    let left_x = 5;
    let left_w = 144;
    let right_x = 154;
    let right_w = W as i32 - right_x - 5; // 161 px

    // 1. Dialer input card
    let dial_y = CONTENT_Y + 4;
    let dial_h = 44;
    let dial_focused = app.phone_focus == PhoneFocus::Dialer;
    canvas.fill_round_rect(left_x, dial_y, left_w, dial_h, 6, CARD_BG);
    canvas.draw_round_rect(
        left_x,
        dial_y,
        left_w,
        dial_h,
        6,
        if dial_focused { ACCENT } else { CARD_BORDER },
    );
    font.draw(canvas, left_x + 7, dial_y + 3, "DIAL NUMBER", 11, true, TEXT_SEC);

    let num_y = dial_y + 18;
    canvas.set_clip(Rect::new(left_x + 6, num_y - 1, left_w - 12, 23));
    if app.dial_input.is_empty() {
        font.draw(canvas, left_x + 7, num_y + 2, "Type digits...", 13, false, TEXT_DIM);
    } else {
        let tw = font.measure(&app.dial_input, 17, true);
        let max_w = left_w - 18;
        let dx = if tw > max_w {
            left_x + 7 - (tw - max_w)
        } else {
            left_x + 7
        };
        let drawn = font.draw(canvas, dx, num_y, &app.dial_input, 17, true, TEXT_PRI);
        if dial_focused && (app.tick / 8) % 2 == 0 {
            canvas.fill_rect(dx + drawn + 2, num_y + 1, 2, 16, ACCENT);
        }
    }
    canvas.reset_clip();

    // 2. Modem / Signal status card
    let st_y = dial_y + dial_h + 5;
    let st_h = BOT_Y - st_y - 4; // 68 px
    canvas.fill_round_rect(left_x, st_y, left_w, st_h, 6, CARD_BG);
    canvas.draw_round_rect(left_x, st_y, left_w, st_h, 6, CARD_BORDER);

    let op = if !app.connected {
        "Daemon offline"
    } else if !app.status.operator.is_empty() {
        friendly_operator(&app.status.operator)
    } else if app.status.registered {
        "Registered"
    } else {
        "Searching..."
    };
    let op_col = if !app.connected { RED } else { TEXT_PRI };
    font.draw_truncated(canvas, left_x + 7, st_y + 5, op, left_w - 14, 13, true, op_col);

    // Band + RSRP row
    let sig_line = if !app.connected {
        "Check Settings".to_string()
    } else {
        let band = short_band(if app.status.band.is_empty() {
            app.status.tech.as_str()
        } else {
            app.status.band.as_str()
        });
        let dbm = app
            .status
            .rsrp
            .or(app.status.csq)
            .map(|v| format!("{} dBm", v))
            .unwrap_or_else(|| "-- dBm".into());
        if band.is_empty() {
            dbm
        } else {
            format!("{} · {}", band, dbm)
        }
    };
    font.draw_truncated(
        canvas,
        left_x + 7,
        st_y + 22,
        &sig_line,
        left_w - 14,
        12,
        false,
        TEXT_SEC,
    );

    // Compact status pills: Data ON/OFF + VoLTE Ready/Wait
    let pill_y = st_y + 42;
    draw_status_pill(
        canvas,
        font,
        left_x + 6,
        pill_y,
        62,
        if app.net.pdp_active { "Data ON" } else { "Data OFF" },
        app.net.pdp_active,
    );
    draw_status_pill(
        canvas,
        font,
        left_x + 72,
        pill_y,
        66,
        if app.voice.drivers_loaded {
            "VoLTE OK"
        } else {
            "VoLTE --"
        },
        app.voice.drivers_loaded,
    );

    // 3. Right Panel: Recent Calls
    let rec_y = CONTENT_Y + 4;
    let rec_h = BOT_Y - rec_y - 4; // 117 px
    let rec_focused = app.phone_focus == PhoneFocus::Recents;
    canvas.fill_round_rect(right_x, rec_y, right_w, rec_h, 6, CARD_BG);
    canvas.draw_round_rect(
        right_x,
        rec_y,
        right_w,
        rec_h,
        6,
        if rec_focused { ACCENT } else { CARD_BORDER },
    );

    let hdr = format!("Recent Calls ({})", app.calls.len());
    font.draw(canvas, right_x + 7, rec_y + 3, &hdr, 12, true, TEXT_SEC);
    canvas.hline(right_x + 4, rec_y + 18, right_w - 8, DIVIDER);

    let list_y = rec_y + 20;
    let list_h = rec_h - 22;
    let row_h = 24;
    let visible = 4usize;

    if app.calls.is_empty() {
        font.draw(
            canvas,
            right_x + 14,
            list_y + 34,
            "No recent calls",
            12,
            false,
            TEXT_DIM,
        );
    } else {
        let has_scroll = app.calls.len() > visible;
        let row_w = if has_scroll { right_w - 13 } else { right_w - 8 };
        canvas.set_clip(Rect::new(right_x + 2, list_y, right_w - 4, list_h));
        for i in 0..visible {
            let idx = app.call_scroll + i;
            let Some(rec) = app.calls.get(idx) else {
                break;
            };
            let ry = list_y + i as i32 * row_h;
            let selected = rec_focused && idx == app.call_sel;
            if selected {
                canvas.fill_round_rect(right_x + 4, ry + 1, row_w, row_h - 2, 4, CARD_SEL);
                canvas.fill_rect(right_x + 4, ry + 4, 2, row_h - 8, ACCENT);
            }

            let (dir_tag, dir_col) = if rec.outcome == "missed" || rec.outcome == "rejected" {
                ("!", RED)
            } else if rec.direction == "in" {
                ("<", CYAN_SOFT)
            } else {
                (">", GREEN)
            };
            font.draw(canvas, right_x + 9, ry + 5, dir_tag, 12, true, dir_col);

            let num_text = if rec.number.is_empty() {
                "Unknown"
            } else {
                rec.number.as_str()
            };
            let meta = if rec.duration > 0 {
                format_mmss(rec.duration)
            } else {
                short_outcome(&rec.outcome).to_string()
            };
            let meta_w = font.measure(&meta, 12, false);
            let num_max = (row_w - 22 - meta_w).max(30);
            font.draw_truncated(
                canvas,
                right_x + 19,
                ry + 4,
                num_text,
                num_max,
                13,
                selected,
                TEXT_PRI,
            );
            font.draw(
                canvas,
                right_x + 4 + row_w - meta_w - 4,
                ry + 5,
                &meta,
                12,
                false,
                if rec.outcome == "missed" { RED } else { TEXT_SEC },
            );
        }
        canvas.reset_clip();

        if has_scroll {
            draw_scrollbar(
                canvas,
                right_x + right_w - 6,
                list_y + 2,
                list_h - 4,
                app.call_scroll,
                visible,
                app.calls.len(),
            );
        }
    }
}

fn draw_status_pill(
    canvas: &mut Canvas,
    font: &mut FontEngine,
    x: i32,
    y: i32,
    w: i32,
    label: &str,
    on: bool,
) {
    let bg = if on {
        Color::rgb(17, 56, 52)
    } else {
        Color::rgb(29, 41, 56)
    };
    let bd = if on { ACCENT } else { CARD_BORDER };
    let fg = if on { ACCENT } else { TEXT_SEC };
    canvas.fill_round_rect(x, y, w, 19, 4, bg);
    canvas.draw_round_rect(x, y, w, 19, 4, bd);
    let tw = font.measure(label, 11, true);
    font.draw(canvas, x + (w - tw) / 2, y + 3, label, 11, true, fg);
}

// ---------- Live / Incoming Call Screen ----------

fn draw_call_screen(canvas: &mut Canvas, font: &mut FontEngine, app: &AppState) {
    let x = 14;
    let y = CONTENT_Y + 6;
    let w = W as i32 - 28;
    let h = CONTENT_H - 12;

    canvas.fill_round_rect(x, y, w, h, 8, CARD_BG);
    let accent = match app.call.phase.as_str() {
        "incoming" => AMBER,
        "active" => GREEN,
        _ => ACCENT,
    };
    canvas.draw_round_rect(x, y, w, h, 8, accent);

    // Phase badge
    let phase_label = match app.call.phase.as_str() {
        "incoming" => "INCOMING CALL",
        "dialing" => "DIALING...",
        "alerting" => "RINGING...",
        "active" => "CONNECTED · VoLTE",
        _ => "CALL",
    };
    let bw = font.measure(phase_label, 11, true) + 18;
    let bx = (W as i32 - bw) / 2;
    canvas.fill_round_rect(bx, y + 8, bw, 18, 9, accent);
    font.draw(canvas, bx + 9, y + 10, phase_label, 11, true, ACCENT_DARK);

    // Caller number (centered, bold 18px)
    let num = if app.call.number.is_empty() {
        "Unknown Number"
    } else {
        app.call.number.as_str()
    };
    let nw = font.measure(num, 18, true).min(w - 16);
    font.draw_truncated(
        canvas,
        (W as i32 - nw) / 2,
        y + 32,
        num,
        w - 16,
        18,
        true,
        TEXT_PRI,
    );

    if app.call.phase == "incoming" {
        let sub = "Press [Enter] to answer or [Esc] to reject";
        let sw = font.measure(sub, 12, false);
        font.draw(canvas, (W as i32 - sw) / 2, y + 66, sub, 12, false, TEXT_SEC);
        return;
    }

    // Call timer + optional DTMF echo
    let timer = if app.call.phase == "active" {
        format_mmss(app.active_call_seconds())
    } else {
        "00:00".to_string()
    };
    let status_row = if app.dtmf_log.is_empty() {
        timer
    } else {
        format!("{}   DTMF: {}", timer, app.dtmf_log)
    };
    let tw = font.measure(&status_row, 13, true);
    font.draw(
        canvas,
        (W as i32 - tw) / 2,
        y + 56,
        &status_row,
        13,
        true,
        ACCENT,
    );

    // Speaker volume bar + Mic Mute pill
    let ctrl_y = y + 80;
    let bar_x = x + 14;
    let bar_w = 160;
    font.draw(
        canvas,
        bar_x,
        ctrl_y + 2,
        &format!("VOL {}%", app.config.speaker_volume),
        11,
        true,
        TEXT_SEC,
    );
    let track_x = bar_x + 70;
    let track_w = bar_w - 70;
    canvas.fill_round_rect(track_x, ctrl_y + 5, track_w, 8, 4, BG);
    let fill_w = (track_w * app.config.speaker_volume as i32) / 100;
    if fill_w > 0 {
        canvas.fill_round_rect(track_x, ctrl_y + 5, fill_w.max(6), 8, 4, ACCENT);
    }

    // Mic mute indicator pill
    let mute_x = x + w - 98;
    let (mlabel, mbg, mbd, mfg) = if app.mic_muted {
        ("MIC MUTED", Color::rgb(72, 22, 30), RED, RED)
    } else {
        ("MIC LIVE", Color::rgb(17, 56, 52), ACCENT, ACCENT)
    };
    canvas.fill_round_rect(mute_x, ctrl_y - 1, 84, 20, 5, mbg);
    canvas.draw_round_rect(mute_x, ctrl_y - 1, 84, 20, 5, mbd);
    let mw = font.measure(mlabel, 11, true);
    font.draw(canvas, mute_x + (84 - mw) / 2, ctrl_y + 3, mlabel, 11, true, mfg);
}

// ---------- SMS Views (Threads / Conversation / Compose) ----------

fn draw_sms_view(canvas: &mut Canvas, font: &mut FontEngine, app: &AppState) {
    match &app.sms_view {
        SmsView::Threads => draw_sms_threads(canvas, font, app),
        SmsView::Thread(addr) => draw_sms_thread(canvas, font, app, addr),
        SmsView::Compose => draw_sms_compose(canvas, font, app),
    }
}

fn draw_sms_threads(canvas: &mut Canvas, font: &mut FontEngine, app: &AppState) {
    let threads = app.threads();
    let x = 5;
    let y = CONTENT_Y + 4;
    let w = W as i32 - 10;
    let h = CONTENT_H - 8;

    if threads.is_empty() {
        canvas.fill_round_rect(x, y, w, h, 6, CARD_BG);
        canvas.draw_round_rect(x, y, w, h, 6, CARD_BORDER);
        let msg = "No SMS conversations yet";
        let mw = font.measure(msg, 13, true);
        font.draw(canvas, (W as i32 - mw) / 2, y + 40, msg, 13, true, TEXT_SEC);
        let sub = "Press [N] to compose a new message";
        let sw = font.measure(sub, 12, false);
        font.draw(canvas, (W as i32 - sw) / 2, y + 60, sub, 12, false, TEXT_DIM);
        return;
    }

    let visible = 4usize;
    let row_h = 29;
    let has_scroll = threads.len() > visible;
    let card_w = if has_scroll { w - 8 } else { w };

    canvas.set_clip(Rect::new(x, y, w, h));
    for i in 0..visible {
        let idx = app.thread_scroll + i;
        let Some(t) = threads.get(idx) else {
            break;
        };
        let ry = y + i as i32 * row_h;
        let sel = idx == app.thread_sel;
        canvas.fill_round_rect(x, ry, card_w, row_h - 3, 5, if sel { CARD_SEL } else { CARD_BG });
        canvas.draw_round_rect(
            x,
            ry,
            card_w,
            row_h - 3,
            5,
            if sel { ACCENT } else { CARD_BORDER },
        );
        if sel {
            canvas.fill_rect(x + 1, ry + 4, 3, row_h - 11, ACCENT);
        }

        // Sender + unread badge
        let mut sx = x + 9;
        if t.unread > 0 {
            canvas.fill_circle(sx + 3, ry + 8, 3, ACCENT);
            sx += 10;
        }
        let ts = format_short_ts(t.last_ts);
        let ts_w = font.measure(&ts, 10, false);
        font.draw_truncated(
            canvas,
            sx,
            ry + 2,
            &t.address,
            card_w - (sx - x) - ts_w - 10,
            12,
            true,
            TEXT_PRI,
        );
        font.draw(
            canvas,
            x + card_w - ts_w - 6,
            ry + 3,
            &ts,
            10,
            false,
            TEXT_DIM,
        );

        let clean_body = t.last_body.replace('\n', " ");
        font.draw_truncated(
            canvas,
            x + 9,
            ry + 14,
            &clean_body,
            card_w - 18,
            12,
            false,
            TEXT_SEC,
        );
    }
    canvas.reset_clip();

    if has_scroll {
        draw_scrollbar(
            canvas,
            x + w - 4,
            y + 2,
            h - 4,
            app.thread_scroll,
            visible,
            threads.len(),
        );
    }
}

fn draw_sms_thread(canvas: &mut Canvas, font: &mut FontEngine, app: &AppState, addr: &str) {
    let msgs = app.thread_messages(addr);

    // Compact thread header
    let hdr_y = CONTENT_Y;
    canvas.fill_rect(0, hdr_y, W as i32, 18, Color::rgb(15, 29, 44));
    canvas.hline(0, hdr_y + 18, W as i32, DIVIDER);
    font.draw_truncated(canvas, 8, hdr_y + 2, addr, 220, 12, true, ACCENT);
    let cnt = format!("{} msgs", msgs.len());
    let cw = font.measure(&cnt, 11, false);
    font.draw(canvas, W as i32 - cw - 8, hdr_y + 3, &cnt, 11, false, TEXT_DIM);

    // Chat bubbles viewport
    let chat_y = hdr_y + 20;
    let input_h = 22;
    let input_y = BOT_Y - input_h - 3;
    let chat_h = input_y - chat_y - 3;

    // Pre-layout bubbles bottom-up so newest sits cleanly at bottom
    let max_bw = 236;
    struct Bubble {
        outgoing: bool,
        lines: Vec<String>,
        box_w: i32,
        box_h: i32,
    }
    let mut bubbles = Vec::with_capacity(msgs.len());
    for m in &msgs {
        let lines = font.wrap(&m.body, max_bw - 14, 13, false);
        let mut widest = 44;
        for l in &lines {
            widest = widest.max(font.measure(l, 13, false));
        }
        let box_w = (widest + 14).min(max_bw);
        let box_h = lines.len() as i32 * 16 + 6;
        bubbles.push(Bubble {
            outgoing: m.direction == "out",
            lines,
            box_w,
            box_h,
        });
    }

    let total_h: i32 = bubbles.iter().map(|b| b.box_h + 4).sum();
    let max_scroll_px = (total_h - chat_h).max(0);
    let scroll_px = (app.msg_scroll as i32 * 22).min(max_scroll_px);

    canvas.set_clip(Rect::new(0, chat_y, W as i32, chat_h));
    let mut cur_y = if total_h <= chat_h {
        chat_y + 2
    } else {
        chat_y + chat_h - total_h + scroll_px
    };

    for b in &bubbles {
        if cur_y + b.box_h >= chat_y && cur_y <= chat_y + chat_h {
            let bx = if b.outgoing {
                W as i32 - b.box_w - 8
            } else {
                8
            };
            let (bg, bd) = if b.outgoing {
                (BUBBLE_OUT, BUBBLE_OUT_BD)
            } else {
                (BUBBLE_IN, BUBBLE_IN_BD)
            };
            canvas.fill_round_rect(bx, cur_y, b.box_w, b.box_h, 5, bg);
            canvas.draw_round_rect(bx, cur_y, b.box_w, b.box_h, 5, bd);
            for (li, line) in b.lines.iter().enumerate() {
                font.draw(
                    canvas,
                    bx + 7,
                    cur_y + 3 + li as i32 * 16,
                    line,
                    13,
                    false,
                    TEXT_PRI,
                );
            }
        }
        cur_y += b.box_h + 4;
    }
    canvas.reset_clip();

    if max_scroll_px > 0 {
        let total_steps = ((total_h + 21) / 22) as usize;
        let vis_steps = ((chat_h + 21) / 22).max(1) as usize;
        let top_off = total_steps
            .saturating_sub(vis_steps)
            .saturating_sub(app.msg_scroll);
        draw_scrollbar(
            canvas,
            W as i32 - 5,
            chat_y + 2,
            chat_h - 4,
            top_off,
            vis_steps,
            total_steps,
        );
    }

    // Reply box at bottom of content area
    canvas.fill_round_rect(6, input_y, W as i32 - 12, input_h, 5, CARD_BG);
    canvas.draw_round_rect(6, input_y, W as i32 - 12, input_h, 5, ACCENT);
    canvas.set_clip(Rect::new(11, input_y + 1, W as i32 - 22, input_h - 2));
    if app.reply_input.is_empty() {
        font.draw(
            canvas,
            12,
            input_y + 4,
            "Type reply, Enter to send...",
            12,
            false,
            TEXT_DIM,
        );
    } else {
        let tw = font.measure(&app.reply_input, 12, false);
        let max_w = W as i32 - 28;
        let dx = if tw > max_w { 12 - (tw - max_w) } else { 12 };
        let drawn = font.draw(canvas, dx, input_y + 4, &app.reply_input, 12, false, TEXT_PRI);
        if (app.tick / 8) % 2 == 0 {
            canvas.fill_rect(dx + drawn + 1, input_y + 4, 2, 13, ACCENT);
        }
    }
    canvas.reset_clip();
}

fn draw_sms_compose(canvas: &mut Canvas, font: &mut FontEngine, app: &AppState) {
    let x = 6;
    let w = W as i32 - 12;

    // To: field
    let to_y = CONTENT_Y + 5;
    let to_h = 24;
    let to_focus = app.compose_field == ComposeField::To;
    canvas.fill_round_rect(x, to_y, w, to_h, 5, CARD_BG);
    canvas.draw_round_rect(
        x,
        to_y,
        w,
        to_h,
        5,
        if to_focus { ACCENT } else { CARD_BORDER },
    );
    font.draw(canvas, x + 8, to_y + 5, "To:", 12, true, TEXT_SEC);
    let to_val_x = x + 34;
    if app.compose_to.is_empty() {
        font.draw(
            canvas,
            to_val_x,
            to_y + 5,
            "Phone number (+86...)",
            12,
            false,
            TEXT_DIM,
        );
    } else {
        let drawn = font.draw(canvas, to_val_x, to_y + 5, &app.compose_to, 12, true, TEXT_PRI);
        if to_focus && (app.tick / 8) % 2 == 0 {
            canvas.fill_rect(to_val_x + drawn + 2, to_y + 5, 2, 13, ACCENT);
        }
    }

    // Message: multi-line field
    let msg_y = to_y + to_h + 6;
    let msg_h = BOT_Y - msg_y - 5;
    let body_focus = app.compose_field == ComposeField::Body;
    canvas.fill_round_rect(x, msg_y, w, msg_h, 5, CARD_BG);
    canvas.draw_round_rect(
        x,
        msg_y,
        w,
        msg_h,
        5,
        if body_focus { ACCENT } else { CARD_BORDER },
    );

    let (chars, limit, segs, ucs2) = sms_segment_info(&app.compose_body);
    let enc = if ucs2 { "UCS-2" } else { "GSM" };
    let counter = format!("{}/{} ({} {})", chars, limit, segs, enc);
    font.draw(canvas, x + 8, msg_y + 4, "Message", 11, true, TEXT_SEC);
    let cw = font.measure(&counter, 10, false);
    font.draw(canvas, x + w - cw - 8, msg_y + 5, &counter, 10, false, TEXT_DIM);
    canvas.hline(x + 6, msg_y + 18, w - 12, DIVIDER);

    let body_y = msg_y + 22;
    let body_h = msg_h - 26;
    canvas.set_clip(Rect::new(x + 6, body_y, w - 12, body_h));
    if app.compose_body.is_empty() {
        font.draw(
            canvas,
            x + 8,
            body_y + 2,
            "Type message text...",
            12,
            false,
            TEXT_DIM,
        );
    } else {
        let lines = font.wrap(&app.compose_body, w - 18, 12, false);
        let max_lines = (body_h / 14).max(1) as usize;
        let start = lines.len().saturating_sub(max_lines);
        for (i, line) in lines[start..].iter().enumerate() {
            let ly = body_y + i as i32 * 14;
            let drawn = font.draw(canvas, x + 8, ly, line, 12, false, TEXT_PRI);
            if body_focus && start + i + 1 == lines.len() && (app.tick / 8) % 2 == 0 {
                canvas.fill_rect(x + 8 + drawn + 1, ly + 1, 2, 12, ACCENT);
            }
        }
    }
    canvas.reset_clip();
}

// ---------- Settings View (Row-snapped clipped list) ----------

fn draw_settings_view(canvas: &mut Canvas, font: &mut FontEngine, app: &AppState) {
    let x = 5;
    let y = CONTENT_Y + 4;
    let w = W as i32 - 10;
    let h = CONTENT_H - 8;
    let visible = 5usize;
    let row_h = 23;
    let card_w = w - 8;

    let data_val = if !app.connected {
        ("Offline".to_string(), TEXT_DIM)
    } else if app.net.pdp_active {
        let ip = app
            .net
            .ipv4
            .first()
            .cloned()
            .unwrap_or_else(|| "ON".into());
        (format!("ON · {}", ip), ACCENT)
    } else {
        ("OFF".to_string(), TEXT_SEC)
    };

    let voice_val = if !app.connected {
        ("Offline".to_string(), TEXT_DIM)
    } else if app.voice.drivers_loaded {
        ("Ready".to_string(), ACCENT)
    } else {
        ("Load >".to_string(), AMBER)
    };

    let rows: [(&str, String, Color); SETTINGS_COUNT] = [
        ("Mobile Data", data_val.0, data_val.1),
        ("VoLTE Voice Runtime", voice_val.0, voice_val.1),
        (
            "Speaker Volume",
            format!("{}%", app.config.speaker_volume),
            TEXT_PRI,
        ),
        ("Mic Gain", format!("{}%", app.config.mic_gain), TEXT_PRI),
        (
            "Cellular Daemon",
            if app.connected {
                "Running".into()
            } else {
                "Stopped".into()
            },
            if app.connected { GREEN } else { RED },
        ),
        (
            "Stop Daemon on Exit",
            if app.config.stop_daemon_on_exit {
                "ON".into()
            } else {
                "OFF".into()
            },
            if app.config.stop_daemon_on_exit {
                AMBER
            } else {
                TEXT_SEC
            },
        ),
        ("Reboot 4G Modem", "Action >".into(), RED),
    ];

    canvas.set_clip(Rect::new(x, y, w, h));
    for i in 0..visible {
        let idx = app.set_scroll + i;
        if idx >= SETTINGS_COUNT {
            break;
        }
        let (label, ref val, val_col) = rows[idx];
        let ry = y + i as i32 * row_h;
        let sel = idx == app.set_sel;
        canvas.fill_round_rect(x, ry, card_w, row_h - 2, 5, if sel { CARD_SEL } else { CARD_BG });
        canvas.draw_round_rect(
            x,
            ry,
            card_w,
            row_h - 2,
            5,
            if sel { ACCENT } else { CARD_BORDER },
        );
        if sel {
            canvas.fill_rect(x + 1, ry + 4, 3, row_h - 10, ACCENT);
        }

        let vw = font.measure(val, 13, true);
        font.draw_truncated(
            canvas,
            x + 10,
            ry + 3,
            label,
            card_w - vw - 22,
            13,
            sel,
            TEXT_PRI,
        );
        font.draw(
            canvas,
            x + card_w - vw - 8,
            ry + 3,
            val,
            13,
            true,
            val_col,
        );
    }
    canvas.reset_clip();

    draw_scrollbar(
        canvas,
        x + w - 4,
        y + 2,
        h - 4,
        app.set_scroll,
        visible,
        SETTINGS_COUNT,
    );
}

// ---------- Debug View (Status Checklist | AT Console | Factory Setup) ----------

fn draw_debug_view(canvas: &mut Canvas, font: &mut FontEngine, app: &AppState) {
    // Sub-tab bar (y = 23..41)
    let sub_y = CONTENT_Y;
    let sub_h = 19;
    canvas.fill_rect(0, sub_y, W as i32, sub_h, Color::rgb(14, 27, 42));
    canvas.hline(0, sub_y + sub_h, W as i32, DIVIDER);

    let subs = [
        (DebugSubView::Status, "1.Status"),
        (DebugSubView::At, "2.AT Cmd"),
        (DebugSubView::Setup, "3.Setup"),
    ];
    let mut sx = 6;
    for (sub, label) in subs {
        let active = app.debug_sub == sub;
        let tw = font.measure(label, 12, active);
        let pw = tw + 12;
        if active {
            canvas.fill_round_rect(sx, sub_y + 2, pw, 15, 4, CARD_SEL);
            canvas.draw_round_rect(sx, sub_y + 2, pw, 15, 4, ACCENT);
            font.draw(canvas, sx + 6, sub_y + 3, label, 12, true, ACCENT);
        } else {
            font.draw(canvas, sx + 6, sub_y + 3, label, 12, false, TEXT_DIM);
        }
        sx += pw + 4;
    }

    // Show detected USB ID badge on right of sub-bar
    if app.diag.loaded && !app.diag.usb_id.is_empty() {
        let col = if app.diag.usb_id == "2c7c:0125" {
            ACCENT
        } else if app.diag.usb_id == "2ca3:4006" {
            AMBER
        } else {
            RED
        };
        let uw = font.measure(&app.diag.usb_id, 11, true);
        font.draw(canvas, W as i32 - uw - 6, sub_y + 4, &app.diag.usb_id, 11, true, col);
    }

    let body_y = sub_y + sub_h + 3;
    let body_h = BOT_Y - body_y - 3; // 100 px
    match app.debug_sub {
        DebugSubView::Status => draw_debug_status(canvas, font, app, body_y, body_h),
        DebugSubView::At => draw_debug_at(canvas, font, app, body_y, body_h),
        DebugSubView::Setup => draw_debug_setup(canvas, font, app, body_y, body_h),
    }
}

fn draw_debug_status(
    canvas: &mut Canvas,
    font: &mut FontEngine,
    app: &AppState,
    y: i32,
    h: i32,
) {
    let x = 5;
    let w = W as i32 - 10;
    if !app.connected {
        canvas.fill_round_rect(x, y, w, h, 6, CARD_BG);
        canvas.draw_round_rect(x, y, w, h, 6, CARD_BORDER);
        let msg = "Daemon offline — start zero-celld";
        let mw = font.measure(msg, 12, true);
        font.draw(canvas, (W as i32 - mw) / 2, y + 38, msg, 12, true, RED);
        return;
    }

    let d = &app.diag;
    let loading = !d.loaded;
    let usb_val = if loading {
        ("Checking...".into(), TEXT_DIM)
    } else if d.usb_id == "2c7c:0125" {
        ("2c7c:0125 OK".into(), GREEN)
    } else if d.usb_id == "2ca3:4006" {
        ("2ca3:4006 Factory".into(), AMBER)
    } else {
        ("Not Found".into(), RED)
    };
    let sim_val = if loading {
        ("...".into(), TEXT_DIM)
    } else if d.at_port && d.sim == "READY" {
        ("cell-at · READY".into(), GREEN)
    } else if d.at_port {
        (format!("cell-at · {}", d.sim), AMBER)
    } else {
        ("No /dev/cell-at".into(), RED)
    };
    let ims_val = if loading {
        ("...".into(), TEXT_DIM)
    } else if d.ims_on && !d.volte_disabled {
        ("IMS ON · VoLTE".into(), GREEN)
    } else {
        ("OFF (Need Setup)".into(), RED)
    };
    let ecm_val = if loading {
        ("...".into(), TEXT_DIM)
    } else if d.usbnet_ecm && d.pdp_active && !d.usb0_ip.is_empty() {
        (format!("ECM · {}", d.usb0_ip), GREEN)
    } else if d.usbnet_ecm {
        ("ECM (Data OFF)".into(), AMBER)
    } else {
        ("Non-ECM".into(), RED)
    };
    let adb_val = if loading {
        ("...".into(), TEXT_DIM)
    } else if d.adb_online {
        ("Online (Root)".into(), GREEN)
    } else {
        ("Offline / Locked".into(), AMBER)
    };
    let uac_val = if loading {
        ("...".into(), TEXT_DIM)
    } else if d.uac_card {
        ("Baiwang OK".into(), GREEN)
    } else {
        ("Missing".into(), RED)
    };
    let drv_val = if loading {
        ("...".into(), TEXT_DIM)
    } else if d.voice_pcm {
        ("PCM 00-04 OK".into(), GREEN)
    } else {
        ("Not Loaded".into(), AMBER)
    };

    let rows: [(&str, String, Color); DIAG_ROWS_COUNT] = [
        ("USB Identity", usb_val.0, usb_val.1),
        ("AT Port & SIM", sim_val.0, sim_val.1),
        ("VoLTE / IMS", ims_val.0, ims_val.1),
        ("USB Mode", ecm_val.0, ecm_val.1),
        ("Modem ADB", adb_val.0, adb_val.1),
        ("UAC Audio", uac_val.0, uac_val.1),
        ("Voice Drivers", drv_val.0, drv_val.1),
    ];

    let visible = 4usize;
    let row_h = 24;
    let card_w = w - 8;
    canvas.set_clip(Rect::new(x, y, w, h));
    for i in 0..visible {
        let idx = app.diag_scroll + i;
        if idx >= DIAG_ROWS_COUNT {
            break;
        }
        let (label, ref val, vcol) = rows[idx];
        let ry = y + i as i32 * row_h;
        let sel = idx == app.diag_sel;
        canvas.fill_round_rect(x, ry, card_w, row_h - 2, 5, if sel { CARD_SEL } else { CARD_BG });
        canvas.draw_round_rect(
            x,
            ry,
            card_w,
            row_h - 2,
            5,
            if sel { ACCENT } else { CARD_BORDER },
        );
        if sel {
            canvas.fill_rect(x + 1, ry + 4, 3, row_h - 10, ACCENT);
        }
        let vw = font.measure(val, 12, true);
        font.draw_truncated(canvas, x + 9, ry + 4, label, card_w - vw - 20, 12, sel, TEXT_PRI);
        font.draw(canvas, x + card_w - vw - 7, ry + 4, val, 12, true, vcol);
    }
    canvas.reset_clip();
    draw_scrollbar(canvas, x + w - 4, y + 2, h - 4, app.diag_scroll, visible, DIAG_ROWS_COUNT);
}

fn draw_debug_at(
    canvas: &mut Canvas,
    font: &mut FontEngine,
    app: &AppState,
    y: i32,
    h: i32,
) {
    let x = 5;
    let w = W as i32 - 10;
    let input_h = 22;
    let log_h = h - input_h - 4;

    // Terminal output box
    canvas.fill_round_rect(x, y, w, log_h, 5, Color::rgb(8, 15, 24));
    canvas.draw_round_rect(x, y, w, log_h, 5, CARD_BORDER);

    // Flatten wrapped log lines so long +QCFG / +QENG lines are fully readable
    let mut rendered: Vec<(String, Color)> = Vec::new();
    for entry in &app.at_logs {
        let col = match entry.kind {
            0 => ACCENT,
            1 => TEXT_PRI,
            2 => RED,
            _ => TEXT_DIM,
        };
        for line in font.wrap(&entry.text, w - 12, 12, entry.kind == 0) {
            rendered.push((line, col));
        }
    }

    let line_h = 14;
    let vis_lines = (log_h / line_h).max(1) as usize;
    let max_scroll = rendered.len().saturating_sub(vis_lines);
    let scroll = app.at_scroll.min(max_scroll);
    let end = rendered.len().saturating_sub(scroll);
    let start = end.saturating_sub(vis_lines);

    canvas.set_clip(Rect::new(x + 3, y + 2, w - 6, log_h - 4));
    for (i, (line, col)) in rendered[start..end].iter().enumerate() {
        font.draw(canvas, x + 6, y + 3 + i as i32 * line_h, line, 12, false, *col);
    }
    canvas.reset_clip();

    // Command input bar
    let iy = y + log_h + 4;
    canvas.fill_round_rect(x, iy, w, input_h, 5, CARD_BG);
    canvas.draw_round_rect(x, iy, w, input_h, 5, ACCENT);
    font.draw(canvas, x + 7, iy + 4, ">", 12, true, ACCENT);
    canvas.set_clip(Rect::new(x + 17, iy + 1, w - 22, input_h - 2));
    if app.at_input.is_empty() {
        font.draw(
            canvas,
            x + 18,
            iy + 4,
            "Type AT+... (Fn+F/X presets)",
            12,
            false,
            TEXT_DIM,
        );
    } else {
        let tw = font.measure(&app.at_input, 12, true);
        let max_w = w - 28;
        let dx = if tw > max_w {
            x + 18 - (tw - max_w)
        } else {
            x + 18
        };
        let drawn = font.draw(canvas, dx, iy + 4, &app.at_input, 12, true, TEXT_PRI);
        if (app.tick / 8) % 2 == 0 {
            canvas.fill_rect(dx + drawn + 1, iy + 4, 2, 13, ACCENT);
        }
    }
    canvas.reset_clip();
}

fn draw_debug_setup(
    canvas: &mut Canvas,
    font: &mut FontEngine,
    app: &AppState,
    y: i32,
    h: i32,
) {
    let x = 5;
    let w = W as i32 - 10;
    let card_w = w - 8;
    let visible = 4usize;
    let row_h = 24;

    let rows: [(&str, &str, Color); SETUP_ROWS_COUNT] = [
        ("1-Click Full Setup", "Auto >", ACCENT),
        ("Enable VoLTE / IMS", "NVRAM >", GREEN),
        ("Unlock Root ADB", "QADBKEY >", CYAN_SOFT),
        ("USB 2C7C+ECM+UAC", "Reboot >", AMBER),
        ("Inject Voice Drivers", "/tmp >", TEXT_SEC),
    ];

    canvas.set_clip(Rect::new(x, y, w, h));
    for i in 0..visible {
        let idx = app.setup_scroll + i;
        if idx >= SETUP_ROWS_COUNT {
            break;
        }
        let (label, badge, bcol) = rows[idx];
        let ry = y + i as i32 * row_h;
        let sel = idx == app.setup_sel;
        canvas.fill_round_rect(x, ry, card_w, row_h - 2, 5, if sel { CARD_SEL } else { CARD_BG });
        canvas.draw_round_rect(
            x,
            ry,
            card_w,
            row_h - 2,
            5,
            if sel { ACCENT } else { CARD_BORDER },
        );
        if sel {
            canvas.fill_rect(x + 1, ry + 4, 3, row_h - 10, ACCENT);
        }
        let bw = font.measure(badge, 12, true);
        font.draw_truncated(canvas, x + 9, ry + 4, label, card_w - bw - 20, 12, sel, TEXT_PRI);
        font.draw(canvas, x + card_w - bw - 7, ry + 4, badge, 12, true, bcol);
    }
    canvas.reset_clip();
    draw_scrollbar(canvas, x + w - 4, y + 2, h - 4, app.setup_scroll, visible, SETUP_ROWS_COUNT);
}

// ---------- Bottom Shortcut Bar (y = 148..170, per CP0_keys.md) ----------

fn draw_bottom_bar(canvas: &mut Canvas, font: &mut FontEngine, app: &AppState) {
    canvas.fill_rect(0, BOT_Y, W as i32, H as i32 - BOT_Y, BAR_BG);
    canvas.hline(0, BOT_Y, W as i32, DIVIDER);

    let hints: &[(&str, &str)] = if app.call.phase == "incoming" {
        &[("Enter", "Answer"), ("Esc", "Reject")]
    } else if app.call.is_live() {
        &[("Esc", "End"), ("M", "Mute"), ("F/X", "Vol"), ("0-9", "DTMF")]
    } else {
        match app.tab {
            Tab::Phone => match app.phone_focus {
                PhoneFocus::Dialer => &[
                    ("Enter", "Dial"),
                    ("F/X", "Recents"),
                    ("Tab", "SMS"),
                    ("?", "Help"),
                ],
                PhoneFocus::Recents => &[
                    ("Enter", "Dial"),
                    ("D", "Del"),
                    ("Z", "Dialer"),
                    ("?", "Help"),
                ],
            },
            Tab::Sms => match app.sms_view {
                SmsView::Threads => &[
                    ("Enter", "Open"),
                    ("N", "New"),
                    ("D", "Del"),
                    ("Tab", "Set"),
                ],
                SmsView::Thread(_) => &[
                    ("Enter", "Send"),
                    ("Fn+F/X", "Scroll"),
                    ("Esc", "Back"),
                ],
                SmsView::Compose => &[
                    ("Tab", "Field"),
                    ("Enter", "Next/Send"),
                    ("Esc", "Cancel"),
                ],
            },
            Tab::Settings => &[
                ("Enter", "Toggle"),
                ("Z/C", "Adjust"),
                ("Tab", "Dbg"),
                ("?", "Help"),
            ],
            Tab::Debug => match app.debug_sub {
                DebugSubView::Status => &[
                    ("Enter", "Refresh"),
                    ("Z/C", "SubTab"),
                    ("Tab", "Phone"),
                ],
                DebugSubView::At => &[
                    ("Enter", "Send"),
                    ("Fn+F/X", "Preset"),
                    ("Esc", "Back"),
                ],
                DebugSubView::Setup => &[
                    ("Enter", "Run"),
                    ("Z/C", "SubTab"),
                    ("Tab", "Phone"),
                ],
            },
        }
    };

    // Measure total width and draw cleanly spaced keycap + label pairs (>=11-12px)
    let mut x = 6;
    for &(key, label) in hints {
        let kw = font.measure(key, 11, true) + 8;
        let lw = font.measure(label, 12, false);
        if x + kw + lw + 6 > W as i32 - 4 {
            break;
        }
        canvas.fill_round_rect(x, BOT_Y + 3, kw, 16, 3, CARD_SEL);
        canvas.draw_round_rect(x, BOT_Y + 3, kw, 16, 3, CARD_BORDER);
        font.draw(canvas, x + 4, BOT_Y + 4, key, 11, true, ACCENT);
        font.draw(canvas, x + kw + 3, BOT_Y + 4, label, 12, false, TEXT_SEC);
        x += kw + lw + 9;
    }
}

// ---------- Overlays: Toast, Reboot Confirm, Help Modal, Esc Hold ----------

fn draw_toast(canvas: &mut Canvas, font: &mut FontEngine, text: &str, is_err: bool) {
    let tw = font.measure(text, 12, true).min(W as i32 - 36);
    let bw = tw + 20;
    let bx = (W as i32 - bw) / 2;
    let by = BOT_Y - 26;
    let bg = if is_err {
        Color::rgb(78, 22, 30)
    } else {
        Color::rgb(16, 48, 52)
    };
    let bd = if is_err { RED } else { ACCENT };
    canvas.fill_round_rect(bx, by, bw, 21, 5, bg);
    canvas.draw_round_rect(bx, by, bw, 21, 5, bd);
    font.draw_truncated(canvas, bx + 10, by + 4, text, bw - 20, 12, true, TEXT_PRI);
}

fn draw_confirm_modal(
    canvas: &mut Canvas,
    font: &mut FontEngine,
    title: &str,
    subtitle: &str,
    ok_label: &str,
    accent: Color,
) {
    canvas.fill_rect_alpha(0, 0, W as i32, H as i32, Color::rgb(4, 8, 14), 195);
    let mw = 252;
    let mh = 88;
    let mx = (W as i32 - mw) / 2;
    let my = (H as i32 - mh) / 2;
    canvas.fill_round_rect(mx, my, mw, mh, 7, CARD_BG);
    canvas.draw_round_rect(mx, my, mw, mh, 7, accent);

    font.draw_truncated(canvas, mx + 12, my + 10, title, mw - 24, 13, true, TEXT_PRI);
    font.draw_truncated(canvas, mx + 12, my + 30, subtitle, mw - 24, 12, false, TEXT_SEC);

    let ok_fg = if accent == ACCENT { ACCENT_DARK } else { TEXT_PRI };
    canvas.fill_round_rect(mx + 12, my + 55, 108, 22, 5, accent);
    let ow = font.measure(ok_label, 12, true);
    font.draw(canvas, mx + 12 + (108 - ow) / 2, my + 59, ok_label, 12, true, ok_fg);

    canvas.fill_round_rect(mx + 130, my + 55, 110, 22, 5, CARD_SEL);
    canvas.draw_round_rect(mx + 130, my + 55, 110, 22, 5, CARD_BORDER);
    let cw = font.measure("[Esc] Cancel", 12, true);
    font.draw(canvas, mx + 130 + (110 - cw) / 2, my + 59, "[Esc] Cancel", 12, true, TEXT_SEC);
}

fn draw_help_modal(canvas: &mut Canvas, font: &mut FontEngine) {
    canvas.fill_rect_alpha(0, 0, W as i32, H as i32, Color::rgb(4, 8, 14), 205);
    let mw = 286;
    let mh = 132;
    let mx = (W as i32 - mw) / 2;
    let my = (H as i32 - mh) / 2;
    canvas.fill_round_rect(mx, my, mw, mh, 7, CARD_BG);
    canvas.draw_round_rect(mx, my, mw, mh, 7, ACCENT);

    font.draw(
        canvas,
        mx + 12,
        my + 8,
        "Zero Cellular · Shortcuts",
        13,
        true,
        ACCENT,
    );
    canvas.hline(mx + 10, my + 25, mw - 20, DIVIDER);

    let items = [
        ("Tab", "Phone / SMS / Set / Dbg"),
        ("F / X / Z / C", "Up / Down / Left / Right"),
        ("Enter / Esc", "Dial, Select / Back, Hangup"),
        ("Hold Esc", "Exit back to APPLaunch"),
        ("Fn+D / S / A", "Speaker Vol + / - / Mute mic"),
        ("Fn+U / I", "Screen Brightness - / +"),
    ];
    for (i, &(k, desc)) in items.iter().enumerate() {
        let ry = my + 31 + i as i32 * 16;
        font.draw(canvas, mx + 12, ry, k, 11, true, ACCENT);
        font.draw_truncated(canvas, mx + 96, ry, desc, mw - 106, 11, false, TEXT_PRI);
    }
}

fn draw_esc_hold_overlay(canvas: &mut Canvas, font: &mut FontEngine, pct: u8) {
    let bw = 176;
    let bh = 38;
    let bx = (W as i32 - bw) / 2;
    let by = (H as i32 - bh) / 2;
    canvas.fill_round_rect(bx, by, bw, bh, 7, TOPBAR_BG);
    canvas.draw_round_rect(bx, by, bw, bh, 7, ACCENT);
    let txt = "Hold Esc to exit...";
    let tw = font.measure(txt, 12, true);
    font.draw(canvas, bx + (bw - tw) / 2, by + 6, txt, 12, true, TEXT_PRI);
    let track_w = bw - 24;
    canvas.fill_round_rect(bx + 12, by + 25, track_w, 6, 3, CARD_BG);
    let fill = (track_w * pct as i32) / 100;
    if fill > 0 {
        canvas.fill_round_rect(bx + 12, by + 25, fill.max(4), 6, 3, ACCENT);
    }
}

fn draw_scrollbar(
    canvas: &mut Canvas,
    x: i32,
    y: i32,
    h: i32,
    offset: usize,
    visible: usize,
    total: usize,
) {
    if total <= visible || h <= 6 {
        return;
    }
    canvas.fill_round_rect(x, y, 3, h, 1, Color::rgb(24, 38, 54));
    let thumb_h = ((h * visible as i32) / total as i32).max(12);
    let max_off = (total - visible) as i32;
    let thumb_y = y + ((h - thumb_h) * offset.min(max_off as usize) as i32) / max_off;
    canvas.fill_round_rect(x, thumb_y, 3, thumb_h, 1, ACCENT);
}

fn short_band(raw: &str) -> String {
    let s = raw.trim();
    if let Some(rest) = s.strip_prefix("LTE BAND ") {
        format!("LTE B{}", rest.trim())
    } else {
        s.to_string()
    }
}

fn friendly_operator(raw: &str) -> &str {
    match raw.trim() {
        "46000" | "46002" | "46004" | "46007" | "46008" => "China Mobile",
        "46001" | "46006" | "46009" => "China Unicom",
        "46003" | "46005" | "46011" => "China Telecom",
        "46015" => "China Broadnet",
        other => other,
    }
}

fn format_mmss(secs: i64) -> String {
    let s = secs.max(0);
    format!("{:02}:{:02}", s / 60, s % 60)
}

fn short_outcome(outcome: &str) -> &str {
    match outcome {
        "missed" => "missed",
        "rejected" => "rej",
        "cancelled" => "canc",
        "busy" => "busy",
        "failed" => "fail",
        _ => "0:00",
    }
}

fn format_local_hhmm() -> String {
    unsafe {
        let mut t: libc::time_t = 0;
        libc::time(&mut t);
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&t, &mut tm);
        format!("{:02}:{:02}", tm.tm_hour, tm.tm_min)
    }
}

fn format_short_ts(ts: i64) -> String {
    if ts <= 0 {
        return String::new();
    }
    unsafe {
        let t = ts as libc::time_t;
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&t, &mut tm);
        format!("{:02}/{:02} {:02}:{:02}", tm.tm_mon + 1, tm.tm_mday, tm.tm_hour, tm.tm_min)
    }
}
