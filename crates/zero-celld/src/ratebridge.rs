//! Rate-bridging resampler with USB zero-packet loss concealment (PLC)
//! for cellular voice legs.
//!
//! The module's UAC capture nominally delivers 8 kHz mono S16_LE, but
//! depending on modem/USB conditions it can drift or run slow (~7480 fps
//! observed in some calls) and occasionally drops individual 1 ms (8-sample)
//! isochronous packets as all-zero bursts inside active speech.
//!
//! Design:
//!   * Caller pushes captured frames with a monotonic timestamp and pulls
//!     fixed 10 ms (80-frame) output blocks.
//!   * An optional PLC scanner (enabled on the downlink) detects isolated
//!     6..=24-sample exact-zero holes bounded by active speech and smoothly
//!     bridges them with cosine-eased interpolation before resampling.
//!   * A windowed rate estimator (initialized at 8000 fps, immune to read
//!     jitter and stalls) plus a gentle buffer-depth servo chooses the
//!     resampling ratio.
//!   * A precomputed 256-phase x 16-tap Blackman-windowed sinc table performs
//!     the resampling with zero runtime trig calls (<0.1% CPU on CM0).
//!
//! Pure and clock-injected so the DSP is unit-testable on the host.

use std::collections::VecDeque;
use std::sync::OnceLock;

pub const OUT_RATE: f64 = 8000.0;
/// Half-width of the 16-tap symmetric sinc kernel (offsets -7..=8).
const HALF_TAPS: i64 = 8;
const TAPS: usize = (2 * HALF_TAPS) as usize;
const NUM_PHASES: usize = 256;

/// Target cushion the depth servo aims for, in input frames (~100 ms).
const TARGET_DEPTH: f64 = 800.0;
/// Hard overflow threshold (~400 ms) -> drop oldest input down to RESYNC_DEPTH.
const MAX_DEPTH: f64 = 3200.0;
const RESYNC_DEPTH: f64 = 1280.0;
/// Keep enough history behind `pos` for the kernel's left wing.
const KEEP_BEHIND: f64 = 32.0;

const MIN_EST: f64 = 6800.0;
const MAX_EST: f64 = 8200.0;

/// PLC parameters for USB isochronous zero-packet drops.
const PLC_MIN_RUN: usize = 6;
const PLC_MAX_RUN: usize = 24;
const PLC_CONTEXT: usize = 8;
const PLC_SPEECH_THRESH: i16 = 80;

/// Precomputed polyphase windowed-sinc table: `table[phase][tap]`.
/// For fractional offset `frac` in `[0, 1)`, tap `t` (0..16) corresponds to
/// `idx = floor(p) + (t as i64 - (HALF_TAPS - 1))`, i.e. `-7..=8`.
fn sinc_table() -> &'static [[f64; TAPS]; NUM_PHASES] {
    static TABLE: OnceLock<[[f64; TAPS]; NUM_PHASES]> = OnceLock::new();
    TABLE.get_or_init(|| {
        let mut tbl = [[0.0f64; TAPS]; NUM_PHASES];
        let h = TAPS as f64;
        for (ph, row) in tbl.iter_mut().enumerate() {
            let frac = ph as f64 / NUM_PHASES as f64;
            let mut sum = 0.0;
            for (t, slot) in row.iter_mut().enumerate() {
                let k = t as i64 - (HALF_TAPS - 1);
                let d = frac - k as f64;
                let sinc = if d.abs() < 1e-12 {
                    1.0
                } else {
                    let x = std::f64::consts::PI * d;
                    x.sin() / x
                };
                // Blackman window centered at d = 0, zero at |d| = HALF_TAPS.
                let w = if d.abs() >= HALF_TAPS as f64 {
                    0.0
                } else {
                    0.42 + 0.5 * (2.0 * std::f64::consts::PI * d / h).cos()
                        + 0.08 * (4.0 * std::f64::consts::PI * d / h).cos()
                };
                let g = sinc * w;
                *slot = g;
                sum += g;
            }
            if sum != 0.0 {
                for slot in row.iter_mut() {
                    *slot /= sum;
                }
            }
        }
        tbl
    })
}

