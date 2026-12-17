//! Reader for PARAM.SFO, the parameter file that carries a game's title,
//! title ID, required firmware version and so on.
//!
//! Layout (all integers little-endian):
//!
//! ```text
//! 0x00  "\0PSF"  version(u32)  key_table_offset(u32)  data_table_offset(u32)  count(u32)
//! 0x14  count * { key_offset(u16) format(u16) length(u32) capacity(u32) data_offset(u32) }
//! ```
//!
//! The high byte of `format` is the value type: `0` for raw bytes, `2` for a
//! NUL-terminated UTF-8 string and `4` for a 32-bit integer.

use core::fmt;

/// Maximum number of index entries accepted, to reject corrupt headers.
const MAX_ENTRIES: u32 = 4096;

/// A single parameter value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Value<'a> {
    /// A text parameter, without its terminating NUL.
    Str(&'a str),
    /// A 32-bit integer parameter.
    Int(u32),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    /// The data does not start with the PARAM.SFO magic.
    NotSfo,
    /// A table offset or index entry points outside of the data.
    Corrupt,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Error::NotSfo => "not a PARAM.SFO file",
            Error::Corrupt => "corrupt PARAM.SFO file",
        })
    }
}

fn u16_at(data: &[u8], offset: usize) -> Result<u16, Error> {
    let bytes = data.get(offset..offset + 2).ok_or(Error::Corrupt)?;
    Ok(u16::from_le_bytes([bytes[0], bytes[1]]))
}

