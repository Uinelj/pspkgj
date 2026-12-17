//! Reader and item decrypter for PSP/PS3 PKG containers.
//!
//! Only the subset needed by a PSP launcher is implemented: the 192-byte PKG
//! header plus 64-byte extension, metadata entries, the encrypted item table,
//! and AES-CTR decryption of item names and data. PSP content uses the fixed
//! package key (key type 1).

extern crate alloc;

use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use core::fmt;

use crate::aes::{self, Aes128};
use crate::iso9660::{self, ReadAt};
use crate::psar;

const PKG_HEADER_SIZE: usize = 192;
const PKG_HEADER_EXT_SIZE: usize = 64;
const PKG_HEADER_TOTAL_SIZE: usize = PKG_HEADER_SIZE + PKG_HEADER_EXT_SIZE;
const MAX_NAME_SIZE: u32 = 4096;
const MAX_META_COUNT: u32 = 4096;
const MAX_ITEM_COUNT: u32 = 1_000_000;

pub(crate) const PKG_PSP_KEY: [u8; 16] = [
    0x07, 0xf2, 0xc6, 0x82, 0x90, 0xb5, 0x0d, 0x2c, 0x33, 0x81, 0x8d, 0x70, 0x9b, 0x60, 0xe6, 0x2b,
];
pub(crate) const PKG_PS3_KEY: [u8; 16] = [
    0x2e, 0x7b, 0x71, 0xd7, 0xc9, 0xc9, 0xa1, 0x4e, 0xa3, 0x22, 0x1f, 0x18, 0x88, 0x28, 0xb8, 0xf8,
];

const CONTENT_TYPE_PSP_GAME: u32 = 7;
const CONTENT_TYPE_PSP_GAME_ALT: u32 = 14;
const CONTENT_TYPE_PSP_MINI_GAME: u32 = 15;
const CONTENT_TYPE_PSP_NEOGEO_GAME: u32 = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    /// The PKG could not be read or is truncated.
    Io,
    /// The header magic or extended header is missing.
    NotPkg,
    /// The content type is not one of the PSP package types.
    UnsupportedContentType(u32),
    /// The package uses a key type other than the fixed PSP key.
    UnsupportedKeyType(u8),
    /// A header, metadata entry, item entry or name is inconsistent.
    Corrupt,
    /// No `USRDIR/CONTENT/EBOOT.PBP` item was found.
    NoEboot,
    /// The embedded EBOOT's PSAR could not be decoded.
    Psar(psar::Error),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Io => f.write_str("PKG read error"),
            Error::NotPkg => f.write_str("not a PKG file"),
            Error::UnsupportedContentType(t) => write!(f, "unsupported PKG content type {t}"),
            Error::UnsupportedKeyType(t) => write!(f, "unsupported PKG key type {t}"),
            Error::Corrupt => f.write_str("corrupt PKG"),
            Error::NoEboot => f.write_str("PKG has no EBOOT.PBP"),
            Error::Psar(_) => f.write_str("could not decode EBOOT PSAR"),
        }
    }
}

/// Header fields needed for package extraction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Header {
    pub content_type: u32,
    pub item_count: u32,
    pub total_size: u64,
    pub enc_offset: u64,
    pub items_offset: u32,
    pub items_size: u32,
    pub sfo_offset: u32,
    pub sfo_size: u32,
    pub iv: [u8; 16],
    pub key_type: u8,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ItemKey {
    Main,
    Ps3,
}

/// One entry in the PKG's encrypted item table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Item {
    /// Decrypted path inside the package, without a leading slash.
    pub name: String,
    /// Offset of the encrypted item data relative to the package body.
    pub data_offset: u64,
    /// Decrypted size of the item.
    pub data_size: u64,
    /// Byte 24 of the item descriptor; `0x90` selects the main key.
    pub item_type: u8,
    /// Byte 27 of the item descriptor; values 4 and 18 mark directories.
    pub flags: u8,
    pub key: ItemKey,
}

pub struct Package {
    pub header: Header,
    main_key: Aes128,
    ps3_key: Aes128,
}

fn read_exact<R: ReadAt + ?Sized>(reader: &R, offset: u64, buf: &mut [u8]) -> Result<(), Error> {
    let mut done = 0usize;
    while done < buf.len() {
        let read_offset = offset.checked_add(done as u64).ok_or(Error::Corrupt)?;
        let count = reader
            .read_at(read_offset, &mut buf[done..])
            .map_err(|_| Error::Io)?;
        if count == 0 {
            return Err(Error::Io);
        }
        done += count;
    }
    Ok(())
}

fn be32(bytes: &[u8]) -> u32 {
    u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
}

