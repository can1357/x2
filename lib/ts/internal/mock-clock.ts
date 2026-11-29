// internal:mock-clock — the monotonic clock `bun:test`'s fake timers substitute for the real one:
// `Bun.nanoseconds()`, `performance.now()`, `performance.timeOrigin`, `process.hrtime()` and
// `process.uptime()` read it while it is set (Bun's `overridden_performance_now`, `overridden_time_origin` and
// `mock_time`). The wall clock (`Date`) is overridden natively (`internal:bun-test-native`
// `setDateNow`).

export interface MockClock {
    /** Whether the fake monotonic clock replaces the real one. */
    active: boolean;
    /** Whole milliseconds of the fake monotonic clock (it starts at 0 when fake timers start). */
    ms: number;
    /** Nanoseconds past `ms` (0 to 999999). */
    ns: number;
    /** The `performance.timeOrigin` of the fake clock (`Date.now()` minus `performance.now()`);
     * `undefined` is the real one. */
    timeOrigin: number | undefined;
}

/** The process-wide (per thread) mocked clock; `bun:test`'s timers module writes it. */
export const mockClock: MockClock = {
    active: false,
    ms: 0,
    ns: 0,
    timeOrigin: undefined,
};

/** `performance.now()` of the fake clock: milliseconds with the nanosecond fraction. */
export function mockedPerformanceNow(): number {
    return mockClock.ms + mockClock.ns / 1e6;
}

/** `process.hrtime()` of the fake clock: `[seconds, nanoseconds]`. */
export function mockedHrtime(): [number, number] {
    const ms = mockClock.ms;
    return [Math.floor(ms / 1000), (ms % 1000) * 1e6 + mockClock.ns];
}

/** `process.hrtime.bigint()` of the fake clock. */
export function mockedHrtimeBigint(): bigint {
    return BigInt(mockClock.ms) * 1000000n + BigInt(mockClock.ns);
}
