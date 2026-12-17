//! A minimal ISO 9660 reader.
//!
//! It implements only what is needed to find a file inside a PSP disc image:
//! the primary volume descriptor, directory records and file extents. Rock
//! Ridge, Joliet and multi-extent files are not supported.

extern crate alloc;

use alloc::vec;
use alloc::vec::Vec;
use core::fmt;

/// Size of an ISO 9660 sector, in bytes.
pub const SECTOR_SIZE: u64 = 2048;

/// Logical block number of the primary volume descriptor.
const PVD_LBA: u64 = 16;

/// Offset of the root directory record inside the primary volume descriptor.
const ROOT_RECORD_OFFSET: usize = 156;

/// Directory listings and files larger than this are refused, so that looking
/// into a huge or corrupt image cannot exhaust the console's memory.
const MAX_READ_SIZE: u32 = 4 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    /// The storage under the image failed, or the image is truncated.
    Io,
    /// The data does not start with an ISO 9660 primary volume descriptor.
    NotIso9660,
    /// A directory or file exceeded the accepted size.
    TooLarge,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Error::Io => "read error",
            Error::NotIso9660 => "not an ISO 9660 image",
            Error::TooLarge => "file too large",
        })
    }
}

/// A source of bytes addressable by absolute offset, such as an open file.
pub trait ReadAt {
    /// Reads up to `buf.len()` bytes starting at `offset`.
    ///
    /// Returns the number of bytes read, which is 0 at the end of the data.
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<usize, Error>;
}

impl ReadAt for [u8] {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<usize, Error> {
        let Ok(start) = usize::try_from(offset) else {
            return Ok(0);
        };
        let Some(src) = self.get(start..) else {
            return Ok(0);
        };
        let len = src.len().min(buf.len());
        buf[..len].copy_from_slice(&src[..len]);
        Ok(len)
    }
}

// Readers are handed around by reference, as in `&file` or `&[u8]`.
impl<T: ReadAt + ?Sized> ReadAt for &T {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<usize, Error> {
        (**self).read_at(offset, buf)
    }
}

impl<T: ReadAt + ?Sized> ReadAt for &mut T {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<usize, Error> {
        (**self).read_at(offset, buf)
    }
}

fn read_exact<R: ReadAt + ?Sized>(r: &R, offset: u64, buf: &mut [u8]) -> Result<(), Error> {
    let mut done = 0;
    while done < buf.len() {
        let n = r.read_at(offset + done as u64, &mut buf[done..])?;
        if n == 0 {
            return Err(Error::Io);
        }
        done += n;
    }
    Ok(())
}

/// A file or directory in the image.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Node {
    extent_lba: u32,
    extent_len: u32,
    is_dir: bool,
}

impl Node {
    /// Size of the content, in bytes.
    pub fn len(self) -> u32 {
        self.extent_len
    }

    /// Whether this is a directory.
    pub fn is_dir(self) -> bool {
        self.is_dir
    }
}

fn parse_record(record: &[u8]) -> Option<Node> {
    record.len().checked_sub(34)?;
    Some(Node {
        extent_lba: u32::from_le_bytes(record[2..6].try_into().ok()?),
        extent_len: u32::from_le_bytes(record[10..14].try_into().ok()?),
        is_dir: record[25] & 0x02 != 0,
    })
}

/// Reads and validates the primary volume descriptor.
///
/// The whole 2048-byte sector is returned so that callers can inspect it
/// further: PSP images repeat the title ID in its application-use area.
pub fn read_primary_volume<R: ReadAt + ?Sized>(r: &R) -> Result<Vec<u8>, Error> {
    let mut pvd = vec![0u8; SECTOR_SIZE as usize];
    read_exact(r, PVD_LBA * SECTOR_SIZE, &mut pvd)?;
    if pvd[0] != 1 || &pvd[1..6] != b"CD001" {
        return Err(Error::NotIso9660);
    }
    Ok(pvd)
}

/// The root directory, taken from a primary volume descriptor.
pub fn root_directory(pvd: &[u8]) -> Option<Node> {
    let root = parse_record(pvd.get(ROOT_RECORD_OFFSET..)?)?;
    root.is_dir.then_some(root)
}

/// Compares a directory record name with the wanted name.
///
/// ISO 9660 names may carry a version suffix (`PARAM.SFO;1`) and are matched
/// case-insensitively.
fn names_equal(iso_name: &[u8], wanted: &[u8]) -> bool {
    let end = iso_name
        .iter()
        .position(|&b| b == b';')
        .unwrap_or(iso_name.len());
    let iso_name = &iso_name[..end];
    iso_name.len() == wanted.len()
        && iso_name
            .iter()
            .zip(wanted)
            .all(|(a, b)| a.eq_ignore_ascii_case(b))
}

