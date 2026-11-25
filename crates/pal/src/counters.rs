//! Performance counters for the current task or thread, according to the host OS.

macro_rules! counters {
    ($($(#[$doc:meta])* $variant:ident => $key:literal),+ $(,)?) => {
        /// One cumulative performance counter. Not every host can supply every counter.
        #[derive(Clone, Copy)]
        #[repr(usize)]
        pub enum Counter {
            $($(#[$doc])* $variant),+
        }

        impl Counter {
            /// All counter keys in report order, including ones unavailable on this host.
            pub const ALL: &'static [Self] = &[$(Self::$variant),+];

            /// The counter's `snake_case` record key.
            pub const fn key(self) -> &'static str {
                match self {
                    $(Self::$variant => $key),+
                }
            }
        }
    };
}

counters! {
    /// Retired instructions.
    Instructions => "instructions",
    /// CPU cycles.
    Cycles => "cycles",
    /// User CPU time in nanoseconds.
    UserNs => "user_ns",
    /// System CPU time in nanoseconds.
    SystemNs => "system_ns",
    /// Retired branch instructions.
    Branches => "branches",
    /// Mispredicted branches.
    BranchMisses => "branch_misses",
    /// Hardware cache references.
    CacheReferences => "cache_references",
    /// Hardware cache misses.
    CacheMisses => "cache_misses",
    /// Major and minor page faults.
    PageFaults => "page_faults",
    /// Context switches.
    ContextSwitches => "context_switches",
    /// Page-ins.
    PageIns => "page_ins",
    /// Package idle wakeups.
    PackageIdleWakeups => "package_idle_wakeups",
    /// Interrupt wakeups.
    InterruptWakeups => "interrupt_wakeups",
    /// Bytes read from disk.
    DiskReadBytes => "disk_read_bytes",
    /// Bytes written to disk.
    DiskWriteBytes => "disk_write_bytes",
    /// Default QoS CPU time in nanoseconds.
    QosDefaultNs => "qos_default_ns",
    /// Maintenance QoS CPU time in nanoseconds.
    QosMaintenanceNs => "qos_maintenance_ns",
    /// Background QoS CPU time in nanoseconds.
    QosBackgroundNs => "qos_background_ns",
    /// Utility QoS CPU time in nanoseconds.
    QosUtilityNs => "qos_utility_ns",
    /// Legacy QoS CPU time in nanoseconds.
    QosLegacyNs => "qos_legacy_ns",
    /// User-initiated QoS CPU time in nanoseconds.
    QosUserInitiatedNs => "qos_user_initiated_ns",
    /// User-interactive QoS CPU time in nanoseconds.
    QosUserInteractiveNs => "qos_user_interactive_ns",
    /// System CPU time billed to the task, in nanoseconds.
    BilledSystemNs => "billed_system_ns",
    /// System CPU time serviced by the task, in nanoseconds.
    ServicedSystemNs => "serviced_system_ns",
    /// Bytes written as accounted by the filesystem.
    LogicalWriteBytes => "logical_write_bytes",
    /// Lifetime peak physical footprint in bytes.
    PeakPhysicalFootprintBytes => "peak_physical_footprint_bytes",
    /// Billed energy in the host's accounting units.
    BilledEnergy => "billed_energy",
    /// Serviced energy in the host's accounting units.
    ServicedEnergy => "serviced_energy",
    /// Time threads were runnable, in nanoseconds.
    RunnableNs => "runnable_ns",
    /// User CPU time on performance cores, in nanoseconds.
    PerformanceUserNs => "performance_user_ns",
    /// System CPU time on performance cores, in nanoseconds.
    PerformanceSystemNs => "performance_system_ns",
    /// Retired instructions on performance cores.
    PerformanceInstructions => "performance_instructions",
    /// CPU cycles on performance cores.
    PerformanceCycles => "performance_cycles",
    /// CPU energy in nanojoules.
    EnergyNj => "energy_nj",
    /// CPU energy on performance cores, in nanojoules.
    PerformanceEnergyNj => "performance_energy_nj",
    /// CPU time in the secure system, in nanoseconds.
    SecureSystemNs => "secure_system_ns",
    /// CPU time in the secure system on performance cores, in nanoseconds.
    PerformanceSecureSystemNs => "performance_secure_system_ns",
    /// Lifetime peak neural footprint in bytes.
    PeakNeuralFootprintBytes => "peak_neural_footprint_bytes",
    /// Time waiting for pages, in nanoseconds.
    PageWaitNs => "page_wait_ns",
    /// Page cache hits.
    PageCacheHits => "page_cache_hits",
    /// CPU cycles of the calling thread when the default scope is the task.
    ThreadCycles => "thread_cycles",
    /// User CPU time of the calling thread, in nanoseconds.
    ThreadUserNs => "thread_user_ns",
    /// System CPU time of the calling thread, in nanoseconds.
    ThreadSystemNs => "thread_system_ns",
    /// Lifetime peak resident working set in bytes.
    PeakResidentBytes => "peak_resident_bytes",
    /// Lifetime peak commit charge in bytes.
    PeakCommitBytes => "peak_commit_bytes",
    /// Lifetime peak paged-pool usage in bytes.
    PeakPagedPoolBytes => "peak_paged_pool_bytes",
    /// Lifetime peak nonpaged-pool usage in bytes.
    PeakNonpagedPoolBytes => "peak_nonpaged_pool_bytes",
}

impl Counter {
    /// Reads this counter, or returns `None` when it is unavailable.
    pub fn read(self) -> Option<u64> {
        platform::counter(self)
    }
}

/// A snapshot of the counters available on the host.
pub struct Snapshot {
    values: [Option<u64>; Counter::ALL.len()],
    /// Default scope: `"task"` (macOS and Windows), `"thread"` (Linux), or `None`.
    pub scope: Option<&'static str>,
}

impl Snapshot {
    const fn new(scope: Option<&'static str>) -> Self {
        Self { values: [None; Counter::ALL.len()], scope }
    }

    /// Gets one counter's reading from this snapshot, if available.
    pub const fn get(&self, counter: Counter) -> Option<u64> {
        self.values[counter as usize]
    }

    const fn set(&mut self, counter: Counter, value: Option<u64>) {
        self.values[counter as usize] = value;
    }
}

/// Returns retired instructions, or `None` if no instruction counter is available.
pub fn instructions() -> Option<u64> {
    Counter::Instructions.read()
}

/// Returns CPU cycles, or `None` if no cycle counter is available.
pub fn cycles() -> Option<u64> {
    Counter::Cycles.read()
}

/// Reads the available performance counters.
pub fn read() -> Snapshot {
    platform::read()
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn usage(who: libc::c_int) -> Option<libc::rusage> {
    let mut result = std::mem::MaybeUninit::<libc::rusage>::zeroed();
    // SAFETY: getrusage takes a writable rusage pointer and initializes it on success.
    unsafe {
        (libc::getrusage(who, result.as_mut_ptr()) == 0).then(|| result.assume_init())
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use std::io;
    use std::mem::MaybeUninit;
    use std::sync::LazyLock;
    use std::sync::atomic::{AtomicI32, Ordering::Relaxed};

    use super::Counter::{self, *};
    use super::Snapshot;

    // <sys/resource.h>'s V5 and V6 extend the prefix bound by libc. Older
    // kernels use the same size for V6, with more trailing reserved words.
    const RUSAGE_INFO_V6: libc::c_int = 6;

    #[repr(C)]
    struct RusageV6 {
        v4: libc::rusage_info_v4,
        flags: u64,
        user_ptime: u64,
        system_ptime: u64,
        pinstructions: u64,
        pcycles: u64,
        energy_nj: u64,
        penergy_nj: u64,
        secure_time_in_system: u64,
        secure_ptime_in_system: u64,
        neural_footprint: u64,
        lifetime_max_neural_footprint: u64,
        interval_max_neural_footprint: u64,
        conclave_footprint: u64,
        page_wait_time_mach: u64,
        page_cache_hits: u64,
        reserved: [u64; 6],
    }

    const _: () = assert!(size_of::<RusageV6>() == 464);

    fn task() -> Option<(libc::c_int, RusageV6)> {
        static FLAVOR: AtomicI32 = AtomicI32::new(RUSAGE_INFO_V6);
        let newest = FLAVOR.load(Relaxed);
        // SAFETY: getpid takes no arguments.
        let pid = unsafe { libc::getpid() };
        let mut info = MaybeUninit::<RusageV6>::zeroed();
        for flavor in (libc::RUSAGE_INFO_V0..=newest).rev() {
            // SAFETY: every flavor writes at most the full V6 layout.
            if unsafe { libc::proc_pid_rusage(pid, flavor, info.as_mut_ptr().cast()) } == 0 {
                if flavor != newest {
                    FLAVOR.store(flavor, Relaxed);
                }
                // SAFETY: the kernel initialized the prefix; the remaining fields are zeroed.
                return Some((flavor, unsafe { info.assume_init() }));
            }
            if io::Error::last_os_error().raw_os_error() != Some(libc::EINVAL) {
                break;
            }
        }
        None
    }

    fn ns(ticks: u64) -> Option<u64> {
        #[expect(deprecated, reason = "only the timebase is needed, already bound by libc")]
        static TIMEBASE: LazyLock<Option<(u128, u128)>> = LazyLock::new(|| {
            let mut info = MaybeUninit::<libc::mach_timebase_info>::uninit();
            // SAFETY: writes a mach_timebase_info on success.
            if unsafe { libc::mach_timebase_info(info.as_mut_ptr()) } != 0 {
                return None;
            }
            // SAFETY: successful call above initialized the result.
            let info = unsafe { info.assume_init() };
            (info.denom != 0).then_some((u128::from(info.numer), u128::from(info.denom)))
        });
        let (numer, denom) = (*TIMEBASE)?;
        u64::try_from(u128::from(ticks) * numer / denom).ok()
    }

    // The kernel supplies no validity bit for optional PMU/energy accounting
    // or for newer uses of previously reserved words. Zero is inconclusive.
    fn observed(value: u64) -> Option<u64> {
        (value != 0).then_some(value)
    }

    fn task_value(counter: Counter, version: libc::c_int, info: &RusageV6) -> Option<u64> {
        let base = &info.v4;
        match counter {
            UserNs => ns(base.ri_user_time),
            SystemNs => ns(base.ri_system_time),
            PageIns => Some(base.ri_pageins),
            PackageIdleWakeups => Some(base.ri_pkg_idle_wkups),
            InterruptWakeups => Some(base.ri_interrupt_wkups),
            DiskReadBytes if version >= libc::RUSAGE_INFO_V2 => Some(base.ri_diskio_bytesread),
            DiskWriteBytes if version >= libc::RUSAGE_INFO_V2 => Some(base.ri_diskio_byteswritten),
            QosDefaultNs if version >= libc::RUSAGE_INFO_V3 => ns(base.ri_cpu_time_qos_default),
            QosMaintenanceNs if version >= libc::RUSAGE_INFO_V3 => ns(base.ri_cpu_time_qos_maintenance),
            QosBackgroundNs if version >= libc::RUSAGE_INFO_V3 => ns(base.ri_cpu_time_qos_background),
            QosUtilityNs if version >= libc::RUSAGE_INFO_V3 => ns(base.ri_cpu_time_qos_utility),
            QosLegacyNs if version >= libc::RUSAGE_INFO_V3 => ns(base.ri_cpu_time_qos_legacy),
            QosUserInitiatedNs if version >= libc::RUSAGE_INFO_V3 => ns(base.ri_cpu_time_qos_user_initiated),
            QosUserInteractiveNs if version >= libc::RUSAGE_INFO_V3 => ns(base.ri_cpu_time_qos_user_interactive),
            BilledSystemNs if version >= libc::RUSAGE_INFO_V3 => ns(base.ri_billed_system_time),
            ServicedSystemNs if version >= libc::RUSAGE_INFO_V3 => ns(base.ri_serviced_system_time),
            LogicalWriteBytes if version >= libc::RUSAGE_INFO_V4 => Some(base.ri_logical_writes),
            PeakPhysicalFootprintBytes => observed(base.ri_lifetime_max_phys_footprint),
            Instructions => observed(base.ri_instructions),
            Cycles => observed(base.ri_cycles),
            BilledEnergy => observed(base.ri_billed_energy),
            ServicedEnergy => observed(base.ri_serviced_energy),
            RunnableNs if version >= libc::RUSAGE_INFO_V4 => ns(base.ri_runnable_time),
            PerformanceUserNs => ns(observed(info.user_ptime)?),
            PerformanceSystemNs => ns(observed(info.system_ptime)?),
            PerformanceInstructions => observed(info.pinstructions),
            PerformanceCycles => observed(info.pcycles),
            EnergyNj => observed(info.energy_nj),
            PerformanceEnergyNj => observed(info.penergy_nj),
            SecureSystemNs => ns(observed(info.secure_time_in_system)?),
            PerformanceSecureSystemNs => ns(observed(info.secure_ptime_in_system)?),
            PeakNeuralFootprintBytes => observed(info.lifetime_max_neural_footprint),
            PageWaitNs => ns(observed(info.page_wait_time_mach)?),
            PageCacheHits => observed(info.page_cache_hits),
            _ => None,
        }
    }

    fn event_value(counter: Counter, usage: &libc::rusage) -> Option<u64> {
        let (first, second) = match counter {
            PageFaults => (usage.ru_minflt, usage.ru_majflt),
            ContextSwitches => (usage.ru_nvcsw, usage.ru_nivcsw),
            _ => return None,
        };
        u64::try_from(first).ok()?.checked_add(u64::try_from(second).ok()?)
    }

    pub(super) fn counter(counter: Counter) -> Option<u64> {
        match counter {
            PageFaults | ContextSwitches => event_value(counter, &super::usage(libc::RUSAGE_SELF)?),
            _ => {
                let (version, info) = task()?;
                task_value(counter, version, &info)
            }
        }
    }

    pub(super) fn read() -> Snapshot {
        let mut snapshot = Snapshot::new(Some("task"));
        if let Some((version, info)) = task() {
            for &counter in Counter::ALL {
                snapshot.set(counter, task_value(counter, version, &info));
            }
        }
        if let Some(usage) = super::usage(libc::RUSAGE_SELF) {
            for counter in [PageFaults, ContextSwitches] {
                snapshot.set(counter, event_value(counter, &usage));
            }
        }
        snapshot
    }
}

#[cfg(target_os = "linux")]
mod platform {
    use std::cell::OnceCell;
    use std::fs::File;
    use std::io::Read;
    use std::os::fd::FromRawFd;

    use super::Counter::{self, *};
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

    const _: () = assert!(size_of::<Attr>() == 64);

    const PERF_TYPE_HARDWARE: u32 = 0;
    const PERF_TYPE_SOFTWARE: u32 = 1;
    const PERF_COUNT_HW_CPU_CYCLES: u64 = 0;
    const PERF_COUNT_HW_INSTRUCTIONS: u64 = 1;
    const PERF_COUNT_HW_CACHE_REFERENCES: u64 = 2;
    const PERF_COUNT_HW_CACHE_MISSES: u64 = 3;
    const PERF_COUNT_HW_BRANCH_INSTRUCTIONS: u64 = 4;
    const PERF_COUNT_HW_BRANCH_MISSES: u64 = 5;
    const PERF_COUNT_SW_PAGE_FAULTS: u64 = 2;
    const PERF_COUNT_SW_CONTEXT_SWITCHES: u64 = 3;
    const PERF_FLAG_FD_CLOEXEC: libc::c_ulong = 1 << 3;
    const INHERIT: u64 = 1 << 1;
    const EXCLUDE_KERNEL: u64 = 1 << 5;
    const EXCLUDE_HV: u64 = 1 << 6;

    const EVENTS: [(Counter, u32, u64); 8] = [
        (Instructions, PERF_TYPE_HARDWARE, PERF_COUNT_HW_INSTRUCTIONS),
        (Cycles, PERF_TYPE_HARDWARE, PERF_COUNT_HW_CPU_CYCLES),
        (Branches, PERF_TYPE_HARDWARE, PERF_COUNT_HW_BRANCH_INSTRUCTIONS),
        (BranchMisses, PERF_TYPE_HARDWARE, PERF_COUNT_HW_BRANCH_MISSES),
        (CacheReferences, PERF_TYPE_HARDWARE, PERF_COUNT_HW_CACHE_REFERENCES),
        (CacheMisses, PERF_TYPE_HARDWARE, PERF_COUNT_HW_CACHE_MISSES),
        (PageFaults, PERF_TYPE_SOFTWARE, PERF_COUNT_SW_PAGE_FAULTS),
        (ContextSwitches, PERF_TYPE_SOFTWARE, PERF_COUNT_SW_CONTEXT_SWITCHES),
    ];

    thread_local! {
        static EVENTS_FD: [OnceCell<Option<File>>; EVENTS.len()] =
            const { [const { OnceCell::new() }; EVENTS.len()] };
    }

    fn open(kind: u32, config: u64) -> Option<File> {
        // Switches are kernel events: excluding the kernel would silently count
        // none. If policy disallows the event, leave it unavailable.
        let flags = INHERIT | EXCLUDE_HV
            | if kind == PERF_TYPE_SOFTWARE && config == PERF_COUNT_SW_CONTEXT_SWITCHES {
                0
            } else {
                EXCLUDE_KERNEL
            };
        let attr = Attr {
            kind,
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

    fn event_value(index: usize, fd: &OnceCell<Option<File>>) -> Option<u64> {
        let (_, kind, config) = EVENTS[index];
        let mut file = fd.get_or_init(|| open(kind, config)).as_ref()?;
        let mut bytes = [0; 8];
        file.read_exact(&mut bytes).ok()?;
        Some(u64::from_ne_bytes(bytes))
    }

    fn time_ns(time: libc::timeval) -> Option<u64> {
        let seconds = u64::try_from(time.tv_sec).ok()?;
        let micros = u64::try_from(time.tv_usec).ok()?;
        seconds.checked_mul(1_000_000_000)?.checked_add(micros.checked_mul(1_000)?)
    }

    pub(super) fn counter(counter: Counter) -> Option<u64> {
        match counter {
            UserNs => time_ns(super::usage(libc::RUSAGE_THREAD)?.ru_utime),
            SystemNs => time_ns(super::usage(libc::RUSAGE_THREAD)?.ru_stime),
            _ => {
                let index = EVENTS.iter().position(|(event, _, _)| *event as usize == counter as usize)?;
                EVENTS_FD.try_with(|fds| event_value(index, &fds[index])).ok().flatten()
            }
        }
    }

    pub(super) fn read() -> Snapshot {
        let mut snapshot = Snapshot::new(Some("thread"));
        if let Some(usage) = super::usage(libc::RUSAGE_THREAD) {
            snapshot.set(UserNs, time_ns(usage.ru_utime));
            snapshot.set(SystemNs, time_ns(usage.ru_stime));
        }
        let _ = EVENTS_FD.try_with(|fds| {
            for (index, (counter, _, _)) in EVENTS.into_iter().enumerate() {
                snapshot.set(counter, event_value(index, &fds[index]));
            }
        });
        snapshot
    }
}

#[cfg(windows)]
mod platform {
    use std::ffi::c_void;
    use std::mem::MaybeUninit;

    use super::Counter::{self, *};
    use super::Snapshot;

    type Handle = *mut c_void;

    #[repr(C)]
    struct FileTime {
        low: u32,
        high: u32,
    }

    #[repr(C)]
    struct ProcessMemoryCounters {
        size: u32,
        page_faults: u32,
        peak_working_set_size: usize,
        working_set_size: usize,
        quota_peak_paged_pool_usage: usize,
        quota_paged_pool_usage: usize,
        quota_peak_nonpaged_pool_usage: usize,
        quota_nonpaged_pool_usage: usize,
        pagefile_usage: usize,
        peak_pagefile_usage: usize,
    }

    // Kernel32 ABI: FILETIME and PROCESS_MEMORY_COUNTERS use DWORD and SIZE_T;
    // the GetCurrent* handles are pseudo-handles, never closed.
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentProcess() -> Handle;
        fn GetCurrentThread() -> Handle;
        fn QueryProcessCycleTime(process: Handle, cycles: *mut u64) -> i32;
        fn QueryThreadCycleTime(thread: Handle, cycles: *mut u64) -> i32;
        fn GetProcessTimes(process: Handle, creation: *mut FileTime, exit: *mut FileTime, kernel: *mut FileTime, user: *mut FileTime) -> i32;
        fn GetThreadTimes(thread: Handle, creation: *mut FileTime, exit: *mut FileTime, kernel: *mut FileTime, user: *mut FileTime) -> i32;
        fn K32GetProcessMemoryInfo(process: Handle, counters: *mut ProcessMemoryCounters, size: u32) -> i32;
    }

    fn process() -> Handle {
        // SAFETY: no preconditions; returns the current process pseudo-handle.
        unsafe { GetCurrentProcess() }
    }

    fn thread() -> Handle {
        // SAFETY: no preconditions; returns the calling thread pseudo-handle.
        unsafe { GetCurrentThread() }
    }

    fn cycles(thread_scope: bool) -> Option<u64> {
        let mut count = 0;
        // SAFETY: the respective pseudo-handle is valid and count is writable.
        let ok = unsafe {
            if thread_scope {
                QueryThreadCycleTime(thread(), &raw mut count)
            } else {
                QueryProcessCycleTime(process(), &raw mut count)
            }
        };
        (ok != 0).then_some(count)
    }

    fn ns(time: FileTime) -> Option<u64> {
        ((u64::from(time.high) << 32) | u64::from(time.low)).checked_mul(100)
    }

    fn times(thread_scope: bool) -> Option<(FileTime, FileTime)> {
        let mut creation = MaybeUninit::uninit();
        let mut exit = MaybeUninit::uninit();
        let mut kernel = MaybeUninit::uninit();
        let mut user = MaybeUninit::uninit();
        // SAFETY: the respective pseudo-handle is valid and all four pointers
        // are writable. Only user and kernel time are consumed, on success.
        unsafe {
            let ok = if thread_scope {
                GetThreadTimes(thread(), creation.as_mut_ptr(), exit.as_mut_ptr(), kernel.as_mut_ptr(), user.as_mut_ptr())
            } else {
                GetProcessTimes(process(), creation.as_mut_ptr(), exit.as_mut_ptr(), kernel.as_mut_ptr(), user.as_mut_ptr())
            };
            (ok != 0).then(|| (user.assume_init(), kernel.assume_init()))
        }
    }

    fn memory() -> Option<ProcessMemoryCounters> {
        let size = size_of::<ProcessMemoryCounters>() as u32;
        let mut counters = MaybeUninit::<ProcessMemoryCounters>::uninit();
        // SAFETY: the current process handle is valid, and exactly that many
        // bytes are writable at the pointer. Set cb before passing it to Win32.
        unsafe {
            (&raw mut (*counters.as_mut_ptr()).size).write(size);
            (K32GetProcessMemoryInfo(process(), counters.as_mut_ptr(), size) != 0)
                .then(|| counters.assume_init())
        }
    }

    const MEMORY_COUNTERS: [Counter; 5] = [
        PageFaults, PeakResidentBytes, PeakCommitBytes, PeakPagedPoolBytes, PeakNonpagedPoolBytes,
    ];

    fn memory_value(counter: Counter, memory: &ProcessMemoryCounters) -> Option<u64> {
        Some(match counter {
            PageFaults => u64::from(memory.page_faults),
            PeakResidentBytes => memory.peak_working_set_size as u64,
            PeakCommitBytes => memory.peak_pagefile_usage as u64,
            PeakPagedPoolBytes => memory.quota_peak_paged_pool_usage as u64,
            PeakNonpagedPoolBytes => memory.quota_peak_nonpaged_pool_usage as u64,
            _ => return None,
        })
    }

    pub(super) fn counter(counter: Counter) -> Option<u64> {
        match counter {
            Cycles => cycles(false),
            ThreadCycles => cycles(true),
            UserNs => ns(times(false)?.0),
            SystemNs => ns(times(false)?.1),
            ThreadUserNs => ns(times(true)?.0),
            ThreadSystemNs => ns(times(true)?.1),
            PageFaults | PeakResidentBytes | PeakCommitBytes | PeakPagedPoolBytes | PeakNonpagedPoolBytes => {
                memory_value(counter, &memory()?)
            }
            _ => None,
        }
    }

    pub(super) fn read() -> Snapshot {
        let mut snapshot = Snapshot::new(Some("task"));
        snapshot.set(Cycles, cycles(false));
        snapshot.set(ThreadCycles, cycles(true));
        if let Some((user, kernel)) = times(false) {
            snapshot.set(UserNs, ns(user));
            snapshot.set(SystemNs, ns(kernel));
        }
        if let Some((user, kernel)) = times(true) {
            snapshot.set(ThreadUserNs, ns(user));
            snapshot.set(ThreadSystemNs, ns(kernel));
        }
        if let Some(memory) = memory() {
            for counter in MEMORY_COUNTERS {
                snapshot.set(counter, memory_value(counter, &memory));
            }
        }
        snapshot
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
mod platform {
    use super::{Counter, Snapshot};

    pub(super) fn counter(_: Counter) -> Option<u64> {
        None
    }

    pub(super) fn read() -> Snapshot {
        Snapshot::new(None)
    }
}
