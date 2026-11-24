//! Bun.hash's final4 Wyhash. The package-cache manifest uses a different (legacy) algorithm.

use abi::Value;
use objects::string::{self, Str};
use objects::{Gc, MethodDef, NativeSig, PyResult, Rt, int};

use super::{JS_BIGINT_TYPE, buffers, registered, spawn_native, type_error};

spawn_native::value_entry!(entry, hash, source, seed);
static SIG: NativeSig = spawn_native::value_sig(entry as *const (), spawn_native::V2);
pub(super) const METHOD: MethodDef = spawn_native::positional("wyhash", 2, hash).with_sig(&SIG);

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
