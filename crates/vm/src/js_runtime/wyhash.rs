//! Bun uses final4 for `Bun.hash`, v1.1 for the install cache and scoped CSS identifiers.

use abi::Value;
use objects::string::{self, Str};
use objects::{Gc, Intrinsic, MethodDef, NativeFn, PyResult, Rt, int};

use super::{JS_BIGINT_TYPE, arg, bigint, buffers, call_this, js_to_string, library, modules, registered, vm_of};
use super::buffers::BackingCell;
use super::js_error::invalid_arguments;

const fn method(name: &'static str) -> MethodDef {
    MethodDef::method(name, NativeFn::Positional { min: 0, max: NativeFn::VARARGS, f: bun_hash }).with_js_length(1)
}

pub(super) const METHOD: MethodDef = method("wyhash");
pub(super) const BUN_METHOD: MethodDef = method("hash").as_intrinsic(Intrinsic::BunHash);

fn bun_hash(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let source = arg(args, 0);
    if source.is_undefined() || source.is_none() {
        return Err(invalid_arguments(rt, "data must be a string, ArrayBuffer, ArrayBufferView or Blob"));
    }
    let seed = seed_bits(arg(args, 1));
    if let Some(text) = Gc::<Str>::exact(source) {
        return hash_string(rt, text, seed);
    }
    if let Some(result) = hash_buffer(rt, source, seed) {
        return result;
    }
    if source.is_obj() && bigint::integer(source).is_none() {
        let module = library::load(vm_of(rt), "internal:blob")?;
        let extract = modules::export_of(rt, module, "hashBlobBytes")?;
        let bytes = call_this(rt, extract, Value::UNDEFINED, &[source])?;
        if bytes.is_none() {
            return Err(invalid_arguments(rt, "File blob cannot be used here"));
        }
        if !bytes.is_undefined() {
            return hash_buffer(rt, bytes, seed).expect("Blob bytes are a typed array");
        }
    }
    let text = js_to_string(rt, source)?;
    hash_string(rt, Gc::<Str>::exact(text).expect("ToString"), seed)
}

#[inline]
fn seed_bits(seed: Value) -> u64 {
    if seed.is_int() {
        return seed.as_int() as u64;
    }
    if seed.is_float() {
        let n = seed.as_f64();
        return if n < 0.0 { (n % 18446744073709551616.0) as i128 as u64 } else { n as u64 };
    }
    bigint::integer(seed).map_or(0, |integer| {
        if let Some(n) = int::operand_small(integer) {
            return n as u64;
        }
        int::with_big(integer, |big| {
            let low = big.iter_u64_digits().next().unwrap_or(0);
            if big.sign() == num_bigint::Sign::Minus { low.wrapping_neg() } else { low }
        })
    })
}

#[inline]
fn digest_value(rt: &mut Rt, digest: u64) -> PyResult<Value> {
    int::Output::Js(registered(rt, &JS_BIGINT_TYPE)?).word(rt, i128::from(digest))
}

/// Hashes an exact string's UTF-8 bytes and boxes the unsigned digest as a JS BigInt.
#[inline]
pub fn hash_string(rt: &mut Rt, text: Gc<Str>, seed: u64) -> PyResult<Value> {
    let digest = if string::is_ascii(text) {
        wyhash(string::narrow_units(&text).expect("ASCII is narrow"), seed)
    } else {
        wyhash(&buffers::utf8_of(rt, text)?, seed)
    };
    digest_value(rt, digest)
}

#[inline]
fn hash_buffer(rt: &mut Rt, source: Value, seed: u64) -> Option<PyResult<Value>> {
    Some(match buffers::js_bytes(&source)? {
        Some((cell, data, len, _)) => {
            // SAFETY: the buffer or view's cell keeps its live span readable.
            unsafe { hash_buffer_span(rt, &cell, data, len, seed) }
        }
        None => digest_value(rt, wyhash(&[], seed)),
    })
}

/// Hashes a live byte span; shared storage is accessed through a byte snapshot.
///
/// # Safety
/// `data..data + len` stays live in `cell` until this returns.
#[inline]
pub unsafe fn hash_buffer_span(
    rt: &mut Rt, cell: &BackingCell, data: *const u8, len: usize, seed: u64,
) -> PyResult<Value> {
    let digest = if cell.can_compare() {
        // SAFETY: the caller pins this live span, which the cell can lend exclusively.
        wyhash(unsafe { core::slice::from_raw_parts(data, len) }, seed)
    } else {
        // SAFETY: the caller pins the live span through its snapshot.
        wyhash(&unsafe { buffers::snapshot_bytes(rt, cell, data, len) }?, seed)
    };
    digest_value(rt, digest)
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
