//! LZRC decompressor used by PSP `NPUMDIMG` data blocks.
//!
//! The format is the range-coded LZ variant from Sony's PSP firmware, as
//! documented by the libkirk and PPSSPP implementations. `decompress` decodes
//! one compressed block into a caller-provided buffer.

use core::fmt;

/// Why an LZRC stream could not be decompressed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    /// The compressed stream ended in the middle of a range-coder symbol.
    Truncated,
    /// The stream asked to produce more bytes than the output buffer holds.
    OutputOverflow,
    /// A back-reference pointed before the start of the output.
    BadDistance,
    /// The stream contained an impossible or inconsistent symbol.
    Corrupt,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Error::Truncated => "truncated LZRC stream",
            Error::OutputOverflow => "LZRC output overflow",
            Error::BadDistance => "invalid LZRC back-reference",
            Error::Corrupt => "corrupt LZRC stream",
        })
    }
}

struct Models {
    bm_literal: [[u8; 256]; 8],
    bm_dist_bits: [[u8; 51]; 8],
    bm_dist: [[u8; 8]; 44],
    bm_match: [[u8; 8]; 8],
    bm_len: [[u8; 31]; 8],
}

impl Models {
    fn new() -> Self {
        Self {
            bm_literal: [[0x80; 256]; 8],
            bm_dist_bits: [[0x80; 51]; 8],
            bm_dist: [[0x80; 8]; 44],
            bm_match: [[0x80; 8]; 8],
            bm_len: [[0x80; 31]; 8],
        }
    }
}

struct RangeDecoder<'a> {
    input: &'a [u8],
    position: usize,
    range: u32,
    code: u32,
}

impl<'a> RangeDecoder<'a> {
    fn new(input: &'a [u8], code: u32) -> Self {
        Self {
            input,
            position: 5,
            range: 0xffff_ffff,
            code,
        }
    }

    fn normalize(&mut self) -> Result<(), Error> {
        if self.range < 0x0100_0000 {
            self.range <<= 8;
            let byte = *self.input.get(self.position).ok_or(Error::Truncated)?;
            self.position += 1;
            self.code = self.code.wrapping_shl(8).wrapping_add(byte as u32);
        }
        Ok(())
    }

    fn bit(&mut self, probability: &mut u8) -> Result<u32, Error> {
        self.normalize()?;
        let bound = (self.range >> 8) * (*probability as u32);
        let reduced = probability.wrapping_sub(*probability >> 3);
        if self.code < bound {
            self.range = bound;
            *probability = reduced.wrapping_add(31);
            Ok(1)
        } else {
            self.code = self.code.wrapping_sub(bound);
            self.range = self.range.wrapping_sub(bound);
            *probability = reduced;
            Ok(0)
        }
    }

    fn bittree(&mut self, probabilities: &mut [u8], limit: u32) -> Result<u32, Error> {
        let mut number = 1u32;
        while number < limit {
            let probability = probabilities
                .get_mut(number as usize)
                .ok_or(Error::Corrupt)?;
            let bit = self.bit(probability)?;
            number = (number << 1) + bit;
        }
        Ok(number)
    }

    fn number(&mut self, probabilities: &mut [u8], n: u32) -> Result<u32, Error> {
        let mut number = 1u32;

        if n > 3 {
            let probability = probabilities.get_mut(3).ok_or(Error::Corrupt)?;
            number = (number << 1) + self.bit(probability)?;
            if n > 4 {
                let probability = probabilities.get_mut(3).ok_or(Error::Corrupt)?;
                number = (number << 1) + self.bit(probability)?;
                if n > 5 {
                    self.normalize()?;
                    for _ in 0..(n - 5) {
                        self.range >>= 1;
                        number = number.wrapping_shl(1);
                        if self.code < self.range {
                            number = number.wrapping_add(1);
                        } else {
                            self.code = self.code.wrapping_sub(self.range);
                        }
                    }
                }
            }
        }

        for i in 0..n.min(3) {
            let probability = probabilities.get_mut(i as usize).ok_or(Error::Corrupt)?;
            let bit = self.bit(probability)?;
            number = (number << 1) + bit;
        }

        Ok(number)
    }
}

