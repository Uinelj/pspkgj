//! Minimal PNG thumbnail decoder and thumb-cache format.
//!
//! Kept in the host-testable library. Only non-interlaced PNGs up to
//! 384×384 are accepted, which covers PSP `ICON0.PNG` files and PSN store
//! covers. Decoded pixels are box-filtered down to a small RGBA thumbnail so
//! the PSP UI can blit them directly without decoding again.

extern crate alloc;

use alloc::vec;
use alloc::vec::Vec;
use core::fmt;

use miniz_oxide::inflate::decompress_to_vec_zlib_with_limit;

/// Width and height of a cached thumbnail.
pub const THUMB_SIZE: usize = 14;
/// Pixel count of a cached thumbnail.
pub const THUMB_PIXELS: usize = THUMB_SIZE * THUMB_SIZE;
/// RGBA byte length of a cached thumbnail.
pub const THUMB_BYTES: usize = THUMB_PIXELS * 4;

/// RGBA pixels in row-major order.
pub type Thumb = [u8; THUMB_BYTES];

const PNG_SIGNATURE: &[u8; 8] = b"\x89PNG\r\n\x1a\n";
const MAX_DIMENSION: u32 = 384;
const MAX_RAW_BYTES: usize =
    (MAX_DIMENSION as usize) * (MAX_DIMENSION as usize) * 8 + MAX_DIMENSION as usize;
const THUMB_MAGIC: &[u8; 4] = b"PKGT";
const THUMB_VERSION: u8 = 1;
const THUMB_HEADER_BYTES: usize = 8;
/// Size of a `.thumb` cache file.
pub const THUMB_CACHE_BYTES: usize = THUMB_HEADER_BYTES + THUMB_BYTES;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    NotPng,
    Unsupported,
    TooLarge,
    Corrupt,
    Inflate,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Error::NotPng => "not a PNG image",
            Error::Unsupported => "unsupported PNG format",
            Error::TooLarge => "PNG image is too large",
            Error::Corrupt => "corrupt PNG image",
            Error::Inflate => "PNG decompression failed",
        })
    }
}

struct Ihdr {
    width: u32,
    height: u32,
    bit_depth: u8,
    color_type: u8,
}

