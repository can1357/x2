# ADR 0202: One libuv loop per JS thread

## Context

The JS host had its own event loop: a reactor (`js_runtime/reactor.rs`) with a private kqueue on
macOS and an epoll instance on Linux, `park`/`unpark` for wake-ups from other threads, a socket
pair for filesystem completions, and `poll`/`kevent` waits (`host::wait_for_work`). Node-API
brought a second loop of its own (`napi::work`'s `LoopDriver`), which the host drove beside the
reactor; on Linux a third, process-wide loop served filesystem work; on macOS that work went to
GCD. Addons resolved the real libuv, so a JS thread could have two loops, and only one of them
was the thread's.

That split was also a spin. libuv polls only while its loop is alive (`uv_run`'s
`while (uv__loop_alive(loop))`), and the host ran the Node-API loop with `UV_RUN_NOWAIT` while
watching its backend descriptor in the reactor. A loop whose only handles were unreferenced (an
unreferenced thread-safe function, or `uv_queue_work`'s internal async handle) is not "alive":
`uv_run` returns without polling, its events stay in the kqueue, and the descriptor stays
readable for good. The reactor saw readiness forever and woke on it forever: an idle x2 burned
CPU in `kevent`, and an unreferenced thread-safe function never ran its callback. Measured on
macOS: a program with one pending timer and one unreferenced thread-safe function used 891 ms of
CPU in 1000 ms of wall time, and never delivered the callback.

## Decision

1. Each JS thread's host does its I/O on **one libuv loop** (`js_runtime/event_loop.rs`). The
   thread that runs the program (`event_loop::set_program_thread`, called by the entry point)
   takes libuv's default loop when its host first needs a loop, so an addon's
   `uv_default_loop()` is that loop, as in Node; any other thread's host makes a loop of its own
   and closes it when the host drops. A program that never needs one (every Python program, a
   JS program without I/O, timers or addons) never makes a loop; loading an addon initializes
   the default loop first (`event_loop::init_default`), since an addon may call
   `uv_default_loop()` from any thread.
2. **The host keeps its phases; libuv owns readiness.** A host turn runs the loop once without
   blocking (`Loop::run`) — pending callbacks, ready descriptors, finished work, async sends,
   due libuv timers, closing handles — so callbacks that run JS (Node-API's) run with the GIL
   held. Callers of the loop's own primitives keep their order: due JS timers, then `run_io`
   (one loop turn, a checkpoint for what it queued, then the reactor's ready callbacks), then
   the immediates. When a JS immediate is queued, no wait is needed; the poll phase can
   skip `uv_run` if libuv has no live work and its only user-visible handle is the host's
   no-op wake handle. Even an unreferenced addon handle disables this shortcut.
3. **Waiting.** A host with nothing to do blocks with the GIL released until its own next
   deadline or the loop's (`Loop::deadline`: `uv_backend_timeout`, which is 0 while callbacks
   wait to run or registrations have not reached the kernel yet), reading no event, so the next
   turn finds everything. On macOS and Linux that wait is `poll` on the loop's backend
   descriptor. Windows has no descriptor (the loop is an I/O completion port, `uv_backend_fd` is
   -1), so `wait` takes one completion packet from the loop's own port with
   `GetQueuedCompletionStatus` and puts it straight back with `PostQueuedCompletionStatus`,
   leaving the loop exactly as it found it.
4. **The keep-poll rule.** `Loop::run` and `Loop::deadline` reference the loop's wake handle
   while they run and unreference it after, and `Loop::alive` reports only what the loop's own
   users reference. Without this an unreferenced-only loop never polls (above); with it, one
   turn always drains what the previous wait saw.
5. **Every wake-up goes through the loop.** One unreferenced `uv_async_t` per host (the
   [`Waker`]) replaces `park`/`unpark_all`, the completion socket, and the reactor's
   `EVFILT_USER`/eventfd wake. Settlements posted by other threads, remote tasks, filesystem
   watcher events and a worker's `terminate` all wake that handle. A signal calls
   `event_loop::wake_for_signal` (an async-signal-safe `uv_async_send` on the default loop) in
   addition to the main thread's wait word.
6. **Descriptor watches are `uv_poll_t`.** One handle per watched descriptor
   (`reactor::watch_fd`), unreferenced (the reactor counts references itself, so
   `Reactor::is_referenced` keeps deciding whether the program runs), started with
   `UV_DISCONNECT` so hang-ups are reported as before, and level-triggered as `uv_poll` is. Poll
   callbacks only note the report in a shared sink; `reactor::dispatch` runs the JS callbacks
   after the turn, each a macrotask followed by a checkpoint.
7. **Processes, sockets and ports are libuv handles.** Children are `uv_spawn`ed
   (`spawn_native`): stdio and IPC pipes are `uv_pipe_t`s, the exit arrives through the
   process's own exit callback, and `spawnSync` runs `uv_spawn` on a private loop to completion
   (no JS runs while it waits). `node:net` streams are `uv_tcp_t`/`uv_pipe_t` with
   `uv_read_start`/`uv_try_write`/`uv_write`/`uv_shutdown` (`net_native`). A socket
   write completed by `uv_try_write` uses Writable's synchronous `_write` completion;
   its public callbacks still follow Writable's next-tick rules. Short or blocked
   writes retain only the unsubmitted range for `uv_write`. A worker port's wake-up is a
   `uv_async_t` watch (`reactor::watch_signal`). The reactor keeps only descriptor watches
   (`uv_poll_t`, for terminals, raw descriptors and inherited channels) and async watches; the
   private kqueue/pidfd poller is gone.
8. **Filesystem requests use the host's loop** (`fs_native/pool.rs`): `uv_queue_work` on the
   requesting thread's loop, results published from libuv's completion callback and drained at
   the next checkpoint. macOS loses its GCD dispatch and Linux its process-wide loop; the
   Windows system-pool submission, completion socket and `WSAPoll` wait go away with them. The
   in-flight counter stays for the exit path that bypasses libuv's pool join when a syscall is
   still blocked.
9. **Node-API uses the host's loop** (`napi_api::uv_loop`): `napi_get_uv_event_loop`, async
   work, and thread-safe functions are the same loop the host turns, so `LoopDriver`,
   `napi::work::close_loop` and the second loop are gone.

`node:dns.lookup` submits `uv_getaddrinfo` to the shared pool on the requesting loop, rather
than running the resolver in a JS macrotask. Its active request keeps the host alive; the
completion queues a network report, and dispatch invokes the rooted callback in its captured
async context. A process-wide positive cache holds up to 64 resolver-order answers for 30 s
from completion, keyed by hostname, family and flags. A miss whose key already has a request in
flight on the same loop joins it instead of submitting another (a burst of connects to one host
resolves it once, as Bun's resolver coalesces pending lookups); the joined callbacks run after
the request's own, in submission order. Cache hits still deliver asynchronously
and callers never share mutable JS records. `Bun.serve` alone needs synchronous name resolution
to bind a caller-specified hostname before it returns.

`fs.watch` uses the owning host's unreferenced `uv_fs_event_t` on macOS and Windows,
including `UV_FS_EVENT_RECURSIVE` for a tree watch. Canonicalization runs on the filesystem
worker. The handle is started on the loop, and its close callback frees it only after libuv
is finished with it. Callbacks queue names for the ordinary host completion drain; they
never call JS or wait on their own thread. On macOS libuv opens the FSEvents frameworks on
first directory watch instead of linking them into every process. Linux retains notify's
recursive inotify subscriptions because a Linux `uv_fs_event_t` covers only one directory.

## Consequences

- An idle program no longer spins, and an unreferenced thread-safe function runs its callback
  while a JS timer keeps the host alive.
- One loop per thread means one place to wait, and `uv_default_loop()` from an addon is the
  loop the host runs.
- Host liveness is: the host's own counters, the reactor's referenced watches, and
  `uv_loop_alive` for what Node-API and filesystem work reference. The host's own handles
  (poll handles, the wake handle) are unreferenced, so they never keep a program running.
- libuv's pool is shared by filesystem work and Node-API async work, sized by
  `UV_THREADPOOL_SIZE` as in Node, and a request blocked in a syscall holds one of its threads.
- Every host module builds on every platform: `reactor`, `spawn_native`, `net_native`,
  `node/net` and `worker` have no platform gate. On Windows `uv_poll` takes sockets only, so a
  descriptor watch there must be a socket, and pseudo-terminals stay Unix (`openpty`). A live
  loop under a Windows asyncio loop is polled (1 ms) instead of awaited, because there is no
  descriptor for the loop to register as a reader.
- libuv reaps children itself and reports no resource usage, so `resourceUsage` of a spawned
  child reads zeros; a `TIOCSCTTY` controlling terminal is no longer set for pty children
  (`UV_PROCESS_DETACHED` only starts a session).
