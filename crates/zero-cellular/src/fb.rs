//! Direct 320×170 RGB565 framebuffer renderer for CardputerZero (/dev/fb0)
//! with double-buffered dirty-row flushing and lossless PNG screenshot export.

use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::FileExt;
use std::path::Path;

pub const W: usize = 320;
pub const H: usize = 170;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Color {
    pub r: u8,
    pub g: u8,
    pub b: u8,
}

impl Color {
    pub const fn rgb(r: u8, g: u8, b: u8) -> Self {
        Self { r, g, b }
    }

    #[inline]
    pub const fn to_rgb565(self) -> u16 {
        (((self.r as u16) & 0xF8) << 8)
            | (((self.g as u16) & 0xFC) << 3)
            | ((self.b as u16) >> 3)
    }

    #[inline]
    pub fn blend(bg: Self, fg: Self, alpha: u8) -> Self {
        if alpha == 0 {
            return bg;
        }
        if alpha == 255 {
            return fg;
        }
        let a = alpha as u16;
        let inv = 255 - a;
        Self {
            r: ((fg.r as u16 * a + bg.r as u16 * inv + 127) / 255) as u8,
            g: ((fg.g as u16 * a + bg.g as u16 * inv + 127) / 255) as u8,
            b: ((fg.b as u16 * a + bg.b as u16 * inv + 127) / 255) as u8,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl Rect {
    pub const FULL: Self = Self {
        x: 0,
        y: 0,
        w: W as i32,
        h: H as i32,
    };

    pub const fn new(x: i32, y: i32, w: i32, h: i32) -> Self {
        Self { x, y, w, h }
    }

    pub fn intersect(self, other: Self) -> Self {
        let x0 = self.x.max(other.x);
        let y0 = self.y.max(other.y);
        let x1 = (self.x + self.w).min(other.x + other.w);
        let y1 = (self.y + self.h).min(other.y + other.h);
        Self {
            x: x0,
            y: y0,
            w: (x1 - x0).max(0),
            h: (y1 - y0).max(0),
        }
    }
}

pub struct Canvas {
    pixels: Vec<Color>,
    prev565: Vec<u8>,
    cur565: Vec<u8>,
    clip: Rect,
    fb: Option<File>,
    fb_mmap: *mut u8,
    fb_mmap_len: usize,
    stride_bytes: usize,
    force_full: bool,
}

impl Drop for Canvas {
    fn drop(&mut self) {
        if !self.fb_mmap.is_null() && self.fb_mmap_len > 0 {
            unsafe {
                libc::munmap(self.fb_mmap as *mut libc::c_void, self.fb_mmap_len);
            }
        }
    }
}

#[allow(dead_code)]
impl Canvas {
    pub fn open(headless: bool) -> Self {
        let fb = if headless {
            None
        } else {
            OpenOptions::new()
                .read(true)
                .write(true)
                .open("/dev/fb_lcd")
                .or_else(|_| OpenOptions::new().read(true).write(true).open("/dev/fb0"))
                .ok()
        };
        let stride_bytes = read_fb_stride().unwrap_or(W * 2);
        let mmap_len = stride_bytes * H;
        let fb_mmap = fb
            .as_ref()
            .map(|f| unsafe {
                let p = libc::mmap(
                    std::ptr::null_mut(),
                    mmap_len,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_SHARED,
                    f.as_raw_fd(),
                    0,
                );
                if p == libc::MAP_FAILED {
                    std::ptr::null_mut()
                } else {
                    p as *mut u8
                }
            })
            .unwrap_or(std::ptr::null_mut());
        Self {
            pixels: vec![Color::rgb(0, 0, 0); W * H],
            prev565: vec![0u8; W * H * 2],
            cur565: vec![0u8; W * H * 2],
            clip: Rect::FULL,
            fb,
            fb_mmap,
            fb_mmap_len: if fb_mmap.is_null() { 0 } else { mmap_len },
            stride_bytes,
            force_full: true,
        }
    }

    /// Force the next `present()` to rewrite every scanline (clears any
    /// launcher "Loading..." splash that raced startup).
    pub fn invalidate(&mut self) {
        self.force_full = true;
    }

    pub fn set_clip(&mut self, rect: Rect) {
        self.clip = rect.intersect(Rect::FULL);
    }

    pub fn reset_clip(&mut self) {
        self.clip = Rect::FULL;
    }

    pub fn clip(&self) -> Rect {
        self.clip
    }

    pub fn clear(&mut self, c: Color) {
        self.pixels.fill(c);
    }

    #[inline]
    pub fn set_pixel(&mut self, x: i32, y: i32, c: Color) {
        if x < self.clip.x
            || y < self.clip.y
            || x >= self.clip.x + self.clip.w
            || y >= self.clip.y + self.clip.h
        {
            return;
        }
        self.pixels[y as usize * W + x as usize] = c;
    }

    #[inline]
    pub fn blend_pixel(&mut self, x: i32, y: i32, c: Color, alpha: u8) {
        if alpha == 0
            || x < self.clip.x
            || y < self.clip.y
            || x >= self.clip.x + self.clip.w
            || y >= self.clip.y + self.clip.h
        {
            return;
        }
        let idx = y as usize * W + x as usize;
        self.pixels[idx] = Color::blend(self.pixels[idx], c, alpha);
    }

    pub fn fill_rect(&mut self, x: i32, y: i32, w: i32, h: i32, c: Color) {
        let r = Rect::new(x, y, w, h).intersect(self.clip);
        if r.w <= 0 || r.h <= 0 {
            return;
        }
        for py in r.y..(r.y + r.h) {
            let row = py as usize * W;
            let start = row + r.x as usize;
            let end = start + r.w as usize;
            self.pixels[start..end].fill(c);
        }
    }

    pub fn fill_rect_alpha(&mut self, x: i32, y: i32, w: i32, h: i32, c: Color, alpha: u8) {
        let r = Rect::new(x, y, w, h).intersect(self.clip);
        if r.w <= 0 || r.h <= 0 {
            return;
        }
        for py in r.y..(r.y + r.h) {
            let row = py as usize * W;
            for px in r.x..(r.x + r.w) {
                let idx = row + px as usize;
                self.pixels[idx] = Color::blend(self.pixels[idx], c, alpha);
            }
        }
    }

    pub fn draw_rect(&mut self, x: i32, y: i32, w: i32, h: i32, c: Color) {
        if w <= 0 || h <= 0 {
            return;
        }
        self.fill_rect(x, y, w, 1, c);
        self.fill_rect(x, y + h - 1, w, 1, c);
        self.fill_rect(x, y, 1, h, c);
        self.fill_rect(x + w - 1, y, 1, h, c);
    }

    pub fn fill_round_rect(&mut self, x: i32, y: i32, w: i32, h: i32, radius: i32, c: Color) {
        if w <= 0 || h <= 0 {
            return;
        }
        let r = radius.min(w / 2).min(h / 2).max(0);
        if r == 0 {
            self.fill_rect(x, y, w, h, c);
            return;
        }
        let rr = (r * r) as f32;
        for dy in 0..h {
            let inset = if dy < r {
                let fy = (r - 1 - dy) as f32 + 0.5;
                r - (rr - fy * fy).max(0.0).sqrt().round() as i32
            } else if dy >= h - r {
                let fy = (dy - (h - r)) as f32 + 0.5;
                r - (rr - fy * fy).max(0.0).sqrt().round() as i32
            } else {
                0
            };
            self.fill_rect(x + inset, y + dy, w - inset * 2, 1, c);
        }
    }

    pub fn draw_round_rect(&mut self, x: i32, y: i32, w: i32, h: i32, radius: i32, c: Color) {
        if w <= 0 || h <= 0 {
            return;
        }
        let r = radius.min(w / 2).min(h / 2).max(0);
        if r == 0 {
            self.draw_rect(x, y, w, h, c);
            return;
        }
        // Straight edges
        self.fill_rect(x + r, y, w - 2 * r, 1, c);
        self.fill_rect(x + r, y + h - 1, w - 2 * r, 1, c);
        self.fill_rect(x, y + r, 1, h - 2 * r, c);
        self.fill_rect(x + w - 1, y + r, 1, h - 2 * r, c);

        // Corner pixels via inset curve
        let rr = (r * r) as f32;
        let mut prev_inset = r;
        for dy in 0..r {
            let fy = (r - 1 - dy) as f32 + 0.5;
            let inset = r - (rr - fy * fy).max(0.0).sqrt().round() as i32;
            let span = (prev_inset - inset).max(1);
            for dx in 0..span {
                let px_l = x + inset + dx;
                let px_r = x + w - 1 - inset - dx;
                self.set_pixel(px_l, y + dy, c);
                self.set_pixel(px_r, y + dy, c);
                self.set_pixel(px_l, y + h - 1 - dy, c);
                self.set_pixel(px_r, y + h - 1 - dy, c);
            }
            prev_inset = inset;
        }
    }

    pub fn fill_circle(&mut self, cx: i32, cy: i32, radius: i32, c: Color) {
        let r2 = radius * radius;
        for dy in -radius..=radius {
            for dx in -radius..=radius {
                if dx * dx + dy * dy <= r2 {
                    self.set_pixel(cx + dx, cy + dy, c);
                }
            }
        }
    }

    pub fn hline(&mut self, x: i32, y: i32, w: i32, c: Color) {
        self.fill_rect(x, y, w, 1, c);
    }

    pub fn vline(&mut self, x: i32, y: i32, h: i32, c: Color) {
        self.fill_rect(x, y, 1, h, c);
    }

    /// Flush changed scanlines to `/dev/fb_lcd` (`/dev/fb0`) via `MAP_SHARED` mmap
    /// (preferred on `panel-mipi-dbid` deferred-IO) with `write_all_at` fallback.
    pub fn present(&mut self) {
        let Some(fb) = self.fb.as_ref() else {
            return;
        };
        let row_bytes = W * 2;
        for (i, px) in self.pixels.iter().enumerate() {
            let le = px.to_rgb565().to_le_bytes();
            self.cur565[i * 2] = le[0];
            self.cur565[i * 2 + 1] = le[1];
        }

        if !self.fb_mmap.is_null() {
            unsafe {
                if self.force_full && self.stride_bytes == row_bytes {
                    std::ptr::copy_nonoverlapping(self.cur565.as_ptr(), self.fb_mmap, row_bytes * H);
                } else {
                    for y in 0..H {
                        let off = y * row_bytes;
                        if self.force_full
                            || self.prev565[off..off + row_bytes] != self.cur565[off..off + row_bytes]
                        {
                            std::ptr::copy_nonoverlapping(
                                self.cur565.as_ptr().add(off),
                                self.fb_mmap.add(y * self.stride_bytes),
                                row_bytes,
                            );
                        }
                    }
                }
            }
            self.prev565.copy_from_slice(&self.cur565);
            self.force_full = false;
            return;
        }

        let mut y = 0;
        while y < H {
            let off = y * row_bytes;
            if !self.force_full && self.prev565[off..off + row_bytes] == self.cur565[off..off + row_bytes] {
                y += 1;
                continue;
            }
            let start = y;
            while y < H {
                let roff = y * row_bytes;
                if !self.force_full && self.prev565[roff..roff + row_bytes] == self.cur565[roff..roff + row_bytes] {
                    break;
                }
                y += 1;
            }
            if self.stride_bytes == row_bytes {
                let _ = fb.write_all_at(
                    &self.cur565[start * row_bytes..y * row_bytes],
                    (start * self.stride_bytes) as u64,
                );
            } else {
                for ry in start..y {
                    let _ = fb.write_all_at(
                        &self.cur565[ry * row_bytes..(ry + 1) * row_bytes],
                        (ry * self.stride_bytes) as u64,
                    );
                }
            }
        }
        self.prev565.copy_from_slice(&self.cur565);
        self.force_full = false;
    }

    /// Export exact 320×170 RGB PNG (for CardputerZero Store screenshots & UI verification).
    pub fn save_png(&self, path: &Path) -> io::Result<()> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let file = File::create(path)?;
        let mut encoder = png::Encoder::new(file, W as u32, H as u32);
        encoder.set_color(png::ColorType::Rgb);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder
            .write_header()
            .map_err(|e| io::Error::new(io::ErrorKind::Other, e.to_string()))?;
        let mut rgb = Vec::with_capacity(W * H * 3);
        for p in &self.pixels {
            rgb.push(p.r);
            rgb.push(p.g);
            rgb.push(p.b);
        }
        writer
            .write_image_data(&rgb)
            .map_err(|e| io::Error::new(io::ErrorKind::Other, e.to_string()))?;
        Ok(())
    }
}

fn read_fb_stride() -> Option<usize> {
    let s = std::fs::read_to_string("/sys/class/graphics/fb0/stride").ok()?;
    let n: usize = s.trim().parse().ok()?;
    if n >= W * 2 {
        Some(n)
    } else {
        None
    }
}
