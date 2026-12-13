//! `normalizeString` of node:path: resolves `.` and `..` segments of a path. A native scan
//! of the borrowed string replaces Node's per-character JS loop; the algorithm and its
//! results, including edge cases above the root, are Node's.

use abi::Value;
use objects::string::{self, Str};
use objects::{Gc, MethodDef, NativeSig, PyResult, Rt};

use super::native_entry::{V3, positional, value_entry, value_sig};
use super::units::Unit;

value_entry!(normalize_entry, normalize, path, above, windows);
static NORMALIZE_SIG: NativeSig = value_sig(normalize_entry as *const (), V3);
/// `normalizePathString(path, allowAboveRoot, windows)`: Node's `normalizeString` with the
/// POSIX (`/`) or win32 (`\`, accepting `/` too) separator.
pub(super) const METHOD: MethodDef = positional("normalizePathString", 3, normalize).with_sig(&NORMALIZE_SIG);

fn normalize_units<U: Unit>(rt: &mut Rt, path: &[U], above: bool, windows: bool) -> PyResult<Value> {
    U::text(rt, &normalize_into(path, above, windows), false)
}

/// Node's `normalizeString(path, allowAboveRoot, separator, isPathSeparator)` over code
/// units: the POSIX form, or with `windows` the win32 one.
pub(super) fn normalize_into<U: Unit>(path: &[U], above: bool, windows: bool) -> Vec<U> {
    let (slash, backslash, dot) = (u32::from(b'/'), u32::from(b'\\'), u32::from(b'.'));
    let separator = if windows { b'\\' } else { b'/' };
    let is_separator = |c: u32| c == slash || (windows && c == backslash);
    let mut res: Vec<U> = Vec::with_capacity(path.len());
    let mut last_segment_length = 0usize;
    let mut last_slash = -1isize;
    let mut dots = 0i32;
    let mut code = 0u32;
    for i in 0..=path.len() {
        if i < path.len() {
            code = path[i].cp();
        } else if is_separator(code) {
            break;
        } else {
            code = slash;
        }
        if is_separator(code) {
            if last_slash == i as isize - 1 || dots == 1 {
                // NOOP
            } else if dots == 2 {
                let n = res.len();
                if n < 2 || last_segment_length != 2 || res[n - 1].cp() != dot || res[n - 2].cp() != dot {
                    if n > 2 {
                        // At least 0: the last segment and its separator are inside `res`.
                        match (n - last_segment_length).checked_sub(1) {
                            None => {
                                res.clear();
                                last_segment_length = 0;
                            }
                            Some(index) => {
                                res.truncate(index);
                                let at = res.iter().rposition(|u| u.cp() == u32::from(separator));
                                last_segment_length = res.len() - at.map_or(0, |at| at + 1);
                            }
                        }
                        last_slash = i as isize;
                        dots = 0;
                        continue;
                    } else if n != 0 {
                        res.clear();
                        last_segment_length = 0;
                        last_slash = i as isize;
                        dots = 0;
                        continue;
                    }
                }
                if above {
                    if !res.is_empty() { res.push(U::ascii(separator)); }
                    res.extend([U::ascii(b'.'), U::ascii(b'.')]);
                    last_segment_length = 2;
                }
            } else {
                let start = (last_slash + 1) as usize;
                if !res.is_empty() { res.push(U::ascii(separator)); }
                res.extend_from_slice(&path[start..i]);
                last_segment_length = i - start;
            }
            last_slash = i as isize;
            dots = 0;
        } else if code == dot && dots != -1 {
            dots += 1;
        } else {
            dots = -1;
        }
    }
    res
}

fn normalize(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let Some(path) = Gc::<Str>::exact(args[0]) else {
        return Err(rt.raise(objects::Exc::TypeError, "normalizePathString expects a string"));
    };
    let (above, windows) = (args[1].is_bool() && args[1].as_bool(), args[2].is_bool() && args[2].as_bool());
    if let Some(units) = string::narrow_units(&path) { return normalize_units(rt, units, above, windows); }
    if let Some(units) = string::ucs2_units(&path) { return normalize_units(rt, units, above, windows); }
    normalize_units(rt, string::ucs4_units(&path).expect("compact string width"), above, windows)
}
