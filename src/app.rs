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

const HEADER_H: usize = 22;
const LIST_Y: usize = 24;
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

fn present() {
    unsafe { sys::sceDisplayWaitVblankStart() };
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

fn draw_list(screen: &Screen, library: &Library, selected: usize, scroll: usize) {
    screen.clear(ui::COLOR_BG);

    screen.fill_rect(0, 0, ui::WIDTH, HEADER_H, ui::COLOR_HEADER);
    screen.text(8, 2, "pkgp", ui::COLOR_ACCENT, ui::COLOR_HEADER);
    let count = if library.index_error.is_some() {
        format!("{} ISO  NPS error", library.local_count)
    } else if library.nps_count > 0 {
        format!("{} ISO  {} NPS", library.local_count, library.nps_count)
    } else {
        format!("{} ISO", library.local_count)
    };
    let count_x = ui::WIDTH
        .saturating_sub(8)
        .saturating_sub(screen.text_width(&count));
    screen.text(count_x, 2, &count, ui::COLOR_TEXT, ui::COLOR_HEADER);

    if library.games.is_empty() {
        if let Some(err) = &library.index_error {
            screen.text(
                8,
                LIST_Y + 14,
                "NPS index error",
                ui::COLOR_WARN,
                ui::COLOR_BG,
            );
            draw_truncated(
                screen,
                8,
                LIST_Y + 34,
                err,
                ui::WIDTH - 16,
                ui::COLOR_TEXT,
                ui::COLOR_BG,
            );
            screen.text(
                8,
                LIST_Y + 54,
                "Fix PSP_GAMES.tsv in PSP/GAME/pkgp",
                ui::COLOR_DIM,
                ui::COLOR_BG,
            );
        } else {
            screen.text(
                8,
                LIST_Y + 14,
                "No ISOs or PSP_GAMES.tsv found",
                ui::COLOR_WARN,
                ui::COLOR_BG,
            );
            screen.text(
                8,
                LIST_Y + 34,
                "ISO folder: ms0:/ISO or ef0:/ISO",
                ui::COLOR_DIM,
                ui::COLOR_BG,
            );
            screen.text(
                8,
                LIST_Y + 54,
                "Index: ms0:/PSP/GAME/pkgp/PSP_GAMES.tsv",
                ui::COLOR_DIM,
                ui::COLOR_BG,
            );
        }
    } else {
        let end = (scroll + VISIBLE_ROWS).min(library.games.len());
        for (row, index) in (scroll..end).enumerate() {
            let game = &library.games[index];
            let y = LIST_Y + row * LINE_H;
            let is_selected = index == selected;
            let row_bg = if is_selected {
                ui::COLOR_SELECTED_BG
            } else {
                ui::COLOR_BG
            };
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
            if is_selected {
                screen.fill_rect(
                    0,
                    y.saturating_sub(1),
                    ui::WIDTH,
                    LINE_H,
                    ui::COLOR_SELECTED_BG,
                );
            }

            let region_fg = if is_selected {
                ui::COLOR_SELECTED_TEXT
            } else if game.region == Region::Unknown {
                ui::COLOR_DIM
            } else {
                ui::COLOR_ACCENT
            };
            screen.text(8, y, game.region.code(), region_fg, row_bg);

            let title_x = 40;
            let size = human_size(game.size);
            let size_x = ui::WIDTH
                .saturating_sub(8)
                .saturating_sub(screen.text_width(&size));
            let title_width = size_x.saturating_sub(6).saturating_sub(title_x);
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
    }

    screen.fill_rect(
        0,
        FOOTER_Y,
        ui::WIDTH,
        ui::HEIGHT - FOOTER_Y,
        ui::COLOR_FOOTER,
    );
    let mut controls = "X Launch  D-Pad  L/R  TRI Rescan  HOME";
    if let Some(game) = library.games.get(selected) {
        let mut detail = String::new();
        if let Some(title_id) = game.title_id {
            detail.push_str(library.text(title_id));
            detail.push_str("  ");
        }
        match game.source {
            Source::Local => detail.push_str(library.text(game.file_name)),
            Source::Nps { .. } => {
                detail.push_str("NPS download (not installed)");
                controls = "X Download  D-Pad  L/R  TRI Rescan  HOME";
            }
        }
        draw_truncated(
            screen,
            8,
            227,
            &detail,
            ui::WIDTH - 16,
            ui::COLOR_TEXT,
            ui::COLOR_FOOTER,
        );
    } else {
        screen.text(8, 227, "No game selected", ui::COLOR_DIM, ui::COLOR_FOOTER);
    }
    draw_truncated(
        screen,
        8,
        245,
        controls,
        ui::WIDTH - 16,
        ui::COLOR_DIM,
        ui::COLOR_FOOTER,
    );
}

fn draw_launching(screen: &Screen, library: &Library, game: &Game) {
    screen.clear(ui::COLOR_BG);
    screen.fill_rect(0, 0, ui::WIDTH, HEADER_H, ui::COLOR_HEADER);
    screen.text(8, 2, "pkgp", ui::COLOR_ACCENT, ui::COLOR_HEADER);
    screen.text(8, 92, "Launching...", ui::COLOR_ACCENT, ui::COLOR_BG);
    draw_truncated(
        screen,
        8,
        118,
        library.text(game.name),
        ui::WIDTH - 16,
        ui::COLOR_TEXT,
        ui::COLOR_BG,
    );
    draw_truncated(
        screen,
        8,
        142,
        library.text(game.path),
        ui::WIDTH - 16,
        ui::COLOR_DIM,
        ui::COLOR_BG,
    );
}

fn draw_launching_local(screen: &Screen, name: &str, path: &str) {
    screen.clear(ui::COLOR_BG);
    screen.fill_rect(0, 0, ui::WIDTH, HEADER_H, ui::COLOR_HEADER);
    screen.text(8, 2, "pkgp", ui::COLOR_ACCENT, ui::COLOR_HEADER);
    screen.text(8, 92, "Launching...", ui::COLOR_ACCENT, ui::COLOR_BG);
    draw_truncated(
        screen,
        8,
        118,
        name,
        ui::WIDTH - 16,
        ui::COLOR_TEXT,
        ui::COLOR_BG,
    );
    draw_truncated(
        screen,
        8,
        142,
        path,
        ui::WIDTH - 16,
        ui::COLOR_DIM,
        ui::COLOR_BG,
    );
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
    screen.clear(ui::COLOR_BG);
    screen.fill_rect(0, 0, ui::WIDTH, HEADER_H, ui::COLOR_HEADER);
    screen.text(8, 2, "pkgp", ui::COLOR_ACCENT, ui::COLOR_HEADER);
    screen.text(8, 44, phase, ui::COLOR_ACCENT, ui::COLOR_BG);
    draw_truncated(
        screen,
        8,
        66,
        name,
        ui::WIDTH - 16,
        ui::COLOR_TEXT,
        ui::COLOR_BG,
    );

    if let Some(pct) = download::percent(done, total) {
        let sizes = format!("{} / {}", human_size(done), human_size(total));
        screen.text(8, 104, &sizes, ui::COLOR_TEXT, ui::COLOR_BG);
        let pct_text = format!("{pct}%");
        let pct_x = ui::WIDTH
            .saturating_sub(8)
            .saturating_sub(screen.text_width(&pct_text));
        screen.text(pct_x, 104, &pct_text, ui::COLOR_ACCENT, ui::COLOR_BG);

        let bar_x = 8;
        let bar_w = ui::WIDTH - 16;
        screen.fill_rect(bar_x, 128, bar_w, 10, ui::COLOR_FOOTER);
        let fill = bar_w * pct as usize / 100;
        if fill > 0 {
            screen.fill_rect(bar_x, 128, fill, 10, ui::COLOR_ACCENT);
        }
    } else if done > 0 {
        let written = format!("{} written", human_size(done));
        screen.text(8, 104, &written, ui::COLOR_TEXT, ui::COLOR_BG);
    } else if !extra.is_empty() {
        draw_truncated(
            screen,
            8,
            104,
            extra,
            ui::WIDTH - 16,
            ui::COLOR_TEXT,
            ui::COLOR_BG,
        );
    }

    if !hint.is_empty() {
        screen.fill_rect(
            0,
            FOOTER_Y,
            ui::WIDTH,
            ui::HEIGHT - FOOTER_Y,
            ui::COLOR_FOOTER,
        );
        screen.text(8, 242, hint, ui::COLOR_DIM, ui::COLOR_FOOTER);
    }
}

fn draw_problem(screen: &Screen, heading: &str, message: &str, detail: &str) {
    screen.clear(ui::COLOR_ERROR_BG);
    screen.fill_rect(0, 0, ui::WIDTH, HEADER_H, ui::COLOR_HEADER);
    screen.text(8, 2, "pkgp", ui::COLOR_ACCENT, ui::COLOR_HEADER);
    screen.text(8, 76, heading, ui::COLOR_WARN, ui::COLOR_ERROR_BG);
    draw_truncated(
        screen,
        8,
        104,
        message,
        ui::WIDTH - 16,
        ui::COLOR_TEXT,
        ui::COLOR_ERROR_BG,
    );
    draw_truncated(
        screen,
        8,
        128,
        detail,
        ui::WIDTH - 16,
        ui::COLOR_DIM,
        ui::COLOR_ERROR_BG,
    );
    screen.text(
        8,
        196,
        "Press X or Circle to return to the list.",
        ui::COLOR_DIM,
        ui::COLOR_ERROR_BG,
    );
}

fn draw_failure(screen: &Screen, library: &Library, game: Option<&Game>, code: i32) {
    screen.clear(ui::COLOR_ERROR_BG);
    screen.fill_rect(0, 0, ui::WIDTH, HEADER_H, ui::COLOR_HEADER);
    screen.text(8, 2, "pkgp", ui::COLOR_ACCENT, ui::COLOR_HEADER);
    screen.text(8, 72, "Launch failed", ui::COLOR_WARN, ui::COLOR_ERROR_BG);
    let message = format!("Error code 0x{:08X}", code as u32);
    screen.text(8, 98, &message, ui::COLOR_TEXT, ui::COLOR_ERROR_BG);
    if let Some(game) = game {
        draw_truncated(
            screen,
            8,
            124,
            library.text(game.name),
            ui::WIDTH - 16,
            ui::COLOR_TEXT,
            ui::COLOR_ERROR_BG,
        );
        draw_truncated(
            screen,
            8,
            148,
            library.text(game.path),
            ui::WIDTH - 16,
            ui::COLOR_DIM,
            ui::COLOR_ERROR_BG,
        );
    }
    screen.text(
        8,
        196,
        "Check that ARK-4 is running (SystemCtrlForUser).",
        ui::COLOR_DIM,
        ui::COLOR_ERROR_BG,
    );
    screen.text(
        8,
        220,
        "Press X to return to the list.",
        ui::COLOR_DIM,
        ui::COLOR_ERROR_BG,
    );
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
            present();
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
            present();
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
        present();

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
            present();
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
    present();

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

    loop {
        let now = read_buttons();

        if !matches!(&state, State::List) {
            if just_pressed(now, prev, sys::CtrlButtons::CROSS)
                || just_pressed(now, prev, sys::CtrlButtons::CIRCLE)
                || just_pressed(now, prev, sys::CtrlButtons::TRIANGLE)
                || just_pressed(now, prev, sys::CtrlButtons::START)
            {
                state = State::List;
            }
        } else {
            if just_pressed(now, prev, sys::CtrlButtons::UP) && selected > 0 {
                selected -= 1;
            }
            if just_pressed(now, prev, sys::CtrlButtons::DOWN) && selected + 1 < library.games.len()
            {
                selected += 1;
            }
            if just_pressed(now, prev, sys::CtrlButtons::LEFT) {
                selected = selected.saturating_sub(VISIBLE_ROWS);
            }
            if just_pressed(now, prev, sys::CtrlButtons::RIGHT) && !library.games.is_empty() {
                let next = selected.saturating_add(VISIBLE_ROWS);
                selected = if next < library.games.len() {
                    next
                } else {
                    library.games.len() - 1
                };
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
            }
            if just_pressed(now, prev, sys::CtrlButtons::CROSS) {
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
                        present();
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
                                        present();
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

        match &state {
            State::List => draw_list(&screen, &library, selected, scroll),
            State::LaunchFailed(code) => {
                draw_failure(&screen, &library, library.games.get(selected), *code)
            }
            State::DownloadFailed {
                heading,
                message,
                detail,
            } => draw_problem(&screen, heading, message, detail),
        }
        present();
        prev = now;
    }
}
