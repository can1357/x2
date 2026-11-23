//! Time zones as JSC resolves them: the IANA identifier table (`intlAvailableTimeZoneEntries`),
//! the default time zone (`DateCache::defaultTimeZone`, the host's zone unless overridden by
//! `TZ` writes or `bun:jsc`'s `setTimeZone`), and the ICU calendar `Date` uses for local time
//! offsets and zone names (`DateCache::calculateLocalTimeOffset`, `timeZoneDisplayName`).

use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::CString;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex};

use abi::Value;
use objects::{MethodDef, PyResult, Rt, SigEffects};

use super::{arg, array, natives, rust, str_value};

pub(super) static FUNCTIONS: &[MethodDef] = natives! {
    "defaultTimeZone" => default_time_zone_native();
    "resolveTimeZone" => resolve_time_zone(name);
    "setTimeZoneOverride" => set_time_zone_override_native(name):
        SigEffects::WRITES.union(SigEffects::ALLOCATES).union(SigEffects::THROWS);
};

/// `isUTCEquivalent`.
fn is_utc_equivalent(name: &str) -> bool {
    matches!(name, "Etc/UTC" | "Etc/GMT" | "GMT")
}

/// `isNonIANA`: ICU's legacy three-letter zones.
fn is_non_iana(name: &str) -> bool {
    matches!(
        name,
        "ACT" | "AET" | "AGT" | "ART" | "AST" | "BET" | "BST" | "CAT" | "CNT" | "CST" | "CTT" | "EAT" | "ECT" | "IET"
            | "IST" | "JST" | "MIT" | "NET" | "NST" | "PLT" | "PNT" | "PRT" | "PST" | "SST" | "VST"
    )
}

/// `isValidTimeZoneNameFromICUTimeZone`.
fn is_valid_icu_name(name: &str) -> bool {
    if name.starts_with("SystemV/") {
        return false;
    }
    if name.starts_with("Etc/") {
        return true;
    }
    if !name.contains('/') {
        return name == "UTC" || name == "GMT";
    }
    true
}

fn utf16(text: &str) -> Vec<u16> {
    text.encode_utf16().collect()
}

/// `toPrimaryIanaTimeZoneIdentifier`. Bun on macOS (the system `libicucore`) skips
/// `ucal_getIanaTimeZoneID` and uses CLDR's canonical form; elsewhere ICU 78's IANA
/// primary comes first.
pub(crate) fn to_primary_iana(zone: &[u16]) -> String {
    #[cfg(not(target_os = "macos"))]
    {
        let found = icu::fill_u16(|buffer, capacity, status| {
            // SAFETY: `zone` is live for the call; ICU writes at most `capacity` units.
            unsafe { icu::ucal_getIanaTimeZoneID(zone.as_ptr(), zone.len() as i32, buffer, capacity, status) }
        });
        if let Ok(units) = found {
            let name = String::from_utf16_lossy(&units);
            return if is_utc_equivalent(&name) { "UTC".to_owned() } else { name };
        }
    }
    let found = icu::fill_u16(|buffer, capacity, status| {
        // SAFETY: as above; the system-ID flag is not requested.
        unsafe {
            icu::ucal_getCanonicalTimeZoneID(zone.as_ptr(), zone.len() as i32, buffer, capacity, core::ptr::null_mut(), status)
        }
    });
    if let Ok(units) = found {
        let name = String::from_utf16_lossy(&units);
        return if is_utc_equivalent(&name) { "UTC".to_owned() } else { name };
    }
    String::from_utf16_lossy(zone)
}

/// One accepted identifier and the index of its primary.
struct Entry {
    identifier: String,
    primary: usize,
}

/// The accepted identifiers: primaries first (sorted), then IANA backward-link aliases
/// (sorted), with a case-insensitive index.
struct Table {
    entries: Vec<Entry>,
    primary_count: usize,
    folded: HashMap<String, usize>,
}

static TABLE: LazyLock<Table> = LazyLock::new(build_table);

