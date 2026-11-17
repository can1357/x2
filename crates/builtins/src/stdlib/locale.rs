//! The native `_locale` module over the C library.
//!
//! It provides `setlocale`, `localeconv`, `nl_langinfo`, `strcoll`, `strxfrm`, `getencoding`,
//! the `LC_*` and `nl_langinfo` constants and `locale.Error`, ported from `CPython` 3.14's
//! `Modules/_localemodule.c`.
//!
//! `CPython` sets `LC_CTYPE` from the environment while the interpreter starts; x2 does it
//! when `_locale` is first created, before any Python code can observe the locale.
//! C strings are decoded like `PyUnicode_DecodeLocale`: with `mbrtowc` under the current
//! `LC_CTYPE`, strictly, temporarily switching `LC_CTYPE` to the queried category where
//! `CPython` does.

use core::ffi::{CStr, c_char, c_int, c_void};
use std::ffi::CString;

use abi::Value;
use objects::{
    BuiltinType, Exc, Gc, MethodDef, NativeFn, PyResult, Raised, Rt, bytes, dict, int, intern,
    list, string, tuple,
};
use vm::{StateKey, VmThread};

use super::clinic;

static ERROR: StateKey = StateKey::new("_locale.Error");
/// Set once the startup `setlocale(LC_CTYPE, "")` has run in this interpreter.
static STARTUP_LOCALE: StateKey = StateKey::new("_locale.startup");

/// Large enough for every supported platform's `mbstate_t` (128 bytes on macOS).
type MbState = [u64; 16];

// SAFETY: the C library's wide-character functions; every caller passes NUL-terminated
// wide strings and output buffers of the stated capacity, and a zeroed `MbState` that
// outlives each call.
unsafe extern "C" {
    fn wcscoll(left: *const libc::wchar_t, right: *const libc::wchar_t) -> c_int;
    fn wcsxfrm(target: *mut libc::wchar_t, source: *const libc::wchar_t, capacity: usize) -> usize;
    fn mbrtowc(
        target: *mut libc::wchar_t,
        source: *const c_char,
        length: usize,
        state: *mut c_void,
    ) -> usize;
}

/// The calling thread's `errno` slot.
#[cfg(target_os = "macos")]
fn errno_location() -> *mut c_int {
    // SAFETY: `__error` has no preconditions.
    unsafe { libc::__error() }
}

/// The calling thread's `errno` slot.
#[cfg(target_os = "linux")]
fn errno_location() -> *mut c_int {
    // SAFETY: `__errno_location` has no preconditions.
    unsafe { libc::__errno_location() }
}

fn set_errno(value: c_int) {
    // SAFETY: the slot is the calling thread's own `errno`.
    unsafe { *errno_location() = value };
}

fn errno() -> c_int {
    // SAFETY: the slot is the calling thread's own `errno`.
    unsafe { *errno_location() }
}

const fn vm(rt: &mut Rt) -> &mut VmThread {
    // SAFETY: builtins native functions run on their enclosing VmThread runtime.
    unsafe { VmThread::from_rt(rt) }
}

fn locale_error(rt: &mut Rt, message: &str) -> Raised {
    let class = vm(rt).state(&ERROR);
    match string::from_str(rt, message).and_then(|text| rt.call(class, &[text])) {
        Ok(instance) => rt.raise_value(instance),
        Err(raised) => raised,
    }
}

/// `setlocale(category, NULL)`, copied before the C library can overwrite it.
fn query(category: c_int) -> Option<Vec<u8>> {
    // SAFETY: a NULL locale only queries; the returned string is copied immediately.
    let current = unsafe { libc::setlocale(category, core::ptr::null()) };
    if current.is_null() {
        return None;
    }
    // SAFETY: a non-NULL `setlocale` result is a NUL-terminated string.
    Some(unsafe { CStr::from_ptr(current) }.to_bytes().to_vec())
}

