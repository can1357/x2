//! `path.win32`: Node v26's win32 path functions over UTF-16 code units, so results match
//! Node's to the unit on any host. Device roots (`C:`), UNC roots (`\\server\share`),
//! namespaced device paths (`\\?\`, `\\.\`) and reserved device names (`CON:`, `COM1:`)
//! follow `lib/path.js` step by step, including its `toLowerCase`/`toUpperCase`
//! comparisons and `slice` with negative ends.

use abi::Value;
use objects::string::Str;
use objects::{Gc, PyResult, Rt};

use super::path::{ascii, cwd_string, js_slice, matches_glob_with, parse_object, string_arg};
use super::{Key, export_of, get, str_is};
use crate::js_runtime::ops_helpers::{js_to_string, js_truthy};
use crate::js_runtime::path_normalize::normalize_into;
use crate::js_runtime::{arg, from_utf16, utf16_units, vm_of};

const SLASH: u16 = b'/' as u16;
const BACKSLASH: u16 = b'\\' as u16;
const COLON: u16 = b':' as u16;
const DOT: u16 = b'.' as u16;
const QUESTION: u16 = b'?' as u16;

const fn is_sep(code: u16) -> bool {
    code == SLASH || code == BACKSLASH
}

const fn is_device_root(code: u16) -> bool {
    matches!(code, 0x41..=0x5A | 0x61..=0x7A)
}

fn at(path: &[u16], index: usize) -> u16 {
    path.get(index).copied().unwrap_or(0)
}

fn text(units: &str) -> Vec<u16> {
    units.encode_utf16().collect()
}

fn concat(parts: &[&[u16]]) -> Vec<u16> {
    parts.concat()
}

/// The code points of UTF-16 units; a lone surrogate stays a code point of its own.
fn code_points(units: &[u16]) -> Vec<u32> {
    char::decode_utf16(units.iter().copied())
        .zip(units.iter())
        .map(|(decoded, &unit)| decoded.map_or(u32::from(unit), u32::from))
        .collect()
}

fn encode(points: &[u32]) -> Vec<u16> {
    let mut out = Vec::with_capacity(points.len());
    for &cp in points {
        match char::from_u32(cp) {
            Some(scalar) => {
                let mut buffer = [0u16; 2];
                out.extend_from_slice(scalar.encode_utf16(&mut buffer));
            }
            None => out.push(cp as u16),
        }
    }
    out
}

/// `String.prototype.toLowerCase` (full mappings and `Final_Sigma`).
fn to_lower(units: &[u16]) -> Vec<u16> {
    if units.iter().all(|&unit| unit < 0x80) {
        return units.iter().map(|&unit| if (0x41..=0x5A).contains(&unit) { unit + 0x20 } else { unit }).collect();
    }
    let points = code_points(units);
    let mut out = Vec::with_capacity(points.len());
    for (position, &cp) in points.iter().enumerate() {
        if cp == 0x3A3 && final_sigma(&points, position) {
            out.push(0x3C2);
        } else {
            out.extend_from_slice(unicode::lower(cp).as_slice());
        }
    }
    encode(&out)
}

fn final_sigma(points: &[u32], position: usize) -> bool {
    let before = points[..position].iter().rev().copied().find(|&cp| !unicode::is_case_ignorable(cp));
    before.is_some_and(unicode::is_cased)
        && !points[position + 1..].iter().copied().find(|&cp| !unicode::is_case_ignorable(cp)).is_some_and(unicode::is_cased)
}

/// `String.prototype.toUpperCase` (full mappings).
fn to_upper(units: &[u16]) -> Vec<u16> {
    let mut out = Vec::with_capacity(units.len());
    for cp in code_points(units) {
        out.extend_from_slice(unicode::upper(cp).as_slice());
    }
    encode(&out)
}

const RESERVED_NAMES: [&str; 28] = [
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8", "COM9", "LPT1", "LPT2",
    "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9", "COM\u{b9}", "COM\u{b2}", "COM\u{b3}", "LPT\u{b9}", "LPT\u{b2}",
    "LPT\u{b3}",
];

/// `isWindowsReservedName(path, colonIndex)`: `path.slice(0, colonIndex).toUpperCase()` is
/// a reserved device name (a `colonIndex` of -1 drops the last unit, as `slice` does).
fn is_reserved_name(path: &[u16], colon: isize) -> bool {
    let device = to_upper(js_slice(path, 0, colon));
    RESERVED_NAMES.iter().any(|name| name.encode_utf16().eq(device.iter().copied()))
}

