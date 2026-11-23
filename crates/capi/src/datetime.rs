//! `datetime.h`: the `datetime.datetime_CAPI` capsule (`PyDateTime_IMPORT`) over x2's
//! `datetime` classes, and the CPython struct layout of date, datetime, time and timedelta
//! mirrors, which the header's field macros (`PyDateTime_GET_YEAR`, …) read.
//!
//! The capsule's type pointers are the type bridge's C objects of `datetime.date`,
//! `datetime.datetime`, `datetime.time`, `datetime.timedelta` and `datetime.tzinfo` (rooted, so
//! they stay bound), so `PyDate_Check` and friends work through `PyObject_TypeCheck`. The
//! constructors call the classes (CPython's argument checks and messages come from them).
//! Mirrors of instances (subclasses included) have the `MirrorKind::DateTime` kind and carry
//! the CPython fields, filled once from the instance's slots: the objects are immutable.
//!
//! The capsule is installed on the `datetime` module at `capi::init` when the module is
//! already imported, else by `PyCapsule_Import("datetime.datetime_CAPI")` (capsule.rs).

#![expect(non_snake_case, reason = "CPython C API names")]

use core::ffi::{c_char, c_int, c_void};
use core::ptr::null_mut;

use abi::Value;
use objects::{Gc, PyResult, Rt, Type, attribute, attrs, call, container, int, intern, mro, tuple};

use crate::datetime_fields;
use crate::ffi::{Py_hash_t, PyObject, PyTypeObject};
use crate::mirror::{self, KindOps, MirrorFlags, MirrorKind};
use crate::refcnt;

/// `PyDateTime_CAPI` (CPython 3.15 `Include/datetime.h`).
#[repr(C)]
pub struct PyDateTime_CAPI {
    /// `datetime.date`.
    pub DateType: *mut PyTypeObject,
    /// `datetime.datetime`.
    pub DateTimeType: *mut PyTypeObject,
    /// `datetime.time`.
    pub TimeType: *mut PyTypeObject,
    /// `datetime.timedelta`.
    pub DeltaType: *mut PyTypeObject,
    /// `datetime.tzinfo`.
    pub TZInfoType: *mut PyTypeObject,
    /// `datetime.timezone.utc`.
    pub TimeZone_UTC: *mut PyObject,
    /// `type(year, month, day)`.
    pub Date_FromDate:
        Option<unsafe extern "C" fn(c_int, c_int, c_int, *mut PyTypeObject) -> *mut PyObject>,
    /// `type(year, month, day, hour, minute, second, usecond, tzinfo)`.
    pub DateTime_FromDateAndTime: Option<
        unsafe extern "C" fn(
            c_int,
            c_int,
            c_int,
            c_int,
            c_int,
            c_int,
            c_int,
            *mut PyObject,
            *mut PyTypeObject,
        ) -> *mut PyObject,
    >,
    /// `type(hour, minute, second, usecond, tzinfo)`.
    pub Time_FromTime: Option<
        unsafe extern "C" fn(
            c_int,
            c_int,
            c_int,
            c_int,
            *mut PyObject,
            *mut PyTypeObject,
        ) -> *mut PyObject,
    >,
    /// `type(days, seconds, useconds)` (always normalized).
    pub Delta_FromDelta: Option<
        unsafe extern "C" fn(c_int, c_int, c_int, c_int, *mut PyTypeObject) -> *mut PyObject,
    >,
    /// `timezone(offset[, name])`.
    pub TimeZone_FromTimeZone:
        Option<unsafe extern "C" fn(*mut PyObject, *mut PyObject) -> *mut PyObject>,
    /// `cls.fromtimestamp(*args, **kwargs)`.
    pub DateTime_FromTimestamp:
        Option<unsafe extern "C" fn(*mut PyObject, *mut PyObject, *mut PyObject) -> *mut PyObject>,
    /// `cls.fromtimestamp(*args)`.
    pub Date_FromTimestamp:
        Option<unsafe extern "C" fn(*mut PyObject, *mut PyObject) -> *mut PyObject>,
    /// [`Self::DateTime_FromDateAndTime`] with `fold`.
    pub DateTime_FromDateAndTimeAndFold: Option<
        unsafe extern "C" fn(
            c_int,
            c_int,
            c_int,
            c_int,
            c_int,
            c_int,
            c_int,
            *mut PyObject,
            c_int,
            *mut PyTypeObject,
        ) -> *mut PyObject,
    >,
    /// [`Self::Time_FromTime`] with `fold`.
    pub Time_FromTimeAndFold: Option<
        unsafe extern "C" fn(
            c_int,
            c_int,
            c_int,
            c_int,
            *mut PyObject,
            c_int,
            *mut PyTypeObject,
        ) -> *mut PyObject,
    >,
}

