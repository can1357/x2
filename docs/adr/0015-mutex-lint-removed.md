# 0015 — No `parking_lot` rule for mutexes

## Context

The inherited workspace lint configuration (`clippy.toml`) banned `std::sync::Mutex`,
`MutexGuard` and `Mutex::new` in favour of `parking_lot`. x2 restricts external crates to a
pre-approved list, and `parking_lot` is not on it. x2 has one mutator thread per interpreter,
so the runtime has no mutex at all.

## Decision

The `std::sync::Mutex` entries are removed from `clippy.toml`'s disallowed lists. The only
mutexes in the repository are test-serialisation locks: `static PROCESS_SIGNALS: Mutex<()>` in
`crates/builtins/tests/stdlib_signal.rs` and `stdlib_thread.rs`. They serialise tests that
change process-wide signal state.

## Evidence

A search of `crates/` finds no `Mutex` outside those test files. The remaining disallowed
entries (channels, `anyhow`, `chrono`) are unaffected.

## Consequences

- If a later phase adds real shared state between threads (free threading is a non-goal),
  the choice of lock is revisited in a new ADR.
- No effect on speed or the JIT: no lock exists on any interpreter path.

## Alternatives rejected

- Adding `parking_lot` as a dependency for two test locks: a dependency outside the
  approved list for no runtime benefit.
- Keeping the rule with `#[expect]` at each use: noise that documents nothing.
