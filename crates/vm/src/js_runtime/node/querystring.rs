//! `internal:node/querystring`: Node v26's `lib/querystring.js` in Rust: `escape`,
//! `unescape`, the bytes of `unescapeBuffer`, `parse` and `stringify`.
//!
//! The algorithms run over UTF-16 code units, as Node's do. `parse` and `stringify` look up
//! `escape` and `unescape` on the module object at each call, as Node's read them from
//! `QueryString`, so a replaced `querystring.escape` or `querystring.unescape` is used; the
//! built-in ones run their Rust bodies directly. Options are read as Node reads them,
//! getters included, and a custom decoder that throws falls back to `unescape(s, true)`.

use abi::Value;
use objects::string::{self, Str};
use objects::{Gc, MethodDef, NativeFn, PyResult, Rt};

use super::{Key, caught, export_functions, export_of, get, is_native, new_null_object, node_error, set, throw};
use crate::js_runtime::arguments::is_array;
use crate::js_runtime::ops_helpers::{js_to_string, js_truthy, js_typeof};
use crate::js_runtime::{
    JS_URI_ERROR_TYPE, arg, call_this, from_utf16, int_value, is_callable, new_str, registered, state_rt, utf16_units,
    vm_of,
};
use crate::registry::StateKey;
use crate::state::VmThread;

/// A JS function taking any number of arguments, with `length` `length`.
const fn function(name: &'static str, length: u16, f: fn(&mut Rt, Value, &[Value]) -> PyResult<Value>) -> MethodDef {
    MethodDef::method(name, NativeFn::Positional { min: 0, max: NativeFn::VARARGS, f }).with_js_length(length)
}

/// The exported functions; [`ESCAPE`] and [`UNESCAPE`] index the built-in `escape` and
/// `unescape`, whose definitions identify them (`is_native`).
static FUNCTIONS: [MethodDef; 5] = [
    function("unescapeBytes", 2, unescape_bytes_native),
    function("escape", 1, escape),
    function("unescape", 2, unescape),
    function("stringify", 4, stringify),
    function("parse", 4, parse),
];
const ESCAPE: usize = 1;
const UNESCAPE: usize = 2;

/// Fills `internal:node/querystring`.
///
/// # Errors
/// Allocation failures.
pub(super) fn export(vm: &mut VmThread, module: Value) -> PyResult<()> {
    export_functions(&mut vm.rt, module, &FUNCTIONS)
}

const HEX: &[u8; 16] = b"0123456789ABCDEF";

/// The ASCII code units `escape` keeps: `A-Z a-z 0-9 - . _ ~ ! ' ( ) *`.
const fn no_escape(unit: u16) -> bool {
    matches!(unit, 0x30..=0x39 | 0x41..=0x5A | 0x61..=0x7A | 0x2D | 0x2E | 0x5F | 0x7E | 0x21 | 0x27 | 0x28 | 0x29 | 0x2A)
}

fn push_hex(out: &mut Vec<u16>, byte: u32) {
    out.extend([u16::from(b'%'), u16::from(HEX[(byte >> 4) as usize & 15]), u16::from(HEX[byte as usize & 15])]);
}

/// `ToString(value)`'s UTF-16 units.
fn units_of(rt: &mut Rt, value: Value) -> PyResult<Vec<u16>> {
    let value = if value.is_str() { value } else { js_to_string(rt, value)? };
    Ok(utf16_units(Gc::<Str>::exact(value).expect("ToString makes a string")))
}

/// Throws Node's `URIError [ERR_INVALID_URI]: URI malformed`.
#[cold]
fn invalid_uri(rt: &mut Rt) -> objects::Raised {
    let made = (|| {
        let code = new_str(rt, "ERR_INVALID_URI")?;
        let message = new_str(rt, "URI malformed")?;
        let class = registered(rt, &JS_URI_ERROR_TYPE)?.value(rt);
        node_error(rt, "codedError", &[code, message, class])
    })();
    match made {
        Ok(error) => throw(rt, error),
        Err(raised) => raised,
    }
}

