//! `internal:node/url`: the URL Standard's parser, serializer and setters, the
//! `application/x-www-form-urlencoded` codec and the host algorithms of `node:url`, in Rust.
//!
//! `node:url` keeps `URL` and `URLSearchParams` as classes with Node's exact shape (prototype
//! accessors, `util.inspect` output, subclassing); each holds one private context these
//! natives build and update:
//!
//! - A URL's context is an array: its href (always ASCII) at [`HREF`], the offsets of its
//!   components ([`whatwg::Offsets`]) at 1..=11, the flags at [`FLAGS`], and slot
//!   [`SEARCH_PARAMS`] for the `URLSearchParams` object the class attaches. Getters slice the
//!   href, so components are materialized only when read. A canonical input (the common
//!   case) is recognized in one scan ([`fast`]) and becomes the href itself.
//! - A `URLSearchParams` list is `[url, name, value, name, value, …]`: slot 0 is the URL
//!   the params update (or `undefined`).

mod encode;
mod fast;
mod host;
mod legacy;
mod whatwg;

use core::cmp::Ordering;

use abi::Value;
use objects::list::{self, List};
use objects::string::{self, Str};
use objects::{Gc, MethodDef, NativeSig, PyResult, Rt};

use self::host::Host;
use self::whatwg::{HAS_HOST, HAS_PORT, HAS_QUERY, Offsets, Record, State, UrlPath};
use super::export_functions;
use crate::js_runtime::native_entry::{V1, V2, V3, positional, value_entry, value_sig};
use crate::js_runtime::ops_helpers::js_to_string;
use crate::js_runtime::{int_value, new_str, type_error};
use crate::state::VmThread;

/// The href of a URL context.
const HREF: usize = 0;
/// The flags of a URL context; the offsets are the slots before it.
const FLAGS: usize = 12;
/// The `URLSearchParams` slot of a URL context.
const SEARCH_PARAMS: usize = 13;

// Typed entries (ADR 0198) for the natives a URL's construction, accessors and params call
// per operation, so traces call them directly: they take strings `node:url` converted, so
// they run no JS.
value_entry!(parse_entry, parse, input, base);
static PARSE_SIG: NativeSig = value_sig(parse_entry as *const (), V2);
value_entry!(set_entry, set, context, which, value);
static SET_SIG: NativeSig = value_sig(set_entry as *const (), V3);
value_entry!(params_of_entry, params_of, context);
static PARAMS_OF_SIG: NativeSig = value_sig(params_of_entry as *const (), V1);
value_entry!(params_serialize_entry, params_serialize, list);
static PARAMS_SERIALIZE_SIG: NativeSig = value_sig(params_serialize_entry as *const (), V1);
value_entry!(to_usv_entry, to_usv, value);
static TO_USV_SIG: NativeSig = value_sig(to_usv_entry as *const (), V1);

static FUNCTIONS: &[MethodDef] = &[
    positional("parse", 2, parse).with_sig(&PARSE_SIG),
    positional("canParse", 2, can_parse),
    positional("set", 3, set).with_sig(&SET_SIG),
    positional("origin", 1, origin),
    positional("paramsParse", 1, params_parse),
    positional("paramsOf", 1, params_of).with_sig(&PARAMS_OF_SIG),
    positional("paramsSerialize", 1, params_serialize).with_sig(&PARAMS_SERIALIZE_SIG),
    positional("paramsSort", 1, params_sort),
    positional("toUSV", 1, to_usv).with_sig(&TO_USV_SIG),
    positional("domainToASCII", 1, domain_to_ascii),
    positional("domainToUnicode", 1, domain_to_unicode),
    positional("percentDecodeLatin1", 1, percent_decode_latin1),
    positional("hostToUnicode", 1, host_to_unicode),
];

/// Fills `internal:node/url`.
///
/// # Errors
/// Allocation failures.
pub(super) fn export(vm: &mut VmThread, module: Value) -> PyResult<()> {
    let rt = &mut vm.rt;
    export_functions(rt, module, FUNCTIONS)?;
    abi::rooted(rt, 1, |rt, roots| {
        let table = super::new_object(rt)?;
        roots.set(0, table);
        export_functions(rt, table, legacy::METHODS)?;
        let table = roots[0];
        super::export(rt, module, "legacy", table)
    })
}

/// The string argument `value` of a native with a typed entry whose contract runs no JS:
/// `node:url` converts the value first, so anything else is the library's error.
fn string_arg(rt: &mut Rt, value: Value) -> PyResult<Gc<Str>> {
    Gc::<Str>::exact(value).ok_or_else(|| type_error(rt, "internal:node/url: expected a string"))
}

