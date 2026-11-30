# 0211 — The GIL goes to a waiter that lost a race, and calls that cannot block keep it

## Context

Programs whose threads hand work to each other wait for the GIL more than CPython's do (measured
on the HEAD binary, Apple M4 Max, `X2_MP_START_METHOD=fork` as the PLB entries run them):

- A single task's round trip through `Pool(1).apply` has a long tail: 1000 calls take 195 ms in
  x2 against 61 ms in CPython 3.13, and the tail shrinks with `sys.setswitchinterval`. The pool's
  worker-handler thread polls the result pipe and every child (`waitpid(WNOHANG)`) in a loop while
  a result is unread; each call releases the GIL and takes it straight back, before the woken
  result-handler thread runs, so that thread waits for the 5 ms switch interval.
- PLB's `http-server` (one `HTTPServer` thread, 20 client threads) spends 54% of the server
  thread's time waiting to take the GIL back after a socket call, most of which returned at once.

## Decision

1. **GIL hand-over after a lost race** (`vm::gil`, docs/design/threads.md §4.2). A waiter woken
   for a release that finds the GIL taken again becomes `GilState::starving`; the next release
   makes it the holder instead of freeing the GIL. One thread at a time, plain takes only (never
   the C API lock's binding-token takes of ADR 0205, never while pinned), never to a non-main thread
   during finalization. Only a waiter that has been **away** from the GIL qualifies: its last
   release was not forced and lay at least 30 µs (`SLEEPER`) before the race it lost, spent in
   the call it released around (I/O, a lock, another process) or in waiting for the GIL since.
   Everything else, the switch interval and forced switching included, is CPython's algorithm
   as before.

   The first version handed over to any waiter that lost a race. That cut the pool round trip's
   tail (`t6_lat.py`, worker to result handler, p99 1.4–2.1 ms → 0.15–0.19 ms) but made
   `snp_pool.py` 8–15% slower: `Pool`'s worker handler spins on a readiness poll while a result
   is unread, each poll returning at once, and with every lost race qualifying it alternated
   with the threads doing the work at each of their system calls, a wake-up with no Python
   running each time. A spinning thread never slept, a preempted thread is not waiting for
   anything; the result handler blocked in `read` and the main thread in `get` did.

   The second version measured the 30 µs when the take started. Then the worker handler,
   woken from its readiness wait by a result, qualified and was handed the GIL at the result
   handler's next `read` (which found data and returned at once); from there on neither
   qualified, and the worker handler, back from each poll before a woken waiter runs, won every
   race while the result handler, holding unread results, waited: 70–210 worker-handler loops
   per `starmap` of `snp_pool.py` (main 11–25, CPython 3–4.5) and the pool still ~10% slower
   than without hand-overs. Measured when the race is lost, the result handler qualifies 30 µs
   into that wait and gets the next release: 22–24 loops per `starmap`, `snp_pool.py` (fork,
   25 interleaved runs) min/p25/median 72.5/76.9/79.0 ms against main's 78.1/94.0/97.8, and
   `t6_lat.py` worker to result handler p99 0.14–0.15 ms.
2. **Calls that cannot block keep the GIL.**
   - `os.waitpid(pid, WNOHANG)` runs with the GIL held (PEP 475 retry kept).
   - Socket receives and `sendall` chunks on a socket that would wait are first tried once with
     `MSG_DONTWAIT` holding the GIL (`socket/object.rs` `call_quick`); data or room already there is
     used without a release, an error is the call's own (a pending `ECONNRESET` is reported once),
     and only "would block" continues to the released readiness wait and call. Not with `MSG_PEEK`
     (a peek loop would hold the GIL while waiting for a producer thread of this process) or
     `MSG_WAITALL` (a non-blocking call could return short). A single `send`/`sendto` keeps the
     blocking call, which sends everything where a non-blocking one may send part. On macOS
     `sendall` chunks keep the released path: Darwin's `send` waits despite `MSG_DONTWAIT` when
     the send buffer has no room, which would hold the GIL against the thread draining the peer.

3. **`multiprocessing.connection.wait` uses `select(2)` on macOS** (x2's own `connection.py`).
   `Pool`'s worker handler waits on the result pipe, its change notifier and every worker's
   sentinel, and checks the notifier with a zero-timeout wait, each time it wakes. It wakes for
   every result that the result handler has not read yet: about 16 times per `starmap` of 16
   chunks in x2 (CPython 3.13: about 4, its threads being slower to come back to the wait).
   macOS's `poll(2)` registers and removes a kernel event per descriptor per call: about 10 µs
   for these few pipes, against under 1 µs for `select(2)`, so `poll` was 45% of the handler
   thread's CPU time and the GIL it took meanwhile was missing from the threads doing the work.
   `wait` now calls `select.select` when that reports exactly what the selector path would:
   distinct descriptors below `FD_SETSIZE` that are open (`EBADF` falls back to the selector
   path with the time left, which reports the closed descriptor as ready as before; duplicates
   and bad objects raise there as before). Results come back in `object_list` order, as before.
   Linux keeps `poll(2)`, which is cheap there. `select.select` with a zero timeout no longer
   releases the GIL, as `select.poll().poll(0)` already did not.

   Measured on `snp_pool.py` (fork, interleaved runs of HEAD with the new `wait` swapped in):
   minimum 69.3 → 56.3 ms, median 75.6 → 63.2 ms; warm `starmap` 0.61 → 0.45 ms.

## Consequences

- Python-visible results do not change: the same values, exceptions and messages; only
  scheduling (which thread runs while a call that cannot block runs) differs. CPython does not
  promise a GIL release around any call.
- A thread looping on calls that succeed at once without a release keeps the GIL until the switch
  interval, as a CPU-bound thread does; a starving waiter costs one context switch at the hand-over
  during which no thread runs Python.

## Alternatives rejected

- Not waking the worker-handler on result arrival (changing `Pool._get_sentinels`): changes the
  stdlib's algorithm; the GIL change fixes the starvation for every program with the same shape.
- PyPy's "fast GIL" (a release is a plain store; a waiter steals after polling): waiters pay a
  poll period for every long system call of the holder.
- A zero-timeout attempt for `select`/`poll`: a readiness loop on a descriptor another thread of
  the process must drain (the pool's worker handler) would hold the GIL until the switch interval.