impl PyDateTime_CAPI {
    /// The table before installation.
    const EMPTY: Self = Self {
        DateType: null_mut(),
        DateTimeType: null_mut(),
        TimeType: null_mut(),
        DeltaType: null_mut(),
        TZInfoType: null_mut(),
        TimeZone_UTC: null_mut(),
        Date_FromDate: None,
        DateTime_FromDateAndTime: None,
        Time_FromTime: None,
        Delta_FromDelta: None,
        TimeZone_FromTimeZone: None,
        DateTime_FromTimestamp: None,
        Date_FromTimestamp: None,
        DateTime_FromDateAndTimeAndFold: None,
        Time_FromTimeAndFold: None,
    };
}

/// The table the capsule points to (C reads it through `PyDateTimeAPI`).
static mut CAPI: PyDateTime_CAPI = PyDateTime_CAPI::EMPTY;

/// The C object of `datetime.timezone` (a kept reference), for `TimeZone_FromTimeZone`.
static mut TIMEZONE: *mut PyObject = null_mut();

/// `PyDateTime_Date`.
#[repr(C)]
struct DateObject {
    ob_base: PyObject,
    hashcode: Py_hash_t,
    hastzinfo: c_char,
    data: [u8; 4],
}

/// `PyDateTime_DateTime`.
#[repr(C)]
struct DateTimeObject {
    ob_base: PyObject,
    hashcode: Py_hash_t,
    hastzinfo: c_char,
    data: [u8; 10],
    fold: u8,
    tzinfo: *mut PyObject,
}

/// `PyDateTime_Time`.
#[repr(C)]
struct TimeObject {
    ob_base: PyObject,
    hashcode: Py_hash_t,
    hastzinfo: c_char,
    data: [u8; 6],
    fold: u8,
    tzinfo: *mut PyObject,
}

/// `PyDateTime_Delta`.
#[repr(C)]
struct DeltaObject {
    ob_base: PyObject,
    hashcode: Py_hash_t,
    days: c_int,
    seconds: c_int,
    microseconds: c_int,
}

const _: () = {
    assert!(size_of::<DateObject>() == 32);
    assert!(size_of::<DateTimeObject>() == 48);
    assert!(core::mem::offset_of!(DateTimeObject, tzinfo) == 40);
    assert!(size_of::<TimeObject>() == 40);
    assert!(core::mem::offset_of!(TimeObject, tzinfo) == 32);
    assert!(size_of::<DeltaObject>() == 40);
};

/// Which CPython struct a datetime mirror has.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
enum Category {
    Date = 1,
    DateTime = 2,
    Time = 3,
    Delta = 4,
}

/// True when `ty` derives from the installed C type `tp` (null before installation).
fn derives(ty: Gc<Type>, tp: *mut PyTypeObject) -> bool {
    if tp.is_null() {
        return false;
    }
    // SAFETY: a non-null table entry is a bound, rooted type object.
    unsafe { mirror::type_of_c(tp) }.is_some_and(|base| mro::is_subtype(ty, base))
}

/// The datetime struct instances of `ty` have, if any.
fn category(ty: Gc<Type>) -> Option<Category> {
    // SAFETY: the table is written only by `init`/`install` on the interpreter thread.
    let (date, date_time, time, delta) = unsafe {
        let capi = &raw const CAPI;
        (
            (*capi).DateType,
            (*capi).DateTimeType,
            (*capi).TimeType,
            (*capi).DeltaType,
        )
    };
    if derives(ty, date_time) {
        Some(Category::DateTime)
    } else if derives(ty, date) {
        Some(Category::Date)
    } else if derives(ty, time) {
        Some(Category::Time)
    } else if derives(ty, delta) {
        Some(Category::Delta)
    } else {
        None
    }
}

/// True when instances of `ty` get [`MirrorKind::DateTime`] mirrors (`mirror::kind_of`).
pub fn is_instance(ty: Gc<Type>) -> bool {
    category(ty).is_some()
}