fn u32_at(data: &[u8], offset: usize) -> Result<u32, Error> {
    let bytes = data.get(offset..offset + 4).ok_or(Error::Corrupt)?;
    Ok(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
}

/// Returns the value of the parameter `key`.
///
/// Returns `Ok(None)` when the parameter is absent. Keys are compared
/// case-insensitively.
pub fn get<'a>(data: &'a [u8], key: &str) -> Result<Option<Value<'a>>, Error> {
    if data.get(..4) != Some(b"\0PSF") {
        return Err(Error::NotSfo);
    }
    let key_table = u32_at(data, 8)? as usize;
    let data_table = u32_at(data, 12)? as usize;
    let count = u32_at(data, 16)?;
    if count > MAX_ENTRIES || key_table > data.len() || data_table > data.len() {
        return Err(Error::Corrupt);
    }

    for i in 0..count as usize {
        let entry = 0x14 + i * 16;
        let key_offset = u16_at(data, entry)? as usize;
        let format = u16_at(data, entry + 2)?;
        let length = u32_at(data, entry + 4)? as usize;
        let data_offset = u32_at(data, entry + 12)? as usize;

        let key_start = key_table.checked_add(key_offset).ok_or(Error::Corrupt)?;
        let key_data = data.get(key_start..).ok_or(Error::Corrupt)?;
        let key_end = key_data
            .iter()
            .position(|&b| b == 0)
            .ok_or(Error::Corrupt)?;
        if !key_data[..key_end].eq_ignore_ascii_case(key.as_bytes()) {
            continue;
        }

        let value_start = data_table.checked_add(data_offset).ok_or(Error::Corrupt)?;
        let value = data.get(value_start..).ok_or(Error::Corrupt)?;
        let value = value.get(..length).ok_or(Error::Corrupt)?;

        // The type of a value lives in the high byte of its format; 4 is a
        // 32-bit integer.
        return Ok(Some(if format >> 8 == 4 {
            Value::Int(u32_at(value, 0)?)
        } else {
            let text_end = value.iter().position(|&b| b == 0).unwrap_or(value.len());
            Value::Str(core::str::from_utf8(&value[..text_end]).map_err(|_| Error::Corrupt)?)
        }));
    }

    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_prelude::*;

    /// Builds a PARAM.SFO from `(key, value)` pairs.
    fn build_sfo(strings: &[(&str, &str)], ints: &[(&str, u32)]) -> Vec<u8> {
        let count = (strings.len() + ints.len()) as u32;
        let key_table = 0x14 + count as usize * 16;
        let mut keys = Vec::new();
        let mut key_offsets = Vec::new();
        for key in strings
            .iter()
            .map(|(key, _)| key)
            .chain(ints.iter().map(|(key, _)| key))
        {
            key_offsets.push(keys.len());
            keys.extend_from_slice(key.as_bytes());
            keys.push(0);
        }
        let data_table = key_table + keys.len();
        let mut data = Vec::new();
        let mut data_offsets = Vec::new();
        for (_, value) in strings {
            data_offsets.push(data.len());
            data.extend_from_slice(value.as_bytes());
            data.push(0);
        }
        for (_, value) in ints {
            data_offsets.push(data.len());
            data.extend_from_slice(&value.to_le_bytes());
        }

        let mut sfo = Vec::new();
        sfo.extend_from_slice(b"\0PSF");
        sfo.extend_from_slice(&0x0101u32.to_le_bytes()); // version 1.1
        sfo.extend_from_slice(&(key_table as u32).to_le_bytes());
        sfo.extend_from_slice(&(data_table as u32).to_le_bytes());
        sfo.extend_from_slice(&count.to_le_bytes());
        for (i, (_, value)) in strings.iter().enumerate() {
            let capacity = value.len() as u32 + 1;
            sfo.extend_from_slice(&(key_offsets[i] as u16).to_le_bytes());
            sfo.extend_from_slice(&0x0204u16.to_le_bytes()); // UTF-8 string
            sfo.extend_from_slice(&capacity.to_le_bytes());
            sfo.extend_from_slice(&capacity.to_le_bytes());
            sfo.extend_from_slice(&(data_offsets[i] as u32).to_le_bytes());
        }
        for (i, (_, _)) in ints.iter().enumerate() {
            sfo.extend_from_slice(&(key_offsets[strings.len() + i] as u16).to_le_bytes());
            sfo.extend_from_slice(&0x0404u16.to_le_bytes()); // 32-bit integer
            sfo.extend_from_slice(&4u32.to_le_bytes());
            sfo.extend_from_slice(&4u32.to_le_bytes());
            sfo.extend_from_slice(&(data_offsets[strings.len() + i] as u32).to_le_bytes());
        }
        sfo.extend_from_slice(&keys);
        sfo.extend_from_slice(&data);
        sfo
    }

    #[test]
    fn reads_strings_and_integers() {
        let sfo = build_sfo(
            &[("TITLE", "WipEout Pure"), ("DISC_ID", "UCUS-98612")],
            &[("PARENTAL_LEVEL", 3), ("PSP_SYSTEM_VER", 0x00000272)],
        );

        assert_eq!(get(&sfo, "TITLE"), Ok(Some(Value::Str("WipEout Pure"))));
        assert_eq!(get(&sfo, "DISC_ID"), Ok(Some(Value::Str("UCUS-98612"))));
        assert_eq!(get(&sfo, "PARENTAL_LEVEL"), Ok(Some(Value::Int(3))));
        assert_eq!(get(&sfo, "psp_system_ver"), Ok(Some(Value::Int(0x272))));
        assert_eq!(get(&sfo, "NO_SUCH_KEY"), Ok(None));
    }

    #[test]
    fn reads_an_empty_string() {
        let sfo = build_sfo(&[("TITLE", "")], &[]);
        assert_eq!(get(&sfo, "TITLE"), Ok(Some(Value::Str(""))));
    }

    #[test]
    fn rejects_bad_data() {
        assert_eq!(
            get(b"not an sfo at all...........", "TITLE"),
            Err(Error::NotSfo)
        );
        assert_eq!(get(b"\0PSF", "TITLE"), Err(Error::Corrupt));

        // A header claiming far too many entries.
        let mut bogus = b"\0PSF".to_vec();
        bogus.extend_from_slice(&[0; 12]);
        bogus.extend_from_slice(&u32::MAX.to_le_bytes());
        assert_eq!(get(&bogus, "TITLE"), Err(Error::Corrupt));

        // A key table offset outside of the data.
        let mut bogus = b"\0PSF".to_vec();
        bogus.extend_from_slice(&0x0101u32.to_le_bytes());
        bogus.extend_from_slice(&0xFFFF_FFF0u32.to_le_bytes());
        bogus.extend_from_slice(&[0; 12]);
        assert_eq!(get(&bogus, "TITLE"), Err(Error::Corrupt));
    }

    #[test]
    fn real_disc_ids_are_reported_verbatim() {
        // Title IDs as stored on disc: four characters, a dash, five digits.
        for id in ["ULUS-10101", "UCJS-10007", "NPEH-00042", "ULES-00123"] {
            let sfo = build_sfo(&[("DISC_ID", id)], &[]);
            assert_eq!(get(&sfo, "DISC_ID"), Ok(Some(Value::Str(id))));
        }
    }
}
