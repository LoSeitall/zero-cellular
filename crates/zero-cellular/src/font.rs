//! Crisp pixel-hinted font engine for CardputerZero's 320×170 RGB565 LCD.
//!
//! Primary backend: dynamically loaded `libfreetype.so.6` (`FT_LOAD_RENDER |
//! FT_LOAD_FORCE_AUTOHINT`) — identical rasterizer to APPLaunch & Zero Music,
//! snapping strokes cleanly onto integer pixels at 12–14 px with <1 MB RAM.
//! Automatic fallback: zero-copy `mmap` + `ab_glyph` if FreeType is absent.
//!
//! Per CardputerZero App Development Spec (CP0_dev.md):
//!   - Primary Latin: DejaVu Sans Regular & Bold
//!   - CJK fallback: Noto Sans CJK SC Medium (TTC index 2) for high small-screen legibility

use crate::fb::{Canvas, Color};
use ab_glyph::{Font, FontRef, PxScale, ScaleFont};
use std::collections::HashMap;
use std::ffi::{c_char, c_int, c_long, c_uint, c_ulong, c_void, CString};
use std::fs::File;
use std::os::fd::AsRawFd;
use std::path::Path;

const LATIN_REGULAR_PATHS: &[&str] = &[
    "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
    "/usr/share/fonts/TTF/DejaVuSans.ttf",
    "/usr/share/fonts/dejavu/DejaVuSans.ttf",
    "/usr/share/fonts/truetype/freefont/FreeSans.ttf",
];

const LATIN_BOLD_PATHS: &[&str] = &[
    "/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf",
    "/usr/share/fonts/TTF/DejaVuSans-Bold.ttf",
    "/usr/share/fonts/dejavu/DejaVuSans-Bold.ttf",
    "/usr/share/fonts/truetype/freefont/FreeSansBold.ttf",
];

const CJK_PATHS: &[(&str, u32)] = &[
    // Prefer Medium weight for sharper strokes on the 1.14" 320×170 LCD (index 2 = SC)
    ("/usr/share/fonts/opentype/noto/NotoSansCJK-Medium.ttc", 2),
    ("/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc", 2),
    ("/usr/share/fonts/opentype/noto/NotoSansCJK-Medium.ttc", 0),
    ("/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc", 0),
    ("/usr/share/fonts/noto-cjk/NotoSansCJK-Regular.ttc", 2),
    ("/usr/share/fonts/noto-cjk/NotoSansCJK-Regular.ttc", 0),
];

// ---------- FreeType 2 dynamic loader (LP64 ABI) ----------

const FT_LOAD_RENDER: i32 = 1 << 2;
const FT_LOAD_FORCE_AUTOHINT: i32 = 1 << 5;

type FnFtInit = unsafe extern "C" fn(*mut *mut c_void) -> c_int;
type FnFtDone = unsafe extern "C" fn(*mut c_void) -> c_int;
type FnFtNewFace =
    unsafe extern "C" fn(*mut c_void, *const c_char, c_long, *mut *mut c_void) -> c_int;
type FnFtDoneFace = unsafe extern "C" fn(*mut c_void) -> c_int;
type FnFtSetPixelSizes = unsafe extern "C" fn(*mut c_void, c_uint, c_uint) -> c_int;
type FnFtGetCharIndex = unsafe extern "C" fn(*mut c_void, c_ulong) -> c_uint;
type FnFtLoadGlyph = unsafe extern "C" fn(*mut c_void, c_uint, i32) -> c_int;

struct FtBackend {
    handle: *mut c_void,
    lib: *mut c_void,
    done_lib: FnFtDone,
    new_face: FnFtNewFace,
    done_face: FnFtDoneFace,
    set_pixel_sizes: FnFtSetPixelSizes,
    get_char_index: FnFtGetCharIndex,
    load_glyph: FnFtLoadGlyph,
    regular: *mut c_void,
    bold: *mut c_void,
    cjk: *mut c_void,
    cjk_tried: bool,
}