fn build_table() -> Table {
    let mut status = icu::U_ZERO_ERROR;
    // SAFETY: no region or offset filter; ICU writes the status.
    let canonical = unsafe {
        icu::ucal_openTimeZoneIDEnumeration(
            icu::UCAL_ZONE_TYPE_CANONICAL,
            core::ptr::null(),
            core::ptr::null(),
            &raw mut status,
        )
    };
    // SAFETY: the enumeration is handed over and closed.
    let canonical = unsafe { icu::take_strings(canonical) }.unwrap_or_default();
    let mut primaries: Vec<String> = canonical
        .iter()
        .filter(|name| is_valid_icu_name(name))
        .map(|name| {
            let primary = to_primary_iana(&utf16(name));
            if is_utc_equivalent(&primary) { "UTC".to_owned() } else { primary }
        })
        .collect();
    primaries.sort_unstable();
    primaries.dedup();

    let mut status = icu::U_ZERO_ERROR;
    // SAFETY: ICU writes the status.
    let all = unsafe { icu::take_strings(icu::ucal_openTimeZones(&raw mut status)) }.unwrap_or_default();
    let primary_set: std::collections::HashSet<&str> = primaries.iter().map(String::as_str).collect();
    let mut aliases: Vec<(String, String)> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for name in all {
        if is_non_iana(&name) || primary_set.contains(name.as_str()) {
            continue;
        }
        let primary = to_primary_iana(&utf16(&name));
        if !primary_set.contains(primary.as_str()) || !seen.insert(name.clone()) {
            continue;
        }
        aliases.push((name, primary));
    }
    aliases.sort_unstable();

    let mut entries = Vec::with_capacity(primaries.len() + aliases.len());
    let mut index = HashMap::new();
    for name in primaries {
        index.insert(name.clone(), entries.len());
        entries.push(Entry { primary: entries.len(), identifier: name });
    }
    let primary_count = entries.len();
    for (alias, primary) in aliases {
        let primary = index[&primary];
        entries.push(Entry { identifier: alias, primary });
    }
    let mut folded = HashMap::with_capacity(entries.len());
    for (id, entry) in entries.iter().enumerate() {
        folded.entry(entry.identifier.to_ascii_lowercase()).or_insert(id);
    }
    Table { entries, primary_count, folded }
}

/// `intlResolveTimeZoneID`: the table index of an accepted identifier (exact first, then
/// ASCII case-insensitively).
pub(crate) fn resolve(name: &str) -> Option<usize> {
    let table = &*TABLE;
    let search = |range: &[Entry], offset: usize| {
        range.binary_search_by(|entry| entry.identifier.as_str().cmp(name)).ok().map(|found| found + offset)
    };
    search(&table.entries[..table.primary_count], 0)
        .or_else(|| search(&table.entries[table.primary_count..], table.primary_count))
        .or_else(|| table.folded.get(&name.to_ascii_lowercase()).copied())
}

/// The case-normalized identifier of a table index.
pub(crate) fn identifier(id: usize) -> &'static str {
    &TABLE.entries[id].identifier
}

/// The primary identifier of a table index.
pub(crate) fn primary(id: usize) -> &'static str {
    let table = &*TABLE;
    &table.entries[table.entries[id].primary].identifier
}

/// `AvailablePrimaryTimeZoneIdentifiers`.
pub(super) fn primary_identifiers() -> Vec<String> {
    let table = &*TABLE;
    table.entries[..table.primary_count].iter().map(|entry| entry.identifier.clone()).collect()
}

// ---------------------------------------------------------------------------------------
// The default time zone.
// ---------------------------------------------------------------------------------------

/// The override (`WTF::setTimeZoneOverride`): ICU's canonical ID, or empty for none.
static OVERRIDE: Mutex<Vec<u16>> = Mutex::new(Vec::new());
/// Bumped at every override change, so per-thread caches rebuild.
static EPOCH: AtomicU64 = AtomicU64::new(1);