/// Node's `encodeStr(str, noEscape, hexTable)`: `None` when nothing needs escaping.
fn encode_units(rt: &mut Rt, units: &[u16]) -> PyResult<Option<Vec<u16>>> {
    let Some(first) = units.iter().position(|&unit| !no_escape(unit)) else { return Ok(None) };
    let mut out = Vec::with_capacity(units.len() + 8);
    out.extend_from_slice(&units[..first]);
    let mut i = first;
    while i < units.len() {
        let c = u32::from(units[i]);
        if c < 0x80 {
            if no_escape(units[i]) {
                out.push(units[i]);
            } else {
                push_hex(&mut out, c);
            }
        } else if c < 0x800 {
            push_hex(&mut out, 0xC0 | (c >> 6));
            push_hex(&mut out, 0x80 | (c & 0x3F));
        } else if !(0xD800..0xE000).contains(&c) {
            push_hex(&mut out, 0xE0 | (c >> 12));
            push_hex(&mut out, 0x80 | ((c >> 6) & 0x3F));
            push_hex(&mut out, 0x80 | (c & 0x3F));
        } else {
            // Any surrogate takes the next unit as its pair, as Node's loop does.
            i += 1;
            let Some(&low) = units.get(i) else { return Err(invalid_uri(rt)) };
            let point = 0x10000 + (((c & 0x3FF) << 10) | (u32::from(low) & 0x3FF));
            push_hex(&mut out, 0xF0 | (point >> 18));
            push_hex(&mut out, 0x80 | ((point >> 12) & 0x3F));
            push_hex(&mut out, 0x80 | ((point >> 6) & 0x3F));
            push_hex(&mut out, 0x80 | (point & 0x3F));
        }
        i += 1;
    }
    Ok(Some(out))
}

/// `querystring.escape(str)`.
fn escape(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    escape_value(rt, arg(args, 0))
}

fn escape_value(rt: &mut Rt, value: Value) -> PyResult<Value> {
    let value = if value.is_str() { value } else { js_to_string(rt, value)? };
    let units = utf16_units(Gc::<Str>::exact(value).expect("a string"));
    match encode_units(rt, &units)? {
        None => Ok(value),
        Some(out) => from_utf16(rt, &out),
    }
}

const fn hex_value(unit: u16) -> Option<u8> {
    match unit {
        0x30..=0x39 => Some((unit - 0x30) as u8),
        0x41..=0x46 => Some((unit - 0x41 + 10) as u8),
        0x61..=0x66 => Some((unit - 0x61 + 10) as u8),
        _ => None,
    }
}

/// Node's `unescapeBuffer` bytes: `%XX` decoded, `+` a space with `decode_spaces`, every
/// other code unit truncated to its low byte.
fn unescape_bytes(units: &[u16], decode_spaces: bool) -> Vec<u8> {
    let mut out = Vec::with_capacity(units.len());
    let max_length = units.len() as isize - 2;
    let mut index = 0;
    while index < units.len() {
        let mut current = units[index];
        if current == u16::from(b'+') && decode_spaces {
            out.push(b' ');
            index += 1;
            continue;
        }
        if current == u16::from(b'%') && (index as isize) < max_length {
            index += 1;
            current = units[index];
            match hex_value(current) {
                None => {
                    out.push(b'%');
                    continue;
                }
                Some(high) => {
                    index += 1;
                    match units.get(index).copied().and_then(hex_value) {
                        None => {
                            out.push(b'%');
                            index -= 1;
                        }
                        Some(low) => current = u16::from(high * 16 + low),
                    }
                }
            }
        }
        out.push(current as u8);
        index += 1;
    }
    out
}

/// `unescapeBytes(s, decodeSpaces)`: the bytes as a Latin-1 string (`unescapeBuffer` makes
/// the `Buffer`).
fn unescape_bytes_native(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let units = units_of(rt, arg(args, 0))?;
    let bytes = unescape_bytes(&units, js_truthy(arg(args, 1)));
    string::from_latin1(rt, &bytes)
}

