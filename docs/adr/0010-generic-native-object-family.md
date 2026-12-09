# 0010 — One generic family for Rust-owned native objects

## Context

Each heap object family (`ObjKind`) needs a registration, a tracer, a size function and a
release hook in the collector, and the kind space is small (abi `ObjKind`). The standard library needs many
native types whose state is Rust data rather than Python values: `memoryview` and buffer
exports, compiled regular expressions, hash and random states, I/O buffers. A family per type
would exhaust the kind space and repeat the same unsafe boilerplate dozens of times.

## Decision

One family, `ObjKind::Native` (`objects::native`), stores an inline Rust payload behind a header
word pointing at a static operations table (`type_id`, `trace`, `release`) generated per payload
type from the `unsafe trait NativeObject`. `trace` reports every GC edge, including edges in
Rust-owned containers. The release hook drops the payload exactly once when the collector frees
the object, and may free only owned Rust or native resources. `external_bytes` charges
out-of-heap memory to the heap budget. Downcasting checks the `TypeId`. `memoryview` is such a
payload: it holds an `Rc` export lease that owns the exporter's state independently, so the free
order within a sweep does not matter.

## Evidence

Destruction runs during sweep with no Python and no heap access to other objects, so the
order in which the collector frees objects is irrelevant (`objects/src/buffer.rs` lease
contract).

## Consequences

- New native types need no abi or gc change; their safety burden is the `NativeObject`
  contract.
- Release is deterministic at collection time, not at the last reference (ADR 0009).
- Speed: a payload access is a header load plus a `TypeId` compare; hot types that need
  faster access (exactness checks in handlers) use their registered type (`TypeKey`) instead.
- JIT: native payloads are opaque; traces call their methods through native function
  entries.

## Alternatives rejected

- One `ObjKind` per native type: kind-space exhaustion and duplicated unsafe code.
- Storing Rust state in a side table keyed by object address: an extra lookup per access
  and a second sweep to free entries.
