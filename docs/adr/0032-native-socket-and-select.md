# 0032 — Native `_socket` and `select` on a single mutator

## Context

CPython's `Modules/socketmodule.c` and `Modules/selectmodule.c` release the GIL around every
blocking system call and hold `Py_buffer` exports of all scatter/gather buffers at once.
x2 has one mutator and its buffer views (`objects::buffer::BufferView`) borrow the runtime
exclusively, so two views cannot be live together. CPython's per-platform constant lists are
generated from C headers; the oracle runs only on macOS.

## Decision

- Blocking calls release nothing. They stay interruptible exactly as CPython's do: signal
  handlers are installed without `SA_RESTART`, every `EINTR` (and every timeout wait, done with
  `poll(2)` as in `sock_call_ex`) services the poll bits, which runs Python handlers that may
  raise, then retries with the remaining timeout (PEP 475).
- A buffer argument is validated once up front (CPython's error messages), then re-acquired
  for each attempt of a retried call, so a signal handler may run between attempts without a
  live export.
- `sendmsg` joins its buffers into one contiguous copy and `recvmsg_into` receives into one
  temporary and copies out in order. The kernel still sees one message per call, so datagram
  and ancillary-data semantics are unchanged.
- Integer constants: macOS names and values are those of CPython 3.14.6 (`dir(_socket)` of the
  oracle), read from `libc` where it defines them. Linux uses the names CPython exposes on a
  glibc x86-64 build, from `libc`, with glibc header values where `libc` lacks a name.
- The process-wide default timeout is an atomic shared by all interpreters of the process, as
  it is a process-wide setting in CPython.
- Methods taking `PyArg_ParseTupleAndKeywords` arguments share one binder; its argument-count
  messages follow CPython's ("takes at most N arguments (M given)", "missing required argument
  'x' (pos 1)"), which may differ from some argument-clinic spellings.

## Evidence

The test programs in `crates/builtins/tests/stdlib_{socket,select}.rs` pass unchanged under
CPython 3.14.6 (`-W error`), including timeouts, `EAGAIN`, `SCM_RIGHTS` descriptor passing,
`selectors.DefaultSelector` and the unclosed-socket `ResourceWarning`.

## Consequences

- `sendmsg`/`recvmsg_into` copy their payload once more than CPython.
- The Linux constant set is not oracle-verified; a name CPython has but this list lacks is an
  `AttributeError`, never a wrong value.
- `asyncio` imports `subprocess`, which needs `_posixsubprocess`; `http.client` and
  `urllib.request` need `binascii` (and `_scproxy` on macOS); `multiprocessing.connection`
  needs `array` and `_posixsubprocess`. Those modules are outside this ADR.

## Addendum (Nov 17, ADR 0088): blocking calls release the GIL

With OS threads, "blocking calls release nothing" is superseded. Every blocking socket and
`select` call runs with the GIL released through `crates/builtins/src/stdlib/release.rs`
(docs/design/threads.md §5.2, catalogue §5.5): `call_ex` releases both the readiness `poll` and
each attempt, re-reading the descriptor and the timeout from the socket after every release;
`EINTR` still services the poll bits (Python handlers on the main thread) and retries with the
remaining timeout. A buffer argument is now pinned once for the whole call (a detached
`PinnedView`: a `bytearray` cannot resize meanwhile) instead of being re-acquired per attempt.
`gethostbyname(_ex)`/`gethostbyaddr` hold a process-wide lock inside the release, as CPython's
`USE_GETHOSTBYNAME_LOCK`. Closes from a socket's finalizer keep the GIL (no release point in a
finalizer, rule R5).
