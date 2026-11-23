//! `Intl` (ECMA-402) over ICU4C (ADR 0186).
//!
//! The JS side (`lib/ts/internal/intl.ts` and `lib/ts/internal/intl/*.ts`) ports
//! JavaScriptCore's `Intl*` classes: option reading, locale negotiation, resolved options and
//! the class shapes. Everything that needs ICU goes through the `internal:icu` module built
//! here: one dict of natives, each a thin call into ICU's C API with the arguments JSC passes,
//! so the output is ICU's own. Natives take primitives the JS side has already converted
//! (strings, numbers, booleans and ICU objects), never run guest code, and answer `undefined`
//! when ICU reports a failure, leaving the error and its message to the JS side, which knows
//! JSC's wording at each call site.
//!
//! ICU objects (`UNumberFormatter*`, `UCollator*`, …) live in [`Icu`] payloads of one native
//! class, `js.IcuObject`, closed when collected. Every native has a typed entry
//! (ADR 0184) over boxed `Value` arguments, declared by [`natives!`].

mod case_mapping;
mod collator;
mod date_time_format;
mod display_names;
mod duration_format;
mod list_format;
mod locale;
mod locale_object;
mod number_format;
mod plural_rules;
mod relative_time_format;
mod segmenter;
pub(crate) mod time_zone;

use std::ffi::CString;

use abi::Value;
use objects::dict::{self, Dict};
use objects::native::{self, NativeObject};
use objects::string::{self, Str};
use objects::{BuiltinType, Gc, PyResult, Rt, TypeFlags, list, typeops};

use super::{add_natives, from_utf16, new_str, type_error, type_rt, utf16_units, vm_of};
use crate::VmThread;
use crate::registry::{StateKey, TypeKey};

pub(crate) use case_mapping::to_locale_case;
pub(crate) use collator::locale_compare;
pub(crate) use locale::{default_locale, icu_versions};

/// The native class of every ICU object payload.
static ICU_OBJECT_TYPE: TypeKey = TypeKey::new("js.IcuObject");
/// The cached `internal:icu` dict.
static MODULE: StateKey = StateKey::new("js.library.icu");

/// Defines a slice of `internal:icu` natives, each with its typed entry (ADR 0184).
///
/// `"name" => body(a, b, …)` declares a native whose boxed body is
/// `body(rt, this, args) -> PyResult<Value>`; the typed entry receives exactly the listed
/// arguments as boxed `Value`s and runs the same body. Effects default to reading, allocating
/// and raising (`READS | ALLOCATES | THROWS`); `: EFFECTS` overrides them.
macro_rules! natives {
    ($($js:literal => $body:ident($($arg:ident),*) $(: $effects:expr)?;)*) => {
        &[$({
            /// The typed entry: the boxed body over the same arguments.
            ///
            /// # Safety
            /// `th` is the running thread, with the caller's instruction published.
            unsafe extern "C" fn entry(th: *mut abi::Thread, $($arg: abi::Value),*) -> u64 {
                // SAFETY: compiled code calls typed entries with the running thread.
                let rt = unsafe { objects::Rt::from_thread(th) };
                objects::to_abi($body(rt, abi::Value::UNDEFINED, &[$($arg),*]))
            }
            static SIG: objects::NativeSig = objects::NativeSig {
                entry: entry as *const (),
                thread: true,
                args: &[$({ let _ = stringify!($arg); objects::SigArg::Value }),*],
                ret: objects::SigRet::Value,
                effects: $crate::js_runtime::intl::natives!(@effects $($effects)?),
            };
            objects::MethodDef::method(
                $js,
                objects::NativeFn::Positional { min: 0, max: objects::NativeFn::VARARGS, f: $body },
            )
            .with_sig(&SIG)
        }),*]
    };
    (@effects) => {
        objects::SigEffects::READS.union(objects::SigEffects::ALLOCATES).union(objects::SigEffects::THROWS)
    };
    (@effects $effects:expr) => {
        $effects
    };
}
pub(crate) use natives;

/// The `internal:icu` module: every native of every `Intl` component.
///
/// # Errors
/// Allocation failures.
pub(super) fn module(vm: &mut VmThread) -> PyResult<Value> {
    let cached = vm.state(&MODULE);
    if !cached.is_unbound() {
        return Ok(cached);
    }
    ensure_type(&mut vm.rt)?;
    abi::rooted(vm, 1, |vm, roots| {
        let value = dict::new(&mut vm.rt)?;
        roots.set(0, value);
        let target = Gc::<Dict>::exact(value).expect("fresh dict");
        for functions in [
            locale::FUNCTIONS,
            locale_object::FUNCTIONS,
            time_zone::FUNCTIONS,
            case_mapping::FUNCTIONS,
            collator::FUNCTIONS,
            segmenter::FUNCTIONS,
            number_format::FUNCTIONS,
            plural_rules::FUNCTIONS,
            duration_format::FUNCTIONS,
            date_time_format::FUNCTIONS,
            display_names::FUNCTIONS,
            list_format::FUNCTIONS,
            relative_time_format::FUNCTIONS,
        ] {
            add_natives(&mut vm.rt, target, functions)?;
        }
        vm.set_state(&MODULE, value);
        Ok(value)
    })
}

