//! ECMAScript's URI and URI-component percent codecs.

use abi::Value;
use objects::dict::Dict;
use objects::string::{self, Str};
use objects::{Exc, Gc, MethodDef, NativeFn, PyResult, Rt};

use super::{JS_URI_ERROR_TYPE, add_natives, arg, from_utf16, js_to_string, new_str, throw, utf16_units};

const RESERVED: &[u8] = b";/?:@&=+$,#";
const HEX: &[u8; 16] = b"0123456789ABCDEF";

static FUNCTIONS: &[MethodDef] = &[
    function("encodeURI", encode::<true>).with_js_length(1),
    function("encodeURIComponent", encode::<false>).with_js_length(1),
    function("decodeURI", decode::<true>).with_js_length(1),
    function("decodeURIComponent", decode::<false>).with_js_length(1),
];

const fn function(name: &'static str, f: fn(&mut Rt, Value, &[Value]) -> PyResult<Value>) -> MethodDef {
    MethodDef::method(name, NativeFn::Positional { min: 0, max: NativeFn::VARARGS, f })
}

/// Installs the four URI functions after the JS error types are available.
pub(super) fn install(rt: &mut Rt, globals: Gc<Dict>) -> PyResult<()> {
    add_natives(rt, globals, FUNCTIONS)
}

/// `encodeURIComponent(value)`, for natives that call it (`url.format`'s auth).
///
/// # Errors
/// `ToString`'s errors; `URIError` for a lone surrogate.
pub(super) fn encode_component(rt: &mut Rt, value: Value) -> PyResult<Value> {
    encode::<false>(rt, Value::UNDEFINED, &[value])
}

/// `decodeURIComponent(value)`, for natives that call it (`url.parse`'s auth).
///
/// # Errors
/// `ToString`'s errors; `URIError` for a malformed sequence.
pub(super) fn decode_component(rt: &mut Rt, value: Value) -> PyResult<Value> {
    decode::<false>(rt, Value::UNDEFINED, &[value])
}

fn malformed(rt: &mut Rt) -> objects::Raised {
    throw(rt, &JS_URI_ERROR_TYPE, Exc::ValueError, "URI malformed")
}

fn encode<const WHOLE: bool>(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let value = js_to_string(rt, arg(args, 0))?;
    let text = Gc::<Str>::exact(value).expect("ToString result");
    let kept = |point: u32| {
        u8::try_from(point).is_ok_and(|byte| {
            byte.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&byte) || (WHOLE && RESERVED.contains(&byte))
        })
    };
    // Nothing to escape: the result is the string itself.
    let Some(first) = string::code_points(text).position(|point| !kept(point)) else { return Ok(value); };
    let units = utf16_units(text);
    let mut out = String::with_capacity(units.len());
    // The code points before `first` are kept ASCII, one UTF-16 unit each.
    out.extend(units[..first].iter().map(|&unit| char::from(unit as u8)));
    for scalar in char::decode_utf16(units[first..].iter().copied()) {
        let scalar = scalar.map_err(|_| malformed(rt))?;
        if kept(u32::from(scalar)) {
            out.push(scalar);
            continue;
        }
        let mut utf8 = [0; char::MAX_LEN_UTF8];
        for &byte in scalar.encode_utf8(&mut utf8).as_bytes() {
            out.push('%');
            out.push(char::from(HEX[usize::from(byte >> 4)]));
            out.push(char::from(HEX[usize::from(byte & 15)]));
        }
    }
    new_str(rt, &out)
}

fn byte(input: &mut &[u16]) -> Option<u8> {
    let &[percent, hi, lo] = input.split_off(..3)?.as_array()?;
    if percent != u16::from(b'%') {
        return None;
    }
    let hi = u8::try_from(hi).ok().and_then(|digit| char::from(digit).to_digit(16))?;
    let lo = u8::try_from(lo).ok().and_then(|digit| char::from(digit).to_digit(16))?;
    u8::try_from((hi << 4) | lo).ok()
}

fn decode<const WHOLE: bool>(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let value = js_to_string(rt, arg(args, 0))?;
    let text = Gc::<Str>::exact(value).expect("ToString result");
    if !string::code_points(text).any(|point| point == u32::from(b'%')) {
        return Ok(value);
    }
    let units = utf16_units(text);
    let mut input = units.as_slice();
    let mut out = Vec::with_capacity(units.len());
    while let Some(&first) = input.first() {
        if first != u16::from(b'%') {
            out.push(*input.split_off_first().expect("first code unit"));
            continue;
        }
        let escaped = input;
        let first = byte(&mut input).ok_or_else(|| malformed(rt))?;
        let width = match first {
            0x00..=0x7f => 1,
            0xc2..=0xdf => 2,
            0xe0..=0xef => 3,
            0xf0..=0xf4 => 4,
            _ => return Err(malformed(rt)),
        };
        if WHOLE && width == 1 && RESERVED.contains(&first) {
            out.extend_from_slice(escaped.first_chunk::<3>().expect("percent escape"));
            continue;
        }
        let mut bytes = [0; char::MAX_LEN_UTF8];
        bytes[0] = first;
        for next in &mut bytes[1..width] {
            *next = byte(&mut input).ok_or_else(|| malformed(rt))?;
        }
        let decoded = core::str::from_utf8(&bytes[..width]).map_err(|_| malformed(rt))?;
        out.extend(decoded.encode_utf16());
    }
    from_utf16(rt, &out)
}

#[cfg(test)]
mod tests {
    use abi::Value;
    use objects::{Rt, string};

    /// Runs `body` on a runtime with the ECMAScript built-ins installed.
    fn with_js(body: impl FnOnce(&mut Rt)) {
        let mut interpreter = crate::Interpreter::new(crate::VmConfig {
            native_stack_bytes: 1 << 20,
            ..crate::VmConfig::default()
        })
        .unwrap();
        let vm = interpreter.main_context_mut();
        crate::js_runtime::install_language(vm).unwrap();
        body(&mut vm.rt);
    }

    /// Whether `encodeURI` (`WHOLE`) or `encodeURIComponent` returns the string `text` itself.
    fn unchanged<const WHOLE: bool>(rt: &mut Rt, text: &str) -> bool {
        abi::rooted(rt, 1, |rt, roots| {
            let value = string::from_str(rt, text).unwrap();
            roots.set(0, value);
            super::encode::<WHOLE>(rt, Value::NONE, &[value]).unwrap() == roots[0]
        })
    }

    #[test]
    fn encoding_returns_a_string_with_nothing_to_escape() {
        with_js(|rt| {
            for text in ["", "a", "abcXYZ019-_.!~*'()"] {
                assert!(unchanged::<true>(rt, text), "{text:?}");
                assert!(unchanged::<false>(rt, text), "{text:?}");
            }
            assert!(unchanged::<true>(rt, ";/?:@&=+$,#"));
            assert!(!unchanged::<false>(rt, ";/?:@&=+$,#"));
            for text in ["a b", "%", "\u{e9}", "\u{65e5}", "\u{1f600}"] {
                assert!(!unchanged::<true>(rt, text), "{text:?}");
            }
        });
    }
}