/// The struct of a datetime mirror, from its type: the mirror keeps nothing after the CPython
/// struct, where a C subtype's fields start (pandas' `_Timestamp`).
///
/// # Safety
/// `op` is a valid object.
unsafe fn category_of(op: *mut PyObject) -> Option<Category> {
    // SAFETY: a valid object has a valid type (caller contract).
    unsafe { mirror::type_of_c((*op).ob_type) }.and_then(category)
}

/// Size of a datetime mirror: its CPython struct (a C subtype's own size is the larger one
/// `mirror::create` takes).
fn datetime_size(rt: &Rt, value: Value) -> usize {
    match category(rt.type_of(value)) {
        Some(Category::Date) => size_of::<DateObject>(),
        Some(Category::Time) => size_of::<TimeObject>(),
        Some(Category::Delta) => size_of::<DeltaObject>(),
        Some(Category::DateTime) | None => size_of::<DateTimeObject>(),
    }
}

/// Records `fold` as the value the mirror's `fold` field was last filled or synced with.
///
/// # Safety
/// `op` is a headed mirror.
unsafe fn set_synced_fold(op: *mut PyObject, fold: u8) {
    // SAFETY: a headed mirror (caller contract).
    unsafe {
        let head = mirror::head(op);
        if fold == 0 {
            (*head).flags &= !MirrorFlags::KIND_BIT;
        } else {
            (*head).flags |= MirrorFlags::KIND_BIT;
        }
    }
}

/// Slot `name` of `value` as a C int (0 when unset or not an int).
fn int_slot(rt: &mut Rt, value: Value, name: &'static str) -> PyResult<i64> {
    let key = intern::intern_static(rt, name)?;
    let slot = attrs::generic_getattr(rt, value, key)?.unwrap_or(Value::NONE);
    Ok(int::to_i64(slot).unwrap_or(0))
}

/// The `tzinfo` field of `value` as an owned C reference, null for `None`.
///
/// # Safety
/// After [`crate::init`].
unsafe fn tzinfo_slot(rt: &mut Rt, value: Value) -> PyResult<*mut PyObject> {
    let key = intern::intern_static(rt, datetime_fields::TZINFO)?;
    let tzinfo = attrs::generic_getattr(rt, value, key)?.unwrap_or(Value::NONE);
    if tzinfo.is_none() {
        return Ok(null_mut());
    }
    // SAFETY: forwarded caller contract.
    unsafe { mirror::try_new_ref(rt, tzinfo) }
}

/// The three bytes of a microsecond count, most significant first.
const fn micro_bytes(us: i64) -> [u8; 3] {
    [(us >> 16) as u8, (us >> 8) as u8, us as u8]
}