/// Decompresses one LZRC stream, returning the number of bytes written.
///
/// The output length is determined by the stream's end marker, so `out` must
/// be large enough for the whole block. A stream encoded in plain-text mode
/// (`lc & 0x80`) copies its payload directly.
pub fn decompress(input: &[u8], out: &mut [u8]) -> Result<usize, Error> {
    if input.len() < 5 {
        return Err(Error::Truncated);
    }

    let lc = input[0];
    let code = u32::from_be_bytes([input[1], input[2], input[3], input[4]]);

    if lc & 0x80 != 0 {
        let length = code as usize;
        if length > out.len() {
            return Err(Error::OutputOverflow);
        }
        if length > input.len() - 5 {
            return Err(Error::Truncated);
        }
        out[..length].copy_from_slice(&input[5..5 + length]);
        return Ok(length);
    }

    let mut decoder = RangeDecoder::new(input, code);
    let mut models = Models::new();

    let mut out_pos = 0usize;
    let mut last_byte = 0u8;
    let mut state = 0usize;

    loop {
        let is_match = decoder.bit(&mut models.bm_match[state][0])?;

        if is_match == 0 {
            if state > 0 {
                state -= 1;
            }

            let context = if lc < 32 {
                ((last_byte as u32) >> lc) & 0x07
            } else {
                0
            } as usize;
            let number = decoder.bittree(&mut models.bm_literal[context], 0x100)?;
            let byte = number.checked_sub(0x100).ok_or(Error::Corrupt)? as u8;

            if out_pos >= out.len() {
                return Err(Error::OutputOverflow);
            }
            out[out_pos] = byte;
            out_pos += 1;
            last_byte = byte;
        } else {
            let mut length_bits = 0u32;
            for step in 1..=7usize {
                let bit = decoder.bit(&mut models.bm_match[state][step])?;
                if bit == 0 {
                    break;
                }
                length_bits += 1;
            }

            let match_length = if length_bits == 0 {
                1
            } else {
                let len_state =
                    ((length_bits - 1) << 2) + (((out_pos << (length_bits - 1)) & 0x03) as u32);
                let len_state = len_state as usize;
                if len_state >= 31 {
                    return Err(Error::Corrupt);
                }
                let probabilities = models.bm_len[state]
                    .get_mut(len_state..len_state + 4)
                    .ok_or(Error::Corrupt)?;
                let value = decoder.number(probabilities, length_bits)?;
                if value == 0xff {
                    return Ok(out_pos);
                }
                value
            };

            let (dist_state, limit) = if match_length > 2 { (7, 44) } else { (0, 8) };
            let probabilities = models
                .bm_dist_bits
                .get_mut(length_bits as usize)
                .and_then(|row| row.get_mut(dist_state..))
                .ok_or(Error::Corrupt)?;
            let tree = decoder.bittree(probabilities, limit)?;
            let dist_bits = tree.checked_sub(limit).ok_or(Error::Corrupt)?;
            if dist_bits >= models.bm_dist.len() as u32 {
                return Err(Error::Corrupt);
            }

            let match_distance = if dist_bits > 0 {
                decoder.number(&mut models.bm_dist[dist_bits as usize], dist_bits)?
            } else {
                1
            };

            if match_distance == 0 || match_distance as usize > out_pos {
                return Err(Error::BadDistance);
            }

            let copy_length = match_length as usize + 1;
            if out_pos
                .checked_add(copy_length)
                .is_none_or(|end| end > out.len())
            {
                return Err(Error::OutputOverflow);
            }
            let distance = match_distance as usize;
            for _ in 0..copy_length {
                let byte = out[out_pos - distance];
                out[out_pos] = byte;
                out_pos += 1;
            }
            last_byte = out[out_pos - 1];
            state = 6 + ((out_pos + 1) & 1);
        }
    }
}

#[cfg(test)]
pub(crate) mod test_encode {
    use super::Models;
    use alloc::vec::Vec;

    struct Core {
        low: u64,
        range: u32,
        cache: u8,
        cache_size: u64,
        bytes: Vec<u8>,
    }

