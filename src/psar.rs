//! PSP `NPUMDIMG` PSAR reader for `DATA.PSAR` inside an `EBOOT.PBP`.
//!
//! An `EBOOT.PBP` stores `DATA.PSAR` at an offset given by the PBP header. Its
//! PSAR begins with an encrypted `NPUMDIMG` header, followed by a table of ISO
//! blocks. Blocks are either raw ISO data or LZRC-compressed, and may have an
//! additional PSP AMCTRL encryption layer.

extern crate alloc;

use alloc::vec;
use alloc::vec::Vec;
use core::fmt;

use crate::aes::{self, Aes128};
use crate::iso9660::ReadAt;
use crate::lzrc;

pub(crate) const KIRK7_KEY38: [u8; 16] = [
    0x12, 0x46, 0x8d, 0x7e, 0x1c, 0x42, 0x20, 0x9b, 0xba, 0x54, 0x26, 0x83, 0x5e, 0xb0, 0x33, 0x03,
];
pub(crate) const KIRK7_KEY39: [u8; 16] = [
    0xc4, 0x3b, 0xb6, 0xd6, 0x53, 0xee, 0x67, 0x49, 0x3e, 0xa9, 0x5f, 0xbc, 0x0c, 0xed, 0x6f, 0x8a,
];
pub(crate) const KIRK7_KEY63: [u8; 16] = [
    0x9c, 0x9b, 0x13, 0x72, 0xf8, 0xc6, 0x40, 0xcf, 0x1c, 0x62, 0xf5, 0xd5, 0x92, 0xdd, 0xb5, 0x82,
];
pub(crate) const AMCTL_HASHKEY3: [u8; 16] = [
    0xe3, 0x50, 0xed, 0x1d, 0x91, 0x0a, 0x1f, 0xd0, 0x29, 0xbb, 0x1c, 0x3e, 0xf3, 0x40, 0x77, 0xfb,
];
pub(crate) const AMCTL_HASHKEY4: [u8; 16] = [
    0x13, 0x5f, 0xa4, 0x7c, 0xab, 0x39, 0x5b, 0xa4, 0x76, 0xb8, 0xcc, 0xa9, 0x8f, 0x3a, 0x04, 0x45,
];
pub(crate) const AMCTL_HASHKEY5: [u8; 16] = [
    0x67, 0x8d, 0x7f, 0xa3, 0x2a, 0x9c, 0xa0, 0xd1, 0x50, 0x8a, 0xd8, 0x38, 0x5e, 0x4b, 0x01, 0x7e,
];

const ISO_SECTOR_SIZE: usize = 2048;
const MAX_ISO_BLOCKS: usize = 16;
const PBP_HEADER_SIZE: u64 = 0x28;
const PBP_PSAR_OFFSET_FIELD: usize = 0x24;
const PSAR_HEADER_SIZE: usize = 0x100;

/// Destination for the decoded ISO image.
pub trait Sink {
    /// Writes all of `data`.
    fn write(&mut self, data: &[u8]) -> Result<(), Error>;
}

impl Sink for Vec<u8> {
    fn write(&mut self, data: &[u8]) -> Result<(), Error> {
        self.extend_from_slice(data);
        Ok(())
    }
}

/// What [`extract_iso`] produced.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExtractInfo {
    /// Number of bytes written to the sink.
    pub iso_size: u64,
    /// Number of blocks in the PSAR block table.
    pub block_count: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    /// Reading the source failed or ended unexpectedly.
    Io,
    /// The item does not start with a PBP header.
    NotPbp,
    /// `DATA.PSAR` does not start with `NPUMDIMG`.
    NotPsar,
    /// The header did not describe a valid block geometry.
    InvalidGeometry,
    /// The block table or a block lies outside the EBOOT item.
    OutOfBounds,
    /// An encrypted block was not aligned to the AES block size.
    Misaligned,
    /// A compressed block was larger than the implementation limit.
    BlockTooLarge,
    /// The compressed block could not be decoded.
    Lzrc(lzrc::Error),
    /// The decoded block did not have the size promised by the header.
    SizeMismatch { expected: usize, actual: usize },
    /// The output sink rejected the data.
    Output,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Error::Io => "EBOOT read error",
            Error::NotPbp => "not a PBP file",
            Error::NotPsar => "not an NPUMDIMG PSAR",
            Error::InvalidGeometry => "invalid PSAR geometry",
            Error::OutOfBounds => "PSAR data out of bounds",
            Error::Misaligned => "PSAR AES block misaligned",
            Error::BlockTooLarge => "PSAR block too large",
            Error::Lzrc(_) => "invalid LZRC block",
            Error::SizeMismatch { .. } => "LZRC block has the wrong size",
            Error::Output => "could not write ISO output",
        })
    }
}