/// Fills the CPython fields of a fresh datetime mirror from the instance's slots.
///
/// # Safety
/// `op` is a fresh mirror of `value` of at least [`datetime_size`] bytes (`KindOps` contract).
unsafe fn datetime_init(rt: &mut Rt, op: *mut PyObject, value: Value) -> PyResult<()> {
    let Some(kind) = category(rt.type_of(value)) else {
        return Ok(());
    };
    match kind {
        Category::Date | Category::DateTime => {
            let (year, month, day) = (
                int_slot(rt, value, datetime_fields::YEAR)?,
                int_slot(rt, value, datetime_fields::MONTH)?,
                int_slot(rt, value, datetime_fields::DAY)?,
            );
            let date = [(year >> 8) as u8, year as u8, month as u8, day as u8];
            if kind == Category::Date {
                let fields = op.cast::<DateObject>();
                // SAFETY: a Date mirror is at least a `PyDateTime_Date`.
                unsafe {
                    (*fields).hashcode = -1;
                    (*fields).data = date;
                }
                return Ok(());
            }
            let (hour, minute, second, us, fold) = (
                int_slot(rt, value, datetime_fields::HOUR)?,
                int_slot(rt, value, datetime_fields::MINUTE)?,
                int_slot(rt, value, datetime_fields::SECOND)?,
                int_slot(rt, value, datetime_fields::MICROSECOND)?,
                int_slot(rt, value, datetime_fields::FOLD)?,
            );
            // SAFETY: after init.
            let tzinfo = unsafe { tzinfo_slot(rt, value) }?;
            let [u0, u1, u2] = micro_bytes(us);
            let fields = op.cast::<DateTimeObject>();
            // SAFETY: a DateTime mirror is at least a `PyDateTime_DateTime`.
            unsafe {
                (*fields).hashcode = -1;
                (*fields).hastzinfo = c_char::from(!tzinfo.is_null());
                (*fields).data = [
                    date[0],
                    date[1],
                    date[2],
                    date[3],
                    hour as u8,
                    minute as u8,
                    second as u8,
                    u0,
                    u1,
                    u2,
                ];
                (*fields).fold = fold as u8;
                (*fields).tzinfo = tzinfo;
                set_synced_fold(op, fold as u8);
            }
        }
        Category::Time => {
            let (hour, minute, second, us, fold) = (
                int_slot(rt, value, datetime_fields::HOUR)?,
                int_slot(rt, value, datetime_fields::MINUTE)?,
                int_slot(rt, value, datetime_fields::SECOND)?,
                int_slot(rt, value, datetime_fields::MICROSECOND)?,
                int_slot(rt, value, datetime_fields::FOLD)?,
            );
            // SAFETY: after init.
            let tzinfo = unsafe { tzinfo_slot(rt, value) }?;
            let [u0, u1, u2] = micro_bytes(us);
            let fields = op.cast::<TimeObject>();
            // SAFETY: a Time mirror is at least a `PyDateTime_Time`.
            unsafe {
                (*fields).hashcode = -1;
                (*fields).hastzinfo = c_char::from(!tzinfo.is_null());
                (*fields).data = [hour as u8, minute as u8, second as u8, u0, u1, u2];
                (*fields).fold = fold as u8;
                (*fields).tzinfo = tzinfo;
                set_synced_fold(op, fold as u8);
            }
        }
        Category::Delta => {
            let (days, seconds, us) = (
                int_slot(rt, value, datetime_fields::DAYS)?,
                int_slot(rt, value, datetime_fields::SECONDS)?,
                int_slot(rt, value, datetime_fields::MICROSECONDS)?,
            );
            let fields = op.cast::<DeltaObject>();
            // SAFETY: a Delta mirror is at least a `PyDateTime_Delta`.
            unsafe {
                (*fields).hashcode = -1;
                (*fields).days = days as c_int;
                (*fields).seconds = seconds as c_int;
                (*fields).microseconds = us as c_int;
            }
        }
    }
    Ok(())
}

/// Carries a C write to the `fold` field of a bound datetime or time mirror over to the
/// instance (its `fold` field set, the cached hash reset), when the object crosses back into
/// Python (`mirror::value`).
///
/// CPython's C code sets `fold` on a datetime it has just created (`_zoneinfo`'s `fromutc`
/// on the result of `dt + utcoff`); the other fields are never written after creation.
///
/// # Safety
/// `op` is a bound mirror of kind [`MirrorKind::DateTime`] whose value is `value`.
pub unsafe fn sync(rt: &mut Rt, op: *mut PyObject, value: Value) -> PyResult<()> {
    // SAFETY: the struct matches the category of the mirror's type (`datetime_init`).
    let fold = unsafe {
        match category_of(op) {
            Some(Category::DateTime) => (*op.cast::<DateTimeObject>()).fold,
            Some(Category::Time) => (*op.cast::<TimeObject>()).fold,
            _ => return Ok(()),
        }
    };
    // SAFETY: a bound mirror is headed.
    let synced = u8::from(unsafe { mirror::flags_of(op) } & MirrorFlags::KIND_BIT != 0);
    if synced == fold {
        return Ok(());
    }
    // SAFETY: as above.
    unsafe { set_synced_fold(op, fold) };
    let fold_key = intern::intern_static(rt, datetime_fields::FOLD)?;
    let fold_value = int::from_i64(rt, i64::from(fold))?;
    attrs::generic_setattr(rt, value, fold_key, Some(fold_value))?;
    let hash_key = intern::intern_static(rt, datetime_fields::HASHCODE)?;
    let unset = int::from_i64(rt, -1)?;
    attrs::generic_setattr(rt, value, hash_key, Some(unset))
}

