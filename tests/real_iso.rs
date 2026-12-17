//! Reads metadata from an ISO 9660 image produced by a real formatter.

use std::fs::{self, File, OpenOptions};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use pkgp::gameinfo;
use pkgp::iso9660::{self, ReadAt};

struct IsoFile(File);

impl ReadAt for IsoFile {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<usize, iso9660::Error> {
        self.0.read_at(buf, offset).map_err(|_| iso9660::Error::Io)
    }
}

/// Builds a PARAM.SFO with string values.
fn build_sfo(entries: &[(&str, &str)]) -> Vec<u8> {
    let count = entries.len() as u32;
    let key_table = 0x14 + entries.len() * 16;
    let mut keys = Vec::new();
    let mut key_offsets = Vec::new();
    for (key, _) in entries {
        key_offsets.push(keys.len());
        keys.extend_from_slice(key.as_bytes());
        keys.push(0);
    }
    let data_table = key_table + keys.len();
    let mut data = Vec::new();
    let mut data_offsets = Vec::new();
    for (_, value) in entries {
        data_offsets.push(data.len());
        data.extend_from_slice(value.as_bytes());
        data.push(0);
    }

    let mut sfo = Vec::new();
    sfo.extend_from_slice(b"\0PSF");
    sfo.extend_from_slice(&0x0101u32.to_le_bytes());
    sfo.extend_from_slice(&(key_table as u32).to_le_bytes());
    sfo.extend_from_slice(&(data_table as u32).to_le_bytes());
    sfo.extend_from_slice(&count.to_le_bytes());
    for (i, (_, value)) in entries.iter().enumerate() {
        let capacity = value.len() as u32 + 1;
        sfo.extend_from_slice(&(key_offsets[i] as u16).to_le_bytes());
        sfo.extend_from_slice(&0x0204u16.to_le_bytes());
        sfo.extend_from_slice(&capacity.to_le_bytes());
        sfo.extend_from_slice(&capacity.to_le_bytes());
        sfo.extend_from_slice(&(data_offsets[i] as u32).to_le_bytes());
    }
    sfo.extend_from_slice(&keys);
    sfo.extend_from_slice(&data);
    sfo
}

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> TempDir {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!("pkgp-test-{}-{nanos}", std::process::id()));
        fs::create_dir_all(&path).unwrap();
        TempDir(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn reads_metadata_from_a_formatted_iso() {
    let temp = TempDir::new();
    let source = temp.path().join("source");
    let psp_game = source.join("PSP_GAME");
    let sysdir = psp_game.join("SYSDIR");
    fs::create_dir_all(&sysdir).unwrap();

    fs::write(
        psp_game.join("PARAM.SFO"),
        build_sfo(&[("TITLE", "Integration Test"), ("DISC_ID", "ULUS-12345")]),
    )
    .unwrap();
    fs::write(sysdir.join("EBOOT.BIN"), b"eboot").unwrap();
    fs::write(sysdir.join("EBOOT.OLD"), b"old eboot").unwrap();

    let iso_path = temp.path().join("disc.iso");
    let status = match Command::new("hdiutil")
        .arg("makehybrid")
        .arg("-iso")
        .arg("-o")
        .arg(&iso_path)
        .arg(&source)
        .status()
    {
        Ok(status) => status,
        // Hosts without hdiutil cannot format an ISO 9660 image; skip.
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return,
        Err(err) => panic!("failed to run hdiutil: {err}"),
    };
    assert!(status.success(), "hdiutil failed");

    // PSP discs repeat the title ID in the application-use area of the
    // primary volume descriptor, at byte 0x8373 of the image. hdiutil leaves
    // that area blank, so write it as a PSP disc would.
    {
        let file = OpenOptions::new().write(true).open(&iso_path).unwrap();
        file.write_all_at(b"ULUS-12345", 16 * 2048 + 0x373).unwrap();
    }

    let iso = IsoFile(File::open(&iso_path).unwrap());
    let info = gameinfo::read(&iso).unwrap();
    assert_eq!(info.title_id.as_deref(), Some("ULUS-12345"));
    assert_eq!(info.title.as_deref(), Some("Integration Test"));
    assert!(info.has_eboot_old);
}