/// The string argument `value` (the module's callers pass strings).
fn text(rt: &mut Rt, value: Value) -> PyResult<Gc<Str>> {
    let value = if value.is_str() { value } else { js_to_string(rt, value)? };
    Ok(Gc::<Str>::exact(value).expect("ToString makes a string"))
}

/// The code points of `text` as a USV string: a surrogate code point (always lone in x2's
/// storage, which joins pairs) becomes U+FFFD.
fn usv_points(text: Gc<Str>) -> Vec<u32> {
    string::code_points(text).map(|cp| if (0xD800..=0xDFFF).contains(&cp) { 0xFFFD } else { cp }).collect()
}

/// Runs `$body` with `$units` bound to the code units of `$text`: Latin-1 bytes borrowed in
/// place, other strings as USV code points.
macro_rules! with_units {
    ($text:expr, |$units:ident| $body:expr) => {
        match string::narrow_units(&$text) {
            Some($units) => $body,
            None => {
                let wide = usv_points($text);
                let $units: &[u32] = &wide;
                $body
            }
        }
    };
}

/// A parse result: the href (`None`: the input string, which was already canonical) and
/// the offsets of its components.
struct Parsed {
    href: Option<String>,
    at: Offsets,
}

impl Parsed {
    fn from_record(record: &Record, input: Option<&[u8]>) -> Self {
        let (href, at) = whatwg::serialize(record);
        let same = input.is_some_and(|input| input == href.as_bytes());
        Self { href: (!same).then_some(href), at }
    }
}

/// The record of a base URL string, or `None` when it fails to parse.
fn base_record(base: Gc<Str>) -> Option<Record> {
    if let Some(bytes) = string::narrow_units(&base)
        && let Some(at) = fast::canonical(bytes)
    {
        return Some(Record::from_parts(core::str::from_utf8(bytes).ok()?, &at));
    }
    with_units!(base, |units| whatwg::parse(units, None))
}

/// `new URL(input, base)` without the objects: `None` on failure.
fn parse_text(input: Gc<Str>, base: Option<Gc<Str>>) -> Option<Parsed> {
    let narrow = string::narrow_units(&input);
    let Some(base) = base else {
        if let Some(bytes) = narrow {
            if let Some(at) = fast::canonical(bytes) {
                return Some(Parsed { href: None, at });
            }
            return whatwg::parse(bytes, None).map(|record| Parsed::from_record(&record, Some(bytes)));
        }
        let wide = usv_points(input);
        return whatwg::parse(&wide[..], None).map(|record| Parsed::from_record(&record, None));
    };
    if let (Some(bytes), Some(base_bytes)) = (narrow, string::narrow_units(&base))
        && let Some(parsed) = relative_fast(bytes, base_bytes)
    {
        return Some(parsed);
    }
    let base = base_record(base)?;
    match narrow {
        Some(bytes) => whatwg::parse(bytes, Some(&base)).map(|record| Parsed::from_record(&record, Some(bytes))),
        None => {
            let wide = usv_points(input);
            whatwg::parse(&wide[..], Some(&base)).map(|record| Parsed::from_record(&record, None))
        }
    }
}

/// A path-absolute `input` (`/a/b?q#f`, canonical) against a canonical special base with a
/// host: the base's scheme and authority followed by `input`.
fn relative_fast(input: &[u8], base: &[u8]) -> Option<Parsed> {
    if input.first() != Some(&b'/') || matches!(input.get(1), Some(b'/' | b'\\')) {
        return None;
    }
    let base_at = fast::canonical(base)?;
    if base.starts_with(b"file:") {
        return None;
    }
    let path_start = base_at.path_start as usize;
    let tail = fast::tail(input, 0, true, Offsets::default())?;
    let mut at = base_at;
    at.flags = (base_at.flags & (HAS_HOST | HAS_PORT)) | tail.flags;
    at.query_start = base_at.path_start + tail.query_start;
    at.fragment_start = base_at.path_start + tail.fragment_start;
    let mut href = String::with_capacity(path_start + input.len());
    href.push_str(core::str::from_utf8(&base[..path_start]).ok()?);
    href.push_str(core::str::from_utf8(input).ok()?);
    Some(Parsed { href: Some(href), at })
}