/// Sets `category` to `name`; `None` when the C library refuses it.
fn set(category: c_int, name: &CStr) -> Option<Vec<u8>> {
    // SAFETY: `name` is NUL-terminated; the returned string is copied immediately.
    let result = unsafe { libc::setlocale(category, name.as_ptr()) };
    if result.is_null() {
        return None;
    }
    // SAFETY: a non-NULL `setlocale` result is a NUL-terminated string.
    Some(unsafe { CStr::from_ptr(result) }.to_bytes().to_vec())
}

/// Switches `LC_CTYPE` to `category`'s locale until dropped (`change_locale`).
struct CtypeSwitch {
    previous: Option<CString>,
}

impl CtypeSwitch {
    /// Switches when `wanted`; `RuntimeError`/`RuntimeWarning` text when `LC_CTYPE` is
    /// unreadable.
    fn new(category: c_int, wanted: bool) -> Result<Self, ()> {
        if !wanted {
            return Ok(Self { previous: None });
        }
        let previous = query(libc::LC_CTYPE).ok_or(())?;
        let target = query(category);
        let Some(target) = target.filter(|target| *target != previous) else {
            return Ok(Self { previous: None });
        };
        let target = CString::new(target).expect("setlocale result has no NUL");
        set(libc::LC_CTYPE, &target);
        Ok(Self {
            previous: Some(CString::new(previous).expect("setlocale result has no NUL")),
        })
    }
}

impl Drop for CtypeSwitch {
    fn drop(&mut self) {
        if let Some(previous) = &self.previous {
            set(libc::LC_CTYPE, previous);
        }
    }
}

/// `PyUnicode_DecodeLocale(text, NULL)`: strict `mbrtowc` decoding under `LC_CTYPE`.
fn decode_locale(rt: &mut Rt, text: &[u8]) -> PyResult<Value> {
    if text.is_ascii() {
        // SAFETY: ASCII is valid UTF-8.
        return string::from_str(rt, unsafe { core::str::from_utf8_unchecked(text) });
    }
    let mut points = Vec::with_capacity(text.len());
    let mut state: MbState = [0; 16];
    let mut position = 0;
    while position < text.len() {
        let mut wide: libc::wchar_t = 0;
        // SAFETY: the source range lies inside `text`, `wide` is a valid output slot and
        // `state` is a zero-initialised conversion state larger than `mbstate_t`.
        let converted = unsafe {
            mbrtowc(
                &raw mut wide,
                text[position..].as_ptr().cast(),
                text.len() - position,
                state.as_mut_ptr().cast(),
            )
        };
        if converted == usize::MAX || converted == usize::MAX - 1 {
            let reason = if converted == usize::MAX {
                "illegal multibyte sequence"
            } else {
                "incomplete multibyte sequence"
            };
            return Err(decode_error(rt, text, position, reason));
        }
        let point = wide as u32;
        if point > 0x10_FFFF {
            return Err(decode_error(
                rt,
                text,
                position,
                "illegal multibyte sequence",
            ));
        }
        points.push(point);
        position += converted.max(1);
    }
    string::from_code_points(rt, &points)
}

fn decode_error(rt: &mut Rt, text: &[u8], position: usize, reason: &str) -> Raised {
    let arguments = (|| {
        let encoding = intern::intern_static(rt, "locale")?;
        let object = bytes::from_bytes(rt, text)?;
        let start = int::from_i64(rt, position as i64)?;
        let end = int::from_i64(rt, position as i64 + 1)?;
        let reason = string::from_str(rt, reason)?;
        let class = rt.ty(BuiltinType::UnicodeDecodeError).value(rt);
        rt.call(class, &[encoding, object, start, end, reason])
    })();
    match arguments {
        Ok(error) => rt.raise_value(error),
        Err(raised) => raised,
    }
}

