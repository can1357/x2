//! Bindings to the ICU4C C API, the locale data and algorithms behind JavaScript's `Intl` (ADR 0186).
//!
//! The declarations are ICU's stable C API (no C++), the functions JavaScriptCore's `Intl`
//! implementation calls. On macOS they resolve against the system `libicucore`, the library
//! Bun links there, so formatting output matches Bun's byte for byte. Elsewhere `build.rs`
//! builds ICU 78.3 (the version Bun bundles) from its pinned source release as static
//! libraries with unrenamed symbols and embeds its data, filtered as Bun filters it.
//!
//! ICU enums are C `int`s: each is a `pub type` alias of `i32` with its members as constants.
//! Strings are UTF-16 (`u16`) unless a parameter is a `c_char` locale or keyword. Functions
//! that write into a caller buffer report the full length and set `U_BUFFER_OVERFLOW_ERROR`
//! when it does not fit; [`fill_u16`] and [`fill_bytes`] retry with the reported size.

use core::ffi::c_char;

// ICU's data entry point (`U_ICUDATA_ENTRY_POINT`, `icudt78_dat`) for the static build: the
// filtered package `build.rs` writes, embedded read-only and 16-byte aligned, as ICU's
// `pkgdata --mode static` would assemble it.
#[cfg(all(icu_static, target_os = "macos"))]
core::arch::global_asm!(
    ".section __TEXT,__const",
    ".globl _icudt78_dat",
    ".p2align 4",
    "_icudt78_dat:",
    concat!(".incbin \"", env!("X2_ICU_DATA"), "\""),
    ".text",
);
#[cfg(all(icu_static, windows))]
core::arch::global_asm!(
    ".section .rdata,\"dr\"",
    ".globl icudt78_dat",
    ".p2align 4",
    "icudt78_dat:",
    concat!(".incbin \"", env!("X2_ICU_DATA"), "\""),
    ".text",
);
#[cfg(all(icu_static, not(any(target_os = "macos", windows, target_family = "wasm"))))]
core::arch::global_asm!(
    ".section .rodata.icudt78_dat,\"a\",%progbits",
    ".globl icudt78_dat",
    ".type icudt78_dat,%object",
    ".p2align 4",
    "icudt78_dat:",
    concat!(".incbin \"", env!("X2_ICU_DATA"), "\""),
    ".size icudt78_dat, . - icudt78_dat",
    ".text",
);

#[cfg(all(icu_static, target_family = "wasm"))]
const ICU_DATA_LEN: usize = include_bytes!(env!("X2_ICU_DATA")).len();

#[cfg(all(icu_static, target_family = "wasm"))]
#[repr(C, align(16))]
struct IcuData([u8; ICU_DATA_LEN]);

#[cfg(all(icu_static, target_family = "wasm"))]
#[unsafe(export_name = "icudt78_dat")]
static ICU_DATA: IcuData = IcuData(*include_bytes!(env!("X2_ICU_DATA")));

/// ICU's boolean: one byte, 0 or 1.
pub type UBool = u8;
/// An ICU status code: 0 is success, negative values are warnings, positive values errors.
pub type UErrorCode = i32;
/// A date: milliseconds since the epoch.
pub type UDate = f64;

/// Whether `code` is an error (`U_FAILURE`).
#[inline]
pub const fn failure(code: UErrorCode) -> bool {
    code > U_ZERO_ERROR
}

/// Parse error details.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct UParseError {
    /// The line of the error, or 0.
    pub line: i32,
    /// The offset of the error in the line, or in the whole text when `line` is 0.
    pub offset: i32,
    /// Text before the error.
    pub pre_context: [u16; 16],
    /// Text after the error.
    pub post_context: [u16; 16],
}

/// A field and its span in formatted text.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct UFieldPosition {
    /// The field identifier.
    pub field: i32,
    /// The first unit of the field.
    pub begin_index: i32,
    /// One past the last unit of the field.
    pub end_index: i32,
}

