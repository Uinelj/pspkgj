//! The launcher's state machine and screen drawing.

use alloc::borrow::Cow;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::cell::UnsafeCell;
use core::ffi::c_void;
use core::ptr;
use core::sync::atomic::{AtomicBool, AtomicI32, Ordering};

use psp::sys;

use pkgp::download::{self, ResumePlan};
use pkgp::gameinfo::{self, GameInfo};
use pkgp::nps;
use pkgp::png::Thumb;
use pkgp::region::Region;

use crate::http::{self, HttpClient};
use crate::icons::{self, IconRequest, IconStore};
use crate::osk::{self, OskOutcome};
use crate::sysio::{self, File};
use crate::systemctrl;
use crate::ui::{self, Screen};
use crate::worker::{ExtractWorker, Outcome};

/// Image formats listed by ARK-4's launcher.
const IMAGE_EXTENSIONS: [&str; 6] = ["iso", "img", "cso", "zso", "jso", "dax"];

/// How deep below an `ISO` folder directories are searched.
const MAX_SCAN_DEPTH: usize = 4;

/// Refuse to load absurdly large NPS indexes into memory.
const MAX_INDEX_SIZE: u64 = 4 * 1024 * 1024;

const HEADER_H: usize = 18;
const BAR_Y: usize = 18;
const BAR_H: usize = 11;
const LIST_PANEL_Y: usize = 29;
const LIST_PANEL_H: usize = 207;
const LIST_Y: usize = 31;
const LINE_H: usize = 12;
const VISIBLE_ROWS: usize = 17;
const FOOTER_Y: usize = 236;
const MAX_QUEUE: usize = 32;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Page {
    Library,
    Search,
    Queue,
}

enum State {
    Normal,
    LaunchFailed(i32),
    TaskError(u32),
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

#[derive(Clone, Copy, PartialEq, Eq)]
enum InstallKind {
    Iso,
    Pbp,
}

#[derive(Clone, Copy)]
struct Game {
    path: TextRef,
    name: TextRef,
    title_id: Option<TextRef>,
    region: Region,
    has_eboot_old: bool,
    size: u64,
    source: Source,
    install_path: TextRef,
    install_kind: Option<InstallKind>,
}

/// All game names, paths and URLs are kept in one arena. The PSP global
/// allocator creates a kernel object per allocation, so storing a real NPS
/// catalog with one `String` per field would exhaust the object limit.
struct Library {
    arena: Vec<u8>,
    games: Vec<Game>,
    installed_count: usize,
    nps_count: usize,
    storage_device: &'static str,
    index_error: Option<String>,
    catalog_error: Option<String>,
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
            installed_count: 0,
            nps_count: 0,
            storage_device: "ms0:",
            index_error: None,
            catalog_error: None,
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

#[derive(Clone, Copy, PartialEq, Eq)]
enum SortOrder {
    NameAsc,
    NameDesc,
    SizeAsc,
    SizeDesc,
    Region,
    TitleId,
}

impl SortOrder {
    fn next(self) -> Self {
        match self {
            SortOrder::NameAsc => SortOrder::NameDesc,
            SortOrder::NameDesc => SortOrder::SizeAsc,
            SortOrder::SizeAsc => SortOrder::SizeDesc,
            SortOrder::SizeDesc => SortOrder::Region,
            SortOrder::Region => SortOrder::TitleId,
            SortOrder::TitleId => SortOrder::NameAsc,
        }
    }

    fn label(self) -> &'static str {
        match self {
            SortOrder::NameAsc => "Name A-Z",
            SortOrder::NameDesc => "Name Z-A",
            SortOrder::SizeAsc => "Size small",
            SortOrder::SizeDesc => "Size large",
            SortOrder::Region => "Region",
            SortOrder::TitleId => "Title ID",
        }
    }
}

const REGION_FILTERS: [Option<Region>; 6] = [
    None,
    Some(Region::Usa),
    Some(Region::Europe),
    Some(Region::Japan),
    Some(Region::Asia),
    Some(Region::International),
];

fn region_filter_label(filter: Option<Region>) -> &'static str {
    match filter {
        None => "ALL",
        Some(region) => region.code(),
    }
}

fn next_region_filter(current: Option<Region>) -> Option<Region> {
    let mut index = 0usize;
    for (i, candidate) in REGION_FILTERS.iter().enumerate() {
        if *candidate == current {
            index = i;
            break;
        }
    }
    REGION_FILTERS[(index + 1) % REGION_FILTERS.len()]
}

fn contains_ignore_ascii_case(haystack: &str, needle: &str) -> bool {
    let needle = needle.as_bytes();
    if needle.is_empty() {
        return true;
    }
    let haystack = haystack.as_bytes();
    if needle.len() > haystack.len() {
        return false;
    }
    haystack.windows(needle.len()).any(|window| {
        window
            .iter()
            .zip(needle.iter())
            .all(|(a, b)| a.eq_ignore_ascii_case(b))
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum QueueStatus {
    Queued,
    Connecting,
    Downloading,
    Ready,
    Extracting,
    Done,
    Failed,
}

struct QueueItem {
    id: u32,
    title_id: String,
    name: String,
    url: String,
    size: u64,
    status: QueueStatus,
    done: u64,
    total: u64,
    speed_bps: u64,
    eta_secs: u64,
    error: Option<String>,
}

impl QueueItem {
    fn status_label(&self) -> &'static str {
        match self.status {
            QueueStatus::Queued => "Queued",
            QueueStatus::Connecting => "Wi-Fi",
            QueueStatus::Downloading => "Download",
            QueueStatus::Ready => "Ready",
            QueueStatus::Extracting => "Extract",
            QueueStatus::Done => "Done",
            QueueStatus::Failed => "Failed",
        }
    }
}

struct QueueShared {
    items: Vec<QueueItem>,
    icons: IconStore,
    running: bool,
    next_id: u32,
    done_generation: u32,
    failure_generation: u32,
    last_failed_id: u32,
    persist_dirty: bool,
    storage_device: &'static str,
}

impl QueueShared {
    const fn new() -> Self {
        Self {
            items: Vec::new(),
            icons: IconStore::new(),
            running: false,
            next_id: 1,
            done_generation: 0,
            failure_generation: 0,
            last_failed_id: 0,
            persist_dirty: false,
            storage_device: "ms0:",
        }
    }
}

struct SharedQueue(UnsafeCell<QueueShared>);
unsafe impl Sync for SharedQueue {}

static QUEUE_STATE: SharedQueue = SharedQueue(UnsafeCell::new(QueueShared::new()));
static QUEUE_SEMA: AtomicI32 = AtomicI32::new(-1);
static QUEUE_SPIN: AtomicBool = AtomicBool::new(false);
static QUEUE_CANCEL: AtomicBool = AtomicBool::new(false);

fn init_queue_sync() -> bool {
    let queue_id =
        unsafe { sys::sceKernelCreateSema(b"pkgp_queue\0".as_ptr(), 0, 1, 1, ptr::null_mut()) };
    if queue_id.0 >= 0 {
        QUEUE_SEMA.store(queue_id.0, Ordering::Release);
    }
    queue_id.0 >= 0
}

fn lock_queue_raw() {
    let id = QUEUE_SEMA.load(Ordering::Acquire);
    if id >= 0 {
        unsafe {
            sys::sceKernelWaitSema(sys::SceUid(id), 1, ptr::null_mut());
        }
    } else {
        while QUEUE_SPIN
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            unsafe {
                sys::sceKernelDelayThread(100);
            }
        }
    }
}

fn unlock_queue_raw() {
    let id = QUEUE_SEMA.load(Ordering::Acquire);
    if id >= 0 {
        unsafe {
            sys::sceKernelSignalSema(sys::SceUid(id), 1);
        }
    } else {
        QUEUE_SPIN.store(false, Ordering::Release);
    }
}

struct QueueLock;

impl QueueLock {
    fn acquire() -> Self {
        lock_queue_raw();
        Self
    }

    fn get(&self) -> &mut QueueShared {
        unsafe { &mut *QUEUE_STATE.0.get() }
    }
}

impl Drop for QueueLock {
    fn drop(&mut self) {
        unlock_queue_raw();
    }
}

fn with_queue<R>(f: impl FnOnce(&mut QueueShared) -> R) -> R {
    let queue = QueueLock::acquire();
    f(queue.get())
}

fn find_item_index(queue: &QueueShared, id: u32) -> Option<usize> {
    queue.items.iter().position(|item| item.id == id)
}

fn push_escaped(out: &mut String, text: &str) {
    for ch in text.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            _ => out.push(ch),
        }
    }
}

fn unescape_field(text: &str) -> String {
    let mut out = String::new();
    let mut chars = text.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            match chars.next() {
                Some('t') => out.push('\t'),
                Some('n') => out.push('\n'),
                Some('r') => out.push('\r'),
                Some('\\') => out.push('\\'),
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
                None => out.push('\\'),
            }
        } else {
            out.push(ch);
        }
    }
    out
}

fn mark_queue_dirty(queue: &mut QueueShared) {
    queue.persist_dirty = true;
}

/// Writes the queue atomically to `cache/queue.tsv`. Active transfers are
/// stored as queued so a crash or reboot cleanly resumes them next launch.
fn save_queue_file(items: &[QueueItem], storage: &str) {
    let dir = download::cache_dir(storage);
    if !sysio::mkdir_all(&dir) {
        return;
    }
    let path = download::queue_part_path(storage);
    let Some(mut file) = File::create(&path) else {
        return;
    };
    let mut data = String::from("PKGPQ1\n");
    for item in items {
        let status = match item.status {
            QueueStatus::Done => 'D',
            QueueStatus::Failed => 'F',
            QueueStatus::Ready => 'R',
            _ => 'Q',
        };
        data.push(status);
        data.push('\t');
        push_escaped(&mut data, &item.title_id);
        data.push('\t');
        push_escaped(&mut data, &item.name);
        data.push('\t');
        push_escaped(&mut data, &item.url);
        data.push('\t');
        data.push_str(&format!("{}\t{}\t{}\t", item.size, item.done, item.total));
        if let Some(error) = &item.error {
            push_escaped(&mut data, error);
        }
        data.push('\n');
    }
    if !file.write_all(data.as_bytes()) {
        return;
    }
    drop(file);
    let final_path = download::queue_path(storage);
    let _ = sysio::remove(&final_path);
    let _ = sysio::rename(&path, &final_path);
}

fn flush_queue_save() {
    with_queue(|q| {
        if q.persist_dirty {
            save_queue_file(&q.items, q.storage_device);
            q.persist_dirty = false;
        }
    });
}

/// Restores the queue saved by the previous session. Returns
/// `(restored_items, pending_items)`.
fn restore_queue_from_disk(storage: &'static str) -> (usize, usize) {
    let path = download::queue_path(storage);
    if !sysio::exists(&path) {
        return (0, 0);
    }
    let Some(mut file) = File::open(&path) else {
        return (0, 0);
    };
    let mut bytes = Vec::new();
    if !file.read_to_end(&mut bytes) {
        return (0, 0);
    }
    let text = core::str::from_utf8(&bytes).unwrap_or("");
    if !text.lines().next().map_or(false, |line| line == "PKGPQ1") {
        return (0, 0);
    }
    let mut restored = 0usize;
    let mut pending = 0usize;
    with_queue(|q| {
        q.storage_device = storage;
        q.items.clear();
        q.next_id = 1;
        for line in text.lines().skip(1) {
            if q.items.len() >= MAX_QUEUE {
                break;
            }
            let mut fields = line.splitn(8, '\t');
            let Some(status_field) = fields.next() else {
                continue;
            };
            let (Some(title_raw), Some(name_raw), Some(url_raw)) =
                (fields.next(), fields.next(), fields.next())
            else {
                continue;
            };
            let (Some(size_raw), Some(done_raw), Some(total_raw)) =
                (fields.next(), fields.next(), fields.next())
            else {
                continue;
            };
            let error_raw = fields.next().unwrap_or("");
            let title_id = unescape_field(title_raw);
            if title_id.is_empty() || q.items.iter().any(|item| item.title_id == title_id) {
                continue;
            }
            let name = unescape_field(name_raw);
            let url = unescape_field(url_raw);
            let size = size_raw.parse::<u64>().unwrap_or(0);
            let done_saved = done_raw.parse::<u64>().unwrap_or(0);
            let total_saved = total_raw.parse::<u64>().unwrap_or(size);
            let status_char = status_field.chars().next().unwrap_or('Q');
            let mut status = match status_char {
                'D' => QueueStatus::Done,
                'F' => QueueStatus::Failed,
                'R' => QueueStatus::Ready,
                _ => QueueStatus::Queued,
            };
            let mut done = done_saved.min(size.max(done_saved));
            let mut total = if total_saved == 0 { size } else { total_saved };
            let mut error = if status == QueueStatus::Failed {
                let message = unescape_field(error_raw);
                Some(if message.is_empty() {
                    String::from("Unknown error")
                } else {
                    message
                })
            } else {
                None
            };
            if matches!(status, QueueStatus::Done | QueueStatus::Ready) {
                done = size;
                total = size;
                error = None;
            } else if status == QueueStatus::Queued {
                let part = download::pkg_part_path(storage, &title_id);
                let existing = if sysio::exists(&part) {
                    sysio::file_size(&part).unwrap_or(0)
                } else {
                    0
                };
                if size > 0 && existing >= size {
                    status = QueueStatus::Ready;
                    done = size;
                    total = size;
                } else {
                    done = existing;
                    total = size;
                }
            }
            let id = q.next_id;
            q.next_id = q.next_id.wrapping_add(1).max(1);
            q.items.push(QueueItem {
                id,
                title_id,
                name,
                url,
                size,
                status,
                done,
                total,
                speed_bps: 0,
                eta_secs: 0,
                error,
            });
            restored += 1;
            if matches!(status, QueueStatus::Queued | QueueStatus::Ready) {
                pending += 1;
            }
        }
        q.persist_dirty = false;
        q.running = false;
    });
    (restored, pending)
}

fn queue_need_for_items(
    items: &[QueueItem],
    storage: &str,
    extra: Option<(&str, u64)>,
    include_failed: bool,
) -> u64 {
    let mut need = 0u64;
    for item in items {
        if item.status == QueueStatus::Done
            || (!include_failed && item.status == QueueStatus::Failed)
        {
            continue;
        }
        let part = download::pkg_part_path(storage, &item.title_id);
        let existing = if sysio::exists(&part) {
            sysio::file_size(&part).unwrap_or(0)
        } else {
            0
        };
        let remaining = item.size.saturating_sub(existing);
        // Reserve space for the eventual ISO workspace as well as the
        // remaining PKG bytes; ISO size is only known after extraction.
        need = need.saturating_add(remaining).saturating_add(item.size);
    }
    if let Some((title_id, size)) = extra {
        let part = download::pkg_part_path(storage, title_id);
        let existing = if sysio::exists(&part) {
            sysio::file_size(&part).unwrap_or(0)
        } else {
            0
        };
        need = need
            .saturating_add(size.saturating_sub(existing))
            .saturating_add(size);
    }
    need
}

fn queue_remaining_need(storage: &str, extra: Option<(&str, u64)>) -> u64 {
    with_queue(|q| queue_need_for_items(&q.items, storage, extra, false))
}

/// Returns `Some((needed, free))` when the current queue (plus an optional new
/// item) would not fit on the storage device.
fn space_preflight(storage: &str, extra: Option<(&str, u64)>) -> Option<(u64, u64)> {
    let free = sysio::free_space(storage)?;
    let need = queue_remaining_need(storage, extra);
    (need > free).then_some((need, free))
}

fn spawn_queue_manager() -> bool {
    let id = unsafe {
        sys::sceKernelCreateThread(
            b"pkgp_queue\0".as_ptr(),
            queue_manager_entry,
            32,
            0x20000,
            sys::ThreadAttributes::USER | sys::ThreadAttributes::VFPU,
            ptr::null_mut(),
        )
    };
    if id.0 < 0 {
        return false;
    }
    let started = unsafe { sys::sceKernelStartThread(id, 0, ptr::null_mut()) };
    if started < 0 {
        unsafe {
            sys::sceKernelDeleteThread(id);
        }
        return false;
    }
    true
}

#[derive(Clone, PartialEq, Eq)]
enum QueueStart {
    Started,
    Running,
    Empty,
    NoSpace { need: u64, free: u64 },
    NoNetwork(String),
    Failed,
}

fn start_queue_if_idle(screen: &Screen, storage: &'static str, retry_failed: bool) -> QueueStart {
    let (running, has_work, need, free, needs_network) = with_queue(|q| {
        q.storage_device = storage;
        let has_work = q.items.iter().any(|item| {
            matches!(item.status, QueueStatus::Queued | QueueStatus::Ready)
                || (retry_failed && item.status == QueueStatus::Failed)
        });
        let needs_network = q.items.iter().any(|item| match item.status {
            QueueStatus::Queued => true,
            QueueStatus::Failed if retry_failed => !item.error.as_deref().is_some_and(|error| {
                error.starts_with("Extraction:") || error.starts_with("Launch:")
            }),
            _ => false,
        });
        let need = if !q.running && has_work {
            queue_need_for_items(&q.items, storage, None, retry_failed)
        } else {
            0
        };
        (
            q.running,
            has_work,
            need,
            sysio::free_space(storage),
            needs_network,
        )
    });
    if running {
        return QueueStart::Running;
    }
    if !has_work {
        return QueueStart::Empty;
    }
    if let Some(free) = free {
        if need > free {
            return QueueStart::NoSpace { need, free };
        }
    }
    // Prompt for Wi-Fi in-app and connect through APCTL before starting
    // background work, using the console's saved infrastructure profile.
    if needs_network {
        match prompt_wifi_connection(screen) {
            Ok(true) => {}
            Ok(false) => return QueueStart::NoNetwork(String::from("Wi-Fi connection canceled")),
            Err(message) => return QueueStart::NoNetwork(message),
        }
    }

    let result = with_queue(|q| {
        q.storage_device = storage;
        if q.running {
            return QueueStart::Running;
        }
        if retry_failed {
            let mut changed = false;
            for item in q.items.iter_mut() {
                if item.status == QueueStatus::Failed {
                    item.status = QueueStatus::Queued;
                    item.error = None;
                    item.done = 0;
                    item.total = item.size;
                    item.speed_bps = 0;
                    item.eta_secs = 0;
                    changed = true;
                }
            }
            if changed {
                mark_queue_dirty(q);
            }
        }
        q.running = true;
        QueueStart::Started
    });
    if matches!(result, QueueStart::Started) && !spawn_queue_manager() {
        with_queue(|q| q.running = false);
        return QueueStart::Failed;
    }
    result
}