/// `WTF::setTimeZoneOverride`: an empty name clears the override; otherwise the name must be
/// a zone ICU knows. Whether it was accepted. Callers reset date caches through the epoch.
pub(crate) fn set_override(name: &str) -> bool {
    let units = utf16(name);
    let canonical = if units.is_empty() {
        Vec::new()
    } else {
        let found = icu::fill_u16(|buffer, capacity, status| {
            // SAFETY: `units` is live for the call; ICU writes at most `capacity` units.
            unsafe {
                icu::ucal_getCanonicalTimeZoneID(units.as_ptr(), units.len() as i32, buffer, capacity, core::ptr::null_mut(), status)
            }
        });
        match found {
            Ok(canonical) => canonical,
            Err(_) => return false,
        }
    };
    *OVERRIDE.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = canonical;
    EPOCH.fetch_add(1, Ordering::Release);
    true
}

/// `WTF::getTimeZoneOverride`: the stored override (ICU's canonical ID), `""` when none
/// (what `bun:jsc`'s `setTimeZone` returns).
pub(crate) fn override_name() -> String {
    String::from_utf16_lossy(&OVERRIDE.lock().unwrap_or_else(std::sync::PoisonError::into_inner))
}

/// Per-thread state derived from the default zone: rebuilt when the epoch moves.
struct Zone {
    epoch: u64,
    /// The default zone's identifier (`TimeZone::toString`).
    name: String,
    /// A Gregorian calendar in that zone, proleptic over the ECMAScript range.
    calendar: icu::Owned<icu::UCalendar>,
    /// Standard and daylight display names, computed on first use.
    names: Option<(Option<String>, Option<String>)>,
}

thread_local! {
    static ZONE: RefCell<Option<Zone>> = const { RefCell::new(None) };
}

/// `retrieveTimeZoneInformation`: the override, else the host's zone, resolved to a table
/// entry's primary; `UTC` when neither resolves.
fn compute_default() -> String {
    let mut zone = OVERRIDE.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
    if zone.is_empty() {
        zone = icu::fill_u16(|buffer, capacity, status| {
            // SAFETY: ICU writes at most `capacity` units.
            unsafe { icu::ucal_getHostTimeZone(buffer, capacity, status) }
        })
        .unwrap_or_default();
    }
    let primary = to_primary_iana(&zone);
    match resolve(&primary) {
        Some(id) => identifier(id).to_owned(),
        None => "UTC".to_owned(),
    }
}

/// The smallest time value (`minECMAScriptTime`), where the calendar's Julian cutover goes
/// so that it stays proleptic Gregorian.
const MIN_ECMASCRIPT_TIME: f64 = -8.64e15;

fn with_zone<R>(body: impl FnOnce(&mut Zone) -> R) -> R {
    ZONE.with_borrow_mut(|slot| {
        let epoch = EPOCH.load(Ordering::Acquire);
        if slot.as_ref().is_none_or(|zone| zone.epoch != epoch) {
            let name = compute_default();
            let units = utf16(&name);
            let mut status = icu::U_ZERO_ERROR;
            // SAFETY: `units` is live for the call; an empty locale is ICU's default.
            let calendar = unsafe {
                icu::ucal_open(units.as_ptr(), units.len() as i32, c"".as_ptr(), icu::UCAL_DEFAULT, &raw mut status)
            };
            // SAFETY: the calendar is owned here.
            let calendar = unsafe { icu::Owned::new(calendar, icu::ucal_close) };
            if !calendar.is_null() {
                let mut ignored = icu::U_ZERO_ERROR;
                // SAFETY: a live calendar; "unsupported" is ignored as JSC ignores it.
                unsafe { icu::ucal_setGregorianChange(calendar.get(), MIN_ECMASCRIPT_TIME, &raw mut ignored) };
            }
            *slot = Some(Zone { epoch, name, calendar, names: None });
        }
        body(slot.as_mut().expect("zone state was just built"))
    })
}

/// `DateCache::defaultTimeZone()`'s identifier.
pub(crate) fn default_time_zone() -> String {
    with_zone(|zone| zone.name.clone())
}