fn be64(bytes: &[u8]) -> u64 {
    u64::from_be_bytes([
        bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
    ])
}

fn add_u64(a: u64, b: u64) -> Result<u64, Error> {
    a.checked_add(b).ok_or(Error::Corrupt)
}

impl Package {
    /// Parses the PKG header and metadata, then creates the AES contexts.
    pub fn parse<R: ReadAt + ?Sized>(reader: &R) -> Result<Self, Error> {
        let mut raw = [0u8; PKG_HEADER_TOTAL_SIZE];
        read_exact(reader, 0, &mut raw)?;
        if &raw[0..4] != b"\x7fPKG" || &raw[PKG_HEADER_SIZE..PKG_HEADER_SIZE + 4] != b"\x7fext" {
            return Err(Error::NotPkg);
        }

        let meta_offset = be32(&raw[8..12]) as u64;
        let meta_count = be32(&raw[12..16]);
        let item_count = be32(&raw[20..24]);
        let total_size = be64(&raw[24..32]);
        let enc_offset = be64(&raw[32..40]);
        let mut iv = [0u8; 16];
        iv.copy_from_slice(&raw[0x70..0x80]);
        let key_type = raw[0xe7] & 7;

        if meta_count > MAX_META_COUNT || item_count > MAX_ITEM_COUNT {
            return Err(Error::Corrupt);
        }
        if total_size < PKG_HEADER_TOTAL_SIZE as u64 {
            return Err(Error::Corrupt);
        }

        let mut content_type = None;
        let mut items_offset = 0u32;
        let mut items_size = 0u32;
        let mut sfo_offset = 0u32;
        let mut sfo_size = 0u32;

        let mut offset = meta_offset;
        for _ in 0..meta_count {
            let mut entry = [0u8; 8];
            read_exact(reader, offset, &mut entry)?;
            let entry_type = be32(&entry[0..4]);
            let entry_size = be32(&entry[4..8]);

            let take = (entry_size as usize).min(8);
            let mut payload = [0u8; 8];
            if take > 0 {
                let payload_offset = add_u64(offset, 8)?;
                read_exact(reader, payload_offset, &mut payload[..take])?;
            }

            match entry_type {
                2 => {
                    if take < 4 {
                        return Err(Error::Corrupt);
                    }
                    content_type = Some(be32(&payload[0..4]));
                }
                13 => {
                    if take < 8 {
                        return Err(Error::Corrupt);
                    }
                    items_offset = be32(&payload[0..4]);
                    items_size = be32(&payload[4..8]);
                }
                14 => {
                    if take >= 8 {
                        sfo_offset = be32(&payload[0..4]);
                        sfo_size = be32(&payload[4..8]);
                    }
                }
                _ => {}
            }

            offset = add_u64(add_u64(offset, 8)?, entry_size as u64)?;
        }

        let content_type = content_type.ok_or(Error::Corrupt)?;
        if !matches!(
            content_type,
            CONTENT_TYPE_PSP_GAME
                | CONTENT_TYPE_PSP_GAME_ALT
                | CONTENT_TYPE_PSP_MINI_GAME
                | CONTENT_TYPE_PSP_NEOGEO_GAME
        ) {
            return Err(Error::UnsupportedContentType(content_type));
        }
        if key_type != 1 {
            return Err(Error::UnsupportedKeyType(key_type));
        }

        // Older PSP packages (notably demos) omit metadata entry 13; the
        // item table then starts directly at the encrypted-region offset.
        if items_offset % 16 != 0 {
            return Err(Error::Corrupt);
        }

        let table_bytes = (item_count as u64).checked_mul(32).ok_or(Error::Corrupt)?;
        let table_start = add_u64(enc_offset, items_offset as u64)?;
        let table_end = add_u64(table_start, table_bytes)?;
        if table_end > total_size {
            return Err(Error::Corrupt);
        }

        let header = Header {
            content_type,
            item_count,
            total_size,
            enc_offset,
            items_offset,
            items_size,
            sfo_offset,
            sfo_size,
            iv,
            key_type,
        };
        Ok(Self {
            header,
            main_key: Aes128::new(&PKG_PSP_KEY),
            ps3_key: Aes128::new(&PKG_PS3_KEY),
        })
    }

    fn key_for(&self, key: ItemKey) -> &Aes128 {
        match key {
            ItemKey::Main => &self.main_key,
            ItemKey::Ps3 => &self.ps3_key,
        }
    }