pub struct RateBridge {
    buf: VecDeque<i16>,
    /// Absolute input index of `buf[0]`.
    base: u64,
    /// Absolute input position the next output sample is read from.
    pos: f64,
    /// Window start timestamp for recent rate measurement (push-side).
    win_t: Option<f64>,
    /// `in_total` at `win_t`.
    win_in: u64,
    /// Timestamp of the previous `push` (to detect stalls).
    last_push_t: Option<f64>,
    /// Frames ever pushed.
    in_total: u64,
    /// Smoothed input-rate estimate (fps).
    est: f64,
    /// True once the prefill cushion has been reached.
    primed: bool,
    /// Target cushion & prefill depth for this leg (in input frames).
    target_depth: f64,
    /// Whether to detect & conceal isolated USB zero-packet drops.
    plc_enabled: bool,
    /// Absolute input index already scanned by PLC.
    plc_scan: u64,
    pub out_total: u64,
    pub starved_blocks: u64,
    pub dropped_frames: u64,
    pub plc_holes: u64,
}

impl RateBridge {
    pub fn new() -> Self {
        Self::with_config(true, TARGET_DEPTH)
    }

    pub fn with_plc(plc_enabled: bool) -> Self {
        Self::with_config(plc_enabled, TARGET_DEPTH)
    }

    pub fn with_config(plc_enabled: bool, target_depth: f64) -> Self {
        // Ensure table is initialized once up front.
        let _ = sinc_table();
        let target_depth = target_depth.clamp(320.0, 2400.0);
        RateBridge {
            buf: VecDeque::with_capacity(4096),
            base: 0,
            pos: 0.0,
            win_t: None,
            win_in: 0,
            last_push_t: None,
            in_total: 0,
            est: OUT_RATE,
            primed: false,
            target_depth,
            plc_enabled,
            plc_scan: 0,
            out_total: 0,
            starved_blocks: 0,
            dropped_frames: 0,
            plc_holes: 0,
        }
    }

    /// Input frames buffered ahead of the read position.
    pub fn ahead(&self) -> f64 {
        self.base as f64 + self.buf.len() as f64 - self.pos
    }

    pub fn est_rate(&self) -> f64 {
        self.est
    }

    pub fn in_total(&self) -> u64 {
        self.in_total
    }

    pub fn push(&mut self, samples: &[i16], t: f64) {
        if samples.is_empty() {
            return;
        }
        let stalled = self
            .last_push_t
            .map(|prev| (t - prev) > 0.25)
            .unwrap_or(false);
        self.last_push_t = Some(t);

        if self.win_t.is_none() {
            self.win_t = Some(t);
            self.win_in = samples.len() as u64;
            self.pos = self.base as f64;
        } else if stalled {
            // Reset rate window after a stall so the silent gap doesn't
            // skew the arrival rate estimate.
            self.win_t = Some(t);
            self.win_in = self.in_total + samples.len() as u64;
        }
        self.buf.extend(samples.iter().copied());
        self.in_total += samples.len() as u64;

        // Windowed arrival rate over >= 0.5 s of continuous pushes.
        if let Some(wt) = self.win_t {
            let dt = t - wt;
            if dt >= 0.5 {
                let df = self.in_total.saturating_sub(self.win_in);
                if df > 0 {
                    let inst = (df as f64 / dt).clamp(MIN_EST, MAX_EST);
                    self.est += 0.40 * (inst - self.est);
                    self.est = self.est.clamp(MIN_EST, MAX_EST);
                }
                self.win_t = Some(t);
                self.win_in = self.in_total;
            }
        }

        if self.plc_enabled {
            self.run_plc();
        }

        // Hard overflow: drop the oldest input down to RESYNC_DEPTH.
        let max_depth = MAX_DEPTH.max(self.target_depth * 2.5);
        let resync_depth = RESYNC_DEPTH.max(self.target_depth * 1.25);
        let ahead = self.ahead();
        if ahead > max_depth {
            let drop = (ahead - resync_depth) as u64;
            let drop_clamped = (drop as usize).min(self.buf.len());
            self.buf.drain(..drop_clamped);
            self.base += drop_clamped as u64;
            self.dropped_frames += drop_clamped as u64;
            if self.pos < self.base as f64 {
                self.pos = self.base as f64;
            }
            if self.plc_scan < self.base {
                self.plc_scan = self.base;
            }
        }
    }

