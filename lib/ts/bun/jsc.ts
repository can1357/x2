// bun:jsc — Bun's JavaScriptCore introspection module, with each JSC concept given its x2
// meaning (docs/roadmap/bun-compat.md, P6 "bun:jsc"):
//
// - Heap. x2's collector (crates/gc) is the heap. `gcAndSweep()` and `fullGC()` run a full
//   collection (`gc.collect()`), `edenGC()` a minor one (`gc.collect(0)`); each returns
//   `heapSize()`, the bytes of live heap objects. `heapStats()` takes `_x2.heap_census()`:
//   `objectTypeCounts` counts every allocated object by its x2 type name, `heapSize` sums
//   their slot and buffer bytes, `heapCapacity` is the collector's committed bytes and
//   `extraMemorySize` its external (off-heap) bytes. JSC's `mimalloc` statistics have no
//   counterpart: x2's heap is not mimalloc.
// - Protected objects are x2's permanent roots: the global object and the module table
//   (`sys.modules`). `getProtectedObjects()` lists them; `heapStats()` counts them.
// - `memoryUsage()`: `current`/`peak` are the process's resident set size now and at its
//   peak, `currentCommit`/`peakCommit` the collector's committed bytes now and at peak,
//   `pageFaults` the major page faults (`getrusage`).
// - `jscDescribe(value)` describes the value as x2 holds it: its x2 type and, for a heap
//   object, its address and size; `jscDescribeArray(value)` adds an array's element count.
//   `estimateShallowMemoryUsageOf(value)` is `sys.getsizeof` for heap values, 0 otherwise.
// - Tiers. x2 runs code in the interpreter, the baseline tier and the tracing JIT, whose
//   traces play the part of JSC's optimizing (DFG/FTL) compiles. `numberOfDFGCompiles(fn)`
//   is the number of traces installed for `fn`'s code, `reoptimizationRetryCount(fn)` the
//   recordings and installs given up there, `totalCompileTime(fn)` the milliseconds spent
//   optimizing and assembling them. `noFTL(fn)` keeps traces out of `fn`'s code (it stays in
//   the interpreter and baseline tier), `noInline(fn)` keeps `fn` from being inlined into
//   other traces, `noOSRExitFuzzing(fn)` exempts `fn` from `--deopt-stress`, and
//   `optimizeNextInvocation(fn)` makes `fn`'s next call trip its hot counter. Functions
//   without x2 code (natives, bound functions) are ignored, as JSC ignores non-JS functions.
// - Strings. `isRope(s)` is true for a string built by concatenation, which x2 keeps in a
//   buffer that later appends extend in place: its counterpart of a rope.
// - `serialize`/`deserialize` use internal:serialize: JSC's SerializedScriptValue wire format
//   (version 14). `serialize` returns a SharedArrayBuffer, or a Buffer over one with
//   `{ binaryType: "nodebuffer" }`.
// - `setTimeZone(name)` validates the IANA name, sets `TZ` and re-reads it (`time.tzset`),
//   which every later `Date` uses; it returns the name.
// - `drainMicrotasks()` runs a microtask checkpoint: `process.nextTick` callbacks, promise
//   jobs and `queueMicrotask` callbacks, but no task (timers, I/O, messages).
// - `getRandomSeed()`/`setRandomSeed(seed)` read and restart `Math.random`'s sequence.
// - Sampling profiler. A Python thread samples the JS thread's frames
//   (`sys._current_frames`) every interval (microseconds, default 1000), with the GIL switch
//   interval lowered to match while it runs. Frames are innermost first; `category` is
//   "x2" (a sample does not show which tier ran the frame), `location` names the code's
//   first line and the bytecode offset, and the text reports have JSC's layout without its
//   tier breakdown. `profile(fn, interval, ...args)` profiles one call (awaiting a returned
//   promise); `startSamplingProfiler(directory?, interval?)` samples until exit, then writes
//   the text report into `directory` when one was given; `samplingProfilerStackTraces()`
//   returns its samples so far.
// - `callerSourceOrigin()` is the `file:` URL of the module that called the caller.
// - `releaseWeakRefs()` releases nothing: x2 keeps no WeakRef targets alive past their job.
// - Like a JSC build without the corresponding facility: `startRemoteDebugger()` checks its
//   arguments, then throws because x2 has no remote inspector; `codeCoverageForFile()` throws
//   "No source for file" (x2 records no control-flow profile); `bytecodeOrderStats()` and
//   `percentAvailableMemoryInUse()` return null (no bytecode order file, no heap limit).
// - `generateHeapSnapshotForDebugging()` returns JSC's GCDebugging snapshot layout over the
//   collector's tracked objects (`gc.get_objects()`) and their references.

