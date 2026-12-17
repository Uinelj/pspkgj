//! The launcher's state machine and screen drawing.

use alloc::borrow::Cow;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use psp::sys;

use pkgp::download::{self, ResumePlan};
use pkgp::gameinfo::{self, GameInfo};
use pkgp::nps;
use pkgp::pkg;
use pkgp::psar;
use pkgp::region::Region;

use crate::http::{self, HttpClient};
use crate::sysio::{self, File};
use crate::systemctrl;
use crate::ui::{self, Screen};

/// Image formats listed by ARK-4's launcher.
const IMAGE_EXTENSIONS: [&str; 6] = ["iso", "img", "cso", "zso", "jso", "dax"];

/// How deep below an `ISO` folder directories are searched.
const MAX_SCAN_DEPTH: usize = 4;

/// Refuse to load absurdly large NPS indexes into memory.
const MAX_INDEX_SIZE: u64 = 4 * 1024 * 1024;

const HEADER_H: usize = 24;
const LIST_Y: usize = 25;
const LINE_H: usize = 20;
const VISIBLE_ROWS: usize = 10;
const FOOTER_Y: usize = 226;

enum State {
    List,
    LaunchFailed(i32),
    DownloadFailed {
        heading: &'static str,
        message: String,
        detail: String,
    },
}

/// Byte range of a string stored in [`Library::arena`].
#[derive(Clone, Copy, PartialEq, Eq)]
struct TextRef {
    start: u32,
    len: u32,
}

impl TextRef {
    const EMPTY: Self = Self { start: 0, len: 0 };
}

#[derive(Clone, Copy)]
enum Source {
    Local,
    Nps { url: TextRef },
}

#[derive(Clone, Copy)]
struct Game {
    path: TextRef,
    file_name: TextRef,
    name: TextRef,
    title_id: Option<TextRef>,
    region: Region,
    has_eboot_old: bool,
    size: u64,
    source: Source,
}

/// All game names, paths and URLs are kept in one arena. The PSP global
/// allocator creates a kernel object per allocation, so storing a real NPS
/// catalog with one `String` per field would exhaust the object limit.
struct Library {
    arena: Vec<u8>,
    games: Vec<Game>,
    local_count: usize,
    nps_count: usize,
    storage_device: &'static str,
    index_error: Option<String>,
}

fn arena_text(arena: &[u8], text: TextRef) -> &str {
    let start = text.start as usize;
    let end = start + text.len as usize;
    core::str::from_utf8(&arena[start..end]).unwrap_or("")
}

impl Library {
    fn new() -> Self {
        Self {
            arena: Vec::new(),
            games: Vec::new(),
            local_count: 0,
            nps_count: 0,
            storage_device: "ms0:",
            index_error: None,
        }
    }

    fn intern(&mut self, text: &str) -> TextRef {
        let start = self.arena.len() as u32;
        self.arena.extend_from_slice(text.as_bytes());
        TextRef {
            start,
            len: text.len() as u32,
        }
    }

    fn text(&self, text: TextRef) -> &str {
        arena_text(&self.arena, text)
    }
}

struct NpsJob {
    title_id: String,
    url: String,
    name: String,
    size: u64,
}

enum ListAction {
    Local {
        path: String,
        name: String,
        has_eboot_old: bool,
        title_id: Option<String>,
    },
    Nps(NpsJob),
}

enum JobError {
    Canceled,
    Failed {
        heading: &'static str,
        message: String,
        detail: String,
    },
}

fn file_extension(name: &str) -> Option<&str> {
    let (_, extension) = name.rsplit_once('.')?;
    Some(extension)
}

fn is_image(name: &str) -> bool {
    file_extension(name).is_some_and(|extension| {
        IMAGE_EXTENSIONS
            .iter()
            .any(|candidate| extension.eq_ignore_ascii_case(candidate))
    })
}

/// Only uncompressed ISO 9660 images can be inspected for metadata; the
/// compressed formats are listed by file name and left to the UMD driver.
fn is_plain_iso(name: &str) -> bool {
    file_extension(name).is_some_and(|extension| {
        extension.eq_ignore_ascii_case("iso") || extension.eq_ignore_ascii_case("img")
    })
}

fn read_metadata(path: &str) -> GameInfo {
    match File::open(path) {
        Some(file) => gameinfo::read(&file).unwrap_or_default(),
        None => GameInfo::default(),
    }
}

fn scan_dir(library: &mut Library, dir: &str, depth: usize) {
    let Ok(entries) = sysio::read_dir(dir) else {
        return;
    };

    for entry in entries {
        let path = format!("{dir}/{}", entry.name);
        if entry.is_dir {
            if depth < MAX_SCAN_DEPTH {
                scan_dir(library, &path, depth + 1);
            }
            continue;
        }
        if !is_image(&entry.name) {
            continue;
        }

        let info = if is_plain_iso(&entry.name) {
            read_metadata(&path)
        } else {
            GameInfo::default()
        };
        let region = info
            .title_id
            .as_deref()
            .map(Region::from_title_id)
            .unwrap_or(Region::Unknown);
        let name = info.title.as_deref().unwrap_or(&entry.name);
        let path = library.intern(&path);
        let file_name = library.intern(&entry.name);
        let name = library.intern(name);
        let title_id = info.title_id.as_deref().map(|id| library.intern(id));
        let has_eboot_old = info.has_eboot_old;
        library.games.push(Game {
            path,
            file_name,
            name,
            title_id,
            region,
            has_eboot_old,
            size: entry.size,
            source: Source::Local,
        });
    }
}

