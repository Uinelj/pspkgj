//! A tiny 32-bit framebuffer renderer used by the launcher UI.

use alloc::vec;
use alloc::vec::Vec;
use core::cell::{Cell, RefCell};

use psp::sys;

use crate::font::{Font, blend};

pub const WIDTH: usize = 480;
pub const HEIGHT: usize = 272;

/// Framebuffer stride in pixels. The display controller wants a power of two.
pub(crate) const STRIDE: usize = 512;

/// 8x8 bitmap font: 128 glyphs, 8 bytes per glyph, least significant bit
/// first (bit 0 is the leftmost pixel of a row).
const FONT: &[u8; 1024] = include_bytes!("../assets/font8x8_basic.bin");
const FONT_WIDTH: usize = 8;
const FONT_HEIGHT: usize = 8;

pub const fn rgb(r: u8, g: u8, b: u8) -> u32 {
    (r as u32) | ((g as u32) << 8) | ((b as u32) << 16)
}

pub const COLOR_BG: u32 = rgb(6, 14, 30);
pub const COLOR_HEADER: u32 = rgb(32, 56, 100);
pub const COLOR_FOOTER: u32 = rgb(8, 16, 34);
pub const COLOR_TEXT: u32 = rgb(240, 244, 252);
pub const COLOR_DIM: u32 = rgb(146, 166, 196);
pub const COLOR_ACCENT: u32 = rgb(108, 204, 255);
pub const COLOR_SELECTED_TEXT: u32 = rgb(255, 255, 255);
pub const COLOR_WARN: u32 = rgb(255, 208, 118);
pub const COLOR_ERROR_BG: u32 = rgb(66, 18, 28);
pub const COLOR_LOCAL: u32 = rgb(92, 224, 190);
pub const COLOR_NPS: u32 = rgb(126, 174, 255);
pub const COLOR_PANEL: u32 = rgb(8, 18, 38);

const BUTTON_CROSS: u32 = rgb(92, 170, 255);
const BUTTON_CIRCLE: u32 = rgb(255, 112, 118);
const BUTTON_TRIANGLE: u32 = rgb(112, 224, 150);
const BUTTON_SQUARE: u32 = rgb(255, 140, 206);
const BUTTON_DPAD: u32 = rgb(190, 204, 226);

#[derive(Clone, Copy)]
pub enum ButtonIcon {
    Cross,
    Circle,
    Triangle,
    Square,
    Dpad,
}

pub const fn lerp_color(a: u32, b: u32, t: u32, den: u32) -> u32 {
    let inv = den - t;
    let r = (((a & 0xFF) * inv + (b & 0xFF) * t) / den) & 0xFF;
    let g = ((((a >> 8) & 0xFF) * inv + ((b >> 8) & 0xFF) * t) / den) & 0xFF;
    let bl = ((((a >> 16) & 0xFF) * inv + ((b >> 16) & 0xFF) * t) / den) & 0xFF;
    r | (g << 8) | (bl << 16)
}

pub fn pulse_color(a: u32, b: u32, frame: u32) -> u32 {
    let s = (sin_q((frame as i32 * 18) & 1023) + 256) as u32;
    lerp_color(a, b, s, 512)
}

/// Smooth parabolic approximation of sin(2*pi*turns/1024), scaled to -256..256.
fn sin_q(turns: i32) -> i32 {
    let t = turns.rem_euclid(1024);
    let (sign, t) = if t > 512 { (-1, t - 512) } else { (1, t) };
    sign * (t * (512 - t) / 256)
}

fn isqrt(n: usize) -> usize {
    let mut root = 0;
    while (root + 1) * (root + 1) <= n {
        root += 1;
    }
    root
}

fn rounded_inset(row: usize, height: usize, radius: usize) -> usize {
    if radius == 0 || height == 0 {
        return 0;
    }
    let bottom = height - 1 - row;
    let distance = row.min(bottom);
    if distance >= radius {
        0
    } else {
        let y = radius - distance;
        radius - isqrt(radius * radius - y * y)
    }
}

