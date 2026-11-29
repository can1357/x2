"""Instructions retired by child processes: the default cost metric of the timing tools.

An instruction count barely moves with machine load, clock speed or what shares the core, so
one run gives a number the next run reproduces to a fraction of a percent, where a time needs
the best of several. It does not see how fast the instructions run (cache misses, dependency
chains, divisions), which is what the tools' ``--metric=wall`` and ``--metric=cpu`` are for.

- macOS: ``proc_pid_rusage`` (``RUSAGE_INFO_V4``) reads a process's whole task: every thread,
  user and kernel instructions, while it runs and after it exits (until it is reaped).
- Linux: ``perf_event_open`` counters of user-mode instructions (``instructions:u``), plus
  kernel mode for a ``Live`` counter asked to and allowed to (``kernel_countable``). A process
  started with ``launch`` is counted from its ``exec`` by one counter its threads and children
  inherit (their counts fold into it as they exit); a running process (``Live``) by one counter
  per thread, each from the first read that finds the thread.

Child processes of a ``Live`` process, and threads that start and end between two reads, are not
counted.
"""

import ctypes
import functools
import os
import platform
import subprocess
import sys
from dataclasses import dataclass

DARWIN = sys.platform == "darwin"
LINUX = sys.platform.startswith("linux")


class Unavailable(OSError):
    """Instruction counters cannot be read on this machine (platform, permissions, no PMU)."""


if DARWIN:
    _libc = ctypes.CDLL("/usr/lib/libSystem.B.dylib", use_errno=True)
    _RUSAGE_INFO_V4 = 4

    class _RusageInfoV4(ctypes.Structure):
        """``struct rusage_info_v4`` of ``<sys/resource.h>``."""

        _fields_ = [("ri_uuid", ctypes.c_uint8 * 16)] + [(name, ctypes.c_uint64) for name in (
            "ri_user_time ri_system_time ri_pkg_idle_wkups ri_interrupt_wkups ri_pageins ri_wired_size "
            "ri_resident_size ri_phys_footprint ri_proc_start_abstime ri_proc_exit_abstime ri_child_user_time "
            "ri_child_system_time ri_child_pkg_idle_wkups ri_child_interrupt_wkups ri_child_pageins "
            "ri_child_elapsed_abstime ri_diskio_bytesread ri_diskio_byteswritten ri_cpu_time_qos_default "
            "ri_cpu_time_qos_maintenance ri_cpu_time_qos_background ri_cpu_time_qos_utility "
            "ri_cpu_time_qos_legacy ri_cpu_time_qos_user_initiated ri_cpu_time_qos_user_interactive "
            "ri_billed_system_time ri_serviced_system_time ri_logical_writes ri_lifetime_max_phys_footprint "
            "ri_instructions ri_cycles ri_billed_energy ri_serviced_energy ri_interval_max_phys_footprint "
            "ri_runnable_time").split()]

    def _task_instructions(pid: int) -> int:
        info = _RusageInfoV4()
        if _libc.proc_pid_rusage(pid, _RUSAGE_INFO_V4, ctypes.byref(info)) != 0:
            raise Unavailable(ctypes.get_errno(), f"proc_pid_rusage({pid})")
        return info.ri_instructions

elif LINUX:
    _libc = ctypes.CDLL(None, use_errno=True)
    _SYS_PERF_EVENT_OPEN = {"x86_64": 298, "aarch64": 241, "riscv64": 241, "ppc64le": 319, "s390x": 331}.get(
        platform.machine())
    _PERF_TYPE_HARDWARE, _PERF_COUNT_HW_INSTRUCTIONS = 0, 1
    _DISABLED, _INHERIT, _EXCLUDE_KERNEL, _EXCLUDE_HV, _ENABLE_ON_EXEC = 1 << 0, 1 << 1, 1 << 5, 1 << 6, 1 << 12
    _PERF_FLAG_FD_CLOEXEC = 1 << 3

    class _PerfEventAttr(ctypes.Structure):
        """The first ``PERF_ATTR_SIZE_VER0`` bytes of ``struct perf_event_attr``."""

        _fields_ = [("type", ctypes.c_uint32), ("size", ctypes.c_uint32), ("config", ctypes.c_uint64),
                    ("sample_period", ctypes.c_uint64), ("sample_type", ctypes.c_uint64),
                    ("read_format", ctypes.c_uint64), ("flags", ctypes.c_uint64),
                    ("wakeup_events", ctypes.c_uint32), ("bp_type", ctypes.c_uint32), ("config1", ctypes.c_uint64)]

    def _open(pid: int, flags: int, kernel: bool = False) -> int:
        """An instruction counter of thread or process ``pid`` (0: this thread): user mode, and
        kernel mode too when ``kernel``."""
        if _SYS_PERF_EVENT_OPEN is None:
            raise Unavailable(0, f"perf_event_open: unknown syscall number on {platform.machine()}")
        flags |= _EXCLUDE_HV | (0 if kernel else _EXCLUDE_KERNEL)
        attr = _PerfEventAttr(type=_PERF_TYPE_HARDWARE, size=ctypes.sizeof(_PerfEventAttr),
                              config=_PERF_COUNT_HW_INSTRUCTIONS, flags=flags)
        fd = _libc.syscall(ctypes.c_long(_SYS_PERF_EVENT_OPEN), ctypes.byref(attr), ctypes.c_int(pid),
                           ctypes.c_int(-1), ctypes.c_int(-1), ctypes.c_ulong(_PERF_FLAG_FD_CLOEXEC))
        if fd < 0:
            errno = ctypes.get_errno()
            event = "instructions" if kernel else "instructions:u"
            raise Unavailable(errno, f"perf_event_open({event}, pid {pid}): {os.strerror(errno)}")
        return fd

    def _value(fd: int) -> int:
        return int.from_bytes(os.read(fd, 8), sys.byteorder)