/// `decodeURIComponent(s)`, or `None` where it throws: each run of `%XX` must be strict
/// UTF-8.
fn decode_uri_component(units: &[u16]) -> Option<Vec<u16>> {
    let percent = u16::from(b'%');
    let Some(first) = units.iter().position(|&unit| unit == percent) else { return Some(units.to_vec()) };
    let mut out = Vec::with_capacity(units.len());
    out.extend_from_slice(&units[..first]);
    let mut i = first;
    while i < units.len() {
        if units[i] != percent {
            out.push(units[i]);
            i += 1;
            continue;
        }
        let mut bytes = Vec::new();
        while i < units.len() && units[i] == percent {
            let high = units.get(i + 1).copied().and_then(hex_value)?;
            let low = units.get(i + 2).copied().and_then(hex_value)?;
            bytes.push(high * 16 + low);
            i += 3;
        }
        out.extend(core::str::from_utf8(&bytes).ok()?.encode_utf16());
    }
    Some(out)
}

/// Node's `qsUnescape(s, decodeSpaces)` over code units.
fn unescape_units(units: &[u16], decode_spaces: bool) -> Vec<u16> {
    decode_uri_component(units).unwrap_or_else(|| {
        String::from_utf8_lossy(&unescape_bytes(units, decode_spaces)).encode_utf16().collect()
    })
}

/// `querystring.unescape(s, decodeSpaces)`.
fn unescape(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let value = arg(args, 0);
    let value = if value.is_str() { value } else { js_to_string(rt, value)? };
    let units = utf16_units(Gc::<Str>::exact(value).expect("a string"));
    if !units.contains(&u16::from(b'%')) {
        return Ok(value);
    }
    let out = unescape_units(&units, js_truthy(arg(args, 1)));
    from_utf16(rt, &out)
}

static ESCAPE_KEY: Key = Key::name("escape");
static UNESCAPE_KEY: Key = Key::name("unescape");
static ENCODE_URI_COMPONENT: Key = Key::name("encodeURIComponent");
static DECODE_URI_COMPONENT: Key = Key::name("decodeURIComponent");
static MAX_KEYS: Key = Key::name("maxKeys");
static POP: Key = Key::name("pop");
static LENGTH: Key = Key::name("length");

/// `QueryString[name]`: the module object's current `escape` or `unescape`.
fn module_function(rt: &mut Rt, key: &'static Key) -> PyResult<Value> {
    let module = module_object(rt)?;
    let key = key.get(rt)?;
    get(rt, module, key)
}

/// The `node:querystring` module object (its default export), whose functions Node's
/// `querystring` and `url` call through property lookup; looked up once per interpreter.
///
/// # Errors
/// Loading `node:querystring`.
pub(super) fn module_object(rt: &mut Rt) -> PyResult<Value> {
    static MODULE: StateKey = StateKey::new("js.node.querystring.default");
    let module = state_rt(rt, &MODULE);
    if !module.is_unbound() {
        return Ok(module);
    }
    let module = export_of(vm_of(rt), "node:querystring", "default")?;
    vm_of(rt).set_state(&MODULE, module);
    Ok(module)
}

/// `options && typeof options[key] === 'function' ? options[key] : None`, read twice as
/// Node reads it.
fn option_function(rt: &mut Rt, options: Value, key: &'static Key) -> PyResult<Option<Value>> {
    if !js_truthy(options) {
        return Ok(None);
    }
    let key = key.get(rt)?;
    let found = get(rt, options, key)?;
    if !is_callable(rt, found) {
        return Ok(None);
    }
    get(rt, options, key).map(Some)
}

/// What `stringify` encodes with.
#[derive(Clone, Copy)]
enum Encoder {
    /// The built-in `escape`: `encodeStringified`.
    Native,
    /// Another function: `encodeStringifiedCustom`.
    Custom(Value),
}