/// A `str` argument's code points as a NUL-terminated wide string.
fn wide_string(rt: &mut Rt, value: Value, function: &str, ordinal: &str) -> PyResult<Vec<i32>> {
    let Some(text) = Gc::<string::Str>::downcast(value) else {
        let message = format!(
            "{function}() argument {ordinal}must be str, not {}",
            rt.type_name(value)
        );
        return Err(rt.raise(Exc::TypeError, message));
    };
    let mut wide: Vec<i32> = string::code_points(text)
        .map(|point| point as i32)
        .collect();
    if wide.contains(&0) {
        return Err(rt.raise(Exc::ValueError, "embedded null character"));
    }
    wide.push(0);
    Ok(wide)
}

fn setlocale(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let category = clinic::c_int(rt, args[0], 0)?;
    let locale = match args.get(1).copied() {
        None => None,
        Some(value) if value.is_none() => None,
        Some(value) => {
            let Some(text) = Gc::<string::Str>::downcast(value) else {
                let message = format!(
                    "setlocale() argument 2 must be str or None, not {}",
                    rt.type_name(value)
                );
                return Err(rt.raise(Exc::TypeError, message));
            };
            let text = text.to_string();
            let Ok(text) = CString::new(text) else {
                return Err(rt.raise(Exc::ValueError, "embedded null character"));
            };
            Some(text)
        }
    };
    let result = match locale {
        Some(name) => {
            set(category, &name).ok_or_else(|| locale_error(rt, "unsupported locale setting"))?
        }
        None => query(category).ok_or_else(|| locale_error(rt, "locale query failed"))?,
    };
    decode_locale(rt, &result)
}

/// A copied `struct lconv` string field.
fn field(pointer: *const c_char) -> Vec<u8> {
    if pointer.is_null() {
        return Vec::new();
    }
    // SAFETY: `localeconv` fields are NUL-terminated strings.
    unsafe { CStr::from_ptr(pointer) }.to_bytes().to_vec()
}

/// `copy_grouping`: the group sizes up to and including the 0 or `CHAR_MAX` terminator.
fn copy_grouping(rt: &mut Rt, grouping: &[u8]) -> PyResult<Value> {
    let result = list::from_slice(rt, &[])?;
    let items = Gc::<list::List>::downcast(result).expect("list");
    if grouping.is_empty() {
        return Ok(result);
    }
    let char_max = c_char::MAX as u8;
    for &size in grouping {
        let item = int::from_i64(rt, i64::from(size as c_char))?;
        list::append(rt, items, item)?;
        if size == char_max {
            return Ok(result);
        }
    }
    let terminator = int::from_i64(rt, 0)?;
    list::append(rt, items, terminator)?;
    Ok(result)
}

fn put(rt: &mut Rt, result: Value, key: &'static str, value: Value) -> PyResult<()> {
    let mapping = Gc::<dict::Dict>::downcast(result).expect("dict");
    let key = intern::intern_static(rt, key)?;
    dict::setitem(rt, mapping, key, value)
}

/// One-character ASCII (`locale_is_ascii`).
const fn is_single_ascii(text: &[u8]) -> bool {
    text.len() == 1 && text[0] <= 127
}

/// Not a single ASCII byte (the numeric test of `_Py_GetLocaleconvNumeric`).
fn needs_numeric_switch(text: &[u8]) -> bool {
    text.len() > 1 || text.first().is_some_and(|&byte| byte > 127)
}