/// Visits the reference a datetime or time mirror owns (`tzinfo`), for the C API's cycle
/// detection (`cycles::owned`).
///
/// # Safety
/// `op` is a `DateTime` mirror.
pub unsafe fn visit_owned(op: *mut PyObject, f: &mut dyn FnMut(*mut PyObject)) {
    // SAFETY: the struct matches the category of the mirror's type (`datetime_init`); the
    // field is null or an owned reference.
    let tzinfo = unsafe {
        match category_of(op) {
            Some(Category::DateTime) => (*op.cast::<DateTimeObject>()).tzinfo,
            Some(Category::Time) => (*op.cast::<TimeObject>()).tzinfo,
            _ => return,
        }
    };
    if !tzinfo.is_null() {
        f(tzinfo);
    }
}

/// Releases the `tzinfo` reference of a datetime or time mirror.
///
/// # Safety
/// `op` is a datetime mirror being released (`KindOps` contract).
unsafe fn datetime_clear(_rt: &mut Rt, op: *mut PyObject) {
    // SAFETY: the struct matches the category of the mirror's type (`datetime_init`); the
    // field is null or an owned reference.
    unsafe {
        let field = match category_of(op) {
            Some(Category::DateTime) => &raw mut (*op.cast::<DateTimeObject>()).tzinfo,
            Some(Category::Time) => &raw mut (*op.cast::<TimeObject>()).tzinfo,
            _ => return,
        };
        let tzinfo = field.read();
        field.write(null_mut());
        refcnt::xdecref(tzinfo);
    }
}

/// The operations of [`MirrorKind::DateTime`].
static DATETIME_OPS: KindOps = KindOps {
    size: datetime_size,
    init: datetime_init,
    bind: None,
    refresh: None,
    clear: Some(datetime_clear),
    live_size: None,
    set_live_size: None,
};

/// Registers the datetime mirror kind, forgets a previous interpreter's table, and installs
/// the capsule when `datetime` is already imported (`docs/contracts/capi.md` §3.2).
///
/// Never fails: without `sys.modules` (an interpreter without builtins), without `datetime`,
/// or when installing fails, nothing is installed and nothing stays pending;
/// `PyCapsule_Import("datetime.datetime_CAPI")` installs the capsule later.
pub fn init(rt: &mut Rt) {
    // SAFETY: called by `crate::init` on the interpreter thread; nothing reads the table
    // while it is reset.
    unsafe {
        mirror::register_kind(MirrorKind::DateTime, &DATETIME_OPS);
        // The table and the kept type are per interpreter (ADR 0113).
        crate::binding::region((&raw mut CAPI).cast(), size_of::<PyDateTime_CAPI>(), false);
        crate::binding::region(
            (&raw mut TIMEZONE).cast(),
            size_of::<*mut PyObject>(),
            false,
        );
        (&raw mut CAPI).write(PyDateTime_CAPI::EMPTY);
        (&raw mut TIMEZONE).write(null_mut());
    }
    if rt.is_pending() {
        return;
    }
    let installed = imported_datetime(rt).and_then(|module| match module {
        Some(module) => install(rt, module),
        None => Ok(()),
    });
    if installed.is_err() {
        rt.clear_exception();
    }
}

/// `sys.modules["datetime"]` when `datetime` is imported; `None` when it is not.
fn imported_datetime(rt: &mut Rt) -> PyResult<Option<Value>> {
    let sys = rt.import_module("sys")?;
    let name = intern::intern_static(rt, "modules")?;
    let modules = attribute::getattr(rt, sys, name)?;
    let name = intern::intern_static(rt, "datetime")?;
    match container::getitem(rt, modules, name) {
        Ok(module) => Ok(Some(module)),
        Err(_) if rt.catch(objects::Exc::KeyError) => Ok(None),
        Err(raised) => Err(raised),
    }
}

/// `module.name`, kept alive for the process (rooted) and as a C object (one reference kept).
///
/// # Safety
/// After [`crate::init`].
unsafe fn kept(rt: &mut Rt, owner: Value, name: &'static str) -> PyResult<*mut PyObject> {
    let key = intern::intern_static(rt, name)?;
    let value = attribute::getattr(rt, owner, key)?;
    // SAFETY: forwarded caller contract.
    unsafe {
        crate::add_root(value);
        mirror::try_new_ref(rt, value)
    }
}

/// CPython's `tp_basicsize` of the capsule's static types (`sizeof` their structs); their
/// item sizes and dict and weakref offsets are 0.
const STATIC_SIZES: [(&str, i64); 6] = [
    ("date", size_of::<DateObject>() as i64),
    ("datetime", size_of::<DateTimeObject>() as i64),
    ("time", size_of::<TimeObject>() as i64),
    ("timedelta", size_of::<DeltaObject>() as i64),
    ("tzinfo", size_of::<PyObject>() as i64),
    (
        "timezone",
        (size_of::<PyObject>() + 2 * size_of::<*mut PyObject>()) as i64,
    ),
];