/// `encodeStringified(v, encode)` or `encodeStringifiedCustom(v, encode)`, appended to `out`.
fn convert(rt: &mut Rt, value: Value, encoder: Encoder, out: &mut Vec<u16>) -> PyResult<()> {
    let finite = (value.is_int()) || (value.is_float() && value.as_f64().is_finite());
    match encoder {
        Encoder::Native => {
            if value.is_str() {
                let units = utf16_units(Gc::<Str>::exact(value).expect("a string"));
                match encode_units(rt, &units)? {
                    Some(encoded) => out.extend(encoded),
                    None => out.extend(units),
                }
            } else if finite {
                let text = units_of(rt, value)?;
                let big = value.is_float() && value.as_f64().abs() >= 1e21;
                match big.then(|| encode_units(rt, &text)).transpose()?.flatten() {
                    Some(encoded) => out.extend(encoded),
                    None => out.extend(text),
                }
            } else if value.is_bool() {
                out.extend(if value.as_bool() { "true" } else { "false" }.encode_utf16());
            } else if is_bigint(rt, value)? {
                out.extend(units_of(rt, value)?);
            }
        }
        Encoder::Custom(function) => {
            let primitive = if value.is_str() {
                value
            } else if finite || is_bigint(rt, value)? {
                js_to_string(rt, value)?
            } else if value.is_bool() {
                new_str(rt, if value.as_bool() { "true" } else { "false" })?
            } else {
                rt.shared().consts.empty_str
            };
            let encoded = call_this(rt, function, Value::UNDEFINED, &[primitive])?;
            out.extend(units_of(rt, encoded)?);
        }
    }
    Ok(())
}

fn is_bigint(rt: &mut Rt, value: Value) -> PyResult<bool> {
    if !value.is_heap() || value.is_str() {
        return Ok(false);
    }
    let kind = js_typeof(rt, value)?;
    Ok(super::str_is(kind, "bigint"))
}

/// `querystring.stringify(obj, sep, eq, options)`.
fn stringify(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let (object, sep, eq, options) = (arg(args, 0), arg(args, 1), arg(args, 2), arg(args, 3));
    let sep = if js_truthy(sep) { units_of(rt, sep)? } else { vec![u16::from(b'&')] };
    let eq = if js_truthy(eq) { units_of(rt, eq)? } else { vec![u16::from(b'=')] };
    let mut encode = module_function(rt, &ESCAPE_KEY)?;
    if let Some(function) = option_function(rt, options, &ENCODE_URI_COMPONENT)? {
        encode = function;
    }
    let encoder = if is_native(encode, &FUNCTIONS[ESCAPE]) { Encoder::Native } else { Encoder::Custom(encode) };
    if object.is_none() || !object.is_heap() || object.is_str() || !super::str_is(js_typeof(rt, object)?, "object") {
        return Ok(rt.shared().consts.empty_str);
    }
    abi::rooted(rt, 2, |rt, roots| {
        roots.set(0, encode);
        let keys = crate::js_runtime::own_keys(rt, object)?;
        roots.set(1, keys.value(rt));
        let encoder = match encoder {
            Encoder::Native => Encoder::Native,
            Encoder::Custom(_) => Encoder::Custom(roots[0]),
        };
        let mut fields: Vec<u16> = Vec::new();
        for index in 0..objects::list::len(keys) {
            let key = objects::list::item_at(keys, index).expect("a key");
            let value = get(rt, object, key)?;
            let mut ks = Vec::new();
            convert(rt, key, encoder, &mut ks)?;
            ks.extend_from_slice(&eq);
            if is_array(rt, value) {
                let length_key = LENGTH.get(rt)?;
                let length = get(rt, value, length_key)?;
                let length = if length.is_int() { length.as_int().max(0) as usize } else { 0 };
                if length == 0 {
                    continue;
                }
                if !fields.is_empty() {
                    fields.extend_from_slice(&sep);
                }
                for j in 0..length {
                    if j > 0 {
                        fields.extend_from_slice(&sep);
                    }
                    fields.extend_from_slice(&ks);
                    let item = get(rt, value, int_value(j as i64))?;
                    convert(rt, item, encoder, &mut fields)?;
                }
            } else {
                if !fields.is_empty() {
                    fields.extend_from_slice(&sep);
                }
                fields.extend_from_slice(&ks);
                convert(rt, value, encoder, &mut fields)?;
            }
        }
        from_utf16(rt, &fields)
    })
}

/// What `parse` decodes with.
#[derive(Clone, Copy)]
enum Decoder {
    /// The built-in `unescape`.
    Native,
    /// Another function; a throw falls back to `QueryString.unescape(s, true)`.
    Custom(Value),
}