fn localeconv(rt: &mut Rt, _: Value) -> PyResult<Value> {
    let result = dict::new(rt)?;
    // SAFETY: `localeconv` returns a pointer to the C library's current conversion table.
    let table = unsafe { &*libc::localeconv() };
    let monetary = [
        ("int_curr_symbol", field(table.int_curr_symbol)),
        ("currency_symbol", field(table.currency_symbol)),
        ("mon_decimal_point", field(table.mon_decimal_point)),
        ("mon_thousands_sep", field(table.mon_thousands_sep)),
    ];
    let mon_grouping = field(table.mon_grouping);
    let signs = [
        ("positive_sign", field(table.positive_sign)),
        ("negative_sign", field(table.negative_sign)),
    ];
    let numbers = [
        ("int_frac_digits", table.int_frac_digits),
        ("frac_digits", table.frac_digits),
        ("p_cs_precedes", table.p_cs_precedes),
        ("p_sep_by_space", table.p_sep_by_space),
        ("n_cs_precedes", table.n_cs_precedes),
        ("n_sep_by_space", table.n_sep_by_space),
        ("p_sign_posn", table.p_sign_posn),
        ("n_sign_posn", table.n_sign_posn),
    ];
    let decimal_point = field(table.decimal_point);
    let thousands_sep = field(table.thousands_sep);
    let grouping = field(table.grouping);

    let switch_monetary = monetary.iter().any(|(_, text)| !is_single_ascii(text));
    {
        let Ok(_switch) = CtypeSwitch::new(libc::LC_MONETARY, switch_monetary) else {
            return Err(rt.raise(Exc::RuntimeWarning, "failed to get LC_CTYPE locale"));
        };
        for (name, text) in &monetary {
            let value = decode_locale(rt, text)?;
            put(rt, result, name, value)?;
        }
    }
    let value = copy_grouping(rt, &mon_grouping)?;
    put(rt, result, "mon_grouping", value)?;
    for (name, text) in &signs {
        let value = decode_locale(rt, text)?;
        put(rt, result, name, value)?;
    }
    for (name, number) in numbers {
        let value = int::from_i64(rt, i64::from(number))?;
        put(rt, result, name, value)?;
    }
    let switch_numeric =
        needs_numeric_switch(&decimal_point) || needs_numeric_switch(&thousands_sep);
    {
        let Ok(_switch) = CtypeSwitch::new(libc::LC_NUMERIC, switch_numeric) else {
            return Err(rt.raise(Exc::RuntimeWarning, "failed to get LC_CTYPE locale"));
        };
        let value = decode_locale(rt, &decimal_point)?;
        put(rt, result, "decimal_point", value)?;
        let value = decode_locale(rt, &thousands_sep)?;
        put(rt, result, "thousands_sep", value)?;
    }
    let value = copy_grouping(rt, &grouping)?;
    put(rt, result, "grouping", value)?;
    Ok(result)
}

fn strcoll(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let left = wide_string(rt, args[0], "strcoll", "1 ")?;
    let right = wide_string(rt, args[1], "strcoll", "2 ")?;
    // SAFETY: both buffers are NUL-terminated wide strings.
    let order = unsafe { wcscoll(left.as_ptr().cast(), right.as_ptr().cast()) };
    int::from_i64(rt, i64::from(order))
}

fn strxfrm(rt: &mut Rt, _: Value, text: Value) -> PyResult<Value> {
    let source = wide_string(rt, text, "strxfrm", "")?;
    let mut buffer: Vec<i32> = vec![0; source.len()];
    set_errno(0);
    // SAFETY: `source` is NUL-terminated and `buffer` holds `buffer.len()` wide characters.
    let mut needed = unsafe {
        wcsxfrm(
            buffer.as_mut_ptr().cast(),
            source.as_ptr().cast(),
            buffer.len(),
        )
    };
    let error = errno();
    if error != 0 && error != libc::ERANGE {
        return Err(super::posix::fd::raise_errno(rt, error, Value::NONE));
    }
    if needed >= buffer.len() {
        buffer = vec![0; needed + 1];
        set_errno(0);
        // SAFETY: as above, with the capacity the first call reported.
        needed = unsafe {
            wcsxfrm(
                buffer.as_mut_ptr().cast(),
                source.as_ptr().cast(),
                buffer.len(),
            )
        };
        let error = errno();
        if error != 0 {
            return Err(super::posix::fd::raise_errno(rt, error, Value::NONE));
        }
    }
    let mut points = Vec::with_capacity(needed);
    for &wide in &buffer[..needed] {
        let point = wide as u32;
        if point > 0x10_FFFF {
            let message = format!("character U+{point:x} is not in range [U+0000; U+10ffff]");
            return Err(rt.raise(Exc::ValueError, message));
        }
        points.push(point);
    }
    string::from_code_points(rt, &points)
}