impl FtBackend {
    #[cfg(target_pointer_width = "64")]
    fn try_open() -> Option<Self> {
        unsafe {
            let soname = CString::new("libfreetype.so.6").ok()?;
            let handle = libc::dlopen(soname.as_ptr(), libc::RTLD_LAZY | libc::RTLD_LOCAL);
            if handle.is_null() {
                return None;
            }
            macro_rules! sym {
                ($name:literal, $ty:ty) => {{
                    let cs = CString::new($name).ok()?;
                    let p = libc::dlsym(handle, cs.as_ptr());
                    if p.is_null() {
                        libc::dlclose(handle);
                        return None;
                    }
                    std::mem::transmute::<*mut c_void, $ty>(p)
                }};
            }
            let init: FnFtInit = sym!("FT_Init_FreeType", FnFtInit);
            let done_lib: FnFtDone = sym!("FT_Done_FreeType", FnFtDone);
            let new_face: FnFtNewFace = sym!("FT_New_Face", FnFtNewFace);
            let done_face: FnFtDoneFace = sym!("FT_Done_Face", FnFtDoneFace);
            let set_pixel_sizes: FnFtSetPixelSizes =
                sym!("FT_Set_Pixel_Sizes", FnFtSetPixelSizes);
            let get_char_index: FnFtGetCharIndex = sym!("FT_Get_Char_Index", FnFtGetCharIndex);
            let load_glyph: FnFtLoadGlyph = sym!("FT_Load_Glyph", FnFtLoadGlyph);

            let mut lib: *mut c_void = std::ptr::null_mut();
            if init(&mut lib) != 0 || lib.is_null() {
                libc::dlclose(handle);
                return None;
            }

            let mut ft = Self {
                handle,
                lib,
                done_lib,
                new_face,
                done_face,
                set_pixel_sizes,
                get_char_index,
                load_glyph,
                regular: std::ptr::null_mut(),
                bold: std::ptr::null_mut(),
                cjk: std::ptr::null_mut(),
                cjk_tried: false,
            };

            for &p in LATIN_REGULAR_PATHS {
                let f = ft.open_face(p, 0);
                if !f.is_null() {
                    ft.regular = f;
                    break;
                }
            }
            for &p in LATIN_BOLD_PATHS {
                let f = ft.open_face(p, 0);
                if !f.is_null() {
                    ft.bold = f;
                    break;
                }
            }
            if ft.regular.is_null() && ft.bold.is_null() {
                return None;
            }
            Some(ft)
        }
    }

    #[cfg(not(target_pointer_width = "64"))]
    fn try_open() -> Option<Self> {
        None
    }

    fn open_face(&self, path: &str, index: u32) -> *mut c_void {
        if !Path::new(path).exists() {
            return std::ptr::null_mut();
        }
        let Ok(cs) = CString::new(path) else {
            return std::ptr::null_mut();
        };
        let mut face: *mut c_void = std::ptr::null_mut();
        let rc = unsafe { (self.new_face)(self.lib, cs.as_ptr(), index as c_long, &mut face) };
        if rc == 0 {
            face
        } else {
            std::ptr::null_mut()
        }
    }

    fn ensure_cjk(&mut self) {
        if self.cjk_tried {
            return;
        }
        self.cjk_tried = true;
        for &(path, idx) in CJK_PATHS {
            let f = self.open_face(path, idx);
            if !f.is_null() {
                self.cjk = f;
                return;
            }
        }
    }

