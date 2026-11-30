# 0219 — `_datetime` as native types with packed fields

## Context

`_datetime` was `_pydatetime`'s source compiled with its private `__slots__` renamed
(`_year` → `_x2_year`), plus a few native methods patched onto the Python classes. Importing it
cost 2.5–3.3 ms (a module of Python to compile and run at every start), `dt + td` ran a dozen
Python frames (1.9 µs against CPython's 60 ns), and `datetime.now()` 3.1 µs. The plan
(`docs/roadmap/stdlib-in-rust.md`, unit 3.24) makes them CPython's C types in Rust.

## Decision

1. `date`, `time`, `datetime`, `timedelta`, `tzinfo`, `timezone` and `IsoCalendarDate` are
   static types (`typeops::new_static_type`, module `datetime`), built once per interpreter
   and kept across re-imports (ADR 0115). `_datetime`'s import builds them and nothing else.
2. State lives in leading instance fields as immediate ints, packed in the order of CPython's
   `data` bytes (`capi::datetime_fields`): a date as `year << 16 | month << 8 | day`, a time
   of day as `fold << 45 | hour << 40 | minute << 32 | second << 24 | microsecond`, a
   timedelta as three fields. Packed values compare as `memcmp` compares the C struct, so
   comparisons and hashes read one word each. The tzinfo is a field; hashes are cached in a
   field that starts unbound. Subclasses append their fields after these, so the indices
   hold for every instance, and a subclass may define any attribute name.
3. Each method follows its C function, including where it calls Python: `tzinfo.utcoffset`,
   `dst` and `tzname` through attribute lookup (a `timezone` answers from its fields, which is
   unobservable since it is final and immutable), `self.isoformat()` from `__str__` and
   `self.timetuple()` from `strftime` on subclasses, `time.strftime`/`time.time`/
   `time.struct_time` looked up at call time, `_strptime` hooks, and `cls(...)` (with
   `fold=1` as a keyword) for results of a subclass. Exact results are allocated directly.
   `timedelta(0)` and `timezone.utc` are singletons.
4. Arguments bind with 3.15's Argument Clinic messages (`date() takes at most 3 arguments`,
   `timezone() argument 'offset' must be datetime.timedelta, not int`).
5. The binary special methods carry typed entries (ADR 0184) over `Value` arguments:
   `timedelta`'s arithmetic allocates and may raise; `date`'s and `timedelta`'s comparisons
   are pure; `datetime`'s may call Python (a tzinfo, a subclass) and declare every effect.
   `toordinal`, `weekday`, `isoweekday` and `total_seconds` read immutable fields and are
   pure. `now` and `fromtimestamp` have none: the class they are called on is the bound
   receiver, which typed entries do not receive.

## Consequences

- `import _datetime` builds seven types; `datetime + timedelta` is one native call and one
  allocation in the interpreter. Traces step binary operators on instances through `CALLG`
  until the recorder calls native special methods through their typed entries.
- The datetime C API reads and writes the same fields (`capi::datetime`), so C subclasses
  (`zoneinfo.ZoneInfo`, pandas' `_Timestamp`) see CPython's struct values in their mirrors.
- Library frames of `_pydatetime` no longer appear in tracebacks of `datetime` calls, and its
  functions are no longer reachable from `datetime`'s classes.

## Alternatives rejected

- Keeping `_pydatetime` with more native methods patched on: import still compiles and runs
  2,600 lines, and every remaining method keeps Python's frame cost.
- A native payload (ADR 0010) per object: an extra header word and a type-id check per read
  for state that fits in three immediate fields.