/// Calls `f` for every entry of a directory's content.
fn for_each_entry(dir: &[u8], mut f: impl FnMut(Node, &[u8])) {
    let mut pos = 0;
    while pos < dir.len() {
        let record_len = dir[pos] as usize;

        // A zero length marks the rest of the sector as unused.
        if record_len == 0 {
            pos = (pos / SECTOR_SIZE as usize + 1) * SECTOR_SIZE as usize;
            continue;
        }

        let Some(record) = dir.get(pos..pos + record_len) else {
            break;
        };
        let (Some(node), Some(name_len)) = (parse_record(record), record.get(32)) else {
            break;
        };
        if let Some(name) = record.get(33..33 + *name_len as usize) {
            f(node, name);
        }

        pos += record_len;
    }
}

fn read_extent<R: ReadAt + ?Sized>(r: &R, node: Node) -> Result<Vec<u8>, Error> {
    if node.len() > MAX_READ_SIZE {
        return Err(Error::TooLarge);
    }
    let mut data = vec![0u8; node.len() as usize];
    read_exact(r, node.extent_lba as u64 * SECTOR_SIZE, &mut data)?;
    Ok(data)
}

/// Finds `name` inside the directory `dir`.
pub fn find_in_dir<R: ReadAt + ?Sized>(
    r: &R,
    dir: Node,
    name: &[u8],
) -> Result<Option<Node>, Error> {
    if !dir.is_dir() {
        return Ok(None);
    }
    let data = read_extent(r, dir)?;

    let mut found = None;
    for_each_entry(&data, |node, entry_name| {
        if found.is_none() && names_equal(entry_name, name) {
            found = Some(node);
        }
    });
    Ok(found)
}

/// Resolves a path such as `[b"PSP_GAME", b"PARAM.SFO"]` relative to `root`.
///
/// Intermediate components must be directories. Returns `Ok(None)` when any
/// component is missing.
pub fn lookup<R: ReadAt + ?Sized>(
    r: &R,
    root: Node,
    path: &[&[u8]],
) -> Result<Option<Node>, Error> {
    let mut dir = root;
    for (i, name) in path.iter().enumerate() {
        let last = i + 1 == path.len();
        match find_in_dir(r, dir, name)? {
            Some(node) if last => return Ok(Some(node)),
            Some(node) if node.is_dir() => dir = node,
            _ => return Ok(None),
        }
    }
    Ok(None)
}