/// Soft blue wave wallpaper behind the whole UI, generated once at startup so
/// redrawing screens only needs a fast memory copy.
fn build_background() -> Vec<u32> {
    let mut pixels = vec![0u32; WIDTH * HEIGHT];
    let top = rgb(8, 24, 54);
    let middle = rgb(5, 15, 36);
    let bottom = rgb(2, 7, 18);

    for y in 0..HEIGHT {
        let base = if y < 148 {
            lerp_color(top, middle, y as u32, 148)
        } else {
            lerp_color(middle, bottom, (y - 148) as u32, (HEIGHT - 148) as u32)
        };
        for x in 0..WIDTH {
            let mut color = base;
            let xi = x as i32;
            let yi = y as i32;

            // All waves use periods that divide WIDTH, keeping the tile
            // seamlessly scrollable horizontally.

            // Broad warm-blue ribbon.
            let cy = 176 + sin_q(xi * 1024 / (WIDTH as i32) + 130) * 38 / 256;
            let dist = (yi - cy).abs();
            if dist < 82 {
                let k = (82 - dist) as u32;
                let alpha = (k * k * 142 / (82 * 82)) as u8;
                color = blend(color, rgb(18, 88, 184), alpha);
                if dist < 3 {
                    color = blend(color, rgb(84, 182, 255), ((3 - dist) * 12) as u8);
                }
            }

            // Thinner cyan ribbon above it.
            let cy = 112 + sin_q(xi * 2 * 1024 / (WIDTH as i32) + 370) * 28 / 256;
            let dist = (yi - cy).abs();
            if dist < 56 {
                let k = (56 - dist) as u32;
                let alpha = (k * k * 92 / (56 * 56)) as u8;
                color = blend(color, rgb(26, 128, 218), alpha);
                if dist < 2 {
                    color = blend(color, rgb(116, 208, 255), ((2 - dist) * 14) as u8);
                }
            }

            // Low, darker ribbon for depth.
            let cy = 238 + sin_q(xi * 1024 / (WIDTH as i32) + 590) * 18 / 256;
            let dist = (yi - cy).abs();
            if dist < 34 {
                let k = (34 - dist) as u32;
                let alpha = (k * k * 72 / (34 * 34)) as u8;
                color = blend(color, rgb(30, 74, 158), alpha);
            }

            pixels[y * WIDTH + x] = color;
        }
    }
    pixels
}

/// The display framebuffer.
pub struct Screen {
    fb: Cell<*mut u32>,
    displayed: Cell<*mut u32>,
    background: Vec<u32>,
    font: RefCell<Option<Font>>,
}

impl Screen {
    /// Sets up the LCD display in 480x272 32-bit mode with two VRAM buffers.
    pub fn new() -> Screen {
        unsafe {
            sys::sceDisplaySetMode(sys::DisplayMode::Lcd, WIDTH, HEIGHT);
            // The OR maps VRAM through the uncached segment, as the PSP's own
            // debug renderer does.
            let fb0 = (0x4000_0000u32 | sys::sceGeEdramGetAddr() as u32) as *mut u32;
            let fb1 = fb0.add(STRIDE * HEIGHT);
            sys::sceDisplaySetFrameBuf(
                fb0 as *const u8,
                STRIDE,
                sys::DisplayPixelFormat::Psm8888,
                sys::DisplaySetBufSync::NextFrame,
            );
            Screen {
                fb: Cell::new(fb1),
                displayed: Cell::new(fb0),
                background: build_background(),
                font: RefCell::new(Font::new()),
            }
        }
    }

    fn fb_ptr(&self) -> *mut u32 {
        self.fb.get()
    }

    /// Flips the back buffer onto the display at the next vblank and swaps the
    /// buffers so drawing can continue without tearing.
    pub fn present(&self) {
        let back = self.fb.get();
        let front = self.displayed.get();
        unsafe {
            sys::sceDisplaySetFrameBuf(
                back as *const u8,
                STRIDE,
                sys::DisplayPixelFormat::Psm8888,
                sys::DisplaySetBufSync::NextFrame,
            );
            sys::sceDisplayWaitVblankStart();
        }
        self.displayed.set(back);
        self.fb.set(front);
    }

    pub fn wait_vblank(&self) {
        unsafe {
            sys::sceDisplayWaitVblankStart();
        }
    }

    pub fn displayed_ptr(&self) -> *const u8 {
        self.displayed.get() as *const u8
    }

