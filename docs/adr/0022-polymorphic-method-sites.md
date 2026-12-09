# ADR 0022: Polymorphic method sites (`LOAD_METHOD_POLY`)

## Status

Accepted (performance wave after Gate 5). Extends ADR 0018, which made `LOAD_ATTR` the only
polymorphic form and required a new ADR with numbers for any extension.

## Context

`LOAD_METHOD` sites in base-class code see several receiver types: deltablue calls
`self.output()`, `self.mark_inputs(...)`, `c.is_satisfied()` and similar on the `Constraint`
subclasses, richards on the `Task` subclasses. The monomorphic `LOAD_METHOD_FUNC` misses on
every other type, re-specialises until `MAX_RESPECS`, and the site ends `DISABLED`, running the
canonical `LOAD_METHOD` on every execution.

The threaded profile of deltablue (1 ms samples, run five times) shows that cost:
`ops::access::method_lookup` 58 samples, `mro::lookup_cached` 44 (mostly under it) and
`generic::LOAD_METHOD` 27, about 6.5% of the kernel, where a hit is a version compare and two
register writes.

## Decision

`LOAD_METHOD` gets one polymorphic form, `0xc3 LOAD_METHOD_POLY`, built exactly like
`LOAD_ATTR_POLY` and sharing its record layout (`AttrCache::poly`, at most `POLY_WAYS = 4`
`PolyEntry`s):

- Entries are `LOAD_METHOD_FUNC` plans only (`MethodPlan::Method`: type version, the function
  in `cached`, the NoDict field or `u32::MAX` in `index`). Module receivers
  (`LOAD_METHOD_MODULE`) stay monomorphic; entries of one site are all of one family.
- A site goes polymorphic under the same rule as ADR 0018: when it re-specialises
  (`respecs >= 1`) for a receiver type (`type_addr`) other than the one its last monomorphic
  `LOAD_METHOD_FUNC` plan recorded. Replacement of a same-type entry, appending, restarting
  when full, `MAX_RESPECS`, `--deopt-stress` poisoning (`POISON` in the newest entry) and
  `--no-quicken` behave as for `LOAD_ATTR_POLY`.
- The hit reads the receiver's type version once, scans at most four entries, then runs that
  entry's `attrs::method_hit` (version and shadow check). It writes the function to `R[A]`
  and the receiver to `R[A+2]`, the same window as `LOAD_METHOD_FUNC`, so the paired
  `CALL_METHOD` forms need no change (`CALL_METHOD_PY_EXACT` in `vm/src/ops/calls.rs` guards on an exact
  Python function of the window's arity, not on one callee identity).

`STORE_ATTR`, items, calls and iteration stay monomorphic.

## Consequences

- One more quickened byte in the `LOAD_METHOD` family; statistics count it as an `attr` form.
- The miss path is unchanged: `quicken::miss`, then canonical `LOAD_METHOD`.
- Expected effect: the deltablue and richards method sites stop ending `DISABLED`; the 6.5% of
  deltablue above becomes a few compares per call.
