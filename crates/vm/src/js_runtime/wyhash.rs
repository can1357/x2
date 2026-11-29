//! Bun uses final4 for `Bun.hash`, v1.1 for the install cache and scoped CSS identifiers.

use abi::Value;
use objects::string::{self, Str};
use objects::{Gc, MethodDef, NativeSig, PyResult, Rt, int};

use super::native_entry::{V2, positional, value_entry, value_sig};
use super::{JS_BIGINT_TYPE, buffers, registered, type_error};

value_entry!(entry, hash, source, seed);
static SIG: NativeSig = value_sig(entry as *const (), V2);
pub(super) const METHOD: MethodDef = positional("wyhash", 2, hash).with_sig(&SIG);

fn hash(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let seed = int::operand_small(args[1]).ok_or_else(|| type_error(rt, "internal:runtime.wyhash expects a 64-bit seed"))? as u64;
    let digest = if let Some(text) = Gc::<Str>::exact(args[0]) {
        if string::is_ascii(text) {
            wyhash(string::narrow_units(&text).expect("ASCII is narrow"), seed)
        } else {
            wyhash(&buffers::utf8_of(rt, text)?, seed)
        }
    } else {
        buffers::with_source(rt, args[0], |_, bytes| Ok(wyhash(bytes, seed)))?
    };
    int::Output::Js(registered(rt, &JS_BIGINT_TYPE)?).word(rt, i128::from(digest))
}

const P0: u64 = 0xa0761d6478bd642f;
const P1: u64 = 0xe7037ed1a0b428db;
const P2: u64 = 0x8ebc6af09c88c6e3;
const P3: u64 = 0x589965cc75374cc3;

/// Legacy Wyhash v1.1, with the swapped-word tail used by Bun's package and CSS hashes.
pub(super) fn legacy_hash(input: &[u8]) -> u64 {
    const P4: u64 = 0x1d8e4e27c47d124f;
    fn tail(mut b: &[u8]) -> u64 {
        let mut n = 0u64;
        while let Some((v, rest)) = b.split_first_chunk::<4>() { n = (n << 32) | u64::from(u32::from_le_bytes(*v)); b = rest; }
        if let Some((v, rest)) = b.split_first_chunk::<2>() { n = (n << 16) | u64::from(u16::from_le_bytes(*v)); b = rest; }
        if let Some(&v) = b.first() { n = (n << 8) | u64::from(v); }
        n
    }
    let mut seed = 0;
    let mut blocks = input.chunks_exact(32);
    for block in &mut blocks {
        let mut words = block.as_chunks::<8>().0.iter().map(|w| u64::from_le_bytes(*w));
        let [a,b,c,d] = std::array::from_fn(|_| words.next().expect("four words per block"));
        seed = mix(a ^ seed ^ P0, b ^ seed ^ P1) ^ mix(c ^ seed ^ P2, d ^ seed ^ P3);
    }
    let rem = blocks.remainder();
    if !rem.is_empty() {
        let mut result = 0;
        for (i, part) in rem.chunks(16).enumerate() {
            let (a, b) = part.split_at(part.len().min(8));
            let (p, q) = if i == 0 { (P0, P1) } else { (P2, P3) };
            result ^= mix(seed ^ p ^ tail(a), seed ^ q ^ if b.is_empty() { P4 } else { tail(b) });
        }
        seed = result;
    }
    mix(seed ^ input.len() as u64, P4)
}

#[inline]
fn mix(a: u64, b: u64) -> u64 {
    let p = u128::from(a) * u128::from(b);
    p as u64 ^ (p >> 64) as u64
}

#[inline]
fn round(block: &[u8; 16], state: u64, secret: u64) -> u64 {
    let a = u64::from_le_bytes(*block.first_chunk().unwrap());
    let b = u64::from_le_bytes(*block.last_chunk().unwrap());
    mix(a ^ secret, b ^ state)
}

fn wyhash(bytes: &[u8], seed: u64) -> u64 {
    let len = bytes.len();
    let mut state = seed ^ mix(seed ^ P0, P1);
    let (a, b) = if len > 16 {
        // Full blocks strictly before the last byte; the final 16-byte window may overlap.
        let (blocks, rest) = bytes[..len - 1].as_chunks::<48>();
        if !blocks.is_empty() {
            let (mut s1, mut s2) = (state, state);
            for block in blocks {
                let [x, y, z] = block.as_chunks::<16>().0 else { unreachable!() };
                state = round(x, state, P1);
                s1 = round(y, s1, P2);
                s2 = round(z, s2, P3);
            }
            state ^= s1 ^ s2;
        }
        for block in rest.as_chunks::<16>().0 { state = round(block, state, P1); }
        let tail = bytes.last_chunk::<16>().unwrap();
        (u64::from_le_bytes(*tail.first_chunk().unwrap()), u64::from_le_bytes(*tail.last_chunk().unwrap()))
    } else if let Some(first) = bytes.first_chunk::<4>() {
        let last = bytes.last_chunk::<4>().unwrap();
        let mid = (len >> 3) << 2;
        let hi = bytes[mid..].first_chunk::<4>().unwrap();
        let lo = bytes[..len - mid].last_chunk::<4>().unwrap();
        let pair = |a, b| (u64::from(u32::from_le_bytes(a)) << 32) | u64::from(u32::from_le_bytes(b));
        (pair(*first, *hi), pair(*last, *lo))
    } else if let [first, ..] = bytes {
        ((u64::from(*first) << 16) | (u64::from(bytes[len >> 1]) << 8) | u64::from(bytes[len - 1]), 0)
    } else { (0, 0) };
    let p = u128::from(a ^ P1) * u128::from(b ^ state);
    mix(p as u64 ^ P0 ^ len as u64, (p >> 64) as u64 ^ P1)
}