macro_rules! opaque {
    ($($(#[$doc:meta])* $name:ident),* $(,)?) => {
        $($(#[$doc])* #[repr(C)] pub struct $name { _private: [u8; 0] })*
    };
}

opaque! {
    /// An ICU `UBreakIterator`.
    UBreakIterator,
    /// An ICU `UCalendar`.
    UCalendar,
    /// An ICU `UCollator`.
    UCollator,
    /// An ICU `UConstrainedFieldPosition`.
    UConstrainedFieldPosition,
    /// An ICU `UDateFormat`.
    UDateFormat,
    /// An ICU `UDateIntervalFormat`.
    UDateIntervalFormat,
    /// An ICU `UDateTimePatternGenerator`.
    UDateTimePatternGenerator,
    /// An ICU `UEnumeration`.
    UEnumeration,
    /// An ICU `UFieldPositionIterator`.
    UFieldPositionIterator,
    /// An ICU `UFormattedDateInterval`.
    UFormattedDateInterval,
    /// An ICU `UFormattedList`.
    UFormattedList,
    /// An ICU `UFormattedNumber`.
    UFormattedNumber,
    /// An ICU `UFormattedNumberRange`.
    UFormattedNumberRange,
    /// An ICU `UFormattedRelativeDateTime`.
    UFormattedRelativeDateTime,
    /// An ICU `UFormattedValue`.
    UFormattedValue,
    /// An ICU `UIDNA` (a UTS #46 processor).
    UIDNA,
    /// An ICU `UListFormatter`.
    UListFormatter,
    /// An ICU `ULocaleDisplayNames`.
    ULocaleDisplayNames,
    /// An ICU `UNumberFormat`.
    UNumberFormat,
    /// An ICU `UNumberFormatter`.
    UNumberFormatter,
    /// An ICU `UNumberRangeFormatter`.
    UNumberRangeFormatter,
    /// An ICU `UNumberingSystem`.
    UNumberingSystem,
    /// An ICU `UPluralRules`.
    UPluralRules,
    /// An ICU `URelativeDateTimeFormatter`.
    URelativeDateTimeFormatter,
    /// An ICU `UResourceBundle`.
    UResourceBundle,
    /// An ICU `USet`.
    USet,
}


/// ICU `UBreakIteratorType`.
pub type UBreakIteratorType = i32;
/// `UBRK_CHARACTER`.
pub const UBRK_CHARACTER: UBreakIteratorType = 0;
/// `UBRK_WORD`.
pub const UBRK_WORD: UBreakIteratorType = 1;
/// `UBRK_LINE`.
pub const UBRK_LINE: UBreakIteratorType = 2;
/// `UBRK_SENTENCE`.
pub const UBRK_SENTENCE: UBreakIteratorType = 3;
/// `UBRK_TITLE`.
pub const UBRK_TITLE: UBreakIteratorType = 4;

/// ICU `UCalendarAttribute`.
pub type UCalendarAttribute = i32;
/// `UCAL_LENIENT`.
pub const UCAL_LENIENT: UCalendarAttribute = 0;
/// `UCAL_FIRST_DAY_OF_WEEK`.
pub const UCAL_FIRST_DAY_OF_WEEK: UCalendarAttribute = 1;
/// `UCAL_MINIMAL_DAYS_IN_FIRST_WEEK`.
pub const UCAL_MINIMAL_DAYS_IN_FIRST_WEEK: UCalendarAttribute = 2;
/// `UCAL_REPEATED_WALL_TIME`.
pub const UCAL_REPEATED_WALL_TIME: UCalendarAttribute = 3;
/// `UCAL_SKIPPED_WALL_TIME`.
pub const UCAL_SKIPPED_WALL_TIME: UCalendarAttribute = 4;

/// ICU `UCalendarDateFields`.
pub type UCalendarDateFields = i32;
/// `UCAL_ERA`.
pub const UCAL_ERA: UCalendarDateFields = 0;
/// `UCAL_YEAR`.
pub const UCAL_YEAR: UCalendarDateFields = 1;
/// `UCAL_MONTH`.
pub const UCAL_MONTH: UCalendarDateFields = 2;
/// `UCAL_WEEK_OF_YEAR`.
pub const UCAL_WEEK_OF_YEAR: UCalendarDateFields = 3;
/// `UCAL_WEEK_OF_MONTH`.
pub const UCAL_WEEK_OF_MONTH: UCalendarDateFields = 4;
/// `UCAL_DATE`.
pub const UCAL_DATE: UCalendarDateFields = 5;
/// `UCAL_DAY_OF_YEAR`.
pub const UCAL_DAY_OF_YEAR: UCalendarDateFields = 6;
/// `UCAL_DAY_OF_WEEK`.
pub const UCAL_DAY_OF_WEEK: UCalendarDateFields = 7;
/// `UCAL_DAY_OF_WEEK_IN_MONTH`.
pub const UCAL_DAY_OF_WEEK_IN_MONTH: UCalendarDateFields = 8;
/// `UCAL_AM_PM`.
pub const UCAL_AM_PM: UCalendarDateFields = 9;
/// `UCAL_HOUR`.
pub const UCAL_HOUR: UCalendarDateFields = 10;
/// `UCAL_HOUR_OF_DAY`.
pub const UCAL_HOUR_OF_DAY: UCalendarDateFields = 11;
/// `UCAL_MINUTE`.
pub const UCAL_MINUTE: UCalendarDateFields = 12;
/// `UCAL_SECOND`.
pub const UCAL_SECOND: UCalendarDateFields = 13;
/// `UCAL_MILLISECOND`.
pub const UCAL_MILLISECOND: UCalendarDateFields = 14;
/// `UCAL_ZONE_OFFSET`.
pub const UCAL_ZONE_OFFSET: UCalendarDateFields = 15;
/// `UCAL_DST_OFFSET`.
pub const UCAL_DST_OFFSET: UCalendarDateFields = 16;
/// `UCAL_YEAR_WOY`.
pub const UCAL_YEAR_WOY: UCalendarDateFields = 17;
/// `UCAL_DOW_LOCAL`.
pub const UCAL_DOW_LOCAL: UCalendarDateFields = 18;
/// `UCAL_EXTENDED_YEAR`.
pub const UCAL_EXTENDED_YEAR: UCalendarDateFields = 19;
/// `UCAL_JULIAN_DAY`.
pub const UCAL_JULIAN_DAY: UCalendarDateFields = 20;
/// `UCAL_MILLISECONDS_IN_DAY`.
pub const UCAL_MILLISECONDS_IN_DAY: UCalendarDateFields = 21;
/// `UCAL_IS_LEAP_MONTH`.
pub const UCAL_IS_LEAP_MONTH: UCalendarDateFields = 22;
/// `UCAL_ORDINAL_MONTH`.
pub const UCAL_ORDINAL_MONTH: UCalendarDateFields = 23;
/// `UCAL_DAY_OF_MONTH`.
pub const UCAL_DAY_OF_MONTH: UCalendarDateFields = 5;

/// ICU `UCalendarDaysOfWeek`.
pub type UCalendarDaysOfWeek = i32;
/// `UCAL_SUNDAY`.
pub const UCAL_SUNDAY: UCalendarDaysOfWeek = 1;
/// `UCAL_MONDAY`.
pub const UCAL_MONDAY: UCalendarDaysOfWeek = 2;
/// `UCAL_TUESDAY`.
pub const UCAL_TUESDAY: UCalendarDaysOfWeek = 3;
/// `UCAL_WEDNESDAY`.
pub const UCAL_WEDNESDAY: UCalendarDaysOfWeek = 4;
/// `UCAL_THURSDAY`.
pub const UCAL_THURSDAY: UCalendarDaysOfWeek = 5;
/// `UCAL_FRIDAY`.
pub const UCAL_FRIDAY: UCalendarDaysOfWeek = 6;
/// `UCAL_SATURDAY`.
pub const UCAL_SATURDAY: UCalendarDaysOfWeek = 7;

/// ICU `UCalendarDisplayNameType`.
pub type UCalendarDisplayNameType = i32;
/// `UCAL_STANDARD`.
pub const UCAL_STANDARD: UCalendarDisplayNameType = 0;
/// `UCAL_SHORT_STANDARD`.
pub const UCAL_SHORT_STANDARD: UCalendarDisplayNameType = 1;
/// `UCAL_DST`.
pub const UCAL_DST: UCalendarDisplayNameType = 2;
/// `UCAL_SHORT_DST`.
pub const UCAL_SHORT_DST: UCalendarDisplayNameType = 3;

/// ICU `UCalendarWeekdayType`.
pub type UCalendarWeekdayType = i32;
/// `UCAL_WEEKDAY`.
pub const UCAL_WEEKDAY: UCalendarWeekdayType = 0;
/// `UCAL_WEEKEND`.
pub const UCAL_WEEKEND: UCalendarWeekdayType = 1;
/// `UCAL_WEEKEND_ONSET`.
pub const UCAL_WEEKEND_ONSET: UCalendarWeekdayType = 2;
/// `UCAL_WEEKEND_CEASE`.
pub const UCAL_WEEKEND_CEASE: UCalendarWeekdayType = 3;

/// ICU `UColAttribute`.
pub type UColAttribute = i32;
/// `UCOL_FRENCH_COLLATION`.
pub const UCOL_FRENCH_COLLATION: UColAttribute = 0;
/// `UCOL_ALTERNATE_HANDLING`.
pub const UCOL_ALTERNATE_HANDLING: UColAttribute = 1;
/// `UCOL_CASE_FIRST`.
pub const UCOL_CASE_FIRST: UColAttribute = 2;
/// `UCOL_CASE_LEVEL`.
pub const UCOL_CASE_LEVEL: UColAttribute = 3;
/// `UCOL_NORMALIZATION_MODE`.
pub const UCOL_NORMALIZATION_MODE: UColAttribute = 4;
/// `UCOL_DECOMPOSITION_MODE`.
pub const UCOL_DECOMPOSITION_MODE: UColAttribute = 4;
/// `UCOL_STRENGTH`.
pub const UCOL_STRENGTH: UColAttribute = 5;
/// `UCOL_HIRAGANA_QUATERNARY_MODE`.
pub const UCOL_HIRAGANA_QUATERNARY_MODE: UColAttribute = 6;
/// `UCOL_NUMERIC_COLLATION`.
pub const UCOL_NUMERIC_COLLATION: UColAttribute = 7;

/// ICU `UColAttributeValue`.
pub type UColAttributeValue = i32;
/// `UCOL_DEFAULT`.
pub const UCOL_DEFAULT: UColAttributeValue = -1;
/// `UCOL_PRIMARY`.
pub const UCOL_PRIMARY: UColAttributeValue = 0;
/// `UCOL_SECONDARY`.
pub const UCOL_SECONDARY: UColAttributeValue = 1;
/// `UCOL_TERTIARY`.
pub const UCOL_TERTIARY: UColAttributeValue = 2;
/// `UCOL_DEFAULT_STRENGTH`.
pub const UCOL_DEFAULT_STRENGTH: UColAttributeValue = 2;
/// `UCOL_QUATERNARY`.
pub const UCOL_QUATERNARY: UColAttributeValue = 3;
/// `UCOL_IDENTICAL`.
pub const UCOL_IDENTICAL: UColAttributeValue = 15;
/// `UCOL_OFF`.
pub const UCOL_OFF: UColAttributeValue = 16;
/// `UCOL_ON`.
pub const UCOL_ON: UColAttributeValue = 17;
/// `UCOL_SHIFTED`.
pub const UCOL_SHIFTED: UColAttributeValue = 20;
/// `UCOL_NON_IGNORABLE`.
pub const UCOL_NON_IGNORABLE: UColAttributeValue = 21;
/// `UCOL_LOWER_FIRST`.
pub const UCOL_LOWER_FIRST: UColAttributeValue = 24;
/// `UCOL_UPPER_FIRST`.
pub const UCOL_UPPER_FIRST: UColAttributeValue = 25;

/// ICU `UCollationResult`.
pub type UCollationResult = i32;
/// `UCOL_EQUAL`.
pub const UCOL_EQUAL: UCollationResult = 0;
/// `UCOL_GREATER`.
pub const UCOL_GREATER: UCollationResult = 1;
/// `UCOL_LESS`.
pub const UCOL_LESS: UCollationResult = -1;

/// ICU `UCurrNameStyle`.
pub type UCurrNameStyle = i32;
/// `UCURR_SYMBOL_NAME`.
pub const UCURR_SYMBOL_NAME: UCurrNameStyle = 0;
/// `UCURR_LONG_NAME`.
pub const UCURR_LONG_NAME: UCurrNameStyle = 1;
/// `UCURR_NARROW_SYMBOL_NAME`.
pub const UCURR_NARROW_SYMBOL_NAME: UCurrNameStyle = 2;
/// `UCURR_FORMAL_SYMBOL_NAME`.
pub const UCURR_FORMAL_SYMBOL_NAME: UCurrNameStyle = 3;
/// `UCURR_VARIANT_SYMBOL_NAME`.
pub const UCURR_VARIANT_SYMBOL_NAME: UCurrNameStyle = 4;

/// ICU `UDateFormatStyle`.
pub type UDateFormatStyle = i32;
/// `UDAT_FULL`.
pub const UDAT_FULL: UDateFormatStyle = 0;
/// `UDAT_LONG`.
pub const UDAT_LONG: UDateFormatStyle = 1;
/// `UDAT_MEDIUM`.
pub const UDAT_MEDIUM: UDateFormatStyle = 2;
/// `UDAT_SHORT`.
pub const UDAT_SHORT: UDateFormatStyle = 3;
/// `UDAT_DEFAULT`.
pub const UDAT_DEFAULT: UDateFormatStyle = 2;
/// `UDAT_RELATIVE`.
pub const UDAT_RELATIVE: UDateFormatStyle = 128;
/// `UDAT_FULL_RELATIVE`.
pub const UDAT_FULL_RELATIVE: UDateFormatStyle = 128;
/// `UDAT_LONG_RELATIVE`.
pub const UDAT_LONG_RELATIVE: UDateFormatStyle = 129;
/// `UDAT_MEDIUM_RELATIVE`.
pub const UDAT_MEDIUM_RELATIVE: UDateFormatStyle = 130;
/// `UDAT_SHORT_RELATIVE`.
pub const UDAT_SHORT_RELATIVE: UDateFormatStyle = 131;
/// `UDAT_NONE`.
pub const UDAT_NONE: UDateFormatStyle = -1;
/// `UDAT_PATTERN`.
pub const UDAT_PATTERN: UDateFormatStyle = -2;
/// `UDAT_IGNORE`.
pub const UDAT_IGNORE: UDateFormatStyle = -2;

/// ICU `UDateRelativeDateTimeFormatterStyle`.
pub type UDateRelativeDateTimeFormatterStyle = i32;
/// `UDAT_STYLE_LONG`.
pub const UDAT_STYLE_LONG: UDateRelativeDateTimeFormatterStyle = 0;
/// `UDAT_STYLE_SHORT`.
pub const UDAT_STYLE_SHORT: UDateRelativeDateTimeFormatterStyle = 1;
/// `UDAT_STYLE_NARROW`.
pub const UDAT_STYLE_NARROW: UDateRelativeDateTimeFormatterStyle = 2;

/// ICU `UDateTimePGDisplayWidth`.
pub type UDateTimePGDisplayWidth = i32;
/// `UDATPG_WIDE`.
pub const UDATPG_WIDE: UDateTimePGDisplayWidth = 0;
/// `UDATPG_ABBREVIATED`.
pub const UDATPG_ABBREVIATED: UDateTimePGDisplayWidth = 1;
/// `UDATPG_NARROW`.
pub const UDATPG_NARROW: UDateTimePGDisplayWidth = 2;

/// ICU `UDateTimePatternField`.
pub type UDateTimePatternField = i32;
/// `UDATPG_ERA_FIELD`.
pub const UDATPG_ERA_FIELD: UDateTimePatternField = 0;
/// `UDATPG_YEAR_FIELD`.
pub const UDATPG_YEAR_FIELD: UDateTimePatternField = 1;
/// `UDATPG_QUARTER_FIELD`.
pub const UDATPG_QUARTER_FIELD: UDateTimePatternField = 2;
/// `UDATPG_MONTH_FIELD`.
pub const UDATPG_MONTH_FIELD: UDateTimePatternField = 3;
/// `UDATPG_WEEK_OF_YEAR_FIELD`.
pub const UDATPG_WEEK_OF_YEAR_FIELD: UDateTimePatternField = 4;
/// `UDATPG_WEEK_OF_MONTH_FIELD`.
pub const UDATPG_WEEK_OF_MONTH_FIELD: UDateTimePatternField = 5;
/// `UDATPG_WEEKDAY_FIELD`.
pub const UDATPG_WEEKDAY_FIELD: UDateTimePatternField = 6;
/// `UDATPG_DAY_OF_YEAR_FIELD`.
pub const UDATPG_DAY_OF_YEAR_FIELD: UDateTimePatternField = 7;
/// `UDATPG_DAY_OF_WEEK_IN_MONTH_FIELD`.
pub const UDATPG_DAY_OF_WEEK_IN_MONTH_FIELD: UDateTimePatternField = 8;
/// `UDATPG_DAY_FIELD`.
pub const UDATPG_DAY_FIELD: UDateTimePatternField = 9;
/// `UDATPG_DAYPERIOD_FIELD`.
pub const UDATPG_DAYPERIOD_FIELD: UDateTimePatternField = 10;
/// `UDATPG_HOUR_FIELD`.
pub const UDATPG_HOUR_FIELD: UDateTimePatternField = 11;
/// `UDATPG_MINUTE_FIELD`.
pub const UDATPG_MINUTE_FIELD: UDateTimePatternField = 12;
/// `UDATPG_SECOND_FIELD`.
pub const UDATPG_SECOND_FIELD: UDateTimePatternField = 13;
/// `UDATPG_FRACTIONAL_SECOND_FIELD`.
pub const UDATPG_FRACTIONAL_SECOND_FIELD: UDateTimePatternField = 14;
/// `UDATPG_ZONE_FIELD`.
pub const UDATPG_ZONE_FIELD: UDateTimePatternField = 15;

/// ICU `UDateTimePatternMatchOptions`.
pub type UDateTimePatternMatchOptions = i32;
/// `UDATPG_MATCH_NO_OPTIONS`.
pub const UDATPG_MATCH_NO_OPTIONS: UDateTimePatternMatchOptions = 0;
/// `UDATPG_MATCH_HOUR_FIELD_LENGTH`.
pub const UDATPG_MATCH_HOUR_FIELD_LENGTH: UDateTimePatternMatchOptions = 2048;
/// `UDATPG_MATCH_MINUTE_FIELD_LENGTH`.
pub const UDATPG_MATCH_MINUTE_FIELD_LENGTH: UDateTimePatternMatchOptions = 4096;
/// `UDATPG_MATCH_SECOND_FIELD_LENGTH`.
pub const UDATPG_MATCH_SECOND_FIELD_LENGTH: UDateTimePatternMatchOptions = 8192;
/// `UDATPG_MATCH_ALL_FIELDS_LENGTH`.
pub const UDATPG_MATCH_ALL_FIELDS_LENGTH: UDateTimePatternMatchOptions = 65535;

/// ICU `UDisplayContext`.
pub type UDisplayContext = i32;
/// `UDISPCTX_STANDARD_NAMES`.
pub const UDISPCTX_STANDARD_NAMES: UDisplayContext = 0;
/// `UDISPCTX_DIALECT_NAMES`.
pub const UDISPCTX_DIALECT_NAMES: UDisplayContext = 1;
/// `UDISPCTX_CAPITALIZATION_NONE`.
pub const UDISPCTX_CAPITALIZATION_NONE: UDisplayContext = 256;
/// `UDISPCTX_CAPITALIZATION_FOR_MIDDLE_OF_SENTENCE`.
pub const UDISPCTX_CAPITALIZATION_FOR_MIDDLE_OF_SENTENCE: UDisplayContext = 257;
/// `UDISPCTX_CAPITALIZATION_FOR_BEGINNING_OF_SENTENCE`.
pub const UDISPCTX_CAPITALIZATION_FOR_BEGINNING_OF_SENTENCE: UDisplayContext = 258;
/// `UDISPCTX_CAPITALIZATION_FOR_UI_LIST_OR_MENU`.
pub const UDISPCTX_CAPITALIZATION_FOR_UI_LIST_OR_MENU: UDisplayContext = 259;
/// `UDISPCTX_CAPITALIZATION_FOR_STANDALONE`.
pub const UDISPCTX_CAPITALIZATION_FOR_STANDALONE: UDisplayContext = 260;
/// `UDISPCTX_LENGTH_FULL`.
pub const UDISPCTX_LENGTH_FULL: UDisplayContext = 512;
/// `UDISPCTX_LENGTH_SHORT`.
pub const UDISPCTX_LENGTH_SHORT: UDisplayContext = 513;
/// `UDISPCTX_SUBSTITUTE`.
pub const UDISPCTX_SUBSTITUTE: UDisplayContext = 768;
/// `UDISPCTX_NO_SUBSTITUTE`.
pub const UDISPCTX_NO_SUBSTITUTE: UDisplayContext = 769;

/// ICU `ULayoutType`.
pub type ULayoutType = i32;
/// `ULOC_LAYOUT_LTR`.
pub const ULOC_LAYOUT_LTR: ULayoutType = 0;
/// `ULOC_LAYOUT_RTL`.
pub const ULOC_LAYOUT_RTL: ULayoutType = 1;
/// `ULOC_LAYOUT_TTB`.
pub const ULOC_LAYOUT_TTB: ULayoutType = 2;
/// `ULOC_LAYOUT_BTT`.
pub const ULOC_LAYOUT_BTT: ULayoutType = 3;
/// `ULOC_LAYOUT_UNKNOWN`.
pub const ULOC_LAYOUT_UNKNOWN: ULayoutType = 4;

/// ICU `UListFormatterType`.
pub type UListFormatterType = i32;
/// `ULISTFMT_TYPE_AND`.
pub const ULISTFMT_TYPE_AND: UListFormatterType = 0;
/// `ULISTFMT_TYPE_OR`.
pub const ULISTFMT_TYPE_OR: UListFormatterType = 1;
/// `ULISTFMT_TYPE_UNITS`.
pub const ULISTFMT_TYPE_UNITS: UListFormatterType = 2;

/// ICU `UListFormatterWidth`.
pub type UListFormatterWidth = i32;
/// `ULISTFMT_WIDTH_WIDE`.
pub const ULISTFMT_WIDTH_WIDE: UListFormatterWidth = 0;
/// `ULISTFMT_WIDTH_SHORT`.
pub const ULISTFMT_WIDTH_SHORT: UListFormatterWidth = 1;
/// `ULISTFMT_WIDTH_NARROW`.
pub const ULISTFMT_WIDTH_NARROW: UListFormatterWidth = 2;

/// ICU `UNumberFormatAttribute`.
pub type UNumberFormatAttribute = i32;
/// `UNUM_PARSE_INT_ONLY`.
pub const UNUM_PARSE_INT_ONLY: UNumberFormatAttribute = 0;
/// `UNUM_GROUPING_USED`.
pub const UNUM_GROUPING_USED: UNumberFormatAttribute = 1;
/// `UNUM_DECIMAL_ALWAYS_SHOWN`.
pub const UNUM_DECIMAL_ALWAYS_SHOWN: UNumberFormatAttribute = 2;
/// `UNUM_MAX_INTEGER_DIGITS`.
pub const UNUM_MAX_INTEGER_DIGITS: UNumberFormatAttribute = 3;
/// `UNUM_MIN_INTEGER_DIGITS`.
pub const UNUM_MIN_INTEGER_DIGITS: UNumberFormatAttribute = 4;
/// `UNUM_INTEGER_DIGITS`.
pub const UNUM_INTEGER_DIGITS: UNumberFormatAttribute = 5;
/// `UNUM_MAX_FRACTION_DIGITS`.
pub const UNUM_MAX_FRACTION_DIGITS: UNumberFormatAttribute = 6;
/// `UNUM_MIN_FRACTION_DIGITS`.
pub const UNUM_MIN_FRACTION_DIGITS: UNumberFormatAttribute = 7;
/// `UNUM_FRACTION_DIGITS`.
pub const UNUM_FRACTION_DIGITS: UNumberFormatAttribute = 8;
/// `UNUM_MULTIPLIER`.
pub const UNUM_MULTIPLIER: UNumberFormatAttribute = 9;
/// `UNUM_GROUPING_SIZE`.
pub const UNUM_GROUPING_SIZE: UNumberFormatAttribute = 10;
/// `UNUM_ROUNDING_MODE`.
pub const UNUM_ROUNDING_MODE: UNumberFormatAttribute = 11;
/// `UNUM_ROUNDING_INCREMENT`.
pub const UNUM_ROUNDING_INCREMENT: UNumberFormatAttribute = 12;
/// `UNUM_FORMAT_WIDTH`.
pub const UNUM_FORMAT_WIDTH: UNumberFormatAttribute = 13;
/// `UNUM_PADDING_POSITION`.
pub const UNUM_PADDING_POSITION: UNumberFormatAttribute = 14;
/// `UNUM_SECONDARY_GROUPING_SIZE`.
pub const UNUM_SECONDARY_GROUPING_SIZE: UNumberFormatAttribute = 15;
/// `UNUM_SIGNIFICANT_DIGITS_USED`.
pub const UNUM_SIGNIFICANT_DIGITS_USED: UNumberFormatAttribute = 16;
/// `UNUM_MIN_SIGNIFICANT_DIGITS`.
pub const UNUM_MIN_SIGNIFICANT_DIGITS: UNumberFormatAttribute = 17;
/// `UNUM_MAX_SIGNIFICANT_DIGITS`.
pub const UNUM_MAX_SIGNIFICANT_DIGITS: UNumberFormatAttribute = 18;
/// `UNUM_LENIENT_PARSE`.
pub const UNUM_LENIENT_PARSE: UNumberFormatAttribute = 19;
/// `UNUM_PARSE_ALL_INPUT`.
pub const UNUM_PARSE_ALL_INPUT: UNumberFormatAttribute = 20;
/// `UNUM_SCALE`.
pub const UNUM_SCALE: UNumberFormatAttribute = 21;
/// `UNUM_MINIMUM_GROUPING_DIGITS`.
pub const UNUM_MINIMUM_GROUPING_DIGITS: UNumberFormatAttribute = 22;
/// `UNUM_CURRENCY_USAGE`.
pub const UNUM_CURRENCY_USAGE: UNumberFormatAttribute = 23;
/// `UNUM_MAX_NONBOOLEAN_ATTRIBUTE`.
pub const UNUM_MAX_NONBOOLEAN_ATTRIBUTE: UNumberFormatAttribute = 4095;
/// `UNUM_FORMAT_FAIL_IF_MORE_THAN_MAX_DIGITS`.
pub const UNUM_FORMAT_FAIL_IF_MORE_THAN_MAX_DIGITS: UNumberFormatAttribute = 4096;
/// `UNUM_PARSE_NO_EXPONENT`.
pub const UNUM_PARSE_NO_EXPONENT: UNumberFormatAttribute = 4097;
/// `UNUM_PARSE_DECIMAL_MARK_REQUIRED`.
pub const UNUM_PARSE_DECIMAL_MARK_REQUIRED: UNumberFormatAttribute = 4098;
/// `UNUM_PARSE_CASE_SENSITIVE`.
pub const UNUM_PARSE_CASE_SENSITIVE: UNumberFormatAttribute = 4099;
/// `UNUM_SIGN_ALWAYS_SHOWN`.
pub const UNUM_SIGN_ALWAYS_SHOWN: UNumberFormatAttribute = 4100;

/// ICU `UNumberFormatStyle`.
pub type UNumberFormatStyle = i32;
/// `UNUM_PATTERN_DECIMAL`.
pub const UNUM_PATTERN_DECIMAL: UNumberFormatStyle = 0;
/// `UNUM_DECIMAL`.
pub const UNUM_DECIMAL: UNumberFormatStyle = 1;
/// `UNUM_CURRENCY`.
pub const UNUM_CURRENCY: UNumberFormatStyle = 2;
/// `UNUM_PERCENT`.
pub const UNUM_PERCENT: UNumberFormatStyle = 3;
/// `UNUM_SCIENTIFIC`.
pub const UNUM_SCIENTIFIC: UNumberFormatStyle = 4;
/// `UNUM_SPELLOUT`.
pub const UNUM_SPELLOUT: UNumberFormatStyle = 5;
/// `UNUM_ORDINAL`.
pub const UNUM_ORDINAL: UNumberFormatStyle = 6;
/// `UNUM_DURATION`.
pub const UNUM_DURATION: UNumberFormatStyle = 7;
/// `UNUM_NUMBERING_SYSTEM`.
pub const UNUM_NUMBERING_SYSTEM: UNumberFormatStyle = 8;
/// `UNUM_PATTERN_RULEBASED`.
pub const UNUM_PATTERN_RULEBASED: UNumberFormatStyle = 9;
/// `UNUM_CURRENCY_ISO`.
pub const UNUM_CURRENCY_ISO: UNumberFormatStyle = 10;
/// `UNUM_CURRENCY_PLURAL`.
pub const UNUM_CURRENCY_PLURAL: UNumberFormatStyle = 11;
/// `UNUM_CASH_CURRENCY`.
pub const UNUM_CASH_CURRENCY: UNumberFormatStyle = 13;
/// `UNUM_DECIMAL_COMPACT_SHORT`.
pub const UNUM_DECIMAL_COMPACT_SHORT: UNumberFormatStyle = 14;
/// `UNUM_DECIMAL_COMPACT_LONG`.
pub const UNUM_DECIMAL_COMPACT_LONG: UNumberFormatStyle = 15;
/// `UNUM_CURRENCY_STANDARD`.
pub const UNUM_CURRENCY_STANDARD: UNumberFormatStyle = 16;
/// `UNUM_DEFAULT`.
pub const UNUM_DEFAULT: UNumberFormatStyle = 1;
/// `UNUM_IGNORE`.
pub const UNUM_IGNORE: UNumberFormatStyle = 0;

/// ICU `UNumberRangeCollapse`.
pub type UNumberRangeCollapse = i32;
/// `UNUM_RANGE_COLLAPSE_AUTO`.
pub const UNUM_RANGE_COLLAPSE_AUTO: UNumberRangeCollapse = 0;
/// `UNUM_RANGE_COLLAPSE_NONE`.
pub const UNUM_RANGE_COLLAPSE_NONE: UNumberRangeCollapse = 1;
/// `UNUM_RANGE_COLLAPSE_UNIT`.
pub const UNUM_RANGE_COLLAPSE_UNIT: UNumberRangeCollapse = 2;
/// `UNUM_RANGE_COLLAPSE_ALL`.
pub const UNUM_RANGE_COLLAPSE_ALL: UNumberRangeCollapse = 3;

/// ICU `UNumberRangeIdentityFallback`.
pub type UNumberRangeIdentityFallback = i32;
/// `UNUM_IDENTITY_FALLBACK_SINGLE_VALUE`.
pub const UNUM_IDENTITY_FALLBACK_SINGLE_VALUE: UNumberRangeIdentityFallback = 0;
/// `UNUM_IDENTITY_FALLBACK_APPROXIMATELY_OR_SINGLE_VALUE`.
pub const UNUM_IDENTITY_FALLBACK_APPROXIMATELY_OR_SINGLE_VALUE: UNumberRangeIdentityFallback = 1;
/// `UNUM_IDENTITY_FALLBACK_APPROXIMATELY`.
pub const UNUM_IDENTITY_FALLBACK_APPROXIMATELY: UNumberRangeIdentityFallback = 2;
/// `UNUM_IDENTITY_FALLBACK_RANGE`.
pub const UNUM_IDENTITY_FALLBACK_RANGE: UNumberRangeIdentityFallback = 3;

/// ICU `UPluralType`.
pub type UPluralType = i32;
/// `UPLURAL_TYPE_CARDINAL`.
pub const UPLURAL_TYPE_CARDINAL: UPluralType = 0;
/// `UPLURAL_TYPE_ORDINAL`.
pub const UPLURAL_TYPE_ORDINAL: UPluralType = 1;

/// ICU `URelativeDateTimeUnit`.
pub type URelativeDateTimeUnit = i32;
/// `UDAT_REL_UNIT_YEAR`.
pub const UDAT_REL_UNIT_YEAR: URelativeDateTimeUnit = 0;
/// `UDAT_REL_UNIT_QUARTER`.
pub const UDAT_REL_UNIT_QUARTER: URelativeDateTimeUnit = 1;
/// `UDAT_REL_UNIT_MONTH`.
pub const UDAT_REL_UNIT_MONTH: URelativeDateTimeUnit = 2;
/// `UDAT_REL_UNIT_WEEK`.
pub const UDAT_REL_UNIT_WEEK: URelativeDateTimeUnit = 3;
/// `UDAT_REL_UNIT_DAY`.
pub const UDAT_REL_UNIT_DAY: URelativeDateTimeUnit = 4;
/// `UDAT_REL_UNIT_HOUR`.
pub const UDAT_REL_UNIT_HOUR: URelativeDateTimeUnit = 5;
/// `UDAT_REL_UNIT_MINUTE`.
pub const UDAT_REL_UNIT_MINUTE: URelativeDateTimeUnit = 6;
/// `UDAT_REL_UNIT_SECOND`.
pub const UDAT_REL_UNIT_SECOND: URelativeDateTimeUnit = 7;
/// `UDAT_REL_UNIT_SUNDAY`.
pub const UDAT_REL_UNIT_SUNDAY: URelativeDateTimeUnit = 8;
/// `UDAT_REL_UNIT_MONDAY`.
pub const UDAT_REL_UNIT_MONDAY: URelativeDateTimeUnit = 9;
/// `UDAT_REL_UNIT_TUESDAY`.
pub const UDAT_REL_UNIT_TUESDAY: URelativeDateTimeUnit = 10;
/// `UDAT_REL_UNIT_WEDNESDAY`.
pub const UDAT_REL_UNIT_WEDNESDAY: URelativeDateTimeUnit = 11;
/// `UDAT_REL_UNIT_THURSDAY`.
pub const UDAT_REL_UNIT_THURSDAY: URelativeDateTimeUnit = 12;
/// `UDAT_REL_UNIT_FRIDAY`.
pub const UDAT_REL_UNIT_FRIDAY: URelativeDateTimeUnit = 13;
/// `UDAT_REL_UNIT_SATURDAY`.
pub const UDAT_REL_UNIT_SATURDAY: URelativeDateTimeUnit = 14;

/// ICU `USystemTimeZoneType`.
pub type USystemTimeZoneType = i32;
/// `UCAL_ZONE_TYPE_ANY`.
pub const UCAL_ZONE_TYPE_ANY: USystemTimeZoneType = 0;
/// `UCAL_ZONE_TYPE_CANONICAL`.
pub const UCAL_ZONE_TYPE_CANONICAL: USystemTimeZoneType = 1;
/// `UCAL_ZONE_TYPE_CANONICAL_LOCATION`.
pub const UCAL_ZONE_TYPE_CANONICAL_LOCATION: USystemTimeZoneType = 2;

/// ICU `UTimeZoneLocalOption`.
pub type UTimeZoneLocalOption = i32;
/// `UCAL_TZ_LOCAL_FORMER`.
pub const UCAL_TZ_LOCAL_FORMER: UTimeZoneLocalOption = 4;
/// `UCAL_TZ_LOCAL_LATTER`.
pub const UCAL_TZ_LOCAL_LATTER: UTimeZoneLocalOption = 12;
/// `UCAL_TZ_LOCAL_STANDARD_FORMER`.
pub const UCAL_TZ_LOCAL_STANDARD_FORMER: UTimeZoneLocalOption = 5;
/// `UCAL_TZ_LOCAL_STANDARD_LATTER`.
pub const UCAL_TZ_LOCAL_STANDARD_LATTER: UTimeZoneLocalOption = 13;
/// `UCAL_TZ_LOCAL_DAYLIGHT_FORMER`.
pub const UCAL_TZ_LOCAL_DAYLIGHT_FORMER: UTimeZoneLocalOption = 7;
/// `UCAL_TZ_LOCAL_DAYLIGHT_LATTER`.
pub const UCAL_TZ_LOCAL_DAYLIGHT_LATTER: UTimeZoneLocalOption = 15;

// `UErrorCode` values.
/// `U_BUFFER_OVERFLOW_ERROR`.
pub const U_BUFFER_OVERFLOW_ERROR: UErrorCode = 15;
/// `U_ILLEGAL_ARGUMENT_ERROR`.
pub const U_ILLEGAL_ARGUMENT_ERROR: UErrorCode = 1;
/// `U_MEMORY_ALLOCATION_ERROR`.
pub const U_MEMORY_ALLOCATION_ERROR: UErrorCode = 7;
/// `U_STRING_NOT_TERMINATED_WARNING`.
pub const U_STRING_NOT_TERMINATED_WARNING: UErrorCode = -124;
/// `U_USING_DEFAULT_WARNING`.
pub const U_USING_DEFAULT_WARNING: UErrorCode = -127;
/// The primary script of a character (`UProperty` in `unicode/uchar.h`).
pub const UCHAR_SCRIPT: i32 = 0x100A;
/// The set of scripts with which a character is used.
pub const UCHAR_SCRIPT_EXTENSIONS: i32 = 0x7000;

/// `U_ZERO_ERROR`.
pub const U_ZERO_ERROR: UErrorCode = 0;

/// ICU `UDateFormatField`.
pub type UDateFormatField = i32;
/// `UDAT_ERA_FIELD`.
pub const UDAT_ERA_FIELD: UDateFormatField = 0;
/// `UDAT_YEAR_FIELD`.
pub const UDAT_YEAR_FIELD: UDateFormatField = 1;
/// `UDAT_MONTH_FIELD`.
pub const UDAT_MONTH_FIELD: UDateFormatField = 2;
/// `UDAT_DATE_FIELD`.
pub const UDAT_DATE_FIELD: UDateFormatField = 3;
/// `UDAT_HOUR_OF_DAY1_FIELD`.
pub const UDAT_HOUR_OF_DAY1_FIELD: UDateFormatField = 4;
/// `UDAT_HOUR_OF_DAY0_FIELD`.
pub const UDAT_HOUR_OF_DAY0_FIELD: UDateFormatField = 5;
/// `UDAT_MINUTE_FIELD`.
pub const UDAT_MINUTE_FIELD: UDateFormatField = 6;
/// `UDAT_SECOND_FIELD`.
pub const UDAT_SECOND_FIELD: UDateFormatField = 7;
/// `UDAT_FRACTIONAL_SECOND_FIELD`.
pub const UDAT_FRACTIONAL_SECOND_FIELD: UDateFormatField = 8;
/// `UDAT_DAY_OF_WEEK_FIELD`.
pub const UDAT_DAY_OF_WEEK_FIELD: UDateFormatField = 9;
/// `UDAT_DAY_OF_YEAR_FIELD`.
pub const UDAT_DAY_OF_YEAR_FIELD: UDateFormatField = 10;
/// `UDAT_DAY_OF_WEEK_IN_MONTH_FIELD`.
pub const UDAT_DAY_OF_WEEK_IN_MONTH_FIELD: UDateFormatField = 11;
/// `UDAT_WEEK_OF_YEAR_FIELD`.
pub const UDAT_WEEK_OF_YEAR_FIELD: UDateFormatField = 12;
/// `UDAT_WEEK_OF_MONTH_FIELD`.
pub const UDAT_WEEK_OF_MONTH_FIELD: UDateFormatField = 13;
/// `UDAT_AM_PM_FIELD`.
pub const UDAT_AM_PM_FIELD: UDateFormatField = 14;
/// `UDAT_HOUR1_FIELD`.
pub const UDAT_HOUR1_FIELD: UDateFormatField = 15;
/// `UDAT_HOUR0_FIELD`.
pub const UDAT_HOUR0_FIELD: UDateFormatField = 16;
/// `UDAT_TIMEZONE_FIELD`.
pub const UDAT_TIMEZONE_FIELD: UDateFormatField = 17;
/// `UDAT_YEAR_WOY_FIELD`.
pub const UDAT_YEAR_WOY_FIELD: UDateFormatField = 18;
/// `UDAT_DOW_LOCAL_FIELD`.
pub const UDAT_DOW_LOCAL_FIELD: UDateFormatField = 19;
/// `UDAT_EXTENDED_YEAR_FIELD`.
pub const UDAT_EXTENDED_YEAR_FIELD: UDateFormatField = 20;
/// `UDAT_JULIAN_DAY_FIELD`.
pub const UDAT_JULIAN_DAY_FIELD: UDateFormatField = 21;
/// `UDAT_MILLISECONDS_IN_DAY_FIELD`.
pub const UDAT_MILLISECONDS_IN_DAY_FIELD: UDateFormatField = 22;
/// `UDAT_TIMEZONE_RFC_FIELD`.
pub const UDAT_TIMEZONE_RFC_FIELD: UDateFormatField = 23;
/// `UDAT_TIMEZONE_GENERIC_FIELD`.
pub const UDAT_TIMEZONE_GENERIC_FIELD: UDateFormatField = 24;
/// `UDAT_STANDALONE_DAY_FIELD`.
pub const UDAT_STANDALONE_DAY_FIELD: UDateFormatField = 25;
/// `UDAT_STANDALONE_MONTH_FIELD`.
pub const UDAT_STANDALONE_MONTH_FIELD: UDateFormatField = 26;
/// `UDAT_QUARTER_FIELD`.
pub const UDAT_QUARTER_FIELD: UDateFormatField = 27;
/// `UDAT_STANDALONE_QUARTER_FIELD`.
pub const UDAT_STANDALONE_QUARTER_FIELD: UDateFormatField = 28;
/// `UDAT_TIMEZONE_SPECIAL_FIELD`.
pub const UDAT_TIMEZONE_SPECIAL_FIELD: UDateFormatField = 29;
/// `UDAT_YEAR_NAME_FIELD`.
pub const UDAT_YEAR_NAME_FIELD: UDateFormatField = 30;
/// `UDAT_TIMEZONE_LOCALIZED_GMT_OFFSET_FIELD`.
pub const UDAT_TIMEZONE_LOCALIZED_GMT_OFFSET_FIELD: UDateFormatField = 31;
/// `UDAT_TIMEZONE_ISO_FIELD`.
pub const UDAT_TIMEZONE_ISO_FIELD: UDateFormatField = 32;
/// `UDAT_TIMEZONE_ISO_LOCAL_FIELD`.
pub const UDAT_TIMEZONE_ISO_LOCAL_FIELD: UDateFormatField = 33;
/// `UDAT_RELATED_YEAR_FIELD`.
pub const UDAT_RELATED_YEAR_FIELD: UDateFormatField = 34;
/// `UDAT_AM_PM_MIDNIGHT_NOON_FIELD`.
pub const UDAT_AM_PM_MIDNIGHT_NOON_FIELD: UDateFormatField = 35;
/// `UDAT_FLEXIBLE_DAY_PERIOD_FIELD`.
pub const UDAT_FLEXIBLE_DAY_PERIOD_FIELD: UDateFormatField = 36;
/// `UDAT_TIME_SEPARATOR_FIELD`.
pub const UDAT_TIME_SEPARATOR_FIELD: UDateFormatField = 37;

/// ICU `UNumberFormatFields`.
pub type UNumberFormatFields = i32;
/// `UNUM_INTEGER_FIELD`.
pub const UNUM_INTEGER_FIELD: UNumberFormatFields = 0;
/// `UNUM_FRACTION_FIELD`.
pub const UNUM_FRACTION_FIELD: UNumberFormatFields = 1;
/// `UNUM_DECIMAL_SEPARATOR_FIELD`.
pub const UNUM_DECIMAL_SEPARATOR_FIELD: UNumberFormatFields = 2;
/// `UNUM_EXPONENT_SYMBOL_FIELD`.
pub const UNUM_EXPONENT_SYMBOL_FIELD: UNumberFormatFields = 3;
/// `UNUM_EXPONENT_SIGN_FIELD`.
pub const UNUM_EXPONENT_SIGN_FIELD: UNumberFormatFields = 4;
/// `UNUM_EXPONENT_FIELD`.
pub const UNUM_EXPONENT_FIELD: UNumberFormatFields = 5;
/// `UNUM_GROUPING_SEPARATOR_FIELD`.
pub const UNUM_GROUPING_SEPARATOR_FIELD: UNumberFormatFields = 6;
/// `UNUM_CURRENCY_FIELD`.
pub const UNUM_CURRENCY_FIELD: UNumberFormatFields = 7;
/// `UNUM_PERCENT_FIELD`.
pub const UNUM_PERCENT_FIELD: UNumberFormatFields = 8;
/// `UNUM_PERMILL_FIELD`.
pub const UNUM_PERMILL_FIELD: UNumberFormatFields = 9;
/// `UNUM_SIGN_FIELD`.
pub const UNUM_SIGN_FIELD: UNumberFormatFields = 10;
/// `UNUM_MEASURE_UNIT_FIELD`.
pub const UNUM_MEASURE_UNIT_FIELD: UNumberFormatFields = 11;
/// `UNUM_COMPACT_FIELD`.
pub const UNUM_COMPACT_FIELD: UNumberFormatFields = 12;
/// `UNUM_APPROXIMATELY_SIGN_FIELD`.
pub const UNUM_APPROXIMATELY_SIGN_FIELD: UNumberFormatFields = 13;

/// ICU `UFieldCategory`.
pub type UFieldCategory = i32;
/// `UFIELD_CATEGORY_UNDEFINED`.
pub const UFIELD_CATEGORY_UNDEFINED: UFieldCategory = 0;
/// `UFIELD_CATEGORY_DATE`.
pub const UFIELD_CATEGORY_DATE: UFieldCategory = 1;
/// `UFIELD_CATEGORY_NUMBER`.
pub const UFIELD_CATEGORY_NUMBER: UFieldCategory = 2;
/// `UFIELD_CATEGORY_LIST`.
pub const UFIELD_CATEGORY_LIST: UFieldCategory = 3;
/// `UFIELD_CATEGORY_RELATIVE_DATETIME`.
pub const UFIELD_CATEGORY_RELATIVE_DATETIME: UFieldCategory = 4;
/// `UFIELD_CATEGORY_DATE_INTERVAL`.
pub const UFIELD_CATEGORY_DATE_INTERVAL: UFieldCategory = 5;
/// `UFIELD_CATEGORY_LIST_SPAN`.
pub const UFIELD_CATEGORY_LIST_SPAN: UFieldCategory = 4099;
/// `UFIELD_CATEGORY_DATE_INTERVAL_SPAN`.
pub const UFIELD_CATEGORY_DATE_INTERVAL_SPAN: UFieldCategory = 4101;
/// `UFIELD_CATEGORY_NUMBER_RANGE_SPAN`.
pub const UFIELD_CATEGORY_NUMBER_RANGE_SPAN: UFieldCategory = 4098;

/// ICU `UListFormatterField`.
pub type UListFormatterField = i32;
/// `ULISTFMT_LITERAL_FIELD`.
pub const ULISTFMT_LITERAL_FIELD: UListFormatterField = 0;
/// `ULISTFMT_ELEMENT_FIELD`.
pub const ULISTFMT_ELEMENT_FIELD: UListFormatterField = 1;

/// ICU `URelativeDateTimeFormatterField`.
pub type URelativeDateTimeFormatterField = i32;
/// `UDAT_REL_LITERAL_FIELD`.
pub const UDAT_REL_LITERAL_FIELD: URelativeDateTimeFormatterField = 0;
/// `UDAT_REL_NUMERIC_FIELD`.
pub const UDAT_REL_NUMERIC_FIELD: URelativeDateTimeFormatterField = 1;

/// ICU `UWordBreak`.
pub type UWordBreak = i32;
/// `UBRK_WORD_NONE`.
pub const UBRK_WORD_NONE: UWordBreak = 0;
/// `UBRK_WORD_NONE_LIMIT`.
pub const UBRK_WORD_NONE_LIMIT: UWordBreak = 100;
/// `UBRK_WORD_NUMBER`.
pub const UBRK_WORD_NUMBER: UWordBreak = 100;
/// `UBRK_WORD_LETTER`.
pub const UBRK_WORD_LETTER: UWordBreak = 200;
/// `UBRK_WORD_KANA`.
pub const UBRK_WORD_KANA: UWordBreak = 300;
/// `UBRK_WORD_IDEO`.
pub const UBRK_WORD_IDEO: UWordBreak = 400;

/// ICU `UNumberRangeIdentityResult`.
pub type UNumberRangeIdentityResult = i32;
/// `UNUM_IDENTITY_RESULT_EQUAL_BEFORE_ROUNDING`.
pub const UNUM_IDENTITY_RESULT_EQUAL_BEFORE_ROUNDING: UNumberRangeIdentityResult = 0;
/// `UNUM_IDENTITY_RESULT_EQUAL_AFTER_ROUNDING`.
pub const UNUM_IDENTITY_RESULT_EQUAL_AFTER_ROUNDING: UNumberRangeIdentityResult = 1;
/// `UNUM_IDENTITY_RESULT_NOT_EQUAL`.
pub const UNUM_IDENTITY_RESULT_NOT_EQUAL: UNumberRangeIdentityResult = 2;

/// ICU `UNumberSignDisplay`.
pub type UNumberSignDisplay = i32;
/// `UNUM_SIGN_AUTO`.
pub const UNUM_SIGN_AUTO: UNumberSignDisplay = 0;
/// `UNUM_SIGN_ALWAYS`.
pub const UNUM_SIGN_ALWAYS: UNumberSignDisplay = 1;
/// `UNUM_SIGN_NEVER`.
pub const UNUM_SIGN_NEVER: UNumberSignDisplay = 2;
/// `UNUM_SIGN_EXCEPT_ZERO`.
pub const UNUM_SIGN_EXCEPT_ZERO: UNumberSignDisplay = 5;
/// `UNUM_SIGN_NEGATIVE`.
pub const UNUM_SIGN_NEGATIVE: UNumberSignDisplay = 7;

/// ICU `UCalendarType`.
pub type UCalendarType = i32;
/// `UCAL_TRADITIONAL`.
pub const UCAL_TRADITIONAL: UCalendarType = 0;
/// `UCAL_DEFAULT`.
pub const UCAL_DEFAULT: UCalendarType = 0;
/// `UCAL_GREGORIAN`.
pub const UCAL_GREGORIAN: UCalendarType = 1;

/// ICU `UCurrCurrencyType`.
pub type UCurrCurrencyType = i32;
/// `UCURR_ALL`.
pub const UCURR_ALL: UCurrCurrencyType = 2147483647;
/// `UCURR_COMMON`.
pub const UCURR_COMMON: UCurrCurrencyType = 1;
/// `UCURR_UNCOMMON`.
pub const UCURR_UNCOMMON: UCurrCurrencyType = 2;
/// `UCURR_DEPRECATED`.
pub const UCURR_DEPRECATED: UCurrCurrencyType = 4;
/// `UCURR_NON_DEPRECATED`.
pub const UCURR_NON_DEPRECATED: UCurrCurrencyType = 8;

/// `UIDNAInfo`: what `uidna_nameToASCII` found; `size` must be set to the struct's size.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct UIDNAInfo {
    /// `sizeof(UIDNAInfo)`.
    pub size: i16,
    /// Whether transitional and nontransitional processing differ.
    pub is_transitional_different: UBool,
    /// Reserved.
    pub reserved_b3: UBool,
    /// The `UIDNA_ERROR_*` bits.
    pub errors: u32,
    /// Reserved.
    pub reserved_i2: i32,
    /// Reserved.
    pub reserved_i3: i32,
}

impl UIDNAInfo {
    /// An info record ready for a call.
    pub const fn new() -> Self {
        Self { size: size_of::<Self>() as i16, is_transitional_different: 0, reserved_b3: 0, errors: 0, reserved_i2: 0, reserved_i3: 0 }
    }
}

impl Default for UIDNAInfo {
    fn default() -> Self {
        Self::new()
    }
}

/// `UIDNA_CHECK_BIDI`.
pub const UIDNA_CHECK_BIDI: u32 = 4;
/// `UIDNA_CHECK_CONTEXTJ`.
pub const UIDNA_CHECK_CONTEXTJ: u32 = 8;
/// `UIDNA_NONTRANSITIONAL_TO_ASCII`.
pub const UIDNA_NONTRANSITIONAL_TO_ASCII: u32 = 0x10;
/// `UIDNA_NONTRANSITIONAL_TO_UNICODE`.
pub const UIDNA_NONTRANSITIONAL_TO_UNICODE: u32 = 0x20;
/// `UIDNA_ERROR_EMPTY_LABEL`.
pub const UIDNA_ERROR_EMPTY_LABEL: u32 = 1;
/// `UIDNA_ERROR_LABEL_TOO_LONG`.
pub const UIDNA_ERROR_LABEL_TOO_LONG: u32 = 2;
/// `UIDNA_ERROR_DOMAIN_NAME_TOO_LONG`.
pub const UIDNA_ERROR_DOMAIN_NAME_TOO_LONG: u32 = 4;
/// `UIDNA_ERROR_LEADING_HYPHEN`.
pub const UIDNA_ERROR_LEADING_HYPHEN: u32 = 8;
/// `UIDNA_ERROR_TRAILING_HYPHEN`.
pub const UIDNA_ERROR_TRAILING_HYPHEN: u32 = 0x10;
/// `UIDNA_ERROR_HYPHEN_3_4`.
pub const UIDNA_ERROR_HYPHEN_3_4: u32 = 0x20;

/// `UBRK_DONE`: no further boundary.
pub const UBRK_DONE: i32 = -1;
/// The largest locale ID ICU produces, including the terminator.
pub const ULOC_FULLNAME_CAPACITY: usize = 157;
/// `UNUM_MINIMUM_GROUPING_DIGITS_AUTO`.
pub const UNUM_MINIMUM_GROUPING_DIGITS_AUTO: i32 = -2;
/// `UNUM_MINIMUM_GROUPING_DIGITS_MIN2`.
pub const UNUM_MINIMUM_GROUPING_DIGITS_MIN2: i32 = -3;

#[cfg_attr(all(target_os = "macos", not(icu_static)), link(name = "icucore"))]
#[allow(missing_docs, reason = "ICU's C API, one to one; documented in the named unicode/*.h headers")]
unsafe extern "C" {
    // Break iteration (`Intl.Segmenter`). (`unicode/ubrk.h`)
    pub fn ubrk_clone(bi: *const UBreakIterator, status: *mut UErrorCode) -> *mut UBreakIterator;
    pub fn ubrk_close(bi: *mut UBreakIterator);
    pub fn ubrk_countAvailable() -> i32;
    pub fn ubrk_current(bi: *const UBreakIterator) -> i32;
    pub fn ubrk_first(bi: *mut UBreakIterator) -> i32;
    pub fn ubrk_following(bi: *mut UBreakIterator, offset: i32) -> i32;
    pub fn ubrk_getAvailable(index: i32) -> *const c_char;
    pub fn ubrk_getRuleStatus(bi: *mut UBreakIterator) -> i32;
    pub fn ubrk_next(bi: *mut UBreakIterator) -> i32;
    pub fn ubrk_open(kind: UBreakIteratorType, locale: *const c_char, text: *const u16, text_length: i32, status: *mut UErrorCode) -> *mut UBreakIterator;
    pub fn ubrk_previous(bi: *mut UBreakIterator) -> i32;
    pub fn ubrk_setText(bi: *mut UBreakIterator, text: *const u16, text_length: i32, status: *mut UErrorCode);
    // Calendars and time zones. (`unicode/ucal.h`)
    pub fn ucal_clone(cal: *const UCalendar, status: *mut UErrorCode) -> *mut UCalendar;
    pub fn ucal_close(cal: *mut UCalendar);
    pub fn ucal_get(cal: *const UCalendar, field: UCalendarDateFields, status: *mut UErrorCode) -> i32;
    pub fn ucal_getAttribute(cal: *const UCalendar, attr: UCalendarAttribute) -> i32;
    pub fn ucal_getCanonicalTimeZoneID(id: *const u16, len: i32, result: *mut u16, result_capacity: i32, is_system_id: *mut UBool, status: *mut UErrorCode) -> i32;
    pub fn ucal_getDayOfWeekType(cal: *const UCalendar, day_of_week: UCalendarDaysOfWeek, status: *mut UErrorCode) -> UCalendarWeekdayType;
    pub fn ucal_getHostTimeZone(result: *mut u16, result_capacity: i32, ec: *mut UErrorCode) -> i32;
    pub fn ucal_getIanaTimeZoneID(id: *const u16, len: i32, result: *mut u16, result_capacity: i32, status: *mut UErrorCode) -> i32;
    pub fn ucal_getKeywordValuesForLocale(key: *const c_char, locale: *const c_char, commonly_used: UBool, status: *mut UErrorCode) -> *mut UEnumeration;
    pub fn ucal_getTimeZoneDisplayName(cal: *const UCalendar, kind: UCalendarDisplayNameType, locale: *const c_char, result: *mut u16, result_length: i32, status: *mut UErrorCode) -> i32;
    pub fn ucal_getTimeZoneOffsetFromLocal(cal: *const UCalendar, non_existing_time_opt: UTimeZoneLocalOption, duplicated_time_opt: UTimeZoneLocalOption, raw_offset: *mut i32, dst_offset: *mut i32, status: *mut UErrorCode);
    pub fn ucal_open(zone_id: *const u16, len: i32, locale: *const c_char, kind: UCalendarType, status: *mut UErrorCode) -> *mut UCalendar;
    pub fn ucal_openTimeZoneIDEnumeration(zone_type: USystemTimeZoneType, region: *const c_char, raw_offset: *const i32, ec: *mut UErrorCode) -> *mut UEnumeration;
    pub fn ucal_openTimeZones(ec: *mut UErrorCode) -> *mut UEnumeration;
    pub fn ucal_setGregorianChange(cal: *mut UCalendar, date: f64, p_error_code: *mut UErrorCode);
    pub fn ucal_setMillis(cal: *mut UCalendar, date_time: f64, status: *mut UErrorCode);
    pub fn ucal_setTimeZone(cal: *mut UCalendar, zone_id: *const u16, len: i32, status: *mut UErrorCode);
    // Collation. (`unicode/ucol.h`)
    pub fn ucol_close(coll: *mut UCollator);
    pub fn ucol_countAvailable() -> i32;
    pub fn ucol_getAttribute(coll: *const UCollator, attr: UColAttribute, status: *mut UErrorCode) -> UColAttributeValue;
    pub fn ucol_getAvailable(locale_index: i32) -> *const c_char;
    pub fn ucol_getContractionsAndExpansions(coll: *const UCollator, contractions: *mut USet, expansions: *mut USet, add_prefixes: UBool, status: *mut UErrorCode);
    pub fn ucol_getKeywordValues(keyword: *const c_char, status: *mut UErrorCode) -> *mut UEnumeration;
    pub fn ucol_getKeywordValuesForLocale(key: *const c_char, locale: *const c_char, commonly_used: UBool, status: *mut UErrorCode) -> *mut UEnumeration;
    pub fn ucol_getReorderCodes(coll: *const UCollator, dest: *mut i32, dest_capacity: i32, p_error_code: *mut UErrorCode) -> i32;
    pub fn ucol_getRules(coll: *const UCollator, length: *mut i32) -> *const u16;
    pub fn ucol_getTailoredSet(coll: *const UCollator, status: *mut UErrorCode) -> *mut USet;
    pub fn ucol_open(loc: *const c_char, status: *mut UErrorCode) -> *mut UCollator;
    pub fn ucol_setAttribute(coll: *mut UCollator, attr: UColAttribute, value: UColAttributeValue, status: *mut UErrorCode);
    pub fn ucol_strcoll(coll: *const UCollator, source: *const u16, source_length: i32, target: *const u16, target_length: i32) -> UCollationResult;
    // Currencies. (`unicode/ucurr.h`)
    pub fn ucurr_getName(currency: *const u16, locale: *const c_char, name_style: UCurrNameStyle, is_choice_format: *mut UBool, len: *mut i32, ec: *mut UErrorCode) -> *const u16;
    pub fn ucurr_openISOCurrencies(curr_type: u32, p_error_code: *mut UErrorCode) -> *mut UEnumeration;
    // Date formatting. (`unicode/udat.h`)
    pub fn udat_applyPattern(format: *mut UDateFormat, localized: UBool, pattern: *const u16, pattern_length: i32);
    pub fn udat_clone(fmt: *const UDateFormat, status: *mut UErrorCode) -> *mut UDateFormat;
    pub fn udat_close(format: *mut UDateFormat);
    pub fn udat_format(format: *const UDateFormat, date_to_format: f64, result: *mut u16, result_length: i32, position: *mut UFieldPosition, status: *mut UErrorCode) -> i32;
    pub fn udat_formatForFields(format: *const UDateFormat, date_to_format: f64, result: *mut u16, result_length: i32, fpositer: *mut UFieldPositionIterator, status: *mut UErrorCode) -> i32;
    pub fn udat_getCalendar(fmt: *const UDateFormat) -> *const UCalendar;
    pub fn udat_open(time_style: UDateFormatStyle, date_style: UDateFormatStyle, locale: *const c_char, tz_id: *const u16, tz_idlength: i32, pattern: *const u16, pattern_length: i32, status: *mut UErrorCode) -> *mut UDateFormat;
    pub fn udat_toPattern(fmt: *const UDateFormat, localized: UBool, result: *mut u16, result_length: i32, status: *mut UErrorCode) -> i32;
    // Date interval formatting. (`unicode/udateintervalformat.h`)
    pub fn udtitvfmt_close(formatter: *mut UDateIntervalFormat);
    pub fn udtitvfmt_closeResult(uresult: *mut UFormattedDateInterval);
    pub fn udtitvfmt_formatCalendarToResult(formatter: *const UDateIntervalFormat, from_calendar: *mut UCalendar, to_calendar: *mut UCalendar, result: *mut UFormattedDateInterval, status: *mut UErrorCode);
    pub fn udtitvfmt_formatToResult(formatter: *const UDateIntervalFormat, from_date: f64, to_date: f64, result: *mut UFormattedDateInterval, status: *mut UErrorCode);
    pub fn udtitvfmt_open(locale: *const c_char, skeleton: *const u16, skeleton_length: i32, tz_id: *const u16, tz_idlength: i32, status: *mut UErrorCode) -> *mut UDateIntervalFormat;
    pub fn udtitvfmt_openResult(ec: *mut UErrorCode) -> *mut UFormattedDateInterval;
    pub fn udtitvfmt_resultAsValue(uresult: *const UFormattedDateInterval, ec: *mut UErrorCode) -> *const UFormattedValue;
    // Date-time pattern generation. (`unicode/udatpg.h`)
    pub fn udatpg_close(dtpg: *mut UDateTimePatternGenerator);
    pub fn udatpg_getBestPatternWithOptions(dtpg: *mut UDateTimePatternGenerator, skeleton: *const u16, length: i32, options: UDateTimePatternMatchOptions, best_pattern: *mut u16, capacity: i32, p_error_code: *mut UErrorCode) -> i32;
    pub fn udatpg_getFieldDisplayName(dtpg: *const UDateTimePatternGenerator, field: UDateTimePatternField, width: UDateTimePGDisplayWidth, field_name: *mut u16, capacity: i32, p_error_code: *mut UErrorCode) -> i32;
    pub fn udatpg_getSkeleton(unused_dtpg: *mut UDateTimePatternGenerator, pattern: *const u16, length: i32, skeleton: *mut u16, capacity: i32, p_error_code: *mut UErrorCode) -> i32;
    pub fn udatpg_open(locale: *const c_char, p_error_code: *mut UErrorCode) -> *mut UDateTimePatternGenerator;
    // String enumerations. (`unicode/uenum.h`)
    pub fn uenum_close(en: *mut UEnumeration);
    pub fn uenum_count(en: *mut UEnumeration, status: *mut UErrorCode) -> i32;
    pub fn uenum_next(en: *mut UEnumeration, result_length: *mut i32, status: *mut UErrorCode) -> *const c_char;
    pub fn uenum_unext(en: *mut UEnumeration, result_length: *mut i32, status: *mut UErrorCode) -> *const u16;
    // Field position iterators. (`unicode/ufieldpositer.h`)
    pub fn ufieldpositer_close(fpositer: *mut UFieldPositionIterator);
    pub fn ufieldpositer_next(fpositer: *mut UFieldPositionIterator, begin_index: *mut i32, end_index: *mut i32) -> i32;
    pub fn ufieldpositer_open(status: *mut UErrorCode) -> *mut UFieldPositionIterator;
    // Formatted numbers. (`unicode/uformattednumber.h`)
    pub fn unumf_closeResult(uresult: *mut UFormattedNumber);
    pub fn unumf_openResult(ec: *mut UErrorCode) -> *mut UFormattedNumber;
    pub fn unumf_resultGetAllFieldPositions(uresult: *const UFormattedNumber, ufpositer: *mut UFieldPositionIterator, ec: *mut UErrorCode);
    pub fn unumf_resultToString(uresult: *const UFormattedNumber, buffer: *mut u16, buffer_capacity: i32, ec: *mut UErrorCode) -> i32;
    // Formatted values and constrained field positions. (`unicode/uformattedvalue.h`)
    pub fn ucfpos_close(ucfpos: *mut UConstrainedFieldPosition);
    pub fn ucfpos_constrainCategory(ucfpos: *mut UConstrainedFieldPosition, category: i32, ec: *mut UErrorCode);
    pub fn ucfpos_constrainField(ucfpos: *mut UConstrainedFieldPosition, category: i32, field: i32, ec: *mut UErrorCode);
    pub fn ucfpos_getCategory(ucfpos: *const UConstrainedFieldPosition, ec: *mut UErrorCode) -> i32;
    pub fn ucfpos_getField(ucfpos: *const UConstrainedFieldPosition, ec: *mut UErrorCode) -> i32;
    pub fn ucfpos_getIndexes(ucfpos: *const UConstrainedFieldPosition, p_start: *mut i32, p_limit: *mut i32, ec: *mut UErrorCode);
    pub fn ucfpos_open(ec: *mut UErrorCode) -> *mut UConstrainedFieldPosition;
    pub fn ucfpos_reset(ucfpos: *mut UConstrainedFieldPosition, ec: *mut UErrorCode);
    pub fn ufmtval_getString(ufmtval: *const UFormattedValue, p_length: *mut i32, ec: *mut UErrorCode) -> *const u16;
    pub fn ufmtval_nextPosition(ufmtval: *const UFormattedValue, ucfpos: *mut UConstrainedFieldPosition, ec: *mut UErrorCode) -> UBool;
    // UTS #46 domain names (the URL Standard's hosts). (`unicode/uidna.h`)
    pub fn uidna_nameToASCII(idna: *const UIDNA, name: *const u16, length: i32, dest: *mut u16, capacity: i32, info: *mut UIDNAInfo, error_code: *mut UErrorCode) -> i32;
    pub fn uidna_openUTS46(options: u32, error_code: *mut UErrorCode) -> *mut UIDNA;
    // Locale display names. (`unicode/uldnames.h`)
    pub fn uldn_close(ldn: *mut ULocaleDisplayNames);
    pub fn uldn_keyValueDisplayName(ldn: *const ULocaleDisplayNames, key: *const c_char, value: *const c_char, result: *mut u16, max_result_size: i32, p_error_code: *mut UErrorCode) -> i32;
    pub fn uldn_localeDisplayName(ldn: *const ULocaleDisplayNames, locale: *const c_char, result: *mut u16, max_result_size: i32, p_error_code: *mut UErrorCode) -> i32;
    pub fn uldn_openForContext(locale: *const c_char, contexts: *mut UDisplayContext, length: i32, p_error_code: *mut UErrorCode) -> *mut ULocaleDisplayNames;
    pub fn uldn_regionDisplayName(ldn: *const ULocaleDisplayNames, region: *const c_char, result: *mut u16, max_result_size: i32, p_error_code: *mut UErrorCode) -> i32;
    pub fn uldn_scriptDisplayName(ldn: *const ULocaleDisplayNames, script: *const c_char, result: *mut u16, max_result_size: i32, p_error_code: *mut UErrorCode) -> i32;
    // List formatting. (`unicode/ulistformatter.h`)
    pub fn ulistfmt_close(listfmt: *mut UListFormatter);
    pub fn ulistfmt_closeResult(uresult: *mut UFormattedList);
    pub fn ulistfmt_format(listfmt: *const UListFormatter, strings: *const *const u16, string_lengths: *const i32, string_count: i32, result: *mut u16, result_capacity: i32, status: *mut UErrorCode) -> i32;
    pub fn ulistfmt_formatStringsToResult(listfmt: *const UListFormatter, strings: *const *const u16, string_lengths: *const i32, string_count: i32, uresult: *mut UFormattedList, status: *mut UErrorCode);
    pub fn ulistfmt_openForType(locale: *const c_char, kind: UListFormatterType, width: UListFormatterWidth, status: *mut UErrorCode) -> *mut UListFormatter;
    pub fn ulistfmt_openResult(ec: *mut UErrorCode) -> *mut UFormattedList;
    pub fn ulistfmt_resultAsValue(uresult: *const UFormattedList, ec: *mut UErrorCode) -> *const UFormattedValue;
    // Locale identifiers. (`unicode/uloc.h`)
    pub fn uloc_addLikelySubtags(locale_id: *const c_char, maximized_locale_id: *mut c_char, maximized_locale_idcapacity: i32, err: *mut UErrorCode) -> i32;
    pub fn uloc_canonicalize(locale_id: *const c_char, name: *mut c_char, name_capacity: i32, err: *mut UErrorCode) -> i32;
    pub fn uloc_countAvailable() -> i32;
    pub fn uloc_forLanguageTag(langtag: *const c_char, locale_id: *mut c_char, locale_idcapacity: i32, parsed_length: *mut i32, err: *mut UErrorCode) -> i32;
    pub fn uloc_getAvailable(n: i32) -> *const c_char;
    pub fn uloc_getBaseName(locale_id: *const c_char, name: *mut c_char, name_capacity: i32, err: *mut UErrorCode) -> i32;
    pub fn uloc_getCharacterOrientation(locale_id: *const c_char, status: *mut UErrorCode) -> ULayoutType;
    pub fn uloc_getCountry(locale_id: *const c_char, country: *mut c_char, country_capacity: i32, err: *mut UErrorCode) -> i32;
    pub fn uloc_getDefault() -> *const c_char;
    pub fn uloc_getKeywordValue(locale_id: *const c_char, keyword_name: *const c_char, buffer: *mut c_char, buffer_capacity: i32, status: *mut UErrorCode) -> i32;
    pub fn uloc_getLanguage(locale_id: *const c_char, language: *mut c_char, language_capacity: i32, err: *mut UErrorCode) -> i32;
    pub fn uloc_getScript(locale_id: *const c_char, script: *mut c_char, script_capacity: i32, err: *mut UErrorCode) -> i32;
    pub fn uloc_minimizeSubtags(locale_id: *const c_char, minimized_locale_id: *mut c_char, minimized_locale_idcapacity: i32, err: *mut UErrorCode) -> i32;
    pub fn uloc_openKeywords(locale_id: *const c_char, status: *mut UErrorCode) -> *mut UEnumeration;
    pub fn uloc_setDefault(locale_id: *const c_char, status: *mut UErrorCode);
    pub fn uloc_setKeywordValue(keyword_name: *const c_char, keyword_value: *const c_char, buffer: *mut c_char, buffer_capacity: i32, status: *mut UErrorCode) -> i32;
    pub fn uloc_toLanguageTag(locale_id: *const c_char, langtag: *mut c_char, langtag_capacity: i32, strict: UBool, err: *mut UErrorCode) -> i32;
    pub fn uloc_toUnicodeLocaleType(keyword: *const c_char, value: *const c_char) -> *const c_char;
    // Legacy number formats. (`unicode/unum.h`)
    pub fn unum_close(fmt: *mut UNumberFormat);
    pub fn unum_open(style: UNumberFormatStyle, pattern: *const u16, pattern_length: i32, locale: *const c_char, parse_err: *mut UParseError, status: *mut UErrorCode) -> *mut UNumberFormat;
    pub fn unum_setAttribute(fmt: *mut UNumberFormat, attr: UNumberFormatAttribute, new_value: i32);
    // Number formatting by skeleton. (`unicode/unumberformatter.h`)
    pub fn unumf_close(uformatter: *mut UNumberFormatter);
    pub fn unumf_formatDecimal(uformatter: *const UNumberFormatter, value: *const c_char, value_len: i32, uresult: *mut UFormattedNumber, ec: *mut UErrorCode);
    pub fn unumf_formatDouble(uformatter: *const UNumberFormatter, value: f64, uresult: *mut UFormattedNumber, ec: *mut UErrorCode);
    pub fn unumf_openForSkeletonAndLocale(skeleton: *const u16, skeleton_len: i32, locale: *const c_char, ec: *mut UErrorCode) -> *mut UNumberFormatter;
    // Number range formatting. (`unicode/unumberrangeformatter.h`)
    pub fn unumrf_close(uformatter: *mut UNumberRangeFormatter);
    pub fn unumrf_closeResult(uresult: *mut UFormattedNumberRange);
    pub fn unumrf_formatDecimalRange(uformatter: *const UNumberRangeFormatter, first: *const c_char, first_len: i32, second: *const c_char, second_len: i32, uresult: *mut UFormattedNumberRange, ec: *mut UErrorCode);
    pub fn unumrf_formatDoubleRange(uformatter: *const UNumberRangeFormatter, first: f64, second: f64, uresult: *mut UFormattedNumberRange, ec: *mut UErrorCode);
    pub fn unumrf_openForSkeletonWithCollapseAndIdentityFallback(skeleton: *const u16, skeleton_len: i32, collapse: UNumberRangeCollapse, identity_fallback: UNumberRangeIdentityFallback, locale: *const c_char, perror: *mut UParseError, ec: *mut UErrorCode) -> *mut UNumberRangeFormatter;
    pub fn unumrf_openResult(ec: *mut UErrorCode) -> *mut UFormattedNumberRange;
    pub fn unumrf_resultAsValue(uresult: *const UFormattedNumberRange, ec: *mut UErrorCode) -> *const UFormattedValue;
    // Numbering systems. (`unicode/unumsys.h`)
    pub fn unumsys_close(unumsys: *mut UNumberingSystem);
    pub fn unumsys_getName(unumsys: *const UNumberingSystem) -> *const c_char;
    pub fn unumsys_isAlgorithmic(unumsys: *const UNumberingSystem) -> UBool;
    pub fn unumsys_open(locale: *const c_char, status: *mut UErrorCode) -> *mut UNumberingSystem;
    pub fn unumsys_openAvailableNames(status: *mut UErrorCode) -> *mut UEnumeration;
    pub fn unumsys_openByName(name: *const c_char, status: *mut UErrorCode) -> *mut UNumberingSystem;
    // Plural rules. (`unicode/upluralrules.h`)
    pub fn uplrules_close(uplrules: *mut UPluralRules);
    pub fn uplrules_getKeywords(uplrules: *const UPluralRules, status: *mut UErrorCode) -> *mut UEnumeration;
    pub fn uplrules_openForType(locale: *const c_char, kind: UPluralType, status: *mut UErrorCode) -> *mut UPluralRules;
    pub fn uplrules_selectForRange(uplrules: *const UPluralRules, urange: *const UFormattedNumberRange, keyword: *mut u16, capacity: i32, status: *mut UErrorCode) -> i32;
    pub fn uplrules_selectFormatted(uplrules: *const UPluralRules, number: *const UFormattedNumber, keyword: *mut u16, capacity: i32, status: *mut UErrorCode) -> i32;
    // Relative date-time formatting. (`unicode/ureldatefmt.h`)
    pub fn ureldatefmt_close(reldatefmt: *mut URelativeDateTimeFormatter);
    pub fn ureldatefmt_closeResult(ufrdt: *mut UFormattedRelativeDateTime);
    pub fn ureldatefmt_formatNumericToResult(reldatefmt: *const URelativeDateTimeFormatter, offset: f64, unit: URelativeDateTimeUnit, result: *mut UFormattedRelativeDateTime, status: *mut UErrorCode);
    pub fn ureldatefmt_formatToResult(reldatefmt: *const URelativeDateTimeFormatter, offset: f64, unit: URelativeDateTimeUnit, result: *mut UFormattedRelativeDateTime, status: *mut UErrorCode);
    pub fn ureldatefmt_open(locale: *const c_char, nf_to_adopt: *mut UNumberFormat, width: UDateRelativeDateTimeFormatterStyle, capitalization_context: UDisplayContext, status: *mut UErrorCode) -> *mut URelativeDateTimeFormatter;
    pub fn ureldatefmt_openResult(ec: *mut UErrorCode) -> *mut UFormattedRelativeDateTime;
    pub fn ureldatefmt_resultAsValue(ufrdt: *const UFormattedRelativeDateTime, ec: *mut UErrorCode) -> *const UFormattedValue;
    // Resource bundles. (`unicode/ures.h`)
    pub fn ures_close(resource_bundle: *mut UResourceBundle);
    pub fn ures_getByKey(resource_bundle: *const UResourceBundle, key: *const c_char, fill_in: *mut UResourceBundle, status: *mut UErrorCode) -> *mut UResourceBundle;
    pub fn ures_getStringByKey(res_b: *const UResourceBundle, key: *const c_char, len: *mut i32, status: *mut UErrorCode) -> *const u16;
    pub fn ures_open(package_name: *const c_char, locale: *const c_char, status: *mut UErrorCode) -> *mut UResourceBundle;
    // Unicode sets. (`unicode/uset.h`)
    pub fn uset_applyIntPropertyValue(set: *mut USet, prop: i32, value: i32, ec: *mut UErrorCode);
    pub fn uset_close(set: *mut USet);
    pub fn uset_getItem(set: *const USet, item_index: i32, start: *mut i32, end: *mut i32, str: *mut u16, str_capacity: i32, ec: *mut UErrorCode) -> i32;
    pub fn uset_getItemCount(set: *const USet) -> i32;
    pub fn uset_openEmpty() -> *mut USet;
    // Unicode character properties. (`unicode/uchar.h`)
    pub fn u_hasBinaryProperty(c: i32, which: i32) -> UBool;
    pub fn u_getIntPropertyValue(c: i32, which: i32) -> i32;
    pub fn u_getPropertyValueEnum(property: i32, alias: *const c_char) -> i32;
    pub fn u_getPropertyValueName(property: i32, value: i32, name_choice: i32) -> *const c_char;
    // String case mapping. (`unicode/ustring.h`)
    pub fn u_strToLower(dest: *mut u16, dest_capacity: i32, src: *const u16, src_length: i32, locale: *const c_char, p_error_code: *mut UErrorCode) -> i32;
    pub fn u_strToUpper(dest: *mut u16, dest_capacity: i32, src: *const u16, src_length: i32, locale: *const c_char, p_error_code: *mut UErrorCode) -> i32;
    // Error names. (`unicode/utypes.h`)
    pub fn u_errorName(code: UErrorCode) -> *const c_char;
    // Versions (`process.versions.icu` / `.unicode`). (`unicode/uversion.h`, `unicode/uchar.h`)
    pub fn u_getVersion(version_array: *mut u8);
    pub fn u_getUnicodeVersion(version_array: *mut u8);
    pub fn u_versionToString(version_array: *const u8, version_string: *mut c_char);
    // Intl.RelativeTimeFormat's `format` (component: Intl.IntlLocaleNames). (`unicode/ureldatefmt.h`)
    pub fn ureldatefmt_format(reldatefmt: *const URelativeDateTimeFormatter, offset: f64, unit: URelativeDateTimeUnit, result: *mut u16, result_capacity: i32, status: *mut UErrorCode) -> i32;
    pub fn ureldatefmt_formatNumeric(reldatefmt: *const URelativeDateTimeFormatter, offset: f64, unit: URelativeDateTimeUnit, result: *mut u16, result_capacity: i32, status: *mut UErrorCode) -> i32;
}

/// Runs a buffer-producing ICU function, growing the buffer once to the length it reports.
///
/// `call(buffer, capacity, status)` returns the full length of the result. The result is
/// the units written; the error is the ICU status of a failed call.
///
/// # Errors
/// The status of the final call when it is a failure.
pub fn fill_u16(mut call: impl FnMut(*mut u16, i32, &mut UErrorCode) -> i32) -> Result<Vec<u16>, UErrorCode> {
    fill(&mut call)
}

/// [`fill_u16`] for functions producing `char` text (locale IDs, keywords, names).
///
/// # Errors
/// The status of the final call when it is a failure.
pub fn fill_bytes(mut call: impl FnMut(*mut c_char, i32, &mut UErrorCode) -> i32) -> Result<Vec<u8>, UErrorCode> {
    let bytes: Vec<c_char> = fill(&mut call)?;
    Ok(bytes.into_iter().map(|byte| byte as u8).collect())
}

fn fill<T: Copy + Default>(call: &mut dyn FnMut(*mut T, i32, &mut UErrorCode) -> i32) -> Result<Vec<T>, UErrorCode> {
    let mut buffer = vec![T::default(); 32];
    let mut status = U_ZERO_ERROR;
    let length = call(buffer.as_mut_ptr(), buffer.len() as i32, &mut status);
    if status == U_BUFFER_OVERFLOW_ERROR || (!failure(status) && length as usize > buffer.len()) {
        // One more unit leaves room for a terminator, so the retry never warns
        // `U_STRING_NOT_TERMINATED_WARNING` (as `callBufferProducingFunction` does).
        buffer = vec![T::default(); length.max(0) as usize + 1];
        status = U_ZERO_ERROR;
        let length = call(buffer.as_mut_ptr(), buffer.len() as i32, &mut status);
        if failure(status) {
            return Err(status);
        }
        buffer.truncate(length.max(0) as usize);
        return Ok(buffer);
    }
    if failure(status) {
        return Err(status);
    }
    buffer.truncate(length.max(0) as usize);
    Ok(buffer)
}

/// Owns an ICU object and closes it with its `*_close` function when dropped.
pub struct Owned<T> {
    pointer: *mut T,
    close: unsafe extern "C" fn(*mut T),
}

impl<T> Owned<T> {
    /// Takes ownership of `pointer` (which may be null: dropping then does nothing).
    ///
    /// # Safety
    /// `pointer` is null or a live object that `close` frees, owned by no one else.
    pub const unsafe fn new(pointer: *mut T, close: unsafe extern "C" fn(*mut T)) -> Self {
        Self { pointer, close }
    }

    /// The object.
    pub const fn get(&self) -> *mut T {
        self.pointer
    }

    /// Whether the object is null (its constructor failed).
    pub const fn is_null(&self) -> bool {
        self.pointer.is_null()
    }
}

impl<T> Drop for Owned<T> {
    fn drop(&mut self) {
        if !self.pointer.is_null() {
            // SAFETY: `new`'s contract: a live object `close` frees, owned only here.
            unsafe { (self.close)(self.pointer) };
        }
    }
}

/// The strings of an ICU `char` enumeration (`uenum_next`), which it closes.
///
/// # Safety
/// `enumeration` is null or a live enumeration owned by the caller.
///
/// # Errors
/// The ICU status of a failed step.
pub unsafe fn take_strings(enumeration: *mut UEnumeration) -> Result<Vec<String>, UErrorCode> {
    // SAFETY: the caller hands over ownership of a live (or null) enumeration.
    let owned = unsafe { Owned::new(enumeration, uenum_close) };
    let mut out = Vec::new();
    if owned.is_null() {
        return Ok(out);
    }
    loop {
        let mut status = U_ZERO_ERROR;
        let mut length = 0;
        // SAFETY: a live enumeration; ICU writes the length and status.
        let item = unsafe { uenum_next(owned.get(), &raw mut length, &raw mut status) };
        if failure(status) {
            return Err(status);
        }
        if item.is_null() {
            return Ok(out);
        }
        // SAFETY: ICU returns `length` valid bytes, live until the next call.
        let bytes = unsafe { core::slice::from_raw_parts(item.cast::<u8>(), length.max(0) as usize) };
        out.push(String::from_utf8_lossy(bytes).into_owned());
    }
}
