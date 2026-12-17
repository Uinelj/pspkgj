//! AES-128 primitives needed to unpack PSP PKG files.
//!
//! This is a small, dependency-free implementation for `no_std` targets. It
//! provides ECB encryption/decryption, the PKG's big-endian CTR mode, RFC 4493
//! CMAC, and the PSP's AMCTRL block-cipher mode used inside `NPUMDIMG` data.

const SBOX: [u8; 256] = [
    0x63, 0x7c, 0x77, 0x7b, 0xf2, 0x6b, 0x6f, 0xc5, 0x30, 0x01, 0x67, 0x2b, 0xfe, 0xd7, 0xab, 0x76,
    0xca, 0x82, 0xc9, 0x7d, 0xfa, 0x59, 0x47, 0xf0, 0xad, 0xd4, 0xa2, 0xaf, 0x9c, 0xa4, 0x72, 0xc0,
    0xb7, 0xfd, 0x93, 0x26, 0x36, 0x3f, 0xf7, 0xcc, 0x34, 0xa5, 0xe5, 0xf1, 0x71, 0xd8, 0x31, 0x15,
    0x04, 0xc7, 0x23, 0xc3, 0x18, 0x96, 0x05, 0x9a, 0x07, 0x12, 0x80, 0xe2, 0xeb, 0x27, 0xb2, 0x75,
    0x09, 0x83, 0x2c, 0x1a, 0x1b, 0x6e, 0x5a, 0xa0, 0x52, 0x3b, 0xd6, 0xb3, 0x29, 0xe3, 0x2f, 0x84,
    0x53, 0xd1, 0x00, 0xed, 0x20, 0xfc, 0xb1, 0x5b, 0x6a, 0xcb, 0xbe, 0x39, 0x4a, 0x4c, 0x58, 0xcf,
    0xd0, 0xef, 0xaa, 0xfb, 0x43, 0x4d, 0x33, 0x85, 0x45, 0xf9, 0x02, 0x7f, 0x50, 0x3c, 0x9f, 0xa8,
    0x51, 0xa3, 0x40, 0x8f, 0x92, 0x9d, 0x38, 0xf5, 0xbc, 0xb6, 0xda, 0x21, 0x10, 0xff, 0xf3, 0xd2,
    0xcd, 0x0c, 0x13, 0xec, 0x5f, 0x97, 0x44, 0x17, 0xc4, 0xa7, 0x7e, 0x3d, 0x64, 0x5d, 0x19, 0x73,
    0x60, 0x81, 0x4f, 0xdc, 0x22, 0x2a, 0x90, 0x88, 0x46, 0xee, 0xb8, 0x14, 0xde, 0x5e, 0x0b, 0xdb,
    0xe0, 0x32, 0x3a, 0x0a, 0x49, 0x06, 0x24, 0x5c, 0xc2, 0xd3, 0xac, 0x62, 0x91, 0x95, 0xe4, 0x79,
    0xe7, 0xc8, 0x37, 0x6d, 0x8d, 0xd5, 0x4e, 0xa9, 0x6c, 0x56, 0xf4, 0xea, 0x65, 0x7a, 0xae, 0x08,
    0xba, 0x78, 0x25, 0x2e, 0x1c, 0xa6, 0xb4, 0xc6, 0xe8, 0xdd, 0x74, 0x1f, 0x4b, 0xbd, 0x8b, 0x8a,
    0x70, 0x3e, 0xb5, 0x66, 0x48, 0x03, 0xf6, 0x0e, 0x61, 0x35, 0x57, 0xb9, 0x86, 0xc1, 0x1d, 0x9e,
    0xe1, 0xf8, 0x98, 0x11, 0x69, 0xd9, 0x8e, 0x94, 0x9b, 0x1e, 0x87, 0xe9, 0xce, 0x55, 0x28, 0xdf,
    0x8c, 0xa1, 0x89, 0x0d, 0xbf, 0xe6, 0x42, 0x68, 0x41, 0x99, 0x2d, 0x0f, 0xb0, 0x54, 0xbb, 0x16,
];

