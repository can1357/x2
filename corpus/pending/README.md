# Corpus tests waiting for a runtime feature

Tests here are blessed against the oracle but need something x2 does not have yet; they move
back into their tier when it lands.

- `threads/threading_trace_all.py`: `threading.settrace_all_threads`/`setprofile_all_threads`
  reaching running threads and interpreter-wide `sys.monitoring` events.
