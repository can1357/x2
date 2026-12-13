//! `internal:node/path`: `node:path`'s functions and the working directory of
//! `process.cwd()`, in Rust. The module exports `posix` and `win32` tables of the
//! functions, `cwd` and `isWindows`; `node:path` arranges them into Node's objects.
//!
//! Each function is Node v26's `lib/path.js` algorithm over UTF-16 code units. A POSIX
//! function scans a Latin-1 string in place (each of its units is one UTF-16 unit) and any
//! other string as its UTF-16 units, and a result equal to an argument is that argument.
//! The win32 functions are in [`super::path_win32`]. `format` and `matchesGlob` are shared:
//! `matchesGlob` runs `internal:fs/glob`, loaded on its first call as Node loads it.
//!
//! [`cwd`] caches the process working directory per interpreter until x2 changes it
//! ([`crate::os_state::process_cwd_changes`]), as Node caches it until `process.chdir`.

use std::borrow::Cow;

use abi::Value;
use objects::string::{self, Str};
use objects::list::List;
use objects::{Gc, MethodDef, NativeFn, PyResult, Raised, Rt};

use super::path_win32 as win32;
use super::{
    Key, call_export, call_method, export_functions, export_of, get, literal, new_object, node_error, str_is,
    throw, validate,
};
use crate::js_runtime::ops_helpers::{js_strict_eq, js_to_string, js_truthy, js_typeof};
use crate::js_runtime::path_normalize::normalize_into;
use crate::js_runtime::units::Unit;
use crate::js_runtime::{arg, from_utf16, int_value, new_str, state_rt, utf16_units, vm_of};
use crate::registry::StateKey;
use crate::state::VmThread;

const SLASH: u32 = b'/' as u32;
const DOT: u32 = b'.' as u32;

const fn function(name: &'static str, length: u16, f: fn(&mut Rt, Value, &[Value]) -> PyResult<Value>) -> MethodDef {
    MethodDef::method(name, NativeFn::Positional { min: 0, max: NativeFn::VARARGS, f }).with_js_length(length)
}

/// `path.posix`'s functions, in Node's key order.
static POSIX: &[MethodDef] = &[
    function("resolve", 0, resolve),
    function("normalize", 1, normalize),
    function("isAbsolute", 1, is_absolute),
    function("join", 0, join),
    function("relative", 2, relative),
    function("toNamespacedPath", 1, to_namespaced_path),
    function("dirname", 1, dirname),
    function("basename", 2, basename),
    function("extname", 1, extname),
    function("bound _format", 1, format_posix),
    function("parse", 1, parse),
    function("matchesGlob", 2, matches_glob),
];

/// `path.win32`'s functions, in Node's key order.
static WIN32: &[MethodDef] = &[
    function("resolve", 0, win32::resolve),
    function("normalize", 1, win32::normalize),
    function("isAbsolute", 1, win32::is_absolute),
    function("join", 0, win32::join),
    function("relative", 2, win32::relative),
    function("toNamespacedPath", 1, win32::to_namespaced_path),
    function("dirname", 1, win32::dirname),
    function("basename", 2, win32::basename),
    function("extname", 1, win32::extname),
    function("bound _format", 1, format_win32),
    function("parse", 1, win32::parse),
    function("matchesGlob", 2, win32::matches_glob),
];

static MODULE: &[MethodDef] = &[function("cwd", 0, cwd)];

/// Fills `internal:node/path`: `cwd`, `isWindows`, and the `posix` and `win32` tables
/// (`format` under the name `bound _format`, as Node's bound function is named).
///
/// # Errors
/// Allocation failures.
pub(super) fn export(vm: &mut VmThread, module: Value) -> PyResult<()> {
    let rt = &mut vm.rt;
    export_functions(rt, module, MODULE)?;
    for (name, defs) in [("posix", POSIX), ("win32", WIN32)] {
        abi::rooted(rt, 1, |rt, roots| {
            let table = new_object(rt)?;
            roots.set(0, table);
            export_functions(rt, table, defs)?;
            let table = roots[0];
            super::export(rt, module, name, table)
        })?;
    }
    super::export(rt, module, "isWindows", Value::from_bool(cfg!(windows)))
}