fn push_queue_item(mut item: QueueItem, storage: &'static str) -> bool {
    let (added, should_start) = with_queue(|q| {
        if q.items.len() >= MAX_QUEUE {
            return (false, false);
        }
        q.storage_device = storage;
        item.id = q.next_id;
        q.next_id = q.next_id.wrapping_add(1).max(1);
        q.items.push(item);
        mark_queue_dirty(q);
        let start = if q.running {
            false
        } else {
            q.running = true;
            true
        };
        (true, start)
    });
    if should_start && !spawn_queue_manager() {
        with_queue(|q| q.running = false);
    }
    added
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
        let name = library.intern(name);
        let title_id = info.title_id.as_deref().map(|id| library.intern(id));
        let has_eboot_old = info.has_eboot_old;
        library.games.push(Game {
            path,
            name,
            title_id,
            region,
            has_eboot_old,
            size: entry.size,
            source: Source::Local,
            install_path: path,
            install_kind: Some(InstallKind::Iso),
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

fn canonical_title_eq(a: &str, b: &str) -> bool {
    let mut ai = a
        .bytes()
        .filter(|&byte| byte != b'-')
        .map(|byte| byte.to_ascii_uppercase());
    let mut bi = b
        .bytes()
        .filter(|&byte| byte != b'-')
        .map(|byte| byte.to_ascii_uppercase());
    loop {
        match (ai.next(), bi.next()) {
            (None, None) => return true,
            (Some(x), Some(y)) if x == y => {}
            _ => return false,
        }
    }
}

fn local_image_matches(path: &str, title_id: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    let stem = name.rsplit_once('.').map(|(stem, _)| stem).unwrap_or(name);
    canonical_title_eq(stem, title_id)
}

fn detect_storage_device() -> &'static str {
    for device in ["ms0:", "ef0:"] {
        let root = device.trim_end_matches(':');
        let app_eboot = format!("{root}:/PSP/GAME/pkgp/EBOOT.PBP");
        let psp_game = format!("{root}:/PSP/GAME");
        if sysio::exists(&app_eboot) || sysio::exists(&psp_game) {
            return device;
        }
    }
    for device in ["ms0:", "ef0:"] {
        if sysio::exists(&download::index_path(device)) || sysio::exists(&download::iso_dir(device))
        {
            return device;
        }
    }
    "ms0:"
}

fn catalog_exists_any() -> bool {
    ["ms0:", "ef0:"]
        .iter()
        .any(|device| sysio::file_size(&download::index_path(device)).is_some_and(|size| size > 0))
}

fn scan_installed_pbps(library: &mut Library) -> Vec<(TextRef, TextRef)> {
    let mut installed = Vec::new();
    for device in ["ms0:", "ef0:"] {
        let dir = format!("{}/PSP/GAME", device.trim_end_matches('/'));
        let Ok(entries) = sysio::read_dir(&dir) else {
            continue;
        };
        for entry in entries {
            if !entry.is_dir {
                continue;
            }
            let path = format!("{dir}/{}/EBOOT.PBP", entry.name);
            if !sysio::exists(&path) {
                continue;
            }
            let Some(file) = File::open(&path) else {
                continue;
            };
            let Some(info) = gameinfo::read_pbp(&file) else {
                continue;
            };
            let Some(title_id) = info.title_id.as_deref() else {
                continue;
            };
            let title_id = library.intern(title_id);
            let path = library.intern(&path);
            installed.push((title_id, path));
        }
    }
    installed
}

fn load_library() -> Library {
    let mut library = Library::new();
    for root in ["ms0:/ISO", "ef0:/ISO"] {
        scan_dir(&mut library, root, 0);
    }
    library.storage_device = detect_storage_device();

    let installed_pbps = scan_installed_pbps(&mut library);
    let mut consumed = Vec::new();
    consumed.resize(library.games.len(), false);
    let mut catalog_games = Vec::new();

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
                    if item.url.is_empty() || item.size == 0 {
                        continue;
                    }

                    let mut install_path = TextRef::EMPTY;
                    let mut install_kind = None;
                    let mut has_eboot_old = false;

                    for (index, game) in library.games.iter().enumerate() {
                        if consumed.get(index).copied().unwrap_or(false)
                            || !matches!(game.source, Source::Local)
                        {
                            continue;
                        }
                        let game_id = game.title_id.map(|id| library.text(id)).unwrap_or("");
                        let matches_id =
                            !game_id.is_empty() && canonical_title_eq(game_id, item.title_id);
                        let matches_name =
                            local_image_matches(library.text(game.path), item.title_id);
                        if matches_id || matches_name {
                            consumed[index] = true;
                            install_path = game.path;
                            install_kind = Some(InstallKind::Iso);
                            has_eboot_old = game.has_eboot_old;
                            break;
                        }
                    }
                    if install_kind.is_none() {
                        for &(id, path) in &installed_pbps {
                            if canonical_title_eq(library.text(id), item.title_id) {
                                install_path = path;
                                install_kind = Some(InstallKind::Pbp);
                                break;
                            }
                        }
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
                    catalog_games.push(Game {
                        path: TextRef::EMPTY,
                        name,
                        title_id: Some(title_id),
                        region,
                        has_eboot_old,
                        size: item.size,
                        source: Source::Nps { url },
                        install_path,
                        install_kind,
                    });
                    if install_kind.is_none() {
                        library.nps_count += 1;
                    }
                }
            }
            Err(err) => library.index_error = Some(format!("PSP_GAMES.tsv: {err}")),
        }
        break;
    }

    let mut index = 0usize;
    library.games.retain(|_| {
        let keep = !consumed.get(index).copied().unwrap_or(false);
        index += 1;
        keep
    });
    library.games.extend(catalog_games);
    library.installed_count = library
        .games
        .iter()
        .filter(|game| game.install_kind.is_some())
        .count();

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

fn sort_library(library: &mut Library, order: SortOrder) {
    let arena = &library.arena;
    library.games.sort_unstable_by(|a, b| {
        let name_a = arena_text(arena, a.name);
        let name_b = arena_text(arena, b.name);
        let path_a = arena_text(arena, a.path);
        let path_b = arena_text(arena, b.path);
        let id_a = a.title_id.map(|id| arena_text(arena, id));
        let id_b = b.title_id.map(|id| arena_text(arena, id));
        let primary = match order {
            SortOrder::NameAsc => compare_names(name_a, name_b),
            SortOrder::NameDesc => compare_names(name_b, name_a),
            SortOrder::SizeAsc => a.size.cmp(&b.size),
            SortOrder::SizeDesc => b.size.cmp(&a.size),
            SortOrder::Region => a
                .region
                .code()
                .cmp(b.region.code())
                .then_with(|| compare_names(name_a, name_b)),
            SortOrder::TitleId => id_a.cmp(&id_b).then_with(|| compare_names(name_a, name_b)),
        };
        primary
            .then_with(|| path_a.cmp(path_b))
            .then_with(|| id_a.cmp(&id_b))
    });
}

