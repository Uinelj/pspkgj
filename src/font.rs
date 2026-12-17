//! Text rendering through the PSP's built-in PGF font library (`sceLibFont`).
//!
//! The firmware Japanese font (`jpn0.pgf`) contains Latin, kana and kanji
//! glyphs. We rasterize glyphs once into a small on-heap cache (one alpha
//! bitmap per Unicode BMP code point) and alpha-blend them into the existing
//! framebuffer. If libfont is unavailable, `Screen` falls back to the old
//! 8x8 ASCII bitmap font.

use alloc::vec;
use alloc::vec::Vec;
use core::alloc::Layout;
use core::ffi::c_void;
use core::ptr;

use psp::sys;

use crate::ui::{HEIGHT, STRIDE, WIDTH};

const MAX_GLYPH_W: usize = 32;
const MAX_GLYPH_H: usize = 24;
const GLYPH_PIXELS: usize = MAX_GLYPH_W * MAX_GLYPH_H;
const MAP_LEN: usize = 65536;
const ELLIPSIS: &str = "...";

/// Baseline offset from the top of a text line, in pixels.
pub const ASCENT: usize = 16;

const ALLOC_HEADER: usize = 16;

// The PSP allocator needs a valid alloc/free pair for sceFontNewLib. Keep the
// allocation size in a header so free can reconstruct the exact layout.
extern "C" fn font_alloc(_data: *mut c_void, amount: usize) -> *mut c_void {
    let Some(total) = amount.checked_add(ALLOC_HEADER) else {
        return ptr::null_mut();
    };
    let Ok(layout) = Layout::from_size_align(total, 16) else {
        return ptr::null_mut();
    };
    let base = unsafe { alloc::alloc::alloc(layout) };
    if base.is_null() {
        return ptr::null_mut();
    }
    unsafe {
        *(base as *mut usize) = total;
        base.add(ALLOC_HEADER) as *mut c_void
    }
}

extern "C" fn font_free(_data: *mut c_void, pointer: *mut c_void) {
    if pointer.is_null() {
        return;
    }
    unsafe {
        let base = (pointer as *mut u8).sub(ALLOC_HEADER);
        let total = *(base as *const usize);
        if let Ok(layout) = Layout::from_size_align(total, 16) {
            alloc::alloc::dealloc(base, layout);
        }
    }
}

struct Glyph {
    /// Advance width in 26.6 fixed-point pixels.
    advance: i32,
    left: i32,
    top: i32,
    width: u8,
    height: u8,
    pixels: [u8; GLYPH_PIXELS],
}

pub struct Font {
    library: u32,
    handle: u32,
    glyphs: Vec<Glyph>,
    /// Unicode BMP code point -> glyph index + 1 (0 means not loaded yet).
    map: Vec<u16>,
}

impl Font {
    pub fn new() -> Option<Self> {
        let params = sys::SceFontNewLibParams {
            user_data_addr: 0,
            num_fonts: 1,
            cache_data: 0,
            alloc_func: Some(font_alloc),
            free_func: Some(font_free),
            open_func: None,
            close_func: None,
            read_func: None,
            seek_func: None,
            error_func: None,
            io_finish_func: None,
        };
        let mut error = sys::SceFontErrorCode::Success;
        let library = unsafe { sys::sceFontNewLib(&params, &mut error) };
        if library == 0 {
            return None;
        }

        let mut count = unsafe { sys::sceFontGetNumFontList(library, &mut error) };
        if count < 0 {
            count = 0;
        }
        let mut index = 0u32;
        let mut found = false;
        for candidate in 0..count as u32 {
            let mut style: sys::SceFontStyle = unsafe { core::mem::zeroed() };
            let result =
                unsafe { sys::sceFontGetFontInfoByIndexNumber(library, &mut style, candidate) };
            if result >= 0 && matches!(style.font_language, sys::SceFontLanguageCode::Japanese) {
                index = candidate;
                found = true;
                break;
            }
        }
        if !found && count == 0 {
            unsafe {
                sys::sceFontDoneLib(library);
            }
            return None;
        }

        let mut error = sys::SceFontErrorCode::Success;
        let handle = unsafe { sys::sceFontOpen(library, index, 0, &mut error) };
        if handle == 0 {
            unsafe {
                sys::sceFontDoneLib(library);
            }
            return None;
        }
        unsafe {
            sys::sceFontSetAltCharacterCode(library, b'?' as u32);
        }

        Some(Self {
            library,
            handle,
            glyphs: Vec::with_capacity(512),
            map: vec![0u16; MAP_LEN],
        })
    }

    fn cache_blank(&mut self, code: u16, advance: i32) -> Option<usize> {
        if self.glyphs.len() >= u16::MAX as usize {
            return None;
        }
        let index = self.glyphs.len();
        self.glyphs.push(Glyph {
            advance,
            left: 0,
            top: 0,
            width: 0,
            height: 0,
            pixels: [0u8; GLYPH_PIXELS],
        });
        self.map[code as usize] = (index + 1) as u16;
        Some(index)
    }

    fn cache_fallback(&mut self, code: u16) -> Option<usize> {
        if code == b'?' as u16 {
            return self.cache_blank(code, (8 << 6) as i32);
        }
        let fallback = self.glyph_index('?')?;
        self.map[code as usize] = (fallback + 1) as u16;
        Some(fallback)
    }