/// The offsets of a context, in slot order after the href.
fn offsets_slots(at: &Offsets) -> [u32; 11] {
    [
        at.scheme_end,
        at.username_start,
        at.username_end,
        at.password_start,
        at.password_end,
        at.host_start,
        at.host_end,
        at.port_end,
        at.path_start,
        at.query_start,
        at.fragment_start,
    ]
}

/// The href string of a parse of `input`.
fn href_value(rt: &mut Rt, input: Gc<Str>, href: Option<&str>) -> PyResult<Value> {
    match href {
        None => Ok(input.value(rt)),
        Some(href) => string::from_latin1(rt, href.as_bytes()),
    }
}

/// A new URL context.
fn new_context(rt: &mut Rt, href: Value, at: &Offsets) -> PyResult<Value> {
    let mut values = [Value::UNDEFINED; SEARCH_PARAMS + 1];
    values[HREF] = href;
    for (slot, offset) in values[1..FLAGS].iter_mut().zip(offsets_slots(at)) {
        *slot = int_value(i64::from(offset));
    }
    values[FLAGS] = int_value(i64::from(at.flags));
    abi::rooted(rt, 1, |rt, roots| {
        roots.set(0, href);
        list::from_slice(rt, &values)
    })
}

/// `parse(input, base)`: the context of `new URL(input, base)`, or `null` when either
/// fails to parse. `base` is `undefined` or a string.
fn parse(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let input = string_arg(rt, args[0])?;
    let base = if args[1].is_undefined() { None } else { Some(string_arg(rt, args[1])?) };
    let Some(parsed) = parse_text(input, base) else { return Ok(Value::NONE) };
    let href = href_value(rt, input, parsed.href.as_deref())?;
    new_context(rt, href, &parsed.at)
}

/// `canParse(input, base)`.
fn can_parse(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let input = text(rt, args[0])?;
    let base = if args[1].is_undefined() { None } else { Some(text(rt, args[1])?) };
    Ok(Value::from_bool(parse_text(input, base).is_some()))
}

/// The context array of `value`.
fn context(rt: &mut Rt, value: Value) -> PyResult<Gc<List>> {
    match Gc::<List>::downcast(value) {
        Some(context) if list::len(context) > SEARCH_PARAMS => Ok(context),
        _ => Err(type_error(rt, "not a URL context")),
    }
}

/// The href of `context` and its offsets.
fn read_context(context: Gc<List>) -> (Gc<Str>, Offsets) {
    let href = list::item_at(context, HREF).and_then(Gc::<Str>::exact).expect("a URL context holds its href");
    let slot = |index: usize| list::item_at(context, index).map_or(0, |value| value.as_int() as u32);
    let at = Offsets {
        scheme_end: slot(1),
        username_start: slot(2),
        username_end: slot(3),
        password_start: slot(4),
        password_end: slot(5),
        host_start: slot(6),
        host_end: slot(7),
        port_end: slot(8),
        path_start: slot(9),
        query_start: slot(10),
        fragment_start: slot(11),
        flags: slot(FLAGS) as u8,
    };
    (href, at)
}

/// Stores a new href and its offsets into `context`, keeping its `URLSearchParams` slot.
fn write_context(rt: &mut Rt, context: Gc<List>, href: Value, at: &Offsets) -> PyResult<()> {
    list::setitem(rt, context, index_value(HREF), href)?;
    for (index, offset) in offsets_slots(at).into_iter().enumerate() {
        list::setitem(rt, context, index_value(index + 1), int_value(i64::from(offset)))?;
    }
    list::setitem(rt, context, index_value(FLAGS), int_value(i64::from(at.flags)))
}

/// The list index `index` as a key.
fn index_value(index: usize) -> Value {
    int_value(index as i64)
}

/// The setters, in `set`'s numbering.
#[derive(Clone, Copy)]
enum Setter {
    Href,
    Protocol,
    Username,
    Password,
    Host,
    Hostname,
    Port,
    Pathname,
    Search,
    Hash,
    /// The serialized `URLSearchParams` (already encoded): the query, or none when empty.
    Query,
}

impl Setter {
    const fn numbered(which: i64) -> Option<Self> {
        Some(match which {
            0 => Self::Href,
            1 => Self::Protocol,
            2 => Self::Username,
            3 => Self::Password,
            4 => Self::Host,
            5 => Self::Hostname,
            6 => Self::Port,
            7 => Self::Pathname,
            8 => Self::Search,
            9 => Self::Hash,
            10 => Self::Query,
            _ => return None,
        })
    }
}

