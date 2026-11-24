# ADR 0183: Filesystem completion on the JS host

`node:fs` callback and promise requests run away from the JavaScript event loop. Keep synchronous APIs separate; do not implement asynchronous APIs by deferring synchronous work to a timer or microtask. Share validation and result conversion on the caller’s thread.

`realpathSync.native`, `realpath.native`, and `fs.promises.realpath` pass the supplied path to the OS unchanged. The regular `realpathSync` and callback `realpath` first normalize it lexically: on POSIX, `link/..` names the target’s parent in the native forms, but the link’s parent in the regular forms.

The native request contains only owned Rust data. Darwin submits requests to the system dispatch queue. Linux submits to libuv’s native queue with `libuv-sys2`, built from the bundled libuv; no interpreter worker or Python thread executes the request. Filesystem metadata and pathname operations do not all have a portable kernel completion API. Linux reaps libuv completions through its backend descriptor and a nonblocking event-loop turn. Neither backend passes interpreter values to the execution queue.

Each JS host owns its pending promises. Native notifications wake the owner through a socket read event, also registered with the active asyncio loop when it owns polling. The host roots promises until it materializes their result, and pending requests keep the event loop alive. Dropping the interpreter abandons requests instead of waiting for their syscalls. On Linux the CLI bypasses libuv’s process-shutdown join only when a syscall remains outstanding after interpreter finalization.

The Windows transport uses the system threadpool with a Winsock readiness event. Windows filesystem requests use Win32 wide paths and CRT descriptors. These components do not constitute a working Windows CLI: the interpreter still requires Windows import bootstrap and native standard-library support. The Winsock transport also does not integrate with asyncio's Windows Proactor loop.