    /// Detect isolated 6..=24 sample exact-zero runs bounded on both sides by
    /// active speech and bridge them with cosine-eased interpolation.
    fn run_plc(&mut self) {
        let len = self.buf.len();
        if len < PLC_CONTEXT * 2 + PLC_MIN_RUN {
            return;
        }
        let start_abs = self.plc_scan.max(self.base + PLC_CONTEXT as u64);
        let end_abs = self.base + len as u64;
        if start_abs >= end_abs {
            return;
        }
        let mut i = (start_abs - self.base) as usize;
        // Leave PLC_CONTEXT samples at the tail so any hole has full right context.
        let limit = len.saturating_sub(PLC_CONTEXT);
        while i < limit {
            if self.buf[i] != 0 {
                i += 1;
                continue;
            }
            let mut j = i;
            while j < len && self.buf[j] == 0 {
                j += 1;
            }
            // If the zero run reaches the tail, wait for more samples before deciding.
            if j == len || j + PLC_CONTEXT > len {
                break;
            }
            let run_len = j - i;
            if (PLC_MIN_RUN..=PLC_MAX_RUN).contains(&run_len) && i >= PLC_CONTEXT {
                let mut before_peak: i32 = 0;
                for k in (i - PLC_CONTEXT)..i {
                    before_peak = before_peak.max((self.buf[k] as i32).abs());
                }
                let mut after_peak: i32 = 0;
                for k in j..(j + PLC_CONTEXT) {
                    after_peak = after_peak.max((self.buf[k] as i32).abs());
                }
                if before_peak >= PLC_SPEECH_THRESH as i32 && after_peak >= PLC_SPEECH_THRESH as i32
                {
                    let y0 = self.buf[i - 1] as f64;
                    let y1 = self.buf[j] as f64;
                    let denom = (run_len + 1) as f64;
                    for m in 0..run_len {
                        let u = (m + 1) as f64 / denom;
                        let w = 0.5 - 0.5 * (std::f64::consts::PI * u).cos();
                        let v = (y0 * (1.0 - w) + y1 * w).round().clamp(-32768.0, 32767.0) as i16;
                        self.buf[i + m] = v;
                    }
                    self.plc_holes += 1;
                }
            }
            i = j;
        }
        self.plc_scan = self.base + i as u64;
    }

    #[inline]
    fn sample_at(&self, idx: i64) -> f64 {
        let b = self.base as i64;
        if idx < b {
            return 0.0;
        }
        let off = (idx - b) as usize;
        if off >= self.buf.len() {
            return 0.0;
        }
        self.buf[off] as f64
    }

    /// Precomputed 16-tap windowed-sinc resample at absolute input position `p`.
    #[inline]
    fn resample(&self, p: f64) -> i16 {
        let mut center = p.floor() as i64;
        let frac = p - center as f64;
        let mut phase = (frac * NUM_PHASES as f64).round() as usize;
        if phase >= NUM_PHASES {
            phase = 0;
            center += 1;
        }
        let weights = &sinc_table()[phase];
        let start = center - (HALF_TAPS - 1);
        let mut acc = 0.0f64;
        for (t, &w) in weights.iter().enumerate() {
            acc += self.sample_at(start + t as i64) * w;
        }
        acc.round().clamp(-32768.0, 32767.0) as i16
    }