/// Calls the function `export` of the library module `specifier` (an `internal:intl/…`
/// component) with `this` undefined: how the locale-sensitive methods of other built-ins
/// (`Date.prototype.toLocaleString`, `String.prototype.localeCompare`, …) reach `Intl`, as
/// JSC's do through its `Intl*` classes.
///
/// # Errors
/// Loading failures and whatever the function throws.
pub(crate) fn call_export(rt: &mut Rt, specifier: &'static str, export: &'static str, args: &[Value]) -> PyResult<Value> {
    let module = super::library::load(vm_of(rt), specifier)?;
    let key = super::name(rt, export)?;
    let function = objects::attribute::getattr(rt, module, key)?;
    super::call_this(rt, function, Value::UNDEFINED, args)
}

/// Creates `js.IcuObject` once.
fn ensure_type(rt: &mut Rt) -> PyResult<()> {
    if type_rt(rt, &ICU_OBJECT_TYPE).is_some() {
        return Ok(());
    }
    let base = rt.ty(BuiltinType::Object);
    let ty = typeops::new_static_type(
        rt,
        &typeops::StaticTypeSpec {
            name: "IcuObject",
            module: "js",
            doc: None,
            layout: native::layout(0),
            flags: TypeFlags::NONE,
            methods: &[],
        },
        &[base],
    )?;
    vm_of(rt).register_type(&ICU_OBJECT_TYPE, ty);
    Ok(())
}

// ---------------------------------------------------------------------------------------
// ICU objects.
// ---------------------------------------------------------------------------------------

/// An ICU object type: how to close it and roughly how much memory it holds (JSC's
/// `estimated*Size` figures, charged to the heap so collections keep pace).
pub(super) trait Kind: 'static {
    /// The ICU `*_close` function.
    const CLOSE: unsafe extern "C" fn(*mut Self);
    /// Bytes to charge to the heap while the object lives.
    const BYTES: usize;
}

/// The payload owning one ICU object.
pub(super) struct Icu<T: Kind>(icu::Owned<T>);

// SAFETY: the payload holds no GC references; dropping it only closes the ICU object, which
// runs no guest code and allocates nothing on the GC heap.
unsafe impl<T: Kind> NativeObject for Icu<T> {
    fn external_bytes(&self) -> usize {
        T::BYTES
    }
}

/// Wraps a fresh ICU object: `undefined` when `pointer` is null (its constructor failed).
///
/// # Safety
/// `pointer` is null or a live object of type `T` owned by no one else.
pub(super) unsafe fn wrap<T: Kind>(rt: &mut Rt, pointer: *mut T) -> PyResult<Value> {
    // SAFETY: the caller hands over a live (or null) object `T::CLOSE` frees.
    let owned = unsafe { icu::Owned::new(pointer, T::CLOSE) };
    if owned.is_null() {
        return Ok(Value::UNDEFINED);
    }
    alloc(rt, Icu(owned))
}

/// The ICU object of type `T` in `value`; a `TypeError` for anything else.
pub(super) fn object<T: Kind>(rt: &mut Rt, value: Value) -> PyResult<*mut T> {
    match native::get::<Icu<T>>(&value) {
        Some(payload) => Ok(payload.0.get()),
        None => Err(type_error(rt, "internal:icu: wrong ICU object")),
    }
}

/// Allocates a payload of `js.IcuObject` (for components whose ICU objects carry more state
/// than [`Icu`], such as a break iterator and the text it walks).
pub(super) fn alloc<T: NativeObject>(rt: &mut Rt, payload: T) -> PyResult<Value> {
    ensure_type(rt)?;
    let ty = type_rt(rt, &ICU_OBJECT_TYPE).expect("js.IcuObject was just registered");
    native::alloc(rt, ty, payload)
}

/// The payload of type `T` in `value`; a `TypeError` for anything else.
pub(super) fn payload<'a, T: NativeObject>(rt: &mut Rt, value: &'a Value) -> PyResult<&'a T> {
    native::get::<T>(value).ok_or_else(|| type_error(rt, "internal:icu: wrong ICU object"))
}

macro_rules! kinds {
    ($($ty:ident => $close:ident, $bytes:expr;)*) => {
        $(impl Kind for icu::$ty {
            const CLOSE: unsafe extern "C" fn(*mut Self) = icu::$close;
            const BYTES: usize = $bytes;
        })*
    };
}