/// Throws Node's `ERR_INVALID_ARG_TYPE`: the argument `name` must be a string.
#[cold]
pub(super) fn not_a_string(rt: &mut Rt, name: &str, value: Value) -> Raised {
    let made = (|| {
        let name = new_str(rt, name)?;
        let expected = new_str(rt, "string")?;
        node_error(rt, "invalidArgType", &[name, expected, value])
    })();
    match made {
        Ok(error) => throw(rt, error),
        Err(raised) => raised,
    }
}

/// `validateString(value, name)`.
#[inline]
pub(super) fn string_arg(rt: &mut Rt, value: Value, name: &str) -> PyResult<Gc<Str>> {
    Gc::<Str>::exact(value).ok_or_else(|| not_a_string(rt, name, value))
}

/// The UTF-16 code units of `text`: borrowed Latin-1, or converted.
enum Units<'a> {
    Narrow(&'a [u8]),
    Wide(Vec<u16>),
}

fn units(text: &Gc<Str>) -> Units<'_> {
    match string::narrow_units(text) {
        Some(bytes) => Units::Narrow(bytes),
        None => Units::Wide(utf16_units(*text)),
    }
}

/// Runs `$body` with `$units` bound to the code units of `$text`.
macro_rules! with_units {
    ($text:expr, |$units:ident| $body:expr) => {
        match units(&$text) {
            Units::Narrow($units) => $body,
            Units::Wide(wide) => {
                let $units: &[u16] = &wide;
                $body
            }
        }
    };
}

/// The code units of several strings in one width: Latin-1 when all are, else UTF-16.
fn all_units<'a, U: Unit + 'a>(texts: &'a [Gc<Str>], convert: impl Fn(&'a Gc<Str>) -> Cow<'a, [U]>) -> Vec<Cow<'a, [U]>> {
    texts.iter().map(convert).collect()
}

fn narrow<'a>(text: &'a Gc<Str>) -> Cow<'a, [u8]> {
    Cow::Borrowed(string::narrow_units(text).expect("a Latin-1 string"))
}

fn wide(text: &Gc<Str>) -> Cow<'_, [u16]> {
    Cow::Owned(utf16_units(*text))
}

/// The string `units[start..end]`, which is `text` itself when it spans all of it.
fn slice<U: Unit>(rt: &mut Rt, text: Gc<Str>, units: &[U], start: usize, end: usize) -> PyResult<Value> {
    if start == 0 && end == units.len() {
        return Ok(text.value(rt));
    }
    U::text(rt, &units[start..end], false)
}

pub(super) fn ascii(rt: &mut Rt, text: &'static str) -> PyResult<Value> {
    new_str(rt, text)
}

/// `units.slice(start, end)` as JavaScript computes it: a negative bound counts from the
/// end, bounds are clamped to the length, and an end before the start gives nothing.
pub(super) fn js_slice<T>(units: &[T], start: isize, end: isize) -> &[T] {
    let len = units.len() as isize;
    let clamp = |at: isize| if at < 0 { (len + at).max(0) } else { at.min(len) } as usize;
    let (start, end) = (clamp(start), clamp(end));
    if end <= start { &[] } else { &units[start..end] }
}

/// `process.cwd()` as UTF-16 units.
pub(super) fn cwd_string(rt: &mut Rt) -> PyResult<Vec<u16>> {
    let cwd = process_cwd(rt)?;
    Ok(utf16_units(Gc::<Str>::exact(cwd).expect("cwd is a string")))
}

static PARSED_UNITS: StateKey = StateKey::new("js.node.path.parsed.win32");

/// `{ root, dir, base, ext, name }` of UTF-16 parts.
pub(super) fn parse_object(rt: &mut Rt, parts: [&[u16]; 5]) -> PyResult<Value> {
    abi::rooted(rt, 5, |rt, roots| {
        for (index, part) in parts.iter().enumerate() {
            let value = from_utf16(rt, part)?;
            roots.set(index, value);
        }
        let values: [Value; 5] = core::array::from_fn(|index| roots[index]);
        literal(rt, &PARSED_UNITS, ["root", "dir", "base", "ext", "name"], values)
    })
}

