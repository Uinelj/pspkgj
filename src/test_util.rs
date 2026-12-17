//! Deterministic synthetic PKG/EBOOT builders for unit tests.

use alloc::vec;
use alloc::vec::Vec;

use crate::aes::{self, Aes128};
use crate::lzrc;
use crate::pkg::{PKG_PS3_KEY, PKG_PSP_KEY};
use crate::psar::{
    AMCTL_HASHKEY3, AMCTL_HASHKEY4, AMCTL_HASHKEY5, KIRK7_KEY38, KIRK7_KEY39, KIRK7_KEY63,
};

pub(crate) const META_OFFSET: u64 = 0x100;
pub(crate) const ENC_OFFSET: u64 = 0x200;

pub(crate) struct SyntheticPkg {
    pub bytes: Vec<u8>,
    pub enc_offset: u64,
    pub expected_iso: Vec<u8>,
}

pub(crate) struct ItemSpec<'a> {
    pub name: &'a str,
    pub data: &'a [u8],
    pub item_type: u8,
}

/// Builds a small valid PARAM.SFO containing string values.
pub(crate) fn build_sfo(values: &[(&str, &str)]) -> Vec<u8> {
    let count = values.len() as u32;
    let key_table = 0x14 + count as usize * 16;
    let mut keys = Vec::new();
    let mut key_offsets = Vec::new();
    for (key, _) in values {
        key_offsets.push(keys.len());
        keys.extend_from_slice(key.as_bytes());
        keys.push(0);
    }
    let data_table = key_table + keys.len();
    let mut data = Vec::new();
    let mut data_offsets = Vec::new();
    for (_, value) in values {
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
    for (i, (_, value)) in values.iter().enumerate() {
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

fn align16(value: usize) -> usize {
    (value + 15) & !15
}

fn put_be32(buf: &mut [u8], value: u32) {
    buf.copy_from_slice(&value.to_be_bytes());
}

fn put_be64(buf: &mut [u8], value: u64) {
    buf.copy_from_slice(&value.to_be_bytes());
}

fn put_le32(buf: &mut [u8], value: u32) {
    buf.copy_from_slice(&value.to_le_bytes());
}

/// Builds an EBOOT.PBP with a real-looking encrypted `NPUMDIMG` PSAR header.
///
/// `blocks` must each have length `iso_block * 2048`. A block marked
/// `compress` is LZRC-encoded with the test RLE encoder and padded to AES
/// alignment; a block marked `skip_psp_crypt` gets block flag bit 2 set.
pub(crate) fn build_eboot(
    blocks: &[Vec<u8>],
    compress: &[bool],
    skip_psp_crypt: &[bool],
    iso_block: u32,
) -> Vec<u8> {
    assert!(!blocks.is_empty());
    assert_eq!(blocks.len(), compress.len());
    assert_eq!(blocks.len(), skip_psp_crypt.len());
    let expected_block_len = iso_block as usize * 2048;

    let mut stored_blocks = Vec::with_capacity(blocks.len());
    for (index, block) in blocks.iter().enumerate() {
        assert_eq!(block.len(), expected_block_len);
        let mut stored = if compress[index] {
            let mut encoded = lzrc::test_encode::encode_rle(block);
            while encoded.len() % 16 != 0 {
                encoded.push(0);
            }
            assert!(
                encoded.len() < expected_block_len,
                "compressed block was {} bytes",
                encoded.len()
            );
            encoded
        } else {
            block.clone()
        };
        assert_eq!(stored.len() % 16, 0);
        stored_blocks.push(core::mem::take(&mut stored));
    }

    let table_size = stored_blocks.len() * 32;
    let mut cursor = align16(0x100 + table_size);
    let mut block_offsets = Vec::with_capacity(stored_blocks.len());
    for stored in &stored_blocks {
        block_offsets.push(cursor as u32);
        cursor = align16(cursor + stored.len());
    }

    let header_key = [0x10u8; 16];
    let version_key = [0u8; 16];
    let data_key = [0xa0u8; 16];

    let key38 = Aes128::new(&KIRK7_KEY38);
    let key39 = Aes128::new(&KIRK7_KEY39);
    let key63 = Aes128::new(&KIRK7_KEY63);

    // Derive the same block-cipher key material as PSP AMCTRL mode 2.
    let mut key_input = [0u8; 16];
    for i in 0..16 {
        key_input[i] = header_key[i] ^ version_key[i] ^ AMCTL_HASHKEY5[i];
    }
    let mut psp_iv = key39.decrypt_block(&key_input);
    for i in 0..16 {
        psp_iv[i] ^= AMCTL_HASHKEY4[i];
    }

    let total_sectors = (blocks.len() as u32) * iso_block;
    let mut header = [0u8; 256];
    header[..8].copy_from_slice(b"NPUMDIMG");
    put_le32(&mut header[0x0c..0x10], iso_block);
    put_le32(&mut header[0x54..0x58], 0);
    put_le32(&mut header[0x5c..0x60], total_sectors - 1);
    put_le32(&mut header[0x64..0x68], total_sectors - 1);
    put_le32(&mut header[0x6c..0x70], 0x100);
    header[0xa0..0xb0].copy_from_slice(&header_key);
    header[0xb0..0xc0].copy_from_slice(&data_key);

    // Encrypt the header's body fields with the PSP block cipher.
    aes::psp_crypt(&key63, &psp_iv, 0, &mut header[0x40..0xa0]);

    // Store the AMCTRL-style header hash over the now encrypted header.
    let mac = aes::cmac(&key38, &header[..0xc0]);
    let mut hash_input = [0u8; 16];
    for i in 0..16 {
        hash_input[i] = mac[i] ^ AMCTL_HASHKEY3[i] ^ version_key[i];
    }
    let header_hash = key63.encrypt_block(&key38.encrypt_block(&hash_input));
    header[0xc0..0xd0].copy_from_slice(&header_hash);

    for (index, stored) in stored_blocks.iter_mut().enumerate() {
        if !skip_psp_crypt[index] {
            aes::psp_crypt(&key63, &psp_iv, block_offsets[index] / 16, stored);
        }
    }

    let mut psar = vec![0u8; cursor];
    psar[..256].copy_from_slice(&header);

    for (index, stored) in stored_blocks.iter().enumerate() {
        let p0 = 0x0102_0304u32;
        let p1 = 0x1020_3040u32;
        let p2 = 0x5566_7788u32;
        let p3 = 0x99aa_bbccu32;
        let mut fields = [
            p0,
            p1,
            p2,
            p3,
            block_offsets[index],
            stored.len() as u32,
            if skip_psp_crypt[index] { 4 } else { 0 },
            0,
        ];
        let k0 = p0 ^ p1;
        let k1 = p1 ^ p2;
        let k2 = p0 ^ p3;
        let k3 = p2 ^ p3;
        fields[4] ^= k3;
        fields[5] ^= k1;
        fields[6] ^= k2;
        fields[7] ^= k0;

        let table_entry = 0x100 + index * 32;
        for (slot, value) in fields.iter().enumerate() {
            put_le32(
                &mut psar[table_entry + slot * 4..table_entry + slot * 4 + 4],
                *value,
            );
        }
        let block_offset = block_offsets[index] as usize;
        psar[block_offset..block_offset + stored.len()].copy_from_slice(stored);
    }

    let psar_offset = 0x40usize;
    let mut eboot = vec![0u8; psar_offset];
    eboot[..4].copy_from_slice(b"\0PBP");
    put_le32(&mut eboot[0x24..0x28], psar_offset as u32);
    eboot.extend_from_slice(&psar);
    assert_eq!(eboot.len() % 16, 0);
    eboot
}

pub(crate) fn build_items_pkg(items: &[ItemSpec<'_>]) -> SyntheticPkg {
    let iv: [u8; 16] = [
        0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0xff,
        0x01,
    ];
    let main_key = Aes128::new(&PKG_PSP_KEY);
    let ps3_key = Aes128::new(&PKG_PS3_KEY);

    let enc_offset = ENC_OFFSET as usize;
    let table_size = items.len() * 32;
    let mut name_offsets = Vec::with_capacity(items.len());
    let mut data_offsets = Vec::with_capacity(items.len());

    let mut name_cursor = align16(table_size);
    for item in items {
        name_offsets.push(name_cursor);
        name_cursor = align16(name_cursor + item.name.len());
    }
    let mut data_cursor = align16(name_cursor);
    for item in items {
        data_offsets.push(data_cursor);
        data_cursor = align16(data_cursor + item.data.len());
    }
    let body_len = data_cursor;
    let total_size = enc_offset + body_len;

    let mut bytes = vec![0u8; total_size];
    bytes[..4].copy_from_slice(b"\x7fPKG");
    bytes[0xc0..0xc4].copy_from_slice(b"\x7fext");
    put_be32(&mut bytes[8..12], META_OFFSET as u32);
    put_be32(&mut bytes[12..16], 3);
    put_be32(&mut bytes[20..24], items.len() as u32);
    put_be64(&mut bytes[24..32], total_size as u64);
    put_be64(&mut bytes[32..40], enc_offset as u64);
    put_be64(&mut bytes[40..48], body_len as u64);
    bytes[0x37..0x40].copy_from_slice(b"ULUS12345");
    bytes[0x70..0x80].copy_from_slice(&iv);
    bytes[0xe7] = 1;

    // Metadata entry 0: content type.
    let mut meta = META_OFFSET as usize;
    put_be32(&mut bytes[meta..meta + 4], 2);
    put_be32(&mut bytes[meta + 4..meta + 8], 8);
    put_be32(&mut bytes[meta + 8..meta + 12], 7);
    meta += 16;

    // Metadata entry 1: item table location.
    put_be32(&mut bytes[meta..meta + 4], 13);
    put_be32(&mut bytes[meta + 4..meta + 8], 8);
    put_be32(&mut bytes[meta + 8..meta + 12], 0);
    put_be32(&mut bytes[meta + 12..meta + 16], table_size as u32);
    meta += 16;

    // Metadata entry 2: SFO location (unused by this test fixture).
    put_be32(&mut bytes[meta..meta + 4], 14);
    put_be32(&mut bytes[meta + 4..meta + 8], 8);
    put_be32(&mut bytes[meta + 8..meta + 12], 0);
    put_be32(&mut bytes[meta + 12..meta + 16], 0);

    for (index, item) in items.iter().enumerate() {
        let item_key = if item.item_type == 0x90 {
            &main_key
        } else {
            &ps3_key
        };

        let mut descriptor = [0u8; 32];
        put_be32(&mut descriptor[0..4], name_offsets[index] as u32);
        put_be32(&mut descriptor[4..8], item.name.len() as u32);
        put_be64(&mut descriptor[8..16], data_offsets[index] as u64);
        put_be64(&mut descriptor[16..24], item.data.len() as u64);
        descriptor[24] = item.item_type;
        let table_offset = index * 32;
        aes::ctr_xor(&main_key, &iv, (table_offset / 16) as u64, &mut descriptor);
        bytes[enc_offset + table_offset..enc_offset + table_offset + 32]
            .copy_from_slice(&descriptor);

        let mut encrypted_name = item.name.as_bytes().to_vec();
        aes::ctr_xor(
            item_key,
            &iv,
            (name_offsets[index] / 16) as u64,
            &mut encrypted_name,
        );
        bytes[enc_offset + name_offsets[index]
            ..enc_offset + name_offsets[index] + encrypted_name.len()]
            .copy_from_slice(&encrypted_name);

        let mut encrypted_data = item.data.to_vec();
        aes::ctr_xor(
            item_key,
            &iv,
            (data_offsets[index] / 16) as u64,
            &mut encrypted_data,
        );
        bytes[enc_offset + data_offsets[index]
            ..enc_offset + data_offsets[index] + encrypted_data.len()]
            .copy_from_slice(&encrypted_data);
    }

    SyntheticPkg {
        bytes,
        enc_offset: enc_offset as u64,
        expected_iso: Vec::new(),
    }
}

pub(crate) fn build_payload_pkg(payload: &[u8]) -> SyntheticPkg {
    let sfo = build_sfo(&[("TITLE", "Payload Test"), ("CATEGORY", "MG")]);
    build_items_pkg(&[
        ItemSpec {
            name: "PARAM.SFO",
            data: &sfo,
            item_type: 0x90,
        },
        ItemSpec {
            name: "USRDIR/CONTENT/EBOOT.PBP",
            data: payload,
            item_type: 0x00,
        },
    ])
}

pub(crate) fn build_no_eboot_pkg() -> SyntheticPkg {
    let sfo = build_sfo(&[("TITLE", "No EBOOT"), ("CATEGORY", "MG")]);
    build_items_pkg(&[ItemSpec {
        name: "PARAM.SFO",
        data: &sfo,
        item_type: 0x90,
    }])
}

impl SyntheticPkg {
    pub(crate) fn build_full(seed: u64) -> Self {
        const ISO_BLOCK: u32 = 4;
        const BLOCK_LEN: usize = ISO_BLOCK as usize * 2048;

        let mut state = seed | 1;
        let mut block0 = vec![0u8; BLOCK_LEN];
        for byte in &mut block0 {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            *byte = state as u8;
        }

        let mut block1 = vec![0u8; BLOCK_LEN];
        for (i, byte) in block1.iter_mut().take(96).enumerate() {
            *byte = (seed as u8).wrapping_add((i as u8).wrapping_mul(17));
        }

        let mut expected_iso = Vec::with_capacity(BLOCK_LEN * 2);
        expected_iso.extend_from_slice(&block0);
        expected_iso.extend_from_slice(&block1);

        let eboot = build_eboot(
            &[block0, block1],
            &[false, true],
            &[false, false],
            ISO_BLOCK,
        );
        let sfo = build_sfo(&[
            ("TITLE", "Synthetic Game"),
            ("CATEGORY", "MG"),
            ("DISC_ID", "ULUS12345"),
        ]);
        let mut pkg = build_items_pkg(&[
            ItemSpec {
                name: "PARAM.SFO",
                data: &sfo,
                item_type: 0x90,
            },
            ItemSpec {
                name: "USRDIR/CONTENT/EBOOT.PBP",
                data: &eboot,
                item_type: 0x90,
            },
        ]);
        pkg.expected_iso = expected_iso;
        pkg
    }
}