fn compare_names(a: &str, b: &str) -> core::cmp::Ordering {
    a.bytes()
        .map(|byte| byte.to_ascii_lowercase())
        .cmp(b.bytes().map(|byte| byte.to_ascii_lowercase()))
}

fn nps_region(label: &str, title_id: &str) -> Region {
    if label.eq_ignore_ascii_case("US") || label.eq_ignore_ascii_case("USA") {
        Region::Usa
    } else if label.eq_ignore_ascii_case("EU") || label.eq_ignore_ascii_case("EUR") {
        Region::Europe
    } else if label.eq_ignore_ascii_case("JP") || label.eq_ignore_ascii_case("JPN") {
        Region::Japan
    } else if label.eq_ignore_ascii_case("ASIA") || label.eq_ignore_ascii_case("AS") {
        Region::Asia
    } else if label.eq_ignore_ascii_case("INT") {
        Region::International
    } else {
        Region::from_title_id(title_id)
    }
}

fn local_iso_matches(path: &str, title_id: &str) -> bool {
    let Some(name) = path
        .strip_prefix("ms0:/ISO/")
        .or_else(|| path.strip_prefix("ef0:/ISO/"))
    else {
        return false;
    };
    name.strip_suffix(".iso") == Some(title_id)
}

fn load_library() -> Library {
    let mut library = Library::new();
    for root in ["ms0:/ISO", "ef0:/ISO"] {
        scan_dir(&mut library, root, 0);
    }
    library.local_count = library.games.len();
    library.storage_device = if sysio::exists("ms0:/") {
        "ms0:"
    } else {
        "ef0:"
    };

    for device in ["ms0:", "ef0:"] {
        let path = download::index_path(device);
        if !sysio::exists(&path) {
            continue;
        }
        library.storage_device = device;
        let Some(size) = sysio::file_size(&path) else {
            library.index_error = Some(format!("Cannot inspect {path}"));
            break;
        };
        if size > MAX_INDEX_SIZE {
            library.index_error = Some(String::from("PSP_GAMES.tsv is too large"));
            break;
        }
        let Some(mut file) = File::open(&path) else {
            library.index_error = Some(format!("Cannot open {path}"));
            break;
        };
        let mut bytes = Vec::with_capacity(size as usize);
        if !file.read_to_end(&mut bytes) {
            library.index_error = Some(format!("Cannot read {path}"));
            break;
        }
        drop(file);

        let text: Cow<'_, str> = match core::str::from_utf8(&bytes) {
            Ok(text) => Cow::Borrowed(text),
            Err(_) => Cow::Owned(String::from_utf8_lossy(&bytes).into_owned()),
        };
        match nps::parse(&text) {
            Ok(items) => {
                for item in items {
                    if item.title_id.is_empty() {
                        continue;
                    }
                    // If the game is already installed under ISO/, the local
                    // scan above lists it; do not show a duplicate download
                    // entry.
                    let installed = library.games.iter().any(|game| {
                        matches!(game.source, Source::Local)
                            && local_iso_matches(library.text(game.path), item.title_id)
                    });
                    if installed {
                        continue;
                    }
                    if item.url.is_empty() || item.size == 0 {
                        continue;
                    }

                    let region = nps_region(item.region, item.title_id);
                    let name_text = if item.name.trim().is_empty() {
                        item.title_id
                    } else {
                        item.name
                    };
                    let title_id = library.intern(item.title_id);
                    let name = library.intern(name_text);
                    let url = library.intern(item.url);
                    library.games.push(Game {
                        path: TextRef::EMPTY,
                        file_name: TextRef::EMPTY,
                        name,
                        title_id: Some(title_id),
                        region,
                        has_eboot_old: false,
                        size: item.size,
                        source: Source::Nps { url },
                    });
                    library.nps_count += 1;
                }
            }
            Err(err) => library.index_error = Some(format!("PSP_GAMES.tsv: {err}")),
        }
        break;
    }

    let arena = &library.arena;
    library.games.sort_unstable_by(|a, b| {
        let name_a = arena_text(arena, a.name);
        let name_b = arena_text(arena, b.name);
        let path_a = arena_text(arena, a.path);
        let path_b = arena_text(arena, b.path);
        let id_a = a.title_id.map(|id| arena_text(arena, id));
        let id_b = b.title_id.map(|id| arena_text(arena, id));
        compare_names(name_a, name_b)
            .then_with(|| path_a.cmp(path_b))
            .then_with(|| id_a.cmp(&id_b))
    });
    library
}

fn adjust_scroll(scroll: &mut usize, selected: usize, count: usize) {
    if count == 0 {
        *scroll = 0;
        return;
    }
    if selected < *scroll {
        *scroll = selected;
    }
    if selected >= *scroll + VISIBLE_ROWS {
        *scroll = selected + 1 - VISIBLE_ROWS;
    }
    let max_scroll = count.saturating_sub(VISIBLE_ROWS);
    if *scroll > max_scroll {
        *scroll = max_scroll;
    }
}

fn human_size(bytes: u64) -> String {
    const KB: u64 = 1024;
    const MB: u64 = KB * 1024;
    const GB: u64 = MB * 1024;
    if bytes >= GB {
        format!("{}.{} GB", bytes / GB, (bytes % GB) * 10 / GB)
    } else if bytes >= MB {
        format!("{}.{} MB", bytes / MB, (bytes % MB) * 10 / MB)
    } else if bytes >= KB {
        format!("{}.{} KB", bytes / KB, (bytes % KB) * 10 / KB)
    } else {
        format!("{bytes} B")
    }
}