fn read_exact<R: ReadAt + ?Sized>(reader: &R, offset: u64, buf: &mut [u8]) -> Result<(), Error> {
    let mut done = 0usize;
    while done < buf.len() {
        let read_offset = offset.checked_add(done as u64).ok_or(Error::OutOfBounds)?;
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

fn le32(bytes: &[u8]) -> u32 {
    u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
}

fn derive_psp_iv(mac: &[u8; 16], header: &[u8; PSAR_HEADER_SIZE]) -> [u8; 16] {
    let key63 = Aes128::new(&KIRK7_KEY63);
    let key38 = Aes128::new(&KIRK7_KEY38);
    let key39 = Aes128::new(&KIRK7_KEY39);

    let mut encrypted_hash = [0u8; 16];
    encrypted_hash.copy_from_slice(&header[0xc0..0xd0]);
    let mut tmp = key63.decrypt_block(&encrypted_hash);
    tmp = key38.decrypt_block(&tmp);

    let mut iv = [0u8; 16];
    for i in 0..16 {
        iv[i] = mac[i] ^ tmp[i] ^ header[0xa0 + i] ^ AMCTL_HASHKEY3[i] ^ AMCTL_HASHKEY5[i];
    }
    let mut derived = key39.decrypt_block(&iv);
    for i in 0..16 {
        derived[i] ^= AMCTL_HASHKEY4[i];
    }
    derived
}

/// Extracts the ISO image from an already-decrypted `EBOOT.PBP`.
///
/// `item_size` is the length of the EBOOT item in the PKG. Output is written
/// block by block to `sink`; keeping only one block in memory makes this
/// usable on a PSP.
pub fn extract_iso<R: ReadAt + ?Sized, S: Sink + ?Sized>(
    reader: &R,
    item_size: u64,
    sink: &mut S,
) -> Result<ExtractInfo, Error> {
    if item_size < PBP_HEADER_SIZE {
        return Err(Error::Io);
    }

    let mut pbp_header = [0u8; PBP_HEADER_SIZE as usize];
    read_exact(reader, 0, &mut pbp_header)?;
    if &pbp_header[..4] != b"\0PBP" {
        return Err(Error::NotPbp);
    }

    let psar_offset = le32(&pbp_header[PBP_PSAR_OFFSET_FIELD..]) as u64;
    if psar_offset % 16 != 0 {
        return Err(Error::Misaligned);
    }
    let psar_header_end = psar_offset
        .checked_add(PSAR_HEADER_SIZE as u64)
        .ok_or(Error::OutOfBounds)?;
    if psar_header_end > item_size {
        return Err(Error::OutOfBounds);
    }

    let mut psar_header = [0u8; PSAR_HEADER_SIZE];
    read_exact(reader, psar_offset, &mut psar_header)?;
    if &psar_header[..8] != b"NPUMDIMG" {
        return Err(Error::NotPsar);
    }

    let iso_block = le32(&psar_header[0x0c..0x10]);
    if iso_block == 0 || iso_block as usize > MAX_ISO_BLOCKS {
        return Err(Error::InvalidGeometry);
    }
    let block_len = iso_block as usize * ISO_SECTOR_SIZE;

    let key38 = Aes128::new(&KIRK7_KEY38);
    let mac = aes::cmac(&key38, &psar_header[..0xc0]);
    let psp_iv = derive_psp_iv(&mac, &psar_header);

    let key63 = Aes128::new(&KIRK7_KEY63);
    aes::psp_crypt(&key63, &psp_iv, 0, &mut psar_header[0x40..0xa0]);

    let iso_start = le32(&psar_header[0x54..0x58]);
    let iso_end = le32(&psar_header[0x64..0x68]);
    let iso_table = le32(&psar_header[0x6c..0x70]) as u64;

    let iso_span = iso_end
        .checked_sub(iso_start)
        .ok_or(Error::InvalidGeometry)?;
    let iso_total = iso_span.checked_sub(1).ok_or(Error::InvalidGeometry)?;
    let block_count_u64 = ((iso_total as u64) + (iso_block as u64) - 1) / (iso_block as u64);
    let block_count = u32::try_from(block_count_u64).map_err(|_| Error::InvalidGeometry)?;
    let table_size = block_count_u64
        .checked_mul(32)
        .ok_or(Error::InvalidGeometry)?;

    let table_start = psar_offset
        .checked_add(iso_table)
        .ok_or(Error::OutOfBounds)?;
    let table_end = table_start
        .checked_add(table_size)
        .ok_or(Error::OutOfBounds)?;
    if table_end > item_size {
        return Err(Error::OutOfBounds);
    }

    let mut info = ExtractInfo {
        iso_size: 0,
        block_count,
    };

    for index in 0..block_count {
        let table_offset = table_start
            .checked_add(index as u64 * 32)
            .ok_or(Error::OutOfBounds)?;
        let mut entry = [0u8; 32];
        read_exact(reader, table_offset, &mut entry)?;

        let mut fields = [0u32; 8];
        for (slot, chunk) in fields.iter_mut().zip(entry.chunks_exact(4)) {
            *slot = le32(chunk);
        }
        let block_offset = fields[4] ^ fields[2] ^ fields[3];
        let block_size = fields[5] ^ fields[1] ^ fields[2];
        let block_flags = fields[6] ^ fields[0] ^ fields[3];

        if block_offset % 16 != 0 {
            return Err(Error::Misaligned);
        }
        let block_start = psar_offset
            .checked_add(block_offset as u64)
            .ok_or(Error::OutOfBounds)?;
        let block_end = block_start
            .checked_add(block_size as u64)
            .ok_or(Error::OutOfBounds)?;
        if block_end > item_size {
            return Err(Error::OutOfBounds);
        }
        if block_size as usize > MAX_ISO_BLOCKS * ISO_SECTOR_SIZE {
            return Err(Error::BlockTooLarge);
        }

        let mut data = vec![0u8; block_size as usize];
        read_exact(reader, block_start, &mut data)?;

        if block_flags & 4 == 0 {
            if block_size % 16 != 0 {
                return Err(Error::Misaligned);
            }
            aes::psp_crypt(&key63, &psp_iv, block_offset / 16, &mut data);
        }

        if data.len() == block_len {
            sink.write(&data)?;
            info.iso_size += block_len as u64;
        } else {
            let mut decoded = vec![0u8; block_len];
            let actual = lzrc::decompress(&data, &mut decoded).map_err(Error::Lzrc)?;
            if actual != block_len {
                return Err(Error::SizeMismatch {
                    expected: block_len,
                    actual,
                });
            }
            sink.write(&decoded)?;
            info.iso_size += actual as u64;
        }
    }

    Ok(info)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_prelude::*;
    use crate::test_util::build_eboot;

    fn two_blocks(seed: u8) -> Vec<Vec<u8>> {
        let block0: Vec<u8> = (0..8192u32)
            .map(|i| (i as u8).wrapping_mul(37) ^ seed)
            .collect();
        let mut block1 = vec![0u8; 8192];
        for (i, byte) in block1.iter_mut().take(80).enumerate() {
            *byte = seed.wrapping_add((i as u8).wrapping_mul(29));
        }
        vec![block0, block1]
    }

    #[test]
    fn extracts_raw_and_compressed_encrypted_blocks() {
        let blocks = two_blocks(0x5a);
        let eboot = build_eboot(&blocks, &[false, true], &[false, false], 4);
        let mut iso = Vec::new();
        let info = extract_iso(&eboot[..], eboot.len() as u64, &mut iso).unwrap();
        assert_eq!(info.block_count, 2);
        assert_eq!(info.iso_size, 16384);
        assert_eq!(iso, [blocks[0].as_slice(), blocks[1].as_slice()].concat());
    }

    #[test]
    fn respects_block_encryption_flag() {
        let blocks = two_blocks(0xa5);
        let eboot = build_eboot(&blocks, &[false, true], &[true, true], 4);
        let mut iso = Vec::new();
        let info = extract_iso(&eboot[..], eboot.len() as u64, &mut iso).unwrap();
        assert_eq!(info.block_count, 2);
        assert_eq!(iso, [blocks[0].as_slice(), blocks[1].as_slice()].concat());
    }

    #[test]
    fn rejects_bad_headers_and_truncation() {
        let blocks = two_blocks(1);
        let eboot = build_eboot(&blocks, &[false, true], &[false, false], 4);
        let mut out = Vec::new();

        let mut not_pbp = eboot.clone();
        not_pbp[0] = b'X';
        assert_eq!(
            extract_iso(&not_pbp[..], not_pbp.len() as u64, &mut out).err(),
            Some(Error::NotPbp)
        );

        let mut misaligned = eboot.clone();
        misaligned[0x24..0x28].copy_from_slice(&0x41u32.to_le_bytes());
        assert_eq!(
            extract_iso(&misaligned[..], misaligned.len() as u64, &mut out).err(),
            Some(Error::Misaligned)
        );

        let mut not_psar = eboot.clone();
        not_psar[0x40] = b'X';
        assert_eq!(
            extract_iso(&not_psar[..], not_psar.len() as u64, &mut out).err(),
            Some(Error::NotPsar)
        );

        assert_eq!(
            extract_iso(&eboot[..], 64, &mut out).err(),
            Some(Error::OutOfBounds)
        );

        let truncated = &eboot[..eboot.len() - 100];
        assert!(matches!(
            extract_iso(truncated, eboot.len() as u64, &mut out),
            Err(Error::Io) | Err(Error::OutOfBounds)
        ));
    }
}
