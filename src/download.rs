//! On-device layout and resume planning for NoPayStation downloads.
//!
//! Kept outside the PSP entry point so the naming and resume rules can be
//! unit-tested on the host.

extern crate alloc;

use alloc::format;
use alloc::string::String;

/// Directory holding `pkgp` itself and its NPS index.
pub const APP_DIR: &str = "PSP/GAME/pkgp";
/// Directory scanned for launchable disc images.
pub const ISO_DIR: &str = "ISO";
/// Directory holding resumable `.pkg.part` downloads.
pub const CACHE_DIR: &str = "PSP/GAME/pkgp/cache";
/// File name of the NoPayStation PSP game index.
pub const INDEX_FILE: &str = "PSP_GAMES.tsv";
/// Official NoPayStation PSP catalog, fetched on first boot over plain HTTP.
pub const NPS_CATALOG_URL: &str = "http://nopaystation.com/tsv/PSP_GAMES.tsv";

fn device_root(device: &str) -> &str {
    device.trim_end_matches('/')
}

/// Directory holding pkgp and its optional configuration/data files.
pub fn app_dir(device: &str) -> String {
    format!("{}/{APP_DIR}", device_root(device))
}

/// Path of `PSP_GAMES.tsv` on a storage device such as `"ms0:"`.
pub fn index_path(device: &str) -> String {
    format!("{}/{INDEX_FILE}", app_dir(device))
}

/// Temporary path used while atomically fetching `PSP_GAMES.tsv`.
pub fn index_part_path(device: &str) -> String {
    format!("{}.part", index_path(device))
}

/// Directory where finished ISO images are written.
pub fn iso_dir(device: &str) -> String {
    format!("{}/{ISO_DIR}", device_root(device))
}

/// Directory where partial PKG downloads are stored.
pub fn cache_dir(device: &str) -> String {
    format!("{}/{CACHE_DIR}", device_root(device))
}

/// Persistent log of queue/download/extraction failures for troubleshooting.
pub fn error_log_path(device: &str) -> String {
    format!("{}/errors.log", cache_dir(device))
}

/// Persisted download queue metadata, restored on the next launch.
pub fn queue_path(device: &str) -> String {
    format!("{}/queue.tsv", cache_dir(device))
}

/// Temporary file used while atomically updating the persisted queue.
pub fn queue_part_path(device: &str) -> String {
    format!("{}/queue.tsv.part", cache_dir(device))
}

/// Turns a title ID into a safe single path component.
///
/// Valid NPS title IDs (letters and digits) are returned unchanged. Any other
/// character is replaced with `_`, so a malformed TSV row can never escape the
/// intended directory.
pub fn safe_stem(title_id: &str) -> String {
    let mut stem = String::new();
    for ch in title_id.chars().take(32) {
        if ch.is_ascii_alphanumeric() {
            stem.push(ch);
        } else {
            stem.push('_');
        }
    }
    if stem.is_empty() {
        stem.push_str("game");
    }
    stem
}

/// Canonical filename stem for cached icon/thumbnail files.
///
/// NPS title IDs omit the hyphen (`NPEZ00044`) while ISO volume descriptors
/// format it as `NPEZ-00044`; both must share one icon cache key.
pub fn icon_stem(title_id: &str) -> String {
    let mut stem = String::new();
    for ch in title_id.chars().take(32) {
        if ch.is_ascii_alphanumeric() {
            stem.push(ch.to_ascii_uppercase());
        } else if ch == '-' {
            continue;
        } else {
            stem.push('_');
        }
    }
    if stem.is_empty() {
        stem.push_str("GAME");
    }
    stem
}

/// Final ISO path for a downloaded NPS game.
pub fn iso_path(device: &str, title_id: &str) -> String {
    format!("{}/{}.iso", iso_dir(device), safe_stem(title_id))
}

/// Temporary path used while extracting an ISO.
pub fn iso_temp_path(device: &str, title_id: &str) -> String {
    format!("{}/{}.iso.part", iso_dir(device), safe_stem(title_id))
}