    fn rasterize(&mut self, ch: char, size: u16, bold: bool) -> CachedGlyph {
        let primary = if bold && !self.bold.is_null() {
            self.bold
        } else if !self.regular.is_null() {
            self.regular
        } else {
            self.bold
        };

        let mut face = primary;
        let mut gid = unsafe { (self.get_char_index)(face, ch as c_ulong) };
        if gid == 0 && !ch.is_whitespace() {
            self.ensure_cjk();
            if !self.cjk.is_null() {
                let cjk_gid = unsafe { (self.get_char_index)(self.cjk, ch as c_ulong) };
                if cjk_gid != 0 {
                    face = self.cjk;
                    gid = cjk_gid;
                }
            }
        }

        unsafe {
            (self.set_pixel_sizes)(face, 0, size as c_uint);
            let flags = FT_LOAD_RENDER | FT_LOAD_FORCE_AUTOHINT;
            if (self.load_glyph)(face, gid, flags) != 0 {
                return CachedGlyph::empty((size as i32 * 6) / 10);
            }
            // Verified LP64 FreeType 2 ABI offsets:
            //   FT_FaceRec::glyph         = +152 (*mut FT_GlyphSlotRec)
            //   FT_GlyphSlotRec::advance  = +128 (FT_Pos x: c_long in 26.6 fixed-point)
            //   FT_GlyphSlotRec::bitmap   = +152 (rows: u32, width: u32, pitch: i32, pad, buffer: *u8)
            //   FT_GlyphSlotRec::bitmap_left = +192 (i32)
            //   FT_GlyphSlotRec::bitmap_top  = +196 (i32)
            let slot = *((face as *const u8).add(152) as *const *const u8);
            if slot.is_null() {
                return CachedGlyph::empty((size as i32 * 6) / 10);
            }
            let adv_26_6 = *(slot.add(128) as *const c_long);
            let advance = ((adv_26_6 + 32) >> 6) as i32;
            let rows = *(slot.add(152) as *const u32) as usize;
            let width = *(slot.add(156) as *const u32) as usize;
            let pitch = *(slot.add(160) as *const i32);
            let buf_ptr = *(slot.add(168) as *const *const u8);
            let bitmap_left = *(slot.add(192) as *const i32);
            let bitmap_top = *(slot.add(196) as *const i32);

            let mut bitmap = vec![0u8; width * rows];
            if !buf_ptr.is_null() && width > 0 && rows > 0 {
                let stride = pitch.unsigned_abs() as usize;
                for r in 0..rows {
                    let src_row = if pitch >= 0 { r } else { rows - 1 - r };
                    let src = std::slice::from_raw_parts(buf_ptr.add(src_row * stride), width);
                    let dst = &mut bitmap[r * width..(r + 1) * width];
                    for (d, &s) in dst.iter_mut().zip(src.iter()) {
                        *d = lift_gamma(s);
                    }
                }
            }
            CachedGlyph {
                width,
                height: rows,
                x_off: bitmap_left,
                y_off: -bitmap_top,
                advance: advance.max(if ch.is_whitespace() { (size as i32) / 3 } else { 1 }),
                bitmap,
            }
        }
    }
}

impl Drop for FtBackend {
    fn drop(&mut self) {
        unsafe {
            if !self.regular.is_null() {
                (self.done_face)(self.regular);
            }
            if !self.bold.is_null() {
                (self.done_face)(self.bold);
            }
            if !self.cjk.is_null() {
                (self.done_face)(self.cjk);
            }
            if !self.lib.is_null() {
                (self.done_lib)(self.lib);
            }
            if !self.handle.is_null() {
                libc::dlclose(self.handle);
            }
        }
    }
}

// ---------- Fallback: zero-copy mmap + ab_glyph ----------

struct MmapFont {
    ptr: *const u8,
    len: usize,
    index: u32,
}

impl MmapFont {
    fn open(path: &str, index: u32) -> Option<Self> {
        if !Path::new(path).exists() {
            return None;
        }
        let file = File::open(path).ok()?;
        let len = file.metadata().ok()?.len() as usize;
        if len == 0 {
            return None;
        }
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ,
                libc::MAP_PRIVATE,
                file.as_raw_fd(),
                0,
            )
        };
        if ptr == libc::MAP_FAILED {
            return None;
        }
        let mf = Self {
            ptr: ptr as *const u8,
            len,
            index,
        };
        mf.as_font_ref()?;
        Some(mf)
    }

    #[inline]
    fn as_slice(&self) -> &[u8] {
        unsafe { std::slice::from_raw_parts(self.ptr, self.len) }
    }

    #[inline]
    fn as_font_ref(&self) -> Option<FontRef<'_>> {
        FontRef::try_from_slice_and_index(self.as_slice(), self.index).ok()
    }
}

impl Drop for MmapFont {
    fn drop(&mut self) {
        if !self.ptr.is_null() && self.len > 0 {
            unsafe {
                libc::munmap(self.ptr as *mut libc::c_void, self.len);
            }
        }
    }
}

struct AbBackend {
    regular: Option<MmapFont>,
    bold: Option<MmapFont>,
    cjk: Option<MmapFont>,
    cjk_tried: bool,
}