fn build_view(library: &Library, query: &str, region_filter: Option<Region>) -> Vec<usize> {
    let mut view = Vec::new();
    for (index, game) in library.games.iter().enumerate() {
        if let Some(required) = region_filter {
            if game.region != required {
                continue;
            }
        }
        if !query.is_empty() {
            let name = library.text(game.name);
            let title_id = game.title_id.map(|id| library.text(id)).unwrap_or("");
            if !contains_ignore_ascii_case(name, query)
                && !contains_ignore_ascii_case(title_id, query)
            {
                continue;
            }
        }
        view.push(index);
    }
    view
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

fn human_size_compact(bytes: u64) -> String {
    const KB: u64 = 1024;
    const MB: u64 = KB * 1024;
    const GB: u64 = MB * 1024;
    if bytes >= GB {
        format!("{}.{}G", bytes / GB, (bytes % GB) * 10 / GB)
    } else if bytes >= MB {
        format!("{}.{}M", bytes / MB, (bytes % MB) * 10 / MB)
    } else if bytes >= KB {
        format!("{}.{}K", bytes / KB, (bytes % KB) * 10 / KB)
    } else {
        format!("{bytes}B")
    }
}

fn human_rate_compact(bps: u64) -> String {
    const KB: u64 = 1024;
    const MB: u64 = KB * 1024;
    const GB: u64 = MB * 1024;
    if bps >= GB {
        format!("{}.{}G/s", bps / GB, (bps % GB) * 10 / GB)
    } else if bps >= MB {
        format!("{}.{}M/s", bps / MB, (bps % MB) * 10 / MB)
    } else if bps >= KB {
        format!("{}.{}K/s", bps / KB, (bps % KB) * 10 / KB)
    } else {
        format!("{bps}B/s")
    }
}

fn human_rate(bps: u64) -> String {
    const KB: u64 = 1024;
    const MB: u64 = KB * 1024;
    const GB: u64 = MB * 1024;
    if bps >= GB {
        format!("{}.{} GB/s", bps / GB, (bps % GB) * 10 / GB)
    } else if bps >= MB {
        format!("{}.{} MB/s", bps / MB, (bps % MB) * 10 / MB)
    } else if bps >= KB {
        format!("{}.{} KB/s", bps / KB, (bps % KB) * 10 / KB)
    } else {
        format!("{bps} B/s")
    }
}

fn human_duration(secs: u64) -> String {
    if secs >= 3600 {
        format!("{}h{:02}m", secs / 3600, (secs % 3600) / 60)
    } else if secs >= 60 {
        format!("{}m{:02}s", secs / 60, secs % 60)
    } else {
        format!("{secs}s")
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

fn draw_logo(screen: &Screen, x: usize, y: usize) {
    screen.fill_rounded_rect_gradient(
        x,
        y,
        16,
        16,
        5,
        ui::rgb(74, 188, 255),
        ui::rgb(68, 108, 240),
    );
    let white = ui::COLOR_TEXT;
    screen.fill_rect(x + 6, y + 3, 4, 6, white);
    for i in 0..4 {
        screen.fill_rect(x + 4 + i, y + 8 + i, 2, 2, white);
        screen.fill_rect(x + 10 - i, y + 8 + i, 2, 2, white);
    }
}

fn draw_tab(screen: &Screen, x: usize, y: usize, label: &str, active: bool) -> usize {
    let width = screen.text_width(label);
    if active {
        screen.fill_rounded_rect_gradient(
            x.saturating_sub(4),
            1,
            width + 8,
            15,
            4,
            ui::rgb(58, 140, 240),
            ui::rgb(26, 78, 172),
        );
        screen.fill_rounded_rect_alpha(
            x.saturating_sub(2),
            2,
            width + 4,
            2,
            1,
            ui::rgb(255, 255, 255),
            38,
        );
        screen.text(x, y, label, ui::COLOR_TEXT, ui::COLOR_HEADER);
    } else {
        screen.text(x, y, label, ui::COLOR_DIM, ui::COLOR_HEADER);
    }
    x + width + 10
}

fn queue_status_summary(queue: &[QueueItem], running: bool) -> Option<(String, u32)> {
    if queue.is_empty() {
        return None;
    }
    if running && QUEUE_CANCEL.load(Ordering::Relaxed) {
        return Some((String::from("Cancelling..."), ui::COLOR_WARN));
    }
    if queue
        .iter()
        .any(|item| item.status == QueueStatus::Connecting)
    {
        return Some((String::from("Waiting Wi-Fi..."), ui::COLOR_WARN));
    }
    if let Some(download) = queue
        .iter()
        .find(|item| item.status == QueueStatus::Downloading)
    {
        let pct = if download.total > 0 {
            download.done.saturating_mul(100) / download.total
        } else {
            0
        };
        let mut text = if download.speed_bps > 0 {
            format!(
                "DL {}% {}",
                pct.min(100),
                human_rate_compact(download.speed_bps)
            )
        } else {
            format!("DL {}%", pct.min(100))
        };
        if let Some(extract) = queue
            .iter()
            .find(|item| item.status == QueueStatus::Extracting)
        {
            text.push_str(&format!(" EX {}", human_size_compact(extract.done)));
        }
        return Some((text, ui::COLOR_ACCENT));
    }
    if let Some(extract) = queue
        .iter()
        .find(|item| item.status == QueueStatus::Extracting)
    {
        return Some((
            format!("EX {}", human_size_compact(extract.done)),
            ui::rgb(190, 175, 255),
        ));
    }
    if running {
        return Some((String::from("Starting..."), ui::COLOR_ACCENT));
    }
    let done = queue
        .iter()
        .filter(|item| item.status == QueueStatus::Done)
        .count();
    let failed = queue
        .iter()
        .filter(|item| item.status == QueueStatus::Failed)
        .count();
    let pending = queue
        .iter()
        .filter(|item| matches!(item.status, QueueStatus::Queued | QueueStatus::Ready))
        .count();
    if pending > 0 {
        Some((format!("{} pending", pending), ui::COLOR_DIM))
    } else if failed > 0 {
        Some((format!("{} failed", failed), ui::COLOR_WARN))
    } else {
        Some((format!("{} done", done), ui::COLOR_LOCAL))
    }
}

fn draw_header(
    screen: &Screen,
    page: Page,
    library: &Library,
    queue: &[QueueItem],
    queue_running: bool,
    anim_frame: u32,
) {
    screen.fill_rect_alpha(0, 0, ui::WIDTH, HEADER_H, ui::rgb(3, 10, 24), 172);
    screen.fill_rect_alpha(0, HEADER_H - 1, ui::WIDTH, 1, ui::rgb(112, 178, 245), 95);

    draw_logo(screen, 8, 1);
    screen.text(28, 2, "pkgp", ui::COLOR_TEXT, ui::COLOR_HEADER);

    let mut tx = 58;
    tx = draw_tab(screen, tx, 2, "Library", page == Page::Library);
    tx = draw_tab(screen, tx, 2, "Search", page == Page::Search);
    let queue_label = if !queue.is_empty() {
        format!("Queue {}", queue.len())
    } else {
        String::from("Queue")
    };
    tx = draw_tab(screen, tx, 2, &queue_label, page == Page::Queue);
    let tabs_end = tx.saturating_sub(12);

    let count = if library.index_error.is_some() {
        format!("{} INSTALLED  NPS error", library.installed_count)
    } else if library.nps_count > 0 {
        format!(
            "{} INSTALLED  {} NPS",
            library.installed_count, library.nps_count
        )
    } else {
        format!("{} INSTALLED", library.installed_count)
    };
    let count_color = if library.index_error.is_some() {
        ui::COLOR_WARN
    } else {
        ui::COLOR_TEXT
    };
    let count_w = screen.text_width(&count);
    let count_pill_w = count_w + 18;
    let count_pill_x = ui::WIDTH.saturating_sub(8).saturating_sub(count_pill_w);
    let mut draw_counts = true;

    if let Some((status, status_color)) = queue_status_summary(queue, queue_running) {
        let full_w = screen.text_width(&status) + 14;
        let available_with_counts = count_pill_x.saturating_sub(tabs_end + 8);
        let (status_w, status_x) = if full_w <= available_with_counts {
            (full_w, count_pill_x.saturating_sub(6 + full_w))
        } else {
            draw_counts = false;
            let max_status = ui::WIDTH.saturating_sub(8 + tabs_end + 8);
            let status_w = full_w.min(max_status);
            (status_w, ui::WIDTH.saturating_sub(8 + status_w))
        };
        if status_w >= 24 {
            screen.fill_rounded_rect_alpha(status_x, 2, status_w, 14, 7, ui::rgb(20, 44, 80), 210);
            screen.fill_rounded_rect_alpha(
                status_x + 1,
                3,
                status_w - 2,
                12,
                6,
                ui::rgb(4, 12, 26),
                210,
            );
            let pulse = ui::pulse_color(status_color, ui::rgb(236, 248, 255), anim_frame);
            screen.fill_circle(status_x as i32 + 6, 9, 2, pulse);
            draw_truncated(
                screen,
                status_x + 11,
                2,
                &status,
                status_w.saturating_sub(14),
                status_color,
                ui::COLOR_HEADER,
            );
        }
    }

    if draw_counts {
        screen.fill_rounded_rect_alpha(
            count_pill_x,
            2,
            count_pill_w,
            14,
            7,
            ui::rgb(20, 44, 80),
            210,
        );
        screen.fill_rounded_rect_alpha(
            count_pill_x + 1,
            3,
            count_pill_w - 2,
            12,
            6,
            ui::rgb(4, 12, 26),
            210,
        );
        screen.fill_circle(
            count_pill_x as i32 + 7,
            9,
            2,
            if library.index_error.is_some() {
                ui::COLOR_WARN
            } else {
                ui::COLOR_ACCENT
            },
        );
        screen.text(count_pill_x + 12, 2, &count, count_color, ui::COLOR_HEADER);
    }
}

fn draw_filter_chip(
    screen: &Screen,
    x: usize,
    y: usize,
    label: &str,
    value: &str,
    value_color: u32,
) -> usize {
    let label_w = screen.text_width(label);
    let value_w = screen.text_width(value);
    let width = 9 + label_w + 3 + value_w + 5;
    screen.fill_rounded_rect_alpha(x, y, width, 10, 3, ui::rgb(16, 36, 68), 170);
    screen.fill_rect_alpha(x + 1, y + 2, width - 2, 1, ui::rgb(255, 255, 255), 12);
    screen.text(x + 5, y, label, ui::COLOR_DIM, ui::COLOR_BG);
    screen.text(x + 5 + label_w + 3, y, value, value_color, ui::COLOR_BG);
    x + width
}

fn draw_filter_bar(
    screen: &Screen,
    page: Page,
    storage: &str,
    query: &str,
    region_filter: Option<Region>,
    sort: SortOrder,
    visible_len: usize,
    queue: &[QueueItem],
) {
    screen.fill_rect_alpha(0, BAR_Y, ui::WIDTH, BAR_H, ui::rgb(3, 10, 24), 98);
    let y = BAR_Y;
    match page {
        Page::Queue => {
            let done = queue
                .iter()
                .filter(|item| item.status == QueueStatus::Done)
                .count();
            let failed = queue
                .iter()
                .filter(|item| item.status == QueueStatus::Failed)
                .count();
            let pending = queue
                .iter()
                .filter(|item| {
                    matches!(
                        item.status,
                        QueueStatus::Queued
                            | QueueStatus::Connecting
                            | QueueStatus::Ready
                            | QueueStatus::Downloading
                            | QueueStatus::Extracting
                    )
                })
                .count();
            let mut x = 10;
            let queue_count = format!("{}", queue.len());
            let done_count = format!("{done}");
            let failed_count = format!("{failed}");
            x = draw_filter_chip(screen, x, y, "Queue", &queue_count, ui::COLOR_ACCENT) + 5;
            x = draw_filter_chip(screen, x, y, "Done", &done_count, ui::COLOR_LOCAL) + 5;
            let _ = draw_filter_chip(screen, x, y, "Failed", &failed_count, ui::COLOR_WARN);
            let mut right = format!("{pending} pending");
            if let Some(free) = sysio::free_space(storage) {
                right.push_str(&format!("  Free {}", human_size_compact(free)));
            }
            let right_w = screen.text_width(&right);
            screen.text(
                ui::WIDTH.saturating_sub(12 + right_w),
                y,
                &right,
                if pending > 0 {
                    ui::COLOR_ACCENT
                } else {
                    ui::COLOR_DIM
                },
                ui::COLOR_BG,
            );
        }
        Page::Library | Page::Search => {
            let mut x = 10;
            x = draw_filter_chip(
                screen,
                x,
                y,
                "Region",
                region_filter_label(region_filter),
                ui::COLOR_ACCENT,
            ) + 5;
            x = draw_filter_chip(screen, x, y, "Sort", sort.label(), ui::rgb(190, 224, 255));

            let right = if page == Page::Search {
                String::new()
            } else if query.is_empty() {
                format!("{visible_len} shown")
            } else {
                format!("Search: {query}  ({visible_len} shown)")
            };
            if !right.is_empty() {
                let max_right = ui::WIDTH.saturating_sub(20 + x);
                let right_w = screen.text_width(&right);
                let right_x = ui::WIDTH.saturating_sub(12 + right_w.min(max_right));
                if right_w <= max_right {
                    screen.text(right_x, y, &right, ui::COLOR_DIM, ui::COLOR_BG);
                } else {
                    draw_truncated(
                        screen,
                        right_x,
                        y,
                        &right,
                        max_right,
                        ui::COLOR_DIM,
                        ui::COLOR_BG,
                    );
                }
            }
        }
    }
}

fn draw_footer_bg(screen: &Screen) {
    screen.fill_rect_alpha(
        0,
        FOOTER_Y,
        ui::WIDTH,
        ui::HEIGHT - FOOTER_Y,
        ui::rgb(3, 9, 20),
        196,
    );
    screen.fill_rect_alpha(0, FOOTER_Y, ui::WIDTH, 1, ui::rgb(104, 170, 240), 95);
}

const DETAIL_Y: usize = 238;
const CONTROLS_Y: usize = 251;

struct Toast {
    text: String,
    color: u32,
    until: i64,
}

fn set_toast(slot: &mut Option<Toast>, text: String, color: u32) {
    *slot = Some(Toast {
        text,
        color,
        until: now_us() + 1_700_000,
    });
}

fn draw_toast_line(screen: &Screen, toast: &Toast) {
    let max_text = ui::WIDTH.saturating_sub(44);
    let text_w = screen.text_width(&toast.text).min(max_text);
    let pill_w = (text_w + 28).min(ui::WIDTH - 20);
    screen.fill_rounded_rect_gradient(
        10,
        DETAIL_Y - 1,
        pill_w,
        13,
        4,
        ui::rgb(26, 62, 118),
        ui::rgb(13, 32, 68),
    );
    screen.fill_circle(16, DETAIL_Y as i32 + 5, 2, toast.color);
    draw_truncated(
        screen,
        22,
        DETAIL_Y,
        &toast.text,
        max_text,
        ui::COLOR_TEXT,
        ui::COLOR_FOOTER,
    );
}

fn draw_centered(screen: &Screen, y: usize, text: &str, fg: u32, max_width: usize, bg: u32) {
    let width = screen.text_width(text).min(max_width);
    let x = ui::WIDTH.saturating_sub(width) / 2;
    draw_truncated(screen, x, y, text, max_width, fg, bg);
}

fn draw_empty_state(screen: &Screen, title: &str, detail1: &str, detail2: &str, accent: u32) {
    let tile_x = ui::WIDTH / 2 - 15;
    let tile_y = 66;
    screen.fill_rounded_rect_alpha(tile_x - 2, tile_y - 2, 34, 34, 9, accent, 24);
    screen.fill_rounded_rect_gradient(
        tile_x,
        tile_y,
        30,
        30,
        8,
        ui::rgb(52, 126, 224),
        ui::rgb(22, 56, 116),
    );
    screen.fill_circle(
        tile_x as i32 + 15,
        tile_y as i32 + 15,
        8,
        ui::rgb(226, 244, 255),
    );
    screen.fill_circle(
        tile_x as i32 + 15,
        tile_y as i32 + 15,
        5,
        ui::rgb(28, 76, 150),
    );
    screen.fill_circle(
        tile_x as i32 + 15,
        tile_y as i32 + 15,
        2,
        ui::rgb(226, 244, 255),
    );
    screen.fill_circle(
        tile_x as i32 + 10,
        tile_y as i32 + 10,
        1,
        ui::rgb(255, 255, 255),
    );
    draw_centered(
        screen,
        110,
        title,
        ui::COLOR_TEXT,
        ui::WIDTH - 60,
        ui::COLOR_BG,
    );
    draw_centered(
        screen,
        130,
        detail1,
        ui::COLOR_DIM,
        ui::WIDTH - 54,
        ui::COLOR_BG,
    );
    if !detail2.is_empty() {
        draw_centered(
            screen,
            145,
            detail2,
            ui::COLOR_DIM,
            ui::WIDTH - 54,
            ui::COLOR_BG,
        );
    }
}

enum CatalogFetch {
    Fetched(usize),
    Skipped,
    Failed(String),
}

fn circle_pressed() -> bool {
    read_buttons().contains(sys::CtrlButtons::CIRCLE)
}

fn draw_setup_header(screen: &Screen) {
    screen.fill_rect_alpha(0, 0, ui::WIDTH, HEADER_H, ui::rgb(3, 10, 24), 180);
    screen.fill_rect_alpha(0, HEADER_H - 1, ui::WIDTH, 1, ui::rgb(112, 178, 245), 95);
    draw_logo(screen, 8, 1);
    screen.text(28, 2, "pkgp", ui::COLOR_TEXT, ui::COLOR_HEADER);
    let label = "FIRST BOOT SETUP";
    let width = screen.text_width(label);
    screen.text(
        ui::WIDTH.saturating_sub(12 + width),
        2,
        label,
        ui::COLOR_DIM,
        ui::COLOR_HEADER,
    );
}

fn draw_catalog_progress(screen: &Screen, phase: &str, bytes: u64, frame: u32) {
    screen.draw_background(frame as usize % ui::WIDTH, frame);
    screen.fill_rect_alpha(0, 0, ui::WIDTH, ui::HEIGHT, ui::rgb(2, 8, 18), 72);
    draw_setup_header(screen);

    let px = 64;
    let py = 70;
    let pw = 352;
    screen.fill_rounded_rect_alpha(px, py, pw, 116, 9, ui::rgb(6, 15, 32), 218);
    screen.fill_rounded_rect(px + 16, py + 14, 3, 14, 1, ui::COLOR_ACCENT);
    screen.text(px + 26, py + 12, phase, ui::COLOR_ACCENT, ui::COLOR_BG);
    draw_truncated(
        screen,
        px + 16,
        py + 36,
        "NoPayStation PSP_GAMES.tsv",
        pw - 32,
        ui::COLOR_TEXT,
        ui::COLOR_BG,
    );
    draw_truncated(
        screen,
        px + 16,
        py + 54,
        "Fetched automatically on first launch.",
        pw - 32,
        ui::COLOR_DIM,
        ui::COLOR_BG,
    );
    let status = if bytes == 0 {
        String::from("Ready to download")
    } else {
        format!("{} received", human_size_compact(bytes))
    };
    screen.text(px + 16, py + 70, &status, ui::COLOR_DIM, ui::COLOR_BG);
    let bar_x = px + 16;
    let bar_y = py + 90;
    let bar_w = pw - 32;
    let bar_h = 8;
    screen.fill_rounded_rect_alpha(bar_x, bar_y, bar_w, bar_h, 6, ui::rgb(5, 12, 26), 225);
    let segment = 76usize.min(bar_w);
    let travel = bar_w.saturating_sub(segment);
    let pos = if travel > 0 {
        (frame as usize * 4) % (travel + 1)
    } else {
        0
    };
    screen.fill_rounded_rect_gradient(
        bar_x + pos,
        bar_y,
        segment,
        bar_h,
        6,
        ui::rgb(70, 170, 255),
        ui::rgb(124, 232, 214),
    );

    let label = "Skip";
    let hint_w = screen.button_hint_width(label);
    screen.button_hint(
        (ui::WIDTH.saturating_sub(hint_w)) / 2,
        218,
        ui::ButtonIcon::Circle,
        label,
        ui::COLOR_TEXT,
    );
}

fn draw_catalog_error(screen: &Screen, message: &str, frame: u32) {
    screen.draw_background(frame as usize % ui::WIDTH, frame);
    screen.fill_rect_alpha(0, 0, ui::WIDTH, ui::HEIGHT, ui::rgb(20, 4, 10), 120);
    draw_setup_header(screen);

    let px = 64;
    let py = 58;
    let pw = 352;
    screen.fill_rounded_rect_alpha(px, py, pw, 144, 9, ui::rgb(34, 9, 18), 225);
    screen.fill_rounded_rect(px + 16, py + 14, 3, 14, 1, ui::COLOR_WARN);
    screen.text(
        px + 26,
        py + 12,
        "Could not fetch game list",
        ui::COLOR_WARN,
        ui::COLOR_ERROR_BG,
    );
    draw_truncated(
        screen,
        px + 16,
        py + 36,
        message,
        pw - 32,
        ui::COLOR_TEXT,
        ui::COLOR_ERROR_BG,
    );
    draw_truncated(
        screen,
        px + 16,
        py + 58,
        "Connect to Wi-Fi in PSP Network Settings,",
        pw - 32,
        ui::COLOR_DIM,
        ui::COLOR_ERROR_BG,
    );
    draw_truncated(
        screen,
        px + 16,
        py + 74,
        "then retry. Local ISOs still work.",
        pw - 32,
        ui::COLOR_DIM,
        ui::COLOR_ERROR_BG,
    );
    screen.text(
        px + 16,
        py + 98,
        "You can fetch it later with Triangle.",
        ui::COLOR_DIM,
        ui::COLOR_ERROR_BG,
    );

    let gap = 18;
    let retry_w = screen.button_hint_width("Retry");
    let skip_w = screen.button_hint_width("Skip");
    let total = retry_w + gap + skip_w;
    let mut x = ui::WIDTH.saturating_sub(total) / 2;
    x = screen.button_hint(x, 222, ui::ButtonIcon::Cross, "Retry", ui::COLOR_TEXT) + gap;
    let _ = screen.button_hint(x, 222, ui::ButtonIcon::Circle, "Skip", ui::COLOR_TEXT);
}

fn draw_wifi_prompt(screen: &Screen, connecting: bool, status: &str, anim_frame: u32) {
    screen.draw_background(anim_frame as usize % ui::WIDTH, anim_frame);
    screen.fill_rect_alpha(0, 0, ui::WIDTH, ui::HEIGHT, ui::rgb(2, 8, 18), 90);

    let px = 54;
    let py = 62;
    let pw = 372;
    screen.fill_rounded_rect_alpha(px, py, pw, 144, 9, ui::rgb(6, 15, 32), 232);
    screen.fill_rounded_rect(px + 16, py + 14, 3, 14, 1, ui::COLOR_ACCENT);
    screen.text(
        px + 26,
        py + 12,
        "Wi-Fi connection",
        ui::COLOR_ACCENT,
        ui::COLOR_BG,
    );
    draw_truncated(
        screen,
        px + 16,
        py + 36,
        "Internet access is needed for this action.",
        pw - 32,
        ui::COLOR_TEXT,
        ui::COLOR_BG,
    );
    draw_truncated(
        screen,
        px + 16,
        py + 54,
        "Use your saved Infrastructure Mode connection.",
        pw - 32,
        ui::COLOR_DIM,
        ui::COLOR_BG,
    );
    draw_truncated(
        screen,
        px + 16,
        py + 70,
        "Make sure the WLAN switch is ON.",
        pw - 32,
        ui::COLOR_DIM,
        ui::COLOR_BG,
    );

    let status_color = if connecting {
        ui::pulse_color(ui::COLOR_WARN, ui::rgb(255, 244, 210), anim_frame)
    } else {
        ui::COLOR_ACCENT
    };
    screen.text(px + 16, py + 94, status, status_color, ui::COLOR_BG);

    let bar_x = px + 16;
    let bar_y = py + 114;
    let bar_w = pw - 32;
    if connecting {
        let segment = 84usize.min(bar_w);
        let travel = bar_w.saturating_sub(segment);
        let pos = if travel > 0 {
            (anim_frame as usize * 4) % (travel + 1)
        } else {
            0
        };
        screen.fill_rounded_rect_alpha(bar_x, bar_y, bar_w, 7, 3, ui::rgb(5, 12, 26), 225);
        screen.fill_rounded_rect_gradient(
            bar_x + pos,
            bar_y,
            segment,
            7,
            3,
            ui::rgb(70, 170, 255),
            ui::rgb(124, 232, 214),
        );
    }

    let gap = 18;
    if connecting {
        let cancel_w = screen.button_hint_width("Cancel");
        let hx = (ui::WIDTH.saturating_sub(cancel_w)) / 2;
        let _ = screen.button_hint(hx, 222, ui::ButtonIcon::Circle, "Cancel", ui::COLOR_TEXT);
    } else {
        let connect_w = screen.button_hint_width("Connect");
        let cancel_w = screen.button_hint_width("Cancel");
        let total = connect_w + gap + cancel_w;
        let mut hx = (ui::WIDTH.saturating_sub(total)) / 2;
        hx = screen.button_hint(hx, 222, ui::ButtonIcon::Cross, "Connect", ui::COLOR_TEXT) + gap;
        let _ = screen.button_hint(hx, 222, ui::ButtonIcon::Circle, "Cancel", ui::COLOR_TEXT);
    }
}

/// Prompts for confirmation, then starts the PSP's saved infrastructure
/// connection through APCTL and polls its connection states. This avoids the
/// system Netconf utility (which needs GE/GU setup) and gives clear in-app
/// status while the PSP scans/joins/gets an IP.
fn prompt_wifi_connection(screen: &Screen) -> Result<bool, String> {
    if let Err(err) = http::ensure_network_base() {
        return Err(format!("Network init: {err}"));
    }
    if http::is_online() {
        return Ok(true);
    }

    let mut prev = read_buttons();
    let mut frame = 0u32;
    loop {
        draw_wifi_prompt(screen, false, "Press Cross to connect", frame);
        screen.present();
        let now = read_buttons();
        if just_pressed(now, prev, sys::CtrlButtons::CROSS) {
            break;
        }
        if just_pressed(now, prev, sys::CtrlButtons::CIRCLE)
            || just_pressed(now, prev, sys::CtrlButtons::TRIANGLE)
        {
            return Ok(false);
        }
        prev = now;
        frame = frame.wrapping_add(1);
        screen.wait_vblank();
    }

    let code = unsafe { sys::sceNetApctlConnect(1) };
    let code = if code < 0 {
        unsafe { sys::sceNetApctlConnect(0) }
    } else {
        code
    };
    if code < 0 {
        return Err(format!("Wi-Fi connect failed (0x{:08X})", code as u32));
    }

    let start = now_us();
    let mut last_present = now_us().saturating_sub(100_000);
    let mut prev = read_buttons();
    let mut frame = frame.wrapping_add(1);
    loop {
        let mut state = sys::ApctlState::Disconnected;
        let code = unsafe { sys::sceNetApctlGetState(&mut state) };
        if code < 0 {
            return Err(format!("Wi-Fi state failed (0x{:08X})", code as u32));
        }
        if matches!(state, sys::ApctlState::GotIp) {
            return Ok(true);
        }
        let status = match state {
            sys::ApctlState::Disconnected => "Starting connection...",
            sys::ApctlState::Scanning => "Scanning for access point...",
            sys::ApctlState::Joining => "Connecting to access point...",
            sys::ApctlState::GettingIp => "Obtaining IP address...",
            sys::ApctlState::GotIp => "Connected",
            sys::ApctlState::EapAuth => "Authenticating...",
            sys::ApctlState::KeyExchange => "Exchanging keys...",
        };
        let now = now_us();
        if now.saturating_sub(last_present) >= 66_000 {
            draw_wifi_prompt(screen, true, status, frame);
            screen.present();
            last_present = now;
            frame = frame.wrapping_add(1);
        }
        let now_buttons = read_buttons();
        if just_pressed(now_buttons, prev, sys::CtrlButtons::CIRCLE)
            || just_pressed(now_buttons, prev, sys::CtrlButtons::TRIANGLE)
        {
            unsafe {
                let _ = sys::sceNetApctlDisconnect();
            }
            return Ok(false);
        }
        prev = now_buttons;
        let elapsed = unsafe { sys::sceKernelGetSystemTimeWide() }.saturating_sub(start);
        if elapsed >= 30_000_000 {
            unsafe {
                let _ = sys::sceNetApctlDisconnect();
            }
            return Err(String::from("Wi-Fi connection timed out"));
        }
        unsafe {
            sys::sceKernelDelayThread(50_000);
        }
    }
}

fn fetch_catalog(screen: &Screen, device: &'static str) -> CatalogFetch {
    let app_dir = download::app_dir(device);
    if !sysio::mkdir_all(&app_dir) {
        return CatalogFetch::Failed(format!("Could not create {app_dir}"));
    }
    let part = download::index_part_path(device);
    let final_path = download::index_path(device);
    let _ = sysio::remove(&part);

    draw_catalog_progress(screen, "Preparing network...", 0, 0);
    screen.present();
    let client = match HttpClient::new() {
        Ok(client) => client,
        Err(err) => return CatalogFetch::Failed(format!("{err}")),
    };
    match prompt_wifi_connection(screen) {
        Ok(true) => {}
        Ok(false) => return CatalogFetch::Skipped,
        Err(message) => return CatalogFetch::Failed(message),
    }
    draw_catalog_progress(screen, "Waiting for Wi-Fi...", 0, 0);
    screen.present();

    let mut progress_canceled = false;
    let mut wait_canceled = false;
    let mut too_large = false;
    let mut last_progress = 0i64;
    let mut on_progress = |done: u64, _total: u64| -> bool {
        if circle_pressed() {
            progress_canceled = true;
            return false;
        }
        if done > MAX_INDEX_SIZE as u64 {
            too_large = true;
            return false;
        }
        let now = now_us();
        if done == 0 || now.saturating_sub(last_progress) >= 100_000 {
            last_progress = now;
            draw_catalog_progress(
                screen,
                "Downloading game list...",
                done,
                (now / 16_667) as u32,
            );
            screen.present();
        }
        true
    };
    let mut last_wait = now_us().saturating_sub(200_000);
    let mut wait_frame = 0u32;
    let mut should_cancel = || {
        if circle_pressed() {
            wait_canceled = true;
            return true;
        }
        let now = now_us();
        if now.saturating_sub(last_wait) >= 120_000 {
            last_wait = now;
            wait_frame = wait_frame.wrapping_add(1);
            draw_catalog_progress(screen, "Waiting for Wi-Fi...", 0, wait_frame);
            screen.present();
        }
        false
    };
    let result = client.download_to_file(
        download::NPS_CATALOG_URL,
        &part,
        0,
        &mut on_progress,
        &mut should_cancel,
        &mut |_| {},
    );
    drop(client);

    if progress_canceled || wait_canceled {
        let _ = sysio::remove(&part);
        return CatalogFetch::Skipped;
    }
    if too_large {
        let _ = sysio::remove(&part);
        return CatalogFetch::Failed(String::from("Game list is larger than 4 MB"));
    }
    if let Err(err) = result {
        let _ = sysio::remove(&part);
        return CatalogFetch::Failed(format!("{err}"));
    }

    let Some(size) = sysio::file_size(&part) else {
        let _ = sysio::remove(&part);
        return CatalogFetch::Failed(String::from("Downloaded file is missing"));
    };
    if size == 0 || size > MAX_INDEX_SIZE as u64 {
        let _ = sysio::remove(&part);
        return CatalogFetch::Failed(String::from("Downloaded file has an invalid size"));
    }
    let Some(mut file) = File::open(&part) else {
        let _ = sysio::remove(&part);
        return CatalogFetch::Failed(String::from("Could not open downloaded list"));
    };
    let mut bytes = Vec::with_capacity(size as usize);
    if !file.read_to_end(&mut bytes) {
        let _ = sysio::remove(&part);
        return CatalogFetch::Failed(String::from("Could not read downloaded list"));
    }
    drop(file);
    let entry_count = match core::str::from_utf8(&bytes) {
        Ok(text) => match nps::parse(text) {
            Ok(items) => items
                .iter()
                .filter(|item| !item.title_id.is_empty() && !item.url.is_empty() && item.size > 0)
                .count(),
            Err(_) => 0,
        },
        Err(_) => 0,
    };
    if entry_count == 0 {
        let _ = sysio::remove(&part);
        return CatalogFetch::Failed(String::from("Downloaded file is not a valid PSP_GAMES.tsv"));
    }
    if sysio::exists(&final_path) {
        let _ = sysio::remove(&final_path);
    }
    if !sysio::rename(&part, &final_path) {
        let _ = sysio::remove(&part);
        return CatalogFetch::Failed(String::from("Could not save PSP_GAMES.tsv"));
    }
    CatalogFetch::Fetched(entry_count)
}

fn catalog_failure_choice(screen: &Screen, message: &str) -> bool {
    let mut prev = read_buttons();
    let mut frame = 0u32;
    loop {
        let now = read_buttons();
        if just_pressed(now, prev, sys::CtrlButtons::CROSS) {
            return true;
        }
        if just_pressed(now, prev, sys::CtrlButtons::CIRCLE) {
            return false;
        }
        draw_catalog_error(screen, message, frame);
        screen.present();
        frame = frame.wrapping_add(1);
        prev = now;
    }
}

fn animate_row_highlight(current: i32, target: i32) -> i32 {
    let diff = target - current;
    if diff == 0 {
        return current;
    }
    if diff.abs() > 64 {
        return target;
    }
    let mag = diff.abs();
    let step = (mag / 2).clamp(1, 6).min(mag);
    current + step * diff.signum()
}

fn queued_index(queue: &[QueueItem], library: &Library, game: &Game) -> Option<usize> {
    let title_id = game.title_id.map(|id| library.text(id))?;
    queue.iter().position(|item| item.title_id == title_id)
}

fn queued_status(queue: &[QueueItem], library: &Library, game: &Game) -> Option<QueueStatus> {
    queued_index(queue, library, game).map(|index| queue[index].status)
}

fn status_removable(status: QueueStatus) -> bool {
    matches!(
        status,
        QueueStatus::Queued | QueueStatus::Done | QueueStatus::Failed
    )
}

fn draw_icon_slot(screen: &Screen, x: usize, y: usize, thumb: Option<&Thumb>, tint: u32) {
    screen.fill_rounded_rect_alpha(x, y, 11, 11, 3, ui::rgb(30, 60, 104), 190);
    screen.fill_rounded_rect(x + 1, y + 1, 9, 9, 2, ui::rgb(9, 21, 43));
    if let Some(pixels) = thumb {
        screen.draw_thumbnail(x, y, pixels);
    } else {
        let top = ui::lerp_color(ui::rgb(42, 86, 148), tint, 105, 255);
        screen.fill_rounded_rect_gradient(x + 2, y + 2, 7, 7, 2, top, ui::rgb(20, 42, 80));
        screen.fill_circle(x as i32 + 5, y as i32 + 5, 1, ui::rgb(214, 238, 255));
    }
}

fn draw_library(
    screen: &Screen,
    library: &Library,
    visible: &[usize],
    selected: usize,
    scroll: usize,
    highlight_fp: i32,
    anim_frame: u32,
    query: &str,
    region_filter: Option<Region>,
    sort: SortOrder,
    queue: &[QueueItem],
    icons: &mut IconStore,
    queue_running: bool,
    toast: Option<&Toast>,
) {
    screen.draw_background(anim_frame as usize % ui::WIDTH, anim_frame);
    draw_header(
        screen,
        Page::Library,
        library,
        queue,
        queue_running,
        anim_frame,
    );
    draw_filter_bar(
        screen,
        Page::Library,
        library.storage_device,
        query,
        region_filter,
        sort,
        visible.len(),
        queue,
    );

    screen.fill_rounded_rect_alpha(
        4,
        LIST_PANEL_Y,
        472,
        LIST_PANEL_H,
        8,
        ui::rgb(5, 12, 26),
        152,
    );

    if visible.is_empty() {
        if !query.is_empty() {
            draw_empty_state(
                screen,
                "No matches",
                query,
                "Refine the query in Search",
                ui::COLOR_WARN,
            );
        } else if let Some(region) = region_filter {
            let title = format!("No {} games found", region.code());
            draw_empty_state(
                screen,
                &title,
                "Press SELECT to change the region filter",
                "or Triangle to rescan the library",
                ui::COLOR_WARN,
            );
        } else if let Some(err) = &library.catalog_error {
            draw_empty_state(
                screen,
                "No catalog yet",
                err,
                "Press Triangle to fetch it again",
                ui::COLOR_WARN,
            );
        } else if let Some(err) = &library.index_error {
            draw_empty_state(
                screen,
                "NPS index error",
                err,
                "Fix PSP_GAMES.tsv in PSP/GAME/pkgp",
                ui::COLOR_WARN,
            );
        } else {
            draw_empty_state(
                screen,
                "Nothing to play yet",
                "Add ISO images to ms0:/ISO",
                "or copy PSP_GAMES.tsv next to pkgp",
                ui::COLOR_ACCENT,
            );
        }
    } else {
        let end = (scroll + VISIBLE_ROWS).min(visible.len());
        for pos in scroll..end {
            let row = pos - scroll;
            if row % 2 == 1 {
                let y = LIST_Y + row * LINE_H;
                screen.fill_rect_alpha(10, y, 450, LINE_H, ui::rgb(255, 255, 255), 6);
            }
        }

        let max_row_fp = (VISIBLE_ROWS.saturating_sub(1) as i32) * 16;
        let row_fp = highlight_fp.clamp(0, max_row_fp);
        let card_y = (LIST_Y as i32 - 1 + row_fp * LINE_H as i32 / 16) as usize;
        screen.fill_rounded_rect_gradient(
            8,
            card_y,
            456,
            13,
            4,
            ui::rgb(55, 136, 236),
            ui::rgb(28, 82, 176),
        );
        let sheen = 18 + ((anim_frame as usize * 2) % 420);
        screen.fill_rect_alpha(sheen, card_y + 1, 30, 10, ui::rgb(255, 255, 255), 15);
        screen.fill_rounded_rect(
            11,
            card_y + 2,
            2,
            9,
            1,
            ui::pulse_color(ui::COLOR_ACCENT, ui::rgb(210, 246, 255), anim_frame),
        );

        for (row, &index) in visible[scroll..end].iter().enumerate() {
            let pos = scroll + row;
            let game = &library.games[index];
            let y = LIST_Y + row * LINE_H;
            let is_selected = pos == selected;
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
                (ui::rgb(255, 255, 255), ui::rgb(18, 54, 120))
            } else if is_local {
                (ui::rgb(18, 72, 74), ui::COLOR_LOCAL)
            } else {
                (ui::rgb(24, 48, 100), ui::COLOR_NPS)
            };
            if is_selected {
                screen.fill_rounded_rect_alpha(15, y, 24, 11, 3, badge_bg, 200);
            } else {
                screen.fill_rounded_rect(15, y, 24, 11, 3, badge_bg);
            }
            let code = game.region.code();
            let code_w = screen.text_width(code);
            screen.text(
                15 + 24usize.saturating_sub(code_w) / 2,
                y,
                code,
                badge_fg,
                row_bg,
            );

            let installed = game.install_kind.is_some();
            let is_queued = !installed && queued_index(queue, library, game).is_some();
            let local_iso = if game.install_kind == Some(InstallKind::Iso) {
                Some(library.text(game.install_path))
            } else {
                None
            };
            let icon = game.title_id.and_then(|id| {
                icons.get_or_request(
                    library.text(id),
                    library.storage_device,
                    local_iso,
                    !queue_running,
                )
            });
            draw_icon_slot(
                screen,
                42,
                y,
                icon,
                if is_local || installed {
                    ui::COLOR_LOCAL
                } else {
                    ui::COLOR_NPS
                },
            );
            if is_queued {
                let color = ui::pulse_color(ui::COLOR_ACCENT, ui::rgb(210, 248, 255), anim_frame);
                screen.fill_rounded_rect(49, y + 5, 5, 5, 2, ui::rgb(6, 16, 34));
                screen.fill_rounded_rect(50, y + 6, 3, 3, 1, color);
            }

            let title_x = 57;
            let size = human_size(game.size);
            let right = if installed { "INSTALLED" } else { &size };
            let right_color = if installed {
                if is_selected {
                    ui::COLOR_SELECTED_TEXT
                } else {
                    ui::COLOR_LOCAL
                }
            } else {
                dim_fg
            };
            let right_w = screen.text_width(right);
            let right_x = ui::WIDTH.saturating_sub(16 + right_w);
            let title_width = right_x.saturating_sub(6 + title_x);
            draw_truncated(
                screen,
                title_x,
                y,
                library.text(game.name),
                title_width,
                title_fg,
                row_bg,
            );
            screen.text(right_x, y, right, right_color, row_bg);
        }

        if visible.len() > VISIBLE_ROWS {
            let track_x = 469;
            let track_y = LIST_Y + 2;
            let track_h = VISIBLE_ROWS * LINE_H - 6;
            screen.fill_rounded_rect_alpha(
                track_x,
                track_y,
                3,
                track_h,
                1,
                ui::rgb(255, 255, 255),
                22,
            );
            let thumb_h = ((track_h * VISIBLE_ROWS) / visible.len())
                .max(10)
                .min(track_h);
            let max_scroll = visible.len() - VISIBLE_ROWS;
            let thumb_y = track_y + (track_h - thumb_h) * scroll / max_scroll;
            screen.fill_rounded_rect(track_x, thumb_y, 3, thumb_h, 1, ui::COLOR_ACCENT);
        }
    }

    draw_footer_bg(screen);
    if let Some(toast) = toast {
        draw_toast_line(screen, toast);
    } else if let Some(&index) = visible.get(selected) {
        let game = &library.games[index];
        let mut x = 10;
        if let Some(title_id) = game.title_id {
            let id_text = library.text(title_id);
            screen.text(x, DETAIL_Y, id_text, ui::COLOR_ACCENT, ui::COLOR_FOOTER);
            x += screen.text_width(id_text) + 7;
        }
        let (detail, detail_color) = if game.install_kind.is_some() {
            (library.text(game.install_path), ui::COLOR_LOCAL)
        } else {
            match game.source {
                Source::Local => (library.text(game.path), ui::COLOR_DIM),
                Source::Nps { url } => (library.text(url), ui::COLOR_NPS),
            }
        };
        draw_truncated(
            screen,
            x,
            DETAIL_Y,
            detail,
            ui::WIDTH.saturating_sub(10 + x),
            detail_color,
            ui::COLOR_FOOTER,
        );
    } else {
        screen.text(
            10,
            DETAIL_Y,
            "No game selected",
            ui::COLOR_DIM,
            ui::COLOR_FOOTER,
        );
    }

    if let Some(&index) = visible.get(selected) {
        let game = &library.games[index];
        let queued = queued_status(queue, library, game);
        let (action_label, action_color) = match game.install_kind {
            Some(InstallKind::Iso) => ("Launch", ui::COLOR_TEXT),
            Some(InstallKind::Pbp) => ("Installed", ui::COLOR_DIM),
            None => match queued {
                None => ("Queue", ui::COLOR_TEXT),
                Some(status) if status_removable(status) => ("Unqueue", ui::COLOR_ACCENT),
                Some(_) => ("Active", ui::COLOR_DIM),
            },
        };
        let gap = 8;
        let mut cx = 10;
        cx = screen.button_hint(
            cx,
            CONTROLS_Y,
            ui::ButtonIcon::Cross,
            action_label,
            action_color,
        ) + gap;
        cx = screen.button_hint(
            cx,
            CONTROLS_Y,
            ui::ButtonIcon::Square,
            "Sort",
            ui::COLOR_TEXT,
        ) + gap;
        screen.text(
            cx,
            CONTROLS_Y,
            "SEL Region",
            ui::COLOR_TEXT,
            ui::COLOR_FOOTER,
        );
        cx += screen.text_width("SEL Region") + gap;
        cx = screen.button_hint(
            cx,
            CONTROLS_Y,
            ui::ButtonIcon::Triangle,
            "Rescan",
            ui::COLOR_TEXT,
        ) + gap;
        if !query.is_empty() {
            cx = screen.button_hint(
                cx,
                CONTROLS_Y,
                ui::ButtonIcon::Circle,
                "Search",
                ui::COLOR_TEXT,
            ) + gap;
        }
        screen.text(cx, CONTROLS_Y, "L/R Tabs", ui::COLOR_DIM, ui::COLOR_FOOTER);
    } else {
        let mut cx = 10;
        cx = screen.button_hint(
            cx,
            CONTROLS_Y,
            ui::ButtonIcon::Triangle,
            "Rescan",
            ui::COLOR_TEXT,
        ) + 8;
        if !query.is_empty() {
            cx = screen.button_hint(
                cx,
                CONTROLS_Y,
                ui::ButtonIcon::Circle,
                "Search",
                ui::COLOR_TEXT,
            ) + 8;
        }
        screen.text(cx, CONTROLS_Y, "L/R Tabs", ui::COLOR_DIM, ui::COLOR_FOOTER);
    }
}

const SEARCH_PANEL_Y: usize = 43;
const SEARCH_PANEL_H: usize = 191;
const SEARCH_LIST_Y: usize = 45;
const SEARCH_ROWS: usize = 15;

fn draw_magnifier(screen: &Screen, cx: i32, cy: i32, color: u32, bg: u32) {
    screen.fill_circle(cx, cy, 3, color);
    screen.fill_circle(cx, cy, 2, bg);
    screen.fill_rect((cx + 2) as usize, (cy + 2) as usize, 2, 1, color);
    screen.fill_rect((cx + 3) as usize, (cy + 1) as usize, 1, 2, color);
}

fn draw_search(
    screen: &Screen,
    library: &Library,
    visible: &[usize],
    query: &str,
    anim_frame: u32,
    queue: &[QueueItem],
    icons: &mut IconStore,
    queue_running: bool,
    toast: Option<&Toast>,
) {
    screen.draw_background(anim_frame as usize % ui::WIDTH, anim_frame);
    draw_header(
        screen,
        Page::Search,
        library,
        queue,
        queue_running,
        anim_frame,
    );

    // Prominent search field card; Cross opens the native PSP OSK dialog.
    screen.fill_rounded_rect_alpha(10, 20, 460, 20, 7, ui::rgb(34, 74, 134), 190);
    screen.fill_rounded_rect_alpha(11, 21, 458, 18, 6, ui::rgb(4, 12, 26), 218);
    screen.fill_rounded_rect_alpha(12, 22, 456, 2, 1, ui::rgb(255, 255, 255), 10);
    let focus = ui::pulse_color(ui::COLOR_ACCENT, ui::rgb(220, 246, 255), anim_frame);
    draw_magnifier(screen, 21, 30, focus, ui::rgb(4, 12, 26));
    let x = 31;
    let matches = if visible.len() == 1 {
        String::from("1 match")
    } else {
        format!("{} matches", visible.len())
    };
    let matches_w = screen.text_width(&matches);
    let matches_x = ui::WIDTH.saturating_sub(20 + matches_w);
    screen.text(
        matches_x,
        25,
        &matches,
        if query.is_empty() {
            ui::COLOR_DIM
        } else {
            ui::COLOR_ACCENT
        },
        ui::COLOR_BG,
    );
    let max_query = matches_x.saturating_sub(8 + x);
    if query.is_empty() {
        draw_truncated(
            screen,
            x,
            25,
            "Press Cross to search games...",
            max_query,
            ui::COLOR_DIM,
            ui::COLOR_BG,
        );
    } else {
        draw_truncated(
            screen,
            x,
            25,
            query,
            max_query,
            ui::COLOR_TEXT,
            ui::COLOR_BG,
        );
    }

    screen.fill_rounded_rect_alpha(
        4,
        SEARCH_PANEL_Y,
        472,
        SEARCH_PANEL_H,
        8,
        ui::rgb(5, 12, 26),
        152,
    );
    if visible.is_empty() {
        if !query.is_empty() {
            draw_empty_state(
                screen,
                "No matches",
                query,
                "Press Cross to edit your search",
                ui::COLOR_WARN,
            );
        } else if let Some(err) = &library.catalog_error {
            draw_empty_state(
                screen,
                "No catalog yet",
                err,
                "Press Triangle to fetch it again",
                ui::COLOR_WARN,
            );
        } else if library.index_error.is_some() {
            draw_empty_state(
                screen,
                "Cannot search yet",
                "Fix PSP_GAMES.tsv in PSP/GAME/pkgp",
                "Then press Triangle to rescan",
                ui::COLOR_WARN,
            );
        } else {
            draw_empty_state(
                screen,
                "No games to search",
                "Add ISOs or copy PSP_GAMES.tsv",
                "Rescan from Library, then return here",
                ui::COLOR_ACCENT,
            );
        }
    } else {
        let rows = visible.len().min(SEARCH_ROWS);
        for row in 0..rows {
            let y = SEARCH_LIST_Y + row * LINE_H;
            if row % 2 == 1 {
                screen.fill_rect_alpha(8, y, 456, LINE_H, ui::rgb(255, 255, 255), 6);
            }
        }
        for (row, &index) in visible.iter().take(rows).enumerate() {
            let game = &library.games[index];
            let y = SEARCH_LIST_Y + row * LINE_H;
            let is_local = matches!(game.source, Source::Local);
            let (badge_bg, badge_fg) = if is_local {
                (ui::rgb(18, 72, 74), ui::COLOR_LOCAL)
            } else {
                (ui::rgb(24, 48, 100), ui::COLOR_NPS)
            };
            screen.fill_rounded_rect(15, y, 24, 11, 3, badge_bg);
            let code = game.region.code();
            let code_w = screen.text_width(code);
            screen.text(
                15 + 24usize.saturating_sub(code_w) / 2,
                y,
                code,
                badge_fg,
                ui::COLOR_PANEL,
            );
            let installed = game.install_kind.is_some();
            let local_iso = if game.install_kind == Some(InstallKind::Iso) {
                Some(library.text(game.install_path))
            } else {
                None
            };
            let icon = game.title_id.and_then(|id| {
                icons.get_or_request(
                    library.text(id),
                    library.storage_device,
                    local_iso,
                    !queue_running,
                )
            });
            draw_icon_slot(
                screen,
                42,
                y,
                icon,
                if is_local || installed {
                    ui::COLOR_LOCAL
                } else {
                    ui::COLOR_NPS
                },
            );
            let size = human_size(game.size);
            let right = if installed { "INSTALLED" } else { &size };
            let right_w = screen.text_width(right);
            let right_x = ui::WIDTH.saturating_sub(16 + right_w);
            draw_truncated(
                screen,
                57,
                y,
                library.text(game.name),
                right_x.saturating_sub(63),
                ui::COLOR_TEXT,
                ui::COLOR_PANEL,
            );
            screen.text(
                right_x,
                y,
                right,
                if installed {
                    ui::COLOR_LOCAL
                } else {
                    ui::COLOR_DIM
                },
                ui::COLOR_PANEL,
            );
        }
    }

    draw_footer_bg(screen);
    if let Some(toast) = toast {
        draw_toast_line(screen, toast);
    } else {
        screen.text(
            10,
            DETAIL_Y,
            "Search by game name or title ID with the PSP system keyboard",
            ui::COLOR_DIM,
            ui::COLOR_FOOTER,
        );
    }
    let gap = 8;
    let mut cx = 10;
    cx = screen.button_hint(
        cx,
        CONTROLS_Y,
        ui::ButtonIcon::Cross,
        if query.is_empty() { "Search" } else { "Edit" },
        ui::COLOR_TEXT,
    ) + gap;
    cx = screen.button_hint(
        cx,
        CONTROLS_Y,
        ui::ButtonIcon::Square,
        "Clear",
        if query.is_empty() {
            ui::COLOR_DIM
        } else {
            ui::COLOR_TEXT
        },
    ) + gap;
    cx = screen.button_hint(
        cx,
        CONTROLS_Y,
        ui::ButtonIcon::Triangle,
        "Rescan",
        ui::COLOR_TEXT,
    ) + gap;
    cx = screen.button_hint(
        cx,
        CONTROLS_Y,
        ui::ButtonIcon::Circle,
        "Library",
        ui::COLOR_TEXT,
    ) + gap;
    screen.text(cx, CONTROLS_Y, "L/R Tabs", ui::COLOR_DIM, ui::COLOR_FOOTER);
}

fn queue_badge_colors(status: QueueStatus) -> (u32, u32) {
    match status {
        QueueStatus::Queued => (ui::rgb(24, 48, 100), ui::COLOR_NPS),
        QueueStatus::Connecting => (ui::rgb(48, 58, 88), ui::COLOR_WARN),
        QueueStatus::Downloading => (ui::rgb(22, 64, 120), ui::COLOR_ACCENT),
        QueueStatus::Ready => (ui::rgb(18, 72, 74), ui::COLOR_LOCAL),
        QueueStatus::Extracting => (ui::rgb(58, 40, 108), ui::rgb(190, 175, 255)),
        QueueStatus::Done => (ui::rgb(18, 72, 74), ui::COLOR_LOCAL),
        QueueStatus::Failed => (ui::rgb(80, 26, 32), ui::rgb(255, 150, 150)),
    }
}

fn draw_queue(
    screen: &Screen,
    library: &Library,
    queue: &[QueueItem],
    selected: usize,
    scroll: usize,
    highlight_fp: i32,
    anim_frame: u32,
    icons: &mut IconStore,
    queue_running: bool,
    toast: Option<&Toast>,
) {
    screen.draw_background(anim_frame as usize % ui::WIDTH, anim_frame);
    draw_header(
        screen,
        Page::Queue,
        library,
        queue,
        queue_running,
        anim_frame,
    );
    draw_filter_bar(
        screen,
        Page::Queue,
        library.storage_device,
        "",
        None,
        SortOrder::NameAsc,
        0,
        queue,
    );
    screen.fill_rounded_rect_alpha(
        4,
        LIST_PANEL_Y,
        472,
        LIST_PANEL_H,
        8,
        ui::rgb(5, 12, 26),
        152,
    );

    if queue.is_empty() {
        draw_empty_state(
            screen,
            "Download queue is empty",
            "Press Cross on NPS games in Library to queue them",
            "Downloads start automatically in the background",
            ui::COLOR_ACCENT,
        );
    } else {
        let end = (scroll + VISIBLE_ROWS).min(queue.len());
        for pos in scroll..end {
            let row = pos - scroll;
            if row % 2 == 1 {
                let y = LIST_Y + row * LINE_H;
                screen.fill_rect_alpha(10, y, 450, LINE_H, ui::rgb(255, 255, 255), 6);
            }
        }
        if selected < queue.len() {
            let max_row_fp = (VISIBLE_ROWS.saturating_sub(1) as i32) * 16;
            let row_fp = highlight_fp.clamp(0, max_row_fp);
            let card_y = (LIST_Y as i32 - 1 + row_fp * LINE_H as i32 / 16) as usize;
            screen.fill_rounded_rect_gradient(
                8,
                card_y,
                456,
                13,
                4,
                ui::rgb(55, 136, 236),
                ui::rgb(28, 82, 176),
            );
            let sheen = 18 + ((anim_frame as usize * 2) % 420);
            screen.fill_rect_alpha(sheen, card_y + 1, 30, 10, ui::rgb(255, 255, 255), 15);
            screen.fill_rounded_rect(
                11,
                card_y + 2,
                2,
                9,
                1,
                ui::pulse_color(ui::COLOR_ACCENT, ui::rgb(210, 246, 255), anim_frame),
            );
        }

        for (row, item) in queue[scroll..end].iter().enumerate() {
            let pos = scroll + row;
            let y = LIST_Y + row * LINE_H;
            let is_selected = pos == selected;
            let row_bg = ui::COLOR_PANEL;
            let title_fg = if is_selected {
                ui::COLOR_SELECTED_TEXT
            } else {
                ui::COLOR_TEXT
            };
            let (badge_bg, badge_fg) = queue_badge_colors(item.status);
            const QUEUE_BADGE_W: usize = 48;
            if is_selected {
                screen.fill_rounded_rect_alpha(
                    14,
                    y,
                    QUEUE_BADGE_W,
                    11,
                    3,
                    ui::rgb(255, 255, 255),
                    195,
                );
                let label = item.status_label();
                let lw = screen.text_width(label);
                screen.text(
                    14 + QUEUE_BADGE_W.saturating_sub(lw) / 2,
                    y,
                    label,
                    ui::rgb(18, 54, 120),
                    row_bg,
                );
            } else {
                screen.fill_rounded_rect(14, y, QUEUE_BADGE_W, 11, 3, badge_bg);
                let label = item.status_label();
                let lw = screen.text_width(label);
                screen.text(
                    14 + QUEUE_BADGE_W.saturating_sub(lw) / 2,
                    y,
                    label,
                    badge_fg,
                    row_bg,
                );
            }

            let icon =
                icons.get_or_request(&item.title_id, library.storage_device, None, !queue_running);
            draw_icon_slot(
                screen,
                66,
                y,
                icon,
                if item.status == QueueStatus::Done {
                    ui::COLOR_LOCAL
                } else {
                    ui::COLOR_NPS
                },
            );

            let (right, right_color) = match item.status {
                QueueStatus::Connecting => (String::from("waiting"), ui::COLOR_WARN),
                QueueStatus::Downloading => {
                    if item.total > 0 {
                        let pct = item.done.saturating_mul(100) / item.total;
                        if item.speed_bps > 0 {
                            (
                                format!("{}% {}", pct.min(100), human_rate_compact(item.speed_bps)),
                                ui::COLOR_ACCENT,
                            )
                        } else {
                            (format!("{}%", pct.min(100)), ui::COLOR_ACCENT)
                        }
                    } else {
                        (human_size(item.size), ui::COLOR_ACCENT)
                    }
                }
                QueueStatus::Extracting => {
                    if item.done > 0 {
                        (human_size(item.done), ui::rgb(190, 175, 255))
                    } else {
                        (String::from("working"), ui::rgb(190, 175, 255))
                    }
                }
                QueueStatus::Done => (String::from("100%"), ui::COLOR_LOCAL),
                QueueStatus::Failed => (String::from("error"), ui::rgb(255, 150, 150)),
                QueueStatus::Queued | QueueStatus::Ready => (human_size(item.size), ui::COLOR_DIM),
            };
            let right_w = screen.text_width(&right);
            let right_x = ui::WIDTH.saturating_sub(16 + right_w);
            let title_x = 81;
            draw_truncated(
                screen,
                title_x,
                y,
                &item.name,
                right_x.saturating_sub(6 + title_x),
                title_fg,
                row_bg,
            );
            let rc = if is_selected {
                ui::COLOR_SELECTED_TEXT
            } else {
                right_color
            };
            screen.text(right_x, y, &right, rc, row_bg);

            // Thin inline activity meter along the row bottom edge.
            if matches!(
                item.status,
                QueueStatus::Downloading | QueueStatus::Extracting
            ) {
                let track_x = 14;
                let track_y = y + 11;
                let track_w = 448;
                screen.fill_rect_alpha(track_x, track_y, track_w, 1, ui::rgb(5, 13, 28), 225);
                if item.status == QueueStatus::Downloading {
                    if item.total > 0 && item.done > 0 {
                        let fill = ((track_w as u64 * item.done.min(item.total)) / item.total)
                            .max(2) as usize;
                        screen.fill_rect(track_x, track_y, fill.min(track_w), 1, ui::COLOR_ACCENT);
                    }
                } else {
                    let segment = 96usize.min(track_w);
                    let travel = track_w - segment;
                    let pos = if travel > 0 {
                        (anim_frame as usize * 3) % (travel + 1)
                    } else {
                        0
                    };
                    screen.fill_rect(track_x + pos, track_y, segment, 1, ui::rgb(190, 175, 255));
                }
            }
        }

        if queue.len() > VISIBLE_ROWS {
            let track_x = 469;
            let track_y = LIST_Y + 2;
            let track_h = VISIBLE_ROWS * LINE_H - 6;
            screen.fill_rounded_rect_alpha(
                track_x,
                track_y,
                3,
                track_h,
                1,
                ui::rgb(255, 255, 255),
                22,
            );
            let thumb_h = ((track_h * VISIBLE_ROWS) / queue.len())
                .max(10)
                .min(track_h);
            let max_scroll = queue.len() - VISIBLE_ROWS;
            let thumb_y = track_y + (track_h - thumb_h) * scroll / max_scroll;
            screen.fill_rounded_rect(track_x, thumb_y, 3, thumb_h, 1, ui::COLOR_ACCENT);
        }
    }

    draw_footer_bg(screen);
    if let Some(toast) = toast {
        draw_toast_line(screen, toast);
    } else if let Some(item) = queue.get(selected) {
        let mut x = 10;
        screen.text(
            x,
            DETAIL_Y,
            &item.title_id,
            ui::COLOR_ACCENT,
            ui::COLOR_FOOTER,
        );
        x += screen.text_width(&item.title_id) + 7;
        if let Some(err) = &item.error {
            draw_truncated(
                screen,
                x,
                DETAIL_Y,
                err,
                ui::WIDTH.saturating_sub(10 + x),
                ui::rgb(255, 150, 150),
                ui::COLOR_FOOTER,
            );
        } else {
            let (stats, stats_color) = match item.status {
                QueueStatus::Downloading if item.speed_bps > 0 => (
                    if item.eta_secs > 0 {
                        format!(
                            "{}  ETA {}",
                            human_rate(item.speed_bps),
                            human_duration(item.eta_secs)
                        )
                    } else {
                        human_rate(item.speed_bps)
                    },
                    ui::COLOR_ACCENT,
                ),
                QueueStatus::Connecting => (String::from("Waiting for Wi-Fi..."), ui::COLOR_WARN),
                _ => (String::new(), ui::COLOR_DIM),
            };
            let stats_w = if stats.is_empty() {
                0
            } else {
                screen.text_width(&stats)
            };
            let stats_x = ui::WIDTH.saturating_sub(12 + stats_w);
            let name_max = if stats_w > 0 {
                stats_x.saturating_sub(6 + x)
            } else {
                ui::WIDTH.saturating_sub(10 + x)
            };
            draw_truncated(
                screen,
                x,
                DETAIL_Y,
                &item.name,
                name_max,
                ui::COLOR_DIM,
                ui::COLOR_FOOTER,
            );
            if !stats.is_empty() {
                screen.text(stats_x, DETAIL_Y, &stats, stats_color, ui::COLOR_FOOTER);
            }
        }
    } else {
        screen.text(
            10,
            DETAIL_Y,
            "Queue is empty",
            ui::COLOR_DIM,
            ui::COLOR_FOOTER,
        );
    }

    if let Some(item) = queue.get(selected) {
        let done_selected = item.status == QueueStatus::Done;
        let can_remove = status_removable(item.status);
        let has_finished = queue
            .iter()
            .any(|entry| matches!(entry.status, QueueStatus::Done | QueueStatus::Failed));
        let gap = 8;
        let mut cx = 10;
        let (action, action_color) = if done_selected {
            ("Launch", ui::COLOR_TEXT)
        } else if item.status == QueueStatus::Failed {
            ("Details", ui::COLOR_WARN)
        } else if queue_running {
            ("Running", ui::COLOR_DIM)
        } else {
            ("Start", ui::COLOR_TEXT)
        };
        cx = screen.button_hint(cx, CONTROLS_Y, ui::ButtonIcon::Cross, action, action_color) + gap;
        cx = screen.button_hint(
            cx,
            CONTROLS_Y,
            ui::ButtonIcon::Square,
            "Remove",
            if can_remove {
                ui::COLOR_TEXT
            } else {
                ui::COLOR_DIM
            },
        ) + gap;
        cx = screen.button_hint(
            cx,
            CONTROLS_Y,
            ui::ButtonIcon::Triangle,
            "Clear",
            if has_finished {
                ui::COLOR_TEXT
            } else {
                ui::COLOR_DIM
            },
        ) + gap;
        let circle_label = if queue_running { "Cancel" } else { "Library" };
        cx = screen.button_hint(
            cx,
            CONTROLS_Y,
            ui::ButtonIcon::Circle,
            circle_label,
            ui::COLOR_TEXT,
        ) + gap;
        screen.text(cx, CONTROLS_Y, "L/R Tabs", ui::COLOR_DIM, ui::COLOR_FOOTER);
    } else {
        let gap = 8;
        let mut cx = 10;
        cx = screen.button_hint(
            cx,
            CONTROLS_Y,
            ui::ButtonIcon::Circle,
            "Library",
            ui::COLOR_TEXT,
        ) + gap;
        screen.text(cx, CONTROLS_Y, "L/R Tabs", ui::COLOR_DIM, ui::COLOR_FOOTER);
    }
}

fn draw_launching_common(screen: &Screen, name: &str, path: &str) {
    screen.draw_background(0, 0);
    screen.fill_rect_alpha(0, 0, ui::WIDTH, ui::HEIGHT, ui::rgb(2, 6, 14), 55);

    let px = 80;
    let py = 88;
    let pw = 320;
    screen.fill_rounded_rect_alpha(px, py, pw, 96, 9, ui::rgb(6, 15, 32), 210);
    screen.fill_rounded_rect(px + 16, py + 14, 3, 14, 1, ui::COLOR_ACCENT);
    screen.text(
        px + 26,
        py + 12,
        "Launching...",
        ui::COLOR_ACCENT,
        ui::COLOR_BG,
    );
    draw_truncated(
        screen,
        px + 16,
        py + 34,
        name,
        pw - 32,
        ui::COLOR_TEXT,
        ui::COLOR_BG,
    );
    draw_truncated(
        screen,
        px + 16,
        py + 52,
        path,
        pw - 32,
        ui::COLOR_DIM,
        ui::COLOR_BG,
    );
    screen.fill_rounded_rect_gradient(
        px + 16,
        py + 76,
        pw - 32,
        3,
        2,
        ui::rgb(70, 170, 255),
        ui::rgb(124, 232, 214),
    );
}

fn draw_launching_local(screen: &Screen, name: &str, path: &str) {
    draw_launching_common(screen, name, path);
}

fn draw_failure(screen: &Screen, library: &Library, game: Option<&Game>, code: i32) {
    screen.draw_background(0, 0);
    screen.fill_rect_alpha(0, 0, ui::WIDTH, ui::HEIGHT, ui::rgb(26, 4, 12), 145);
    let px = 64;
    let py = 54;
    let pw = 352;
    screen.fill_rounded_rect_alpha(px, py, pw, 154, 9, ui::rgb(34, 9, 18), 220);
    screen.fill_rounded_rect(px + 16, py + 14, 3, 14, 1, ui::COLOR_WARN);
    screen.text(
        px + 26,
        py + 12,
        "Launch failed",
        ui::COLOR_WARN,
        ui::COLOR_ERROR_BG,
    );
    let message = format!("Error code 0x{:08X}", code as u32);
    screen.text(
        px + 16,
        py + 36,
        &message,
        ui::COLOR_TEXT,
        ui::COLOR_ERROR_BG,
    );
    if let Some(game) = game {
        draw_truncated(
            screen,
            px + 16,
            py + 56,
            library.text(game.name),
            pw - 32,
            ui::COLOR_TEXT,
            ui::COLOR_ERROR_BG,
        );
        draw_truncated(
            screen,
            px + 16,
            py + 73,
            library.text(game.path),
            pw - 32,
            ui::COLOR_DIM,
            ui::COLOR_ERROR_BG,
        );
    }
    screen.text(
        px + 16,
        py + 94,
        "ARK-4 required (SystemCtrlForUser)",
        ui::COLOR_DIM,
        ui::COLOR_ERROR_BG,
    );
    let label = "Back";
    let width = screen.button_hint_width(label);
    let hx = (ui::WIDTH - width) / 2;
    screen.button_hint(hx, py + 122, ui::ButtonIcon::Cross, label, ui::COLOR_TEXT);
}

fn draw_wrapped_text(
    screen: &Screen,
    x: usize,
    y: usize,
    max_width: usize,
    max_lines: usize,
    text: &str,
    fg: u32,
    bg: u32,
) {
    let mut line_start = 0usize;
    let mut line_no = 0usize;
    let mut line_y = y;
    while line_start < text.len() && line_no < max_lines {
        if text[line_start..].trim().is_empty() {
            break;
        }
        let mut fit_end = line_start;
        let mut last_space = None;
        for (offset, ch) in text[line_start..].char_indices() {
            let next = line_start + offset + ch.len_utf8();
            if screen.text_width(&text[line_start..next]) > max_width {
                break;
            }
            fit_end = next;
            if ch == ' ' || ch == '\t' {
                last_space = Some(next);
            }
        }
        if fit_end == line_start {
            break;
        }
        let mut line_end = fit_end;
        if fit_end < text.len() {
            if let Some(space) = last_space {
                if space > line_start {
                    line_end = space;
                }
            }
        }
        let piece = text[line_start..line_end].trim_end();
        screen.text(x, line_y, piece, fg, bg);
        line_start = line_end;
        while line_start < text.len() {
            let ch = text[line_start..].chars().next().unwrap_or('\0');
            if !ch.is_whitespace() {
                break;
            }
            line_start += ch.len_utf8();
        }
        line_y += LINE_H;
        line_no += 1;
    }
}

fn draw_task_error(screen: &Screen, item: &QueueItem) {
    screen.draw_background(0, 0);
    screen.fill_rect_alpha(0, 0, ui::WIDTH, ui::HEIGHT, ui::rgb(24, 4, 10), 125);

    let px = 42;
    let py = 38;
    let pw = 396;
    screen.fill_rounded_rect_alpha(px, py, pw, 170, 9, ui::rgb(30, 9, 18), 232);
    screen.fill_rounded_rect(px + 16, py + 14, 3, 14, 1, ui::COLOR_WARN);
    screen.text(
        px + 26,
        py + 12,
        "Task failed",
        ui::COLOR_WARN,
        ui::COLOR_ERROR_BG,
    );

    draw_truncated(
        screen,
        px + 16,
        py + 34,
        &item.name,
        pw - 32,
        ui::COLOR_TEXT,
        ui::COLOR_ERROR_BG,
    );
    let mut meta_x = px + 16;
    screen.text(
        meta_x,
        py + 50,
        &item.title_id,
        ui::COLOR_ACCENT,
        ui::COLOR_ERROR_BG,
    );
    meta_x += screen.text_width(&item.title_id) + 8;
    draw_truncated(
        screen,
        meta_x,
        py + 50,
        &item.url,
        pw.saturating_sub(32 + (meta_x - px)),
        ui::COLOR_DIM,
        ui::COLOR_ERROR_BG,
    );

    let error = item
        .error
        .as_deref()
        .unwrap_or("No error details were recorded.");
    draw_wrapped_text(
        screen,
        px + 16,
        py + 68,
        pw - 32,
        4,
        error,
        ui::COLOR_TEXT,
        ui::COLOR_ERROR_BG,
    );
    screen.text(
        px + 16,
        py + 126,
        "Check Wi-Fi and Memory Stick free space.",
        ui::COLOR_DIM,
        ui::COLOR_ERROR_BG,
    );
    screen.text(
        px + 16,
        py + 142,
        "Error log: cache/errors.log",
        ui::COLOR_DIM,
        ui::COLOR_ERROR_BG,
    );

    let gap = 20;
    let retry_w = screen.button_hint_width("Retry");
    let back_w = screen.button_hint_width("Back");
    let total = retry_w + gap + back_w;
    let mut hx = (ui::WIDTH.saturating_sub(total)) / 2;
    hx = screen.button_hint(hx, 222, ui::ButtonIcon::Cross, "Retry", ui::COLOR_TEXT) + gap;
    let _ = screen.button_hint(hx, 222, ui::ButtonIcon::Circle, "Back", ui::COLOR_TEXT);
}

fn apply_extraction_outcome(queue: &mut [QueueItem], index: usize, outcome: Outcome) {
    match outcome {
        Outcome::Done => {
            queue[index].status = QueueStatus::Done;
            queue[index].done = queue[index].size;
            queue[index].total = queue[index].size;
            queue[index].error = None;
        }
        Outcome::Canceled => {
            queue[index].status = QueueStatus::Queued;
            queue[index].done = 0;
            queue[index].total = 0;
            queue[index].error = None;
        }
        Outcome::Failed(failure) => {
            queue[index].status = QueueStatus::Failed;
            queue[index].done = 0;
            queue[index].total = 0;
            queue[index].error = Some(format!("Extraction: {failure}"));
        }
    }
}

fn append_error_log(storage: &str, title_id: &str, name: &str, detail: &str, error: &str) {
    let dir = download::cache_dir(storage);
    let _ = sysio::mkdir_all(&dir);
    let path = download::error_log_path(storage);
    if let Some(mut file) = File::append(&path) {
        let line = format!("[{title_id}] {name}\n  error: {error}\n  source: {detail}\n");
        let _ = file.write_all(line.as_bytes());
    }
}

fn record_failure_event(queue: &mut QueueShared, id: u32, storage: &str) {
    let Some(item) = queue.items.iter().find(|item| item.id == id) else {
        return;
    };
    let title_id = item.title_id.clone();
    let name = item.name.clone();
    let detail = item.url.clone();
    let error = item
        .error
        .clone()
        .unwrap_or_else(|| String::from("Unknown error"));
    queue.failure_generation = queue.failure_generation.wrapping_add(1);
    queue.last_failed_id = id;
    mark_queue_dirty(queue);
    append_error_log(storage, &title_id, &name, &detail, &error);
}

fn mark_item_failed(queue: &mut QueueShared, id: u32, storage: &str, message: String) {
    if let Some(item) = queue.items.iter_mut().find(|item| item.id == id) {
        item.status = QueueStatus::Failed;
        item.speed_bps = 0;
        item.eta_secs = 0;
        item.error = Some(message);
    }
    record_failure_event(queue, id, storage);
}

fn apply_extraction_by_id(queue: &mut QueueShared, id: u32, outcome: Outcome, storage: &str) {
    let Some(index) = find_item_index(queue, id) else {
        return;
    };
    let was_done = queue.items[index].status == QueueStatus::Done;
    apply_extraction_outcome(&mut queue.items, index, outcome);
    if queue.items[index].status == QueueStatus::Done && !was_done {
        queue.done_generation = queue.done_generation.wrapping_add(1);
    } else if queue.items[index].status == QueueStatus::Failed {
        record_failure_event(queue, id, storage);
    }
    mark_queue_dirty(queue);
}

fn fail_pending_queue(message: &str) {
    with_queue(|q| {
        for item in q.items.iter_mut() {
            if matches!(
                item.status,
                QueueStatus::Queued
                    | QueueStatus::Connecting
                    | QueueStatus::Ready
                    | QueueStatus::Downloading
                    | QueueStatus::Extracting
            ) {
                item.status = QueueStatus::Failed;
                item.speed_bps = 0;
                item.eta_secs = 0;
                item.done = 0;
                item.total = 0;
                item.error = Some(format!("Setup: {message}"));
                q.last_failed_id = item.id;
            }
        }
        if q.last_failed_id != 0 {
            q.failure_generation = q.failure_generation.wrapping_add(1);
        }
        mark_queue_dirty(q);
        q.running = false;
    });
}

/// Background queue manager. Downloads run here while the extraction worker
/// processes the previously downloaded PKG; the UI thread only observes the
/// shared queue, so browsing and animation stay responsive.
unsafe extern "C" fn queue_manager_entry(_args: usize, _argp: *mut c_void) -> i32 {
    let mut client: Option<HttpClient> = None;
    let mut worker = ExtractWorker::new();
    let mut active_extract: Option<u32> = None;
    let mut running_cleared = false;

    let storage = with_queue(|q| q.storage_device);
    let iso_dir = download::iso_dir(storage);
    if !sysio::mkdir_all(&iso_dir) {
        fail_pending_queue("Could not create ISO folder");
        QUEUE_CANCEL.store(false, Ordering::Relaxed);
        unsafe {
            sys::sceKernelExitDeleteThread(0);
        }
        return 0;
    }
    let cache_dir = download::cache_dir(storage);
    if !sysio::mkdir_all(&cache_dir) {
        fail_pending_queue("Could not create cache folder");
        QUEUE_CANCEL.store(false, Ordering::Relaxed);
        unsafe {
            sys::sceKernelExitDeleteThread(0);
        }
        return 0;
    }

    loop {
        if QUEUE_CANCEL.load(Ordering::Relaxed) {
            break;
        }

        // Reap or report progress from the extraction worker.
        if let Some(id) = active_extract {
            if worker.poll().is_some() {
                let outcome = worker.finish();
                active_extract = None;
                with_queue(|q| apply_extraction_by_id(q, id, outcome, storage));
            } else {
                let written = worker.written();
                with_queue(|q| {
                    if let Some(item) = q.items.iter_mut().find(|item| item.id == id) {
                        item.done = written;
                    }
                });
            }
        }

        // Start extracting the next downloaded PKG whenever the worker is free.
        if active_extract.is_none() {
            let ready = with_queue(|q| {
                q.items
                    .iter()
                    .find(|item| item.status == QueueStatus::Ready)
                    .map(|item| (item.id, item.title_id.clone(), item.size, q.storage_device))
            });
            if let Some((id, title_id, expected_size, storage)) = ready {
                let part = download::pkg_part_path(storage, &title_id);
                let temp = download::iso_temp_path(storage, &title_id);
                let final_iso = download::iso_path(storage, &title_id);
                if sysio::exists(&final_iso) {
                    let _ = sysio::remove(&part);
                    with_queue(|q| {
                        if let Some(item) = q.items.iter_mut().find(|item| item.id == id) {
                            item.status = QueueStatus::Done;
                            item.done = item.size;
                            item.total = item.size;
                            item.speed_bps = 0;
                            item.eta_secs = 0;
                            item.error = None;
                        }
                        q.done_generation = q.done_generation.wrapping_add(1);
                        mark_queue_dirty(q);
                    });
                } else if sysio::free_space(storage).is_some_and(|free| free < expected_size) {
                    let free = sysio::free_space(storage).unwrap_or(0);
                    with_queue(|q| {
                        mark_item_failed(
                            q,
                            id,
                            storage,
                            format!(
                                "Extraction: Not enough free space (need ~{}, free {})",
                                human_size_compact(expected_size),
                                human_size_compact(free)
                            ),
                        )
                    });
                } else if worker.start(&part, &temp, &final_iso) {
                    with_queue(|q| {
                        if let Some(item) = q.items.iter_mut().find(|item| item.id == id) {
                            item.status = QueueStatus::Extracting;
                            item.done = 0;
                            item.total = 0;
                            item.speed_bps = 0;
                            item.eta_secs = 0;
                            item.error = None;
                        }
                        mark_queue_dirty(q);
                    });
                    active_extract = Some(id);
                } else {
                    let _ = sysio::remove(&part);
                    with_queue(|q| {
                        mark_item_failed(
                            q,
                            id,
                            storage,
                            String::from("Extraction: Could not start extraction"),
                        )
                    });
                }
            }
        }

        // Pull the next queued download. Only this manager mutates active
        // download state, but the lock keeps UI snapshots consistent.
        let next = with_queue(|q| {
            let storage = q.storage_device;
            let item = q
                .items
                .iter_mut()
                .find(|item| item.status == QueueStatus::Queued)?;
            let id = item.id;
            let title_id = item.title_id.clone();
            let url = item.url.clone();
            let expected = item.size;
            item.status = QueueStatus::Connecting;
            item.done = 0;
            item.total = expected;
            item.speed_bps = 0;
            item.eta_secs = 0;
            item.error = None;
            mark_queue_dirty(q);
            Some((id, title_id, url, expected, storage))
        });

        if let Some((id, title_id, url, expected, storage)) = next {
            let part = download::pkg_part_path(storage, &title_id);
            if find_existing_iso(&title_id, storage).is_some() {
                let _ = sysio::remove(&part);
                with_queue(|q| {
                    if let Some(item) = q.items.iter_mut().find(|item| item.id == id) {
                        item.status = QueueStatus::Done;
                        item.done = item.size;
                        item.total = item.size;
                        item.speed_bps = 0;
                        item.eta_secs = 0;
                        item.error = None;
                    }
                    q.done_generation = q.done_generation.wrapping_add(1);
                    mark_queue_dirty(q);
                });
                continue;
            }
            let existing = if sysio::exists(&part) {
                sysio::file_size(&part).unwrap_or(0)
            } else {
                0
            };
            let plan = download::plan_resume(existing, expected);
            if matches!(plan, ResumePlan::Complete) {
                with_queue(|q| {
                    if let Some(item) = q.items.iter_mut().find(|item| item.id == id) {
                        item.status = QueueStatus::Ready;
                        item.done = expected;
                        item.total = expected;
                        item.speed_bps = 0;
                        item.eta_secs = 0;
                    }
                    mark_queue_dirty(q);
                });
                continue;
            }
            if matches!(plan, ResumePlan::Restart) {
                let _ = sysio::remove(&part);
            }
            if !url.starts_with("http://") {
                with_queue(|q| {
                    mark_item_failed(
                        q,
                        id,
                        storage,
                        String::from("Download: Only http:// NPS links are supported"),
                    )
                });
                continue;
            }
            if QUEUE_CANCEL.load(Ordering::Relaxed) {
                with_queue(|q| {
                    if let Some(item) = q.items.iter_mut().find(|item| item.id == id) {
                        item.status = QueueStatus::Queued;
                        item.speed_bps = 0;
                        item.eta_secs = 0;
                        item.error = None;
                    }
                    mark_queue_dirty(q);
                });
                break;
            }
            if client.is_none() {
                match HttpClient::new() {
                    Ok(new_client) => client = Some(new_client),
                    Err(err) => {
                        with_queue(|q| mark_item_failed(q, id, storage, format!("Network: {err}")));
                        break;
                    }
                }
            }
            let start_offset = if matches!(plan, ResumePlan::Restart) {
                0
            } else {
                existing
            };
            with_queue(|q| {
                if let Some(item) = q.items.iter_mut().find(|item| item.id == id) {
                    item.done = start_offset;
                    item.total = expected;
                }
            });

            let result = {
                let worker_ref = &worker;
                let extract_id = active_extract;
                let mut sample_time = now_us();
                let mut sample_done = start_offset;
                let mut speed_bps = 0u64;
                let mut on_network = |waiting: bool| {
                    with_queue(|q| {
                        if let Some(item) = q.items.iter_mut().find(|item| item.id == id) {
                            let next = if waiting {
                                QueueStatus::Connecting
                            } else {
                                QueueStatus::Downloading
                            };
                            if item.status != next {
                                item.status = next;
                                if waiting {
                                    item.speed_bps = 0;
                                    item.eta_secs = 0;
                                }
                            }
                        }
                    });
                };
                let mut on_progress = |done: u64, total: u64| -> bool {
                    let now = now_us();
                    let elapsed_us = (now.saturating_sub(sample_time)).max(0) as u64;
                    if elapsed_us >= 400_000 {
                        let delta = done.saturating_sub(sample_done);
                        if delta > 0 {
                            let instant = ((delta as u128 * 1_000_000u128)
                                / elapsed_us.max(1) as u128)
                                as u64;
                            speed_bps = if speed_bps == 0 {
                                instant
                            } else {
                                (speed_bps.saturating_mul(3).saturating_add(instant)) / 4
                            };
                        }
                        sample_time = now;
                        sample_done = done;
                    }
                    let eta = if speed_bps > 0 && total > done {
                        (total - done + speed_bps / 2) / speed_bps
                    } else {
                        0
                    };
                    let written = worker_ref.written();
                    with_queue(|q| {
                        if let Some(item) = q.items.iter_mut().find(|item| item.id == id) {
                            item.status = QueueStatus::Downloading;
                            item.done = done;
                            item.total = total;
                            item.speed_bps = speed_bps;
                            item.eta_secs = eta;
                        }
                        if let Some(extract_id) = extract_id {
                            if let Some(item) =
                                q.items.iter_mut().find(|item| item.id == extract_id)
                            {
                                item.done = written;
                            }
                        }
                    });
                    !QUEUE_CANCEL.load(Ordering::Relaxed)
                };
                let mut should_cancel = || QUEUE_CANCEL.load(Ordering::Relaxed);
                match client.as_ref() {
                    Some(http_client) => http_client.download_to_file(
                        &url,
                        &part,
                        expected,
                        &mut on_progress,
                        &mut should_cancel,
                        &mut on_network,
                    ),
                    None => Err(http::Error::Canceled),
                }
            };
            match result {
                Ok(()) => {
                    with_queue(|q| {
                        if let Some(item) = q.items.iter_mut().find(|item| item.id == id) {
                            item.status = QueueStatus::Ready;
                            item.done = expected;
                            item.total = expected;
                            item.speed_bps = 0;
                            item.eta_secs = 0;
                            item.error = None;
                        }
                        mark_queue_dirty(q);
                    });
                }
                Err(http::Error::Canceled) => {
                    let partial = if sysio::exists(&part) {
                        sysio::file_size(&part).unwrap_or(0)
                    } else {
                        0
                    };
                    with_queue(|q| {
                        if let Some(item) = q.items.iter_mut().find(|item| item.id == id) {
                            item.status = QueueStatus::Queued;
                            item.done = partial;
                            item.total = expected;
                            item.speed_bps = 0;
                            item.eta_secs = 0;
                            item.error = None;
                        }
                        mark_queue_dirty(q);
                    });
                    if !QUEUE_CANCEL.load(Ordering::Relaxed) {
                        with_queue(|q| {
                            mark_item_failed(q, id, storage, String::from("Download: canceled"))
                        });
                    }
                    continue;
                }
                Err(err) => {
                    let partial = if sysio::exists(&part) {
                        sysio::file_size(&part).unwrap_or(0)
                    } else {
                        0
                    };
                    with_queue(|q| {
                        if let Some(item) = q.items.iter_mut().find(|item| item.id == id) {
                            item.done = partial;
                            item.total = expected;
                        }
                        mark_item_failed(q, id, storage, format!("Download: {err}"));
                    });
                }
            }
            continue;
        }

        // No download to start. If an extraction is still running, keep
        // polling; otherwise finish once no queued work remains.
        if active_extract.is_none() {
            let stopped = with_queue(|q| {
                let has_work = q.items.iter().any(|item| {
                    matches!(
                        item.status,
                        QueueStatus::Queued
                            | QueueStatus::Connecting
                            | QueueStatus::Ready
                            | QueueStatus::Downloading
                            | QueueStatus::Extracting
                    )
                });
                if !has_work {
                    q.running = false;
                    true
                } else {
                    false
                }
            });
            if stopped {
                running_cleared = true;
                break;
            }
            continue;
        }
        unsafe {
            sys::sceKernelDelayThread(15_000);
        }
    }

    if !running_cleared {
        if let Some(id) = active_extract.take() {
            worker.cancel();
            let outcome = worker.finish();
            with_queue(|q| apply_extraction_by_id(q, id, outcome, storage));
        }
        with_queue(|q| {
            q.running = false;
        });
    }
    QUEUE_CANCEL.store(false, Ordering::Relaxed);
    unsafe {
        sys::sceKernelExitDeleteThread(0);
    }
    0
}

enum IconOutcome {
    Ready(Thumb),
    Missing,
    Retry,
}

fn fetch_remote_icon(
    url: &str,
    request: &IconRequest,
    client: &mut Option<HttpClient>,
) -> IconOutcome {
    let storage = request.storage;
    let title_id = request.key.as_str();
    if with_queue(|q| q.running) {
        return IconOutcome::Retry;
    }
    let cache_dir = icons::cache_dir(storage);
    if !sysio::mkdir_all(&cache_dir) {
        return IconOutcome::Missing;
    }
    let temp = icons::cache_temp_png_path(storage, title_id);
    let _ = sysio::remove(&temp);
    if client.is_none() {
        match HttpClient::new_icon() {
            Ok(new_client) => *client = Some(new_client),
            Err(_) => {
                return if with_queue(|q| q.running) {
                    IconOutcome::Retry
                } else {
                    IconOutcome::Missing
                };
            }
        }
    }

    let mut on_progress = |done: u64, _total: u64| -> bool {
        done <= icons::MAX_PNG_BYTES as u64 && !with_queue(|q| q.running)
    };
    let mut should_cancel = || with_queue(|q| q.running);
    let result = client.as_ref().map(|c| {
        c.download_to_file(
            url,
            &temp,
            0,
            &mut on_progress,
            &mut should_cancel,
            &mut |_| {},
        )
    });

    if !matches!(result, Some(Ok(()))) {
        let _ = sysio::remove(&temp);
        if with_queue(|q| q.running) {
            return IconOutcome::Retry;
        }
        return IconOutcome::Missing;
    }
    let thumb = icons::load_remote_png_file(&temp);
    let _ = sysio::remove(&temp);
    match thumb {
        Some(thumb) => {
            icons::save_thumb_cache(storage, title_id, &thumb);
            IconOutcome::Ready(thumb)
        }
        None => IconOutcome::Missing,
    }
}

fn process_icon_request(request: &IconRequest, client: &mut Option<HttpClient>) -> IconOutcome {
    let storage = request.storage;
    let title_id = request.key.as_str();

    if let Some(thumb) = icons::load_thumb_file(&icons::cache_thumb_path(storage, title_id)) {
        return IconOutcome::Ready(thumb);
    }
    if let Some(thumb) = icons::load_thumb_file(&icons::pack_thumb_path(storage, title_id)) {
        icons::save_thumb_cache(storage, title_id, &thumb);
        return IconOutcome::Ready(thumb);
    }
    if let Some(thumb) = icons::load_pack_png(storage, title_id) {
        icons::save_thumb_cache(storage, title_id, &thumb);
        return IconOutcome::Ready(thumb);
    }
    if let Some(local_iso) = request.local_iso {
        if let Some(thumb) = icons::load_iso_icon(local_iso.as_str()) {
            icons::save_thumb_cache(storage, title_id, &thumb);
            return IconOutcome::Ready(thumb);
        }
    }
    if let Some(url) = icons::remote_icon_url(storage, title_id) {
        return fetch_remote_icon(&url, request, client);
    }
    IconOutcome::Missing
}

/// Low-priority icon worker. It pauses while the download queue is active so
/// downloads and ISO extraction keep the PSP CPU and network stack.
unsafe extern "C" fn icon_worker_entry(_args: usize, _argp: *mut c_void) -> i32 {
    let mut client: Option<HttpClient> = None;
    loop {
        if with_queue(|q| q.running) {
            unsafe {
                sys::sceKernelDelayThread(25_000);
            }
            continue;
        }
        let Some(request) = with_queue(|q| q.icons.pop_request()) else {
            unsafe {
                sys::sceKernelDelayThread(25_000);
            }
            continue;
        };
        if with_queue(|q| q.running) {
            with_queue(|q| q.icons.requeue_front(request));
            unsafe {
                sys::sceKernelDelayThread(20_000);
            }
            continue;
        }
        match process_icon_request(&request, &mut client) {
            IconOutcome::Ready(thumb) => {
                let local_tried = request.local_iso.is_some();
                with_queue(|q| q.icons.complete(request.key, Some(thumb), local_tried));
            }
            IconOutcome::Missing => {
                let local_tried = request.local_iso.is_some();
                with_queue(|q| q.icons.complete(request.key, None, local_tried));
            }
            IconOutcome::Retry => {
                with_queue(|q| q.icons.requeue_front(request));
                unsafe {
                    sys::sceKernelDelayThread(20_000);
                }
                continue;
            }
        }
        unsafe {
            sys::sceKernelDelayThread(5_000);
        }
    }
}

fn spawn_icon_worker() -> bool {
    let id = unsafe {
        sys::sceKernelCreateThread(
            b"pkgp_icons\0".as_ptr(),
            icon_worker_entry,
            45,
            0x20000,
            sys::ThreadAttributes::USER | sys::ThreadAttributes::VFPU,
            ptr::null_mut(),
        )
    };
    if id.0 < 0 {
        return false;
    }
    let started = unsafe { sys::sceKernelStartThread(id, 0, ptr::null_mut()) };
    if started < 0 {
        unsafe {
            sys::sceKernelDeleteThread(id);
        }
        return false;
    }
    true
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

fn find_existing_iso(title_id: &str, storage: &str) -> Option<String> {
    for device in [storage, "ms0:", "ef0:"] {
        let path = download::iso_path(device, title_id);
        if sysio::exists(&path) {
            return Some(path);
        }
    }
    None
}

fn rebuild_after_query(
    library: &Library,
    query: &str,
    region_filter: Option<Region>,
) -> Vec<usize> {
    build_view(library, query, region_filter)
}

fn reload_library_preserving(
    library: &mut Library,
    sort: SortOrder,
    query: &str,
    region_filter: Option<Region>,
    visible: &mut Vec<usize>,
    selected: &mut usize,
    scroll: &mut usize,
    highlight_fp: &mut i32,
) {
    let previous_id = visible
        .get(*selected)
        .and_then(|&index| library.games.get(index))
        .and_then(|game| game.title_id)
        .map(|id| String::from(library.text(id)));
    let previous_path = visible
        .get(*selected)
        .and_then(|&index| library.games.get(index))
        .map(|game| String::from(library.text(game.path)));
    *library = load_library();
    sort_library(library, sort);
    *visible = build_view(library, query, region_filter);
    *selected = 0;
    if let Some(path) = previous_path.as_deref() {
        if let Some(pos) = visible.iter().position(|&index| {
            let game = &library.games[index];
            matches!(game.source, Source::Local) && library.text(game.path) == path
        }) {
            *selected = pos;
        } else if let Some(id) = previous_id.as_deref() {
            if let Some(pos) = visible.iter().position(|&index| {
                let game = &library.games[index];
                game.title_id.map(|id| library.text(id)) == Some(id)
            }) {
                *selected = pos;
            }
        }
    }
    if *selected >= visible.len() {
        *selected = visible.len().saturating_sub(1);
    }
    *scroll = 0;
    adjust_scroll(scroll, *selected, visible.len());
    *highlight_fp = (*selected).saturating_sub(*scroll) as i32 * 16;
}

fn rescan_library_with_catalog(
    screen: &Screen,
    library: &mut Library,
    sort: SortOrder,
    query: &str,
    region_filter: Option<Region>,
    visible: &mut Vec<usize>,
    selected: &mut usize,
    scroll: &mut usize,
    highlight_fp: &mut i32,
) -> (String, u32) {
    if !catalog_exists_any() {
        let device = detect_storage_device();
        match fetch_catalog(screen, device) {
            CatalogFetch::Fetched(count) => {
                reload_library_preserving(
                    library,
                    sort,
                    query,
                    region_filter,
                    visible,
                    selected,
                    scroll,
                    highlight_fp,
                );
                with_queue(|q| q.icons.retry_missing());
                (format!("Catalog fetched: {count} entries"), ui::COLOR_LOCAL)
            }
            CatalogFetch::Skipped => (String::from("Catalog fetch skipped"), ui::COLOR_DIM),
            CatalogFetch::Failed(message) => {
                library.catalog_error = Some(message);
                (String::from("Catalog fetch failed"), ui::COLOR_WARN)
            }
        }
    } else {
        reload_library_preserving(
            library,
            sort,
            query,
            region_filter,
            visible,
            selected,
            scroll,
            highlight_fp,
        );
        with_queue(|q| q.icons.retry_missing());
        (String::from("Library rescanned"), ui::COLOR_ACCENT)
    }
}

pub fn run() {
    unsafe {
        sys::sceCtrlSetSamplingCycle(0);
        sys::sceCtrlSetSamplingMode(sys::CtrlMode::Analog);
    }
    init_queue_sync();

    let screen = Screen::new();

    // First boot: fetch the official NoPayStation PSP catalog when no index exists.
    let mut startup_notice: Option<(String, u32)> = None;
    let mut startup_catalog_error: Option<String> = None;
    if !catalog_exists_any() {
        let device = detect_storage_device();
        loop {
            match fetch_catalog(&screen, device) {
                CatalogFetch::Fetched(count) => {
                    startup_notice =
                        Some((format!("Catalog fetched: {count} entries"), ui::COLOR_LOCAL));
                    break;
                }
                CatalogFetch::Skipped => {
                    startup_notice = Some((
                        String::from("Catalog skipped - Triangle retries"),
                        ui::COLOR_DIM,
                    ));
                    break;
                }
                CatalogFetch::Failed(message) => {
                    if catalog_failure_choice(&screen, &message) {
                        continue;
                    }
                    startup_notice = Some((
                        String::from("Catalog skipped - Triangle retries"),
                        ui::COLOR_WARN,
                    ));
                    startup_catalog_error = Some(message);
                    break;
                }
            }
        }
    }

    let mut library = load_library();
    if let Some(message) = startup_catalog_error {
        library.catalog_error = Some(message);
    }
    with_queue(|q| q.storage_device = library.storage_device);
    let (restored_queue, restored_pending) = restore_queue_from_disk(library.storage_device);
    spawn_icon_worker();
    if restored_queue > 0 {
        let queue_notice = if restored_pending > 0 || restored_queue > 0 {
            match start_queue_if_idle(&screen, library.storage_device, false) {
                QueueStart::Started => Some((
                    format!("Queue restored: {restored_queue} item(s) - resuming"),
                    ui::COLOR_ACCENT,
                )),
                QueueStart::NoSpace { need, free } => Some((
                    format!(
                        "Queue restored; need {} free {}",
                        human_size_compact(need),
                        human_size_compact(free)
                    ),
                    ui::COLOR_WARN,
                )),
                QueueStart::NoNetwork(message) => {
                    Some((format!("Queue restored - {message}"), ui::COLOR_WARN))
                }
                _ => Some((
                    format!("Queue restored: {restored_queue} item(s)"),
                    ui::COLOR_ACCENT,
                )),
            }
        } else {
            None
        };
        if startup_notice.is_none() {
            startup_notice = queue_notice;
        }
    }
    let mut query = String::new();
    let mut region_filter: Option<Region> = None;
    let mut sort = SortOrder::NameAsc;
    let mut visible = build_view(&library, &query, region_filter);
    let mut selected = 0usize;
    let mut scroll = 0usize;
    let mut highlight_fp = 0i32;
    let mut page = Page::Library;
    let mut queue_selected = 0usize;
    let mut queue_scroll = 0usize;
    let mut queue_highlight_fp = 0i32;
    let mut toast: Option<Toast> = startup_notice.map(|(text, color)| Toast {
        text,
        color,
        until: now_us() + 2_500_000,
    });
    let mut seen_done_generation = with_queue(|q| q.done_generation);
    let mut seen_failure_generation = with_queue(|q| q.failure_generation);
    let mut prev = sys::CtrlButtons::empty();
    let mut state = State::Normal;
    let mut redraw = true;
    let mut anim_frame: u32 = 0;
    let mut nav_repeat = NavRepeat::new();
    let mut last_present_us = now_us();

    loop {
        let now = read_buttons();
        let time = now_us();
        let mut changed = false;
        if toast.as_ref().is_some_and(|entry| time >= entry.until) {
            toast = None;
        }

        if let &State::TaskError(id) = &state {
            if just_pressed(now, prev, sys::CtrlButtons::CROSS) {
                match prompt_wifi_connection(&screen) {
                    Ok(true) => {
                        let name = with_queue(|q| {
                            let mut changed_queue = false;
                            let result =
                                if let Some(item) = q.items.iter_mut().find(|item| item.id == id) {
                                    if item.status == QueueStatus::Failed {
                                        item.status = QueueStatus::Queued;
                                        item.error = None;
                                        item.done = 0;
                                        item.total = item.size;
                                        item.speed_bps = 0;
                                        item.eta_secs = 0;
                                        changed_queue = true;
                                    }
                                    Some(item.name.clone())
                                } else {
                                    None
                                };
                            if changed_queue {
                                mark_queue_dirty(q);
                            }
                            result
                        });
                        if let Some(name) = name {
                            let started =
                                start_queue_if_idle(&screen, library.storage_device, false);
                            state = State::Normal;
                            page = Page::Queue;
                            match started {
                                QueueStart::Started => set_toast(
                                    &mut toast,
                                    format!("Retrying: {name}"),
                                    ui::COLOR_ACCENT,
                                ),
                                QueueStart::Running => set_toast(
                                    &mut toast,
                                    format!("Queued retry: {name}"),
                                    ui::COLOR_ACCENT,
                                ),
                                QueueStart::NoSpace { need, free } => set_toast(
                                    &mut toast,
                                    format!(
                                        "Not enough space: need {}, free {}",
                                        human_size_compact(need),
                                        human_size_compact(free)
                                    ),
                                    ui::COLOR_WARN,
                                ),
                                QueueStart::NoNetwork(message) => {
                                    set_toast(&mut toast, message, ui::COLOR_WARN)
                                }
                                QueueStart::Empty | QueueStart::Failed => set_toast(
                                    &mut toast,
                                    String::from("Could not start queue worker"),
                                    ui::COLOR_WARN,
                                ),
                            }
                        } else {
                            state = State::Normal;
                            page = Page::Queue;
                        }
                    }
                    Ok(false) => {
                        state = State::Normal;
                        page = Page::Queue;
                        set_toast(
                            &mut toast,
                            String::from("Wi-Fi connection canceled"),
                            ui::COLOR_WARN,
                        );
                    }
                    Err(message) => {
                        state = State::Normal;
                        page = Page::Queue;
                        set_toast(&mut toast, format!("Wi-Fi: {message}"), ui::COLOR_WARN);
                    }
                }
                changed = true;
            } else if just_pressed(now, prev, sys::CtrlButtons::CIRCLE)
                || just_pressed(now, prev, sys::CtrlButtons::TRIANGLE)
                || just_pressed(now, prev, sys::CtrlButtons::START)
            {
                state = State::Normal;
                page = Page::Queue;
                changed = true;
            }
        } else if !matches!(&state, State::Normal) {
            if just_pressed(now, prev, sys::CtrlButtons::CROSS)
                || just_pressed(now, prev, sys::CtrlButtons::CIRCLE)
                || just_pressed(now, prev, sys::CtrlButtons::TRIANGLE)
                || just_pressed(now, prev, sys::CtrlButtons::START)
            {
                state = State::Normal;
                changed = true;
            }
        } else {
            if just_pressed(now, prev, sys::CtrlButtons::LTRIGGER) {
                page = match page {
                    Page::Library => Page::Queue,
                    Page::Queue => Page::Search,
                    Page::Search => Page::Library,
                };
                changed = true;
            }
            if just_pressed(now, prev, sys::CtrlButtons::RTRIGGER) {
                page = match page {
                    Page::Library => Page::Search,
                    Page::Search => Page::Queue,
                    Page::Queue => Page::Library,
                };
                changed = true;
            }

            match page {
                Page::Library => {
                    if nav_repeat.pressed(now, prev, sys::CtrlButtons::UP, time) && selected > 0 {
                        selected -= 1;
                        changed = true;
                    }
                    if nav_repeat.pressed(now, prev, sys::CtrlButtons::DOWN, time)
                        && selected + 1 < visible.len()
                    {
                        selected += 1;
                        changed = true;
                    }
                    if nav_repeat.pressed(now, prev, sys::CtrlButtons::LEFT, time) {
                        selected = selected.saturating_sub(VISIBLE_ROWS);
                        changed = true;
                    }
                    if nav_repeat.pressed(now, prev, sys::CtrlButtons::RIGHT, time)
                        && !visible.is_empty()
                    {
                        let next = selected.saturating_add(VISIBLE_ROWS);
                        selected = if next < visible.len() {
                            next
                        } else {
                            visible.len() - 1
                        };
                        changed = true;
                    }
                    if just_pressed(now, prev, sys::CtrlButtons::SQUARE) {
                        sort = sort.next();
                        sort_library(&mut library, sort);
                        visible = rebuild_after_query(&library, &query, region_filter);
                        selected = 0;
                        scroll = 0;
                        highlight_fp = 0;
                        set_toast(
                            &mut toast,
                            format!("Sort: {}", sort.label()),
                            ui::COLOR_ACCENT,
                        );
                        changed = true;
                    }
                    if just_pressed(now, prev, sys::CtrlButtons::SELECT) {
                        region_filter = next_region_filter(region_filter);
                        visible = rebuild_after_query(&library, &query, region_filter);
                        selected = 0;
                        scroll = 0;
                        highlight_fp = 0;
                        set_toast(
                            &mut toast,
                            format!("Region: {}", region_filter_label(region_filter)),
                            ui::COLOR_ACCENT,
                        );
                        changed = true;
                    }
                    if just_pressed(now, prev, sys::CtrlButtons::TRIANGLE) {
                        let (message, color) = rescan_library_with_catalog(
                            &screen,
                            &mut library,
                            sort,
                            &query,
                            region_filter,
                            &mut visible,
                            &mut selected,
                            &mut scroll,
                            &mut highlight_fp,
                        );
                        set_toast(&mut toast, message, color);
                        changed = true;
                    }
                    if just_pressed(now, prev, sys::CtrlButtons::CROSS) {
                        changed = true;
                        if let Some(&game_index) = visible.get(selected) {
                            let game = library.games[game_index];
                            if game.install_kind == Some(InstallKind::Iso) {
                                let path = String::from(library.text(game.install_path));
                                let name = String::from(library.text(game.name));
                                draw_launching_local(&screen, &name, &path);
                                screen.present();
                                let title_id = game.title_id.map(|id| library.text(id));
                                let code =
                                    systemctrl::launch_iso(&path, game.has_eboot_old, title_id);
                                state = State::LaunchFailed(code);
                            } else if game.install_kind == Some(InstallKind::Pbp) {
                                set_toast(
                                    &mut toast,
                                    String::from("Installed EBOOT - launch it from the PSP XMB"),
                                    ui::COLOR_DIM,
                                );
                            } else if let Source::Nps { url } = game.source {
                                let title_id = game
                                    .title_id
                                    .map(|id| String::from(library.text(id)))
                                    .unwrap_or_default();
                                if title_id.is_empty() {
                                    continue;
                                }
                                let existing_status = with_queue(|q| {
                                    q.items
                                        .iter()
                                        .find(|item| item.title_id == title_id)
                                        .map(|item| item.status)
                                });
                                if let Some(status) = existing_status {
                                    if status_removable(status) {
                                        let len = with_queue(|q| {
                                            q.items.retain(|item| item.title_id != title_id);
                                            mark_queue_dirty(q);
                                            q.items.len()
                                        });
                                        if queue_selected >= len {
                                            queue_selected = len.saturating_sub(1);
                                        }
                                        adjust_scroll(&mut queue_scroll, queue_selected, len);
                                        set_toast(
                                            &mut toast,
                                            format!("Removed: {}", library.text(game.name)),
                                            ui::COLOR_ACCENT,
                                        );
                                    } else {
                                        set_toast(
                                            &mut toast,
                                            String::from("Active transfer - open Queue tab"),
                                            ui::COLOR_WARN,
                                        );
                                    }
                                } else {
                                    if let Some((need, free)) = space_preflight(
                                        library.storage_device,
                                        Some((&title_id, game.size)),
                                    ) {
                                        set_toast(
                                            &mut toast,
                                            format!(
                                                "Not enough space: need {}, free {}",
                                                human_size_compact(need),
                                                human_size_compact(free)
                                            ),
                                            ui::COLOR_WARN,
                                        );
                                    } else {
                                        let running = with_queue(|q| q.running);
                                        let network = if running {
                                            Ok(true)
                                        } else {
                                            prompt_wifi_connection(&screen)
                                        };
                                        match network {
                                            Ok(true) => {
                                                let item = QueueItem {
                                                    id: 0,
                                                    title_id,
                                                    name: String::from(library.text(game.name)),
                                                    url: String::from(library.text(url)),
                                                    size: game.size,
                                                    status: QueueStatus::Queued,
                                                    done: 0,
                                                    total: game.size,
                                                    speed_bps: 0,
                                                    eta_secs: 0,
                                                    error: None,
                                                };
                                                if push_queue_item(item, library.storage_device) {
                                                    set_toast(
                                                        &mut toast,
                                                        format!(
                                                            "Queued: {}",
                                                            library.text(game.name)
                                                        ),
                                                        ui::COLOR_ACCENT,
                                                    );
                                                } else {
                                                    set_toast(
                                                        &mut toast,
                                                        String::from("Queue is full (32 items)"),
                                                        ui::COLOR_WARN,
                                                    );
                                                }
                                            }
                                            Ok(false) => set_toast(
                                                &mut toast,
                                                String::from("Wi-Fi connection canceled"),
                                                ui::COLOR_WARN,
                                            ),
                                            Err(message) => set_toast(
                                                &mut toast,
                                                format!("Wi-Fi: {message}"),
                                                ui::COLOR_WARN,
                                            ),
                                        }
                                    }
                                }
                            }
                        }
                    }
                    if just_pressed(now, prev, sys::CtrlButtons::CIRCLE) && !query.is_empty() {
                        page = Page::Search;
                        changed = true;
                    }
                    adjust_scroll(&mut scroll, selected, visible.len());
                }
                Page::Search => {
                    if just_pressed(now, prev, sys::CtrlButtons::CROSS) {
                        screen.prepare_dialog_overlay();
                        match osk::prompt(&query, screen.displayed_ptr()) {
                            OskOutcome::Accepted(text) => {
                                query = text;
                                visible = rebuild_after_query(&library, &query, region_filter);
                                selected = 0;
                                scroll = 0;
                                highlight_fp = 0;
                                page = Page::Library;
                                if query.is_empty() {
                                    set_toast(
                                        &mut toast,
                                        String::from("Search cleared"),
                                        ui::COLOR_ACCENT,
                                    );
                                } else {
                                    set_toast(
                                        &mut toast,
                                        format!("Search: {}", query),
                                        ui::COLOR_ACCENT,
                                    );
                                }
                                changed = true;
                            }
                            OskOutcome::Cancelled => {
                                changed = true;
                            }
                            OskOutcome::Failed => {
                                set_toast(
                                    &mut toast,
                                    String::from("PSP keyboard unavailable"),
                                    ui::COLOR_WARN,
                                );
                                changed = true;
                            }
                        }
                    }
                    if just_pressed(now, prev, sys::CtrlButtons::SQUARE) {
                        if !query.is_empty() {
                            query.clear();
                            visible = rebuild_after_query(&library, &query, region_filter);
                            selected = 0;
                            scroll = 0;
                            highlight_fp = 0;
                            set_toast(&mut toast, String::from("Search cleared"), ui::COLOR_ACCENT);
                            changed = true;
                        }
                    }
                    if just_pressed(now, prev, sys::CtrlButtons::TRIANGLE) {
                        let (message, color) = rescan_library_with_catalog(
                            &screen,
                            &mut library,
                            sort,
                            &query,
                            region_filter,
                            &mut visible,
                            &mut selected,
                            &mut scroll,
                            &mut highlight_fp,
                        );
                        set_toast(&mut toast, message, color);
                        changed = true;
                    }
                    if just_pressed(now, prev, sys::CtrlButtons::CIRCLE) {
                        page = Page::Library;
                        changed = true;
                    }
                }
                Page::Queue => {
                    let queue_len = with_queue(|q| q.items.len());
                    if queue_len == 0 {
                        queue_selected = 0;
                        queue_scroll = 0;
                    } else if queue_selected >= queue_len {
                        queue_selected = queue_len - 1;
                    }
                    if nav_repeat.pressed(now, prev, sys::CtrlButtons::UP, time)
                        && queue_selected > 0
                    {
                        queue_selected -= 1;
                        changed = true;
                    }
                    if nav_repeat.pressed(now, prev, sys::CtrlButtons::DOWN, time)
                        && queue_selected + 1 < queue_len
                    {
                        queue_selected += 1;
                        changed = true;
                    }
                    if nav_repeat.pressed(now, prev, sys::CtrlButtons::LEFT, time) {
                        queue_selected = queue_selected.saturating_sub(VISIBLE_ROWS);
                        changed = true;
                    }
                    if nav_repeat.pressed(now, prev, sys::CtrlButtons::RIGHT, time) && queue_len > 0
                    {
                        let next = queue_selected.saturating_add(VISIBLE_ROWS);
                        queue_selected = if next < queue_len {
                            next
                        } else {
                            queue_len - 1
                        };
                        changed = true;
                    }
                    if just_pressed(now, prev, sys::CtrlButtons::SQUARE) {
                        let (new_len, removed, active) = with_queue(|q| {
                            let mut removed = false;
                            let mut active = false;
                            if queue_selected < q.items.len() {
                                let status = q.items[queue_selected].status;
                                if status_removable(status) {
                                    q.items.remove(queue_selected);
                                    mark_queue_dirty(q);
                                    removed = true;
                                } else {
                                    active = true;
                                }
                            }
                            (q.items.len(), removed, active)
                        });
                        if queue_selected >= new_len {
                            queue_selected = new_len.saturating_sub(1);
                        }
                        if removed {
                            set_toast(
                                &mut toast,
                                String::from("Removed from queue"),
                                ui::COLOR_ACCENT,
                            );
                        } else if active {
                            set_toast(
                                &mut toast,
                                String::from("Cannot remove an active item"),
                                ui::COLOR_WARN,
                            );
                        }
                        changed = true;
                    }
                    if just_pressed(now, prev, sys::CtrlButtons::TRIANGLE) {
                        let (new_len, cleared) = with_queue(|q| {
                            let before = q.items.len();
                            q.items.retain(|item| {
                                !matches!(item.status, QueueStatus::Done | QueueStatus::Failed)
                            });
                            if q.items.len() != before {
                                mark_queue_dirty(q);
                            }
                            (q.items.len(), before - q.items.len())
                        });
                        if queue_selected >= new_len {
                            queue_selected = new_len.saturating_sub(1);
                        }
                        if cleared > 0 {
                            let suffix = if cleared == 1 { "" } else { "s" };
                            set_toast(
                                &mut toast,
                                format!("Cleared {cleared} finished item{suffix}"),
                                ui::COLOR_ACCENT,
                            );
                        } else {
                            set_toast(
                                &mut toast,
                                String::from("Nothing finished to clear"),
                                ui::COLOR_DIM,
                            );
                        }
                        changed = true;
                    }
                    if just_pressed(now, prev, sys::CtrlButtons::CROSS) {
                        let selected_item = with_queue(|q| {
                            q.items.get(queue_selected).map(|item| {
                                (
                                    item.id,
                                    item.status,
                                    item.title_id.clone(),
                                    item.name.clone(),
                                )
                            })
                        });
                        if let Some((id, status, title_id, name)) = selected_item {
                            if status == QueueStatus::Failed {
                                state = State::TaskError(id);
                                page = Page::Queue;
                                changed = true;
                            } else if status == QueueStatus::Done {
                                if let Some(path) =
                                    find_existing_iso(&title_id, library.storage_device)
                                {
                                    draw_launching_local(&screen, &name, &path);
                                    screen.present();
                                    let code =
                                        systemctrl::launch_iso(&path, false, Some(&title_id));
                                    state = State::LaunchFailed(code);
                                    changed = true;
                                } else {
                                    with_queue(|q| {
                                        mark_item_failed(
                                            q,
                                            id,
                                            library.storage_device,
                                            String::from("Launch: ISO image is missing"),
                                        );
                                    });
                                    set_toast(
                                        &mut toast,
                                        String::from("ISO image is missing"),
                                        ui::COLOR_WARN,
                                    );
                                    changed = true;
                                }
                            } else {
                                match start_queue_if_idle(&screen, library.storage_device, true) {
                                    QueueStart::Started => set_toast(
                                        &mut toast,
                                        String::from("Queue started"),
                                        ui::COLOR_ACCENT,
                                    ),
                                    QueueStart::NoSpace { need, free } => set_toast(
                                        &mut toast,
                                        format!(
                                            "Not enough space: need {}, free {}",
                                            human_size_compact(need),
                                            human_size_compact(free)
                                        ),
                                        ui::COLOR_WARN,
                                    ),
                                    QueueStart::NoNetwork(message) => {
                                        set_toast(&mut toast, message, ui::COLOR_WARN)
                                    }
                                    QueueStart::Failed => set_toast(
                                        &mut toast,
                                        String::from("Could not start queue worker"),
                                        ui::COLOR_WARN,
                                    ),
                                    QueueStart::Running | QueueStart::Empty => {}
                                }
                                changed = true;
                            }
                        }
                    }
                    if just_pressed(now, prev, sys::CtrlButtons::CIRCLE) {
                        let running = with_queue(|q| q.running);
                        if running {
                            QUEUE_CANCEL.store(true, Ordering::Relaxed);
                            set_toast(
                                &mut toast,
                                String::from("Cancelling active transfers..."),
                                ui::COLOR_WARN,
                            );
                        } else {
                            page = Page::Library;
                        }
                        changed = true;
                    }
                    let queue_len = with_queue(|q| q.items.len());
                    adjust_scroll(&mut queue_scroll, queue_selected, queue_len);
                }
            }
        }

        flush_queue_save();

        let generation = with_queue(|q| q.done_generation);
        if generation != seen_done_generation {
            let newly_done = generation.wrapping_sub(seen_done_generation);
            seen_done_generation = generation;
            reload_library_preserving(
                &mut library,
                sort,
                &query,
                region_filter,
                &mut visible,
                &mut selected,
                &mut scroll,
                &mut highlight_fp,
            );
            with_queue(|q| q.icons.retry_missing());
            let message = if newly_done > 1 {
                format!("{newly_done} ISOs ready")
            } else {
                String::from("Download complete - ISO ready")
            };
            set_toast(&mut toast, message, ui::COLOR_LOCAL);
            changed = true;
        }

        let failure_gen = with_queue(|q| q.failure_generation);
        if failure_gen != seen_failure_generation {
            seen_failure_generation = failure_gen;
            let failed_name = with_queue(|q| {
                q.items
                    .iter()
                    .find(|item| item.id == q.last_failed_id)
                    .map(|item| item.name.clone())
            });
            if let Some(name) = failed_name {
                set_toast(
                    &mut toast,
                    format!("Failed: {name} - open Queue for details"),
                    ui::COLOR_WARN,
                );
            }
            changed = true;
        }

        let animating = matches!(&state, State::Normal);
        if animating {
            let library_target = (selected.saturating_sub(scroll) as i32) * 16;
            highlight_fp = animate_row_highlight(highlight_fp, library_target);
            let queue_target = (queue_selected.saturating_sub(queue_scroll) as i32) * 16;
            queue_highlight_fp = animate_row_highlight(queue_highlight_fp, queue_target);
        }

        if changed {
            redraw = true;
        }
        // While the background manager and extractor use the single PSP CPU,
        // pace decorative redraws at ~30 fps. Input-driven redraws stay prompt.
        let queue_running_now = if animating {
            with_queue(|q| q.running)
        } else {
            false
        };
        let paced_animation =
            animating && (!queue_running_now || time.saturating_sub(last_present_us) >= 33_000);
        let did_draw = redraw || paced_animation;
        if did_draw {
            match &state {
                State::Normal => {
                    let queue_lock = QueueLock::acquire();
                    let QueueShared {
                        items,
                        icons,
                        running,
                        ..
                    } = queue_lock.get();
                    let queue_running = *running;
                    match page {
                        Page::Library => draw_library(
                            &screen,
                            &library,
                            &visible,
                            selected,
                            scroll,
                            highlight_fp,
                            anim_frame,
                            &query,
                            region_filter,
                            sort,
                            items,
                            icons,
                            queue_running,
                            toast.as_ref(),
                        ),
                        Page::Search => draw_search(
                            &screen,
                            &library,
                            &visible,
                            &query,
                            anim_frame,
                            items,
                            icons,
                            queue_running,
                            toast.as_ref(),
                        ),
                        Page::Queue => draw_queue(
                            &screen,
                            &library,
                            items,
                            queue_selected,
                            queue_scroll,
                            queue_highlight_fp,
                            anim_frame,
                            icons,
                            queue_running,
                            toast.as_ref(),
                        ),
                    }
                }
                State::LaunchFailed(code) => {
                    let game = visible
                        .get(selected)
                        .and_then(|&index| library.games.get(index));
                    draw_failure(&screen, &library, game, *code);
                }
                State::TaskError(id) => {
                    let queue_lock = QueueLock::acquire();
                    let queue = queue_lock.get();
                    if let Some(item) = queue.items.iter().find(|item| item.id == *id) {
                        draw_task_error(&screen, item);
                    }
                }
            }
            screen.present();
            redraw = false;
            last_present_us = now_us();
        } else if queue_running_now {
            unsafe {
                sys::sceKernelDelayThread(8_000);
            }
        } else {
            screen.wait_vblank();
        }
        if animating && did_draw {
            anim_frame = anim_frame.wrapping_add(1);
        }
        prev = now;
    }
}