const INV_SBOX: [u8; 256] = [
    0x52, 0x09, 0x6a, 0xd5, 0x30, 0x36, 0xa5, 0x38, 0xbf, 0x40, 0xa3, 0x9e, 0x81, 0xf3, 0xd7, 0xfb,
    0x7c, 0xe3, 0x39, 0x82, 0x9b, 0x2f, 0xff, 0x87, 0x34, 0x8e, 0x43, 0x44, 0xc4, 0xde, 0xe9, 0xcb,
    0x54, 0x7b, 0x94, 0x32, 0xa6, 0xc2, 0x23, 0x3d, 0xee, 0x4c, 0x95, 0x0b, 0x42, 0xfa, 0xc3, 0x4e,
    0x08, 0x2e, 0xa1, 0x66, 0x28, 0xd9, 0x24, 0xb2, 0x76, 0x5b, 0xa2, 0x49, 0x6d, 0x8b, 0xd1, 0x25,
    0x72, 0xf8, 0xf6, 0x64, 0x86, 0x68, 0x98, 0x16, 0xd4, 0xa4, 0x5c, 0xcc, 0x5d, 0x65, 0xb6, 0x92,
    0x6c, 0x70, 0x48, 0x50, 0xfd, 0xed, 0xb9, 0xda, 0x5e, 0x15, 0x46, 0x57, 0xa7, 0x8d, 0x9d, 0x84,
    0x90, 0xd8, 0xab, 0x00, 0x8c, 0xbc, 0xd3, 0x0a, 0xf7, 0xe4, 0x58, 0x05, 0xb8, 0xb3, 0x45, 0x06,
    0xd0, 0x2c, 0x1e, 0x8f, 0xca, 0x3f, 0x0f, 0x02, 0xc1, 0xaf, 0xbd, 0x03, 0x01, 0x13, 0x8a, 0x6b,
    0x3a, 0x91, 0x11, 0x41, 0x4f, 0x67, 0xdc, 0xea, 0x97, 0xf2, 0xcf, 0xce, 0xf0, 0xb4, 0xe6, 0x73,
    0x96, 0xac, 0x74, 0x22, 0xe7, 0xad, 0x35, 0x85, 0xe2, 0xf9, 0x37, 0xe8, 0x1c, 0x75, 0xdf, 0x6e,
    0x47, 0xf1, 0x1a, 0x71, 0x1d, 0x29, 0xc5, 0x89, 0x6f, 0xb7, 0x62, 0x0e, 0xaa, 0x18, 0xbe, 0x1b,
    0xfc, 0x56, 0x3e, 0x4b, 0xc6, 0xd2, 0x79, 0x20, 0x9a, 0xdb, 0xc0, 0xfe, 0x78, 0xcd, 0x5a, 0xf4,
    0x1f, 0xdd, 0xa8, 0x33, 0x88, 0x07, 0xc7, 0x31, 0xb1, 0x12, 0x10, 0x59, 0x27, 0x80, 0xec, 0x5f,
    0x60, 0x51, 0x7f, 0xa9, 0x19, 0xb5, 0x4a, 0x0d, 0x2d, 0xe5, 0x7a, 0x9f, 0x93, 0xc9, 0x9c, 0xef,
    0xa0, 0xe0, 0x3b, 0x4d, 0xae, 0x2a, 0xf5, 0xb0, 0xc8, 0xeb, 0xbb, 0x3c, 0x83, 0x53, 0x99, 0x61,
    0x17, 0x2b, 0x04, 0x7e, 0xba, 0x77, 0xd6, 0x26, 0xe1, 0x69, 0x14, 0x63, 0x55, 0x21, 0x0c, 0x7d,
];

const RCON: [u8; 10] = [0x01, 0x02, 0x04, 0x08, 0x10, 0x20, 0x40, 0x80, 0x1b, 0x36];

#[derive(Clone)]
pub struct Aes128 {
    round_keys: [[u8; 16]; 11],
}

fn gf_mul(mut a: u8, mut b: u8) -> u8 {
    let mut product = 0u8;
    for _ in 0..8 {
        if b & 1 != 0 {
            product ^= a;
        }
        let high = a & 0x80 != 0;
        a <<= 1;
        if high {
            a ^= 0x1b;
        }
        b >>= 1;
    }
    product
}

impl Aes128 {
    pub fn new(key: &[u8; 16]) -> Self {
        let mut round_keys = [[0u8; 16]; 11];
        round_keys[0] = *key;

        for round in 1..=10 {
            let previous = round_keys[round - 1];
            let mut temp = [previous[13], previous[14], previous[15], previous[12]];
            for byte in &mut temp {
                *byte = SBOX[*byte as usize];
            }
            temp[0] ^= RCON[round - 1];

            for i in 0..4 {
                round_keys[round][i] = previous[i] ^ temp[i];
            }
            for i in 4..16 {
                round_keys[round][i] = previous[i] ^ round_keys[round][i - 4];
            }
        }

        Self { round_keys }
    }