def human(count: float) -> str:
    """An instruction count for tables: ``912``, ``87.1k``, ``412.3M``, ``1.24G``."""
    for scale, suffix in ((1e9, "G"), (1e6, "M"), (1e3, "k")):
        if abs(count) >= scale:
            value = count / scale
            return f"{value:.2f}{suffix}" if abs(value) < 10 else f"{value:.1f}{suffix}"
    return f"{count:.0f}"


def unavailable() -> str | None:
    """Why instructions cannot be counted here, or None when they can."""
    try:
        if DARWIN:
            _task_instructions(os.getpid())
        elif LINUX:
            os.close(_open(0, 0))
        else:
            return f"instruction counters are not supported on {sys.platform}"
    except Unavailable as exc:
        hint = " (see /proc/sys/kernel/perf_event_paranoid)" if exc.errno in (1, 13) else ""
        return f"cannot count instructions: {exc.strerror or exc}{hint}"
    return None


@functools.cache
def kernel_countable() -> bool:
    """Whether counters here can include kernel-mode instructions: always on macOS; on Linux when
    the kernel lets this process count them (``perf_event_paranoid`` ≤ 1, root or ``CAP_PERFMON``)."""
    if DARWIN:
        return True
    if not LINUX:
        return False
    try:
        os.close(_open(0, 0, kernel=True))
    except Unavailable:
        return False
    return True


def launch(cmd: list[str], **popen: object) -> subprocess.Popen:
    """Start ``cmd`` like ``subprocess.Popen(cmd, **popen)``, counted from its ``exec``; ``reap``
    waits for it and returns its count. ``stdin`` must be absent or ``DEVNULL``: on Linux ``cmd``
    starts under ``sh``, which waits on its stdin until the counter is attached, then ``exec``s it
    with stdin from ``/dev/null``. Raises ``Unavailable`` when the counter cannot be attached."""
    if popen.get("stdin", subprocess.DEVNULL) != subprocess.DEVNULL:
        raise ValueError("counted processes read no stdin")
    if not LINUX:
        proc = subprocess.Popen(cmd, **{**popen, "stdin": subprocess.DEVNULL})
        proc.counter = None
        return proc
    proc = subprocess.Popen(["/bin/sh", "-c", 'read -r _ && exec "$@" </dev/null', "sh", *cmd],
                            **{**popen, "stdin": subprocess.PIPE})
    try:
        proc.counter = _open(proc.pid, _DISABLED | _INHERIT | _ENABLE_ON_EXEC)
    except BaseException:
        proc.kill()
        proc.wait()
        raise
    assert proc.stdin is not None
    # The raw descriptor: the pipe is a text stream when the caller asked for text.
    os.write(proc.stdin.fileno(), b"\n")
    proc.stdin.close()
    return proc


@dataclass(frozen=True)
class Reaped:
    """A ``launch``ed process that exited: ``os.wait4``'s status and usage, and its instructions."""

    status: int
    usage: os.struct_rusage
    instructions: int


def reap(proc: subprocess.Popen) -> Reaped:
    """Wait for a ``launch``ed process and count its instructions (on Linux those of every thread
    and child it started, which have exited by then); sets ``proc.returncode``."""
    if DARWIN:
        os.waitid(os.P_PID, proc.pid, os.WEXITED | os.WNOWAIT)
        instructions = _task_instructions(proc.pid)
        _, status, usage = os.wait4(proc.pid, 0)
    else:
        _, status, usage = os.wait4(proc.pid, 0)
        try:
            instructions = _value(proc.counter)
        finally:
            os.close(proc.counter)
    proc.returncode = os.waitstatus_to_exitcode(status)
    return Reaped(status, usage, instructions)


class Live:
    """Instructions a running process has retired so far, read as often as wanted: on Linux user
    mode, and kernel mode too when ``kernel`` (which needs ``kernel_countable``); macOS always
    counts both."""

    def __init__(self, pid: int, kernel: bool = False) -> None:
        self.pid = pid
        self.kernel = kernel
        self.fds: dict[int, int] = {}  # Linux: one counter per thread id seen

    def read(self) -> int:
        """Instructions since the process started (macOS) or since each thread was first seen (Linux)."""
        if DARWIN:
            return _task_instructions(self.pid)
        try:
            tids = [int(tid) for tid in os.listdir(f"/proc/{self.pid}/task")]
        except FileNotFoundError:
            tids = []
        for tid in tids:
            if tid not in self.fds:
                try:
                    self.fds[tid] = _open(tid, 0, self.kernel)
                except Unavailable as exc:
                    if exc.errno != 3:  # ESRCH: the thread ended meanwhile
                        raise
        return sum(_value(fd) for fd in self.fds.values())

    def close(self) -> None:
        for fd in self.fds.values():
            os.close(fd)
        self.fds.clear()

    def __enter__(self) -> "Live":
        return self

    def __exit__(self, *exc: object) -> None:
        self.close()