fn index_of(path: &[u16], unit: u16, from: usize) -> isize {
    path.iter().skip(from).position(|&code| code == unit).map_or(-1, |at| (at + from) as isize)
}

/// After two separators at the start of `path`: the end of the first component, and the
/// start and end of the second, once both exist (`j < len` after the first and the
/// separators); `None` when Node's scan stops earlier.
fn unc(path: &[u16]) -> Option<(usize, usize, usize)> {
    let len = path.len();
    let mut j = 2;
    while j < len && !is_sep(path[j]) {
        j += 1;
    }
    if j >= len || j == 2 {
        return None;
    }
    let first_end = j;
    while j < len && is_sep(path[j]) {
        j += 1;
    }
    if j >= len || j == first_end {
        return None;
    }
    let last = j;
    while j < len && !is_sep(path[j]) {
        j += 1;
    }
    Some((first_end, last, j))
}

/// `path.win32.resolve(...paths)`.
pub(super) fn resolve(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let resolved = resolve_units(rt, args)?;
    from_utf16(rt, &resolved)
}

fn env_cwd(rt: &mut Rt, device: &[u16]) -> PyResult<Option<Vec<u16>>> {
    static ENV: Key = Key::name("env");
    let process = export_of(vm_of(rt), "node:process", "default")?;
    let env_key = ENV.get(rt)?;
    let env = get(rt, process, env_key)?;
    let name = from_utf16(rt, &concat(&[&[u16::from(b'=')], device]))?;
    let value = get(rt, env, name)?;
    if !js_truthy(value) {
        return Ok(None);
    }
    let value = if value.is_str() { value } else { js_to_string(rt, value)? };
    Ok(Some(utf16_units(Gc::<Str>::exact(value).expect("a string"))))
}

fn resolve_units(rt: &mut Rt, args: &[Value]) -> PyResult<Vec<u16>> {
    let mut resolved_device: Vec<u16> = Vec::new();
    let mut resolved_tail: Vec<u16> = Vec::new();
    let mut resolved_absolute = false;
    let mut i = args.len() as isize - 1;
    while i >= -1 {
        let mut path: Vec<u16>;
        if i >= 0 {
            let text = string_arg(rt, args[i as usize], &format!("paths[{i}]"))?;
            path = utf16_units(text);
            if path.is_empty() {
                i -= 1;
                continue;
            }
        } else if resolved_device.is_empty() {
            path = cwd_string(rt)?;
            let fast = args.is_empty() || (args.len() == 1 && (str_is(args[0], "") || str_is(args[0], ".")) && is_sep(at(&path, 0)));
            if fast {
                if !cfg!(windows) {
                    for unit in &mut path {
                        if *unit == SLASH {
                            *unit = BACKSLASH;
                        }
                    }
                }
                return Ok(path);
            }
        } else {
            path = match env_cwd(rt, &resolved_device)? {
                Some(path) => path,
                None => cwd_string(rt)?,
            };
            if to_lower(js_slice(&path, 0, 2)) != to_lower(&resolved_device) && at(&path, 2) == BACKSLASH {
                path = concat(&[&resolved_device, &[BACKSLASH]]);
            }
        }
        let len = path.len();
        let mut root_end = 0;
        let mut device: Vec<u16> = Vec::new();
        let mut is_absolute = false;
        let code = at(&path, 0);
        if len == 1 {
            if is_sep(code) {
                root_end = 1;
                is_absolute = true;
            }
        } else if is_sep(code) {
            is_absolute = true;
            if is_sep(at(&path, 1)) {
                if let Some((first_end, last, j)) = unc(&path)
                    && (j == len || j != last)
                {
                    let first = &path[2..first_end];
                    if first != [DOT] && first != [QUESTION] {
                        device = concat(&[&[BACKSLASH, BACKSLASH], first, &[BACKSLASH], &path[last..j]]);
                        root_end = j;
                    } else {
                        device = concat(&[&[BACKSLASH, BACKSLASH], first]);
                        root_end = 4;
                    }
                }
            } else {
                root_end = 1;
            }
        } else if is_device_root(code) && at(&path, 1) == COLON {
            device = path[..2].to_vec();
            root_end = 2;
            if len > 2 && is_sep(path[2]) {
                is_absolute = true;
                root_end = 3;
            }
        }
        if !device.is_empty() {
            if !resolved_device.is_empty() {
                if to_lower(&device) != to_lower(&resolved_device) {
                    i -= 1;
                    continue;
                }
            } else {
                resolved_device = device;
            }
        }
        if resolved_absolute {
            if !resolved_device.is_empty() {
                break;
            }
        } else {
            resolved_tail = concat(&[&path[root_end.min(len)..], &[BACKSLASH], &resolved_tail]);
            resolved_absolute = is_absolute;
            if is_absolute && !resolved_device.is_empty() {
                break;
            }
        }
        i -= 1;
    }
    let tail = normalize_into(&resolved_tail, !resolved_absolute, true);
    if resolved_absolute {
        return Ok(concat(&[&resolved_device, &[BACKSLASH], &tail]));
    }
    let out = concat(&[&resolved_device, &tail]);
    Ok(if out.is_empty() { vec![DOT] } else { out })
}

