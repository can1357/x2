//! Node's legacy `url.parse`, `url.format` and `url.resolve` (`lib/url.js`):
//! `Url.prototype.parse`, `format`, `parseHost` and `resolveObject` as natives that take
//! `this`.
//!
//! They read and write the `Url`'s own properties and call the overridable protocol as
//! Node does: `this.parseHost()` and `this.format()` through property lookup, and
//! `querystring.parse`/`stringify` through the `querystring` module object. Strings are
//! scanned as UTF-16 code units, as Node scans them.

use abi::Value;
use objects::string::{self, Str};
use objects::{Gc, MethodDef, NativeFn, PyResult, Rt};

use super::super::{Key, call_method, export_of, get, is_native, new_null_object, node_error, set, throw};
use crate::js_runtime::ops_helpers::{js_strict_eq, js_to_string, js_truthy, js_typeof};
use crate::js_runtime::uri::{decode_component, encode_component};
use crate::js_runtime::{
    JS_TYPE_ERROR_TYPE, arg, construct, from_utf16, new_str, own_keys, registered, state_rt, utf16_units, vm_of,
};
use crate::registry::StateKey;

/// `node:url`'s own `Url` constructor, which `resolveObject` builds its results with, as
/// Node's module uses its internal binding (a replaced `url.Url` export does not count).
static URL_CLASS: StateKey = StateKey::new("js.node.url.Url");

/// The `Url` constructor, looked up once per interpreter.
///
/// # Errors
/// Loading `node:url`.
fn url_class(rt: &mut Rt) -> PyResult<Value> {
    let class = state_rt(rt, &URL_CLASS);
    if !class.is_unbound() {
        return Ok(class);
    }
    let class = export_of(vm_of(rt), "node:url", "Url")?;
    vm_of(rt).set_state(&URL_CLASS, class);
    Ok(class)
}

const fn method(name: &'static str, length: u16, f: fn(&mut Rt, Value, &[Value]) -> PyResult<Value>) -> MethodDef {
    MethodDef::method(name, NativeFn::Positional { min: 0, max: NativeFn::VARARGS, f })
        .with_js_length(length)
        .with_js_receiver()
}

/// `Url.prototype.parse`, `format`, `parseHost` and `resolveObject`, exported as the
/// `legacy` table.
pub(super) static METHODS: &[MethodDef] = &[
    method("parse", 3, parse),
    method("format", 0, format),
    method("parseHost", 0, parse_host),
    method("resolveObject", 1, resolve_object),
];
/// [`METHODS`]' indices of `parse`, `format` and `parseHost`, which the natives call
/// directly while `this` still has them ([`invoke`]).
const PARSE_METHOD: usize = 0;
const FORMAT_METHOD: usize = 1;
const PARSE_HOST_METHOD: usize = 2;

static PROTOCOL: Key = Key::name("protocol");
static SLASHES: Key = Key::name("slashes");
static AUTH: Key = Key::name("auth");
static HOST: Key = Key::name("host");
static PORT: Key = Key::name("port");
static HOSTNAME: Key = Key::name("hostname");
static HASH: Key = Key::name("hash");
static SEARCH: Key = Key::name("search");
static QUERY: Key = Key::name("query");
static PATHNAME: Key = Key::name("pathname");
static PATH: Key = Key::name("path");
static HREF: Key = Key::name("href");
static INPUT: Key = Key::name("input");
static PARSE_HOST: Key = Key::name("parseHost");
static FORMAT: Key = Key::name("format");
static PARSE: Key = Key::name("parse");
static QS_STRINGIFY: Key = Key::name("stringify");

const fn u(c: u8) -> u16 {
    c as u16
}

/// The protocols whose URLs have no host (`javascript:`).
fn hostless(protocol: &[u16]) -> bool {
    is(protocol, "javascript") || is(protocol, "javascript:")
}

/// The protocols whose URLs have `//` and a host.
fn slashed(protocol: &[u16]) -> bool {
    ["http", "http:", "https", "https:", "ftp", "ftp:", "gopher", "gopher:", "file", "file:", "ws", "ws:", "wss", "wss:"]
        .iter()
        .any(|name| is(protocol, name))
}

/// `units` are exactly the ASCII literal `text`.
fn is(units: &[u16], text: &str) -> bool {
    units.len() == text.len() && units.iter().zip(text.bytes()).all(|(&unit, byte)| unit == u16::from(byte))
}

/// Appends the units of the ASCII literal `text`.
fn push_ascii(out: &mut Vec<u16>, text: &str) {
    out.extend(text.bytes().map(u16::from));
}

fn utf16(text: &str) -> Vec<u16> {
    text.encode_utf16().collect()
}

/// A code unit JavaScript's `\s` matches.
const fn is_js_space(unit: u16) -> bool {
    matches!(unit, 0x09..=0x0D | 0x20 | 0xA0 | 0x1680 | 0x2000..=0x200A | 0x2028 | 0x2029 | 0x202F | 0x205F | 0x3000 | 0xFEFF)
}

fn put(rt: &mut Rt, this: Value, key: &'static Key, value: Value) -> PyResult<()> {
    let key = key.get(rt)?;
    set(rt, this, key, value)
}

fn put_units(rt: &mut Rt, this: Value, key: &'static Key, units: &[u16]) -> PyResult<()> {
    let value = from_utf16(rt, units)?;
    put(rt, this, key, value)
}

fn read(rt: &mut Rt, this: Value, key: &'static Key) -> PyResult<Value> {
    let key = key.get(rt)?;
    get(rt, this, key)
}

/// `ToString(value)`'s UTF-16 units.
fn units_of(rt: &mut Rt, value: Value) -> PyResult<Vec<u16>> {
    let value = if value.is_str() { value } else { js_to_string(rt, value)? };
    Ok(utf16_units(Gc::<Str>::exact(value).expect("ToString makes a string")))
}

/// `value || ''` as units.
fn or_empty(rt: &mut Rt, value: Value) -> PyResult<Vec<u16>> {
    if js_truthy(value) { units_of(rt, value) } else { Ok(Vec::new()) }
}