fn draw_truncated(
    screen: &Screen,
    x: usize,
    y: usize,
    text: &str,
    max_width: usize,
    fg: u32,
    bg: u32,
) {
    screen.text_truncated(x, y, text, max_width, fg, bg);
}

fn now_us() -> i64 {
    unsafe { sys::sceKernelGetSystemTimeWide() }
}

fn read_buttons() -> sys::CtrlButtons {
    let mut pad = sys::SceCtrlData::default();
    unsafe { sys::sceCtrlReadBufferPositive(&mut pad, 1) };
    pad.buttons
}

fn cancel_pressed() -> bool {
    read_buttons().contains(sys::CtrlButtons::CIRCLE)
}

fn draw_logo(screen: &Screen, x: usize, y: usize) {
    screen.fill_rounded_rect_gradient(
        x,
        y,
        20,
        20,
        6,
        ui::rgb(74, 188, 255),
        ui::rgb(68, 108, 240),
    );
    let white = ui::COLOR_TEXT;
    screen.fill_rect(x + 8, y + 4, 4, 7, white);
    for i in 0..4 {
        screen.fill_rect(x + 5 + i, y + 10 + i, 2, 2, white);
        screen.fill_rect(x + 12 - i, y + 10 + i, 2, 2, white);
    }
}

fn draw_controls(screen: &Screen, y: usize, is_nps: bool) {
    let launch = if is_nps { "Download" } else { "Launch" };
    let gap = 10;
    let full = screen.button_hint_width(launch)
        + gap
        + screen.button_hint_width("Move")
        + gap
        + screen.text_width("L/R Page")
        + gap
        + screen.button_hint_width("Rescan")
        + gap
        + screen.text_width("HOME Exit");
    let (page, home) = if full <= ui::WIDTH - 28 {
        ("L/R Page", "HOME Exit")
    } else {
        ("Page", "HOME")
    };
    let mut x = 14;
    x = screen.button_hint(x, y, ui::ButtonIcon::Cross, launch, ui::COLOR_TEXT) + gap;
    x = screen.button_hint(x, y, ui::ButtonIcon::Dpad, "Move", ui::COLOR_TEXT) + gap;
    screen.text(x, y, page, ui::COLOR_DIM, ui::COLOR_FOOTER);
    x += screen.text_width(page) + gap;
    x = screen.button_hint(x, y, ui::ButtonIcon::Triangle, "Rescan", ui::COLOR_TEXT) + gap;
    screen.text(x, y, home, ui::COLOR_DIM, ui::COLOR_FOOTER);
}

