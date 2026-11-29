// Bun's runtime utilities (BunObject.cpp and escapeHTML.cpp).
import { nanoseconds as realNanoseconds } from "internal:loop";
import { mockClock, mockedHrtimeBigint } from "internal:mock-clock";

/** Nanoseconds elapsed on the VM's monotonic clock, or on the fake clock when enabled. */
export function nanoseconds(): number {
	if (!mockClock.active) return realNanoseconds();
	const ns = mockClock.ms * 1e6 + mockClock.ns;
	return Number.isSafeInteger(ns) ? ns : Number(mockedHrtimeBigint());
}