/// Node's `ERR_INVALID_URL` for `url`, with its `input`.
#[cold]
fn invalid_url(rt: &mut Rt, url: Value) -> objects::Raised {
    let made = (|| {
        let code = new_str(rt, "ERR_INVALID_URL")?;
        let message = new_str(rt, "Invalid URL")?;
        let class = registered(rt, &JS_TYPE_ERROR_TYPE)?.value(rt);
        let error = node_error(rt, "codedError", &[code, message, class])?;
        abi::rooted(rt, 1, |rt, roots| {
            roots.set(0, error);
            put(rt, roots[0], &INPUT, url)?;
            Ok(roots[0])
        })
    })();
    match made {
        Ok(error) => throw(rt, error),
        Err(raised) => raised,
    }
}

/// `querystring[name](arg)` on the module object, as Node's `url` calls it.
fn querystring(rt: &mut Rt, name: &'static Key, value: Value) -> PyResult<Value> {
    let module = super::super::querystring::module_object(rt)?;
    let key = name.get(rt)?;
    call_method(rt, module, key, &[value])
}

/// `Url.prototype.parse(url, parseQueryString, slashesDenoteHost)`.
fn parse(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let (this, url) = (arg(args, 0), arg(args, 1));
    let parse_query = js_truthy(arg(args, 2));
    let slashes_denote_host = js_truthy(arg(args, 3));
    let Some(text) = Gc::<Str>::exact(url) else {
        let made = (|| {
            let name = new_str(rt, "url")?;
            let expected = new_str(rt, "string")?;
            node_error(rt, "invalidArgType", &[name, expected, url])
        })();
        return Err(match made {
            Ok(error) => throw(rt, error),
            Err(raised) => raised,
        });
    };
    let input = utf16_units(text);
    let (mut rest, has_hash, has_at) = trim(&input);

    if !slashes_denote_host && !has_hash && !has_at && let Some(question) = simple_path(&rest) {
        put_units(rt, this, &PATH, &rest)?;
        put_units(rt, this, &HREF, &rest)?;
        put_units(rt, this, &PATHNAME, &rest[..question])?;
        if question < rest.len() {
            put_units(rt, this, &SEARCH, &rest[question..])?;
            let query = from_utf16(rt, &rest[question + 1..])?;
            let query = if parse_query { querystring(rt, &PARSE, query)? } else { query };
            put(rt, this, &QUERY, query)?;
        } else if parse_query {
            put(rt, this, &SEARCH, Value::NONE)?;
            let query = new_null_object(rt)?;
            put(rt, this, &QUERY, query)?;
        }
        return Ok(this);
    }

    let mut proto: Option<Vec<u16>> = None;
    let mut lower_proto: Vec<u16> = Vec::new();
    let scheme = rest.iter().take_while(|&&unit| is_scheme_unit(unit)).count();
    if scheme > 0 && rest.get(scheme) == Some(&u(b':')) {
        let found = rest[..=scheme].to_vec();
        lower_proto = found.iter().map(|&unit| if (0x41..=0x5A).contains(&unit) { unit + 0x20 } else { unit }).collect();
        put_units(rt, this, &PROTOCOL, &lower_proto)?;
        rest.drain(..=scheme);
        proto = Some(found);
    }

    let mut slashes = false;
    if slashes_denote_host || proto.is_some() || host_pattern(&rest) {
        slashes = rest.first() == Some(&u(b'/')) && rest.get(1) == Some(&u(b'/'));
        if slashes && !(proto.is_some() && hostless(&lower_proto)) {
            rest.drain(..2);
            put(rt, this, &SLASHES, Value::TRUE)?;
        }
    }

    if !hostless(&lower_proto) && (slashes || proto.as_ref().is_some_and(|proto| !slashed(proto))) {
        rest = parse_authority(rt, this, url, rest)?;
    }

    if !hostless(&lower_proto) {
        rest = auto_escape(rest);
    }

    let mut question = None;
    let mut hash = None;
    for (i, &code) in rest.iter().enumerate() {
        if code == u(b'#') {
            put_units(rt, this, &HASH, &rest[i..])?;
            hash = Some(i);
            break;
        }
        if code == u(b'?') && question.is_none() {
            question = Some(i);
        }
    }
    if let Some(question) = question {
        let end = hash.unwrap_or(rest.len());
        put_units(rt, this, &SEARCH, &rest[question..end])?;
        let query = from_utf16(rt, &rest[question + 1..end])?;
        let query = if parse_query { querystring(rt, &PARSE, query)? } else { query };
        put(rt, this, &QUERY, query)?;
    } else if parse_query {
        put(rt, this, &SEARCH, Value::NONE)?;
        let query = new_null_object(rt)?;
        put(rt, this, &QUERY, query)?;
    }
    match question.or(hash) {
        None if !rest.is_empty() => put_units(rt, this, &PATHNAME, &rest)?,
        Some(first) if first > 0 => put_units(rt, this, &PATHNAME, &rest[..first])?,
        _ => {}
    }
    if slashed(&lower_proto) {
        let hostname = read(rt, this, &HOSTNAME)?;
        let pathname = read(rt, this, &PATHNAME)?;
        if js_truthy(hostname) && !js_truthy(pathname) {
            put_units(rt, this, &PATHNAME, &[u(b'/')])?;
        }
    }
    let pathname = read(rt, this, &PATHNAME)?;
    let search = read(rt, this, &SEARCH)?;
    if js_truthy(pathname) || js_truthy(search) {
        let mut path = or_empty(rt, pathname)?;
        path.extend(or_empty(rt, search)?);
        put_units(rt, this, &PATH, &path)?;
    }
    let href = invoke(rt, this, &FORMAT, &[], &METHODS[FORMAT_METHOD], format)?;
    put(rt, this, &HREF, href)?;
    Ok(this)
}