import * as builtins from "py:builtins";
import * as gc from "py:gc";
import * as x2 from "py:_x2";
import * as posix from "py:posix";
import * as sys from "py:sys";
import * as time from "py:time";
import * as loop from "internal:loop";
import * as natives from "internal:jsc";
import { deserialize as deserializeBytes, serialize as serializeValue } from "internal:serialize";
import { Buffer } from "node:buffer";
import process from "node:process";
import { pathToFileURL } from "node:url";

/** A JS or Python value whose shape is only known at run time. */
// biome-ignore lint/suspicious/noExplicitAny: dynamic object-model boundary
type Dynamic = any;

/** `vm::code::JitPolicy` bits. */
const NO_TRACE = 1;
const NO_INLINE = 2;
const NO_DEOPT_STRESS = 4;

// ---------------------------------------------------------------------------------------
// Heap.
// ---------------------------------------------------------------------------------------

/** Bytes of live heap objects, from the collector's counters. */
export function heapSize(): number {
  const stats = x2.gc_stats();
  return Math.max(Number(stats.live_bytes), Number(stats.bytes_allocated) - Number(stats.bytes_collected));
}

export function gcAndSweep(): number {
  gc.collect();
  return heapSize();
}

export function fullGC(): number {
  gc.collect();
  return heapSize();
}

export function edenGC(): number {
  gc.collect(0);
  return heapSize();
}

export function getProtectedObjects(): object[] {
  return [globalThis, sys.modules];
}

function typeName(value: unknown): string {
  return String(builtins.type(value).__name__);
}

export function heapStats(): {
  heapSize: number;
  heapCapacity: number;
  extraMemorySize: number;
  objectCount: number;
  protectedObjectCount: number;
  globalObjectCount: number;
  protectedGlobalObjectCount: number;
  objectTypeCounts: Record<string, number>;
  protectedObjectTypeCounts: Record<string, number>;
} {
  const census = x2.heap_census();
  const types = census[0];
  const objectTypeCounts: Record<string, number> = {};
  let objectCount = 0;
  let size = 0;
  for (const name of builtins.list(types)) {
    const row = types[name];
    const count = Number(row[0]);
    objectTypeCounts[String(name)] = count;
    objectCount += count;
    size += Number(row[1]) + Number(row[2]);
  }
  const protectedObjects = getProtectedObjects();
  const protectedObjectTypeCounts: Record<string, number> = {};
  for (const object of protectedObjects) {
    const name = object === globalThis ? "GlobalObject" : typeName(object);
    protectedObjectTypeCounts[name] = (protectedObjectTypeCounts[name] ?? 0) + 1;
  }
  const stats = x2.gc_stats();
  return {
    objectTypeCounts,
    protectedObjectTypeCounts,
    heapSize: size,
    heapCapacity: Math.max(size, Number(stats.committed_bytes)),
    extraMemorySize: Number(stats.external_bytes),
    objectCount,
    protectedObjectCount: protectedObjects.length,
    globalObjectCount: 1,
    protectedGlobalObjectCount: 1,
  };
}

let resourceModule: Dynamic;

