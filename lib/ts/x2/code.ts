// x2:code — bytecode listings and host performance counters, backed by internal:x2.

import * as natives from "internal:x2";

/** An opaque VM code object. Use `functionOf` to make it callable. */
export type Code = object;

/** Replacement instructions keyed by word offset. */
export type Edits = Record<number, string> | Map<number | string, string>;

/** The adaptive state of one inline cache site. */
export interface SiteState {
  pc: number;
  kind: "attr" | "global" | "call" | "item" | "iter" | "binary";
  state: "specialised" | "disabled" | "warming";
  warming: number | null;
  misses: number;
  respecs: number;
  opcode: string;
}

/** Numeric keys returned by `counters()`, whether supported or not. */
export type CounterName =
  | "instructions" | "cycles" | "userNs" | "systemNs"
  | "branches" | "branchMisses" | "cacheReferences" | "cacheMisses"
  | "pageFaults" | "contextSwitches" | "pageIns" | "packageIdleWakeups" | "interruptWakeups"
  | "diskReadBytes" | "diskWriteBytes"
  | "qosDefaultNs" | "qosMaintenanceNs" | "qosBackgroundNs" | "qosUtilityNs"
  | "qosLegacyNs" | "qosUserInitiatedNs" | "qosUserInteractiveNs"
  | "billedSystemNs" | "servicedSystemNs" | "logicalWriteBytes" | "peakPhysicalFootprintBytes"
  | "billedEnergy" | "servicedEnergy" | "runnableNs"
  | "performanceUserNs" | "performanceSystemNs" | "performanceInstructions" | "performanceCycles"
  | "energyNj" | "performanceEnergyNj" | "secureSystemNs" | "performanceSecureSystemNs"
  | "peakNeuralFootprintBytes" | "pageWaitNs" | "pageCacheHits"
  | "threadCycles" | "threadUserNs" | "threadSystemNs"
  | "peakResidentBytes" | "peakCommitBytes" | "peakPagedPoolBytes" | "peakNonpagedPoolBytes";

/** A host counter snapshot. Unavailable counters are `null`. */
export interface Counters extends Record<CounterName, number | null> {
  /** Default scope: macOS and Windows task, or Linux thread. `thread*` keys always refer to the calling thread. */
  scope: "task" | "thread" | null;
  /** The camelCase names of the counters with readings, not including metadata. */
  available: CounterName[];
}

/** Parse and verify a `--dump=bc` listing, including nested code, and load it as code. */
export const assemble: (text: string) => Code = natives.assemble;

/**
 * Replace individual canonical instructions with others of the same length and return
 * new, cold code. Passing a function also rebinds its code. Experimental: a malformed edit
 * can miscompile or crash.
 */
export const patch: (fnOrCode: unknown, edits: Edits) => Code = natives.patch;

/** Make a function from code with no free variables, defaulting to the caller's globals. */
export const functionOf: (code: Code, globals?: object | null) => (...args: unknown[]) => unknown = natives.functionOf;

/** Read the current inline cache state, without changing it. */
export const siteState: (fnOrCode: unknown) => SiteState[] = natives.siteState;

/** Retired instructions so far, or `null` if unavailable. */
export const instructions: () => number | null = natives.instructions;

/** CPU cycles so far, or `null` if unavailable. */
export const cycles: () => number | null = natives.cycles;

/** Read the available hardware and OS performance counters. */
export const counters: () => Counters = natives.counters;

/**
 * Estimate instructions per iteration from `fn(n1, ...args)` and `fn(n2, ...args)`.
 * First call `fn(n1, ...args)` as an unmeasured warm-up for start-up and compilation.
 * The default counts are 200,000 and 1,200,000; throws if there is no instruction counter.
 */
export const measure: <Args extends unknown[]>(
  fn: (n: number, ...args: Args) => unknown,
  n1?: number | null,
  n2?: number | null,
  ...args: Args
) => number = natives.measure;

/**
 * Like `measure`, including its unmeasured warm-up, but for the named counter.
 * Throws if the counter is unavailable.
 */
export const measureBy: <Args extends unknown[]>(
  counter: CounterName,
  fn: (n: number, ...args: Args) => unknown,
  n1?: number | null,
  n2?: number | null,
  ...args: Args
) => number = natives.measureBy;