    impl Core {
        fn new() -> Self {
            Self {
                low: 0,
                range: 0xffff_ffff,
                cache: 0,
                cache_size: 1,
                bytes: Vec::new(),
            }
        }

        fn shift_low(&mut self) {
            let low32 = self.low as u32;
            let carry = (self.low >> 32) as u8;
            if low32 < 0xff00_0000 || carry != 0 {
                let mut temp = self.cache;
                loop {
                    self.bytes.push(temp.wrapping_add(carry));
                    temp = 0xff;
                    self.cache_size -= 1;
                    if self.cache_size == 0 {
                        break;
                    }
                }
                self.cache = (low32 >> 24) as u8;
            }
            self.cache_size += 1;
            self.low = (low32 << 8) as u64;
        }

        fn normalize(&mut self) {
            if self.range < 0x0100_0000 {
                self.range <<= 8;
                self.shift_low();
            }
        }

        fn bit(&mut self, probability: &mut u8, bit: u32) {
            self.normalize();
            let bound = (self.range >> 8) * (*probability as u32);
            let reduced = probability.wrapping_sub(*probability >> 3);
            if bit != 0 {
                self.range = bound;
                *probability = reduced.wrapping_add(31);
            } else {
                self.low = self.low.wrapping_add(bound as u64);
                self.range = self.range.wrapping_sub(bound);
                *probability = reduced;
            }
        }

        fn bittree(&mut self, probabilities: &mut [u8], target: u32) {
            let bits = 32 - target.leading_zeros();
            let mut number = 1u32;
            for shift in (0..bits - 1).rev() {
                let bit = (target >> shift) & 1;
                self.bit(&mut probabilities[number as usize], bit);
                number = (number << 1) | bit;
            }
        }

        fn number(&mut self, probabilities: &mut [u8], n: u32, target: u32) {
            assert!(n > 0 && n < 32);
            let bits = target - (1u32 << n);

            if n > 3 {
                self.bit(&mut probabilities[3], (bits >> (n - 1)) & 1);
                if n > 4 {
                    self.bit(&mut probabilities[3], (bits >> (n - 2)) & 1);
                    if n > 5 {
                        self.normalize();
                        for i in 0..(n - 5) {
                            let position = n - 3 - i;
                            let bit = (bits >> position) & 1;
                            self.range >>= 1;
                            if bit == 0 {
                                self.low = self.low.wrapping_add(self.range as u64);
                            }
                        }
                    }
                }
            }

            let low_bits = n.min(3);
            for i in 0..low_bits {
                let position = low_bits - 1 - i;
                self.bit(&mut probabilities[i as usize], (bits >> position) & 1);
            }
        }

        fn finish(mut self) -> Vec<u8> {
            for _ in 0..5 {
                self.shift_low();
            }
            self.bytes
        }
    }

    /// Test-only encoder that mirrors the decoder's probability model. It can
    /// produce literal, match and end-of-stream symbols for round-trip tests.
    pub(crate) struct Encoder {
        core: Core,
        models: Models,
        lc: u8,
        output: Vec<u8>,
        out_pos: usize,
        last_byte: u8,
        state: usize,
    }

    impl Encoder {
        pub(crate) fn new(lc: u8) -> Self {
            Self {
                core: Core::new(),
                models: Models::new(),
                lc: lc & 0x7f,
                output: Vec::new(),
                out_pos: 0,
                last_byte: 0,
                state: 0,
            }
        }

        pub(crate) fn literal(&mut self, byte: u8) {
            self.core.bit(&mut self.models.bm_match[self.state][0], 0);
            if self.state > 0 {
                self.state -= 1;
            }
            let context = (((self.last_byte as u32) >> self.lc) & 0x07) as usize;
            let mut number = 1u32;
            for shift in (0..8).rev() {
                let bit = ((byte >> shift) & 1) as u32;
                self.core
                    .bit(&mut self.models.bm_literal[context][number as usize], bit);
                number = (number << 1) | bit;
            }
            self.output.push(byte);
            self.out_pos += 1;
            self.last_byte = byte;
        }