fn read_u32(data: &[u8], pos: usize) -> Option<u32> {
    let bytes = data.get(pos..pos + 4)?;
    Some(u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
}

fn paeth(a: u8, b: u8, c: u8) -> u8 {
    let p = a as i32 + b as i32 - c as i32;
    let pa = (p - a as i32).abs();
    let pb = (p - b as i32).abs();
    let pc = (p - c as i32).abs();
    if pa <= pb && pa <= pc {
        a
    } else if pb <= pc {
        b
    } else {
        c
    }
}

fn scale_to_8(value: u32, bit_depth: u8) -> u8 {
    match bit_depth {
        1 => {
            if value != 0 {
                255
            } else {
                0
            }
        }
        2 => (value * 85) as u8,
        4 => (value * 17) as u8,
        8 => value as u8,
        _ => (value >> 8) as u8,
    }
}

fn subbyte_sample(row: &[u8], x: usize, bit_depth: u8) -> u32 {
    let bits = bit_depth as usize;
    let bit_index = x * bits;
    let byte = row[bit_index / 8];
    let shift = 8 - bits - (bit_index % 8);
    ((byte >> shift) & ((1u8 << bits) - 1)) as u32
}

fn sample_pixel(
    row: &[u8],
    x: usize,
    channels: usize,
    ihdr: &Ihdr,
    palette: &[[u8; 3]; 256],
    palette_alpha: &[u8; 256],
) -> Result<[u8; 4], Error> {
    let sample = |channel: usize| -> u32 {
        let index = x * channels + channel;
        if ihdr.bit_depth == 16 {
            let offset = index * 2;
            u16::from_be_bytes([row[offset], row[offset + 1]]) as u32
        } else {
            row[index] as u32
        }
    };

    match ihdr.color_type {
        0 => {
            let value = if ihdr.bit_depth < 8 {
                subbyte_sample(row, x, ihdr.bit_depth)
            } else {
                sample(0)
            };
            let gray = scale_to_8(value, ihdr.bit_depth);
            Ok([gray, gray, gray, 255])
        }
        2 => Ok([
            scale_to_8(sample(0), ihdr.bit_depth),
            scale_to_8(sample(1), ihdr.bit_depth),
            scale_to_8(sample(2), ihdr.bit_depth),
            255,
        ]),
        3 => {
            let index = if ihdr.bit_depth < 8 {
                subbyte_sample(row, x, ihdr.bit_depth) as usize
            } else {
                sample(0) as usize
            };
            let Some(rgb) = palette.get(index) else {
                return Err(Error::Corrupt);
            };
            Ok([rgb[0], rgb[1], rgb[2], palette_alpha[index]])
        }
        4 => {
            let gray = scale_to_8(sample(0), ihdr.bit_depth);
            let alpha = scale_to_8(sample(1), ihdr.bit_depth);
            Ok([gray, gray, gray, alpha])
        }
        6 => Ok([
            scale_to_8(sample(0), ihdr.bit_depth),
            scale_to_8(sample(1), ihdr.bit_depth),
            scale_to_8(sample(2), ihdr.bit_depth),
            scale_to_8(sample(3), ihdr.bit_depth),
        ]),
        _ => Err(Error::Unsupported),
    }
}

fn downsample_box(rgba: &[u8], width: u32, height: u32) -> Thumb {
    let width = width as usize;
    let height = height as usize;
    let mut out = [0u8; THUMB_BYTES];

    for dy in 0..THUMB_SIZE {
        let y0 = (dy * height) / THUMB_SIZE;
        let mut y1 = ((dy + 1) * height + THUMB_SIZE - 1) / THUMB_SIZE;
        if y1 <= y0 {
            y1 = y0 + 1;
        }
        let y1 = y1.min(height);

        for dx in 0..THUMB_SIZE {
            let x0 = (dx * width) / THUMB_SIZE;
            let mut x1 = ((dx + 1) * width + THUMB_SIZE - 1) / THUMB_SIZE;
            if x1 <= x0 {
                x1 = x0 + 1;
            }
            let x1 = x1.min(width);

            let mut r_sum = 0u64;
            let mut g_sum = 0u64;
            let mut b_sum = 0u64;
            let mut a_sum = 0u64;
            let mut count = 0u64;

            for sy in y0..y1 {
                for sx in x0..x1 {
                    let offset = (sy * width + sx) * 4;
                    let alpha = rgba[offset + 3] as u64;
                    r_sum += rgba[offset] as u64 * alpha;
                    g_sum += rgba[offset + 1] as u64 * alpha;
                    b_sum += rgba[offset + 2] as u64 * alpha;
                    a_sum += alpha;
                    count += 1;
                }
            }

            let offset = (dy * THUMB_SIZE + dx) * 4;
            if a_sum > 0 {
                out[offset] = (r_sum / a_sum) as u8;
                out[offset + 1] = (g_sum / a_sum) as u8;
                out[offset + 2] = (b_sum / a_sum) as u8;
            }
            if count > 0 {
                out[offset + 3] = (a_sum / count) as u8;
            }
        }
    }
    out
}

/// Decodes a non-interlaced PNG into a 14×14 RGBA thumbnail.
pub fn decode_thumbnail(data: &[u8]) -> Result<Thumb, Error> {
    if data.len() < PNG_SIGNATURE.len() || &data[..PNG_SIGNATURE.len()] != PNG_SIGNATURE {
        return Err(Error::NotPng);
    }

    let mut pos = PNG_SIGNATURE.len();
    let mut ihdr: Option<Ihdr> = None;
    let mut palette = [[0u8; 3]; 256];
    let mut palette_alpha = [255u8; 256];
    let mut idat = Vec::new();
    let mut saw_iend = false;

    while pos + 12 <= data.len() {
        let length = read_u32(data, pos).ok_or(Error::Corrupt)? as usize;
        pos += 4;
        let kind = data.get(pos..pos + 4).ok_or(Error::Corrupt)?;
        pos += 4;
        let end = pos
            .checked_add(length)
            .filter(|&end| end.checked_add(4).is_some_and(|last| last <= data.len()))
            .ok_or(Error::Corrupt)?;
        let body = &data[pos..end];

        match kind {
            b"IHDR" => {
                if length != 13 || ihdr.is_some() {
                    return Err(Error::Corrupt);
                }
                let width = read_u32(body, 0).ok_or(Error::Corrupt)?;
                let height = read_u32(body, 4).ok_or(Error::Corrupt)?;
                let bit_depth = body[8];
                let color_type = body[9];
                let compression = body[10];
                let filter = body[11];
                let interlace = body[12];
                if width == 0 || height == 0 {
                    return Err(Error::Corrupt);
                }
                if width > MAX_DIMENSION || height > MAX_DIMENSION {
                    return Err(Error::TooLarge);
                }
                if compression != 0 || filter != 0 || interlace != 0 {
                    return Err(Error::Unsupported);
                }
                let channels = match color_type {
                    0 | 3 => 1,
                    2 => 3,
                    4 => 2,
                    6 => 4,
                    _ => return Err(Error::Unsupported),
                };
                let valid_depth = match color_type {
                    0 => matches!(bit_depth, 1 | 2 | 4 | 8 | 16),
                    2 | 4 | 6 => matches!(bit_depth, 8 | 16),
                    3 => matches!(bit_depth, 1 | 2 | 4 | 8),
                    _ => false,
                };
                if !valid_depth {
                    return Err(Error::Unsupported);
                }
                let bits_per_pixel = channels * bit_depth as usize;
                let row_bytes = ((width as usize * bits_per_pixel) + 7) / 8;
                let raw_len = (height as usize)
                    .checked_mul(row_bytes + 1)
                    .ok_or(Error::TooLarge)?;
                if raw_len > MAX_RAW_BYTES {
                    return Err(Error::TooLarge);
                }
                ihdr = Some(Ihdr {
                    width,
                    height,
                    bit_depth,
                    color_type,
                });
            }
            b"PLTE" => {
                if length == 0 || length > 768 || length % 3 != 0 {
                    return Err(Error::Corrupt);
                }
                for (i, chunk) in body.chunks_exact(3).enumerate() {
                    palette[i] = [chunk[0], chunk[1], chunk[2]];
                }
            }
            b"tRNS" => {
                for (i, &alpha) in body.iter().take(256).enumerate() {
                    palette_alpha[i] = alpha;
                }
            }
            b"IDAT" => idat.extend_from_slice(body),
            b"IEND" => {
                saw_iend = true;
                break;
            }
            _ => {}
        }
        pos = end + 4;
    }

    let ihdr = ihdr.ok_or(Error::Corrupt)?;
    if idat.is_empty() && !saw_iend {
        return Err(Error::Corrupt);
    }
    if idat.is_empty() {
        return Err(Error::Corrupt);
    }

    let channels = match ihdr.color_type {
        0 | 3 => 1,
        2 => 3,
        4 => 2,
        6 => 4,
        _ => return Err(Error::Unsupported),
    };
    let bits_per_pixel = channels * ihdr.bit_depth as usize;
    let row_bytes = ((ihdr.width as usize * bits_per_pixel) + 7) / 8;
    let expected = (ihdr.height as usize) * (row_bytes + 1);
    let inflated =
        decompress_to_vec_zlib_with_limit(&idat, expected).map_err(|_| Error::Inflate)?;
    if inflated.len() != expected {
        return Err(Error::Corrupt);
    }

    let bytes_per_pixel = (bits_per_pixel + 7) / 8;
    let mut prev = vec![0u8; row_bytes];
    let mut current = vec![0u8; row_bytes];
    let mut rgba = vec![0u8; ihdr.width as usize * ihdr.height as usize * 4];

    for y in 0..ihdr.height as usize {
        let base = y * (row_bytes + 1);
        let filter = inflated[base];
        current.copy_from_slice(&inflated[base + 1..base + 1 + row_bytes]);

        for x in 0..row_bytes {
            let left = if x >= bytes_per_pixel {
                current[x - bytes_per_pixel]
            } else {
                0
            };
            let up = prev[x];
            let up_left = if x >= bytes_per_pixel {
                prev[x - bytes_per_pixel]
            } else {
                0
            };
            let predictor = match filter {
                0 => 0,
                1 => left,
                2 => up,
                3 => ((left as u16 + up as u16) >> 1) as u8,
                4 => paeth(left, up, up_left),
                _ => return Err(Error::Unsupported),
            };
            current[x] = current[x].wrapping_add(predictor);
        }

        for x in 0..ihdr.width as usize {
            let pixel = sample_pixel(&current, x, channels, &ihdr, &palette, &palette_alpha)?;
            let offset = (y * ihdr.width as usize + x) * 4;
            rgba[offset..offset + 4].copy_from_slice(&pixel);
        }
        core::mem::swap(&mut prev, &mut current);
    }

    Ok(downsample_box(&rgba, ihdr.width, ihdr.height))
}

/// Serializes a thumbnail into the small on-device `.thumb` cache format.
pub fn encode_thumb_cache(thumb: &Thumb) -> [u8; THUMB_CACHE_BYTES] {
    let mut out = [0u8; THUMB_CACHE_BYTES];
    out[..4].copy_from_slice(THUMB_MAGIC);
    out[4] = THUMB_SIZE as u8;
    out[5] = THUMB_SIZE as u8;
    out[6] = THUMB_VERSION;
    out[THUMB_HEADER_BYTES..].copy_from_slice(thumb);
    out
}

/// Parses a `.thumb` cache file, rejecting wrong sizes or versions.
pub fn decode_thumb_cache(data: &[u8]) -> Option<Thumb> {
    if data.len() != THUMB_CACHE_BYTES
        || &data[..4] != THUMB_MAGIC
        || data[4] != THUMB_SIZE as u8
        || data[5] != THUMB_SIZE as u8
        || data[6] != THUMB_VERSION
    {
        return None;
    }
    let mut out = [0u8; THUMB_BYTES];
    out.copy_from_slice(&data[THUMB_HEADER_BYTES..]);
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chunk(kind: &[u8; 4], body: &[u8], out: &mut Vec<u8>) {
        out.extend_from_slice(&(body.len() as u32).to_be_bytes());
        out.extend_from_slice(kind);
        out.extend_from_slice(body);
        out.extend_from_slice(&[0u8; 4]); // decoder intentionally ignores CRC
    }

    fn make_png(width: u32, height: u32, color_type: u8, bit_depth: u8, raw: &[u8]) -> Vec<u8> {
        let mut png = Vec::new();
        png.extend_from_slice(PNG_SIGNATURE);
        let mut ihdr = Vec::new();
        ihdr.extend_from_slice(&width.to_be_bytes());
        ihdr.extend_from_slice(&height.to_be_bytes());
        ihdr.extend_from_slice(&[bit_depth, color_type, 0, 0, 0]);
        chunk(b"IHDR", &ihdr, &mut png);
        let compressed = miniz_oxide::deflate::compress_to_vec_zlib(raw, 6);
        chunk(b"IDAT", &compressed, &mut png);
        chunk(b"IEND", &[], &mut png);
        png
    }

    #[test]
    fn decodes_and_downscales_rgba() {
        let mut raw = Vec::new();
        for y in 0..8u8 {
            raw.push(0); // filter: none
            for x in 0..8u8 {
                raw.extend_from_slice(&[x * 32, y * 32, 80, 255]);
            }
        }
        let png = make_png(8, 8, 6, 8, &raw);
        let thumb = decode_thumbnail(&png).unwrap();
        // Top-left and bottom-right areas should differ in red/green.
        let tl = &thumb[0..4];
        let br = &thumb[(THUMB_PIXELS - 1) * 4..];
        assert_eq!(tl[3], 255);
        assert_eq!(br[3], 255);
        assert!(tl[0] < br[0]);
        assert!(tl[1] < br[1]);
    }

    #[test]
    fn handles_indexed_palette_alpha_and_filters() {
        let mut png = Vec::new();
        png.extend_from_slice(PNG_SIGNATURE);
        let mut ihdr = Vec::new();
        ihdr.extend_from_slice(&2u32.to_be_bytes());
        ihdr.extend_from_slice(&2u32.to_be_bytes());
        ihdr.extend_from_slice(&[8, 3, 0, 0, 0]);
        chunk(b"IHDR", &ihdr, &mut png);
        chunk(b"PLTE", &[255, 0, 0, 0, 255, 0], &mut png);
        chunk(b"tRNS", &[255, 128], &mut png);
        // Each scanline: filter byte + two palette indexes.
        let raw = [0u8, 0, 1, 0, 0, 1];
        let compressed = miniz_oxide::deflate::compress_to_vec_zlib(&raw, 6);
        chunk(b"IDAT", &compressed, &mut png);
        chunk(b"IEND", &[], &mut png);
        let thumb = decode_thumbnail(&png).unwrap();
        // A 2-pixel image is expanded across the thumbnail: the left half is
        // opaque red and the right half is translucent green.
        assert_eq!(thumb[3], 255);
        assert!(thumb[0] > 0);
        let right = (THUMB_SIZE - 1) * 4;
        assert_eq!(thumb[right + 3], 128);
        assert!(thumb[right + 1] > 0);
    }

    #[test]
    fn reverses_scanline_filters() {
        // 2×1 RGBA with Sub filter: pixel 2 is stored as a delta from pixel 1.
        let raw = [
            1u8, 40, 20, 10, 255, // first pixel, left predictor is zero
            10, 5, 2, 0, // delta for second pixel
        ];
        let png = make_png(2, 1, 6, 8, &raw);
        let thumb = decode_thumbnail(&png).unwrap();
        assert_eq!(&thumb[..4], &[40, 20, 10, 255]);
        let right = (THUMB_SIZE - 1) * 4;
        assert_eq!(&thumb[right..right + 4], &[50, 25, 12, 255]);
    }

    #[test]
    fn rejects_invalid_or_oversized_pngs() {
        assert_eq!(decode_thumbnail(b"nope"), Err(Error::NotPng));
        let png = make_png(1, 1, 6, 8, &[0, 1, 2, 3, 4]);
        assert!(decode_thumbnail(&png).is_ok());
        let png = make_png(385, 1, 6, 8, &[]);
        assert_eq!(decode_thumbnail(&png), Err(Error::TooLarge));
    }

    #[test]
    fn thumb_cache_round_trips() {
        let mut thumb = [0u8; THUMB_BYTES];
        for (i, b) in thumb.iter_mut().enumerate() {
            *b = (i % 251) as u8;
        }
        let encoded = encode_thumb_cache(&thumb);
        assert_eq!(decode_thumb_cache(&encoded), Some(thumb));
        assert_eq!(decode_thumb_cache(&encoded[..10]), None);
        let mut broken = encoded;
        broken[0] ^= 1;
        assert_eq!(decode_thumb_cache(&broken), None);
    }
}
