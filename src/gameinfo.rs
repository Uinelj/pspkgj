//! Metadata of a PSP disc image.

extern crate alloc;

use alloc::borrow::ToOwned;
use alloc::string::String;

use crate::iso9660::{self, ReadAt};
use crate::sfo;

/// Offset, inside the primary volume descriptor sector, at which PSP discs
/// repeat their title ID (`"ULUS-10012"`) in the application-use area.
///
/// The descriptor sits at sector 16, so in the image itself this is byte
/// 0x8373. This is the same trick ARK-4's launcher uses to learn a game's ID
/// without walking the file system.
const TITLE_ID_IN_VOLUME_DESCRIPTOR: usize = 0x373;

/// Length of a title ID, including the dash.
const TITLE_ID_LEN: usize = 10;

/// PARAM.SFO files larger than this are not read.
const MAX_SFO_SIZE: u32 = 128 * 1024;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GameInfo {
    /// Title ID such as `"ULUS-10012"`.
    pub title_id: Option<String>,

    /// Game title, from PARAM.SFO.
    pub title: Option<String>,

    /// Whether `PSP_GAME/SYSDIR/EBOOT.OLD` exists.
    ///
    /// Patching tools that replace a disc's `EBOOT.BIN` set the original
    /// aside under that name. ARK-4's launcher starts such images from
    /// `EBOOT.OLD`, and so does pkgp.
    pub has_eboot_old: bool,
}

/// Validates a title ID (`"ULUS-10012"`: four characters, a dash, five
/// digits) and returns it as a string.
pub fn title_id_in(bytes: &[u8]) -> Option<&str> {
    let id = bytes.get(..TITLE_ID_LEN)?;
    let (prefix, rest) = id.split_at(4);
    let serial = rest.get(1..)?;
    let plausible = prefix
        .iter()
        .all(|&b| b.is_ascii_uppercase() || b.is_ascii_digit())
        && rest[0] == b'-'
        && serial.iter().all(u8::is_ascii_digit);
    plausible.then(|| core::str::from_utf8(id).ok()).flatten()
}

/// Reads what can be known about the game in an ISO 9660 image.
///
/// Everything but the volume descriptor itself is optional: an image that is
/// not a PSP game simply yields fewer fields.
pub fn read<R: ReadAt + ?Sized>(r: &R) -> Result<GameInfo, iso9660::Error> {
    let pvd = iso9660::read_primary_volume(r)?;
    let mut info = GameInfo {
        title_id: pvd
            .get(TITLE_ID_IN_VOLUME_DESCRIPTOR..)
            .and_then(title_id_in)
            .map(String::from),
        ..GameInfo::default()
    };

    let Some(root) = iso9660::root_directory(&pvd) else {
        return Ok(info);
    };
    let Some(psp_game) = iso9660::lookup(r, root, &[b"PSP_GAME"])? else {
        return Ok(info);
    };

    if let Some(sfo) = iso9660::lookup(r, psp_game, &[b"PARAM.SFO"])? {
        if let Ok(data) = iso9660::read_file(r, sfo, MAX_SFO_SIZE) {
            read_sfo(&data, &mut info);
        }
    }

    if let Some(sysdir) = iso9660::lookup(r, psp_game, &[b"SYSDIR"])? {
        info.has_eboot_old = iso9660::lookup(r, sysdir, &[b"EBOOT.OLD"])?.is_some();
    }

    Ok(info)
}

fn read_sfo(data: &[u8], info: &mut GameInfo) {
    if let Ok(Some(sfo::Value::Str(title))) = sfo::get(data, "TITLE") {
        let title = title.trim();
        if !title.is_empty() {
            info.title = Some(title.to_owned());
        }
    }

    if info.title_id.is_none() {
        if let Ok(Some(sfo::Value::Str(id))) = sfo::get(data, "DISC_ID") {
            info.title_id = title_id_in(id.as_bytes()).map(String::from);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_prelude::*;

    #[test]
    fn title_ids_are_recognized() {
        assert_eq!(title_id_in(b"ULUS-10012\x00xxx"), Some("ULUS-10012"));
        assert_eq!(title_id_in(b"UCJS10007"), None);
        assert_eq!(title_id_in(b"ULUS-1001"), None);
        assert_eq!(title_id_in(b"ulus-10012"), None);
        assert_eq!(title_id_in(b""), None);
    }

    #[test]
    fn title_id_is_read_from_the_volume_descriptor() {
        let mut image = vec![0u8; 16 * 2048];
        image.extend_from_slice(&[1, b'C', b'D', b'0', b'0', b'1']);
        image.resize(16 * 2048 + 0x373, 0);
        image.extend_from_slice(b"ULES-00123");
        image.resize(16 * 2048 + 2048, 0);

        // No root directory record and no PSP_GAME: only the title ID is known.
        let info = read(&mut image.as_slice()).unwrap();
        assert_eq!(info.title_id.as_deref(), Some("ULES-00123"));
        assert_eq!(info.title, None);
        assert!(!info.has_eboot_old);
    }

    #[test]
    fn garbage_is_rejected() {
        assert_eq!(
            read(&mut [0u8; 17 * 2048].as_slice()),
            Err(iso9660::Error::NotIso9660)
        );
    }
}
