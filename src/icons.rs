//! On-device game-icon storage and local thumbnail sources.
//!
//! The UI only sees tiny 14×14 RGBA thumbnails. Expensive work (PNG decoding,
//! ISO icon extraction and optional HTTP fetching) happens in a low-priority
//! worker thread and is deferred while the download queue is active, so the
//! queue manager and extractor keep priority.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use pkgp::download;
use pkgp::iso9660;
use pkgp::png::{self, THUMB_BYTES, Thumb};

use crate::sysio::{self, File};

/// Largest PNG accepted as an icon/cover source.
pub const MAX_PNG_BYTES: usize = 256 * 1024;
const MAX_KEY_BYTES: usize = 15;
const MAX_PATH_BYTES: usize = 180;
const MAX_ICONS: usize = 64;
const MAX_REQUESTS: usize = 64;
const MAX_CONFIG_BYTES: usize = 512;
const MAX_URL_BYTES: usize = 1800;

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct IconKey {
    bytes: [u8; 16],
    len: u8,
}

impl IconKey {
    pub fn new(text: &str) -> Option<Self> {
        // Canonicalize without allocating: this runs for every visible row.
        let mut key = [0u8; 16];
        let mut len = 0usize;
        for ch in text.chars().take(32) {
            let byte = if ch.is_ascii_alphanumeric() {
                ch.to_ascii_uppercase() as u8
            } else if ch == '-' {
                continue;
            } else {
                b'_'
            };
            if len >= MAX_KEY_BYTES {
                return None;
            }
            key[len] = byte;
            len += 1;
        }
        if len == 0 {
            return None;
        }
        Some(Self {
            bytes: key,
            len: len as u8,
        })
    }

    pub fn as_str(&self) -> &str {
        core::str::from_utf8(&self.bytes[..self.len as usize]).unwrap_or("")
    }
}

#[derive(Clone, Copy)]
pub struct IconPath {
    bytes: [u8; MAX_PATH_BYTES],
    len: u16,
}

impl IconPath {
    pub fn new(path: &str) -> Option<Self> {
        let bytes = path.as_bytes();
        if bytes.is_empty() || bytes.len() > MAX_PATH_BYTES {
            return None;
        }
        let mut out = [0u8; MAX_PATH_BYTES];
        out[..bytes.len()].copy_from_slice(bytes);
        Some(Self {
            bytes: out,
            len: bytes.len() as u16,
        })
    }

    pub fn as_str(&self) -> &str {
        core::str::from_utf8(&self.bytes[..self.len as usize]).unwrap_or("")
    }
}

#[derive(Clone, Copy)]
pub struct IconRequest {
    pub key: IconKey,
    pub storage: &'static str,
    pub local_iso: Option<IconPath>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum EntryState {
    Pending,
    Ready,
    Missing,
}

struct IconEntry {
    key: IconKey,
    state: EntryState,
    pixels: Thumb,
    used: u32,
    local_tried: bool,
}

/// Thread-shared icon cache; callers protect it with the application lock.
pub struct IconStore {
    entries: Vec<IconEntry>,
    requests: Vec<IconRequest>,
    clock: u32,
}

impl IconStore {
    pub const fn new() -> Self {
        Self {
            entries: Vec::new(),
            requests: Vec::new(),
            clock: 0,
        }
    }

