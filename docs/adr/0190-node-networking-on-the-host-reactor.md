# ADR 0190: Node networking on the host reactor

## Context

`node:http`, `node:net`, `node:stream` and `node:dns` did not exist, so programs such as the
PLB `http-server` benchmark failed at `require("http")`. ADR 0185 gave each JS host a reactor
(kqueue/epoll) that waits on descriptors as libuv's poll phase does, with watches that keep
the loop alive only while referenced. Two routes were open: build `node:net` on Python's
`asyncio` streams (the host can switch to an asyncio loop), or on the reactor directly.
`crates/napi` (ADR 0187) also carries a libuv for native addons; it is a native loop for C
code that the host drives, not a JS socket API.

## Decision

1. Sockets are non-blocking, close-on-exec descriptors from a native module,
   `internal:net` (`js_runtime/net_native.rs`): `listen`/`listenUnix`, `accept`,
   `connect`/`connectUnix` (a connection under way reports writable, then `socketError`
   tells how it went), local and remote addresses, `TCP_NODELAY`/keep-alive, `readInto` (a
   read into a caller's buffer) and `send` (never `SIGPIPE`). Readiness, references and
   closing use `internal:spawn`'s reactor natives (`watch`, `setEvents`, `setRef`,
   `unwatch`, `close`, `shutdownWrite`): one mechanism for pipes, terminals and sockets.
2. `node:net` (`lib/ts/node/net.ts`) follows Node's `lib/net.js`: a `Socket` is a `Duplex`
   that reads until the socket would block or `push()` reports backpressure (which drops
   the read interest until `_read`), writes at once and waits for writability only for the
   rest, and holds a referenced watch only while it waits for something, as an active
   libuv handle does. Reads share 64 KiB slabs, as Node's reads share its pool.
3. Name resolution is `getaddrinfo` (`internal:net` `lookup`) with the interpreter lock
   released, delivered on a later loop turn; `node:dns` has `lookup` and its promise form,
   not the c-ares resolver.
4. `node:http` parses message heads natively (`internal:net` `parseHead`, llhttp's
   strictness for methods, tokens, header values, line ends and the 16 KiB head limit).
   The native pass returns the raw header pairs, content length, and framing flags from
   **all** fields. A second native, `parseChunk`, scans one chunk-size line and validates
   its hexadecimal length and extension. TypeScript buffers incomplete lines and delivers
   body slices and trailers in wire order. The rest follows Node's `_http_*.js` at v26: header order and framing
   choices, keep-alive and `Agent` pooling, `globalAgent` with keep-alive, pipelining,
   server timeouts and error responses.
5. `node:stream` ports Node's stream state machines (`Readable`, `Writable`, `Duplex`,
   `Transform`, `PassThrough`, `pipeline`, `finished`, `addAbortSignal`) so event and
   callback order match Node's. It is separate from the WHATWG streams of ADR 0189, which
   remain `node:stream/web`'s business.

## Consequences

- Sockets cost no threads and no Python objects; a JS program waits on them in the event
  loop beside timers, child processes and filesystem completions.
- Python code keeps its own `socket`/`selectors`/`asyncio` stack; under the asyncio host the
  reactor's queue descriptor is that loop's reader (ADR 0185), so `node:net` sockets also
  work while asyncio drives the loop.
- Not covered yet: `node:tls`/`https`, `http2`, the c-ares resolver, `BlockList`,
  `SocketAddress`, handle passing, `resetAndDestroy`, `reusePort`, and Windows (no reactor).