fn draw_list(
    screen: &Screen,
    library: &Library,
    selected: usize,
    scroll: usize,
    highlight_fp: i32,
    anim_frame: u32,
) {
    screen.draw_background(anim_frame as usize % ui::WIDTH, anim_frame);

    // Top bar with logo, title and library counts.
    screen.fill_rect_alpha(0, 0, ui::WIDTH, HEADER_H, ui::rgb(3, 10, 24), 165);
    screen.fill_rect_alpha(0, HEADER_H - 1, ui::WIDTH, 1, ui::rgb(112, 178, 245), 95);
    draw_logo(screen, 10, 2);
    screen.text(36, 2, "pkgp", ui::COLOR_TEXT, ui::COLOR_HEADER);

    let count = if library.index_error.is_some() {
        format!("{} ISO  NPS error", library.local_count)
    } else if library.nps_count > 0 {
        format!("{} ISO  {} NPS", library.local_count, library.nps_count)
    } else {
        format!("{} ISO", library.local_count)
    };
    let count_color = if library.index_error.is_some() {
        ui::COLOR_WARN
    } else {
        ui::COLOR_TEXT
    };
    let count_w = screen.text_width(&count);
    let pill_w = count_w + 30;
    let pill_x = ui::WIDTH.saturating_sub(12).saturating_sub(pill_w);
    screen.fill_rounded_rect_alpha(pill_x, 2, pill_w, 20, 10, ui::rgb(4, 12, 26), 190);
    screen.fill_circle(
        pill_x as i32 + 11,
        12,
        3,
        if library.index_error.is_some() {
            ui::COLOR_WARN
        } else {
            ui::COLOR_ACCENT
        },
    );
    screen.text(pill_x + 19, 2, &count, count_color, ui::COLOR_HEADER);

    // Translucent list card.
    screen.fill_rounded_rect_alpha(4, 24, 472, 200, 10, ui::rgb(5, 12, 26), 152);

    if library.games.is_empty() {
        if let Some(err) = &library.index_error {
            screen.text(24, 54, "NPS index error", ui::COLOR_WARN, ui::COLOR_BG);
            draw_truncated(
                screen,
                24,
                84,
                err,
                ui::WIDTH - 48,
                ui::COLOR_TEXT,
                ui::COLOR_BG,
            );
            screen.text(
                24,
                114,
                "Fix PSP_GAMES.tsv in PSP/GAME/pkgp",
                ui::COLOR_DIM,
                ui::COLOR_BG,
            );
        } else {
            screen.text(
                24,
                54,
                "No ISOs or PSP_GAMES.tsv found",
                ui::COLOR_WARN,
                ui::COLOR_BG,
            );
            screen.text(
                24,
                84,
                "ISO folder: ms0:/ISO or ef0:/ISO",
                ui::COLOR_DIM,
                ui::COLOR_BG,
            );
            screen.text(
                24,
                112,
                "Index: ms0:/PSP/GAME/pkgp/PSP_GAMES.tsv",
                ui::COLOR_DIM,
                ui::COLOR_BG,
            );
        }
    } else {
        let end = (scroll + VISIBLE_ROWS).min(library.games.len());

        // Static row shading behind the animated selection bar.
        for row in 0..(end - scroll) {
            if row % 2 == 1 {
                let y = LIST_Y + row * LINE_H;
                screen.fill_rect_alpha(10, y - 1, 450, 19, ui::rgb(255, 255, 255), 6);
            }
        }

        // Sliding XMB-style selection bar.
        let max_row_fp = (VISIBLE_ROWS.saturating_sub(1) as i32) * 16;
        let row_fp = highlight_fp.clamp(0, max_row_fp);
        let card_y = (LIST_Y as i32 - 1 + row_fp * LINE_H as i32 / 16) as usize;
        screen.fill_rounded_rect_gradient(
            8,
            card_y,
            456,
            19,
            6,
            ui::rgb(55, 136, 236),
            ui::rgb(28, 82, 176),
        );
        let sheen = 18 + ((anim_frame as usize * 2) % 420);
        screen.fill_rect_alpha(sheen, card_y + 2, 34, 15, ui::rgb(255, 255, 255), 14);
        screen.fill_rounded_rect(
            11,
            card_y + 3,
            3,
            15,
            1,
            ui::pulse_color(ui::COLOR_ACCENT, ui::rgb(200, 246, 255), anim_frame),
        );

        for (row, index) in (scroll..end).enumerate() {
            let game = &library.games[index];
            let y = LIST_Y + row * LINE_H;
            let is_selected = index == selected;
            let row_bg = ui::COLOR_PANEL;
            let title_fg = if is_selected {
                ui::COLOR_SELECTED_TEXT
            } else {
                ui::COLOR_TEXT
            };
            let dim_fg = if is_selected {
                ui::COLOR_SELECTED_TEXT
            } else {
                ui::COLOR_DIM
            };
            let is_local = matches!(game.source, Source::Local);
            let (badge_bg, badge_fg) = if is_selected {
                (ui::rgb(255, 255, 255), ui::COLOR_SELECTED_TEXT)
            } else if is_local {
                (ui::rgb(18, 72, 74), ui::COLOR_LOCAL)
            } else {
                (ui::rgb(24, 48, 100), ui::COLOR_NPS)
            };
            if is_selected {
                screen.fill_rounded_rect_alpha(18, y + 1, 30, 16, 5, badge_bg, 46);
            } else {
                screen.fill_rounded_rect(18, y + 1, 30, 16, 5, badge_bg);
            }
            let code = game.region.code();
            let code_w = screen.text_width(code);
            screen.text(
                18 + 30usize.saturating_sub(code_w) / 2,
                y,
                code,
                badge_fg,
                row_bg,
            );

            let title_x = 54;
            let size = human_size(game.size);
            let size_x = ui::WIDTH
                .saturating_sub(20)
                .saturating_sub(screen.text_width(&size));
            let title_width = size_x.saturating_sub(8).saturating_sub(title_x);
            draw_truncated(
                screen,
                title_x,
                y,
                library.text(game.name),
                title_width,
                title_fg,
                row_bg,
            );
            screen.text(size_x, y, &size, dim_fg, row_bg);
        }

        let total = library.games.len();
        if total > VISIBLE_ROWS {
            let track_x = 469;
            let track_y = 28;
            let track_h = 192;
            screen.fill_rounded_rect_alpha(
                track_x,
                track_y,
                3,
                track_h,
                1,
                ui::rgb(255, 255, 255),
                24,
            );
            let thumb_h = ((track_h * VISIBLE_ROWS) / total).max(18).min(track_h);
            let max_scroll = total - VISIBLE_ROWS;
            let thumb_y = track_y
                + if max_scroll > 0 {
                    (track_h - thumb_h) * scroll / max_scroll
                } else {
                    0
                };
            screen.fill_rounded_rect(track_x, thumb_y, 3, thumb_h, 1, ui::COLOR_ACCENT);
        }
    }

    // Bottom details and button legend.
    screen.fill_rect_alpha(
        0,
        FOOTER_Y,
        ui::WIDTH,
        ui::HEIGHT - FOOTER_Y,
        ui::rgb(3, 9, 20),
        190,
    );
    screen.fill_rect_alpha(0, FOOTER_Y, ui::WIDTH, 1, ui::rgb(104, 170, 240), 95);

    if let Some(game) = library.games.get(selected) {
        let mut x = 14;
        if let Some(title_id) = game.title_id {
            let id_text = library.text(title_id);
            screen.text(x, 227, id_text, ui::COLOR_ACCENT, ui::COLOR_FOOTER);
            x += screen.text_width(id_text) + 10;
        }
        let (detail, detail_color) = match game.source {
            Source::Local => (library.text(game.file_name), ui::COLOR_DIM),
            Source::Nps { .. } => ("NPS download - not installed", ui::COLOR_NPS),
        };
        draw_truncated(
            screen,
            x,
            227,
            detail,
            ui::WIDTH.saturating_sub(14).saturating_sub(x),
            detail_color,
            ui::COLOR_FOOTER,
        );
        draw_controls(screen, 245, matches!(game.source, Source::Nps { .. }));
    } else {
        screen.text(14, 227, "No game selected", ui::COLOR_DIM, ui::COLOR_FOOTER);
        draw_controls(screen, 245, false);
    }
}