export function memoryUsage(): {
  current: number;
  peak: number;
  currentCommit: number;
  peakCommit: number;
  pageFaults: number;
} {
  if (resourceModule === undefined) resourceModule = builtins.__import__("resource");
  const usage = resourceModule.getrusage(resourceModule.RUSAGE_SELF);
  const maxrss = Number(usage.ru_maxrss);
  const peak = sys.platform === "darwin" ? maxrss : maxrss * 1024;
  const current = process.memoryUsage().rss;
  const stats = x2.gc_stats();
  return {
    current,
    peak: Math.max(peak, current),
    currentCommit: Number(stats.committed_bytes),
    peakCommit: Number(stats.peak_committed_bytes),
    pageFaults: Number(usage.ru_majflt),
  };
}

function isImmediate(value: unknown): boolean {
  return value === undefined || value === null || typeof value === "number" || typeof value === "boolean";
}

export function estimateShallowMemoryUsageOf(value: unknown): number {
  return isImmediate(value) ? 0 : Number(sys.getsizeof(value));
}

export function jscDescribe(value: unknown): string {
  if (isImmediate(value)) return `${typeName(value)}: ${String(value)}`;
  const address = Number(builtins.id(value)).toString(16);
  const detail =
    typeof value === "string"
      ? `, length ${value.length}, ${natives.isConcatenation(value) ? "concatenation" : "flat"}`
      : "";
  return `${typeName(value)}: 0x${address} (${Number(sys.getsizeof(value))} bytes${detail})`;
}

export function jscDescribeArray(value: unknown): string | undefined {
  if (typeof value !== "object" || value === null) return undefined;
  if (!Array.isArray(value)) return `<Elements: none; ${jscDescribe(value)}>`;
  return `<Elements: length ${value.length}; ${jscDescribe(value)}>`;
}

export function percentAvailableMemoryInUse(): null {
  return null;
}

export function bytecodeOrderStats(): null {
  return null;
}

export function releaseWeakRefs(): undefined {
  return undefined;
}

export function generateHeapSnapshotForDebugging(): {
  version: number;
  type: string;
  nodes: (number | string)[];
  nodeClassNames: string[];
  edges: number[];
  edgeTypes: string[];
  edgeNames: string[];
  roots: number[];
  labels: string[];
} {
  const objects = gc.get_objects();
  const classNames: string[] = ["<root>"];
  const classIndex = new Map<string, number>([["<root>", 0]]);
  const ids = new Map<number, number>();
  // Node 0 is the root; each node is [id, size, classNameIndex, flags, labelIndex, cell, wrapped].
  const nodes: (number | string)[] = [0, 0, 0, 0, 0, "0x0", "0x0"];
  let next = 1;
  for (const object of objects) {
    const name = typeName(object);
    let index = classIndex.get(name);
    if (index === undefined) {
      index = classNames.length;
      classNames.push(name);
      classIndex.set(name, index);
    }
    const address = Number(builtins.id(object));
    ids.set(address, next);
    nodes.push(next, Number(sys.getsizeof(object)), index, 0, 0, `0x${address.toString(16)}`, "0x0");
    next++;
  }
  // Each edge is [fromId, toId, edgeTypeIndex, edgeNameIndex]; all are "Internal".
  const edges: number[] = [];
  const roots: number[] = [];
  for (const root of getProtectedObjects()) {
    const id = ids.get(Number(builtins.id(root)));
    if (id !== undefined) {
      edges.push(0, id, 0, 0);
      roots.push(id, 0, 0);
    }
  }
  for (const object of objects) {
    const from = ids.get(Number(builtins.id(object))) as number;
    for (const referent of gc.get_referents(object)) {
      const to = ids.get(Number(builtins.id(referent)));
      if (to !== undefined) edges.push(from, to, 0, 0);
    }
  }
  return {
    version: 3,
    type: "GCDebugging",
    nodes,
    nodeClassNames: classNames,
    edges,
    edgeTypes: ["Internal", "Property", "Index", "Variable"],
    edgeNames: [""],
    roots,
    labels: [""],
  };
}