/// Applies the setter `which` with `units` (a USV string) to `record`.
fn apply<U: crate::js_runtime::units::Unit>(record: &mut Record, which: Setter, units: &[U]) {
    let points = || units.iter().map(|unit| unit.cp()).collect::<Vec<u32>>();
    match which {
        Setter::Href | Setter::Query => unreachable!("handled by `set`"),
        Setter::Protocol => {
            let mut input: Vec<u32> = points();
            input.push(u32::from(b':'));
            whatwg::parse_into(&input[..], record, State::SchemeStart);
        }
        Setter::Username if !record.cannot_have_credentials_or_port() => record.set_username(&points()),
        Setter::Password if !record.cannot_have_credentials_or_port() => record.set_password(&points()),
        Setter::Username | Setter::Password => {}
        Setter::Host if !record.has_opaque_path() => {
            whatwg::parse_into(units, record, State::Host);
        }
        Setter::Hostname if !record.has_opaque_path() => {
            whatwg::parse_into(units, record, State::Hostname);
        }
        Setter::Host | Setter::Hostname => {}
        Setter::Port if record.cannot_have_credentials_or_port() => {}
        Setter::Port if units.is_empty() => record.port = None,
        Setter::Port => {
            whatwg::parse_into(units, record, State::Port);
        }
        Setter::Pathname if record.has_opaque_path() => {}
        Setter::Pathname => {
            record.path = UrlPath::List(Vec::new());
            whatwg::parse_into(units, record, State::PathStart);
        }
        Setter::Search | Setter::Hash if units.is_empty() => {
            if matches!(which, Setter::Search) {
                record.query = None;
            } else {
                record.fragment = None;
            }
            record.strip_trailing_spaces_from_opaque_path();
        }
        Setter::Search => {
            record.query = Some(String::new());
            let units = if units[0].cp() == u32::from(b'?') { &units[1..] } else { units };
            whatwg::parse_into(units, record, State::Query);
        }
        Setter::Hash => {
            record.fragment = Some(String::new());
            let units = if units[0].cp() == u32::from(b'#') { &units[1..] } else { units };
            whatwg::parse_into(units, record, State::Fragment);
        }
    }
}

/// `set(context, which, value)`: runs a setter of `URL` on the context. Answers `false`
/// when the href setter's value fails to parse (the context is then unchanged), else
/// `true`.
fn set(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let context = context(rt, args[0])?;
    let Some(which) = Setter::numbered(if args[1].is_int() { args[1].as_int() } else { -1 }) else {
        return Err(type_error(rt, "unknown URL setter"));
    };
    let value = string_arg(rt, args[2])?;
    if matches!(which, Setter::Href) {
        let Some(parsed) = parse_text(value, None) else { return Ok(Value::FALSE) };
        let href = href_value(rt, value, parsed.href.as_deref())?;
        write_context(rt, context, href, &parsed.at)?;
        return Ok(Value::TRUE);
    }
    let (href, at) = read_context(context);
    let old = string::narrow_units(&href).and_then(|bytes| core::str::from_utf8(bytes).ok()).expect("an href is ASCII");
    let mut record = Record::from_parts(old, &at);
    if matches!(which, Setter::Query) {
        let query = string::narrow_units(&value).and_then(|bytes| core::str::from_utf8(bytes).ok()).unwrap_or_default();
        record.query = (!query.is_empty()).then(|| query.to_owned());
        record.strip_trailing_spaces_from_opaque_path();
    } else {
        with_units!(value, |units| apply(&mut record, which, units));
    }
    let (serialized, at) = whatwg::serialize(&record);
    if serialized == old {
        return Ok(Value::TRUE);
    }
    let href = string::from_latin1(rt, serialized.as_bytes())?;
    write_context(rt, context, href, &at)?;
    Ok(Value::TRUE)
}

/// `origin(context)`: the ASCII serialization of the URL's origin.
fn origin(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let context = context(rt, args[0])?;
    let (href, at) = read_context(context);
    let text = string::narrow_units(&href).and_then(|bytes| core::str::from_utf8(bytes).ok()).expect("an href is ASCII");
    let origin = origin_of(text, &at);
    new_str(rt, &origin)
}

fn origin_of(href: &str, at: &Offsets) -> String {
    let scheme = &href[..at.scheme_end as usize];
    match scheme {
        "ftp" | "http" | "https" | "ws" | "wss" => {
            format!("{scheme}://{}", &href[at.host_start as usize..at.port_end as usize])
        }
        "blob" => {
            let path = &href[at.path_start as usize..at.query_start as usize];
            match whatwg::parse(path.as_bytes(), None) {
                Some(inner) if matches!(inner.scheme.as_str(), "http" | "https") => {
                    let (inner_href, inner_at) = whatwg::serialize(&inner);
                    origin_of(&inner_href, &inner_at)
                }
                _ => "null".to_owned(),
            }
        }
        _ => "null".to_owned(),
    }
}

