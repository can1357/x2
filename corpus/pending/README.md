# Corpus tests waiting for a runtime feature

Tests here are blessed against the oracle but need something x2 does not have yet; they move
back into their tier when it lands (PLAN-2 Phase 15).

- `threads/`: need OS threads (`threading.Thread`).
- `datetime_accelerator/`: messages only the C `_datetime` module produces (fullwidth digits,
  month 13/00, `24:00:01`); the original test before those cases were cut from
  `t6/py315_datetime/fromisoformat_errors.py`. Returns when `_datetime` is built from CPython's C
  source through the C API (PLAN-2 Phase 12).