    pub fn encrypt_block(&self, input: &[u8; 16]) -> [u8; 16] {
        let mut state = *input;
        add_round_key(&mut state, &self.round_keys[0]);

        for round in 1..=10 {
            sub_bytes(&mut state);
            shift_rows(&mut state);
            if round != 10 {
                mix_columns(&mut state);
            }
            add_round_key(&mut state, &self.round_keys[round]);
        }

        state
    }

    pub fn decrypt_block(&self, input: &[u8; 16]) -> [u8; 16] {
        let mut state = *input;
        add_round_key(&mut state, &self.round_keys[10]);

        for round in (1..10).rev() {
            inv_shift_rows(&mut state);
            inv_sub_bytes(&mut state);
            add_round_key(&mut state, &self.round_keys[round]);
            inv_mix_columns(&mut state);
        }

        inv_shift_rows(&mut state);
        inv_sub_bytes(&mut state);
        add_round_key(&mut state, &self.round_keys[0]);
        state
    }
}

fn add_round_key(state: &mut [u8; 16], key: &[u8; 16]) {
    for (byte, key_byte) in state.iter_mut().zip(key) {
        *byte ^= *key_byte;
    }
}

fn sub_bytes(state: &mut [u8; 16]) {
    for byte in state {
        *byte = SBOX[*byte as usize];
    }
}

fn inv_sub_bytes(state: &mut [u8; 16]) {
    for byte in state {
        *byte = INV_SBOX[*byte as usize];
    }
}

fn shift_rows(state: &mut [u8; 16]) {
    // State is column-major: byte 4*column + row.
    let old = *state;
    for row in 1..4 {
        for column in 0..4 {
            state[4 * column + row] = old[4 * ((column + row) % 4) + row];
        }
    }
}

fn inv_shift_rows(state: &mut [u8; 16]) {
    let old = *state;
    for row in 1..4 {
        for column in 0..4 {
            state[4 * column + row] = old[4 * ((column + 4 - row) % 4) + row];
        }
    }
}

fn mix_columns(state: &mut [u8; 16]) {
    for column in 0..4 {
        let i = column * 4;
        let a0 = state[i];
        let a1 = state[i + 1];
        let a2 = state[i + 2];
        let a3 = state[i + 3];
        state[i] = gf_mul(2, a0) ^ gf_mul(3, a1) ^ a2 ^ a3;
        state[i + 1] = a0 ^ gf_mul(2, a1) ^ gf_mul(3, a2) ^ a3;
        state[i + 2] = a0 ^ a1 ^ gf_mul(2, a2) ^ gf_mul(3, a3);
        state[i + 3] = gf_mul(3, a0) ^ a1 ^ a2 ^ gf_mul(2, a3);
    }
}

fn inv_mix_columns(state: &mut [u8; 16]) {
    for column in 0..4 {
        let i = column * 4;
        let a0 = state[i];
        let a1 = state[i + 1];
        let a2 = state[i + 2];
        let a3 = state[i + 3];
        state[i] = gf_mul(0x0e, a0) ^ gf_mul(0x0b, a1) ^ gf_mul(0x0d, a2) ^ gf_mul(0x09, a3);
        state[i + 1] = gf_mul(0x09, a0) ^ gf_mul(0x0e, a1) ^ gf_mul(0x0b, a2) ^ gf_mul(0x0d, a3);
        state[i + 2] = gf_mul(0x0d, a0) ^ gf_mul(0x09, a1) ^ gf_mul(0x0e, a2) ^ gf_mul(0x0b, a3);
        state[i + 3] = gf_mul(0x0b, a0) ^ gf_mul(0x0d, a1) ^ gf_mul(0x09, a2) ^ gf_mul(0x0e, a3);
    }
}

fn add_counter(counter: &mut [u8; 16], increment: u64) {
    let value = u128::from_be_bytes(*counter).wrapping_add(increment as u128);
    *counter = value.to_be_bytes();
}