    fn read_item<R: ReadAt + ?Sized>(&self, reader: &R, index: u32) -> Result<Item, Error> {
        if index >= self.header.item_count {
            return Err(Error::Corrupt);
        }

        let table_offset = self.header.items_offset as u64 + index as u64 * 32;
        let mut raw = [0u8; 32];
        let table_file_offset = add_u64(self.header.enc_offset, table_offset)?;
        read_exact(reader, table_file_offset, &mut raw)?;
        aes::ctr_xor(&self.main_key, &self.header.iv, table_offset / 16, &mut raw);

        let name_offset = be32(&raw[0..4]) as u64;
        let name_size = be32(&raw[4..8]);
        let data_offset = be64(&raw[8..16]);
        let data_size = be64(&raw[16..24]);
        let item_type = raw[24];
        let flags = raw[27];

        if name_offset % 16 != 0 || data_offset % 16 != 0 || name_size > MAX_NAME_SIZE {
            return Err(Error::Corrupt);
        }

        let name_end = add_u64(
            add_u64(self.header.enc_offset, name_offset)?,
            name_size as u64,
        )?;
        let data_end = add_u64(add_u64(self.header.enc_offset, data_offset)?, data_size)?;
        if name_end > self.header.total_size || data_end > self.header.total_size {
            return Err(Error::Corrupt);
        }

        let key_kind = if item_type == 0x90 {
            ItemKey::Main
        } else {
            ItemKey::Ps3
        };
        let key = self.key_for(key_kind);

        let mut name_bytes = vec![0u8; name_size as usize];
        let name_file_offset = add_u64(self.header.enc_offset, name_offset)?;
        read_exact(reader, name_file_offset, &mut name_bytes)?;
        aes::ctr_xor(key, &self.header.iv, name_offset / 16, &mut name_bytes);
        let mut name = String::from_utf8_lossy(&name_bytes).into_owned();
        while name.ends_with('\0') {
            name.pop();
        }

        Ok(Item {
            name,
            data_offset,
            data_size,
            item_type,
            flags,
            key: key_kind,
        })
    }

    /// Reads and decrypts every item entry in the package.
    pub fn items<R: ReadAt + ?Sized>(&self, reader: &R) -> Result<Vec<Item>, Error> {
        let mut items = Vec::with_capacity(self.header.item_count as usize);
        for index in 0..self.header.item_count {
            items.push(self.read_item(reader, index)?);
        }
        Ok(items)
    }

    /// Finds the first non-directory item with exactly `name`.
    pub fn find_item<R: ReadAt + ?Sized>(
        &self,
        reader: &R,
        name: &str,
    ) -> Result<Option<Item>, Error> {
        for index in 0..self.header.item_count {
            let item = self.read_item(reader, index)?;
            if item.flags != 4 && item.flags != 18 && item.name == name {
                return Ok(Some(item));
            }
        }
        Ok(None)
    }

    /// Creates a `ReadAt` adapter that decrypts one item on the fly.
    pub fn reader<'a, R: ReadAt + ?Sized>(
        &'a self,
        reader: &'a R,
        item: &Item,
    ) -> ItemReader<'a, R> {
        ItemReader {
            package: self,
            reader,
            data_offset: item.data_offset,
            data_size: item.data_size,
            key: self.key_for(item.key),
        }
    }
}

/// A decrypted, randomly-readable view of one PKG item.
pub struct ItemReader<'a, R: ReadAt + ?Sized> {
    package: &'a Package,
    reader: &'a R,
    data_offset: u64,
    data_size: u64,
    key: &'a Aes128,
}

impl<R: ReadAt + ?Sized> ReadAt for ItemReader<'_, R> {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<usize, iso9660::Error> {
        if buf.is_empty() || offset >= self.data_size {
            return Ok(0);
        }
        let remaining = self.data_size - offset;
        let wanted = (buf.len() as u64).min(remaining) as usize;
        let stream_offset = self
            .data_offset
            .checked_add(offset)
            .ok_or(iso9660::Error::Io)?;
        let file_offset = self
            .package
            .header
            .enc_offset
            .checked_add(stream_offset)
            .ok_or(iso9660::Error::Io)?;

        let mut done = 0usize;
        while done < wanted {
            let read_offset = file_offset
                .checked_add(done as u64)
                .ok_or(iso9660::Error::Io)?;
            let count = self
                .reader
                .read_at(read_offset, &mut buf[done..wanted])
                .map_err(|_| iso9660::Error::Io)?;
            if count == 0 {
                return Err(iso9660::Error::Io);
            }
            done += count;
        }

        aes::ctr_xor_at(
            self.key,
            &self.package.header.iv,
            stream_offset,
            &mut buf[..wanted],
        );
        Ok(wanted)
    }
}