/// Path of the resumable partial PKG download.
pub fn pkg_part_path(device: &str, title_id: &str) -> String {
    format!("{}/{}.pkg.part", cache_dir(device), safe_stem(title_id))
}

/// What to do with an existing partial download.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResumePlan {
    /// No partial data: start from byte zero.
    Start,
    /// Append from this offset using an HTTP `Range` request.
    Resume(u64),
    /// The partial file already has the expected full size.
    Complete,
    /// The partial file is unusable (for example too large or of unknown
    /// total size): discard it and download from byte zero.
    Restart,
}

/// Chooses how to continue a download of `expected` bytes with `existing`
/// bytes already on disk. `expected == 0` means the catalog gave no size.
pub fn plan_resume(existing: u64, expected: u64) -> ResumePlan {
    if existing == 0 {
        return ResumePlan::Start;
    }
    if expected == 0 {
        return ResumePlan::Resume(existing);
    }
    match existing.cmp(&expected) {
        core::cmp::Ordering::Less => ResumePlan::Resume(existing),
        core::cmp::Ordering::Equal => ResumePlan::Complete,
        core::cmp::Ordering::Greater => ResumePlan::Restart,
    }
}

/// Percentage completed, clamped to 0..=100. Returns `None` when the total
/// size is unknown.
pub fn percent(received: u64, total: u64) -> Option<u8> {
    if total == 0 {
        return None;
    }
    let value = received.min(total).saturating_mul(100) / total;
    Some(value.min(100) as u8)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_live_under_the_selected_device() {
        assert_eq!(index_path("ms0:"), "ms0:/PSP/GAME/pkgp/PSP_GAMES.tsv");
        assert_eq!(index_path("ef0:/"), "ef0:/PSP/GAME/pkgp/PSP_GAMES.tsv");
        assert_eq!(
            index_part_path("ms0:"),
            "ms0:/PSP/GAME/pkgp/PSP_GAMES.tsv.part"
        );
        assert_eq!(iso_path("ms0:", "NPUF30007"), "ms0:/ISO/NPUF30007.iso");
        assert_eq!(
            iso_temp_path("ms0:", "NPUF30007"),
            "ms0:/ISO/NPUF30007.iso.part"
        );
        assert_eq!(
            pkg_part_path("ms0:", "NPUF30007"),
            "ms0:/PSP/GAME/pkgp/cache/NPUF30007.pkg.part"
        );
    }

    #[test]
    fn title_ids_are_made_path_safe() {
        assert_eq!(safe_stem("NPUF30007"), "NPUF30007");
        assert_eq!(safe_stem("../../evil"), "______evil");
        assert_eq!(safe_stem("a/b\\c.d"), "a_b_c_d");
        assert_eq!(safe_stem(""), "game");
        assert_eq!(safe_stem("abc123"), "abc123");
    }

    #[test]
    fn icon_ids_are_canonical() {
        assert_eq!(icon_stem("NPEZ-00044"), "NPEZ00044");
        assert_eq!(icon_stem("npez00044"), "NPEZ00044");
        assert_eq!(icon_stem("../evil"), "___EVIL");
        assert_eq!(icon_stem(""), "GAME");
    }

    #[test]
    fn resume_plan_covers_partial_complete_and_stale_files() {
        assert_eq!(plan_resume(0, 100), ResumePlan::Start);
        assert_eq!(plan_resume(40, 100), ResumePlan::Resume(40));
        assert_eq!(plan_resume(100, 100), ResumePlan::Complete);
        assert_eq!(plan_resume(101, 100), ResumePlan::Restart);
        assert_eq!(plan_resume(0, 0), ResumePlan::Start);
        assert_eq!(plan_resume(40, 0), ResumePlan::Resume(40));
    }

    #[test]
    fn percent_is_bounded() {
        assert_eq!(percent(0, 100), Some(0));
        assert_eq!(percent(50, 100), Some(50));
        assert_eq!(percent(100, 100), Some(100));
        assert_eq!(percent(200, 100), Some(100));
        assert_eq!(percent(0, 0), None);
    }
}