/// `this[key](...args)`: when `this[key]` is still the built-in method `def`, its Rust
/// `body` runs directly, as the call would run it; anything else is called.
fn invoke(
    rt: &mut Rt,
    this: Value,
    key: &'static Key,
    args: &[Value],
    def: &'static MethodDef,
    body: fn(&mut Rt, Value, &[Value]) -> PyResult<Value>,
) -> PyResult<Value> {
    let name = key.get(rt)?;
    let method = get(rt, this, name)?;
    if !is_native(method, def) {
        return call_method(rt, this, name, args);
    }
    match args {
        [] => body(rt, Value::NONE, &[this]),
        [a, b, c] => body(rt, Value::NONE, &[this, *a, *b, *c]),
        _ => {
            let mut all = Vec::with_capacity(args.len() + 1);
            all.push(this);
            all.extend_from_slice(args);
            body(rt, Value::NONE, &all)
        }
    }
}

const fn is_scheme_unit(unit: u16) -> bool {
    matches!(unit, 0x30..=0x39 | 0x41..=0x5A | 0x61..=0x7A | 0x2E | 0x2B | 0x2D)
}

/// Trims whitespace (code units below 33, U+00A0, U+FEFF) and turns backslashes before
/// the query or hash into slashes; also whether a `#` and an `@` (before it) appear.
fn trim(url: &[u16]) -> (Vec<u16>, bool, bool) {
    let (mut has_hash, mut has_at) = (false, false);
    let (mut start, mut end): (Option<usize>, Option<usize>) = (None, None);
    let mut rest: Vec<u16> = Vec::new();
    let mut last_pos = 0;
    let (mut in_ws, mut split) = (false, false);
    for (i, &code) in url.iter().enumerate() {
        let is_ws = code < 33 || code == 0xA0 || code == 0xFEFF;
        if start.is_none() {
            if is_ws {
                continue;
            }
            last_pos = i;
            start = Some(i);
        } else if in_ws {
            if !is_ws {
                end = None;
                in_ws = false;
            }
        } else if is_ws {
            end = Some(i);
            in_ws = true;
        }
        if !split {
            match code {
                0x40 => has_at = true,
                0x23 => {
                    has_hash = true;
                    split = true;
                }
                0x3F => split = true,
                0x5C => {
                    if i > last_pos {
                        rest.extend_from_slice(&url[last_pos..i]);
                    }
                    rest.push(u(b'/'));
                    last_pos = i + 1;
                }
                _ => {}
            }
        } else if !has_hash && code == 0x23 {
            has_hash = true;
        }
    }
    if let Some(start) = start {
        if last_pos == start {
            rest = match end {
                None => url[start..].to_vec(),
                Some(end) => url[start..end].to_vec(),
            };
        } else if end.is_none() && last_pos < url.len() {
            rest.extend_from_slice(&url[last_pos..]);
        } else if let Some(end) = end
            && last_pos < end
        {
            rest.extend_from_slice(&url[last_pos..end]);
        }
    }
    (rest, has_hash, has_at)
}

/// `/^(\/\/?(?!\/)[^?\s]*)(\?[^\s]*)?$/`: the index of the `?` (or the length) when `rest`
/// is a simple path.
fn simple_path(rest: &[u16]) -> Option<usize> {
    let slash = u(b'/');
    if rest.first() != Some(&slash) {
        return None;
    }
    // `\/\/?` then not a third slash: `//x` and `/x` match, `///x` does not.
    if rest.get(1) == Some(&slash) && rest.get(2) == Some(&slash) {
        return None;
    }
    if rest.iter().any(|&unit| is_js_space(unit)) {
        return None;
    }
    Some(rest.iter().position(|&unit| unit == u(b'?')).unwrap_or(rest.len()))
}

/// `/^\/\/[^@/]+@[^@/]+/`.
fn host_pattern(rest: &[u16]) -> bool {
    if rest.len() < 2 || rest[0] != u(b'/') || rest[1] != u(b'/') {
        return false;
    }
    let tail = &rest[2..];
    let user = tail.iter().take_while(|&&unit| unit != u(b'@') && unit != u(b'/')).count();
    user > 0
        && tail.get(user) == Some(&u(b'@'))
        && tail.get(user + 1).is_some_and(|&unit| unit != u(b'@') && unit != u(b'/'))
}