        pub(crate) fn matched(&mut self, copy_length: usize, distance: u32) {
            assert!((2..=255).contains(&copy_length));
            assert!(distance >= 1 && distance as usize <= self.out_pos);

            self.core.bit(&mut self.models.bm_match[self.state][0], 1);

            let match_length = (copy_length - 1) as u32;
            let length_bits = if match_length == 1 {
                0
            } else {
                31 - match_length.leading_zeros()
            };
            let mut step = 0usize;
            for _ in 0..length_bits {
                step += 1;
                self.core
                    .bit(&mut self.models.bm_match[self.state][step], 1);
            }
            if length_bits < 7 {
                step += 1;
                self.core
                    .bit(&mut self.models.bm_match[self.state][step], 0);
            }

            if length_bits > 0 {
                let len_state = ((length_bits - 1) << 2)
                    + (((self.out_pos << (length_bits - 1)) & 0x03) as u32);
                let len_state = len_state as usize;
                let probabilities = &mut self.models.bm_len[self.state][len_state..len_state + 4];
                self.core.number(probabilities, length_bits, match_length);
            }

            let (dist_state, limit) = if match_length > 2 { (7, 44) } else { (0, 8) };
            let dist_bits = if distance == 1 {
                0
            } else {
                31 - distance.leading_zeros()
            };
            assert!(dist_bits < 44);
            let probabilities = &mut self.models.bm_dist_bits[length_bits as usize][dist_state..];
            self.core.bittree(probabilities, limit + dist_bits);
            if dist_bits > 0 {
                self.core.number(
                    &mut self.models.bm_dist[dist_bits as usize],
                    dist_bits,
                    distance,
                );
            }

            for _ in 0..copy_length {
                let byte = self.output[self.out_pos - distance as usize];
                self.output.push(byte);
                self.out_pos += 1;
            }
            self.last_byte = self.output[self.out_pos - 1];
            self.state = 6 + ((self.out_pos + 1) & 1);
        }

        pub(crate) fn end_of_stream(&mut self) {
            self.core.bit(&mut self.models.bm_match[self.state][0], 1);
            for step in 1..=7usize {
                self.core
                    .bit(&mut self.models.bm_match[self.state][step], 1);
            }
            let length_bits = 7u32;
            let len_state =
                ((length_bits - 1) << 2) + (((self.out_pos << (length_bits - 1)) & 0x03) as u32);
            let len_state = len_state as usize;
            let probabilities = &mut self.models.bm_len[self.state][len_state..len_state + 4];
            self.core.number(probabilities, length_bits, 0xff);
        }

        pub(crate) fn finish(self) -> Vec<u8> {
            let bytes = self.core.finish();
            let mut out = Vec::with_capacity(1 + bytes.len().saturating_sub(1));
            out.push(self.lc);
            // The range encoder's first byte is a carry placeholder.
            if bytes.len() > 1 {
                out.extend_from_slice(&bytes[1..]);
            }
            out
        }
    }

    pub(crate) fn encode_literals(data: &[u8]) -> Vec<u8> {
        let mut encoder = Encoder::new(0);
        for &byte in data {
            encoder.literal(byte);
        }
        encoder.end_of_stream();
        encoder.finish()
    }

    pub(crate) fn encode_rle(data: &[u8]) -> Vec<u8> {
        let mut encoder = Encoder::new(0);
        let mut pos = 0usize;
        while pos < data.len() {
            if pos > 0 && data[pos] == data[pos - 1] {
                let mut run = 1usize;
                while pos + run < data.len() && data[pos + run] == data[pos - 1] {
                    run += 1;
                }
                while run >= 2 {
                    let copy = run.min(255);
                    encoder.matched(copy, 1);
                    pos += copy;
                    run -= copy;
                }
                if run == 1 {
                    encoder.literal(data[pos]);
                    pos += 1;
                }
            } else {
                encoder.literal(data[pos]);
                pos += 1;
            }
        }
        encoder.end_of_stream();
        encoder.finish()
    }
}

#[cfg(test)]
mod tests {
    use super::test_encode::{Encoder, encode_literals, encode_rle};
    use super::*;
    use crate::test_prelude::*;