/// `path.posix.toNamespacedPath(path)`: `path` itself.
fn to_namespaced_path(_: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    Ok(arg(args, 0))
}

/// `path.posix.matchesGlob(path, pattern)`.
fn matches_glob(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    matches_glob_with(rt, args, false)
}

/// `matchGlobPattern(path, pattern, windows)` of `internal:fs/glob`.
pub(super) fn matches_glob_with(rt: &mut Rt, args: &[Value], windows: bool) -> PyResult<Value> {
    call_export(rt, "internal:fs/glob", "matchGlobPattern", &[arg(args, 0), arg(args, 1), Value::from_bool(windows)])
}

fn format_posix(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    format(rt, arg(args, 0), "/")
}

fn format_win32(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    format(rt, arg(args, 0), "\\")
}

static DIR: Key = Key::name("dir");
static ROOT: Key = Key::name("root");
static BASE: Key = Key::name("base");
static NAME: Key = Key::name("name");
static EXT: Key = Key::name("ext");
static FIRST: Key = Key::name("0");

/// `ToString(value)` as a string.
fn string_of(rt: &mut Rt, value: Value) -> PyResult<Gc<Str>> {
    let value = if value.is_str() { value } else { js_to_string(rt, value)? };
    Ok(Gc::<Str>::exact(value).expect("ToString makes a string"))
}

/// Node's `_format(sep, pathObject)`: the properties are read, and converted with
/// `ToString`, in the order Node's template literals read them.
fn format(rt: &mut Rt, object: Value, sep: &'static str) -> PyResult<Value> {
    let kind = js_typeof(rt, object)?;
    if object.is_none() || !str_is(kind, "object") || Gc::<List>::downcast(object).is_some() {
        let label = new_str(rt, "pathObject")?;
        validate(rt, "validateObject", &[object, label])?;
    }
    abi::rooted(rt, 4, |rt, roots| {
        let key = DIR.get(rt)?;
        let mut dir = get(rt, object, key)?;
        if !js_truthy(dir) {
            let key = ROOT.get(rt)?;
            dir = get(rt, object, key)?;
        }
        roots.set(0, dir);
        let key = BASE.get(rt)?;
        let mut base = get(rt, object, key)?;
        if !js_truthy(base) {
            let key = NAME.get(rt)?;
            let name = get(rt, object, key)?;
            let name = if js_truthy(name) { string_of(rt, name)?.value(rt) } else { rt.shared().consts.empty_str };
            roots.set(1, name);
            let key = EXT.get(rt)?;
            let ext = get(rt, object, key)?;
            roots.set(2, ext);
            let ext = if js_truthy(ext) {
                let dotted = if ext.is_str() {
                    Gc::<Str>::exact(ext).is_some_and(|text| string::code_points(text).next() == Some(DOT))
                } else {
                    let key = FIRST.get(rt)?;
                    let first = get(rt, roots[2], key)?;
                    str_is(first, ".")
                };
                let text = string_of(rt, roots[2])?.value(rt);
                roots.set(2, text);
                if dotted {
                    text
                } else {
                    let dot = new_str(rt, ".")?;
                    concat(rt, dot, roots[2])?
                }
            } else {
                rt.shared().consts.empty_str
            };
            roots.set(2, ext);
            base = concat(rt, roots[1], roots[2])?;
        }
        roots.set(1, base);
        if !js_truthy(roots[0]) {
            return Ok(roots[1]);
        }
        let key = ROOT.get(rt)?;
        let root = get(rt, object, key)?;
        let same = js_strict_eq(roots[0], root);
        let dir = string_of(rt, roots[0])?.value(rt);
        roots.set(0, dir);
        let base = string_of(rt, roots[1])?.value(rt);
        roots.set(1, base);
        if same {
            return concat(rt, roots[0], roots[1]);
        }
        let separator = new_str(rt, sep)?;
        let head = concat(rt, roots[0], separator)?;
        roots.set(3, head);
        concat(rt, roots[3], roots[1])
    })
}