/// [`kept`] for the class `module.name`, whose type object takes the face of CPython's static
/// type `datetime.<name>` (`types::mirror::present_as_static`): C types such as a static
/// `tzinfo` subclass may derive from it.
///
/// # Safety
/// After [`crate::init`].
unsafe fn kept_type(rt: &mut Rt, module: Value, name: &'static str) -> PyResult<*mut PyObject> {
    // SAFETY: forwarded caller contract.
    let op = unsafe { kept(rt, module, name) }?;
    // SAFETY: a kept, valid object.
    let value = unsafe { mirror::value(rt, op) }?;
    if let Some(ty) = Gc::<Type>::downcast(value) {
        let basic = STATIC_SIZES
            .iter()
            .find_map(|&(class, basic)| (class == name).then_some(basic))
            .expect("every class of the capsule has a CPython size");
        let sizes = [basic, 0, 0, 0];
        // SAFETY: forwarded caller contract.
        unsafe {
            crate::types::mirror::present_as_static(rt, ty, &format!("datetime.{name}"), sizes)
        }?;
    }
    Ok(op)
}

/// True when `module` (`datetime`) re-exports the classes of the accelerator `_datetime`:
/// CPython's capsule comes from `_datetime`, so a `datetime` running on `_pydatetime`
/// (`sys.modules['_datetime'] = None`) has no `datetime_CAPI`, and `_zoneinfo` fails to
/// import with `AttributeError` (`zoneinfo` then uses its pure-Python class).
fn accelerated(rt: &mut Rt, module: Value) -> PyResult<bool> {
    let sys = rt.import_module("sys")?;
    let name = intern::intern_static(rt, "modules")?;
    let modules = attribute::getattr(rt, sys, name)?;
    let name = intern::intern_static(rt, "_datetime")?;
    let accelerator = match container::getitem(rt, modules, name) {
        Ok(accelerator) => accelerator,
        Err(_) if rt.catch(objects::Exc::KeyError) => return Ok(false),
        Err(raised) => return Err(raised),
    };
    if accelerator.is_none() {
        return Ok(false);
    }
    let name = intern::intern_static(rt, "datetime")?;
    let ours = attribute::getattr_opt(rt, module, name)?;
    let theirs = attribute::getattr_opt(rt, accelerator, name)?;
    Ok(ours.is_some() && ours == theirs)
}

/// Fills the table from the `datetime` module and sets `module.datetime_CAPI` to a capsule
/// named `datetime.datetime_CAPI` pointing to it; nothing when already installed or when
/// `module` does not run on the accelerator ([`accelerated`]).
pub fn install(rt: &mut Rt, module: Value) -> PyResult<()> {
    // SAFETY: the table is written only here and in `init`, on the interpreter thread.
    let installed = unsafe { !CAPI.DateType.is_null() };
    let attr = intern::intern_static(rt, "datetime_CAPI")?;
    if installed && attribute::getattr_opt(rt, module, attr)?.is_some() {
        return Ok(());
    }
    if !accelerated(rt, module)? {
        return Ok(());
    }
    // SAFETY: after init; the kept references make the pointers valid for the process.
    unsafe {
        let date = kept_type(rt, module, "date")?;
        let date_time = kept_type(rt, module, "datetime")?;
        let time = kept_type(rt, module, "time")?;
        let delta = kept_type(rt, module, "timedelta")?;
        let tzinfo = kept_type(rt, module, "tzinfo")?;
        let timezone = kept_type(rt, module, "timezone")?;
        let timezone_value = mirror::value(rt, timezone)?;
        let utc = kept(rt, timezone_value, "utc")?;
        (&raw mut TIMEZONE).write(timezone);
        (&raw mut CAPI).write(PyDateTime_CAPI {
            DateType: date.cast(),
            DateTimeType: date_time.cast(),
            TimeType: time.cast(),
            DeltaType: delta.cast(),
            TZInfoType: tzinfo.cast(),
            TimeZone_UTC: utc,
            Date_FromDate: Some(date_from_date),
            DateTime_FromDateAndTime: Some(datetime_from_date_and_time),
            Time_FromTime: Some(time_from_time),
            Delta_FromDelta: Some(delta_from_delta),
            TimeZone_FromTimeZone: Some(timezone_from_timezone),
            DateTime_FromTimestamp: Some(datetime_from_timestamp),
            Date_FromTimestamp: Some(date_from_timestamp),
            DateTime_FromDateAndTimeAndFold: Some(datetime_from_date_and_time_and_fold),
            Time_FromTimeAndFold: Some(time_from_time_and_fold),
        });
        let capsule = crate::capsule::PyCapsule_New(
            (&raw mut CAPI).cast::<c_void>(),
            c"datetime.datetime_CAPI".as_ptr(),
            None,
        );
        if capsule.is_null() {
            return Err(rt.raised());
        }
        let capsule = mirror::steal(rt, capsule)?;
        attribute::setattr(rt, module, attr, capsule)
    }
}