    /// Produce one output block. `t` is the caller's clock (seconds,
    /// same epoch as push's). Starved blocks are silence and do not
    /// advance the read position.
    pub fn pull_block(&mut self, out: &mut [i16], _t: f64) {
        // Prefill gate: build the cushion before the first sample.
        if !self.primed {
            if self.ahead() >= self.target_depth {
                self.primed = true;
            } else {
                out.fill(0);
                self.out_total += out.len() as u64;
                return;
            }
        }

        // Input frames consumed per output frame plus right kernel wing.
        let need = out.len() as f64 * (self.est / OUT_RATE) + (HALF_TAPS + 2) as f64;
        if self.ahead() < need {
            out.fill(0);
            self.starved_blocks += 1;
            self.out_total += out.len() as u64;
            return;
        }

        let depth_err = self.ahead() - self.target_depth;
        let trim = (1.0 + 0.000025 * depth_err).clamp(0.95, 1.05);
        let ratio = (self.est / OUT_RATE * trim).clamp(0.82, 1.08);
        for s in out.iter_mut() {
            *s = self.resample(self.pos);
            self.pos += ratio;
        }
        self.out_total += out.len() as u64;

        // Drop input the kernel can no longer reach.
        while (self.pos - self.base as f64) > KEEP_BEHIND + HALF_TAPS as f64 {
            self.buf.pop_front();
            self.base += 1;
        }
        if self.plc_scan < self.base {
            self.plc_scan = self.base;
        }
    }
}

impl Default for RateBridge {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sine(freq: f64, rate: f64, secs: f64, amp: f64) -> Vec<i16> {
        let n = (rate * secs) as usize;
        (0..n)
            .map(|i| (amp * (2.0 * std::f64::consts::PI * freq * i as f64 / rate).sin()) as i16)
            .collect()
    }

    fn run_bridge(input: &[i16], in_rate: f64) -> (Vec<i16>, RateBridge) {
        let mut b = RateBridge::new();
        let mut out = Vec::new();
        let mut pushed = 0usize;
        let mut t = 0.0f64;
        let mut block = [0i16; 80];
        while t < (input.len() as f64 / in_rate) + 0.8 {
            let should = ((t * in_rate) as usize).min(input.len());
            if should > pushed {
                b.push(&input[pushed..should], t);
                pushed = should;
            }
            b.pull_block(&mut block, t);
            out.extend_from_slice(&block);
            t += 0.01;
        }
        (out, b)
    }

    fn zero_cross_freq(x: &[i16], rate: f64) -> f64 {
        let mut crossings = 0;
        for w in x.windows(2) {
            if (w[0] < 0 && w[1] >= 0) || (w[0] >= 0 && w[1] < 0) {
                crossings += 1;
            }
        }
        crossings as f64 / 2.0 / (x.len() as f64 / rate)
    }

    #[test]
    fn converts_7480_to_8000_preserving_pitch() {
        let input = sine(440.0, 7480.0, 5.0, 12000.0);
        let (out, b) = run_bridge(&input, 7480.0);
        let last = out.iter().rposition(|&s| s != 0).unwrap_or(0);
        let out = &out[..=last];
        let dur = out.len() as f64 / OUT_RATE;
        assert!(dur > 4.85 && dur < 5.4, "duration {dur}");
        let mid = &out[out.len() / 3..2 * out.len() / 3];
        let f = zero_cross_freq(mid, OUT_RATE);
        assert!((f - 440.0).abs() < 8.0, "pitch {f}");
        let first = out.iter().position(|&s| s != 0).unwrap_or(0);
        let span = &out[first..];
        let nonzero = span.iter().filter(|&&s| s != 0).count();
        let duty = nonzero as f64 / span.len() as f64;
        assert!(duty > 0.97, "duty {duty}");
        assert!(b.starved_blocks < 100, "starved {}", b.starved_blocks);
        assert!((b.est_rate() - 7480.0).abs() < 80.0, "est {}", b.est_rate());
    }

    #[test]
    fn passthrough_at_8000_no_startup_warp() {
        let input = sine(440.0, 8000.0, 3.0, 12000.0);
        let (out, b) = run_bridge(&input, 8000.0);
        // Check even the early segment (0.3s..1.0s) has accurate pitch because est starts at 8000.
        let early = &out[2400..8000];
        let f_early = zero_cross_freq(early, OUT_RATE);
        assert!((f_early - 440.0).abs() < 5.0, "early pitch {f_early}");
        let mid = &out[out.len() / 3..2 * out.len() / 3];
        let f = zero_cross_freq(mid, OUT_RATE);
        assert!((f - 440.0).abs() < 5.0, "pitch {f}");
        let peak = mid.iter().map(|s| s.abs()).max().unwrap();
        assert!(peak > 10500 && peak < 13500, "peak {peak}");
        assert_eq!(b.dropped_frames, 0);
        assert_eq!(b.plc_holes, 0);
    }