// ---------------------------------------------------------------------------------------
// Tiers.
// ---------------------------------------------------------------------------------------

export function numberOfDFGCompiles(fn: unknown): number {
  return natives.tracesInstalled(fn);
}

export function reoptimizationRetryCount(fn: unknown): number {
  return natives.traceAborts(fn);
}

export function totalCompileTime(fn: unknown): number {
  return natives.compileTime(fn);
}

export function noFTL(fn: unknown): undefined {
  natives.addJitPolicy(fn, NO_TRACE);
  return undefined;
}

export function noInline(fn: unknown): undefined {
  natives.addJitPolicy(fn, NO_INLINE);
  return undefined;
}

export function noOSRExitFuzzing(fn: unknown): undefined {
  natives.addJitPolicy(fn, NO_DEOPT_STRESS);
  return undefined;
}

export function optimizeNextInvocation(fn: unknown): undefined {
  natives.tripNextEntry(fn);
  return undefined;
}

export function isRope(value: unknown): boolean {
  return natives.isConcatenation(value);
}

// ---------------------------------------------------------------------------------------
// Serialization, time zone, microtasks, randomness, origins.
// ---------------------------------------------------------------------------------------

export function serialize(value: unknown, options?: { binaryType?: string }): SharedArrayBuffer | Buffer {
  const bytes = serializeValue(value);
  const shared = new SharedArrayBuffer(bytes.length);
  new Uint8Array(shared).set(bytes);
  if (options?.binaryType === "nodebuffer") return Buffer.from(shared as Dynamic);
  return shared;
}

export function deserialize(value: unknown): unknown {
  return deserializeBytes(value);
}

let zoneinfo: Dynamic;

export function setTimeZone(timeZone: unknown): string {
  if (typeof timeZone !== "string") throw new TypeError("setTimeZone requires a timezone string");
  if (zoneinfo === undefined) zoneinfo = builtins.__import__("zoneinfo");
  try {
    zoneinfo.ZoneInfo(timeZone);
  } catch {
    throw new TypeError(`Invalid timezone: "${timeZone}"`);
  }
  builtins.__import__("os").environ.__setitem__("TZ", timeZone);
  time.tzset();
  return timeZone;
}

export function drainMicrotasks(): undefined {
  loop.runMicrotasks();
  return undefined;
}

export function getRandomSeed(): number {
  return natives.getRandomSeed();
}

export function setRandomSeed(seed: unknown): undefined {
  natives.setRandomSeed(Number(seed) >>> 0);
  return undefined;
}

export function callerSourceOrigin(): string | undefined {
  // Line 0 is the message, 1 this function, 2 its caller, 3 the caller's caller.
  const lines = String(new Error().stack).split("\n");
  const frame = lines[2];
  if (frame === undefined) return undefined;
  const match = /\(?([^()\s]+):\d+:\d+\)?\s*$/.exec(frame);
  if (match === null) return undefined;
  const path = match[1];
  return path.startsWith("/") ? pathToFileURL(path).href : path;
}

export function codeCoverageForFile(file: unknown): never {
  String(file);
  throw new Error("No source for file");
}

export function startRemoteDebugger(host?: unknown, port?: unknown): never {
  if (host !== undefined && typeof host !== "string") throw new TypeError("host must be a string");
  if (typeof port === "number") {
    const value = port >>> 0;
    if (!(value > 0 && value < 65536)) throw new RangeError("port must be between 0 and 65535");
  } else if (port !== undefined) {
    throw new TypeError("port must be a number between 0 and 65535");
  }
  throw new TypeError("Remote inspector is not enabled in this build of x2");
}

// ---------------------------------------------------------------------------------------
// Sampling profiler.
// ---------------------------------------------------------------------------------------