    /// Points the GE draw buffer at the currently displayed VRAM buffer.
    ///
    /// The firmware on-screen keyboard renders its overlay with PPGe/GE
    /// commands, which target the GE framebuffer rather than our software
    /// back buffer. Queue a tiny raw GE display list once before opening the
    /// dialog so those overlays land in the visible VRAM buffer.
    pub fn prepare_dialog_overlay(&self) {
        #[repr(align(16))]
        struct GeList([u32; 8]);

        let map =
            |command: sys::GeCommand, value: u32| ((command as u32) << 24) | (value & 0x00ff_ffff);
        let fb = self.displayed.get() as u32;
        let mut list = GeList([0; 8]);
        list.0[0] = map(
            sys::GeCommand::FramebufPixFormat,
            sys::DisplayPixelFormat::Psm8888 as u32,
        );
        list.0[1] = map(sys::GeCommand::FrameBufPtr, fb);
        list.0[2] = map(
            sys::GeCommand::FrameBufWidth,
            ((fb & 0xff00_0000) >> 8) | STRIDE as u32,
        );
        list.0[3] = map(sys::GeCommand::Finish, 0);
        list.0[4] = map(sys::GeCommand::End, 0);
        list.0[5] = map(sys::GeCommand::Nop, 0);
        unsafe {
            let id = sys::sceGeListEnQueue(
                list.0.as_ptr() as *const core::ffi::c_void,
                core::ptr::null_mut(),
                -1,
                core::ptr::null_mut(),
            );
            if id >= 0 {
                sys::sceGeListSync(id, 0);
            }
        }
    }

    pub fn draw_background(&self, scroll: usize, frame: u32) {
        let fb = self.fb_ptr();
        let shift = scroll % WIDTH;
        for y in 0..HEIGHT {
            let dst = unsafe { fb.add(y * STRIDE) };
            let src = &self.background[y * WIDTH..(y + 1) * WIDTH];
            unsafe {
                if shift == 0 {
                    core::ptr::copy_nonoverlapping(src.as_ptr(), dst, WIDTH);
                } else {
                    let first = WIDTH - shift;
                    core::ptr::copy_nonoverlapping(src.as_ptr().add(shift), dst, first);
                    core::ptr::copy_nonoverlapping(src.as_ptr(), dst.add(first), shift);
                }
            }
        }

        // Soft drifting motes give the wallpaper some life.
        if frame != 0 {
            let f = frame as i32;
            for i in 0..22i32 {
                let seed = i * 37 + 11;
                let speed = 1 + (i % 3);
                let x = (seed * 53 + f * speed / 4).rem_euclid(WIDTH as i32);
                let y = (seed * 29 + (f / (6 + (i % 4))) * if i % 2 == 0 { 1 } else { -1 })
                    .rem_euclid(HEIGHT as i32);
                let radius = 2 + (i % 3);
                let color = match i % 4 {
                    0 => rgb(140, 220, 255),
                    1 => rgb(86, 160, 255),
                    2 => rgb(120, 140, 255),
                    _ => rgb(200, 240, 255),
                };
                self.fill_glow(x, y, radius, color, 52);
            }
        }
    }

    fn fill_glow(&self, cx: i32, cy: i32, radius: i32, color: u32, intensity: u8) {
        if radius <= 0 {
            return;
        }
        let r2 = radius * radius;
        let fb = self.fb_ptr();
        for dy in -radius..=radius {
            let py = cy + dy;
            if py < 0 || py >= HEIGHT as i32 {
                continue;
            }
            let row = unsafe { fb.add(py as usize * STRIDE) };
            for dx in -radius..=radius {
                let px = cx + dx;
                if px < 0 || px >= WIDTH as i32 {
                    continue;
                }
                let d2 = dx * dx + dy * dy;
                if d2 <= r2 {
                    let alpha = (intensity as i32 * (r2 - d2) / r2) as u8;
                    unsafe {
                        let dest = &mut *row.add(px as usize);
                        *dest = blend(*dest, color, alpha);
                    }
                }
            }
        }
    }

    pub fn clear(&self, color: u32) {
        for y in 0..HEIGHT {
            let row = unsafe { self.fb_ptr().add(y * STRIDE) };
            for x in 0..WIDTH {
                unsafe { *row.add(x) = color };
            }
        }
    }