/// `path.win32.normalize(path)`.
pub(super) fn normalize(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let text = string_arg(rt, arg(args, 0), "path")?;
    let path = utf16_units(text);
    let normalized = normalize_units(&path);
    if normalized == path {
        return Ok(text.value(rt));
    }
    from_utf16(rt, &normalized)
}

fn normalize_units(path: &[u16]) -> Vec<u16> {
    let len = path.len();
    if len == 0 {
        return vec![DOT];
    }
    let mut root_end = 0;
    let mut device: Option<Vec<u16>> = None;
    let mut is_absolute = false;
    let code = path[0];
    if len == 1 {
        return if code == SLASH { vec![BACKSLASH] } else { path.to_vec() };
    }
    if is_sep(code) {
        is_absolute = true;
        if is_sep(path[1]) {
            if let Some((first_end, last, j)) = unc(path)
                && (j == len || j != last)
            {
                let first = &path[2..first_end];
                if first == [DOT] || first == [QUESTION] {
                    device = Some(concat(&[&[BACKSLASH, BACKSLASH], first]));
                    root_end = 4;
                    let colon = index_of(path, COLON, 0);
                    let possible = js_slice(path, 4, colon + 1).to_vec();
                    if is_reserved_name(&possible, possible.len() as isize - 1) {
                        device = Some(concat(&[&text("\\\\?\\"), &possible]));
                        root_end = 4 + possible.len();
                    }
                } else if j == len {
                    return concat(&[&[BACKSLASH, BACKSLASH], first, &[BACKSLASH], &path[last..], &[BACKSLASH]]);
                } else {
                    device = Some(concat(&[&[BACKSLASH, BACKSLASH], first, &[BACKSLASH], &path[last..j]]));
                    root_end = j;
                }
            }
        } else {
            root_end = 1;
        }
    } else {
        let colon = index_of(path, COLON, 0);
        if colon > 0 {
            if is_device_root(code) && colon == 1 {
                device = Some(path[..2].to_vec());
                root_end = 2;
                if len > 2 && is_sep(path[2]) {
                    is_absolute = true;
                    root_end = 3;
                }
            } else if is_reserved_name(path, colon) {
                device = Some(path[..colon as usize + 1].to_vec());
                root_end = colon as usize + 1;
            }
        }
    }
    let mut tail = if root_end < len { normalize_into(&path[root_end..], !is_absolute, true) } else { Vec::new() };
    if tail.is_empty() && !is_absolute {
        tail = vec![DOT];
    }
    if !tail.is_empty() && is_sep(path[len - 1]) {
        tail.push(BACKSLASH);
    }
    if !is_absolute && device.is_none() && path.contains(&COLON) {
        let dot_tail = || concat(&[&[DOT, BACKSLASH], &tail]);
        if tail.len() >= 2 && is_device_root(tail[0]) && tail[1] == COLON {
            return dot_tail();
        }
        let mut index = index_of(path, COLON, 0);
        while index != -1 {
            let at_index = index as usize;
            if at_index == len - 1 || is_sep(at(path, at_index + 1)) {
                return dot_tail();
            }
            index = index_of(path, COLON, at_index + 1);
        }
    }
    let colon = index_of(path, COLON, 0);
    if is_reserved_name(path, colon) {
        return concat(&[&[DOT, BACKSLASH], device.as_deref().unwrap_or(&[]), &tail]);
    }
    match device {
        None if is_absolute => concat(&[&[BACKSLASH], &tail]),
        None => tail,
        Some(device) if is_absolute => concat(&[&device, &[BACKSLASH], &tail]),
        Some(device) => concat(&[&device, &tail]),
    }
}