    #[test]
    fn plain_stream_copies_payload() {
        let mut input = vec![0x80];
        input.extend_from_slice(&11u32.to_be_bytes());
        input.extend_from_slice(b"hello world");

        let mut out = [0u8; 16];
        assert_eq!(decompress(&input, &mut out).unwrap(), 11);
        assert_eq!(&out[..11], b"hello world");

        let mut too_small = [0u8; 4];
        assert_eq!(
            decompress(&input, &mut too_small),
            Err(Error::OutputOverflow)
        );
        assert_eq!(decompress(&input[..8], &mut out), Err(Error::Truncated));
    }

    #[test]
    fn literal_stream_round_trips() {
        let data: Vec<u8> = (0..=255u8)
            .chain(b"pkgp LZRC test".iter().copied())
            .collect();
        let encoded = encode_literals(&data);
        let mut out = vec![0u8; data.len() + 8];
        let length = decompress(&encoded, &mut out).unwrap();
        assert_eq!(length, data.len());
        assert_eq!(&out[..length], data.as_slice());
    }

    #[test]
    fn matches_cover_overlap_and_distances() {
        let mut encoder = Encoder::new(0);
        encoder.literal(b'a');
        encoder.matched(2, 1);
        encoder.literal(b'b');
        encoder.literal(b'c');
        // Copy "abc" from three bytes back.
        encoder.matched(3, 3);
        encoder.end_of_stream();
        let encoded = encoder.finish();

        let mut out = [0u8; 16];
        let length = decompress(&encoded, &mut out).unwrap();
        assert_eq!(&out[..length], b"aaabcabc");
    }

    #[test]
    fn all_match_length_classes_round_trip() {
        let lengths = [
            2usize, 3, 4, 5, 6, 7, 8, 9, 15, 16, 31, 32, 63, 64, 127, 128, 255,
        ];
        let total = 1 + lengths.iter().sum::<usize>();
        let expected = vec![b'k'; total];

        let mut encoder = Encoder::new(0);
        encoder.literal(b'k');
        for &length in &lengths {
            encoder.matched(length, 1);
        }
        encoder.end_of_stream();
        let encoded = encoder.finish();

        let mut out = vec![0u8; expected.len()];
        let decoded = decompress(&encoded, &mut out).unwrap();
        assert_eq!(decoded, expected.len());
        assert_eq!(out, expected);
    }

    #[test]
    fn long_rle_block_and_nonzero_distance() {
        let data = vec![0x5au8; 2048];
        let encoded = encode_rle(&data);
        assert!(encoded.len() < 64, "RLE stream was {} bytes", encoded.len());
        let mut out = vec![0u8; data.len()];
        assert_eq!(decompress(&encoded, &mut out).unwrap(), data.len());
        assert_eq!(out, data);

        // 300 literal bytes followed by a four-byte match at distance 300;
        // this exercises a multi-bit rc_number for the distance.
        let prefix: Vec<u8> = (0..300u32).map(|i| (i * 7) as u8).collect();
        let mut expected = prefix.clone();
        expected.extend_from_slice(&prefix[..4]);

        let mut encoder = Encoder::new(2);
        for &byte in &prefix {
            encoder.literal(byte);
        }
        encoder.matched(4, 300);
        encoder.end_of_stream();
        let encoded = encoder.finish();

        let mut out = vec![0u8; expected.len()];
        let length = decompress(&encoded, &mut out).unwrap();
        assert_eq!(length, expected.len());
        assert_eq!(out, expected);
    }

    #[test]
    fn malformed_streams_are_rejected() {
        let mut out = [0u8; 64];
        assert_eq!(decompress(&[0; 4], &mut out), Err(Error::Truncated));

        // A valid stream cut off before its end marker has to fail instead of
        // silently reporting a short block.
        let encoded = encode_literals(b"hello world, this is an LZRC block");
        assert_eq!(
            decompress(&encoded[..encoded.len() / 2], &mut out),
            Err(Error::Truncated)
        );

        // A literal that does not fit in the output buffer.
        let encoded = encode_literals(b"too long");
        let mut tiny = [0u8; 3];
        assert_eq!(decompress(&encoded, &mut tiny), Err(Error::OutputOverflow));
    }
}