/// Two strings joined.
fn concat(rt: &mut Rt, left: Value, right: Value) -> PyResult<Value> {
    let (left, right) = (Gc::<Str>::exact(left).expect("a string"), Gc::<Str>::exact(right).expect("a string"));
    string::concat(rt, left, right)
}

/// The working directory as `posix.resolve` sees it.
fn cwd_units(rt: &mut Rt) -> PyResult<Vec<u16>> {
    let cwd = process_cwd(rt)?;
    let units = utf16_units(Gc::<Str>::exact(cwd).expect("cwd is a string"));
    if cfg!(windows) {
        // Node's `posixCwd`: backslashes become slashes and the drive is dropped.
        let units: Vec<u16> = units.into_iter().map(|unit| if unit == u16::from(b'\\') { u16::from(b'/') } else { unit }).collect();
        let start = units.iter().position(|&unit| unit == u16::from(b'/')).unwrap_or(units.len());
        return Ok(units[start..].to_vec());
    }
    Ok(units)
}

static CWD_METHOD: Key = Key::name("cwd");

/// `process.cwd()`, called through the process object as Node's `path` calls it, so a
/// replaced `process.cwd` is honoured; the result as a string.
fn process_cwd(rt: &mut Rt) -> PyResult<Value> {
    let process = export_of(vm_of(rt), "node:process", "default")?;
    let method = CWD_METHOD.get(rt)?;
    let cwd = call_method(rt, process, method, &[])?;
    if cwd.is_str() { Ok(cwd) } else { js_to_string(rt, cwd) }
}

/// `path.resolve(...paths)`.
fn resolve(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    if args.is_empty() || (args.len() == 1 && (super::str_is(args[0], "") || super::str_is(args[0], "."))) {
        let cwd = process_cwd(rt)?;
        if Gc::<Str>::exact(cwd).is_some_and(|text| string::code_points(text).next() == Some(SLASH)) {
            return Ok(cwd);
        }
    }
    // Node validates from the last argument down to the first absolute one, and ignores
    // the arguments before it.
    let mut start = 0;
    for index in (0..args.len()).rev() {
        let Some(text) = Gc::<Str>::exact(args[index]) else {
            return Err(not_a_string(rt, &format!("paths[{index}]"), args[index]));
        };
        if string::code_points(text).next() == Some(SLASH) {
            start = index;
            break;
        }
    }
    let texts: Vec<Gc<Str>> = args[start..].iter().map(|&value| Gc::<Str>::exact(value).expect("validated")).collect();
    let absolute = texts.first().is_some_and(|text| string::code_points(*text).next() == Some(SLASH));
    if texts.iter().all(|text| string::narrow_units(text).is_some()) {
        resolve_units(rt, &all_units(&texts, narrow), absolute)
    } else {
        resolve_units(rt, &all_units(&texts, wide), absolute)
    }
}