/** The sampling thread, in Python: it reads the sampled thread's frames, innermost first. */
const SAMPLER_SOURCE = `
import sys, threading, time

class Sampler:
    def __init__(self, interval, ident):
        self.interval = interval
        self.ident = ident
        self.samples = []
        self.running = True
        self.thread = threading.Thread(target=self.run, name="bun:jsc sampler", daemon=True)
        self.thread.start()

    def run(self):
        while self.running:
            time.sleep(self.interval)
            frame = sys._current_frames().get(self.ident)
            stack = []
            while frame is not None:
                code = frame.f_code
                stack.append((code.co_name, code.co_filename, frame.f_lineno, frame.f_lasti, code.co_firstlineno))
                frame = frame.f_back
            if stack:
                self.samples.append((time.monotonic(), stack))

    def stop(self):
        self.running = False
        self.thread.join()
`;

let samplerClass: Dynamic;

interface Sampling {
  sampler: Dynamic;
  interval: number;
  switchInterval: number;
}

function startSampling(intervalMicros: number): Sampling {
  if (samplerClass === undefined) {
    const namespace: Dynamic = { __builtins__: builtins };
    builtins.exec(SAMPLER_SOURCE, namespace);
    samplerClass = namespace.Sampler;
  }
  const interval = intervalMicros / 1e6;
  const switchInterval = Number(sys.getswitchinterval());
  sys.setswitchinterval(Math.min(switchInterval, interval));
  const threading = builtins.__import__("threading");
  return { sampler: samplerClass(interval, threading.get_ident()), interval, switchInterval };
}

function stopSampling(sampling: Sampling): void {
  sampling.sampler.stop();
  sys.setswitchinterval(sampling.switchInterval);
}

interface StackFrame {
  sourceID: number;
  name: string;
  location: string;
  sourceURL: string;
  line: number;
  column: number;
  category: string;
  flags: number;
}

interface StackTraces {
  interval: number;
  traces: { timestamp: number; frames: StackFrame[] }[];
  sources: { sourceID: number; url: string }[];
}

function stackTraces(sampling: Sampling): StackTraces {
  const sources: { sourceID: number; url: string }[] = [];
  const sourceIDs = new Map<string, number>();
  const traces: { timestamp: number; frames: StackFrame[] }[] = [];
  for (const sample of builtins.list(sampling.sampler.samples)) {
    const frames: StackFrame[] = [];
    for (const entry of sample[1]) {
      const url = String(entry[1]);
      let sourceID = sourceIDs.get(url);
      if (sourceID === undefined) {
        sourceID = sources.length + 1;
        sourceIDs.set(url, sourceID);
        sources.push({ sourceID, url });
      }
      frames.push({
        sourceID,
        name: String(entry[0]),
        location: `#${Number(entry[4])}:x2:bc#${Number(entry[3])}`,
        sourceURL: url,
        line: Number(entry[2]),
        column: 4294967295,
        category: "x2",
        flags: 0,
      });
    }
    traces.push({ timestamp: Number(sample[0]), frames });
  }
  return { interval: sampling.interval, traces, sources };
}

function topCounts(keys: string[]): string {
  const counts = new Map<string, number>();
  for (const key of keys) counts.set(key, (counts.get(key) ?? 0) + 1);
  return [...counts]
    .sort((a, b) => b[1] - a[1])
    .map(([key, count]) => `${String(count).padStart(6)}    '${key}'\n`)
    .join("");
}