fn draw_launching_common(screen: &Screen, name: &str, path: &str) {
    screen.draw_background(0, 0);
    screen.fill_rect_alpha(0, 0, ui::WIDTH, ui::HEIGHT, ui::rgb(2, 6, 14), 50);

    let px = 50;
    let py = 74;
    let pw = 380;
    screen.fill_rounded_rect_alpha(px, py, pw, 124, 14, ui::rgb(6, 15, 32), 210);
    screen.fill_rounded_rect(px + 20, py + 18, 4, 24, 2, ui::COLOR_ACCENT);
    screen.text(
        px + 32,
        py + 18,
        "Launching...",
        ui::COLOR_ACCENT,
        ui::COLOR_BG,
    );
    draw_truncated(
        screen,
        px + 20,
        py + 52,
        name,
        pw - 40,
        ui::COLOR_TEXT,
        ui::COLOR_BG,
    );
    draw_truncated(
        screen,
        px + 20,
        py + 78,
        path,
        pw - 40,
        ui::COLOR_DIM,
        ui::COLOR_BG,
    );
    screen.fill_rounded_rect_gradient(
        px + 20,
        py + 108,
        pw - 40,
        3,
        1,
        ui::rgb(70, 170, 255),
        ui::rgb(124, 232, 214),
    );
}

fn draw_launching(screen: &Screen, library: &Library, game: &Game) {
    draw_launching_common(screen, library.text(game.name), library.text(game.path));
}

fn draw_launching_local(screen: &Screen, name: &str, path: &str) {
    draw_launching_common(screen, name, path);
}

fn draw_progress(
    screen: &Screen,
    name: &str,
    phase: &str,
    done: u64,
    total: u64,
    extra: &str,
    hint: &str,
) {
    screen.draw_background(0, 0);
    screen.fill_rect_alpha(0, 0, ui::WIDTH, ui::HEIGHT, ui::rgb(2, 6, 14), 72);

    let px = 40;
    let py = 38;
    let pw = 400;
    screen.fill_rounded_rect_alpha(px, py, pw, 176, 14, ui::rgb(7, 16, 34), 210);
    screen.fill_rounded_rect(px + 20, py + 16, 4, 24, 2, ui::COLOR_ACCENT);
    screen.text(px + 32, py + 16, phase, ui::COLOR_ACCENT, ui::COLOR_BG);
    draw_truncated(
        screen,
        px + 20,
        py + 46,
        name,
        pw - 40,
        ui::COLOR_TEXT,
        ui::COLOR_BG,
    );

    let bar_x = px + 20;
    let bar_y = py + 122;
    let bar_w = pw - 40;
    let bar_h = 14;
    if let Some(pct) = download::percent(done, total) {
        let sizes = format!("{} / {}", human_size(done), human_size(total));
        screen.text(bar_x, py + 90, &sizes, ui::COLOR_TEXT, ui::COLOR_BG);
        let pct_text = format!("{pct}%");
        let pct_x = ui::WIDTH
            .saturating_sub(px + 20)
            .saturating_sub(screen.text_width(&pct_text));
        screen.text(pct_x, py + 90, &pct_text, ui::COLOR_ACCENT, ui::COLOR_BG);
        screen.fill_rounded_rect(bar_x, bar_y, bar_w, bar_h, 7, ui::rgb(20, 38, 68));
        if pct > 0 {
            let fill = ((bar_w * pct as usize) / 100).max(bar_h);
            screen.fill_rounded_rect_gradient(
                bar_x,
                bar_y,
                fill.min(bar_w),
                bar_h,
                7,
                ui::rgb(70, 170, 255),
                ui::rgb(124, 232, 214),
            );
        }
    } else if done > 0 {
        let written = format!("{} written", human_size(done));
        screen.text(bar_x, py + 90, &written, ui::COLOR_TEXT, ui::COLOR_BG);
        screen.fill_rounded_rect(bar_x, bar_y, bar_w, bar_h, 7, ui::rgb(20, 38, 68));
        let segment = 96.min(bar_w);
        let travel = bar_w - segment;
        let pos = if travel > 0 {
            ((done / 32_768) as usize * 13) % (travel + 1)
        } else {
            0
        };
        screen.fill_rounded_rect_gradient(
            bar_x + pos,
            bar_y,
            segment,
            bar_h,
            7,
            ui::rgb(70, 170, 255),
            ui::rgb(124, 232, 214),
        );
    } else if !extra.is_empty() {
        draw_truncated(
            screen,
            bar_x,
            py + 90,
            extra,
            bar_w,
            ui::COLOR_TEXT,
            ui::COLOR_BG,
        );
    }

    if !hint.is_empty() {
        let label = hint.strip_prefix("Circle ").unwrap_or(hint);
        let width = screen.button_hint_width(label);
        let hx = (ui::WIDTH - width) / 2;
        screen.button_hint(hx, 230, ui::ButtonIcon::Circle, label, ui::COLOR_TEXT);
    }
}

fn draw_problem(screen: &Screen, heading: &str, message: &str, detail: &str) {
    screen.draw_background(0, 0);
    screen.fill_rect_alpha(0, 0, ui::WIDTH, ui::HEIGHT, ui::rgb(26, 4, 12), 145);
    let px = 40;
    let py = 42;
    let pw = 400;
    screen.fill_rounded_rect_alpha(px, py, pw, 176, 14, ui::rgb(34, 9, 18), 220);
    screen.fill_rounded_rect(px + 20, py + 18, 4, 24, 2, ui::COLOR_WARN);
    screen.text(
        px + 34,
        py + 18,
        heading,
        ui::COLOR_WARN,
        ui::COLOR_ERROR_BG,
    );
    draw_truncated(
        screen,
        px + 20,
        py + 56,
        message,
        pw - 40,
        ui::COLOR_TEXT,
        ui::COLOR_ERROR_BG,
    );
    draw_truncated(
        screen,
        px + 20,
        py + 84,
        detail,
        pw - 40,
        ui::COLOR_DIM,
        ui::COLOR_ERROR_BG,
    );
    let prompt = "Press X or Circle to return to the list.";
    let w = screen.text_width(prompt);
    screen.text(
        (ui::WIDTH.saturating_sub(w)) / 2,
        236,
        prompt,
        ui::COLOR_DIM,
        ui::COLOR_BG,
    );
}