/// `path.win32.isAbsolute(path)`.
pub(super) fn is_absolute(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let text = string_arg(rt, arg(args, 0), "path")?;
    let path = utf16_units(text);
    let absolute = !path.is_empty()
        && (is_sep(path[0]) || (path.len() > 2 && is_device_root(path[0]) && path[1] == COLON && is_sep(path[2])));
    Ok(Value::from_bool(absolute))
}

/// `path.win32.join(...paths)`.
pub(super) fn join(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let mut parts: Vec<Vec<u16>> = Vec::with_capacity(args.len());
    for &value in args {
        let text = string_arg(rt, value, "path")?;
        let units = utf16_units(text);
        if !units.is_empty() {
            parts.push(units);
        }
    }
    let Some(first) = parts.first() else { return ascii(rt, ".") };
    let mut joined = parts.join(&BACKSLASH);
    let mut needs_replace = true;
    let mut slash_count = 0;
    if is_sep(at(first, 0)) {
        slash_count += 1;
        if first.len() > 1 && is_sep(first[1]) {
            slash_count += 1;
            if first.len() > 2 {
                if is_sep(first[2]) {
                    slash_count += 1;
                } else {
                    needs_replace = false;
                }
            }
        }
    }
    if needs_replace {
        while slash_count < joined.len() && is_sep(joined[slash_count]) {
            slash_count += 1;
        }
        if slash_count >= 2 {
            joined = concat(&[&[BACKSLASH], &joined[slash_count..]]);
        }
    }
    let reserved = joined
        .split(|&unit| unit == BACKSLASH)
        .filter(|part| !part.is_empty())
        .any(|part| part.contains(&COLON) && is_reserved_name(part, index_of(part, COLON, 0)));
    if reserved {
        let replaced: Vec<u16> = joined.iter().map(|&unit| if unit == SLASH { BACKSLASH } else { unit }).collect();
        return from_utf16(rt, &replaced);
    }
    from_utf16(rt, &normalize_units(&joined))
}

/// `path.win32.relative(from, to)`.
pub(super) fn relative(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let from = string_arg(rt, arg(args, 0), "from")?;
    let to = string_arg(rt, arg(args, 1), "to")?;
    if objects::string::eq(from, to) {
        return ascii(rt, "");
    }
    let (from, to) = (from.value(rt), to.value(rt));
    let from_orig = resolve_units(rt, &[from])?;
    let to_orig = resolve_units(rt, &[to])?;
    let out = relative_units(&from_orig, &to_orig);
    from_utf16(rt, &out)
}

fn relative_units(from_orig: &[u16], to_orig: &[u16]) -> Vec<u16> {
    if from_orig == to_orig {
        return Vec::new();
    }
    let from = to_lower(from_orig);
    let to = to_lower(to_orig);
    if from == to {
        return Vec::new();
    }
    if from_orig.len() != from.len() || to_orig.len() != to.len() {
        let mut from_split: Vec<&[u16]> = from_orig.split(|&unit| unit == BACKSLASH).collect();
        let mut to_split: Vec<&[u16]> = to_orig.split(|&unit| unit == BACKSLASH).collect();
        if from_split.last().is_some_and(|last| last.is_empty()) {
            from_split.pop();
        }
        if to_split.last().is_some_and(|last| last.is_empty()) {
            to_split.pop();
        }
        let (from_len, to_len) = (from_split.len(), to_split.len());
        let length = from_len.min(to_len);
        let mut i = 0;
        while i < length && to_lower(from_split[i]) == to_lower(to_split[i]) {
            i += 1;
        }
        let rest = |start: usize| to_split[start..].join(&BACKSLASH);
        if i == 0 {
            return to_orig.to_vec();
        }
        if i == length {
            if to_len > length {
                return rest(i);
            }
            if from_len > length {
                let mut out = text("..\\").repeat(from_len - 1 - i);
                out.extend(text(".."));
                return out;
            }
            return Vec::new();
        }
        let mut out = text("..\\").repeat(from_len - i);
        out.extend(rest(i));
        return out;
    }
    let mut from_start = 0;
    while from_start < from.len() && from[from_start] == BACKSLASH {
        from_start += 1;
    }
    let mut from_end = from.len();
    while from_end > from_start + 1 && from[from_end - 1] == BACKSLASH {
        from_end -= 1;
    }
    let from_len = from_end - from_start;
    let mut to_start = 0;
    while to_start < to.len() && to[to_start] == BACKSLASH {
        to_start += 1;
    }
    let mut to_end = to.len();
    while to_end > to_start + 1 && to[to_end - 1] == BACKSLASH {
        to_end -= 1;
    }
    let to_len = to_end - to_start;
    let length = from_len.min(to_len);
    let mut last_common_sep: isize = -1;
    let mut i = 0;
    while i < length {
        let code = from[from_start + i];
        if code != to[to_start + i] {
            break;
        }
        if code == BACKSLASH {
            last_common_sep = i as isize;
        }
        i += 1;
    }
    if i != length {
        if last_common_sep == -1 {
            return to_orig.to_vec();
        }
    } else {
        if to_len > length {
            if to[to_start + i] == BACKSLASH {
                return to_orig[to_start + i + 1..].to_vec();
            }
            if i == 2 {
                return to_orig[to_start + i..].to_vec();
            }
        }
        if from_len > length {
            if from[from_start + i] == BACKSLASH {
                last_common_sep = i as isize;
            } else if i == 2 {
                last_common_sep = 3;
            }
        }
        if last_common_sep == -1 {
            last_common_sep = 0;
        }
    }
    let mut out: Vec<u16> = Vec::new();
    let begin = (from_start as isize + last_common_sep + 1) as usize;
    for index in begin..=from_end {
        if index == from_end || from[index] == BACKSLASH {
            if !out.is_empty() {
                out.push(BACKSLASH);
            }
            out.extend([DOT, DOT]);
        }
    }
    let mut to_start = (to_start as isize + last_common_sep) as usize;
    if !out.is_empty() {
        out.extend_from_slice(js_slice(to_orig, to_start as isize, to_end as isize));
        return out;
    }
    if at(to_orig, to_start) == BACKSLASH {
        to_start += 1;
    }
    js_slice(to_orig, to_start as isize, to_end as isize).to_vec()
}

