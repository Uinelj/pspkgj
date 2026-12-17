//! A tiny 32-bit framebuffer renderer used by the launcher UI.

use core::cell::RefCell;

use psp::sys;

use crate::font::Font;

pub const WIDTH: usize = 480;
pub const HEIGHT: usize = 272;

/// Framebuffer stride in pixels. The display controller wants a power of two.
pub(crate) const STRIDE: usize = 512;

/// 8x8 bitmap font: 128 glyphs, 8 bytes per glyph, least significant bit
/// first (bit 0 is the leftmost pixel of a row).
const FONT: &[u8; 1024] = include_bytes!("../assets/font8x8_basic.bin");
const FONT_WIDTH: usize = 8;
const FONT_HEIGHT: usize = 8;

const fn rgb(r: u8, g: u8, b: u8) -> u32 {
    (r as u32) | ((g as u32) << 8) | ((b as u32) << 16)
}

pub const COLOR_BG: u32 = rgb(16, 20, 32);
pub const COLOR_HEADER: u32 = rgb(32, 56, 100);
pub const COLOR_FOOTER: u32 = rgb(24, 30, 46);
pub const COLOR_TEXT: u32 = rgb(236, 240, 248);
pub const COLOR_DIM: u32 = rgb(140, 150, 170);
pub const COLOR_ACCENT: u32 = rgb(120, 200, 255);
pub const COLOR_SELECTED_BG: u32 = rgb(52, 110, 190);
pub const COLOR_SELECTED_TEXT: u32 = rgb(255, 255, 255);
pub const COLOR_WARN: u32 = rgb(255, 210, 120);
pub const COLOR_ERROR_BG: u32 = rgb(64, 18, 24);

/// The display framebuffer.
pub struct Screen {
    fb: *mut u32,
    font: RefCell<Option<Font>>,
}

impl Screen {
    /// Sets up the LCD display in 480x272 32-bit mode and returns a screen
    /// writing directly to VRAM.
    pub fn new() -> Screen {
        unsafe {
            sys::sceDisplaySetMode(sys::DisplayMode::Lcd, WIDTH, HEIGHT);
            // The OR maps VRAM through the uncached segment, as the PSP's own
            // debug renderer does.
            let fb = (0x4000_0000u32 | sys::sceGeEdramGetAddr() as u32) as *mut u32;
            sys::sceDisplaySetFrameBuf(
                fb as *const u8,
                STRIDE,
                sys::DisplayPixelFormat::Psm8888,
                sys::DisplaySetBufSync::NextFrame,
            );
            Screen {
                fb,
                font: RefCell::new(Font::new()),
            }
        }
    }

    pub fn clear(&self, color: u32) {
        for y in 0..HEIGHT {
            let row = unsafe { self.fb.add(y * STRIDE) };
            for x in 0..WIDTH {
                unsafe { *row.add(x) = color };
            }
        }
    }

    pub fn fill_rect(&self, x: usize, y: usize, width: usize, height: usize, color: u32) {
        let x_end = x.saturating_add(width).min(WIDTH);
        let y_end = y.saturating_add(height).min(HEIGHT);
        for py in y..y_end {
            let row = unsafe { self.fb.add(py * STRIDE) };
            for px in x..x_end {
                unsafe { *row.add(px) = color };
            }
        }
    }

    /// Draws one line of text. Uses the PSP firmware Japanese font when
    /// available, otherwise falls back to the bundled 8x8 ASCII bitmap font.
    pub fn text(&self, x: usize, y: usize, text: &str, fg: u32, bg: u32) {
        if let Some(font) = self.font.borrow_mut().as_mut() {
            font.draw_text(self.fb, x, y, text, fg);
            return;
        }
        self.bitmap_text(x, y, text, fg, bg);
    }

    /// Pixel width of `text` at its current font size.
    pub fn text_width(&self, text: &str) -> usize {
        if let Some(font) = self.font.borrow_mut().as_mut() {
            return font.text_width(text);
        }
        text.chars().count() * FONT_WIDTH
    }

    /// Draws `text`, clipping it with an ellipsis when it exceeds `max_width`.
    pub fn text_truncated(
        &self,
        x: usize,
        y: usize,
        text: &str,
        max_width: usize,
        fg: u32,
        bg: u32,
    ) {
        if let Some(font) = self.font.borrow_mut().as_mut() {
            font.draw_text_truncated(self.fb, x, y, text, max_width, fg);
            return;
        }

        let max_chars = max_width / FONT_WIDTH;
        if text.chars().count() <= max_chars {
            self.bitmap_text(x, y, text, fg, bg);
            return;
        }
        if max_chars == 0 {
            return;
        }
        if max_chars <= 3 {
            let dots: alloc::string::String = "...".chars().take(max_chars).collect();
            self.bitmap_text(x, y, &dots, fg, bg);
            return;
        }
        let mut clipped = alloc::string::String::new();
        for ch in text.chars().take(max_chars - 3) {
            clipped.push(ch);
        }
        clipped.push_str("...");
        self.bitmap_text(x, y, &clipped, fg, bg);
    }

    fn bitmap_text(&self, x: usize, y: usize, text: &str, fg: u32, bg: u32) {
        let mut cursor_x = x;
        for ch in text.chars() {
            if cursor_x + FONT_WIDTH > WIDTH {
                break;
            }
            let glyph = if (ch as u32) < 128 {
                ch as usize
            } else {
                b'?' as usize
            };
            for gy in 0..FONT_HEIGHT {
                let py = y + gy;
                if py >= HEIGHT {
                    break;
                }
                let bits = FONT[glyph * FONT_HEIGHT + gy];
                let row = unsafe { self.fb.add(py * STRIDE) };
                for gx in 0..FONT_WIDTH {
                    let color = if bits & (1 << gx) != 0 { fg } else { bg };
                    unsafe { *row.add(cursor_x + gx) = color };
                }
            }
            cursor_x += FONT_WIDTH;
        }
    }
}