impl AbBackend {
    fn open() -> Self {
        let regular = LATIN_REGULAR_PATHS
            .iter()
            .find_map(|&p| MmapFont::open(p, 0));
        let bold = LATIN_BOLD_PATHS.iter().find_map(|&p| MmapFont::open(p, 0));
        Self {
            regular,
            bold,
            cjk: None,
            cjk_tried: false,
        }
    }

    fn ensure_cjk(&mut self) {
        if self.cjk_tried {
            return;
        }
        self.cjk_tried = true;
        for &(path, idx) in CJK_PATHS {
            if let Some(mf) = MmapFont::open(path, idx) {
                self.cjk = Some(mf);
                return;
            }
        }
    }

    fn rasterize(&mut self, ch: char, size: u16, bold: bool) -> CachedGlyph {
        let needs_cjk = {
            let primary = if bold {
                self.bold.as_ref().or(self.regular.as_ref())
            } else {
                self.regular.as_ref()
            };
            match primary.and_then(|m| m.as_font_ref()) {
                Some(f) => f.glyph_id(ch).0 == 0 && !ch.is_whitespace(),
                None => true,
            }
        };
        if needs_cjk {
            self.ensure_cjk();
        }
        let mf = if needs_cjk {
            self.cjk
                .as_ref()
                .or_else(|| if bold { self.bold.as_ref() } else { self.regular.as_ref() })
                .or(self.regular.as_ref())
        } else if bold {
            self.bold.as_ref().or(self.regular.as_ref())
        } else {
            self.regular.as_ref()
        };

        let Some(font) = mf.and_then(|m| m.as_font_ref()) else {
            return CachedGlyph::empty((size as i32 * 6) / 10);
        };
        let scale = PxScale::from(size as f32);
        let scaled = font.as_scaled(scale);
        let gid = font.glyph_id(ch);
        let advance = scaled.h_advance(gid).round() as i32;
        if let Some(outlined) = font.outline_glyph(gid.with_scale(scale)) {
            let bb = outlined.px_bounds();
            let w = (bb.width().ceil() as i32).max(0) as usize;
            let h = (bb.height().ceil() as i32).max(0) as usize;
            let mut bitmap = vec![0u8; w * h];
            outlined.draw(|px, py, cov| {
                let ix = px as usize;
                let iy = py as usize;
                if ix < w && iy < h {
                    let raw = (cov.clamp(0.0, 1.0) * 255.0).round() as u8;
                    bitmap[iy * w + ix] = lift_gamma(raw);
                }
            });
            CachedGlyph {
                width: w,
                height: h,
                x_off: bb.min.x.floor() as i32,
                y_off: bb.min.y.floor() as i32,
                advance,
                bitmap,
            }
        } else {
            CachedGlyph::empty(advance.max((size as i32 * 3) / 10))
        }
    }
}

// ---------- Public FontEngine ----------

struct CachedGlyph {
    width: usize,
    height: usize,
    x_off: i32,
    y_off: i32,
    advance: i32,
    bitmap: Vec<u8>,
}

impl CachedGlyph {
    fn empty(advance: i32) -> Self {
        Self {
            width: 0,
            height: 0,
            x_off: 0,
            y_off: 0,
            advance,
            bitmap: Vec::new(),
        }
    }
}

enum Backend {
    FreeType(FtBackend),
    AbGlyph(AbBackend),
}

pub struct FontEngine {
    backend: Backend,
    cache: HashMap<(char, u16, bool), CachedGlyph>,
}

impl FontEngine {
    pub fn load() -> Self {
        let backend = match FtBackend::try_open() {
            Some(ft) => Backend::FreeType(ft),
            None => Backend::AbGlyph(AbBackend::open()),
        };
        Self {
            backend,
            cache: HashMap::with_capacity(512),
        }
    }

    fn rasterize_cached(&mut self, ch: char, size: u16, bold: bool) -> &CachedGlyph {
        let key = (ch, size, bold);
        if !self.cache.contains_key(&key) {
            let glyph = match &mut self.backend {
                Backend::FreeType(ft) => ft.rasterize(ch, size, bold),
                Backend::AbGlyph(ab) => ab.rasterize(ch, size, bold),
            };
            if self.cache.len() > 2048 {
                self.cache.clear();
            }
            self.cache.insert(key, glyph);
        }
        self.cache.get(&key).unwrap()
    }