function reports(sampling: Sampling, traces: StackTraces): { functions: string; bytecodes: string } {
  const header = `\n\nSampling rate: ${(sampling.interval * 1e6).toFixed(6)} microseconds. Total samples: ${traces.traces.length}\n`;
  const top = traces.traces.map((trace) => trace.frames[0]);
  return {
    functions: `${header}Top functions as <numSamples  'functionName#hash:sourceID'>\n${topCounts(
      top.map((frame) => `${frame.name}#${frame.location.split(":")[0].slice(1)}:${frame.sourceID}`),
    )}`,
    bytecodes: `${header}\nHottest bytecodes as <numSamples   'functionName#hash:JITType:bytecodeIndex'>\n${topCounts(
      top.map((frame) => `${frame.name}${frame.location}`),
    )}`,
  };
}

function profileResult(sampling: Sampling): { functions: string; bytecodes: string; stackTraces: StackTraces } {
  const traces = stackTraces(sampling);
  return { ...reports(sampling, traces), stackTraces: traces };
}

// Runs a JS callback: no typed entry.
export function profile(
  callback: unknown,
  sampleInterval?: unknown,
  ...args: unknown[]
): { functions: string; bytecodes: string; stackTraces: StackTraces } | Promise<unknown> {
  if (typeof callback !== "function") throw new TypeError("First argument must be a function.");
  const interval = typeof sampleInterval === "number" ? sampleInterval >>> 0 || 1 : 1000;
  const sampling = startSampling(interval);
  let result: unknown;
  try {
    result = (callback as (...rest: unknown[]) => unknown)(...args);
  } catch (error) {
    stopSampling(sampling);
    throw error;
  }
  if (result !== null && typeof result === "object" && typeof (result as Dynamic).then === "function") {
    return Promise.resolve(result).then(
      () => {
        stopSampling(sampling);
        return profileResult(sampling);
      },
      (error) => {
        stopSampling(sampling);
        throw error;
      },
    );
  }
  stopSampling(sampling);
  return profileResult(sampling);
}

let processSampling: Sampling | undefined;

export function startSamplingProfiler(directory?: unknown, sampleInterval?: unknown): undefined {
  let reportDirectory: string | undefined;
  if (typeof directory === "string" && directory.length > 0) {
    if (directory.includes("\0")) throw new TypeError("directory must not contain null bytes");
    try {
      builtins.__import__("os").makedirs(directory, 0o777, true);
    } catch {
      throw new TypeError("directory couldn't be created");
    }
    reportDirectory = directory;
  }
  const interval = typeof sampleInterval === "number" ? sampleInterval >>> 0 || 1 : 1000;
  if (processSampling !== undefined) stopSampling(processSampling);
  const sampling = startSampling(interval);
  processSampling = sampling;
  if (reportDirectory !== undefined) {
    const target = reportDirectory;
    process.once("exit", () => {
      stopSampling(sampling);
      const { functions, bytecodes } = reports(sampling, stackTraces(sampling));
      const file = builtins.open(`${target}/JSCSamplingProfile-${posix.getpid()}.txt`, "w");
      try {
        file.write(functions + bytecodes);
      } finally {
        file.close();
      }
    });
  }
  return undefined;
}

export function samplingProfilerStackTraces(): StackTraces {
  if (processSampling === undefined) throw new Error("Sampling profiler was never started");
  return stackTraces(processSampling);
}

export {
  jscDescribe as describe,
  jscDescribeArray as describeArray,
  setTimeZone as setTimezone,
};

export default {
  bytecodeOrderStats,
  callerSourceOrigin,
  codeCoverageForFile,
  describe: jscDescribe,
  describeArray: jscDescribeArray,
  deserialize,
  drainMicrotasks,
  edenGC,
  estimateShallowMemoryUsageOf,
  fullGC,
  gcAndSweep,
  generateHeapSnapshotForDebugging,
  getProtectedObjects,
  getRandomSeed,
  heapSize,
  heapStats,
  isRope,
  jscDescribe,
  jscDescribeArray,
  memoryUsage,
  noFTL,
  noInline,
  noOSRExitFuzzing,
  numberOfDFGCompiles,
  optimizeNextInvocation,
  percentAvailableMemoryInUse,
  profile,
  releaseWeakRefs,
  reoptimizationRetryCount,
  samplingProfilerStackTraces,
  serialize,
  setRandomSeed,
  setTimeZone,
  setTimezone: setTimeZone,
  startRemoteDebugger,
  startSamplingProfiler,
  totalCompileTime,
};