fn resolve_units<U: Unit>(rt: &mut Rt, parts: &[Cow<'_, [U]>], absolute: bool) -> PyResult<Value> {
    let mut joined: Vec<U> = Vec::new();
    let mut resolved_absolute = absolute;
    if !absolute {
        let cwd = cwd_units(rt)?;
        resolved_absolute = cwd.first() == Some(&u16::from(b'/'));
        let narrowed: Option<Vec<U>> = cwd.iter().map(|&unit| u8::try_from(unit).ok().map(U::ascii)).collect();
        match narrowed {
            Some(cwd) => joined.extend(cwd),
            None => {
                // A directory beyond Latin-1 with Latin-1 arguments: join in UTF-16.
                let mut wide = cwd;
                for part in parts.iter().filter(|part| !part.is_empty()) {
                    wide.push(u16::from(b'/'));
                    wide.extend(part.iter().map(|unit| unit.cp() as u16));
                }
                return finish_resolve(rt, &wide, resolved_absolute);
            }
        }
    }
    for part in parts.iter().filter(|part| !part.is_empty()) {
        if !joined.is_empty() {
            joined.push(U::ascii(b'/'));
        }
        joined.extend_from_slice(part);
    }
    finish_resolve(rt, &joined, resolved_absolute)
}

fn finish_resolve<U: Unit>(rt: &mut Rt, joined: &[U], absolute: bool) -> PyResult<Value> {
    let mut normalized = normalize_into(joined, !absolute, false);
    if absolute {
        normalized.insert(0, U::ascii(b'/'));
    } else if normalized.is_empty() {
        return ascii(rt, ".");
    }
    U::text(rt, &normalized, false)
}

/// `path.normalize(path)`.
fn normalize(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let text = string_arg(rt, arg(args, 0), "path")?;
    with_units!(text, |units| normalize_units(rt, Some(text), units))
}

/// Node's `posix.normalize` of `path`; `text`, when given, is `path`'s string, returned
/// when nothing changes.
fn normalize_units<U: Unit>(rt: &mut Rt, text: Option<Gc<Str>>, path: &[U]) -> PyResult<Value> {
    let Some(first) = path.first() else { return ascii(rt, ".") };
    let absolute = first.cp() == SLASH;
    let trailing = path.last().is_some_and(|unit| unit.cp() == SLASH);
    let mut normalized = normalize_into(path, !absolute, false);
    if normalized.is_empty() {
        return ascii(rt, if absolute { "/" } else if trailing { "./" } else { "." });
    }
    if trailing {
        normalized.push(U::ascii(b'/'));
    }
    if absolute {
        normalized.insert(0, U::ascii(b'/'));
    }
    if let Some(text) = text
        && normalized.len() == path.len()
        && normalized.iter().zip(path).all(|(a, b)| a.cp() == b.cp())
    {
        return Ok(text.value(rt));
    }
    U::text(rt, &normalized, false)
}

/// `path.isAbsolute(path)`.
fn is_absolute(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let text = string_arg(rt, arg(args, 0), "path")?;
    Ok(Value::from_bool(string::code_points(text).next() == Some(SLASH)))
}

/// `path.join(...paths)`.
fn join(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let mut texts = Vec::with_capacity(args.len());
    for &value in args {
        let text = string_arg(rt, value, "path")?;
        if string::len(text) > 0 {
            texts.push(text);
        }
    }
    match texts.as_slice() {
        [] => ascii(rt, "."),
        [only] => {
            let only = *only;
            with_units!(only, |units| normalize_units(rt, Some(only), units))
        }
        _ if texts.iter().all(|text| string::narrow_units(text).is_some()) => join_units(rt, &all_units(&texts, narrow)),
        _ => join_units(rt, &all_units(&texts, wide)),
    }
}

fn join_units<U: Unit>(rt: &mut Rt, parts: &[Cow<'_, [U]>]) -> PyResult<Value> {
    let mut joined: Vec<U> = Vec::with_capacity(parts.iter().map(|part| part.len() + 1).sum());
    for (index, part) in parts.iter().enumerate() {
        if index > 0 {
            joined.push(U::ascii(b'/'));
        }
        joined.extend_from_slice(part);
    }
    normalize_units(rt, None, &joined)
}

/// `path.relative(from, to)`.
fn relative(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let from = string_arg(rt, arg(args, 0), "from")?;
    let to = string_arg(rt, arg(args, 1), "to")?;
    if string::eq(from, to) {
        return ascii(rt, "");
    }
    let from = from.value(rt);
    let from = resolve(rt, Value::UNDEFINED, &[from])?;
    abi::rooted(rt, 2, |rt, roots| {
        roots.set(0, from);
        let to = to.value(rt);
        let to = resolve(rt, Value::UNDEFINED, &[to])?;
        roots.set(1, to);
        let from = Gc::<Str>::exact(roots[0]).expect("resolve makes a string");
        let to = Gc::<Str>::exact(roots[1]).expect("resolve makes a string");
        if string::eq(from, to) {
            return ascii(rt, "");
        }
        match (string::narrow_units(&from), string::narrow_units(&to)) {
            (Some(from), Some(to)) => relative_units(rt, from, to),
            _ => relative_units(rt, &utf16_units(from), &utf16_units(to)),
        }
    })
}

fn relative_units<U: Unit>(rt: &mut Rt, from: &[U], to: &[U]) -> PyResult<Value> {
    let (from_start, to_start) = (1usize, 1usize);
    let from_end = from.len();
    let from_len = from_end - from_start;
    let to_len = to.len() - to_start;
    let length = from_len.min(to_len);
    let mut last_common_sep: isize = -1;
    let mut i = 0;
    while i < length {
        let code = from[from_start + i].cp();
        if code != to[to_start + i].cp() {
            break;
        }
        if code == SLASH {
            last_common_sep = i as isize;
        }
        i += 1;
    }
    if i == length {
        if to_len > length {
            if to[to_start + i].cp() == SLASH {
                return U::text(rt, &to[to_start + i + 1..], false);
            }
            if i == 0 {
                return U::text(rt, &to[to_start + i..], false);
            }
        } else if from_len > length {
            if from[from_start + i].cp() == SLASH {
                last_common_sep = i as isize;
            } else if i == 0 {
                last_common_sep = 0;
            }
        }
    }
    let mut out: Vec<U> = Vec::new();
    let begin = (from_start as isize + last_common_sep + 1) as usize;
    for index in begin..=from_end {
        if index == from_end || from[index].cp() == SLASH {
            if !out.is_empty() {
                out.push(U::ascii(b'/'));
            }
            out.extend([U::ascii(b'.'), U::ascii(b'.')]);
        }
    }
    out.extend_from_slice(&to[(to_start as isize + last_common_sep) as usize..]);
    U::text(rt, &out, false)
}

/// `path.dirname(path)`.
fn dirname(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let text = string_arg(rt, arg(args, 0), "path")?;
    with_units!(text, |units| dirname_units(rt, text, units))
}

fn dirname_units<U: Unit>(rt: &mut Rt, text: Gc<Str>, path: &[U]) -> PyResult<Value> {
    let Some(first) = path.first() else { return ascii(rt, ".") };
    let has_root = first.cp() == SLASH;
    let mut end = None;
    let mut matched_slash = true;
    for i in (1..path.len()).rev() {
        if path[i].cp() == SLASH {
            if !matched_slash {
                end = Some(i);
                break;
            }
        } else {
            matched_slash = false;
        }
    }
    match end {
        None => ascii(rt, if has_root { "/" } else { "." }),
        Some(1) if has_root => ascii(rt, "//"),
        Some(end) => slice(rt, text, path, 0, end),
    }
}

/// `path.basename(path, suffix)`.
fn basename(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let suffix = arg(args, 1);
    let suffix = if suffix.is_undefined() { None } else { Some(string_arg(rt, suffix, "suffix")?) };
    let text = string_arg(rt, arg(args, 0), "path")?;
    match suffix {
        Some(suffix) if string::len(suffix) > 0 => {
            if let (Some(path), Some(ext)) = (string::narrow_units(&text), string::narrow_units(&suffix)) {
                return basename_suffix(rt, text, path, ext);
            }
            let (path, ext) = (utf16_units(text), utf16_units(suffix));
            basename_suffix(rt, text, &path, &ext)
        }
        _ => with_units!(text, |units| basename_units(rt, text, units)),
    }
}

fn basename_units<U: Unit>(rt: &mut Rt, text: Gc<Str>, path: &[U]) -> PyResult<Value> {
    let mut start = 0;
    let mut end = None;
    for i in (0..path.len()).rev() {
        if path[i].cp() == SLASH {
            if end.is_some() {
                start = i + 1;
                break;
            }
        } else if end.is_none() {
            end = Some(i + 1);
        }
    }
    match end {
        None => ascii(rt, ""),
        Some(end) => slice(rt, text, path, start, end),
    }
}

fn basename_suffix<U: Unit>(rt: &mut Rt, text: Gc<Str>, path: &[U], suffix: &[U]) -> PyResult<Value> {
    if suffix.len() > path.len() {
        return basename_units(rt, text, path);
    }
    if suffix.len() == path.len() && suffix.iter().zip(path).all(|(a, b)| a.cp() == b.cp()) {
        return ascii(rt, "");
    }
    let mut start = 0usize;
    let mut end: isize = -1;
    let mut matched_slash = true;
    let mut ext_index = suffix.len() as isize - 1;
    let mut first_non_slash_end: isize = -1;
    for i in (0..path.len()).rev() {
        let code = path[i].cp();
        if code == SLASH {
            if !matched_slash {
                start = i + 1;
                break;
            }
        } else {
            if first_non_slash_end == -1 {
                matched_slash = false;
                first_non_slash_end = i as isize + 1;
            }
            if ext_index >= 0 {
                if code == suffix[ext_index as usize].cp() {
                    ext_index -= 1;
                    if ext_index == -1 {
                        end = i as isize;
                    }
                } else {
                    ext_index = -1;
                    end = first_non_slash_end;
                }
            }
        }
    }
    if start as isize == end {
        end = first_non_slash_end;
    } else if end == -1 {
        end = path.len() as isize;
    }
    // Node slices with `end` below `start` as an empty string.
    let end = (end.max(0) as usize).max(start);
    slice(rt, text, path, start, end)
}

/// Where the extension of the last component of `path` lies: `(start_part, start_dot,
/// end)` as Node's `extname` and `parse` compute them; `start_dot` is `None` without an
/// extension.
fn extension<U: Unit>(path: &[U], stop: usize) -> (usize, Option<usize>, Option<usize>) {
    let mut start_dot: Option<usize> = None;
    let mut start_part = 0;
    let mut end: Option<usize> = None;
    let mut matched_slash = true;
    let mut pre_dot_state = 0i8;
    for i in (stop..path.len()).rev() {
        let code = path[i].cp();
        if code == SLASH {
            if !matched_slash {
                start_part = i + 1;
                break;
            }
            continue;
        }
        if end.is_none() {
            matched_slash = false;
            end = Some(i + 1);
        }
        if code == DOT {
            if start_dot.is_none() {
                start_dot = Some(i);
            } else if pre_dot_state != 1 {
                pre_dot_state = 1;
            }
        } else if start_dot.is_some() {
            pre_dot_state = -1;
        }
    }
    let none = match (start_dot, end) {
        (Some(dot), Some(end)) => {
            pre_dot_state == 0 || (pre_dot_state == 1 && dot + 1 == end && dot == start_part + 1)
        }
        _ => true,
    };
    (start_part, if none { None } else { start_dot }, end)
}

/// `path.extname(path)`.
fn extname(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let text = string_arg(rt, arg(args, 0), "path")?;
    with_units!(text, |units| {
        match extension(units, 0) {
            (_, Some(dot), Some(end)) => slice(rt, text, units, dot, end),
            _ => ascii(rt, ""),
        }
    })
}

static PARSED: StateKey = StateKey::new("js.node.path.parsed");

/// `path.parse(path)`: `{ root, dir, base, ext, name }`.
fn parse(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let text = string_arg(rt, arg(args, 0), "path")?;
    with_units!(text, |units| parse_units(rt, text, units))
}

fn parse_units<U: Unit>(rt: &mut Rt, text: Gc<Str>, path: &[U]) -> PyResult<Value> {
    const KEYS: [&str; 5] = ["root", "dir", "base", "ext", "name"];
    let empty = rt.shared().consts.empty_str;
    if path.is_empty() {
        return literal(rt, &PARSED, KEYS, [empty; 5]);
    }
    let absolute = path[0].cp() == SLASH;
    abi::rooted(rt, 5, |rt, roots| {
        for index in 0..5 {
            roots.set(index, empty);
        }
        if absolute {
            let root = ascii(rt, "/")?;
            roots.set(0, root);
        }
        // Node's scan stops at index 1 of a rooted path.
        let (start_part, start_dot, end) = extension(path, usize::from(absolute));
        if let Some(end) = end {
            let begin = if start_part == 0 && absolute { 1 } else { start_part };
            match start_dot {
                None => {
                    let base = slice(rt, text, path, begin, end)?;
                    roots.set(2, base);
                    roots.set(4, base);
                }
                Some(dot) => {
                    let name = slice(rt, text, path, begin, dot)?;
                    roots.set(4, name);
                    let base = slice(rt, text, path, begin, end)?;
                    roots.set(2, base);
                    let ext = slice(rt, text, path, dot, end)?;
                    roots.set(3, ext);
                }
            }
        }
        if start_part > 0 {
            let dir = slice(rt, text, path, 0, start_part - 1)?;
            roots.set(1, dir);
        } else if absolute {
            let root = roots[0];
            roots.set(1, root);
        }
        let values: [Value; 5] = core::array::from_fn(|index| roots[index]);
        literal(rt, &PARSED, KEYS, values)
    })
}

/// The path of the interpreter's private working directory (ADR 0207), if it has one.
#[cfg(unix)]
fn private_cwd(rt: &mut Rt) -> Option<String> {
    vm_of(rt).private_cwd().map(|path| String::from_utf8_lossy(path).into_owned())
}

#[cfg(not(unix))]
fn private_cwd(_: &mut Rt) -> Option<String> {
    None
}

static CWD: StateKey = StateKey::new("js.node.path.cwd");
static CWD_CHANGES: StateKey = StateKey::new("js.node.path.cwd.changes");

/// A process-scoped stamp for the cached working directory: mixes a per-process base with
/// `process_cwd_changes()` so a restored heap image (ADR 0213) never reuses an earlier
/// process's directory and every `chdir` through x2 invalidates the cache. Always fits in
/// `Value`'s immediate int range. `None` on targets without `os_state` (uncached).
#[cfg(unix)]
fn process_cwd_stamp() -> Option<i64> {
    use std::sync::OnceLock;
    static PROCESS_BASE: OnceLock<u64> = OnceLock::new();
    let base = *PROCESS_BASE.get_or_init(|| {
        let nanos = std::time::SystemTime::UNIX_EPOCH
            .elapsed()
            .map_or(0, |duration| duration.as_nanos() as u64);
        let pid = u64::from(std::process::id());
        let addr = (&raw const PROCESS_BASE).addr() as u64;
        let mixed = nanos ^ pid.rotate_left(17) ^ addr.rotate_left(7);
        // 28-bit non-zero process token shifted by 16 (< 2^44), leaving > 50 trillion
        // increments before `Value::INT_MAX` (2^46 - 1).
        ((mixed & 0x0FFF_FFFF) | 1) << 16
    });
    i64::try_from(base.wrapping_add(crate::os_state::process_cwd_changes())).ok()
}

#[cfg(not(unix))]
const fn process_cwd_stamp() -> Option<i64> {
    None
}

/// `cwd()`: `process.cwd()`, the working directory as a string. The process's is read
/// once per change x2 makes to it; an interpreter's private one is read from the
/// interpreter.
fn cwd(rt: &mut Rt, _: Value, _: &[Value]) -> PyResult<Value> {
    if let Some(path) = private_cwd(rt) {
        return new_str(rt, &path);
    }
    let now = process_cwd_stamp();
    if let Some(expected) = now {
        let cached = state_rt(rt, &CWD);
        let stamp = state_rt(rt, &CWD_CHANGES);
        if !cached.is_unbound() && stamp.is_int() && stamp.as_int() == expected {
            return Ok(cached);
        }
    }
    let path = std::env::current_dir().map_err(|error| crate::import::os_error(rt, error, std::path::Path::new("")))?;
    let text = path.to_string_lossy().into_owned();
    let value = new_str(rt, &text)?;
    if let Some(expected) = now {
        let vm = vm_of(rt);
        vm.set_state(&CWD, value);
        vm.set_state(&CWD_CHANGES, int_value(expected));
    }
    Ok(value)
}