    /// Blits a cached 14×14 RGBA thumbnail, downsampled to an 11×11 rounded tile.
    pub fn draw_thumbnail(&self, x: usize, y: usize, pixels: &[u8]) {
        const SOURCE: usize = 14;
        const SIZE: usize = 11;
        if pixels.len() < SOURCE * SOURCE * 4 {
            return;
        }
        for py in 0..SIZE {
            let py_abs = y + py;
            if py_abs >= HEIGHT {
                break;
            }
            let inset = rounded_inset(py, SIZE, 3);
            let sy = py * SOURCE / SIZE;
            let row = unsafe { self.fb_ptr().add(py_abs * STRIDE) };
            for px in 0..SIZE {
                if px < inset || px >= SIZE - inset {
                    continue;
                }
                let px_abs = x + px;
                if px_abs >= WIDTH {
                    break;
                }
                let sx = px * SOURCE / SIZE;
                let offset = (sy * SOURCE + sx) * 4;
                let alpha = pixels[offset + 3];
                if alpha == 0 {
                    continue;
                }
                let color = rgb(pixels[offset], pixels[offset + 1], pixels[offset + 2]);
                unsafe {
                    let dest = &mut *row.add(px_abs);
                    *dest = blend(*dest, color, alpha);
                }
            }
        }
    }

    pub fn fill_rect(&self, x: usize, y: usize, width: usize, height: usize, color: u32) {
        let x_end = x.saturating_add(width).min(WIDTH);
        let y_end = y.saturating_add(height).min(HEIGHT);
        for py in y..y_end {
            let row = unsafe { self.fb_ptr().add(py * STRIDE) };
            for px in x..x_end {
                unsafe { *row.add(px) = color };
            }
        }
    }

    pub fn fill_rect_alpha(
        &self,
        x: usize,
        y: usize,
        width: usize,
        height: usize,
        color: u32,
        alpha: u8,
    ) {
        let x_end = x.saturating_add(width).min(WIDTH);
        let y_end = y.saturating_add(height).min(HEIGHT);
        for py in y..y_end {
            let row = unsafe { self.fb_ptr().add(py * STRIDE) };
            for px in x..x_end {
                unsafe {
                    let dest = &mut *row.add(px);
                    *dest = blend(*dest, color, alpha);
                }
            }
        }
    }

    pub fn fill_circle(&self, cx: i32, cy: i32, radius: i32, color: u32) {
        if radius <= 0 {
            return;
        }
        let r2 = radius * radius;
        for dy in -radius..=radius {
            for dx in -radius..=radius {
                if dx * dx + dy * dy <= r2 {
                    self.put_pixel(cx + dx, cy + dy, color);
                }
            }
        }
    }

    pub fn fill_rounded_rect(
        &self,
        x: usize,
        y: usize,
        width: usize,
        height: usize,
        radius: usize,
        color: u32,
    ) {
        for row in 0..height {
            let inset = rounded_inset(row, height, radius);
            if width > inset * 2 {
                self.fill_rect(x + inset, y + row, width - inset * 2, 1, color);
            }
        }
    }

    pub fn fill_rounded_rect_alpha(
        &self,
        x: usize,
        y: usize,
        width: usize,
        height: usize,
        radius: usize,
        color: u32,
        alpha: u8,
    ) {
        for row in 0..height {
            let inset = rounded_inset(row, height, radius);
            if width > inset * 2 {
                self.fill_rect_alpha(x + inset, y + row, width - inset * 2, 1, color, alpha);
            }
        }
    }

    pub fn fill_rounded_rect_gradient(
        &self,
        x: usize,
        y: usize,
        width: usize,
        height: usize,
        radius: usize,
        left: u32,
        right: u32,
    ) {
        for row in 0..height {
            let inset = rounded_inset(row, height, radius);
            if width <= inset * 2 {
                continue;
            }
            let start = x + inset;
            let span = width - inset * 2;
            let row_ptr = unsafe { self.fb_ptr().add((y + row) * STRIDE) };
            for i in 0..span {
                let px = start + i;
                if px >= WIDTH {
                    break;
                }
                let t = if span <= 1 {
                    0
                } else {
                    (i as u32 * 1024) / (span as u32 - 1)
                };
                let t = t.min(1024);
                let inv = 1024 - t;
                let r = (((left & 0xFF) * inv + (right & 0xFF) * t) >> 10) & 0xFF;
                let g = ((((left >> 8) & 0xFF) * inv + ((right >> 8) & 0xFF) * t) >> 10) & 0xFF;
                let b = ((((left >> 16) & 0xFF) * inv + ((right >> 16) & 0xFF) * t) >> 10) & 0xFF;
                let color = r | (g << 8) | (b << 16);
                unsafe {
                    *row_ptr.add(px) = color;
                }
            }
        }
    }

    fn put_pixel(&self, x: i32, y: i32, color: u32) {
        if x < 0 || y < 0 || x >= WIDTH as i32 || y >= HEIGHT as i32 {
            return;
        }
        let row = unsafe { self.fb_ptr().add(y as usize * STRIDE) };
        unsafe {
            *row.add(x as usize) = color;
        }
    }