/// Node's `decodeStr(s, decoder)`.
fn decode_str(rt: &mut Rt, units: &[u16], decoder: Decoder) -> PyResult<Value> {
    match decoder {
        Decoder::Native => from_utf16(rt, &unescape_units(units, false)),
        Decoder::Custom(function) => {
            let text = from_utf16(rt, units)?;
            abi::rooted(rt, 1, |rt, roots| {
                roots.set(0, text);
                match call_this(rt, function, Value::UNDEFINED, &[text]) {
                    Ok(value) => Ok(value),
                    Err(_) => {
                        caught(rt)?;
                        let fallback = module_function(rt, &UNESCAPE_KEY)?;
                        call_this(rt, fallback, Value::UNDEFINED, &[roots[0], Value::TRUE])
                    }
                }
            })
        }
    }
}

/// Node's `addKeyVal`.
#[expect(clippy::too_many_arguments, reason = "Node's helper, one to one")]
fn add_key_value(
    rt: &mut Rt, object: Value, key: &[u16], value: &[u16], key_encoded: bool, value_encoded: bool, decoder: Decoder,
) -> PyResult<()> {
    let key = if !key.is_empty() && key_encoded { decode_str(rt, key, decoder)? } else { from_utf16(rt, key)? };
    abi::rooted(rt, 3, |rt, roots| {
        roots.set(0, key);
        let value = if !value.is_empty() && value_encoded { decode_str(rt, value, decoder)? } else { from_utf16(rt, value)? };
        roots.set(1, value);
        // A key from a custom decoder is converted as `obj[key]` converts it.
        let key = if roots[0].is_str() { roots[0] } else { js_to_string(rt, roots[0])? };
        roots.set(0, key);
        let current = get(rt, object, roots[0])?;
        if current.is_undefined() {
            return set(rt, object, roots[0], roots[1]);
        }
        roots.set(2, current);
        let pop_key = POP.get(rt)?;
        let pop = get(rt, roots[2], pop_key)?;
        if js_truthy(pop) {
            let length_key = LENGTH.get(rt)?;
            let length = get(rt, roots[2], length_key)?;
            return set(rt, roots[2], length, roots[1]);
        }
        let pair = objects::list::from_slice(rt, &[roots[2], roots[1]])?;
        set(rt, object, roots[0], pair)
    })
}

/// `querystring.parse(qs, sep, eq, options)`: a null-prototype object.
fn parse(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let (text, sep, eq, options) = (arg(args, 0), arg(args, 1), arg(args, 2), arg(args, 3));
    let object = new_null_object(rt)?;
    let Some(text) = Gc::<Str>::exact(text) else { return Ok(object) };
    if string::len(text) == 0 {
        return Ok(object);
    }
    abi::rooted(rt, 2, |rt, roots| {
        roots.set(0, object);
        let sep = if js_truthy(sep) { units_of(rt, sep)? } else { vec![u16::from(b'&')] };
        let eq = if js_truthy(eq) { units_of(rt, eq)? } else { vec![u16::from(b'=')] };
        let mut pairs: f64 = 1000.0;
        if js_truthy(options) {
            let key = MAX_KEYS.get(rt)?;
            let max_keys = get(rt, options, key)?;
            if max_keys.is_int() || max_keys.is_float() {
                let max_keys = get(rt, options, key)?;
                let max = if max_keys.is_int() { max_keys.as_int() as f64 } else if max_keys.is_float() { max_keys.as_f64() } else { f64::NAN };
                pairs = if max > 0.0 { max } else { -1.0 };
            }
        }
        let mut decode = module_function(rt, &UNESCAPE_KEY)?;
        if let Some(function) = option_function(rt, options, &DECODE_URI_COMPONENT)? {
            decode = function;
        }
        roots.set(1, decode);
        let custom = !is_native(decode, &FUNCTIONS[UNESCAPE]);
        let decoder = if custom { Decoder::Custom(roots[1]) } else { Decoder::Native };
        let units = utf16_units(text);
        parse_units(rt, roots[0], &units, &sep, &eq, pairs, custom, decoder)?;
        Ok(roots[0])
    })
}