/// `path.win32.toNamespacedPath(path)`.
pub(super) fn to_namespaced_path(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let value = arg(args, 0);
    let Some(string) = Gc::<Str>::exact(value) else { return Ok(value) };
    if objects::string::len(string) == 0 {
        return Ok(value);
    }
    let resolved = resolve_units(rt, &[value])?;
    if resolved.len() <= 2 {
        return Ok(value);
    }
    if resolved[0] == BACKSLASH {
        if resolved[1] == BACKSLASH {
            let code = resolved[2];
            if code != QUESTION && code != DOT {
                return from_utf16(rt, &concat(&[&text("\\\\?\\UNC\\"), &resolved[2..]]));
            }
        }
    } else if is_device_root(resolved[0]) && resolved[1] == COLON && resolved[2] == BACKSLASH {
        return from_utf16(rt, &concat(&[&text("\\\\?\\"), &resolved]));
    }
    from_utf16(rt, &resolved)
}

/// `path.win32.dirname(path)`.
pub(super) fn dirname(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let text = string_arg(rt, arg(args, 0), "path")?;
    let path = utf16_units(text);
    let len = path.len();
    if len == 0 {
        return ascii(rt, ".");
    }
    let code = path[0];
    if len == 1 {
        return if is_sep(code) { Ok(text.value(rt)) } else { ascii(rt, ".") };
    }
    let mut root_end: isize = -1;
    let mut offset = 0;
    if is_sep(code) {
        root_end = 1;
        offset = 1;
        if is_sep(path[1])
            && let Some((_, last, j)) = unc(&path)
        {
            if j == len {
                return Ok(text.value(rt));
            }
            if j != last {
                root_end = j as isize + 1;
                offset = j + 1;
            }
        }
    } else if is_device_root(code) && path[1] == COLON {
        root_end = if len > 2 && is_sep(path[2]) { 3 } else { 2 };
        offset = root_end as usize;
    }
    let mut end: isize = -1;
    let mut matched_slash = true;
    let mut i = len;
    while i > offset {
        i -= 1;
        if is_sep(path[i]) {
            if !matched_slash {
                end = i as isize;
                break;
            }
        } else {
            matched_slash = false;
        }
    }
    if end == -1 {
        if root_end == -1 {
            return ascii(rt, ".");
        }
        end = root_end;
    }
    from_utf16(rt, js_slice(&path, 0, end))
}

