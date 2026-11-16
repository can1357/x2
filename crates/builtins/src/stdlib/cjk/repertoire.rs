//! Oracle digests cover every encodable scalar, not selected round trips.

use super::iso2022::{self, Stop};
use super::{Mode, NAMES, mapping};
use std::collections::BTreeSet;
include!("tables/digests.rs");
include!("tables/stateful_digests.rs");

// The inputs below mirror `stateful_digests` in generate_cjk.py.
const ESCAPES: [&[u8]; 18] = [
    b"\x1b(B",
    b"\x1b(J",
    b"\x1b(I",
    b"\x1b$@",
    b"\x1b$B",
    b"\x1b$A",
    b"\x1b$(C",
    b"\x1b$)C",
    b"\x1b$(D",
    b"\x1b$(O",
    b"\x1b$(P",
    b"\x1b$(Q",
    b"\x1b&@\x1b$B",
    b"\x1b.A",
    b"\x1b.F",
    b"\x1b(Z",
    b"\x1b$(Z",
    b"\x1b)I",
];
const FOLLOWERS: [u32; 8] = [0x2e5, 0x2e9, 0x300, 0x301, 0x309a, 0x61, 0x304b, 0x20b9f];
const ISO_ALPHABET: &[u8] = &[
    0x1b, 0x28, 0x29, 0x24, 0x2e, 0x26, 0x40, 0x41, 0x42, 0x43, 0x44, 0x46, 0x49, 0x4a, 0x4e, 0x4f,
    0x50, 0x51, 0x0e, 0x0f, 0x0a, 0x21, 0x30, 0x7e, 0x7f, 0x80, 0xa1, 0x00, 0x5c,
];
const HZ_ALPHABET: &[u8] = &[
    0x7e, 0x7b, 0x7d, 0x0a, 0x21, 0x30, 0x41, 0x7f, 0x80, 0xb0, 0x20, 0x56, 0x50,
];
const FNV_OFFSET: u64 = 14695981039346656037;

fn digest(hash: &mut u64, data: &[u8]) {
    for &byte in data {
        *hash = (*hash ^ u64::from(byte)).wrapping_mul(1099511628211);
    }
}

#[test]
fn complete_decoder_repertoires() {
    for (index, &expected) in DECODE_DIGESTS.iter().enumerate() {
        let mut candidates = BTreeSet::new();
        for a in 0..=255_u8 {
            candidates.insert(vec![a]);
        }
        for a in 128..=255_u8 {
            for b in 0..=255_u8 {
                candidates.insert(vec![a, b]);
            }
        }
        if [2, 4, 5].contains(&index) {
            for a in 161..=254_u8 {
                for b in 161..=254_u8 {
                    candidates.insert(vec![143, a, b]);
                }
            }
        }
        for cp in 0..=0x10ffff {
            if let Some(encoded) = mapping::encode(index, cp)
                && (index != 12 || encoded.len != 4)
            {
                candidates.insert(encoded.as_slice().to_vec());
            }
        }
        let mut hash = 14695981039346656037;
        for bytes in candidates {
            if let Some((points, count)) = mapping::decode(index, &bytes) {
                digest(&mut hash, &[bytes.len() as u8]);
                digest(&mut hash, &bytes);
                for cp in &points[..count] {
                    digest(&mut hash, &cp.to_le_bytes());
                }
            }
        }
        assert_eq!(hash, expected, "{} decode repertoire", NAMES[index]);
    }
}

#[test]
fn complete_encoder_repertoires() {
    for (index, &expected) in ENCODE_DIGESTS.iter().enumerate() {
        let mut hash = 14695981039346656037_u64;
        for cp in 0..=0x10ffff_u32 {
            if let Some(bytes) = mapping::encode(index, cp) {
                for byte in cp.to_le_bytes().iter().chain(bytes.as_slice()) {
                    hash = (hash ^ u64::from(*byte)).wrapping_mul(1099511628211);
                }
            }
        }
        assert_eq!(hash, expected, "{} repertoire", NAMES[index]);
    }
}

/// A one-shot encode: fresh state, flushed, then reset.
fn encode_whole(n: usize, points: &[u32]) -> Option<Vec<u8>> {
    let mut state = iso2022::encoder_init(n);
    let mut output = Vec::new();
    let mut pos = 0;
    iso2022::encode(n, &mut state, points, &mut pos, &mut output, Mode::Final).ok()?;
    iso2022::encoder_reset(n, &mut state, &mut output);
    Some(output)
}

