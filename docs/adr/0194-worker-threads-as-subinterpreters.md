# ADR 0194: `node:worker_threads` workers are subinterpreters

## Context

`node:worker_threads` was missing, so programs that start workers failed at `require` (PLB's
`spectral-norm/6.js` among them). A Node worker is a V8 isolate on its own thread: a separate
global object and module registry, real parallelism, and messages passed by structured
clone, with `SharedArrayBuffer` memory and `Atomics.wait`/`notify` shared across threads.

x2 already had the pieces of an isolate: subinterpreters (ADR 0089) each own a heap, their
types and modules, and their own GIL; the JS runtime installs per interpreter; each JS host
owns a reactor that wakes its loop for descriptor readiness (ADR 0185); `internal:serialize`
writes structured-clone bytes in JSC's wire format. Missing were a way to run a JS file as a
subinterpreter's main program, a message channel between interpreters, shared
`SharedArrayBuffer` storage (each buffer owned its bytes through a single-interpreter `Rc`),
and `Atomics` that hold across threads (they assumed one agent per process).

## Decision

1. **A worker is a subinterpreter with its own GIL, made through Python's `_interpreters`.**
   `new Worker(file)` starts a thread in the parent that calls `_interpreters.create()`,
   `_interpreters.exec(id, script)` and `_interpreters.destroy(id)`: the same machinery as
   `concurrent.interpreters`, so creation, start-up (the JIT hook included), finalization and
   the registry are shared with Python, not duplicated. The script runs
   `_x2.run_js_worker(channel)`, which sets `sys.argv`, loads `node:worker_threads` (the
   worker's side: options, `parentPort`, the error report) and runs the file through the same
   path as `x2 FILE` (`program::run_ts_main`). The parent's thread waits in `exec` with the
   parent's GIL released, so workers run in parallel with their parent and each other.
2. **Each channel has one message queue and one pipe per direction**
   (`js_runtime/worker.rs`, `internal:worker`). Without a transfer list, plain data (primitive
   leaves, dense arrays and ordinary string-keyed data properties) can travel as a flat native
   graph. Capturing it runs no getters or JS, and retains no pointers into the sending heap.
   The receiver allocates fresh shells before connecting their fields to preserve cycles and
   aliases. Other values and transfer lists use `internal:serialize` bytes alongside the stores
   of the `SharedArrayBuffer`s they reach, the storage of transferred `ArrayBuffer`s, and any
   transferred MessagePort endpoints and FileHandle descriptors. Both forms use the same queue and signal the same pipe;
   the receiver's reactor watches the read end. Each message arrives as a macrotask with a
   microtask checkpoint after it. The parent's watch is referenced until the worker's exit
   message (queued by the parent's thread once the subinterpreter is destroyed, after every
   message the worker sent); the worker's while `parentPort` has `message` listeners.
   `internal:serialize` uses JSC's index tags for shared buffers (34), transferred buffers
   (23) and ports (20). `MessageChannel` uses the same native endpoints as worker messages.
   Each endpoint has exactly one owner: an opaque handle in one interpreter or a message in
   transit. Serialization and transfer-list validation finish before the handle is emptied;
   the move disconnects its old reactor, not its pipe or queue. The receiver wraps the
   transferred endpoint, not an id from the wire. `structuredClone` uses the same move.
   Both listener delivery and `receiveMessageOnPort` take one entry at a time, so a transfer
   during a listener preserves the unread tail. Starting a paused watch re-arms its pipe.
   A transferred file handle moves the open file description, including its offset. The packet
   owns it until the receiver constructs a new handle; discarding the packet closes it.
3. **Errors and exits go to the parent.** `internal:loop` gets a fatal hook: in TS-hosted mode,
   an error nothing handled (uncaught, an unhandled rejection, a throwing main) goes to the hook
   instead of `Uncaught …` on stderr, and the program still stops with exit code 1. The worker's
   hook posts the error with its own enumerable properties; the parent emits `error`, then
   `exit` with the code. `process.exit(n)` raises `SystemExit` in the worker's interpreter only,
   and its status is the worker's exit code. A worker's `sys.stdout`/`sys.stderr` are
   line-buffered pipes the parent copies to its own streams, drained before `exit`, so output
   keeps its order relative to the parent's, as in Node.
4. **`terminate()` is a stop request on the worker's thread** (`VmThread::set_stop_request`):
   the parent sets an `Arc<AtomicBool>` and raises `POLL_ASYNC_EXC` on the worker thread's
   poll word; that poll raises `SystemExit(1)`. Busy loops (traces leave on the poll word),
   a parked loop (the channel's pipe wakes it) and `Atomics.wait` (it services polls between
   100 ms sleeps) all stop.
5. **`SharedArrayBuffer` bytes live in an `Arc<SharedStore>`** (`buffers/shared.rs`): one
   zeroed, 16-byte-aligned allocation at full capacity. Every buffer object over it, in any
   interpreter, has its own `BackingCell` (still an `Rc`, still `data`/`byte_len` at the offsets
   compiled traces read) holding the store. `grow` raises the store's atomic length; a cell
   takes on another agent's growth when its length is read (`byteLength`, length-tracking
   views). `structuredClone` of a `SharedArrayBuffer` now shares its bytes instead of throwing.
6. **`Atomics` are hardware atomics** (sequentially consistent `compare_exchange` loops on the
   element; an unaligned element of an owned `ArrayBuffer`, which only one agent reaches, stays
   plain). `wait`/`notify` share one process-wide waiter list keyed by the element's address,
   which is the same in every interpreter; `wait` checks the value and enqueues under the
   list's lock, then sleeps with its GIL released.

## Consequences

- PLB `spectral-norm/6.js` runs with Node's output; any program using `Worker`, `parentPort`,
  `workerData`, `threadId`, `SharedArrayBuffer` and `Atomics` across workers runs.
- A worker costs a subinterpreter (about 17 ms of CPU to start, as a Node isolate) and a thread.
- The `node:worker_threads` exports do not provide the Web Worker global or browser worker
  bootstrap. Also not provided: `BroadcastChannel`, `eval: true` workers, the
  `worker.stdout`/`stderr`/`stdin` streams,
  `resourceLimits` enforcement. A worker writing more than a pipe's 64 KiB of output blocks
  until its parent reads it.
- Windows has no reactor, so `internal:worker` exists on macOS and Linux only.

## Evidence

- Before: `require('worker_threads')` failed with `No such built-in module: node:worker_threads`.
- The sequential copy of the spectral-norm kernel (PLB `7.ts` with `n = 2000`) already ran at
  Node's speed: turbo 162.5 ms against 161.6 ms, the interpreter 5.33 s against 6.08 s for
  `node --jitless`. Node's 536 ms for `6.js` is that kernel plus starting 16 isolates.
- Four subinterpreters each running a JS loop with their own event loop took 0.221 s wall and
  0.873 s CPU, the same wall time as one; starting sixteen subinterpreters with the JS runtime
  cost 0.27 s CPU, the same as sixteen empty Node workers (0.26–0.28 s).
- `crates/cli/tests/data/node_worker_threads/` compares worker probes against Node in every tier,
  including a blocked parent synchronously receiving replies on a transferred port.
