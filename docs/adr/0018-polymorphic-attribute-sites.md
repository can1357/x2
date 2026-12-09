# 0018 — Polymorphic attribute load sites

## Context

The original cache design fixed the inline caches as "Monomorphic only. A site that keeps missing reverts
to the generic opcode." After the round-1 performance work, `--cache-stats` on richards and
deltablue showed 39 and 47 attribute sites `disabled`: sites that specialised, missed, came back
for another receiver type and ran out of re-specialisations (`MAX_RESPECS`). Almost all of them
are base-class methods reading `self.x` on three to five subclasses (richards' `TaskState`/`Task`
family, deltablue's `Constraint` subclasses). A disabled site runs the canonical `LOAD_ATTR` on
every execution, through the generic lookup.

Round-2 profiles (`target/prof2/*.threaded.top.txt`, 1 ms samples) show what that costs:
- deltablue: `generic::LOAD_ATTR` 19 samples, with `mro::lookup_cached` 29, `dict::str_entry` 25,
  `attrs::generic_getattr` 16 and `attribute::lookup` 15 mostly under it;
- richards: `generic::LOAD_ATTR` 13, `dict::str_entry` 39, `mro::lookup_cached` 27,
  `attribute::lookup` 21 and `attribute::check_name` 19 mostly under it.

That is about a quarter of each kernel's samples. Each such load is a hash probe of the MRO
cache and of the instance namespace instead of one compare and one load.

## Decision

`LOAD_ATTR` gets one polymorphic form, `0xca LOAD_ATTR_POLY`. Nothing else becomes polymorphic.
`STORE_ATTR`, `LOAD_METHOD`, the call forms, items and iteration stay monomorphic. That is the
whole of the deviation from §2.6; extending it needs numbers and a new ADR.

**Bound.** At most `POLY_WAYS = 4` receiver types per site. Entries are instance plans only:
`LOAD_ATTR_SLOT` (field), `LOAD_ATTR_DICT` (inline value), `LOAD_ATTR_NAMESPACE` (`__dict__`
entry) and
`LOAD_ATTR_CLASS` for instances (`aux_version == 0`, with its NoDict shadow check). Module and
class receivers and properties stay monomorphic.

**Record.** `AttrCache` gains:
- `form: u8`, the opcode byte of the last monomorphic plan written to the record;
- `type_addr: usize`, the address of the receiver type that plan was written for (identity
  only; a freed type whose address is reused can only cost a way, never a wrong hit, since
  hits compare versions);
- `poly: *mut PolyAttr`, null until the site first goes polymorphic.

`PolyAttr { len: u32, entries: [PolyEntry; 4] }`, where `PolyEntry { type_addr, type_version,
index, aux_version, form, cached }` is a monomorphic record without the name and state. It is one
`Rt::buffer_alloc`, allocated outside the heap and never collected. The owning `Code` releases
it in `release` and traces each entry's `cached` in `trace`. Writing an entry is followed by
`rt.barrier(code)`, as for every record.

**Guard order.** Read the receiver's type version once. Scan the `len` entries for an equal
`type_version` (at most four compares). Then run that entry's monomorphic hit check: the same
`instance::field`, `instance::inline_value_unchecked`, `attrs::dict_value` and `attrs::method_hit` helpers
the monomorphic forms use, including the namespace keys version and the shadow check. A miss
anywhere is the ordinary `quicken::miss` followed by one canonical `LOAD_ATTR`.

**Life cycle: mono, then poly, then generic, never thrashing.**
1. The first specialisation is monomorphic, as before.
2. After `MISS_LIMIT` misses the byte reverts to `LOAD_ATTR` and the site re-specialises for the
   receiver at hand. If that receiver's plan is an instance plan for a different *type* than
   the recorded monomorphic one (`type_addr`, the type's address, compared and never
   dereferenced; `form`, `type_version` still valid), the old plan and the new one become two
   entries and `LOAD_ATTR_POLY` is installed. The same type with a new version (the type or
   an instance's shared keys changed) re-specialises monomorphically: the old version can
   never match again, so keeping it would waste a way and a guard.
3. Further re-specialisations of a polymorphic site do one of three things:
   - replace the entry for the same type (by address: the type changed and got a new
     version);
   - append, while fewer than four entries are in use;
   - restart from the new entry alone, when all four are in use.
4. Every install counts toward `MAX_RESPECS` exactly as before. A megamorphic site therefore
   ends `DISABLED` after the same number of re-specialisations as under the monomorphic rule.
   Polymorphism adds no new way to cycle.

**Invalidation.** None is explicit, as for every record. Type versions are globally unique and
re-assigned on any change to the type, its bases or its MRO, so a stale entry never matches. A
namespace entry also guards the namespace's keys version.

**Modes.**
- `--no-quicken`: every record starts `DISABLED`, so nothing is installed.
- `--deopt-stress`: a poisoned install writes `POISON` into the entry it added, so that entry
  misses and cycles. The `STRESS`/`DEOPT` drivers run canonical `LOAD_ATTR` for the quickened
  byte at random, as for every form. `MISS_LIMIT` is 1 there, so mono → poly → canonical
  transitions are exercised constantly.

**Statistics.** `LOAD_ATTR_POLY` is an `attr` form like the others. Its executions count as
quickened executions, its misses as misses (`hits = executions − misses`), and its installs as
`specialised`. The attribute hit rate keeps its meaning: a polymorphic hit is a cache
hit, and a polymorphic miss is a miss.

## Evidence

Profiles and counts as above (round 2). Before/after numbers for richards and deltablue, and the
`--cache-stats` `attr` line, will be recorded here from the next benchmark round.

## Consequences

- Memory: `AttrCache` grows from 32 to 56 bytes, and a polymorphic site allocates one
  `PolyAttr` (136 bytes), only at sites that actually went polymorphic.
- A polymorphic hit costs one more load and up to three more compares than a monomorphic hit.
  Monomorphic sites are untouched.
- JIT: a trace through a `LOAD_ATTR_POLY` site records the entry that matched, with a
  type-version guard, exactly as it would for the monomorphic form of that entry.

## Alternatives rejected

- Keeping §2.6 as written leaves a quarter of richards' and deltablue's time in the generic
  lookup.
- Polymorphic stores and methods were rejected for now. The profiles show `method_lookup` at 13
  samples in deltablue, smaller than the loads, and polymorphic stores mostly occur in
  constructors, which the objects crate's appending inline-value stores now serve monomorphically. They
  can follow with numbers.
- Unbounded or larger caches (megamorphic tables) were rejected: they add a hash probe that the
  generic path already pays.