/// The authority step: `auth`, `host`, `parseHost()`, the hostname checks and `toASCII`;
/// returns what remains after the host.
fn parse_authority(rt: &mut Rt, this: Value, url: Value, mut rest: Vec<u16>) -> PyResult<Vec<u16>> {
    let mut host_end = None;
    let mut at_sign = None;
    let mut non_host = None;
    let mut i = 0;
    while i < rest.len() {
        match rest[i] {
            0x09 | 0x0A | 0x0D => {
                rest.remove(i);
                continue;
            }
            0x20 | 0x22 | 0x25 | 0x27 | 0x3B | 0x3C | 0x3E | 0x5C | 0x5E | 0x60 | 0x7B | 0x7C | 0x7D => {
                non_host.get_or_insert(i);
            }
            0x23 | 0x2F | 0x3F => {
                non_host.get_or_insert(i);
                host_end = Some(i);
            }
            0x40 => {
                at_sign = Some(i);
                non_host = None;
            }
            _ => {}
        }
        if host_end.is_some() {
            break;
        }
        i += 1;
    }
    let mut host_start = 0;
    if let Some(at_sign) = at_sign {
        let auth = from_utf16(rt, &rest[..at_sign])?;
        let auth = decode_component(rt, auth)?;
        put(rt, this, &AUTH, auth)?;
        host_start = at_sign + 1;
    }
    let host_end = non_host.unwrap_or(rest.len());
    let raw_host = rest[host_start..host_end].to_vec();
    put_units(rt, this, &HOST, &raw_host)?;
    rest.drain(..host_end);
    // `this.parseHost()`; the built-in one runs here on the host just stored, which also
    // leaves the port and hostname it stores known.
    let (mut known_port, mut known_hostname) = (None, None);
    let name = PARSE_HOST.get(rt)?;
    let method = get(rt, this, name)?;
    if is_native(method, &METHODS[PARSE_HOST_METHOD]) {
        let (port, hostname) = split_host(&raw_host);
        if let Some(port) = port.filter(|port| !port.is_empty()) {
            put_units(rt, this, &PORT, port)?;
            known_port = Some(port.to_vec());
        }
        if !hostname.is_empty() {
            put_units(rt, this, &HOSTNAME, hostname)?;
            known_hostname = Some(hostname.to_vec());
        }
    } else {
        call_method(rt, this, name, &[])?;
    }
    let hostname = match known_hostname {
        Some(hostname) => hostname,
        None => {
            let hostname = read(rt, this, &HOSTNAME)?;
            if let Some(text) = Gc::<Str>::exact(hostname) {
                utf16_units(text)
            } else {
                let empty = rt.shared().consts.empty_str;
                put(rt, this, &HOSTNAME, empty)?;
                Vec::new()
            }
        }
    };
    let ipv6 = hostname.first() == Some(&u(b'[')) && hostname.last() == Some(&u(b']'));
    if !ipv6 {
        // `getHostname`: the first `/ \ # ?` ends the hostname; a `:` is an invalid port.
        if let Some(i) = hostname.iter().position(|&code| matches!(code, 0x2F | 0x5C | 0x23 | 0x3F | 0x3A)) {
            if hostname[i] == u(b':') {
                let made = (|| {
                    let name = new_str(rt, "url")?;
                    let reason = new_str(rt, "Invalid port in url")?;
                    node_error(rt, "invalidArgValue", &[name, reason, url])
                })();
                return Err(match made {
                    Ok(error) => throw(rt, error),
                    Err(raised) => raised,
                });
            }
            put_units(rt, this, &HOSTNAME, &hostname[..i])?;
            let mut moved = vec![u(b'/')];
            moved.extend_from_slice(&hostname[i..]);
            moved.extend(rest);
            rest = moved;
        }
    }
    let current = read(rt, this, &HOSTNAME)?;
    let current = Gc::<Str>::exact(current).map(utf16_units).unwrap_or_default();
    let mut hostname = if current.len() > 255 { Vec::new() } else { lowercase(rt, &current)? };
    put_units(rt, this, &HOSTNAME, &hostname)?;
    if !hostname.is_empty() {
        if ipv6 {
            if hostname.iter().any(|&code| matches!(code, 0x00 | 0x09 | 0x0A | 0x0D | 0x20 | 0x23 | 0x25 | 0x2F | 0x3C | 0x3E | 0x3F | 0x40 | 0x5C | 0x5E | 0x7C)) {
                return Err(invalid_url(rt, url));
            }
        } else {
            // An ASCII hostname is already what ToASCII makes of it: lowercase.
            if !hostname.iter().all(|&unit| unit < 0x80) {
                let points: Vec<u32> =
                    char::decode_utf16(hostname.iter().copied()).map(|decoded| decoded.map_or(0xFFFD, u32::from)).collect();
                hostname = super::host::to_ascii(&points).encode_utf16().collect();
                put_units(rt, this, &HOSTNAME, &hostname)?;
            }
            if hostname.is_empty()
                || hostname.iter().any(|&code| matches!(code, 0x00 | 0x09 | 0x0A | 0x0D | 0x20 | 0x23 | 0x25 | 0x2F | 0x3A | 0x3C | 0x3E | 0x3F | 0x40 | 0x5B | 0x5C | 0x5D | 0x5E | 0x7C))
            {
                return Err(invalid_url(rt, url));
            }
        }
    }
    let mut host = hostname.clone();
    match known_port {
        Some(port) => {
            host.push(u(b':'));
            host.extend(port);
        }
        None => {
            let port = read(rt, this, &PORT)?;
            if js_truthy(port) {
                host.push(u(b':'));
                host.extend(units_of(rt, port)?);
            }
        }
    }
    put_units(rt, this, &HOST, &host)?;
    if ipv6 {
        let inner = if hostname.len() >= 2 { &hostname[1..hostname.len() - 1] } else { &[][..] };
        put_units(rt, this, &HOSTNAME, inner)?;
        if rest.first() != Some(&u(b'/')) {
            rest.insert(0, u(b'/'));
        }
    }
    Ok(rest)
}

/// `String.prototype.toLowerCase` of UTF-16 units.
fn lowercase(rt: &mut Rt, units: &[u16]) -> PyResult<Vec<u16>> {
    if units.iter().all(|&unit| unit < 0x80) {
        return Ok(units.iter().map(|&unit| if (0x41..=0x5A).contains(&unit) { unit + 0x20 } else { unit }).collect());
    }
    let text = from_utf16(rt, units)?;
    let lower = string::change_case(rt, Gc::<Str>::exact(text).expect("a string"), false)?;
    Ok(utf16_units(Gc::<Str>::exact(lower).expect("a string")))
}

/// The RFC 2396 delimiters and unwise characters, plus `'`, that `url.parse` escapes.
fn auto_escape(rest: Vec<u16>) -> Vec<u16> {
    let escaped = |code: u16| -> Option<&'static str> {
        Some(match code {
            0x09 => "%09",
            0x0A => "%0A",
            0x0D => "%0D",
            0x20 => "%20",
            0x22 => "%22",
            0x27 => "%27",
            0x3C => "%3C",
            0x3E => "%3E",
            0x5C => "%5C",
            0x5E => "%5E",
            0x60 => "%60",
            0x7B => "%7B",
            0x7C => "%7C",
            0x7D => "%7D",
            _ => return None,
        })
    };
    if !rest.iter().any(|&code| escaped(code).is_some()) {
        return rest;
    }
    let mut out = Vec::with_capacity(rest.len() + 8);
    for code in rest {
        match escaped(code) {
            Some(text) => push_ascii(&mut out, text),
            None => out.push(code),
        }
    }
    out
}

/// `Url.prototype.parseHost()`: a trailing `:digits` becomes `port`, the rest `hostname`.
fn parse_host(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let this = arg(args, 0);
    let host = read(rt, this, &HOST)?;
    let host = units_of(rt, host)?;
    let (port, hostname) = split_host(&host);
    if let Some(port) = port.filter(|port| !port.is_empty()) {
        put_units(rt, this, &PORT, port)?;
    }
    if !hostname.is_empty() {
        put_units(rt, this, &HOSTNAME, hostname)?;
    }
    Ok(Value::UNDEFINED)
}