fn xor_stream<F>(iv: &[u8; 16], mut byte_offset: u64, data: &mut [u8], mut block: F)
where
    F: FnMut(&[u8; 16]) -> [u8; 16],
{
    let mut counter = *iv;
    let block_index = byte_offset / 16;
    let mut position = (byte_offset % 16) as usize;
    add_counter(&mut counter, block_index);
    byte_offset = block_index;
    let _ = byte_offset;

    let mut keystream = block(&counter);
    for byte in data {
        if position == 16 {
            add_counter(&mut counter, 1);
            keystream = block(&counter);
            position = 0;
        }
        *byte ^= keystream[position];
        position += 1;
    }
}

/// XORs `data` with the PKG AES-CTR keystream starting at 16-byte block
/// number `block_offset`. This is the mode used for PKG item names, data and
/// descriptor tables.
pub fn ctr_xor(key: &Aes128, iv: &[u8; 16], block_offset: u64, data: &mut [u8]) {
    let byte_offset = block_offset.wrapping_mul(16);
    xor_stream(iv, byte_offset, data, |counter| key.encrypt_block(counter));
}

/// Like [`ctr_xor`], but addressed by a byte offset into the encrypted stream.
pub fn ctr_xor_at(key: &Aes128, iv: &[u8; 16], byte_offset: u64, data: &mut [u8]) {
    xor_stream(iv, byte_offset, data, |counter| key.encrypt_block(counter));
}

fn cmac_double(block: &mut [u8; 16]) {
    let carry = block[0] & 0x80 != 0;
    let mut shifted = [0u8; 16];
    for i in 0..15 {
        shifted[i] = (block[i] << 1) | (block[i + 1] >> 7);
    }
    shifted[15] = block[15] << 1;
    if carry {
        shifted[15] ^= 0x87;
    }
    *block = shifted;
}

/// Computes the RFC 4493 AES-CMAC of `data`.
pub fn cmac(key: &Aes128, data: &[u8]) -> [u8; 16] {
    let mut subkey1 = key.encrypt_block(&[0u8; 16]);
    cmac_double(&mut subkey1);
    let mut subkey2 = subkey1;
    cmac_double(&mut subkey2);

    let block_count = if data.is_empty() {
        1
    } else {
        (data.len() + 15) / 16
    };
    let complete = !data.is_empty() && data.len() % 16 == 0;

    let mut last = [0u8; 16];
    let last_start = (block_count - 1) * 16;
    let tail = &data[last_start.min(data.len())..];
    if complete {
        last[..16].copy_from_slice(tail);
        for (byte, subkey) in last.iter_mut().zip(subkey1) {
            *byte ^= subkey;
        }
    } else {
        last[..tail.len()].copy_from_slice(tail);
        last[tail.len()] = 0x80;
        for (byte, subkey) in last.iter_mut().zip(subkey2) {
            *byte ^= subkey;
        }
    }

    let mut state = [0u8; 16];
    for chunk in data.chunks_exact(16).take(block_count.saturating_sub(1)) {
        for i in 0..16 {
            state[i] ^= chunk[i];
        }
        state = key.encrypt_block(&state);
    }
    for i in 0..16 {
        state[i] ^= last[i];
    }
    key.encrypt_block(&state)
}