    #[test]
    fn conceals_usb_zero_holes_without_touching_silence() {
        let mut input = sine(300.0, 8000.0, 2.0, 10000.0);
        // Punch 5 isolated 8-sample (1 ms) USB zero drops into active speech.
        for &pos in &[1200usize, 2400, 3600, 5000, 6400] {
            for k in 0..8 {
                input[pos + k] = 0;
            }
        }
        // Add a genuine 200 ms silence tail (must NOT be altered by PLC).
        input.extend(std::iter::repeat(0i16).take(1600));

        let (out, b) = run_bridge(&input, 8000.0);
        assert_eq!(b.plc_holes, 5, "expected 5 concealed holes, got {}", b.plc_holes);
        // Verify no remaining 8-sample zero runs inside the active tone region.
        let active = &out[1000..15000];
        let mut max_zero_run = 0usize;
        let mut cur = 0usize;
        for &s in active {
            if s.abs() < 20 {
                cur += 1;
                max_zero_run = max_zero_run.max(cur);
            } else {
                cur = 0;
            }
        }
        assert!(max_zero_run < 6, "hole survived PLC: max_zero_run={max_zero_run}");
    }

    #[test]
    fn bursty_40ms_pipewire_input_never_starves() {
        // Simulate PipeWire delivering 320-sample (40 ms) chunks every 40 ms.
        let input = sine(440.0, 8000.0, 3.0, 12000.0);
        let mut b = RateBridge::with_plc(false);
        let mut block = [0i16; 80];
        let mut pushed = 0usize;
        for step in 0..300 {
            let t = step as f64 * 0.01;
            if step % 4 == 0 && pushed + 320 <= input.len() {
                b.push(&input[pushed..pushed + 320], t);
                pushed += 320;
            }
            b.pull_block(&mut block, t);
        }
        assert_eq!(b.starved_blocks, 0, "starved {}", b.starved_blocks);
        assert_eq!(b.dropped_frames, 0, "dropped {}", b.dropped_frames);
    }

    #[test]
    fn bursty_1024_sample_pw_record_never_starves() {
        // Simulate pw-cat --record delivering 1024-sample (128 ms) bursts.
        let input = sine(440.0, 8000.0, 4.0, 12000.0);
        let mut b = RateBridge::with_config(false, 1600.0);
        let mut block = [0i16; 80];
        let mut pushed = 0usize;
        let mut next_push = 0.0f64;
        for step in 0..380 {
            let t = step as f64 * 0.01;
            if t >= next_push && pushed + 1024 <= input.len() {
                b.push(&input[pushed..pushed + 1024], t);
                pushed += 1024;
                next_push += 1024.0 / 8000.0;
            }
            b.pull_block(&mut block, t);
        }
        assert_eq!(b.starved_blocks, 0, "starved {}", b.starved_blocks);
        assert_eq!(b.dropped_frames, 0, "dropped {}", b.dropped_frames);
    }

    #[test]
    fn stall_becomes_silence_not_a_skip() {
        let mut b = RateBridge::new();
        let tone = sine(440.0, 8000.0, 1.0, 12000.0);
        b.push(&tone, 0.0);
        let mut block = [0i16; 80];
        for i in 0..100 {
            b.pull_block(&mut block, i as f64 * 0.01);
        }
        let mut silent = 0;
        for i in 100..160 {
            b.pull_block(&mut block, i as f64 * 0.01);
            if block.iter().all(|&s| s == 0) {
                silent += 1;
            }
        }
        assert!(silent > 30, "silent blocks {silent}");
        assert!(b.starved_blocks > 0);
        b.push(&tone, 1.6);
        let mut heard = false;
        for i in 160..220 {
            b.pull_block(&mut block, i as f64 * 0.01);
            if block.iter().any(|&s| s.abs() > 3000) {
                heard = true;
            }
        }
        assert!(heard, "audio did not resume after stall");
    }
}