/// The positional arguments of a constructor call.
struct Args {
    values: [Value; 9],
    len: usize,
}

impl Args {
    const fn new() -> Self {
        Self {
            values: [Value::NONE; 9],
            len: 0,
        }
    }

    fn push(&mut self, value: Value) {
        if let Some(slot) = self.values.get_mut(self.len) {
            *slot = value;
            self.len += 1;
        }
    }

    fn as_slice(&self) -> &[Value] {
        self.values.get(..self.len).unwrap_or(&[])
    }
}

/// `type(*ints, tzinfo?, fold=fold?)` for the constructor slots.
///
/// # Safety
/// After [`crate::init`]; `tp` a valid type, `tzinfo` null or valid.
unsafe fn construct(
    rt: &mut Rt,
    tp: *mut PyTypeObject,
    ints: &[c_int],
    tzinfo: Option<*mut PyObject>,
    fold: Option<c_int>,
) -> PyResult<Value> {
    // SAFETY: a valid type object (caller contract).
    let class = unsafe { mirror::value(rt, tp.cast()) }?;
    let mut args = Args::new();
    for &n in ints {
        let value = int::from_i64(rt, i64::from(n))?;
        args.push(value);
    }
    if let Some(tzinfo) = tzinfo {
        let value = if tzinfo.is_null() {
            Value::NONE
        } else {
            // SAFETY: a valid object (caller contract).
            unsafe { mirror::value(rt, tzinfo) }?
        };
        args.push(value);
    }
    let kwnames = if let Some(fold) = fold {
        let value = int::from_i64(rt, i64::from(fold))?;
        args.push(value);
        let name = intern::intern_static(rt, "fold")?;
        tuple::from_slice(rt, &[name])?
    } else {
        Value::NONE
    };
    call::call(rt, class, args.as_slice(), kwnames)
}

/// Runs [`construct`] for a C constructor slot.
///
/// # Safety
/// As for [`construct`]; exported-function contract.
unsafe fn construct_c(
    tp: *mut PyTypeObject,
    ints: &[c_int],
    tzinfo: Option<*mut PyObject>,
    fold: Option<c_int>,
) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: forwarded caller contract.
    let result = unsafe { construct(rt, tp, ints, tzinfo, fold) };
    // SAFETY: after init.
    unsafe { mirror::ret(rt, result) }
}

/// `Date_FromDate`.
unsafe extern "C" fn date_from_date(
    year: c_int,
    month: c_int,
    day: c_int,
    tp: *mut PyTypeObject,
) -> *mut PyObject {
    // SAFETY: C API contract.
    unsafe { construct_c(tp, &[year, month, day], None, None) }
}

/// `DateTime_FromDateAndTime`.
unsafe extern "C" fn datetime_from_date_and_time(
    year: c_int,
    month: c_int,
    day: c_int,
    hour: c_int,
    minute: c_int,
    second: c_int,
    usecond: c_int,
    tzinfo: *mut PyObject,
    tp: *mut PyTypeObject,
) -> *mut PyObject {
    // SAFETY: C API contract.
    unsafe {
        construct_c(
            tp,
            &[year, month, day, hour, minute, second, usecond],
            Some(tzinfo),
            None,
        )
    }
}