/// `calculateLocalTimeOffset`: whether daylight time applies and the total offset (ms) at
/// the UTC instant `time`, or for the local wall time `time` when `local` (the earlier of
/// two readings of a repeated wall time, the offset before a skipped one).
pub(crate) fn local_offset(time: f64, local: bool) -> (bool, f64) {
    with_zone(|zone| {
        if zone.calendar.is_null() {
            return (false, 0.0);
        }
        let calendar = zone.calendar.get();
        let mut status = icu::U_ZERO_ERROR;
        // SAFETY: a live calendar owned by this thread.
        unsafe { icu::ucal_setMillis(calendar, time, &raw mut status) };
        if icu::failure(status) {
            return (false, 0.0);
        }
        let (raw, dst);
        if local {
            let (mut raw_offset, mut dst_offset) = (0, 0);
            // SAFETY: as above; ICU writes both offsets and the status.
            unsafe {
                icu::ucal_getTimeZoneOffsetFromLocal(
                    calendar,
                    icu::UCAL_TZ_LOCAL_FORMER,
                    icu::UCAL_TZ_LOCAL_FORMER,
                    &raw mut raw_offset,
                    &raw mut dst_offset,
                    &raw mut status,
                );
            }
            raw = raw_offset;
            dst = dst_offset;
        } else {
            // SAFETY: as above.
            raw = unsafe { icu::ucal_get(calendar, icu::UCAL_ZONE_OFFSET, &raw mut status) };
            // SAFETY: as above.
            dst = unsafe { icu::ucal_get(calendar, icu::UCAL_DST_OFFSET, &raw mut status) };
        }
        if icu::failure(status) {
            return (false, 0.0);
        }
        (dst != 0, f64::from(raw) + f64::from(dst))
    })
}

/// `DateCache::timeZoneDisplayName`: the default zone's standard or daylight name in the
/// default language (`Date.prototype.toString`'s parenthesized name).
pub(crate) fn display_name(daylight: bool) -> Option<String> {
    with_zone(|zone| {
        if zone.names.is_none() {
            let calendar = zone.calendar.get();
            let language = CString::new(super::locale::default_locale()).unwrap_or_default();
            let name = |kind: icu::UCalendarDisplayNameType| {
                if calendar.is_null() {
                    return None;
                }
                icu::fill_u16(|buffer, capacity, status| {
                    // SAFETY: a live calendar and NUL-terminated locale; ICU writes at most
                    // `capacity` units.
                    unsafe { icu::ucal_getTimeZoneDisplayName(calendar, kind, language.as_ptr(), buffer, capacity, status) }
                })
                .ok()
                .map(|units| String::from_utf16_lossy(&units))
            };
            zone.names = Some((name(icu::UCAL_STANDARD), name(icu::UCAL_DST)));
        }
        let (standard, daylight_name) = zone.names.as_ref().expect("names were just computed");
        if daylight { daylight_name.clone() } else { standard.clone() }
    })
}

// ---------------------------------------------------------------------------------------
// Natives.
// ---------------------------------------------------------------------------------------

fn default_time_zone_native(rt: &mut Rt, _: Value, _: &[Value]) -> PyResult<Value> {
    let name = default_time_zone();
    str_value(rt, &name)
}

/// `resolveTimeZone(name)`: `[identifier, primary]` for an accepted IANA name (the
/// case-normalized identifier and its primary), or `undefined`.
fn resolve_time_zone(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let name = rust(rt, arg(args, 0))?;
    let Some(id) = resolve(&name) else {
        return Ok(Value::UNDEFINED);
    };
    abi::rooted(rt, 2, |rt, roots| {
        let identifier = str_value(rt, identifier(id))?;
        roots.set(0, identifier);
        let primary = str_value(rt, primary(id))?;
        roots.set(1, primary);
        array(rt, &[identifier, primary])
    })
}

/// `setTimeZoneOverride(name)`: whether ICU accepted the zone (`""` clears the override).
fn set_time_zone_override_native(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let name = rust(rt, arg(args, 0))?;
    Ok(Value::from_bool(set_override(&name)))
}