fn draw_failure(screen: &Screen, library: &Library, game: Option<&Game>, code: i32) {
    screen.draw_background(0, 0);
    screen.fill_rect_alpha(0, 0, ui::WIDTH, ui::HEIGHT, ui::rgb(26, 4, 12), 145);
    let px = 40;
    let py = 32;
    let pw = 400;
    screen.fill_rounded_rect_alpha(px, py, pw, 200, 14, ui::rgb(34, 9, 18), 220);
    screen.fill_rounded_rect(px + 20, py + 16, 4, 24, 2, ui::COLOR_WARN);
    screen.text(
        px + 34,
        py + 16,
        "Launch failed",
        ui::COLOR_WARN,
        ui::COLOR_ERROR_BG,
    );
    let message = format!("Error code 0x{:08X}", code as u32);
    screen.text(
        px + 20,
        py + 48,
        &message,
        ui::COLOR_TEXT,
        ui::COLOR_ERROR_BG,
    );
    if let Some(game) = game {
        draw_truncated(
            screen,
            px + 20,
            py + 76,
            library.text(game.name),
            pw - 40,
            ui::COLOR_TEXT,
            ui::COLOR_ERROR_BG,
        );
        draw_truncated(
            screen,
            px + 20,
            py + 102,
            library.text(game.path),
            pw - 40,
            ui::COLOR_DIM,
            ui::COLOR_ERROR_BG,
        );
    }
    screen.text(
        px + 20,
        py + 132,
        "ARK-4 required (SystemCtrlForUser)",
        ui::COLOR_DIM,
        ui::COLOR_ERROR_BG,
    );
    let label = "Back";
    let width = screen.button_hint_width(label);
    let hx = (ui::WIDTH - width) / 2;
    screen.button_hint(hx, py + 166, ui::ButtonIcon::Cross, label, ui::COLOR_TEXT);
}

/// Writes PSAR ISO blocks to the temporary output file while updating the
/// extraction progress screen.
struct ExtractSink<'a> {
    file: File,
    screen: &'a Screen,
    name: &'a str,
    written: u64,
    last_draw: i64,
    canceled: bool,
}

impl psar::Sink for ExtractSink<'_> {
    fn write(&mut self, data: &[u8]) -> Result<(), psar::Error> {
        if !self.file.write_all(data) {
            return Err(psar::Error::Output);
        }
        self.written += data.len() as u64;
        let now = now_us();
        if now.saturating_sub(self.last_draw) >= 100_000 {
            if cancel_pressed() {
                self.canceled = true;
                return Err(psar::Error::Output);
            }
            self.last_draw = now;
            draw_progress(
                self.screen,
                self.name,
                "Extracting ISO...",
                self.written,
                0,
                "",
                "Circle Cancel",
            );
            self.screen.present();
        }
        Ok(())
    }
}