/// `parseHost`'s split of `host`: the digits after a last `:` followed only by digits
/// (empty for a bare trailing `:`; `None` without such a `:`), and the hostname before it.
fn split_host(host: &[u16]) -> (Option<&[u16]>, &[u16]) {
    if let Some(colon) = host.iter().rposition(|&code| code == u(b':'))
        && host[colon + 1..].iter().all(|&code| (0x30..=0x39).contains(&code))
    {
        return (Some(&host[colon + 1..]), &host[..colon]);
    }
    (None, host)
}

/// `Url.prototype.format()`: the URL string of `this`'s properties.
fn format(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    // The pieces' strings, read and converted in Node's order.
    const PROTOCOL_SLOT: usize = 0;
    const PATHNAME_SLOT: usize = 1;
    const HASH_SLOT: usize = 2;
    const HOST_SLOT: usize = 3;
    const PORT_SLOT: usize = 4;
    const SEARCH_SLOT: usize = 5;
    let this = arg(args, 0);
    let auth = read(rt, this, &AUTH)?;
    let auth = if js_truthy(auth) {
        let encoded = encode_component(rt, auth)?;
        let units = utf16_units(Gc::<Str>::exact(encoded).expect("a string"));
        let mut out = Vec::with_capacity(units.len() + 1);
        let mut i = 0;
        while i < units.len() {
            if units[i] == u(b'%') && units.get(i + 1) == Some(&u(b'3')) && units.get(i + 2) == Some(&u(b'A')) {
                out.push(u(b':'));
                i += 3;
            } else {
                out.push(units[i]);
                i += 1;
            }
        }
        out.push(u(b'@'));
        out
    } else {
        Vec::new()
    };
    abi::rooted(rt, 6, |rt, roots| {
        let empty = rt.shared().consts.empty_str;
        for slot in 0..6 {
            roots.set(slot, empty);
        }
        let protocol = read(rt, this, &PROTOCOL)?;
        roots.set(PROTOCOL_SLOT, text_or_empty(rt, protocol)?);
        let pathname = read(rt, this, &PATHNAME)?;
        roots.set(PATHNAME_SLOT, text_or_empty(rt, pathname)?);
        let hash = read(rt, this, &HASH)?;
        roots.set(HASH_SLOT, text_or_empty(rt, hash)?);
        // `host` as is, or `hostname` (bracketed when it holds a `:`) and `:port`.
        let (mut has_host, mut bracket, mut has_port) = (false, false, false);
        let host = read(rt, this, &HOST)?;
        if js_truthy(host) {
            roots.set(HOST_SLOT, text_or_empty(rt, host)?);
            has_host = true;
        } else {
            let hostname = read(rt, this, &HOSTNAME)?;
            if js_truthy(hostname) {
                let hostname = text_or_empty(rt, hostname)?;
                roots.set(HOST_SLOT, hostname);
                let text = Gc::<Str>::exact(hostname).expect("a string");
                let length = string::utf16_len(text);
                let ipv6 = string::utf16_unit_at(text, 0) == Some(u(b'['))
                    && string::utf16_unit_at(text, length.wrapping_sub(1)) == Some(u(b']'));
                let mut colon = false;
                each_unit(text, |unit| colon |= unit == u(b':'));
                bracket = colon && !ipv6;
                has_host = true;
                let port = read(rt, this, &PORT)?;
                if js_truthy(port) {
                    roots.set(PORT_SLOT, text_or_empty(rt, port)?);
                    has_port = true;
                }
            }
        }
        let query = read(rt, this, &QUERY)?;
        let mut query_text = None;
        if !query.is_none() && query.is_heap() && !query.is_str() && super::super::str_is(js_typeof(rt, query)?, "object") {
            let text = querystring(rt, &QS_STRINGIFY, query)?;
            let text = text_or_empty(rt, text)?;
            if Gc::<Str>::exact(text).is_some_and(|text| string::utf16_len(text) > 0) {
                query_text = Some(text);
            }
        }
        let search = read(rt, this, &SEARCH)?;
        if js_truthy(search) {
            roots.set(SEARCH_SLOT, text_or_empty(rt, search)?);
        } else if let Some(text) = query_text {
            roots.set(SEARCH_SLOT, text);
        }
        let from_query = !js_truthy(search) && query_text.is_some();
        let slashes = read(rt, this, &SLASHES)?;

        let text = |slot: usize| Gc::<Str>::exact(roots[slot]).expect("a string");
        let protocol = text(PROTOCOL_SLOT);
        let protocol_length = string::utf16_len(protocol);
        let colon = protocol_length > 0 && string::utf16_unit_at(protocol, protocol_length - 1) != Some(u(b':'));
        let pathname = text(PATHNAME_SLOT);
        let pathname_length = string::utf16_len(pathname);
        // `//` before the host, `/` before a pathname that lacks it.
        let (mut double_slash, mut leading_slash) = (false, false);
        let is_slashed = js_truthy(slashes) || {
            let mut units = Vec::with_capacity(protocol_length + 1);
            each_unit(protocol, |unit| units.push(unit));
            if colon {
                units.push(u(b':'));
            }
            slashed(&units)
        };
        if is_slashed {
            if js_truthy(slashes) || has_host {
                leading_slash = pathname_length > 0 && string::utf16_unit_at(pathname, 0) != Some(u(b'/'));
                double_slash = true;
            } else if protocol_length >= 4
                && (0..4).all(|i| string::utf16_unit_at(protocol, i) == Some(u16::from(b"file"[i])))
            {
                double_slash = true;
            }
        }
        // Without a host, `auth` is dropped, as Node's `host` stays empty then.
        let auth = if has_host { &auth[..] } else { &[][..] };
        let mut out = Vec::with_capacity(protocol_length + auth.len() + pathname_length + 48);
        each_unit(protocol, |unit| out.push(unit));
        if colon {
            out.push(u(b':'));
        }
        if double_slash {
            push_ascii(&mut out, "//");
        }
        if has_host {
            out.extend_from_slice(auth);
            if bracket {
                out.push(u(b'['));
            }
            each_unit(text(HOST_SLOT), |unit| out.push(unit));
            if bracket {
                out.push(u(b']'));
            }
            if has_port {
                out.push(u(b':'));
                each_unit(text(PORT_SLOT), |unit| out.push(unit));
            }
        }
        if leading_slash {
            out.push(u(b'/'));
        }
        each_unit(pathname, |unit| match unit {
            0x23 => push_ascii(&mut out, "%23"),
            0x3F => push_ascii(&mut out, "%3F"),
            _ => out.push(unit),
        });
        let search = text(SEARCH_SLOT);
        if from_query || string::utf16_unit_at(search, 0).is_some_and(|first| first != u(b'?')) {
            out.push(u(b'?'));
        }
        each_unit(search, |unit| {
            if unit == u(b'#') {
                push_ascii(&mut out, "%23");
            } else {
                out.push(unit);
            }
        });
        let hash = text(HASH_SLOT);
        if string::utf16_unit_at(hash, 0).is_some_and(|first| first != u(b'#')) {
            out.push(u(b'#'));
        }
        each_unit(hash, |unit| out.push(unit));
        from_utf16(rt, &out)
    })
}

