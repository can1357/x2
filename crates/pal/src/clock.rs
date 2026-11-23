//! Monotonic host timestamps used by profiling and collection logs.

/// The perf-counter clock in nanoseconds, the one `time.perf_counter_ns()` reads:
/// `CLOCK_UPTIME_RAW` on macOS, `CLOCK_MONOTONIC` on Linux.
#[cfg(unix)]
pub fn perf_counter_ns() -> i64 {
    #[cfg(target_os = "macos")]
    const CLOCK: libc::clockid_t = libc::CLOCK_UPTIME_RAW;
    #[cfg(not(target_os = "macos"))]
    const CLOCK: libc::clockid_t = libc::CLOCK_MONOTONIC;
    let mut now = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `now` is a valid `timespec` to write; the clock exists on every supported
    // target, so the call cannot fail.
    unsafe { libc::clock_gettime(CLOCK, &raw mut now) };
    #[cfg(target_os = "emscripten")]
    let nanos = i64::from(now.tv_nsec);
    #[cfg(not(target_os = "emscripten"))]
    let nanos = now.tv_nsec;
    now.tv_sec.saturating_mul(1_000_000_000).saturating_add(nanos)
}

/// The perf-counter clock in nanoseconds, the one `time.perf_counter_ns()` reads: the
/// Windows performance counter, as CPython's `perf_counter` uses it.
#[cfg(windows)]
pub fn perf_counter_ns() -> i64 {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn QueryPerformanceCounter(count: *mut i64) -> i32;
        fn QueryPerformanceFrequency(frequency: *mut i64) -> i32;
    }
    static FREQUENCY: std::sync::LazyLock<i128> = std::sync::LazyLock::new(|| {
        let mut frequency = 0;
        // SAFETY: valid out-pointer; frequency is fixed at boot and positive.
        unsafe { QueryPerformanceFrequency(&raw mut frequency) };
        i128::from(frequency)
    });
    let mut ticks = 0;
    // SAFETY: valid out-pointer; the counter is supported on all Windows targets.
    unsafe { QueryPerformanceCounter(&raw mut ticks) };
    let nanos = i128::from(ticks) * 1_000_000_000 / *FREQUENCY;
    i64::try_from(nanos).unwrap_or(i64::MAX)
}
