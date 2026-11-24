# ADR 0185: Descriptor readiness and child exit on the JS host

## Context

`Bun.spawn` needs the JS event loop to wake when a child process exits and when one of its
pipes becomes readable or writable, as Bun's event loop does. The host loop (`host.rs`) waited
only on timers, messages from other threads and, since ADR 0183, the filesystem completion
socket. `node:child_process` worked around this with one helper thread per blocking call
(`internal:fd-stream`'s `BlockingWorker`), which costs a thread per pipe and per child and
cannot express non-blocking writes with backpressure.

## Decision

1. Each JS host owns a reactor (`js_runtime/reactor.rs`): one kernel readiness queue, a kqueue
   on macOS and an epoll instance on Linux, plus the JS callback of every watch.
   - Descriptor watches are level-triggered for readable and/or writable; a report carries
     readable, writable, hang-up and error bits.
   - Exit watches use `EVFILT_PROC`/`NOTE_EXIT` on macOS and a pidfd on Linux. A child that is
     already a zombie at registration is reported on the next turn. Where no pidfd can be
     opened, a helper thread waits with `waitid(WNOWAIT)` and posts the exit through the
     queue's eventfd; the child is always reaped (`wait4`, with its `rusage`) on the loop thread.
   - A watch is referenced unless unreferenced; referenced watches keep the loop alive.
2. The host loop runs the reactor's ready callbacks after the due timers and before the
   immediates (Node's poll phase), each followed by a microtask checkpoint.
3. Under an asyncio loop the loop's backend descriptor is that loop's reader; it does not by
   itself keep the asyncio loop alive (referenced watches do, through the host's idleness).

Descriptors are watched on the thread's libuv loop since ADR 0202: each watch is an
unreferenced `uv_poll_t` and the wake-ups are that loop's async handle. Decision 1's poller
stays (libuv has no exit watch for a child it did not spawn) and its queue descriptor is
watched through one more `uv_poll_t`.
4. The natives are `internal:spawn` (spawning, pipes, sockets, terminals, watches) and are
   written for `Bun.spawn`, `Bun.Terminal`, `FileSink` and the IPC channel; `spawnSync` uses a
   private poller with no JS callbacks, so nothing of the program runs while it waits.
5. Windows has no reactor yet; the native modules exist on macOS and Linux only.

## Consequences

- Children, pipes, terminals and IPC sockets cost no threads; output is read as it arrives and
  writes apply backpressure.
- The same reactor is the base P7 needs for sockets and TTYs (`node:net`, `node:tty`), and
  `node:child_process` can move off its helper threads onto it.