/// `value || ''` as a string (`ToString` of a truthy value).
fn text_or_empty(rt: &mut Rt, value: Value) -> PyResult<Value> {
    if !js_truthy(value) {
        return Ok(rt.shared().consts.empty_str);
    }
    if value.is_str() { Ok(value) } else { js_to_string(rt, value) }
}

/// Calls `f` with each UTF-16 code unit of `text`.
fn each_unit(text: Gc<Str>, mut f: impl FnMut(u16)) {
    if let Some(bytes) = string::narrow_units(&text) {
        bytes.iter().for_each(|&byte| f(u16::from(byte)));
    } else if let Some(units) = string::ucs2_units(&text) {
        units.iter().for_each(|&unit| f(unit));
    } else {
        utf16_units(text).into_iter().for_each(f);
    }
}

/// `slashedProtocol.has(value)`: `value` is the string of a protocol with `//` and a host.
fn is_slashed(value: Value) -> bool {
    Gc::<Str>::exact(value).is_some_and(|text| slashed(&utf16_units(text)))
}

/// `Object.assign(target, source)`: `source`'s own enumerable properties, symbols
/// included, set on `target`; nothing for `null` or `undefined`.
fn assign(rt: &mut Rt, target: Value, source: Value) -> PyResult<()> {
    crate::js_runtime::copy_enumerable(rt, source, |rt, key, property| {
        let value = property.read(rt, source)?;
        set(rt, target, key, value)
    })
}

/// `this[key] = from[key]`.
fn copy(rt: &mut Rt, this: Value, from: Value, key: &'static Key) -> PyResult<()> {
    let value = read(rt, from, key)?;
    put(rt, this, key, value)
}

/// `value` split at `separator`, as `String.prototype.split` splits.
fn split(value: &[u16], separator: u16) -> Vec<Vec<u16>> {
    value.split(|&unit| unit == separator).map(<[u16]>::to_vec).collect()
}

/// `parts.join('/')`.
fn join(parts: &[Vec<u16>]) -> Vec<u16> {
    parts.join(&u(b'/'))
}

/// The value is `null` or `undefined`.
const fn is_nullish(value: Value) -> bool {
    value.is_none() || value.is_undefined()
}

/// `result.href = result.format()`; `result`.
fn finish(rt: &mut Rt, result: Value) -> PyResult<Value> {
    let href = invoke(rt, result, &FORMAT, &[], &METHODS[FORMAT_METHOD], format)?;
    put(rt, result, &HREF, href)?;
    Ok(result)
}

/// `result.path = (result.pathname || '') + (result.search || '')`.
fn put_path(rt: &mut Rt, result: Value) -> PyResult<()> {
    let pathname = read(rt, result, &PATHNAME)?;
    let mut path = or_empty(rt, pathname)?;
    let search = read(rt, result, &SEARCH)?;
    path.extend(or_empty(rt, search)?);
    put_units(rt, result, &PATH, &path)
}

/// Splits `host` into `auth@host` when it holds an `@` past its start: `result.auth`
/// takes the part before the first `@`, `result.host` and `hostname` the part after it.
fn split_auth_in_host(rt: &mut Rt, result: Value, host: &[u16]) -> PyResult<()> {
    let Some(at) = host.iter().position(|&unit| unit == u(b'@')).filter(|&at| at > 0) else {
        return Ok(());
    };
    let rest = &host[at + 1..];
    let end = rest.iter().position(|&unit| unit == u(b'@')).unwrap_or(rest.len());
    put_units(rt, result, &AUTH, &host[..at])?;
    put_units(rt, result, &HOST, &rest[..end])?;
    put_units(rt, result, &HOSTNAME, &rest[..end])
}

/// `Url.prototype.resolveObject(relative)`: a new `Url` for `relative` (a string, parsed
/// with `slashesDenoteHost`, or a `Url`-shaped object) taken against `this`, whose own
/// enumerable properties it starts from (`Object.assign`).
fn resolve_object(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let (this, relative) = (arg(args, 0), arg(args, 1));
    let ctor = url_class(rt)?;
    abi::rooted(rt, 3, |rt, roots| {
        roots.set(0, ctor);
        if relative.is_str() {
            let rel = construct(rt, roots[0], &[])?;
            roots.set(1, rel);
            invoke(rt, rel, &PARSE, &[relative, Value::FALSE, Value::TRUE], &METHODS[PARSE_METHOD], parse)?;
        } else {
            roots.set(1, relative);
        }
        let result = construct(rt, roots[0], &[])?;
        roots.set(2, result);
        assign(rt, result, this)?;
        resolve_into(rt, result, roots[1])
    })
}