fn download_and_repackage(
    screen: &Screen,
    client: &mut Option<HttpClient>,
    job: &NpsJob,
    storage: &str,
) -> Result<String, JobError> {
    // Also covers completion from a previous session or the case where the
    // index was refreshed after this entry was selected.
    for device in ["ms0:", "ef0:"] {
        let path = download::iso_path(device, &job.title_id);
        if sysio::exists(&path) {
            return Ok(path);
        }
    }

    if !job.url.starts_with("http://") {
        return Err(JobError::Failed {
            heading: "Download failed",
            message: String::from("Only http:// NPS links are supported"),
            detail: job.name.clone(),
        });
    }

    let iso_dir = download::iso_dir(storage);
    if !sysio::mkdir_all(&iso_dir) {
        return Err(JobError::Failed {
            heading: "Download failed",
            message: String::from("Could not create ISO folder"),
            detail: iso_dir,
        });
    }
    let cache_dir = download::cache_dir(storage);
    if !sysio::mkdir_all(&cache_dir) {
        return Err(JobError::Failed {
            heading: "Download failed",
            message: String::from("Could not create cache folder"),
            detail: cache_dir,
        });
    }

    let part = download::pkg_part_path(storage, &job.title_id);
    let temp_iso = download::iso_temp_path(storage, &job.title_id);
    let final_iso = download::iso_path(storage, &job.title_id);

    let existing = if sysio::exists(&part) {
        sysio::file_size(&part).unwrap_or(0)
    } else {
        0
    };
    let plan = download::plan_resume(existing, job.size);
    if !matches!(plan, ResumePlan::Complete) {
        if client.is_none() {
            draw_progress(
                screen,
                &job.name,
                "Starting network...",
                0,
                0,
                "Loading PSP network modules",
                "",
            );
            screen.present();
            match HttpClient::new() {
                Ok(new_client) => *client = Some(new_client),
                Err(err) => {
                    return Err(JobError::Failed {
                        heading: "Network failed",
                        message: format!("{err}"),
                        detail: job.name.clone(),
                    });
                }
            }
        }
        if matches!(plan, ResumePlan::Restart) {
            let _ = sysio::remove(&part);
        }

        draw_progress(
            screen,
            &job.name,
            "Connecting...",
            0,
            job.size,
            "",
            "Circle Cancel",
        );
        screen.present();

        let name = job.name.clone();
        let mut last_draw: Option<i64> = None;
        let mut on_progress = |done: u64, total: u64| -> bool {
            let now = now_us();
            let should_draw = match last_draw {
                None => true,
                Some(previous) => done >= total || now.saturating_sub(previous) >= 100_000,
            };
            if !should_draw {
                return true;
            }
            last_draw = Some(now);
            draw_progress(
                screen,
                &name,
                "Downloading...",
                done,
                total,
                "",
                "Circle Cancel",
            );
            screen.present();
            !cancel_pressed()
        };
        let mut should_cancel = || cancel_pressed();

        let Some(http_client) = client.as_ref() else {
            return Err(JobError::Failed {
                heading: "Network failed",
                message: String::from("Network client was not initialized"),
                detail: job.name.clone(),
            });
        };
        match http_client.download_to_file(
            &job.url,
            &part,
            job.size,
            &mut on_progress,
            &mut should_cancel,
        ) {
            Ok(()) => {}
            Err(http::Error::Canceled) => return Err(JobError::Canceled),
            Err(err) => {
                return Err(JobError::Failed {
                    heading: "Download failed",
                    message: format!("{err}"),
                    detail: job.name.clone(),
                });
            }
        }
    }

    draw_progress(
        screen,
        &job.name,
        "Extracting ISO...",
        0,
        0,
        "",
        "Circle Cancel",
    );
    screen.present();

    let _ = sysio::remove(&temp_iso);
    let Some(pkg_file) = File::open(&part) else {
        return Err(JobError::Failed {
            heading: "Extraction failed",
            message: String::from("Could not open downloaded PKG"),
            detail: part,
        });
    };
    let Some(temp_file) = File::create(&temp_iso) else {
        return Err(JobError::Failed {
            heading: "Extraction failed",
            message: String::from("Could not create temporary ISO"),
            detail: temp_iso,
        });
    };

    let mut sink = ExtractSink {
        file: temp_file,
        screen,
        name: &job.name,
        written: 0,
        last_draw: now_us(),
        canceled: false,
    };
    let result = pkg::extract_eboot_iso(&pkg_file, &mut sink);
    let canceled = sink.canceled;
    drop(sink);
    drop(pkg_file);

    if canceled {
        let _ = sysio::remove(&temp_iso);
        return Err(JobError::Canceled);
    }
    if let Err(err) = result {
        let _ = sysio::remove(&temp_iso);
        // A complete but corrupt PKG cannot be repaired by resuming it.
        let _ = sysio::remove(&part);
        return Err(JobError::Failed {
            heading: "Extraction failed",
            message: format!("{err}"),
            detail: job.name.clone(),
        });
    }

    if sysio::exists(&final_iso) {
        let _ = sysio::remove(&temp_iso);
        return Ok(final_iso);
    }
    if !sysio::rename(&temp_iso, &final_iso) {
        let _ = sysio::remove(&temp_iso);
        return Err(JobError::Failed {
            heading: "Extraction failed",
            message: String::from("Could not save ISO image"),
            detail: final_iso,
        });
    }
    let _ = sysio::remove(&part);
    Ok(final_iso)
}

fn just_pressed(now: sys::CtrlButtons, prev: sys::CtrlButtons, button: sys::CtrlButtons) -> bool {
    now.contains(button) && !prev.contains(button)
}

struct NavRepeat {
    active: u32,
    started: i64,
    next_repeat: i64,
}

impl NavRepeat {
    fn new() -> Self {
        Self {
            active: 0,
            started: 0,
            next_repeat: 0,
        }
    }

    fn pressed(
        &mut self,
        now: sys::CtrlButtons,
        prev: sys::CtrlButtons,
        button: sys::CtrlButtons,
        time: i64,
    ) -> bool {
        let mask = button.bits();
        if !now.contains(button) {
            if self.active == mask {
                self.active = 0;
            }
            return false;
        }
        if !prev.contains(button) {
            self.active = mask;
            self.started = time;
            self.next_repeat = time + 400_000;
            return true;
        }
        if self.active == mask && time >= self.next_repeat {
            let interval = if time.saturating_sub(self.started) >= 2_000_000 {
                35_000
            } else {
                75_000
            };
            self.next_repeat = time + interval;
            return true;
        }
        false
    }
}

