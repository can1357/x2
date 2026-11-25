//! Code units of compact string storage, for natives that scan a borrowed string of any
//! width (Latin-1, UCS-2 or UCS-4) and build strings from runs of its code points.

use std::borrow::Cow;

use abi::Value;
use objects::string;
use objects::{PyResult, Rt};

/// One code unit of compact string storage (Latin-1, UCS-2 or UCS-4); each is a code point.
pub(super) trait Unit: Copy {
    fn cp(self) -> u32;
    /// The unit of an ASCII character.
    fn ascii(c: u8) -> Self;
    /// The string of exactly these code points; a Latin-1 key reuses an interned spelling.
    fn text(rt: &mut Rt, units: &[Self], key: bool) -> PyResult<Value>;
    /// The Latin-1 bytes of a token that may spell a resolved plain scalar.
    fn narrow(units: &[Self]) -> Option<Cow<'_, [u8]>>;
}

fn latin1(rt: &mut Rt, units: &[u8], key: bool) -> PyResult<Value> {
    if key { string::from_latin1_key(rt, units) } else { string::from_latin1(rt, units) }
}

fn narrowed<U: Unit>(units: &[U]) -> Option<Cow<'_, [u8]>> {
    units.iter().map(|u| u8::try_from(u.cp()).ok()).collect::<Option<Vec<u8>>>().map(Into::into)
}

impl Unit for u8 {
    fn cp(self) -> u32 { u32::from(self) }
    fn ascii(c: u8) -> Self { c }
    fn text(rt: &mut Rt, units: &[u8], key: bool) -> PyResult<Value> { latin1(rt, units, key) }
    fn narrow(units: &[u8]) -> Option<Cow<'_, [u8]>> { Some(units.into()) }
}

impl Unit for u16 {
    fn cp(self) -> u32 { u32::from(self) }
    fn ascii(c: u8) -> Self { u16::from(c) }
    fn text(rt: &mut Rt, units: &[u16], key: bool) -> PyResult<Value> {
        // Decoding joins any surrogate pair, as the string's own storage would.
        match narrowed(units) { Some(bytes) => latin1(rt, &bytes, key), None => string::from_utf16_slice(rt, units) }
    }
    fn narrow(units: &[u16]) -> Option<Cow<'_, [u8]>> { narrowed(units) }
}

impl Unit for u32 {
    fn cp(self) -> u32 { self }
    fn ascii(c: u8) -> Self { u32::from(c) }
    fn text(rt: &mut Rt, units: &[u32], key: bool) -> PyResult<Value> {
        match narrowed(units) { Some(bytes) => latin1(rt, &bytes, key), None => string::from_code_points(rt, units) }
    }
    fn narrow(units: &[u32]) -> Option<Cow<'_, [u8]>> { narrowed(units) }
}