/// Escape/byte grids (or HZ's mode/byte grid), then LCG-drawn strings over a codec alphabet.
fn decode_inputs(index: usize, n: usize) -> Vec<Vec<u8>> {
    let mut inputs = Vec::new();
    let alphabet = if n == iso2022::HZ {
        let prefixes: [&[u8]; 2] = [b"", b"~{"];
        for prefix in prefixes {
            for a in 0..=255_u8 {
                for b in 0..=255_u8 {
                    inputs.push([prefix, &[a, b][..]].concat());
                }
            }
        }
        HZ_ALPHABET
    } else {
        let shifts: [&[u8]; 2] = [b"", b"\x0e"];
        for escape in ESCAPES {
            for shift in shifts {
                for a in 0x1f..=0x80_u8 {
                    for b in 0x1f..=0x80_u8 {
                        inputs.push([escape, shift, &[a, b][..]].concat());
                    }
                }
            }
        }
        let single_shifts: [&[u8]; 3] = [b"", b"\x1b.A", b"\x1b.F"];
        for escape in single_shifts {
            for c in 0..=255_u8 {
                inputs.push([escape, &b"\x1bN"[..], &[c][..]].concat());
            }
        }
        ISO_ALPHABET
    };
    let mut state = 0x2022 + index as u64;
    let mut draw = || {
        state = state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        state >> 33
    };
    for _ in 0..20000 {
        let length = 1 + draw() % 12;
        inputs.push(
            (0..length)
                .map(|_| alphabet[(draw() % alphabet.len() as u64) as usize])
                .collect(),
        );
    }
    inputs
}

#[test]
fn stateful_encoder_repertoires() {
    let firsts: Vec<u32> = (0..=0xffff)
        .filter(|&cp| mapping::pair(4, cp, None).is_some())
        .collect();
    for (index, &expected) in STATEFUL_ENCODE_DIGESTS.iter().enumerate() {
        let n = iso2022::FIRST + index;
        let mut hash = FNV_OFFSET;
        for cp in (0..=0x10ffff_u32).filter(|cp| !(0xd800..=0xdfff).contains(cp)) {
            if let Some(bytes) = encode_whole(n, &[cp]) {
                digest(&mut hash, &cp.to_le_bytes());
                digest(&mut hash, &[bytes.len() as u8]);
                digest(&mut hash, &bytes);
            }
        }
        for &first in &firsts {
            for follower in FOLLOWERS {
                digest(&mut hash, &first.to_le_bytes());
                digest(&mut hash, &follower.to_le_bytes());
                match encode_whole(n, &[first, follower]) {
                    Some(bytes) => {
                        digest(&mut hash, &[bytes.len() as u8]);
                        digest(&mut hash, &bytes);
                    }
                    None => digest(&mut hash, &[0xff]),
                }
            }
        }
        assert_eq!(hash, expected, "{} stateful encode repertoire", NAMES[n]);
    }
}

#[test]
fn stateful_decoder_repertoires() {
    for (index, &expected) in STATEFUL_DECODE_DIGESTS.iter().enumerate() {
        let n = iso2022::FIRST + index;
        let mut hash = FNV_OFFSET;
        for data in decode_inputs(index, n) {
            digest(&mut hash, &[data.len() as u8]);
            digest(&mut hash, &data);
            let mut state = iso2022::decoder_init(n);
            let mut pos = 0;
            let mut points = Vec::new();
            match iso2022::decode(n, &mut state, &data, &mut pos, &mut points) {
                Ok(()) => {
                    digest(&mut hash, &[0]);
                    for cp in points {
                        digest(&mut hash, &cp.to_le_bytes());
                    }
                }
                Err(Stop::Invalid(size)) => {
                    digest(&mut hash, &[1, pos as u8, (pos + size) as u8, 0]);
                }
                Err(Stop::Incomplete) => digest(&mut hash, &[1, pos as u8, data.len() as u8, 1]),
                Err(Stop::Internal) => digest(&mut hash, &[2]),
            }
        }
        assert_eq!(hash, expected, "{} stateful decode repertoire", NAMES[n]);
    }
}