/// The value of a form-urlencoded field: `+` is a space, and a field holding a valid
/// percent sequence is percent-decoded and decoded as UTF-8 (Node's `parseParams`).
fn field<U: crate::js_runtime::units::Unit>(rt: &mut Rt, units: &[U]) -> PyResult<Value> {
    let plus = u32::from(b'+');
    let encoded = units.windows(3).any(|window| {
        window[0].cp() == u32::from(b'%') && is_hex(window[1].cp()) && is_hex(window[2].cp())
    });
    if !encoded {
        if !units.iter().any(|unit| unit.cp() == plus) {
            return U::text(rt, units, false);
        }
        let mut out: Vec<U> = units.to_vec();
        for unit in &mut out {
            if unit.cp() == plus {
                *unit = U::ascii(b' ');
            }
        }
        return U::text(rt, &out, false);
    }
    let points: Vec<u32> = units.iter().map(|unit| if unit.cp() == plus { 0x20 } else { unit.cp() }).collect();
    let bytes = encode::percent_decode(&encode::utf8(&points));
    new_str(rt, &String::from_utf8_lossy(&bytes))
}

const fn is_hex(cp: u32) -> bool {
    matches!(cp, 0x30..=0x39 | 0x41..=0x46 | 0x61..=0x66)
}

/// Appends the name and value fields of `query` (Node's `parseParams`) to `out`.
fn parse_pairs<U: crate::js_runtime::units::Unit>(rt: &mut Rt, query: &[U], out: Gc<List>) -> PyResult<()> {
    let query = if query.first().is_some_and(|unit| unit.cp() == u32::from(b'?')) { &query[1..] } else { query };
    for pair in query.split(|unit| unit.cp() == u32::from(b'&')) {
        if pair.is_empty() {
            continue;
        }
        let (name, value) = match pair.iter().position(|unit| unit.cp() == u32::from(b'=')) {
            Some(at) => (&pair[..at], &pair[at + 1..]),
            None => (pair, &pair[pair.len()..]),
        };
        let name = field(rt, name)?;
        abi::rooted(rt, 1, |rt, roots| {
            roots.set(0, name);
            list::append(rt, out, roots[0])?;
            let value = field(rt, value)?;
            list::append(rt, out, value)
        })?;
    }
    Ok(())
}

/// `paramsParse(text)`: `[undefined, name, value, …]`, the pairs of a query string
/// (a leading `?` is skipped).
fn params_parse(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let query = text(rt, args[0])?;
    let out = list::with_capacity(rt, 1)?;
    abi::rooted(rt, 1, |rt, roots| {
        roots.set(0, out.value(rt));
        list::append(rt, out, Value::UNDEFINED)?;
        with_units!(query, |units| parse_pairs(rt, units, out))?;
        Ok(roots[0])
    })
}

/// `paramsOf(context)`: the params list of the query of the URL `context`
/// (`[context, name, value, …]`), parsed in place from its href.
fn params_of(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let context = self::context(rt, args[0])?;
    let (href, at) = read_context(context);
    let range = if at.flags & HAS_QUERY == 0 {
        0..0
    } else {
        at.query_start as usize + 1..at.fragment_start as usize
    };
    let pairs = with_units!(href, |units| units[range.clone()].iter().filter(|&&unit| u32::from(unit) == u32::from(b'&')).count()) + 1;
    let out = list::with_capacity(rt, 1 + 2 * pairs)?;
    abi::rooted(rt, 2, |rt, roots| {
        roots.set(0, out.value(rt));
        roots.set(1, href.value(rt));
        list::append(rt, out, context.value(rt))?;
        if !range.is_empty() {
            with_units!(href, |units| parse_pairs(rt, &units[range.clone()], out))?;
        }
        Ok(roots[0])
    })
}