    fn draw_line(&self, x0: i32, y0: i32, x1: i32, y1: i32, color: u32) {
        let dx = (x1 - x0).abs();
        let dy = -(y1 - y0).abs();
        let sx = if x0 < x1 { 1 } else { -1 };
        let sy = if y0 < y1 { 1 } else { -1 };
        let mut err = dx + dy;
        let mut x = x0;
        let mut y = y0;
        loop {
            self.put_pixel(x, y, color);
            self.put_pixel(x + 1, y, color);
            self.put_pixel(x, y + 1, color);
            if x == x1 && y == y1 {
                break;
            }
            let e2 = 2 * err;
            if e2 >= dy {
                err += dy;
                x += sx;
            }
            if e2 <= dx {
                err += dx;
                y += sy;
            }
        }
    }

    fn draw_button_icon(&self, x: usize, y: usize, icon: ButtonIcon) {
        let x = x as i32;
        let y = y as i32;
        match icon {
            ButtonIcon::Cross => {
                for i in 0..7 {
                    self.put_pixel(x + 1 + i, y + 1 + i, BUTTON_CROSS);
                    self.put_pixel(x + 2 + i, y + 1 + i, BUTTON_CROSS);
                    self.put_pixel(x + 8 - i, y + 1 + i, BUTTON_CROSS);
                    self.put_pixel(x + 9 - i, y + 1 + i, BUTTON_CROSS);
                }
            }
            ButtonIcon::Circle => {
                for py in 0..10 {
                    for px in 0..10 {
                        let dx = px * 2 - 9;
                        let dy = py * 2 - 9;
                        let d2 = dx * dx + dy * dy;
                        if (42..=81).contains(&d2) {
                            self.put_pixel(x + px, y + py, BUTTON_CIRCLE);
                        }
                    }
                }
            }
            ButtonIcon::Triangle => {
                self.draw_line(x + 5, y + 1, x + 1, y + 8, BUTTON_TRIANGLE);
                self.draw_line(x + 5, y + 1, x + 9, y + 8, BUTTON_TRIANGLE);
                self.draw_line(x + 1, y + 8, x + 9, y + 8, BUTTON_TRIANGLE);
            }
            ButtonIcon::Square => {
                self.fill_rect(x as usize + 2, y as usize + 1, 6, 2, BUTTON_SQUARE);
                self.fill_rect(x as usize + 2, y as usize + 8, 6, 1, BUTTON_SQUARE);
                self.fill_rect(x as usize + 1, y as usize + 1, 2, 8, BUTTON_SQUARE);
                self.fill_rect(x as usize + 8, y as usize + 1, 1, 8, BUTTON_SQUARE);
            }
            ButtonIcon::Dpad => {
                self.fill_rect(x as usize + 3, y as usize + 1, 4, 8, BUTTON_DPAD);
                self.fill_rect(x as usize + 1, y as usize + 3, 8, 4, BUTTON_DPAD);
            }
        }
    }

    pub fn button_hint_width(&self, label: &str) -> usize {
        13 + self.text_width(label)
    }

    /// Draws a colored PSP button glyph followed by `label`, returning the x
    /// coordinate after it.
    pub fn button_hint(&self, x: usize, y: usize, icon: ButtonIcon, label: &str, fg: u32) -> usize {
        self.draw_button_icon(x, y + 1, icon);
        self.text(x + 13, y, label, fg, COLOR_FOOTER);
        x + self.button_hint_width(label)
    }

    /// Draws one line of text. Uses the PSP firmware Japanese font when
    /// available, otherwise falls back to the bundled 8x8 ASCII bitmap font.
    pub fn text(&self, x: usize, y: usize, text: &str, fg: u32, bg: u32) {
        if let Some(font) = self.font.borrow_mut().as_mut() {
            font.draw_text(self.fb_ptr(), x, y, text, fg);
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
            font.draw_text_truncated(self.fb_ptr(), x, y, text, max_width, fg);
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
                let row = unsafe { self.fb_ptr().add(py * STRIDE) };
                for gx in 0..FONT_WIDTH {
                    let color = if bits & (1 << gx) != 0 { fg } else { bg };
                    unsafe { *row.add(cursor_x + gx) = color };
                }
            }
            cursor_x += FONT_WIDTH;
        }
    }
}