/// Reads a whole file, refusing anything larger than `max_len` bytes.
pub fn read_file<R: ReadAt + ?Sized>(r: &R, node: Node, max_len: u32) -> Result<Vec<u8>, Error> {
    if node.len() > max_len {
        return Err(Error::TooLarge);
    }
    read_extent(r, node)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_prelude::*;

    /// Directory record flags bit for directories.
    const DIRECTORY: u8 = 0x02;

    /// Builds a directory record, as laid out by a formatter.
    fn record(lba: u32, len: u32, flags: u8, name: &[u8]) -> Vec<u8> {
        let mut rec = Vec::new();
        rec.push((33 + name.len()) as u8); // length of the record
        rec.push(0); // length of the extended attribute record
        rec.extend_from_slice(&lba.to_le_bytes());
        rec.extend_from_slice(&lba.to_be_bytes());
        rec.extend_from_slice(&len.to_le_bytes());
        rec.extend_from_slice(&len.to_be_bytes());
        rec.extend_from_slice(&[0; 7]); // recording time and friends
        rec.push(flags);
        rec.push(0); // file unit size
        rec.push(0); // interleave gap size
        rec.extend_from_slice(&0u16.to_le_bytes()); // volume sequence number
        rec.extend_from_slice(&0u16.to_be_bytes());
        rec.push(name.len() as u8);
        rec.extend_from_slice(name);
        rec
    }

    /// Lays out directory records, padding with zeros to sector boundaries.
    fn directory(records: &[Vec<u8>]) -> Vec<u8> {
        let mut dir = Vec::new();
        for rec in records {
            if (dir.len() % 2048) + rec.len() > 2048 {
                dir.resize(dir.len() + (2048 - dir.len() % 2048), 0);
            }
            dir.extend_from_slice(rec);
        }
        dir.resize((dir.len() + 2047) / 2048 * 2048, 0);
        dir
    }

    /// A volume descriptor whose root directory is `root_lba`.
    fn volume_descriptor(root_lba: u32) -> Vec<u8> {
        let mut pvd = vec![0u8; 2048];
        pvd[0] = 1;
        pvd[1..6].copy_from_slice(b"CD001");
        pvd[ROOT_RECORD_OFFSET..ROOT_RECORD_OFFSET + 34]
            .copy_from_slice(&record(root_lba, 2048, DIRECTORY, b"\0"));
        pvd
    }

    #[test]
    fn names_ignore_case_and_version() {
        assert!(names_equal(b"PARAM.SFO;1", b"PARAM.SFO"));
        assert!(names_equal(b"param.sfo", b"PARAM.SFO"));
        assert!(!names_equal(b"PARAM.SFO;1", b"PARAM"));
        assert!(!names_equal(b"SYSDIR", b"SYSDIR2"));
    }

    #[test]
    fn looks_up_a_nested_path() {
        // Root (LBA 18) holds PSP_GAME (LBA 19), which holds PARAM.SFO (LBA 20).
        let root = directory(&[record(19, 2048, DIRECTORY, b"PSP_GAME")]);
        let psp_game = directory(&[
            record(20, 512, 0, b"PARAM.SFO;1"),
            record(21, 2048, DIRECTORY, b"SYSDIR"),
        ]);
        let sfo = vec![0xAB; 512];

        let mut image = vec![0u8; 18 * 2048];
        image.extend_from_slice(&root);
        image.extend_from_slice(&psp_game);
        image.extend_from_slice(&sfo);
        let mut r = image.as_slice();

        let root_node = Node {
            extent_lba: 18,
            extent_len: 2048,
            is_dir: true,
        };
        let sfo_node = lookup(&mut r, root_node, &[b"PSP_GAME", b"param.sfo"])
            .unwrap()
            .unwrap();
        assert_eq!(read_file(&mut r, sfo_node, 1024).unwrap(), sfo);

        // A file is not a directory, and a missing component yields None.
        assert_eq!(
            lookup(&mut r, root_node, &[b"PSP_GAME", b"PARAM.SFO", b"X"]),
            Ok(None)
        );
        assert_eq!(lookup(&mut r, root_node, &[b"NOPE", b"X"]), Ok(None));
        assert_eq!(
            lookup(
                &mut r,
                Node {
                    extent_lba: 0,
                    extent_len: 0,
                    is_dir: false
                },
                &[b"X"]
            ),
            Ok(None)
        );
    }

    #[test]
    fn entries_that_span_sectors_are_all_visited() {
        // Enough records to cross several sector boundaries, with one of them
        // straddling a boundary.
        let count = 200;
        let records: Vec<Vec<u8>> = (0..count)
            .map(|i| record(i as u32, 1, 0, format!("FILE{:04}.BIN", i).as_bytes()))
            .collect();
        let dir = directory(&records);

        let mut seen = Vec::new();
        for_each_entry(&dir, |_, name| {
            seen.push(String::from_utf8(name.to_vec()).unwrap())
        });
        assert_eq!(seen.len(), count);
        assert_eq!(seen[0], "FILE0000.BIN");
        assert_eq!(seen[count - 1], "FILE0199.BIN");
        seen.sort_unstable();
        seen.dedup();
        assert_eq!(seen.len(), count);

        let node = Node {
            extent_lba: 0,
            extent_len: dir.len() as u32,
            is_dir: true,
        };
        let mut r = dir.as_slice();
        assert_eq!(
            find_in_dir(&mut r, node, b"FILE0199.BIN")
                .unwrap()
                .unwrap()
                .len(),
            1
        );
        assert_eq!(find_in_dir(&mut r, node, b"FILE0200.BIN"), Ok(None));
    }

    #[test]
    fn primary_volume_descriptor_is_validated() {
        let mut image = vec![0u8; 16 * 2048];
        image.extend_from_slice(&volume_descriptor(18));
        let mut r = image.as_slice();

        let pvd = read_primary_volume(&mut r).unwrap();
        let root = root_directory(&pvd).unwrap();
        assert_eq!((root.extent_lba, root.is_dir()), (18, true));

        // Garbage instead of a volume descriptor, and a truncated image.
        let zeros = vec![0u8; 17 * 2048];
        assert_eq!(
            read_primary_volume(&mut zeros.as_slice()),
            Err(Error::NotIso9660)
        );
        assert_eq!(
            read_primary_volume(&mut [0u8; 100].as_slice()),
            Err(Error::Io)
        );
    }

    #[test]
    fn a_root_that_is_not_a_directory_is_rejected() {
        let mut pvd = volume_descriptor(18);
        pvd[ROOT_RECORD_OFFSET + 25] = 0;
        assert_eq!(root_directory(&pvd), None);
        assert_eq!(root_directory(&[0u8; 100]), None);
    }

    #[test]
    fn oversized_and_truncated_reads_are_refused() {
        let big_file = Node {
            extent_lba: 0,
            extent_len: 100,
            is_dir: false,
        };
        assert_eq!(
            read_file(&mut [0u8; 0].as_slice(), big_file, 10),
            Err(Error::TooLarge)
        );

        // The same through a mutable reference to a reader, as file handles use.
        let mut short = [0u8; 50];
        let mut r = short.as_mut_slice();
        assert_eq!(read_file(&mut r, big_file, 10), Err(Error::TooLarge));
        assert_eq!(read_file(&mut r, big_file, 100), Err(Error::Io));
    }
}