/// `paramsSerialize(list)`: the `application/x-www-form-urlencoded` serialization of the
/// pairs from slot 1 on.
fn params_serialize(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let Some(pairs) = Gc::<List>::downcast(args[0]) else { return Err(type_error(rt, "not a params list")) };
    let mut out = String::new();
    for index in 1..list::len(pairs) {
        let Some(item) = list::item_at(pairs, index).and_then(Gc::<Str>::exact) else { continue };
        if index > 1 {
            out.push(if index % 2 == 0 { '=' } else { '&' });
        }
        match string::narrow_units(&item) {
            Some(bytes) => {
                for &byte in bytes {
                    if byte == b' ' {
                        out.push('+');
                    } else {
                        encode::code_point(u32::from(byte), encode::FORM, &mut out);
                    }
                }
            }
            None => encode::string(&usv_points(item), encode::FORM, true, &mut out),
        }
    }
    string::from_latin1(rt, out.as_bytes())
}

/// The UTF-16 code units of `text`, in order.
fn utf16(text: Gc<Str>) -> impl Iterator<Item = u16> {
    string::code_points(text).flat_map(|cp| {
        let mut units = [0u16; 2];
        let count = match char::from_u32(cp) {
            Some(scalar) => scalar.encode_utf16(&mut units).len(),
            None => {
                units[0] = cp as u16;
                1
            }
        };
        units.into_iter().take(count)
    })
}

/// `paramsSort(list)`: sorts the pairs from slot 1 on by name, comparing UTF-16 code
/// units; equal names keep their order.
fn params_sort(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let Some(pairs) = Gc::<List>::downcast(args[0]) else { return Err(type_error(rt, "not a params list")) };
    let length = list::len(pairs);
    let mut entries: Vec<(Value, Value)> = (1..length.saturating_sub(1))
        .step_by(2)
        .filter_map(|index| Some((list::item_at(pairs, index)?, list::item_at(pairs, index + 1)?)))
        .collect();
    // Nothing allocates while the pairs are out of the list: no collection can run.
    entries.sort_by(|a, b| match (Gc::<Str>::exact(a.0), Gc::<Str>::exact(b.0)) {
        (Some(a), Some(b)) => utf16(a).cmp(utf16(b)),
        _ => Ordering::Equal,
    });
    for (position, (name, value)) in entries.into_iter().enumerate() {
        let index = 1 + 2 * position;
        list::setitem(rt, pairs, index_value(index), name)?;
        list::setitem(rt, pairs, index_value(index + 1), value)?;
    }
    Ok(Value::UNDEFINED)
}

/// `toUSV(text)`: the string `text` with each lone surrogate replaced by U+FFFD.
fn to_usv(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let value = string_arg(rt, args[0])?;
    if string::narrow_units(&value).is_some() || !string::code_points(value).any(|cp| (0xD800..=0xDFFF).contains(&cp)) {
        return Ok(value.value(rt));
    }
    string::from_code_points(rt, &usv_points(value))
}

/// The host of `ws://` followed by `domain`, or `None` when that fails to parse.
fn domain_host(domain: Gc<Str>) -> Option<Host> {
    let mut input: Vec<u32> = "ws://".chars().map(u32::from).collect();
    input.extend(usv_points(domain));
    whatwg::parse(&input[..], None)?.host
}

/// `url.domainToASCII(domain)`.
fn domain_to_ascii(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let domain = text(rt, args[0])?;
    let mut out = String::new();
    if let Some(host) = domain_host(domain) {
        host.serialize(&mut out);
    }
    new_str(rt, &out)
}

/// `url.domainToUnicode(domain)`.
fn domain_to_unicode(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let domain = text(rt, args[0])?;
    match domain_host(domain) {
        Some(Host::Name(name)) => string::from_code_points(rt, &host::domain_to_unicode(&name)),
        Some(host) => {
            let mut out = String::new();
            host.serialize(&mut out);
            new_str(rt, &out)
        }
        None => new_str(rt, ""),
    }
}

/// `hostToUnicode(host)`: a serialized host with its `xn--` labels decoded
/// (`url.format(url, { unicode: true })`).
fn host_to_unicode(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let host = text(rt, args[0])?;
    let Some(ascii) = string::narrow_units(&host).and_then(|bytes| core::str::from_utf8(bytes).ok()) else {
        return Ok(host.value(rt));
    };
    let decoded = host::domain_to_unicode(ascii);
    string::from_code_points(rt, &decoded)
}

/// `percentDecodeLatin1(text)`: the bytes of percent-decoding `text`'s UTF-8 encoding, one
/// Latin-1 code point each (for `Buffer.from(…, 'latin1')`).
fn percent_decode_latin1(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let value = text(rt, args[0])?;
    let bytes = encode::percent_decode(&encode::utf8(&usv_points(value)));
    string::from_latin1(rt, &bytes)
}
