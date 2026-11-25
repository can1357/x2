//! Hardware counters and CPU time for the current task (macOS) or thread (Linux).

/// A snapshot of the counters available on the host.
#[derive(Default)]
pub struct Snapshot {
    /// Retired instructions.
    pub instructions: Option<u64>,
    /// CPU cycles.
    pub cycles: Option<u64>,
    /// User CPU time in nanoseconds.
    pub user_ns: Option<u64>,
    /// System CPU time in nanoseconds.
    pub system_ns: Option<u64>,
    /// `task` for macOS, `thread` for Linux, or absent on unsupported hosts.
    pub scope: Option<&'static str>,
}

/// Returns retired instructions, or `None` if no instruction counter is available.
pub fn instructions() -> Option<u64> {
    platform::instructions()
}

/// Returns CPU cycles, or `None` if no cycle counter is available.
pub fn cycles() -> Option<u64> {
    platform::cycles()
}

/// Reads the available hardware counters and CPU times.
pub fn read() -> Snapshot {
    platform::read()
}

#[cfg(target_os = "macos")]
mod platform {
    use std::mem::MaybeUninit;

    use super::Snapshot;

    fn task() -> Option<libc::rusage_info_v4> {
        let mut info = MaybeUninit::<libc::rusage_info_v4>::uninit();
        // SAFETY: the V4 flavor writes exactly this struct on success.
        unsafe {
            if libc::proc_pid_rusage(libc::getpid(), libc::RUSAGE_INFO_V4, info.as_mut_ptr().cast()) != 0 {
                return None;
            }
            Some(info.assume_init())
        }
    }

    pub(super) fn instructions() -> Option<u64> {
        Some(task()?.ri_instructions)
    }

    pub(super) fn cycles() -> Option<u64> {
        Some(task()?.ri_cycles)
    }

    pub(super) fn read() -> Snapshot {
        let mut snapshot = Snapshot { scope: Some("task"), ..Snapshot::default() };
        if let Some(info) = task() {
            snapshot.instructions = Some(info.ri_instructions);
            snapshot.cycles = Some(info.ri_cycles);
            snapshot.user_ns = Some(info.ri_user_time);
            snapshot.system_ns = Some(info.ri_system_time);
        }
        snapshot
    }
}

#[cfg(target_os = "linux")]
mod platform {
    use std::fs::File;
    use std::io::Read;
    use std::mem::MaybeUninit;
    use std::os::fd::FromRawFd;

    use super::Snapshot;

    // The first PERF_ATTR_SIZE_VER0 bytes of Linux's struct perf_event_attr.
    #[repr(C)]
    struct Attr {
        kind: u32,
        size: u32,
        config: u64,
        sample_period: u64,
        sample_type: u64,
        read_format: u64,
        flags: u64,
        wakeup_events: u32,
        bp_type: u32,
        config1: u64,
    }

    const PERF_TYPE_HARDWARE: u32 = 0;
    const PERF_COUNT_HW_CPU_CYCLES: u64 = 0;
    const PERF_COUNT_HW_INSTRUCTIONS: u64 = 1;
    const PERF_FLAG_FD_CLOEXEC: libc::c_ulong = 1 << 3;
    const INHERIT: u64 = 1 << 1;
    const EXCLUDE_KERNEL: u64 = 1 << 5;
    const EXCLUDE_HV: u64 = 1 << 6;

    fn open(config: u64) -> Option<File> {
        let flags = INHERIT | EXCLUDE_KERNEL | EXCLUDE_HV;
        let attr = Attr {
            kind: PERF_TYPE_HARDWARE,
            size: size_of::<Attr>() as u32,
            config,
            sample_period: 0,
            sample_type: 0,
            read_format: 0,
            flags: if cfg!(target_endian = "big") { flags.reverse_bits() } else { flags },
            wakeup_events: 0,
            bp_type: 0,
            config1: 0,
        };
        // SAFETY: attr has the kernel's version-zero layout; pid 0 selects this thread,
        // cpu -1 follows it across CPUs, and group_fd -1 opens a standalone event.
        let fd = unsafe {
            libc::syscall(libc::SYS_perf_event_open as libc::c_long, &raw const attr, 0_i32, -1_i32, -1_i32, PERF_FLAG_FD_CLOEXEC)
        };
        if fd < 0 {
            return None;
        }
        // SAFETY: a successful perf_event_open returns a newly owned descriptor.
        Some(unsafe { File::from_raw_fd(fd as libc::c_int) })
    }

    struct Counters {
        instructions: Option<File>,
        cycles: Option<File>,
    }

    thread_local! {
        static COUNTERS: Counters = Counters {
            instructions: open(PERF_COUNT_HW_INSTRUCTIONS),
            cycles: open(PERF_COUNT_HW_CPU_CYCLES),
        };
    }

    fn value(mut counter: &File) -> Option<u64> {
        let mut bytes = [0; 8];
        counter.read_exact(&mut bytes).ok()?;
        Some(u64::from_ne_bytes(bytes))
    }

    pub(super) fn instructions() -> Option<u64> {
        COUNTERS.try_with(|c| c.instructions.as_ref().and_then(value)).ok().flatten()
    }

    pub(super) fn cycles() -> Option<u64> {
        COUNTERS.try_with(|c| c.cycles.as_ref().and_then(value)).ok().flatten()
    }

    fn time_ns(time: libc::timeval) -> Option<u64> {
        let seconds = u64::try_from(time.tv_sec).ok()?;
        let micros = u64::try_from(time.tv_usec).ok()?;
        seconds.checked_mul(1_000_000_000)?.checked_add(micros.checked_mul(1_000)?)
    }

    pub(super) fn read() -> Snapshot {
        let mut snapshot = Snapshot {
            instructions: instructions(),
            cycles: cycles(),
            scope: Some("thread"),
            ..Snapshot::default()
        };
        let mut usage = MaybeUninit::<libc::rusage>::zeroed();
        // SAFETY: getrusage takes a pointer to a writable rusage.
        if unsafe { libc::getrusage(libc::RUSAGE_THREAD, usage.as_mut_ptr()) } == 0 {
            // SAFETY: the call succeeded and wrote the usage into the initialized buffer.
            let usage = unsafe { usage.assume_init() };
            snapshot.user_ns = time_ns(usage.ru_utime);
            snapshot.system_ns = time_ns(usage.ru_stime);
        }
        snapshot
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
mod platform {
    use super::Snapshot;

    pub(super) fn instructions() -> Option<u64> {
        None
    }

    pub(super) fn cycles() -> Option<u64> {
        None
    }

    pub(super) fn read() -> Snapshot {
        Snapshot::default()
    }
}