/// The body of `resolveObject` once `result` holds `this`'s properties: Node's algorithm
/// step for step, `rel` being the parsed relative URL.
fn resolve_into(rt: &mut Rt, result: Value, rel: Value) -> PyResult<Value> {
    let empty = Vec::new();
    // The hash always comes from the relative URL, even when it is empty.
    copy(rt, result, rel, &HASH)?;
    let href = read(rt, rel, &HREF)?;
    if super::super::str_is(href, "") {
        return finish(rt, result);
    }

    let rel_slashes = read(rt, rel, &SLASHES)?;
    let rel_protocol = read(rt, rel, &PROTOCOL)?;
    // `//foo/bar` keeps only the protocol.
    if js_truthy(rel_slashes) && !js_truthy(rel_protocol) {
        let keys = own_keys(rt, rel)?;
        abi::rooted(rt, 1, |rt, roots| {
            roots.set(0, keys.value(rt));
            let protocol = PROTOCOL.get(rt)?;
            for index in 0..objects::list::len(keys) {
                let key = objects::list::item_at(keys, index).expect("a key");
                if js_strict_eq(key, protocol) {
                    continue;
                }
                let value = get(rt, rel, key)?;
                set(rt, result, key, value)?;
            }
            Ok(())
        })?;
        if is_slashed(read(rt, result, &PROTOCOL)?) {
            let hostname = read(rt, result, &HOSTNAME)?;
            let pathname = read(rt, result, &PATHNAME)?;
            if js_truthy(hostname) && !js_truthy(pathname) {
                put_units(rt, result, &PATHNAME, &[u(b'/')])?;
                put_units(rt, result, &PATH, &[u(b'/')])?;
            }
        }
        return finish(rt, result);
    }

    let result_protocol = read(rt, result, &PROTOCOL)?;
    if js_truthy(rel_protocol) && !js_strict_eq(rel_protocol, result_protocol) {
        if !is_slashed(rel_protocol) {
            assign(rt, result, rel)?;
            return finish(rt, result);
        }
        put(rt, result, &PROTOCOL, rel_protocol)?;
        let rel_host = read(rt, rel, &HOST)?;
        let protocol = units_of(rt, rel_protocol)?;
        let is_file = is(&protocol, "file") || is(&protocol, "file:");
        if !js_truthy(rel_host) && !is_file && !hostless(&protocol) {
            let pathname = read(rt, rel, &PATHNAME)?;
            let mut rel_path = split(&or_empty(rt, pathname)?, u(b'/'));
            // `while (relPath.length && !(rel.host = relPath.shift()));`
            while !rel_path.is_empty() {
                let host = rel_path.remove(0);
                put_units(rt, rel, &HOST, &host)?;
                if !host.is_empty() {
                    break;
                }
            }
            if !js_truthy(read(rt, rel, &HOST)?) {
                put_units(rt, rel, &HOST, &empty)?;
            }
            if !js_truthy(read(rt, rel, &HOSTNAME)?) {
                put_units(rt, rel, &HOSTNAME, &empty)?;
            }
            if rel_path.first().is_none_or(|first| !first.is_empty()) {
                rel_path.insert(0, Vec::new());
            }
            if rel_path.len() < 2 {
                rel_path.insert(0, Vec::new());
            }
            put_units(rt, result, &PATHNAME, &join(&rel_path))?;
        } else {
            copy(rt, result, rel, &PATHNAME)?;
        }
        copy(rt, result, rel, &SEARCH)?;
        copy(rt, result, rel, &QUERY)?;
        let rel_host = read(rt, rel, &HOST)?;
        if js_truthy(rel_host) {
            put(rt, result, &HOST, rel_host)?;
        } else {
            put_units(rt, result, &HOST, &empty)?;
        }
        copy(rt, result, rel, &AUTH)?;
        let hostname = read(rt, rel, &HOSTNAME)?;
        let hostname = if js_truthy(hostname) { hostname } else { read(rt, rel, &HOST)? };
        put(rt, result, &HOSTNAME, hostname)?;
        copy(rt, result, rel, &PORT)?;
        let pathname = read(rt, result, &PATHNAME)?;
        let search = read(rt, result, &SEARCH)?;
        if js_truthy(pathname) || js_truthy(search) {
            put_path(rt, result)?;
        }
        if !js_truthy(read(rt, result, &SLASHES)?) {
            copy(rt, result, rel, &SLASHES)?;
        }
        return finish(rt, result);
    }

    let result_pathname = read(rt, result, &PATHNAME)?;
    let src_text = if js_truthy(result_pathname) { Some(units_of(rt, result_pathname)?) } else { None };
    let rel_pathname = read(rt, rel, &PATHNAME)?;
    let rel_text = if js_truthy(rel_pathname) { Some(units_of(rt, rel_pathname)?) } else { None };
    let is_source_abs = src_text.as_ref().is_some_and(|text| text.first() == Some(&u(b'/')));
    let is_rel_abs = js_truthy(read(rt, rel, &HOST)?) || rel_text.as_ref().is_some_and(|text| text.first() == Some(&u(b'/')));
    let mut must_end_abs = is_rel_abs || is_source_abs || (js_truthy(read(rt, result, &HOST)?) && rel_text.is_some());
    let remove_all_dots = must_end_abs;
    let mut src_path = src_text.map_or_else(Vec::new, |text| split(&text, u(b'/')));
    let mut rel_path = rel_text.map_or_else(Vec::new, |text| split(&text, u(b'/')));
    let no_leading_slashes = js_truthy(result_protocol) && !is_slashed(result_protocol);

    // Relative links in a non-slashed URL may climb into the host.
    if no_leading_slashes {
        put_units(rt, result, &HOSTNAME, &empty)?;
        put(rt, result, &PORT, Value::NONE)?;
        let host = read(rt, result, &HOST)?;
        if js_truthy(host) {
            let host = units_of(rt, host)?;
            if src_path.first().is_some_and(Vec::is_empty) {
                src_path[0] = host;
            } else {
                src_path.insert(0, host);
            }
        }
        put_units(rt, result, &HOST, &empty)?;
        if js_truthy(rel_protocol) {
            put(rt, rel, &HOSTNAME, Value::NONE)?;
            put(rt, rel, &PORT, Value::NONE)?;
            put(rt, result, &AUTH, Value::NONE)?;
            let host = read(rt, rel, &HOST)?;
            if js_truthy(host) {
                let host = units_of(rt, host)?;
                if rel_path.first().is_some_and(Vec::is_empty) {
                    rel_path[0] = host;
                } else {
                    rel_path.insert(0, host);
                }
            }
            put(rt, rel, &HOST, Value::NONE)?;
        }
        must_end_abs = must_end_abs && (rel_path.first().is_some_and(Vec::is_empty) || src_path.first().is_some_and(Vec::is_empty));
    }

    if is_rel_abs {
        let rel_host = read(rt, rel, &HOST)?;
        if js_truthy(rel_host) || super::super::str_is(rel_host, "") {
            let host = read(rt, result, &HOST)?;
            if !js_strict_eq(host, rel_host) {
                put(rt, result, &AUTH, Value::NONE)?;
            }
            put(rt, result, &HOST, rel_host)?;
            copy(rt, result, rel, &PORT)?;
        }
        let rel_hostname = read(rt, rel, &HOSTNAME)?;
        if js_truthy(rel_hostname) || super::super::str_is(rel_hostname, "") {
            let hostname = read(rt, result, &HOSTNAME)?;
            if !js_strict_eq(hostname, rel_hostname) {
                put(rt, result, &AUTH, Value::NONE)?;
            }
            put(rt, result, &HOSTNAME, rel_hostname)?;
        }
        copy(rt, result, rel, &SEARCH)?;
        copy(rt, result, rel, &QUERY)?;
        src_path = rel_path;
    } else if !rel_path.is_empty() {
        src_path.pop();
        src_path.extend(rel_path);
        copy(rt, result, rel, &SEARCH)?;
        copy(rt, result, rel, &QUERY)?;
    } else if !is_nullish(read(rt, rel, &SEARCH)?) {
        if no_leading_slashes {
            if src_path.is_empty() {
                put(rt, result, &HOST, Value::UNDEFINED)?;
                put(rt, result, &HOSTNAME, Value::UNDEFINED)?;
            } else {
                let host = src_path.remove(0);
                put_units(rt, result, &HOST, &host)?;
                put_units(rt, result, &HOSTNAME, &host)?;
                split_auth_in_host(rt, result, &host)?;
            }
        }
        copy(rt, result, rel, &SEARCH)?;
        copy(rt, result, rel, &QUERY)?;
        let pathname = read(rt, result, &PATHNAME)?;
        let search = read(rt, result, &SEARCH)?;
        if !pathname.is_none() || !search.is_none() {
            put_path(rt, result)?;
        }
        return finish(rt, result);
    }

    if src_path.is_empty() {
        put(rt, result, &PATHNAME, Value::NONE)?;
        let search = read(rt, result, &SEARCH)?;
        if js_truthy(search) {
            let mut path = vec![u(b'/')];
            path.extend(units_of(rt, search)?);
            put_units(rt, result, &PATH, &path)?;
        } else {
            put(rt, result, &PATH, Value::NONE)?;
        }
        return finish(rt, result);
    }

    // A path ending in `.` or `..` gets a trailing slash; anything else non-slashy does not.
    let last = src_path.last().expect("a segment");
    let dots = is(last, ".") || is(last, "..");
    let has_trailing_slash = last.is_empty()
        || (dots && (js_truthy(read(rt, result, &HOST)?) || js_truthy(read(rt, rel, &HOST)?) || src_path.len() > 1));

    let mut up = 0usize;
    let mut i = src_path.len();
    while i > 0 {
        i -= 1;
        if src_path[i] == [u(b'.')] {
            src_path.remove(i);
        } else if src_path[i] == [u(b'.'), u(b'.')] {
            src_path.remove(i);
            up += 1;
        } else if up > 0 {
            src_path.remove(i);
            up -= 1;
        }
    }

    if !must_end_abs && !remove_all_dots && up > 0 {
        let mut climbed = vec![utf16(".."); up];
        climbed.append(&mut src_path);
        src_path = climbed;
    }

    // `srcPath[0] !== '' && (!srcPath[0] || srcPath[0].charAt(0) !== '/')`.
    if must_end_abs && src_path.first().is_none_or(|first| !first.is_empty() && first[0] != u(b'/')) {
        src_path.insert(0, Vec::new());
    }

    // `!srcPath.join('/').endsWith('/')`.
    let ends_with_slash = match src_path.last() {
        None => false,
        Some(last) if last.is_empty() => src_path.len() > 1,
        Some(last) => last.last() == Some(&u(b'/')),
    };
    if has_trailing_slash && !ends_with_slash {
        src_path.push(Vec::new());
    }

    let is_absolute = src_path.first().is_some_and(|first| first.is_empty() || first[0] == u(b'/'));

    if no_leading_slashes {
        let host = if is_absolute || src_path.is_empty() { Vec::new() } else { src_path.remove(0) };
        put_units(rt, result, &HOST, &host)?;
        put_units(rt, result, &HOSTNAME, &host)?;
        split_auth_in_host(rt, result, &host)?;
    }

    must_end_abs = must_end_abs || (js_truthy(read(rt, result, &HOST)?) && !src_path.is_empty());

    if must_end_abs && !is_absolute {
        src_path.insert(0, Vec::new());
    }

    if src_path.is_empty() {
        put(rt, result, &PATHNAME, Value::NONE)?;
        put(rt, result, &PATH, Value::NONE)?;
    } else {
        put_units(rt, result, &PATHNAME, &join(&src_path))?;
    }

    let pathname = read(rt, result, &PATHNAME)?;
    let search = read(rt, result, &SEARCH)?;
    if !pathname.is_none() || !search.is_none() {
        put_path(rt, result)?;
    }
    let auth = read(rt, rel, &AUTH)?;
    let auth = if js_truthy(auth) { auth } else { read(rt, result, &AUTH)? };
    put(rt, result, &AUTH, auth)?;
    if !js_truthy(read(rt, result, &SLASHES)?) {
        copy(rt, result, rel, &SLASHES)?;
    }
    finish(rt, result)
}