/// Applies the PSP AMCTRL block-cipher XOR stream addressed by `index`
/// (a 16-byte block index). The operation is self-inverse.
///
/// The caller must pass a multiple of 16 bytes.
pub fn psp_crypt(key: &Aes128, iv: &[u8; 16], index: u32, data: &mut [u8]) {
    debug_assert_eq!(data.len() % 16, 0);

    let mut previous = if index == 0 {
        [0u8; 16]
    } else {
        let mut value = [0u8; 16];
        value[..12].copy_from_slice(&iv[..12]);
        value[12..].copy_from_slice(&index.to_le_bytes());
        value
    };

    let mut block = *iv;
    block[12..].copy_from_slice(&index.to_le_bytes());

    for chunk in data.chunks_exact_mut(16) {
        let next_counter = u32::from_le_bytes(block[12..].try_into().unwrap()).wrapping_add(1);
        block[12..].copy_from_slice(&next_counter.to_le_bytes());

        let decrypted = key.decrypt_block(&block);
        for i in 0..16 {
            chunk[i] ^= previous[i] ^ decrypted[i];
        }
        previous = block;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_prelude::*;

    fn hex(bytes: &[u8]) -> String {
        let mut out = String::new();
        for byte in bytes {
            out.push_str(&format!("{byte:02x}"));
        }
        out
    }

    fn from_hex(text: &str) -> Vec<u8> {
        assert_eq!(text.len() % 2, 0);
        (0..text.len() / 2)
            .map(|i| u8::from_str_radix(&text[i * 2..i * 2 + 2], 16).unwrap())
            .collect()
    }

    #[test]
    fn aes128_fips197_vector() {
        let key: [u8; 16] = from_hex("000102030405060708090a0b0c0d0e0f")
            .try_into()
            .unwrap();
        let plaintext: [u8; 16] = from_hex("00112233445566778899aabbccddeeff")
            .try_into()
            .unwrap();
        let aes = Aes128::new(&key);
        let ciphertext = aes.encrypt_block(&plaintext);
        assert_eq!(hex(&ciphertext), "69c4e0d86a7b0430d8cdb78070b4c55a");
        assert_eq!(aes.decrypt_block(&ciphertext), plaintext);
    }

    #[test]
    fn ctr_matches_nist_vector_and_byte_addressing() {
        let key: [u8; 16] = from_hex("2b7e151628aed2a6abf7158809cf4f3c")
            .try_into()
            .unwrap();
        let iv: [u8; 16] = from_hex("f0f1f2f3f4f5f6f7f8f9fafbfcfdfeff")
            .try_into()
            .unwrap();
        let plaintext = from_hex("6bc1bee22e409f96e93d7e117393172a");
        let mut data = plaintext.clone();
        let aes = Aes128::new(&key);
        ctr_xor(&aes, &iv, 0, &mut data);
        assert_eq!(hex(&data), "874d6191b620e3261bef6864990db6ce");

        // Byte-addressed CTR has to agree with block-addressed CTR at any
        // alignment, including when a read spans multiple blocks.
        let mut contiguous = vec![0u8; 96];
        for (i, byte) in contiguous.iter_mut().enumerate() {
            *byte = (i as u8).wrapping_mul(37);
        }
        let mut by_blocks = contiguous.clone();
        ctr_xor(&aes, &iv, 3, &mut by_blocks);

        let mut offset = 3 * 16;
        let mut cursor = 0;
        for chunk_len in [3usize, 19, 7, 31, 16, 20] {
            ctr_xor_at(
                &aes,
                &iv,
                offset,
                &mut contiguous[cursor..cursor + chunk_len],
            );
            cursor += chunk_len;
            offset += chunk_len as u64;
        }
        assert_eq!(contiguous, by_blocks);
    }

    #[test]
    fn cmac_matches_rfc4493_vectors() {
        let key: [u8; 16] = from_hex("2b7e151628aed2a6abf7158809cf4f3c")
            .try_into()
            .unwrap();
        let aes = Aes128::new(&key);

        assert_eq!(hex(&cmac(&aes, b"")), "bb1d6929e95937287fa37d129b756746");
        let msg16 = from_hex("6bc1bee22e409f96e93d7e117393172a");
        assert_eq!(hex(&cmac(&aes, &msg16)), "070a16b46b4d4144f79bdd9dd04a287c");

        let msg40 = from_hex(
            "6bc1bee22e409f96e93d7e117393172a\
             ae2d8a571e03ac9c9eb76fac45af8e51\
             30c81c46a35ce411",
        );
        assert_eq!(msg40.len(), 40);
        assert_eq!(hex(&cmac(&aes, &msg40)), "dfa66747de9ae63030ca32611497c827");

        let msg64 = from_hex(
            "6bc1bee22e409f96e93d7e117393172a\
             ae2d8a571e03ac9c9eb76fac45af8e51\
             30c81c46a35ce411e5fbc1191a0a52ef\
             f69f2445df4f9b17ad2b417be66c3710",
        );
        assert_eq!(msg64.len(), 64);
        assert_eq!(hex(&cmac(&aes, &msg64)), "51f0bebf7e3b9d92fc49741779363cfe");
    }

    #[test]
    fn psp_crypt_is_self_inverse() {
        let key = [0x9cu8; 16];
        let iv = [0x42u8; 16];
        let aes = Aes128::new(&key);
        let original: Vec<u8> = (0..160u32).map(|i| (i * 13) as u8).collect();

        let mut data = original.clone();
        psp_crypt(&aes, &iv, 5, &mut data);
        assert_ne!(data, original);
        psp_crypt(&aes, &iv, 5, &mut data);
        assert_eq!(data, original);
    }
}