/// Extracts `USRDIR/CONTENT/EBOOT.PBP` from a PSP PKG and repackages its
/// embedded PSAR as a raw ISO image in `sink`.
pub fn extract_eboot_iso<R: ReadAt + ?Sized, S: psar::Sink + ?Sized>(
    reader: &R,
    sink: &mut S,
) -> Result<psar::ExtractInfo, Error> {
    let package = Package::parse(reader)?;
    let item = package
        .find_item(reader, "USRDIR/CONTENT/EBOOT.PBP")?
        .ok_or(Error::NoEboot)?;
    let item_reader = package.reader(reader, &item);
    psar::extract_iso(&item_reader, item.data_size, sink).map_err(Error::Psar)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_prelude::*;
    use crate::test_util::{META_OFFSET, SyntheticPkg, build_no_eboot_pkg, build_payload_pkg};

    #[test]
    fn parses_header_and_decrypts_items_at_unaligned_reads() {
        let payload = b"item payload that will be read in awkward slices";
        let fixture = build_payload_pkg(payload);
        let package = Package::parse(&fixture.bytes[..]).unwrap();
        assert_eq!(package.header.content_type, 7);
        assert_eq!(package.header.item_count, 2);
        assert_eq!(package.header.key_type, 1);
        assert_eq!(package.header.total_size, fixture.bytes.len() as u64);
        assert_eq!(package.header.enc_offset, fixture.enc_offset);

        let items = package.items(&fixture.bytes[..]).unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].name, "PARAM.SFO");
        assert_eq!(items[1].name, "USRDIR/CONTENT/EBOOT.PBP");
        assert_eq!(items[1].data_size, payload.len() as u64);
        assert_eq!(items[0].key, ItemKey::Main);
        assert_eq!(items[1].key, ItemKey::Ps3);

        assert_eq!(
            package
                .find_item(&fixture.bytes[..], "USRDIR/CONTENT/EBOOT.PBP")
                .unwrap()
                .unwrap()
                .data_offset,
            items[1].data_offset
        );

        let item_reader = package.reader(&fixture.bytes[..], &items[1]);
        let mut out = vec![0u8; payload.len()];
        let mut cursor = 0usize;
        for chunk_len in [1usize, 2, 3, 5, 8, 13, 21, 16, 32] {
            if cursor >= payload.len() {
                break;
            }
            let end = (cursor + chunk_len).min(payload.len());
            let n = item_reader
                .read_at(cursor as u64, &mut out[cursor..end])
                .unwrap();
            assert_eq!(n, end - cursor);
            cursor = end;
        }
        assert_eq!(cursor, payload.len());
        assert_eq!(out, payload);

        let mut tail = [0u8; 8];
        assert_eq!(
            item_reader
                .read_at(payload.len() as u64, &mut tail)
                .unwrap(),
            0
        );
    }

    #[test]
    fn rejects_wrong_magic_and_unsupported_types() {
        let fixture = build_payload_pkg(b"abcdef");
        let mut bad_magic = fixture.bytes.clone();
        bad_magic[0] = 0;
        assert_eq!(Package::parse(&bad_magic[..]).err(), Some(Error::NotPkg));

        let mut bad_type = fixture.bytes.clone();
        // Metadata entry 0 starts at 0x100; its payload is at 0x108.
        bad_type[0x108..0x10c].copy_from_slice(&0x15u32.to_be_bytes());
        assert_eq!(
            Package::parse(&bad_type[..]).err(),
            Some(Error::UnsupportedContentType(0x15))
        );

        let no_eboot = build_no_eboot_pkg();
        assert_eq!(
            extract_eboot_iso(&no_eboot.bytes[..], &mut Vec::new()).err(),
            Some(Error::NoEboot)
        );
    }

    #[test]
    fn defaults_item_table_offset_for_old_packages() {
        let fixture = SyntheticPkg::build_full(0x0bad_f00d);
        let mut old = fixture.bytes.clone();
        // Disable the item-table metadata entry (type 13). Older PSP demo
        // PKGs omit it; the table then lives at the encrypted-region start.
        let entry = META_OFFSET as usize + 16;
        old[entry..entry + 4].copy_from_slice(&0xFFFFu32.to_be_bytes());

        let mut iso = Vec::new();
        let info = extract_eboot_iso(&old[..], &mut iso).unwrap();
        assert_eq!(info.iso_size, fixture.expected_iso.len() as u64);
        assert_eq!(iso, fixture.expected_iso);
    }

    #[test]
    fn extracts_iso_from_full_pkg() {
        let fixture = SyntheticPkg::build_full(0x1234_5678);
        let mut iso = Vec::new();
        let info = extract_eboot_iso(&fixture.bytes[..], &mut iso).unwrap();
        assert_eq!(info.iso_size, fixture.expected_iso.len() as u64);
        assert_eq!(info.block_count, 2);
        assert_eq!(iso, fixture.expected_iso);
    }
}
