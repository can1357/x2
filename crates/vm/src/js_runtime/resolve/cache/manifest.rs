//! The disk layout of Bun 1.4.4's `src/install/npm.rs` manifest cache (64-bit, LE).
//! Read the package header and length-prefixed arrays; never cast disk bytes to Rust types.
//! Reject unknown layouts. In particular, a cache directory's mtime is NOT a publish time.

use semver::{BuildMetadata, Prerelease, Version};

use super::range::Range;

const MAGIC: &[u8] = b"#!/usr/bin/env bun\nbun-npm-manifest-cache-v0.0.8\n";
const VERSION: usize = 56;
const EXTERNAL_STRING: usize = 16;
const PACKAGE_VERSION: usize = 248;

fn word<const N: usize>(bytes: &[u8], at: usize) -> Option<[u8; N]> {
    bytes.get(at..)?.get(..N)?.try_into().ok()
}

fn integer(bytes: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_le_bytes(word(bytes, at)?))
}

/// Bun serializes the byte count before aligning the array's start.
fn section<'a>(bytes: &'a [u8], cursor: &mut usize) -> Option<&'a [u8]> {
    let size = usize::try_from(integer(bytes, *cursor)?).ok()?;
    let start = cursor.checked_add(15)? & !7;
    *cursor = start.checked_add(size)?;
    bytes.get(start..*cursor)
}

/// A `Semver.String`: up to eight inline bytes, or a flagged offset/length pair.
fn text<'a>(field: &'a [u8], strings: &'a [u8]) -> Option<&'a str> {
    let field = field.get(..8)?;
    let bytes = if field[7] & 0x80 == 0 {
        &field[..field.iter().position(|&x| x == 0).unwrap_or(8)]
    } else {
        let start = u32::from_le_bytes(word(field, 0)?) as usize;
        let len = (u32::from_le_bytes(word(field, 4)?) & 0x7fff_ffff) as usize;
        strings.get(start..)?.get(..len)?
    };
    std::str::from_utf8(bytes).ok()
}

/// An `ExternalSlice` in the package header: its offset and length are in elements.
fn slice<'a>(header: &[u8], at: usize, array: &'a [u8], stride: usize) -> Option<&'a [u8]> {
    let off = (u32::from_le_bytes(word(header, at)?) as usize).checked_mul(stride)?;
    let len = (u32::from_le_bytes(word(header, at + 4)?) as usize).checked_mul(stride)?;
    array.get(off..)?.get(..len)
}

fn version(bytes: &[u8], strings: &[u8]) -> Option<Version> {
    let mut v = Version::new(integer(bytes, 0)?, integer(bytes, 8)?, integer(bytes, 16)?);
    v.pre = Prerelease::new(text(bytes.get(24..)?, strings)?).ok()?;
    v.build = BuildMetadata::new(text(bytes.get(40..)?, strings)?).ok()?;
    Some(v)
}

pub(super) fn select(bytes: &[u8], name: &str, registry: &str, request: &str, cutoff: Option<f64>) -> Option<Version> {
    if !bytes.starts_with(MAGIC) || integer(bytes, MAGIC.len())? != hash(registry.as_bytes())
        || integer(bytes, MAGIC.len() + 8)? != registry.len() as u64 {
        return None;
    }
    let mut cursor = 192;
    let strings = section(bytes, &mut cursor)?;
    if text(bytes.get(104..)?, strings)? != name { return None; }
    let versions = section(bytes, &mut cursor)?;
    let names = section(bytes, &mut cursor)?;
    section(bytes, &mut cursor)?; // dependency ranges
    let releases = section(bytes, &mut cursor)?;
    let tag_keys = slice(bytes, 152, names, EXTERNAL_STRING)?;
    let tag_versions = slice(bytes, 160, versions, VERSION)?;
    let mut tag = None;
    for (key, v) in tag_keys.chunks_exact(EXTERNAL_STRING).zip(tag_versions.chunks_exact(VERSION)) {
        if text(key, strings)? == request { tag = Some(version(v, strings)?); break; }
    }
    // If `latest` is too new Bun picks the highest eligible stable release. Other tags
    // identify a specific version. Never search for an older tarball if the selection
    // isn't installed; installation and version selection are separate operations.
    let range = if tag.is_some() { None } else { Some(Range::parse(request)?) };
    let mut best: Option<Version> = None;
    for (keys, values) in [(120, 128), (136, 144)] {
        let keys = slice(bytes, keys, versions, VERSION)?;
        let values = slice(bytes, values, releases, PACKAGE_VERSION)?;
        if keys.len() / VERSION != values.len() / PACKAGE_VERSION { return None; }
        for (k, value) in keys.chunks_exact(VERSION).zip(values.chunks_exact(PACKAGE_VERSION)).rev() {
            let published = f64::from_le_bytes(word(value, 240)?);
            if cutoff.is_some_and(|end| !(published > 0.0 && published <= end)) { continue; }
            let v = version(k, strings)?;
            if tag.as_ref() == Some(&v) { return Some(v); }
            let matches = match &range {
                Some(range) => range.matches(&v),
                None => request == "latest" && v.pre.is_empty(),
            };
            if matches && best.as_ref().is_none_or(|old| v.cmp_precedence(old).is_gt()) { best = Some(v); }
        }
    }
    best
}

/// Bun uses legacy Wyhash v1.1 (not `Bun.hash`) for package names and registry URLs.
pub(super) fn hash(input: &[u8]) -> u64 {
    const P: [u64; 5] = [0xa0761d6478bd642f, 0xe7037ed1a0b428db, 0x8ebc6af09c88c6e3, 0x589965cc75374cc3, 0x1d8e4e27c47d124f];
    fn mix(a: u64, b: u64) -> u64 {
        let product = u128::from(a) * u128::from(b);
        (product ^ (product >> 64)) as u64
    }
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
        seed = mix(a ^ seed ^ P[0], b ^ seed ^ P[1]) ^ mix(c ^ seed ^ P[2], d ^ seed ^ P[3]);
    }
    let rem = blocks.remainder();
    if !rem.is_empty() {
        let mut result = 0;
        for (i, part) in rem.chunks(16).enumerate() {
            let (a, b) = part.split_at(part.len().min(8));
            result ^= mix(seed ^ P[2*i] ^ tail(a), seed ^ P[2*i+1] ^ if b.is_empty() { P[4] } else { tail(b) });
        }
        seed = result;
    }
    mix(seed ^ input.len() as u64, P[4])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn publish_time_selection() {
        let data = include_bytes!("../../../../../cli/tests/data/bun-cache/kitty-vt-wasm.npm");
        let select_at = |cutoff| select(data, "kitty-vt-wasm", super::super::config::NPM, "latest", cutoff);
        assert_eq!(select_at(None), Some(Version::new(0, 2, 0)));
        assert_eq!(select_at(Some(1_787_380_000_000.0)), Some(Version::new(0, 1, 1)));
        assert_eq!(select_at(Some(1_787_000_000_000.0)), None);
        assert_eq!(select(&data[..201], "kitty-vt-wasm", super::super::config::NPM, "*", None), None);
    }
}