// Sizes as JSC estimates them (`estimated*Size` in its `Intl*.cpp`).
kinds! {
    UBreakIterator => ubrk_close, 0;
    UCalendar => ucal_close, 0;
    UCollator => ucol_close, 0;
    UDateFormat => udat_close, 0;
    UDateIntervalFormat => udtitvfmt_close, 0;
    UDateTimePatternGenerator => udatpg_close, 0;
    UListFormatter => ulistfmt_close, 0;
    ULocaleDisplayNames => uldn_close, 0;
    UNumberFormat => unum_close, 0;
    UNumberFormatter => unumf_close, 5 * 1024;
    UNumberRangeFormatter => unumrf_close, 5 * 1024;
    UPluralRules => uplrules_close, 5 * 1024;
    URelativeDateTimeFormatter => ureldatefmt_close, 0;
}

// ---------------------------------------------------------------------------------------
// Arguments.
// ---------------------------------------------------------------------------------------

/// Positional argument `index`, or `undefined`.
pub(super) fn arg(args: &[Value], index: usize) -> Value {
    args.get(index).copied().unwrap_or(Value::UNDEFINED)
}

/// A string argument as UTF-16.
pub(super) fn text(rt: &mut Rt, value: Value) -> PyResult<Vec<u16>> {
    match Gc::<Str>::exact(value) {
        Some(text) => Ok(utf16_units(text)),
        None => Err(type_error(rt, "internal:icu: expected a string")),
    }
}

/// A string argument as Rust text (locale tags, skeletons, keywords: ASCII by construction).
pub(super) fn rust(rt: &mut Rt, value: Value) -> PyResult<String> {
    match Gc::<Str>::exact(value) {
        Some(text) => Ok(super::rust_text(text)),
        None => Err(type_error(rt, "internal:icu: expected a string")),
    }
}

/// A string argument as a NUL-terminated C string (locale IDs and keywords).
pub(super) fn c_string(rt: &mut Rt, value: Value) -> PyResult<CString> {
    let text = rust(rt, value)?;
    CString::new(text).map_err(|_| type_error(rt, "internal:icu: string contains NUL"))
}

/// A number argument.
pub(super) fn number(rt: &mut Rt, value: Value) -> PyResult<f64> {
    if value.is_int() {
        return Ok(value.as_int() as f64);
    }
    if value.is_float() {
        return Ok(value.as_f64());
    }
    Err(type_error(rt, "internal:icu: expected a number"))
}

/// An integral number argument as `i32` (saturating).
pub(super) fn int(rt: &mut Rt, value: Value) -> PyResult<i32> {
    let number = number(rt, value)?;
    Ok(number as i32)
}

/// A boolean argument (`true` only for the boolean `true`).
pub(super) fn flag(value: Value) -> bool {
    value == Value::TRUE
}

// ---------------------------------------------------------------------------------------
// Results.
// ---------------------------------------------------------------------------------------

/// A string result from UTF-16.
pub(super) fn string(rt: &mut Rt, units: &[u16]) -> PyResult<Value> {
    from_utf16(rt, units)
}

/// A string result from Rust text.
pub(super) fn str_value(rt: &mut Rt, text: &str) -> PyResult<Value> {
    new_str(rt, text)
}

/// A string result from ICU `char` text (Latin-1 by contract: ASCII in practice).
pub(super) fn latin1(rt: &mut Rt, bytes: &[u8]) -> PyResult<Value> {
    string::from_latin1(rt, bytes)
}

/// A UTF-16 result of a buffer-producing call, or `undefined` when ICU fails.
pub(super) fn filled(rt: &mut Rt, result: Result<Vec<u16>, icu::UErrorCode>) -> PyResult<Value> {
    match result {
        Ok(units) => string(rt, &units),
        Err(_) => Ok(Value::UNDEFINED),
    }
}

/// An array of strings.
pub(super) fn strings<S: AsRef<str>>(rt: &mut Rt, items: &[S]) -> PyResult<Value> {
    abi::rooted(rt, 1, |rt, roots| {
        let out = list::with_capacity(rt, items.len())?;
        roots.set(0, out.value(rt));
        for item in items {
            let value = new_str(rt, item.as_ref())?;
            list::append(rt, out, value)?;
        }
        Ok(out.value(rt))
    })
}

/// An array of numbers (field positions: `[field, start, end, …]` flattened by callers).
pub(super) fn ints(rt: &mut Rt, items: &[i32]) -> PyResult<Value> {
    let values: Vec<Value> = items.iter().map(|&item| super::int_value(i64::from(item))).collect();
    list::from_slice(rt, &values)
}

/// An array of arbitrary values built by the caller (rooted while building).
pub(super) fn array(rt: &mut Rt, items: &[Value]) -> PyResult<Value> {
    list::from_slice(rt, items)
}
