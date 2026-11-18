# 0046 — Python 3.15 native modules a–l: a native `OrderedDict`, collector statistics, fault dumps

## Context

CPython 3.15 changes several accelerators x2 reimplements (`binascii`, `array`, `_json`,
`_hashlib`/`_hmac`/`_blake2`, `faulthandler`, `gc`, `_codecs`, `_io`, ...). Most changes are
reproduced exactly from `Modules/*.c` of the v3.15.2 tag. A few cannot be, or are only
partly observable, because x2's object model or runtime differs:

- `collections.OrderedDict` used to come from the pure-Python fallback in
  `collections/__init__.py`. 3.15's `pprint` and every repr show the C type's views
  (`odict_keys([...])`, subclasses of `dict_keys`) and iterator (`odict_iterator`), which
  the fallback cannot produce. CPython's C type keeps a linked list beside the dict, so the
  dict's own entry order stays the insertion order while `move_to_end` reorders the list.
- 3.15 `gc.get_stats()` entries and `gc.callbacks` info add `candidates` and `duration`,
  defined by CPython's incremental cycle collector.
- 3.15 `faulthandler` dumps name the OS thread (`Current thread 0x... [name]`) and take a
  `max_threads` cap; x2 runs one mutator per interpreter (ADR 0024).
- 3.15 `_hashlib` words digest errors after OpenSSL's error queue: a fetch failure reads
  `[digital envelope routines] unsupported hash algorithm NAME`; a refusal made before any
  fetch reads `unsupported hash algorithm NAME`, but CPython prefixes it too when an
  earlier failed fetch left a stale entry in the queue.
- CPython ships the `_datetime` accelerator; x2 has always used `_pydatetime`, whose
  3.15 messages differ from the accelerator's for a few `fromisoformat` inputs.

## Decision

- `_collections.OrderedDict` is native (`stdlib/collections/odict.rs`): a dict subclass
  whose order **is** the dict's entry order. A move relocates the entry and repoints its
  bucket, compacting only when there is no space at the requested end. FIFO pops remember
  the first live entry. A per-instance mutation counter (`od_state`) drives
  CPython's `OrderedDict mutated during iteration` / `changed size during iteration`
  checks in iterators, `copy()` and order-sensitive equality. Views are static subtypes of
  the dict views (`odict_keys`, `odict_values`, `odict_items`, module `builtins`) that only
  replace `__iter__`/`__reversed__`. Methods, signatures, messages, `__reduce__`,
  `__dict__` and weak references follow `Objects/odictobject.c`.
  Deviation: dict-level reads that bypass `OrderedDict` (`dict.keys(od)`, `dict.__iter__`,
  `dict.__repr__(od)`) see the `move_to_end` order, where CPython shows insertion order.
- `candidates` counts the objects a collection examined (the young objects a minor freed or
  promoted; every object a major swept) and `duration` the seconds spent in it (marking
  slices included for majors), from `gc::HeapStats` per-kind counters; `start` callbacks
  report 0 and 0.0, as CPython's do. The values are x2's, so programs can only rely on
  their types and relations.
- `faulthandler` prints the name `pthread_getname_np` reports for the dumped thread, and a
  `max_threads` below 1 (0 means 100) writes only `...`, as `PyUnstable_DumpTracebackThreads`
  does before its first thread.
- `_hashlib`/`_hmac` emit the prefix exactly when their own lookup failed by name, i.e. the
  messages of a fresh process; the stale-queue variant is not reproduced.
- `_datetime` stays absent; `datetime` keeps `_pydatetime` with CPython's pure-Python
  messages (identical to CPython run with `_datetime` blocked).

## Consequences

`OrderedDict` reprs, `pprint` output, pickles and errors match CPython 3.15, and the type is
faster than the Python fallback. The bypass-order deviation is visible only through explicit
`dict.` calls on an `OrderedDict` after `move_to_end`. Programs that print `gc` timings or
candidate counts, or depend on the stale OpenSSL prefix, differ from CPython by nature.