    /// Returns a ready thumbnail, or queues a low-priority fetch/decode.
    ///
    /// `local_iso` is provided for local disc images so `ICON0.PNG` can be
    /// extracted from the image without needing an icon pack.
    pub fn get_or_request(
        &mut self,
        title_id: &str,
        storage: &'static str,
        local_iso: Option<&str>,
        allow_request: bool,
    ) -> Option<&Thumb> {
        let key = IconKey::new(title_id)?;
        self.clock = self.clock.wrapping_add(1);
        let now = self.clock;
        let local_path = local_iso.and_then(IconPath::new);

        if let Some(pos) = self.entries.iter().position(|entry| entry.key == key) {
            self.entries[pos].used = now;
            let state = self.entries[pos].state;
            if state == EntryState::Pending {
                if let Some(request) = self.requests.iter_mut().find(|r| r.key == key) {
                    request.storage = storage;
                    if request.local_iso.is_none() && local_path.is_some() {
                        request.local_iso = local_path;
                    }
                }
            } else if state == EntryState::Missing
                && allow_request
                && local_path.is_some()
                && !self.entries[pos].local_tried
                && self.requests.len() < MAX_REQUESTS
                && !self.requests.iter().any(|r| r.key == key)
            {
                // A queue row can ask first without an ISO path; once the
                // matching local ISO is visible, retry its ICON0.PNG source.
                self.entries[pos].state = EntryState::Pending;
                self.requests.push(IconRequest {
                    key,
                    storage,
                    local_iso: local_path,
                });
            }
            return (state == EntryState::Ready).then_some(&self.entries[pos].pixels);
        }
        if !allow_request {
            return None;
        }

        if self.requests.len() >= MAX_REQUESTS {
            return None;
        }
        if self.entries.len() >= MAX_ICONS {
            let victim = self
                .entries
                .iter()
                .enumerate()
                .filter(|(_, entry)| entry.state != EntryState::Pending)
                .min_by_key(|(_, entry)| entry.used)
                .map(|(index, _)| index);
            let Some(victim) = victim else {
                return None;
            };
            let removed = self.entries.remove(victim).key;
            self.requests.retain(|request| request.key != removed);
        }

        self.entries.push(IconEntry {
            key,
            state: EntryState::Pending,
            pixels: [0u8; THUMB_BYTES],
            used: now,
            local_tried: false,
        });
        self.requests.push(IconRequest {
            key,
            storage,
            local_iso: local_path,
        });
        None
    }

    pub fn pop_request(&mut self) -> Option<IconRequest> {
        if self.requests.is_empty() {
            None
        } else {
            Some(self.requests.remove(0))
        }
    }

    pub fn requeue_front(&mut self, request: IconRequest) {
        if self.requests.len() >= MAX_REQUESTS {
            // Drop the pending entry so a later UI pass can request it again.
            self.entries
                .retain(|entry| !(entry.key == request.key && entry.state == EntryState::Pending));
            return;
        }
        if !self.requests.iter().any(|r| r.key == request.key) {
            self.requests.insert(0, request);
        }
    }

    pub fn complete(&mut self, key: IconKey, thumb: Option<Thumb>, local_tried: bool) {
        self.clock = self.clock.wrapping_add(1);
        if let Some(entry) = self.entries.iter_mut().find(|entry| entry.key == key) {
            match thumb {
                Some(pixels) => {
                    entry.pixels = pixels;
                    entry.state = EntryState::Ready;
                }
                None => {
                    entry.state = EntryState::Missing;
                }
            }
            entry.used = self.clock;
            entry.local_tried = local_tried;
        }
    }

