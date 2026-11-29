//! The disk layout of Bun 1.4.4's `src/install/npm.rs` manifest cache (64-bit, LE).
//! Read the package header and length-prefixed arrays; never cast disk bytes to Rust types.
//! Reject unknown layouts. In particular, a cache directory's mtime is NOT a publish time.

use semver::{BuildMetadata, Prerelease, Version};

use super::range::Range;
use super::legacy_hash;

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
    if !bytes.starts_with(MAGIC) || integer(bytes, MAGIC.len())? != legacy_hash(registry.as_bytes())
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
