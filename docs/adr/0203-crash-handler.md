# 0203 — A crash handler: report, minidump and JIT record; `rustc-demangle` and `gimli`

## Context

A fault in `x2` (a JIT trace's bad code, a GC bug, a C extension, a Rust panic, which aborts
in release builds) ended the process silently with status 139 (`ctypes.string_at(0)`), or with
Rust's one-line panic message. Nothing tied the native stack to the Python and JavaScript code
running, and JIT code is invisible to debuggers and core files: they see bytes at addresses no
image covers. `faulthandler` prints CPython's traceback, but only when enabled, without the
native frames, the JIT or a file to inspect later.

Constraints: the handler runs on the crashing thread with the process in an unknown state (a
corrupt heap, a lock held, a stack overflow); CPython's behaviour for signals sent to the
process and for `faulthandler`'s deliberate crashes must stay (killed by the signal, no
output); Darwin delivers a `kill`/`raise` `SIGSEGV` with a fault code and a null address, like
a real fault at address 0, which `signal/fault.rs` treated as sent, so a real null dereference
on macOS never reached any handler.

## Decision

`crates/cli/src/crash.rs`, installed first thing in `main` (`X2_CRASH_HANDLER=0` opts out):

- **Signals.** `SIGSEGV`, `SIGBUS`, `SIGILL`, `SIGFPE`, `SIGTRAP`, `SIGABRT`
  (`SA_ONSTACK | SA_NODEFER`). Sent signals (except `SIGABRT`: `abort()` sends it) and
  crashes `faulthandler` suppresses (`pal::signal::suppress_crash_report`) end the process at
  once. `pal::signal::sent` tells sent from raised: Linux by `si_code`; Darwin by `si_code`, or
  a null address with the thread stopped right after the system-call instruction that sent
  it (`SIGSEGV`/`SIGBUS`; a sent `SIGILL` carries the interrupted pc as its address).
  `signal/fault.rs` uses the same test.
- **Report** (stderr): the signal, the stack innermost first with Rust/C frames (demangled),
  JIT code named as `--jit-dump` names it, and each driver activation's
  Python/JavaScript frames above the native frame that entered its driver; the registers; the
  machine code around the pc with the trace's listing notes and exit names; the bytecode the
  innermost guest frame runs (the baseline word, or where a trace's next exit resumes).
- **Files** in `$X2_CRASH_DIR` (default: the temporary directory): `x2-crash-PID.dmp`, a
  minidump of every thread with the JIT code and the value stacks, for
  `minidump-stackwalk` and `lldb`; `x2-crash-PID.jit.pb`, a protobuf (`crash.proto`, beside
  the handler) with the fault, the stack, and the JIT's regions (machine code, disassembly),
  traces, exits, baseline functions, options and counters (`jit::crash`).
- **Robustness.** The work runs on a reserved 4 MiB stack, inside `gc::scratch` (small
  allocations off malloc), in sections: a fault inside one prints one line and the next
  section starts on a fresh stack (`SA_NODEFER` delivers it); an `alarm` ends a hung report.
  Afterwards the handler installed before (Rust's stack-overflow report) runs and the process
  dies of the original signal: a memory fault returns to the faulting instruction with the
  default disposition, so a core file shows the fault itself.
- **Placing guest frames.** `run_nested` stores the enclosing activation's floor after its
  `NativeFloor` (`vm::frame::DriverFloors`); the frames Rust pushed mark activation starts
  (`PythonFrame::entered`). Both chains have one entry per activation in the same order, and
  a floor's address lies in the `run_nested` frame that entered the driver.
- **Unwinding.** JIT code by the jit crate's rule for its frame layouts
  (`jit::crash::Place::caller`: x86-64 traces allocate `rbp`); image code by frame records on
  macOS (both Apple ABIs keep them) and by DWARF CFI on Linux, whose x86-64 release builds
  keep no frame pointers but complete `.eh_frame` tables (`default-uwtable`).
- **Two crates.** `rustc-demangle` (rust-lang's, no dependencies) turns the v0-mangled names
  `dladdr` and the ELF symbol table return into Rust paths. `gimli` (`read` only, Linux only)
  finds and evaluates a pc's CFI row through `.eh_frame_hdr`. Both are what `std`'s own
  backtraces use; its copies are private. Forcing frame pointers instead would tax every
  build for the crash path, and C libraries still lack them.

## Evidence

`crates/cli/tests/crash_report.rs`: a null read in a key function `sorted` calls reports
`leaf`, `key`, then native frames, then `<module>`, writes both files (the record lists the
three guest frames) and the process still dies of `SIGSEGV`; a fault in a helper called from
trace code names the trace; `faulthandler._sigsegv()` stays silent and writes nothing.