/// `langinfo_constants`: name, `nl_item` and the category whose locale decodes it.
const LANGINFO: &[(&str, libc::nl_item, c_int)] = &[
    ("DAY_1", libc::DAY_1, libc::LC_TIME),
    ("DAY_2", libc::DAY_2, libc::LC_TIME),
    ("DAY_3", libc::DAY_3, libc::LC_TIME),
    ("DAY_4", libc::DAY_4, libc::LC_TIME),
    ("DAY_5", libc::DAY_5, libc::LC_TIME),
    ("DAY_6", libc::DAY_6, libc::LC_TIME),
    ("DAY_7", libc::DAY_7, libc::LC_TIME),
    ("ABDAY_1", libc::ABDAY_1, libc::LC_TIME),
    ("ABDAY_2", libc::ABDAY_2, libc::LC_TIME),
    ("ABDAY_3", libc::ABDAY_3, libc::LC_TIME),
    ("ABDAY_4", libc::ABDAY_4, libc::LC_TIME),
    ("ABDAY_5", libc::ABDAY_5, libc::LC_TIME),
    ("ABDAY_6", libc::ABDAY_6, libc::LC_TIME),
    ("ABDAY_7", libc::ABDAY_7, libc::LC_TIME),
    ("MON_1", libc::MON_1, libc::LC_TIME),
    ("MON_2", libc::MON_2, libc::LC_TIME),
    ("MON_3", libc::MON_3, libc::LC_TIME),
    ("MON_4", libc::MON_4, libc::LC_TIME),
    ("MON_5", libc::MON_5, libc::LC_TIME),
    ("MON_6", libc::MON_6, libc::LC_TIME),
    ("MON_7", libc::MON_7, libc::LC_TIME),
    ("MON_8", libc::MON_8, libc::LC_TIME),
    ("MON_9", libc::MON_9, libc::LC_TIME),
    ("MON_10", libc::MON_10, libc::LC_TIME),
    ("MON_11", libc::MON_11, libc::LC_TIME),
    ("MON_12", libc::MON_12, libc::LC_TIME),
    ("ABMON_1", libc::ABMON_1, libc::LC_TIME),
    ("ABMON_2", libc::ABMON_2, libc::LC_TIME),
    ("ABMON_3", libc::ABMON_3, libc::LC_TIME),
    ("ABMON_4", libc::ABMON_4, libc::LC_TIME),
    ("ABMON_5", libc::ABMON_5, libc::LC_TIME),
    ("ABMON_6", libc::ABMON_6, libc::LC_TIME),
    ("ABMON_7", libc::ABMON_7, libc::LC_TIME),
    ("ABMON_8", libc::ABMON_8, libc::LC_TIME),
    ("ABMON_9", libc::ABMON_9, libc::LC_TIME),
    ("ABMON_10", libc::ABMON_10, libc::LC_TIME),
    ("ABMON_11", libc::ABMON_11, libc::LC_TIME),
    ("ABMON_12", libc::ABMON_12, libc::LC_TIME),
    ("RADIXCHAR", libc::RADIXCHAR, libc::LC_NUMERIC),
    ("THOUSEP", libc::THOUSEP, libc::LC_NUMERIC),
    ("CRNCYSTR", libc::CRNCYSTR, libc::LC_MONETARY),
    ("D_T_FMT", libc::D_T_FMT, libc::LC_TIME),
    ("D_FMT", libc::D_FMT, libc::LC_TIME),
    ("T_FMT", libc::T_FMT, libc::LC_TIME),
    ("AM_STR", libc::AM_STR, libc::LC_TIME),
    ("PM_STR", libc::PM_STR, libc::LC_TIME),
    ("CODESET", libc::CODESET, libc::LC_CTYPE),
    ("T_FMT_AMPM", libc::T_FMT_AMPM, libc::LC_TIME),
    ("ERA", libc::ERA, libc::LC_TIME),
    ("ERA_D_FMT", libc::ERA_D_FMT, libc::LC_TIME),
    ("ERA_D_T_FMT", libc::ERA_D_T_FMT, libc::LC_TIME),
    ("ERA_T_FMT", libc::ERA_T_FMT, libc::LC_TIME),
    ("ALT_DIGITS", libc::ALT_DIGITS, libc::LC_TIME),
    ("YESEXPR", libc::YESEXPR, libc::LC_MESSAGES),
    ("NOEXPR", libc::NOEXPR, libc::LC_MESSAGES),
];