/// `path.win32.basename(path, suffix)`.
pub(super) fn basename(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let suffix = arg(args, 1);
    let suffix = if suffix.is_undefined() { None } else { Some(string_arg(rt, suffix, "suffix")?) };
    let text = string_arg(rt, arg(args, 0), "path")?;
    let path = utf16_units(text);
    let mut start = 0;
    let mut end: isize = -1;
    let mut matched_slash = true;
    if path.len() >= 2 && is_device_root(path[0]) && path[1] == COLON {
        start = 2;
    }
    if let Some(suffix) = suffix {
        let suffix = utf16_units(suffix);
        if !suffix.is_empty() && suffix.len() <= path.len() {
            if suffix == path {
                return ascii(rt, "");
            }
            let mut ext_index = suffix.len() as isize - 1;
            let mut first_non_slash_end: isize = -1;
            let mut i = path.len();
            while i > start {
                i -= 1;
                let code = path[i];
                if is_sep(code) {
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
                        if code == suffix[ext_index as usize] {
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
            return from_utf16(rt, js_slice(&path, start as isize, end));
        }
    }
    let mut i = path.len();
    while i > start {
        i -= 1;
        if is_sep(path[i]) {
            if !matched_slash {
                start = i + 1;
                break;
            }
        } else if end == -1 {
            matched_slash = false;
            end = i as isize + 1;
        }
    }
    if end == -1 {
        return ascii(rt, "");
    }
    from_utf16(rt, js_slice(&path, start as isize, end))
}

/// The scan `extname` and `parse` share, from the end of `path` down to `stop`:
/// `(start_part, start_dot, end)`, `start_dot` being `None` when there is no extension.
fn extension(path: &[u16], stop: usize, mut start_part: usize) -> (usize, Option<usize>, Option<usize>) {
    let mut start_dot: Option<usize> = None;
    let mut end: Option<usize> = None;
    let mut matched_slash = true;
    let mut pre_dot_state = 0i8;
    let mut i = path.len();
    while i > stop {
        i -= 1;
        let code = path[i];
        if is_sep(code) {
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
        (Some(dot), Some(end)) => pre_dot_state == 0 || (pre_dot_state == 1 && dot + 1 == end && dot == start_part + 1),
        _ => true,
    };
    (start_part, if none { None } else { start_dot }, end)
}

/// `path.win32.extname(path)`.
pub(super) fn extname(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let text = string_arg(rt, arg(args, 0), "path")?;
    let path = utf16_units(text);
    let start = if path.len() >= 2 && path[1] == COLON && is_device_root(path[0]) { 2 } else { 0 };
    match extension(&path, start, start) {
        (_, Some(dot), Some(end)) => from_utf16(rt, &path[dot..end]),
        _ => ascii(rt, ""),
    }
}

/// `path.win32.parse(path)`.
pub(super) fn parse(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let text = string_arg(rt, arg(args, 0), "path")?;
    let path = utf16_units(text);
    let len = path.len();
    let empty: &[u16] = &[];
    if len == 0 {
        return parse_object(rt, [empty; 5]);
    }
    let code = path[0];
    if len == 1 {
        let whole: &[u16] = &path;
        return if is_sep(code) {
            parse_object(rt, [whole, whole, empty, empty, empty])
        } else {
            parse_object(rt, [empty, empty, whole, empty, whole])
        };
    }
    let mut root_end = 0;
    if is_sep(code) {
        root_end = 1;
        if is_sep(path[1])
            && let Some((_, last, j)) = unc(&path)
        {
            if j == len {
                root_end = j;
            } else if j != last {
                root_end = j + 1;
            }
        }
    } else if is_device_root(code) && path[1] == COLON {
        let whole: &[u16] = &path;
        if len <= 2 {
            return parse_object(rt, [whole, whole, empty, empty, empty]);
        }
        root_end = 2;
        if is_sep(path[2]) {
            if len == 3 {
                return parse_object(rt, [whole, whole, empty, empty, empty]);
            }
            root_end = 3;
        }
    }
    let root: &[u16] = &path[..root_end];
    let (start_part, start_dot, end) = extension(&path, root_end, root_end);
    let (mut base, mut name, mut ext) = (empty, empty, empty);
    if let Some(end) = end {
        match start_dot {
            None => {
                base = &path[start_part..end];
                name = base;
            }
            Some(dot) => {
                name = &path[start_part..dot];
                base = &path[start_part..end];
                ext = &path[dot..end];
            }
        }
    }
    let dir = if start_part > 0 && start_part != root_end { &path[..start_part - 1] } else { root };
    parse_object(rt, [root, dir, base, ext, name])
}

/// `path.win32.matchesGlob(path, pattern)`.
pub(super) fn matches_glob(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    matches_glob_with(rt, args, true)
}