    fn glyph_index(&mut self, ch: char) -> Option<usize> {
        let code = ch as u32;
        if code > 0xFFFF {
            return self.glyph_index('?');
        }
        let code = code as u16;
        let slot = self.map[code as usize];
        if slot != 0 {
            return Some((slot - 1) as usize);
        }
        if code < 0x20 || code == 0x7F {
            return None;
        }

        let mut info = sys::SceFontCharInfo::default();
        let result = unsafe { sys::sceFontGetCharInfo(self.handle, code as u32, &mut info) };
        if result < 0 {
            return self.cache_fallback(code);
        }
        let width = info.bitmap_width as usize;
        let height = info.bitmap_height as usize;
        if info.sfp26_advance_h <= 0 && width == 0 && height == 0 {
            return self.cache_fallback(code);
        }
        if width > MAX_GLYPH_W || height > MAX_GLYPH_H {
            return self.cache_fallback(code);
        }

        let mut pixels = [0u8; GLYPH_PIXELS];
        if width > 0 && height > 0 {
            let mut image = sys::SceFontGlyphImage {
                pixel_format: sys::SceFontPixelFormatCode::Format8,
                x_pos_64: 0,
                y_pos_64: 0,
                buf_width: MAX_GLYPH_W as u16,
                buf_height: MAX_GLYPH_H as u16,
                bytes_per_line: MAX_GLYPH_W as u16,
                pad: 0,
                buffer_ptr: pixels.as_mut_ptr() as u32,
            };
            let result =
                unsafe { sys::sceFontGetCharGlyphImage(self.handle, code as u32, &mut image) };
            if result < 0 {
                return self.cache_fallback(code);
            }
        }

        if self.glyphs.len() >= u16::MAX as usize {
            return None;
        }
        let index = self.glyphs.len();
        self.glyphs.push(Glyph {
            advance: info.sfp26_advance_h,
            left: info.bitmap_left as i32,
            top: info.bitmap_top as i32,
            width: width as u8,
            height: height as u8,
            pixels,
        });
        self.map[code as usize] = (index + 1) as u16;
        Some(index)
    }

    pub fn text_width(&mut self, text: &str) -> usize {
        let mut total = 0i64;
        for ch in text.chars() {
            if let Some(index) = self.glyph_index(ch) {
                total += self.glyphs[index].advance as i64;
            }
        }
        ((total + 32) >> 6) as usize
    }

    fn draw_run(&mut self, fb: *mut u32, x: i32, y: i32, text: &str, fg: u32) {
        let baseline = y + ASCENT as i32;
        let mut pen = 0i64;
        for ch in text.chars() {
            let Some(index) = self.glyph_index(ch) else {
                continue;
            };
            let glyph = &self.glyphs[index];
            let glyph_x = x + (pen >> 6) as i32 + glyph.left;
            let glyph_y = baseline - glyph.top;
            let width = glyph.width as i32;
            let height = glyph.height as i32;
            if width > 0 && height > 0 {
                for gy in 0..height {
                    let py = glyph_y + gy;
                    if py < 0 || py >= HEIGHT as i32 {
                        continue;
                    }
                    let row = unsafe { fb.add(py as usize * STRIDE) };
                    for gx in 0..width {
                        let px = glyph_x + gx;
                        if px < 0 || px >= WIDTH as i32 {
                            continue;
                        }
                        let alpha = glyph.pixels[(gy * MAX_GLYPH_W as i32 + gx) as usize];
                        if alpha != 0 {
                            unsafe {
                                let dest = &mut *row.add(px as usize);
                                *dest = blend(*dest, fg, alpha);
                            }
                        }
                    }
                }
            }
            pen += glyph.advance as i64;
        }
    }

    pub fn draw_text(&mut self, fb: *mut u32, x: usize, y: usize, text: &str, fg: u32) {
        self.draw_run(fb, x as i32, y as i32, text, fg);
    }

    pub fn draw_text_truncated(
        &mut self,
        fb: *mut u32,
        x: usize,
        y: usize,
        text: &str,
        max_width: usize,
        fg: u32,
    ) {
        if self.text_width(text) <= max_width {
            self.draw_text(fb, x, y, text, fg);
            return;
        }
        let ellipsis_width = self.text_width(ELLIPSIS);
        if max_width <= ellipsis_width {
            self.draw_text(fb, x, y, ELLIPSIS, fg);
            return;
        }
        let budget = max_width - ellipsis_width;
        let mut used = 0usize;
        let mut end = 0usize;
        for (offset, ch) in text.char_indices() {
            let Some(index) = self.glyph_index(ch) else {
                continue;
            };
            let advance = self.glyphs[index].advance;
            let width = ((advance + 32) >> 6).max(0) as usize;
            if used + width > budget {
                break;
            }
            used += width;
            end = offset + ch.len_utf8();
        }
        self.draw_run(fb, x as i32, y as i32, &text[..end], fg);
        self.draw_run(fb, (x + used) as i32, y as i32, ELLIPSIS, fg);
    }
}

impl Drop for Font {
    fn drop(&mut self) {
        unsafe {
            sys::sceFontClose(self.handle);
            sys::sceFontDoneLib(self.library);
        }
    }
}

fn div255(x: u32) -> u32 {
    (x + 1 + (x >> 8)) >> 8
}

pub(crate) fn blend(dst: u32, fg: u32, alpha: u8) -> u32 {
    let a = alpha as u32;
    let inv = 255 - a;
    let r = div255((fg & 0xFF) * a + (dst & 0xFF) * inv) & 0xFF;
    let g = div255(((fg >> 8) & 0xFF) * a + ((dst >> 8) & 0xFF) * inv) & 0xFF;
    let b = div255(((fg >> 16) & 0xFF) * a + ((dst >> 16) & 0xFF) * inv) & 0xFF;
    r | (g << 8) | (b << 16)
}