/// `nl_langinfo(item)` copied; glibc's NUL-separated `ERA`/`ALT_DIGITS` lists become
/// `;`-separated, as `decode_strings` does.
fn langinfo_text(item: libc::nl_item) -> Vec<u8> {
    // SAFETY: `item` is one of the supported constants; the result is copied immediately.
    let result = unsafe { libc::nl_langinfo(item) };
    if result.is_null() {
        return Vec::new();
    }
    // SAFETY: a non-NULL `nl_langinfo` result is a NUL-terminated string.
    let text = unsafe { CStr::from_ptr(result) }.to_bytes().to_vec();
    #[cfg(target_env = "gnu")]
    if (item == libc::ALT_DIGITS || item == libc::ERA) && !text.is_empty() {
        let limit = if item == libc::ALT_DIGITS {
            100
        } else {
            usize::MAX
        };
        let mut parts = Vec::new();
        let mut offset = 0;
        while parts.len() < limit {
            // SAFETY: glibc terminates each entry with NUL and the list with an empty entry.
            let entry = unsafe { CStr::from_ptr(result.add(offset)) }.to_bytes();
            if entry.is_empty() {
                break;
            }
            offset += entry.len() + 1;
            parts.push(entry.to_vec());
        }
        return parts.join(&b';');
    }
    text
}

fn nl_langinfo(rt: &mut Rt, _: Value, key: Value) -> PyResult<Value> {
    let item = clinic::c_int(rt, key, 0)?;
    let Some(&(_, item, category)) = LANGINFO.iter().find(|(_, value, _)| *value == item) else {
        return Err(rt.raise(Exc::ValueError, "unsupported langinfo constant"));
    };
    let text = langinfo_text(item);
    let gnu_list = cfg!(target_env = "gnu") && (item == libc::ALT_DIGITS || item == libc::ERA);
    let wanted = category != libc::LC_CTYPE && !text.is_empty() && (gnu_list || !text.is_ascii());
    let Ok(_switch) = CtypeSwitch::new(category, wanted) else {
        return Err(rt.raise(Exc::RuntimeError, "failed to get LC_CTYPE locale"));
    };
    decode_locale(rt, &text)
}

/// The locale encoding (`_Py_GetLocaleEncodingObject`), for `TextIOWrapper` with
/// `encoding="locale"`, or no encoding outside UTF-8 mode. CPython sets `LC_CTYPE` from the
/// environment at startup; if `_locale` has not done so yet, this does it first.
pub(crate) fn locale_encoding(rt: &mut Rt) -> PyResult<Value> {
    // SAFETY: native functions run on the runtime embedded in a `VmThread`.
    let vm = unsafe { VmThread::from_rt(rt) };
    startup_locale(vm);
    getencoding(&mut vm.rt, Value::NONE)
}

/// CPython's `_Py_SetLocaleFromEnv(LC_CTYPE)` at startup, once per interpreter.
fn startup_locale(vm: &mut VmThread) {
    if vm.state(&STARTUP_LOCALE).is_unbound() {
        set(libc::LC_CTYPE, c"");
        vm.set_state(&STARTUP_LOCALE, Value::TRUE);
    }
}

/// `_Py_GetLocaleEncoding`: `nl_langinfo(CODESET)` whatever the UTF-8 mode, `utf-8` when it
/// is empty.
fn getencoding(rt: &mut Rt, _: Value) -> PyResult<Value> {
    let codeset = langinfo_text(libc::CODESET);
    if codeset.is_empty() {
        return intern::intern_static(rt, "utf-8");
    }
    decode_locale(rt, &codeset)
}

