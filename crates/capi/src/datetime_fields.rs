//! The storage names of x2's datetime classes.
//!
//! x2's `_datetime` is `_pydatetime` compiled with its private `__slots__` fields renamed
//! (`builtins::stdlib::datetime`): CPython's C accelerator keeps that state in its struct, so a
//! C or Python subclass may define any attribute name, including `_pydatetime`'s field names
//! (pandas' Cython `_Timestamp` has a read-only `_year`, which would hide the field
//! `datetime.__new__` writes). The new names carry an `_x2_` prefix no subclass plausibly
//! uses, and no leading `__`, which class-private mangling would rewrite per class. The
//! natives of `_datetime` and the datetime C API read and write the fields under these names.

/// `date._year`.
pub const YEAR: &str = "_x2_year";
/// `date._month`.
pub const MONTH: &str = "_x2_month";
/// `date._day`.
pub const DAY: &str = "_x2_day";
/// `time._hour` (and `datetime`'s).
pub const HOUR: &str = "_x2_hour";
/// `time._minute`.
pub const MINUTE: &str = "_x2_minute";
/// `time._second`.
pub const SECOND: &str = "_x2_second";
/// `time._microsecond`.
pub const MICROSECOND: &str = "_x2_microsecond";
/// `time._tzinfo`.
pub const TZINFO: &str = "_x2_tzinfo";
/// The cached hash of `date`, `time`, `datetime` and `timedelta`.
pub const HASHCODE: &str = "_x2_hashcode";
/// `time._fold`.
pub const FOLD: &str = "_x2_fold";
/// `timedelta._days`.
pub const DAYS: &str = "_x2_days";
/// `timedelta._seconds`.
pub const SECONDS: &str = "_x2_seconds";
/// `timedelta._microseconds`.
pub const MICROSECONDS: &str = "_x2_microseconds";
/// `timezone._offset`.
pub const OFFSET: &str = "_x2_offset";
/// `timezone._name`.
pub const NAME: &str = "_x2_name";

/// Every renamed field: `_pydatetime`'s name and x2's.
pub const RENAMES: [(&str, &str); 15] = [
    ("_year", YEAR),
    ("_month", MONTH),
    ("_day", DAY),
    ("_hour", HOUR),
    ("_minute", MINUTE),
    ("_second", SECOND),
    ("_microsecond", MICROSECOND),
    ("_tzinfo", TZINFO),
    ("_hashcode", HASHCODE),
    ("_fold", FOLD),
    ("_days", DAYS),
    ("_seconds", SECONDS),
    ("_microseconds", MICROSECONDS),
    ("_offset", OFFSET),
    ("_name", NAME),
];