#[expect(clippy::too_many_arguments, reason = "the state of Node's single parse loop")]
fn parse_units(
    rt: &mut Rt, object: Value, qs: &[u16], sep: &[u16], eq: &[u16], mut pairs: f64, custom: bool, decoder: Decoder,
) -> PyResult<()> {
    let (sep_len, eq_len) = (sep.len(), eq.len());
    let plus: &[u16] = if custom { &[0x25, 0x32, 0x30] } else { &[0x20] };
    let mut last_pos = 0usize;
    let mut sep_idx = 0usize;
    let mut eq_idx = 0usize;
    let mut key: Vec<u16> = Vec::new();
    let mut value: Vec<u16> = Vec::new();
    let mut key_encoded = custom;
    let mut value_encoded = custom;
    let mut encode_check = 0;
    let decrement = |pairs: &mut f64| {
        *pairs -= 1.0;
        *pairs == 0.0
    };
    let mut i = 0;
    while i < qs.len() {
        let code = qs[i];
        if sep.get(sep_idx) == Some(&code) {
            sep_idx += 1;
            if sep_idx == sep_len {
                let end = i + 1 - sep_idx;
                if eq_idx < eq_len {
                    if last_pos < end {
                        key.extend_from_slice(&qs[last_pos..end]);
                    } else if key.is_empty() {
                        if decrement(&mut pairs) {
                            return Ok(());
                        }
                        last_pos = i + 1;
                        sep_idx = 0;
                        eq_idx = 0;
                        i += 1;
                        continue;
                    }
                } else if last_pos < end {
                    value.extend_from_slice(&qs[last_pos..end]);
                }
                add_key_value(rt, object, &key, &value, key_encoded, value_encoded, decoder)?;
                if decrement(&mut pairs) {
                    return Ok(());
                }
                key_encoded = custom;
                value_encoded = custom;
                key.clear();
                value.clear();
                encode_check = 0;
                last_pos = i + 1;
                sep_idx = 0;
                eq_idx = 0;
            }
            i += 1;
            continue;
        }
        sep_idx = 0;
        if eq_idx < eq_len {
            if eq.get(eq_idx) == Some(&code) {
                eq_idx += 1;
                if eq_idx == eq_len {
                    let end = i + 1 - eq_idx;
                    if last_pos < end {
                        key.extend_from_slice(&qs[last_pos..end]);
                    }
                    encode_check = 0;
                    last_pos = i + 1;
                }
                i += 1;
                continue;
            }
            eq_idx = 0;
            if !key_encoded {
                if code == u16::from(b'%') {
                    encode_check = 1;
                    i += 1;
                    continue;
                } else if encode_check > 0 {
                    if hex_value(code).is_some() {
                        encode_check += 1;
                        if encode_check == 3 {
                            key_encoded = true;
                        }
                        i += 1;
                        continue;
                    }
                    encode_check = 0;
                }
            }
            if code == u16::from(b'+') {
                if last_pos < i {
                    key.extend_from_slice(&qs[last_pos..i]);
                }
                key.extend_from_slice(plus);
                last_pos = i + 1;
                i += 1;
                continue;
            }
        }
        if code == u16::from(b'+') {
            if last_pos < i {
                value.extend_from_slice(&qs[last_pos..i]);
            }
            value.extend_from_slice(plus);
            last_pos = i + 1;
        } else if !value_encoded {
            if code == u16::from(b'%') {
                encode_check = 1;
            } else if encode_check > 0 {
                if hex_value(code).is_some() {
                    encode_check += 1;
                    if encode_check == 3 {
                        value_encoded = true;
                    }
                } else {
                    encode_check = 0;
                }
            }
        }
        i += 1;
    }
    if last_pos < qs.len() {
        if eq_idx < eq_len {
            key.extend_from_slice(&qs[last_pos..]);
        } else if sep_idx < sep_len {
            value.extend_from_slice(&qs[last_pos..]);
        }
    } else if eq_idx == 0 && key.is_empty() {
        return Ok(());
    }
    add_key_value(rt, object, &key, &value, key_encoded, value_encoded, decoder)
}