static FUNCTIONS: &[MethodDef] = &[
    MethodDef::method(
        "setlocale",
        NativeFn::Positional {
            min: 1,
            max: 2,
            f: setlocale,
        },
    )
    .with_doc(
        "setlocale($module, category, locale=None, /)\n--\n\nActivates/queries locale processing.",
    ),
    MethodDef::method("localeconv", NativeFn::NoArgs(localeconv)).with_doc(
        "localeconv($module, /)\n--\n\nReturns numeric and monetary locale-specific parameters.",
    ),
    MethodDef::method(
        "strcoll",
        NativeFn::Positional {
            min: 2,
            max: 2,
            f: strcoll,
        },
    )
    .with_doc("strcoll($module, os1, os2, /)\n--\n\nCompares two strings according to the locale."),
    MethodDef::method("strxfrm", NativeFn::OneArg(strxfrm)).with_doc(
        "strxfrm($module, string, /)\n--\n\nReturn a string that can be used as a key for locale-aware comparisons.",
    ),
    MethodDef::method("nl_langinfo", NativeFn::OneArg(nl_langinfo)).with_doc(
        "nl_langinfo($module, key, /)\n--\n\nReturn the value for the locale information associated with key.",
    ),
    MethodDef::method("getencoding", NativeFn::NoArgs(getencoding))
        .with_doc("getencoding($module, /)\n--\n\nGet the current locale encoding."),
];

/// Creates `_locale`, the C-library layer under the `locale` module.
pub fn init(vm: &mut VmThread) -> PyResult<Value> {
    startup_locale(vm);
    let module = crate::module::new(vm, "_locale")?;
    let doc = string::from_str(&mut vm.rt, "Support for POSIX locales.")?;
    crate::module::add(vm, module, "__doc__", doc)?;
    for def in FUNCTIONS {
        crate::module::native(&mut vm.rt, module, def)?;
    }
    let categories = [
        ("LC_CTYPE", libc::LC_CTYPE),
        ("LC_TIME", libc::LC_TIME),
        ("LC_COLLATE", libc::LC_COLLATE),
        ("LC_MONETARY", libc::LC_MONETARY),
        ("LC_MESSAGES", libc::LC_MESSAGES),
        ("LC_NUMERIC", libc::LC_NUMERIC),
        ("LC_ALL", libc::LC_ALL),
        ("CHAR_MAX", c_int::from(c_char::MAX)),
    ];
    for (name, value) in categories {
        let value = int::from_i64(&mut vm.rt, i64::from(value))?;
        crate::module::add(vm, module, name, value)?;
    }
    let error = new_error(vm)?;
    vm.set_state(&ERROR, error);
    crate::module::add(vm, module, "Error", error)?;
    for &(name, item, _) in LANGINFO {
        let value = int::from_i64(&mut vm.rt, i64::from(item))?;
        crate::module::add(vm, module, name, value)?;
    }
    Ok(module)
}

/// `PyErr_NewException("locale.Error", NULL, NULL)`.
fn new_error(vm: &mut VmThread) -> PyResult<Value> {
    let base = vm.rt.ty(BuiltinType::Exception).value(&vm.rt);
    let bases = tuple::from_slice(&mut vm.rt, &[base])?;
    let namespace = dict::new(&mut vm.rt)?;
    let entries = Gc::<dict::Dict>::downcast(namespace).expect("namespace");
    let key = intern::intern_static(&mut vm.rt, "__module__")?;
    let module_name = intern::intern_static(&mut vm.rt, "locale")?;
    dict::setitem(&mut vm.rt, entries, key, module_name)?;
    let name = intern::intern_static(&mut vm.rt, "Error")?;
    let metaclass = vm.rt.ty(BuiltinType::Type).value(&vm.rt);
    vm.rt.call(metaclass, &[name, bases, namespace])
}