pub fn run() {
    unsafe {
        sys::sceCtrlSetSamplingCycle(0);
        sys::sceCtrlSetSamplingMode(sys::CtrlMode::Analog);
    }

    let screen = Screen::new();
    let mut library = load_library();
    let mut selected = 0usize;
    let mut scroll = 0usize;
    let mut prev = sys::CtrlButtons::empty();
    let mut state = State::List;
    let mut client: Option<HttpClient> = None;
    let mut redraw = true;
    let mut anim_frame: u32 = 0;
    let mut highlight_fp: i32 = 0;
    let mut nav_repeat = NavRepeat::new();

    loop {
        let now = read_buttons();
        let time = now_us();
        let mut changed = false;

        if !matches!(&state, State::List) {
            if just_pressed(now, prev, sys::CtrlButtons::CROSS)
                || just_pressed(now, prev, sys::CtrlButtons::CIRCLE)
                || just_pressed(now, prev, sys::CtrlButtons::TRIANGLE)
                || just_pressed(now, prev, sys::CtrlButtons::START)
            {
                state = State::List;
                changed = true;
            }
        } else {
            if nav_repeat.pressed(now, prev, sys::CtrlButtons::UP, time) && selected > 0 {
                selected -= 1;
                changed = true;
            }
            if nav_repeat.pressed(now, prev, sys::CtrlButtons::DOWN, time)
                && selected + 1 < library.games.len()
            {
                selected += 1;
                changed = true;
            }
            if nav_repeat.pressed(now, prev, sys::CtrlButtons::LEFT, time) {
                selected = selected.saturating_sub(VISIBLE_ROWS);
                changed = true;
            }
            if nav_repeat.pressed(now, prev, sys::CtrlButtons::RIGHT, time)
                && !library.games.is_empty()
            {
                let next = selected.saturating_add(VISIBLE_ROWS);
                selected = if next < library.games.len() {
                    next
                } else {
                    library.games.len() - 1
                };
                changed = true;
            }
            if just_pressed(now, prev, sys::CtrlButtons::TRIANGLE) {
                let previous_id = library
                    .games
                    .get(selected)
                    .and_then(|game| game.title_id)
                    .map(|id| String::from(library.text(id)));
                let previous_path = library
                    .games
                    .get(selected)
                    .map(|game| String::from(library.text(game.path)));
                library = load_library();
                if let Some(pos) = library.games.iter().position(|game| {
                    matches!(game.source, Source::Local)
                        && previous_path.as_deref() == Some(library.text(game.path))
                }) {
                    selected = pos;
                } else if let Some(id) = previous_id {
                    if let Some(pos) = library.games.iter().position(|game| {
                        game.title_id.map(|id| library.text(id)) == Some(id.as_str())
                    }) {
                        selected = pos;
                    }
                }
                if selected >= library.games.len() {
                    selected = library.games.len().saturating_sub(1);
                }
                changed = true;
            }
            if just_pressed(now, prev, sys::CtrlButtons::CROSS) {
                changed = true;
                let action = library
                    .games
                    .get(selected)
                    .copied()
                    .map(|game| match game.source {
                        Source::Local => ListAction::Local {
                            path: String::from(library.text(game.path)),
                            name: String::from(library.text(game.name)),
                            has_eboot_old: game.has_eboot_old,
                            title_id: game.title_id.map(|id| String::from(library.text(id))),
                        },
                        Source::Nps { url } => ListAction::Nps(NpsJob {
                            title_id: game
                                .title_id
                                .map(|id| String::from(library.text(id)))
                                .unwrap_or_default(),
                            url: String::from(library.text(url)),
                            name: String::from(library.text(game.name)),
                            size: game.size,
                        }),
                    });
                match action {
                    Some(ListAction::Local {
                        path,
                        name,
                        has_eboot_old,
                        title_id,
                    }) => {
                        draw_launching_local(&screen, &name, &path);
                        screen.present();
                        let code =
                            systemctrl::launch_iso(&path, has_eboot_old, title_id.as_deref());
                        state = State::LaunchFailed(code);
                    }
                    Some(ListAction::Nps(job)) => {
                        let storage = library.storage_device;
                        match download_and_repackage(&screen, &mut client, &job, storage) {
                            Ok(iso_path) => {
                                library = load_library();
                                if let Some(pos) = library.games.iter().position(|game| {
                                    matches!(game.source, Source::Local)
                                        && library.text(game.path) == iso_path
                                }) {
                                    selected = pos;
                                    if let Some(game) = library.games.get(selected) {
                                        draw_launching(&screen, &library, game);
                                        screen.present();
                                        let title_id = game.title_id.map(|id| library.text(id));
                                        let code = systemctrl::launch_iso(
                                            library.text(game.path),
                                            game.has_eboot_old,
                                            title_id,
                                        );
                                        state = State::LaunchFailed(code);
                                    }
                                } else {
                                    if selected >= library.games.len() {
                                        selected = library.games.len().saturating_sub(1);
                                    }
                                    state = State::List;
                                }
                            }
                            Err(JobError::Canceled) => {
                                state = State::List;
                            }
                            Err(JobError::Failed {
                                heading,
                                message,
                                detail,
                            }) => {
                                state = State::DownloadFailed {
                                    heading,
                                    message,
                                    detail,
                                };
                            }
                        }
                    }
                    None => {}
                }
            }
            adjust_scroll(&mut scroll, selected, library.games.len());
        }

        let list_animating = matches!(&state, State::List);
        if list_animating {
            let target_fp = (selected.saturating_sub(scroll) as i32) * 16;
            let diff = target_fp - highlight_fp;
            if diff > 32 || diff < -32 {
                highlight_fp = target_fp;
            } else if diff > 0 {
                highlight_fp = (highlight_fp + 4).min(target_fp);
            } else if diff < 0 {
                highlight_fp = (highlight_fp - 4).max(target_fp);
            }
        }

        if changed {
            redraw = true;
        }
        if redraw || list_animating {
            match &state {
                State::List => draw_list(
                    &screen,
                    &library,
                    selected,
                    scroll,
                    highlight_fp,
                    anim_frame,
                ),
                State::LaunchFailed(code) => {
                    draw_failure(&screen, &library, library.games.get(selected), *code)
                }
                State::DownloadFailed {
                    heading,
                    message,
                    detail,
                } => draw_problem(&screen, heading, message, detail),
            }
            screen.present();
            redraw = false;
        } else {
            screen.wait_vblank();
        }
        if list_animating {
            anim_frame = anim_frame.wrapping_add(1);
        }
        prev = now;
    }
}