    pub fn measure(&mut self, text: &str, size: u16, bold: bool) -> i32 {
        let mut w = 0;
        for ch in text.chars() {
            w += self.rasterize_cached(ch, size, bold).advance;
        }
        w
    }

    /// Draw single-line text with top-left at `(x, y)`.
    pub fn draw(
        &mut self,
        canvas: &mut Canvas,
        x: i32,
        y: i32,
        text: &str,
        size: u16,
        bold: bool,
        color: Color,
    ) -> i32 {
        let baseline = y + ((size as i32 * 84) / 100);
        let mut pen_x = x;
        for ch in text.chars() {
            let g = self.rasterize_cached(ch, size, bold);
            let gx = pen_x + g.x_off;
            let gy = baseline + g.y_off;
            for row in 0..g.height {
                let row_off = row * g.width;
                let py = gy + row as i32;
                for col in 0..g.width {
                    let cov = g.bitmap[row_off + col];
                    if cov > 12 {
                        canvas.blend_pixel(gx + col as i32, py, color, cov);
                    }
                }
            }
            pen_x += g.advance;
        }
        pen_x - x
    }

    /// Draw text truncated with an ellipsis (`…`) if it exceeds `max_w` pixels.
    pub fn draw_truncated(
        &mut self,
        canvas: &mut Canvas,
        x: i32,
        y: i32,
        text: &str,
        max_w: i32,
        size: u16,
        bold: bool,
        color: Color,
    ) -> i32 {
        if max_w <= 0 {
            return 0;
        }
        if self.measure(text, size, bold) <= max_w {
            return self.draw(canvas, x, y, text, size, bold, color);
        }
        let ell_w = self.measure("…", size, bold);
        let budget = (max_w - ell_w).max(0);
        let mut acc = String::new();
        let mut cur_w = 0;
        for ch in text.chars() {
            let cw = self.rasterize_cached(ch, size, bold).advance;
            if cur_w + cw > budget {
                break;
            }
            acc.push(ch);
            cur_w += cw;
        }
        acc.push('…');
        self.draw(canvas, x, y, &acc, size, bold, color)
    }

    /// Wrap text (supporting both Latin spaces and CJK per-character breaks) to fit `max_w`.
    pub fn wrap(&mut self, text: &str, max_w: i32, size: u16, bold: bool) -> Vec<String> {
        let mut lines = Vec::new();
        if max_w <= 8 {
            lines.push(text.to_string());
            return lines;
        }
        for raw in text.split('\n') {
            if raw.is_empty() {
                lines.push(String::new());
                continue;
            }
            let mut cur = String::new();
            let mut cur_w = 0;
            for ch in raw.chars() {
                let cw = self.rasterize_cached(ch, size, bold).advance;
                if cur_w + cw > max_w && !cur.is_empty() {
                    if let Some(pos) = cur.rfind(' ') {
                        if pos > 0 && ch != ' ' {
                            let tail = cur[pos + 1..].to_string();
                            cur.truncate(pos);
                            lines.push(cur);
                            cur = tail;
                            cur.push(ch);
                            cur_w = self.measure(&cur, size, bold);
                            continue;
                        }
                    }
                    lines.push(cur);
                    cur = String::new();
                    cur_w = 0;
                    if ch == ' ' {
                        continue;
                    }
                }
                cur.push(ch);
                cur_w += cw;
            }
            if !cur.is_empty() {
                lines.push(cur);
            }
        }
        if lines.is_empty() {
            lines.push(String::new());
        }
        lines
    }
}

/// Slight gamma boost (`cov^0.72`) so anti-aliased thin strokes stay bright and
/// crisp on a small dark-mode RGB565 LCD.
#[inline]
fn lift_gamma(v: u8) -> u8 {
    if v == 0 || v == 255 {
        return v;
    }
    let f = (v as f32 / 255.0).powf(0.72);
    (f * 255.0).round().clamp(0.0, 255.0) as u8
}
