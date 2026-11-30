//! The instance layout of x2's native `datetime` types.
//!
//! `builtins::stdlib::datetime` stores the state CPython keeps in its C structs
//! (`PyDateTime_Date`, `PyDateTime_DateTime`, …) in the leading instance fields of its static
//! types, packed as immediate ints the way CPython packs its `data` bytes. Subclasses append
//! their own fields after these, so the indices hold for every instance of a subtype; a
//! Python subclass may use any attribute name, including `_pydatetime`'s private ones
//! (pandas' Cython `_Timestamp._year`). The datetime C API (`crate::datetime`) reads and
//! writes the same fields.

/// `timedelta.days`: an int in `-999_999_999..=999_999_999`.
pub const DELTA_DAYS: usize = 0;
/// `timedelta.seconds`: an int in `0..86_400`.
pub const DELTA_SECONDS: usize = 1;
/// `timedelta.microseconds`: an int in `0..1_000_000`.
pub const DELTA_MICROSECONDS: usize = 2;
/// The cached hash of a `timedelta`; unbound until computed.
pub const DELTA_HASH: usize = 3;
/// Fields of a `timedelta`.
pub const DELTA_FIELDS: u16 = 4;

/// The packed date of a `date` or `datetime` ([`pack_date`]).
pub const DATE: usize = 0;
/// The cached hash of a `date` or `datetime`; unbound until computed.
pub const DATE_HASH: usize = 1;
/// Fields of a `date`.
pub const DATE_FIELDS: u16 = 2;
/// The packed time and fold of a `datetime` ([`pack_time`]).
pub const DATETIME_TIME: usize = 2;
/// The `tzinfo` of a `datetime` (`None` when naive).
pub const DATETIME_TZINFO: usize = 3;
/// Fields of a `datetime`.
pub const DATETIME_FIELDS: u16 = 4;

/// The packed time and fold of a `time` ([`pack_time`]).
pub const TIME: usize = 0;
/// The `tzinfo` of a `time` (`None` when naive).
pub const TIME_TZINFO: usize = 1;
/// The cached hash of a `time`; unbound until computed.
pub const TIME_HASH: usize = 2;
/// Fields of a `time`.
pub const TIME_FIELDS: u16 = 3;

/// `timezone`'s offset, a `timedelta`.
pub const ZONE_OFFSET: usize = 0;
/// `timezone`'s name: a `str`, or `None` when the zone was created without one.
pub const ZONE_NAME: usize = 1;
/// Fields of a `timezone`.
pub const ZONE_FIELDS: u16 = 2;

/// Bit of the fold flag in a packed time.
const FOLD_SHIFT: u32 = 45;

/// A date packed as `year << 16 | month << 8 | day`: the order of CPython's `data` bytes, so
/// packed dates compare as `memcmp` compares them. Every field fits (a year read from a
/// pickle is at most 65535, a day at most 255).
#[must_use]
pub const fn pack_date(year: i32, month: i32, day: i32) -> i64 {
    ((year as i64) << 16) | ((month as i64) << 8) | day as i64
}

/// The year, month and day of a [`pack_date`] value.
#[must_use]
pub const fn unpack_date(packed: i64) -> (i32, i32, i32) {
    (
        (packed >> 16) as i32,
        ((packed >> 8) & 0xff) as i32,
        (packed & 0xff) as i32,
    )
}

/// A time packed as `fold << 45 | hour << 40 | minute << 32 | second << 24 | microsecond`:
/// below the fold bit, CPython's `data` bytes in order, so [`time_order`] compares as
/// `memcmp` does. The value stays below `2**46`, an immediate int.
#[must_use]
pub const fn pack_time(hour: i32, minute: i32, second: i32, microsecond: i32, fold: i32) -> i64 {
    ((fold as i64) << FOLD_SHIFT)
        | ((hour as i64) << 40)
        | ((minute as i64) << 32)
        | ((second as i64) << 24)
        | microsecond as i64
}

/// The hour, minute, second, microsecond and fold of a [`pack_time`] value.
#[must_use]
pub const fn unpack_time(packed: i64) -> (i32, i32, i32, i32, i32) {
    (
        ((packed >> 40) & 0x1f) as i32,
        ((packed >> 32) & 0xff) as i32,
        ((packed >> 24) & 0xff) as i32,
        (packed & 0xff_ffff) as i32,
        ((packed >> FOLD_SHIFT) & 1) as i32,
    )
}

/// A packed time without its fold flag: what CPython's comparisons and hashes see.
#[must_use]
pub const fn time_order(packed: i64) -> i64 {
    packed & ((1 << FOLD_SHIFT) - 1)
}

/// A packed time with its fold flag set to `fold` (0 or 1).
#[must_use]
pub const fn with_fold(packed: i64, fold: i32) -> i64 {
    time_order(packed) | ((fold as i64) << FOLD_SHIFT)
}
