# Corpus tests waiting for a runtime feature

Tests here are blessed against the oracle but need something x2 does not have yet; they move
back into their tier when it lands (PLAN-2 Phase 15).

- `threads/threading_trace_all.py`: `threading.settrace_all_threads`/`setprofile_all_threads`
  reaching running threads and interpreter-wide `sys.monitoring` events (TODO.md §1 "Tracing
  and monitoring across threads"; design in `target/scratch/ThreadsSig/trace-split.md`).