    /// Clears negative results after a rescan or when newly installed ISOs may
    /// now provide an `ICON0.PNG`.
    pub fn retry_missing(&mut self) {
        self.entries
            .retain(|entry| entry.state != EntryState::Missing);
    }
}

fn device_root(device: &str) -> &str {
    device.trim_end_matches('/')
}

pub fn cache_dir(device: &str) -> String {
    format!("{}/{}/icons", device_root(device), download::CACHE_DIR)
}

pub fn pack_dir(device: &str) -> String {
    format!("{}/{}/icons", device_root(device), download::APP_DIR)
}

pub fn config_path(device: &str) -> String {
    format!("{}/{}/icons.txt", device_root(device), download::APP_DIR)
}

fn stem(title_id: &str) -> String {
    download::icon_stem(title_id)
}

pub fn cache_thumb_path(device: &str, title_id: &str) -> String {
    format!("{}/{}.thumb", cache_dir(device), stem(title_id))
}

pub fn cache_temp_png_path(device: &str, title_id: &str) -> String {
    format!("{}/{}.png.part", cache_dir(device), stem(title_id))
}

pub fn pack_thumb_path(device: &str, title_id: &str) -> String {
    format!("{}/{}.thumb", pack_dir(device), stem(title_id))
}

pub fn pack_png_path(device: &str, title_id: &str) -> String {
    format!("{}/{}.png", pack_dir(device), stem(title_id))
}

fn read_file_limited(path: &str, max_len: usize) -> Option<Vec<u8>> {
    let size = sysio::file_size(path)?;
    if size > max_len as u64 {
        return None;
    }
    let mut file = File::open(path)?;
    let mut bytes = Vec::with_capacity(size as usize);
    if !file.read_to_end(&mut bytes) || bytes.len() > max_len {
        return None;
    }
    Some(bytes)
}

pub fn load_thumb_file(path: &str) -> Option<Thumb> {
    let bytes = read_file_limited(path, png::THUMB_CACHE_BYTES)?;
    png::decode_thumb_cache(&bytes)
}

pub fn save_thumb_cache(device: &str, title_id: &str, thumb: &Thumb) -> bool {
    let dir = cache_dir(device);
    if !sysio::mkdir_all(&dir) {
        return false;
    }
    let final_path = cache_thumb_path(device, title_id);
    let temp_path = format!("{final_path}.tmp");
    let Some(mut file) = File::create(&temp_path) else {
        return false;
    };
    let encoded = png::encode_thumb_cache(thumb);
    let ok = file.write_all(&encoded);
    drop(file);
    if !ok {
        let _ = sysio::remove(&temp_path);
        return false;
    }
    if !sysio::rename(&temp_path, &final_path) {
        let _ = sysio::remove(&temp_path);
        return false;
    }
    true
}

pub fn load_pack_png(device: &str, title_id: &str) -> Option<Thumb> {
    let path = pack_png_path(device, title_id);
    let data = read_file_limited(&path, MAX_PNG_BYTES)?;
    png::decode_thumbnail(&data).ok()
}

pub fn load_remote_png_file(path: &str) -> Option<Thumb> {
    let data = read_file_limited(path, MAX_PNG_BYTES)?;
    png::decode_thumbnail(&data).ok()
}

/// Reads `ICON0.PNG` out of a plain ISO 9660 image.
pub fn load_iso_icon(path: &str) -> Option<Thumb> {
    let file = File::open(path)?;
    let pvd = iso9660::read_primary_volume(&file).ok()?;
    let root = iso9660::root_directory(&pvd)?;
    let psp_game = iso9660::lookup(&file, root, &[b"PSP_GAME"]).ok()??;
    let icon = iso9660::lookup(&file, psp_game, &[b"ICON0.PNG"]).ok()??;
    if icon.is_dir() || icon.len() as usize > MAX_PNG_BYTES {
        return None;
    }
    let data = iso9660::read_file(&file, icon, MAX_PNG_BYTES as u32).ok()?;
    png::decode_thumbnail(&data).ok()
}

/// Builds the remote PNG URL from `PSP/GAME/pkgp/icons.txt`.
///
/// The first non-empty, non-comment line may contain `{id}`/`{title_id}` or
/// be a base URL; without a placeholder `<base>/<TITLEID>.png` is used.
pub fn remote_icon_url(device: &str, title_id: &str) -> Option<String> {
    let path = config_path(device);
    let bytes = read_file_limited(&path, MAX_CONFIG_BYTES)?;
    let text = core::str::from_utf8(&bytes).ok()?;
    let line = text
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty() && !line.starts_with('#'))?;
    if line.len() > MAX_URL_BYTES {
        return None;
    }
    let stem = stem(title_id);
    let url = if line.contains("{title_id}") {
        line.replace("{title_id}", &stem)
    } else if line.contains("{id}") {
        line.replace("{id}", &stem)
    } else {
        format!("{}/{}.png", line.trim_end_matches('/'), stem)
    };
    if !url.starts_with("http://") || url.len() > MAX_URL_BYTES {
        return None;
    }
    Some(url)
}