/// `DateTime_FromDateAndTimeAndFold`.
unsafe extern "C" fn datetime_from_date_and_time_and_fold(
    year: c_int,
    month: c_int,
    day: c_int,
    hour: c_int,
    minute: c_int,
    second: c_int,
    usecond: c_int,
    tzinfo: *mut PyObject,
    fold: c_int,
    tp: *mut PyTypeObject,
) -> *mut PyObject {
    // SAFETY: C API contract.
    unsafe {
        construct_c(
            tp,
            &[year, month, day, hour, minute, second, usecond],
            Some(tzinfo),
            Some(fold),
        )
    }
}

/// `Time_FromTime`.
unsafe extern "C" fn time_from_time(
    hour: c_int,
    minute: c_int,
    second: c_int,
    usecond: c_int,
    tzinfo: *mut PyObject,
    tp: *mut PyTypeObject,
) -> *mut PyObject {
    // SAFETY: C API contract.
    unsafe { construct_c(tp, &[hour, minute, second, usecond], Some(tzinfo), None) }
}

/// `Time_FromTimeAndFold`.
unsafe extern "C" fn time_from_time_and_fold(
    hour: c_int,
    minute: c_int,
    second: c_int,
    usecond: c_int,
    tzinfo: *mut PyObject,
    fold: c_int,
    tp: *mut PyTypeObject,
) -> *mut PyObject {
    // SAFETY: C API contract.
    unsafe {
        construct_c(
            tp,
            &[hour, minute, second, usecond],
            Some(tzinfo),
            Some(fold),
        )
    }
}

/// `Delta_FromDelta`: the class normalizes, so `normalize` changes nothing.
unsafe extern "C" fn delta_from_delta(
    days: c_int,
    seconds: c_int,
    useconds: c_int,
    _normalize: c_int,
    tp: *mut PyTypeObject,
) -> *mut PyObject {
    // SAFETY: C API contract.
    unsafe { construct_c(tp, &[days, seconds, useconds], None, None) }
}

/// `TimeZone_FromTimeZone`: `timezone(offset)` or `timezone(offset, name)`.
unsafe extern "C" fn timezone_from_timezone(
    offset: *mut PyObject,
    name: *mut PyObject,
) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: the kept `timezone` class, valid objects (C API contract).
    let result = unsafe { timezone_call(rt, offset, name) };
    // SAFETY: after init.
    unsafe { mirror::ret(rt, result) }
}

/// `timezone(offset[, name])` on C objects.
///
/// # Safety
/// After installation; `offset` valid, `name` null or valid.
unsafe fn timezone_call(
    rt: &mut Rt,
    offset: *mut PyObject,
    name: *mut PyObject,
) -> PyResult<Value> {
    // SAFETY: the installed class and valid objects (caller contract).
    unsafe {
        let class = mirror::value(rt, (&raw const TIMEZONE).read())?;
        let offset = mirror::value(rt, offset)?;
        if name.is_null() {
            return call::call(rt, class, &[offset], Value::NONE);
        }
        let name = mirror::value(rt, name)?;
        call::call(rt, class, &[offset, name], Value::NONE)
    }
}

/// `cls.fromtimestamp(*args, **kwargs)`.
///
/// # Safety
/// Exported-function contract; `cls`, `args` valid, `kwargs` null or valid.
unsafe fn from_timestamp(
    cls: *mut PyObject,
    args: *mut PyObject,
    kwargs: *mut PyObject,
) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: valid object (C API contract).
    let method = unsafe { mirror::value(rt, cls) }.and_then(|class| {
        let name = intern::intern_static(rt, "fromtimestamp")?;
        attribute::getattr(rt, class, name)
    });
    // SAFETY: after init.
    let method = unsafe { mirror::ret(rt, method) };
    if method.is_null() {
        return null_mut();
    }
    // SAFETY: valid objects; `PyObject_Call` takes the runtime itself.
    let result = unsafe { crate::call::PyObject_Call(method, args, kwargs) };
    // SAFETY: our reference.
    unsafe { refcnt::decref(method) };
    result
}

/// `DateTime_FromTimestamp`.
unsafe extern "C" fn datetime_from_timestamp(
    cls: *mut PyObject,
    args: *mut PyObject,
    kwargs: *mut PyObject,
) -> *mut PyObject {
    // SAFETY: C API contract.
    unsafe { from_timestamp(cls, args, kwargs) }
}

/// `Date_FromTimestamp`.
unsafe extern "C" fn date_from_timestamp(cls: *mut PyObject, args: *mut PyObject) -> *mut PyObject {
    // SAFETY: C API contract.
    unsafe { from_timestamp(cls, args, null_mut()) }
}
