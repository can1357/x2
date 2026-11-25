// x2:jit — trace and baseline introspection, backed by internal:jit. Only enabled() and
// tiers() work without an installed engine. PCs are bytecode word offsets.

import * as natives from "internal:jit";

/** The execution tier used by a function. */
export type Tier = "interp" | "baseline" | "trace";

/** How a trace was entered while recording. */
export type TraceKind = "loop" | "entry" | "stitch" | "side";

/** Where a trace ends. */
export type TraceLink = "loop" | "stop" | "return" | "call" | "stitch" | "root";

/** Engine event counts, live trace count, and machine-code usage in bytes. */
export type Stats = Record<
  "loopTrips" | "entryTrips" | "starts" | "aborts" | "blacklisted" | "installed" | "entries" |
  "declined" | "exits" | "stepExits" | "hotExits" | "retired" | "sideStarts" | "flushes" |
  "invalidated" | "linksMoved" | "linksCut" | "mcodeUsed" | "mcodeLimit" | "traces",
  number
>;

/** The current recorder and optimizer settings; `maxmcode` is in MiB. */
export type Options = {
  hotloop: number;
  hotexit: number;
  maxmcode: number;
  stress: boolean;
  seed: number;
  dump: string;
  retain: string;
} & Record<
  "noside" | "noentry" | "nofast" | "noframeside" | "nosunkside" | "nonest" | "noinline" | "nosink" |
  "nopair" | "noelide" | "nostitch" | "nodirect" | "noreclink" | "nodeps" | "fold" | "cse" | "abc" |
  "fwd" | "dse",
  boolean
> & Record<"tracemax" | "sidemax" | "skiptrace" | "fastmax" | "callgmax" | "shortNanos" | "irPicos" | "stressSeed", number | null>;

/** An instruction decoded for the host ISA. Targets are absolute addresses or trace labels. */
export type Instruction<T extends number | string> = [offset: number, length: number, text: string, target: T | null];

/** An instruction still interpreted by the baseline tier. */
export type GenericStep = [pc: number, opcode: string];

/** Baseline machine code and runtime metadata for one code object. */
export interface Baseline {
  address: number;
  bytes: Uint8Array;
  map: number[];
  hot: number;
  pool: number;
  generic: GenericStep[];
  misses: number;
  recompiles: number;
  reentry: number[];
}

/** One diagnostic from the engine's event queue. */
export type Event = { kind: "dropped"; count: number } | ({ text: string } & (
  | { kind: "start"; code: object; pc: number; traceKind: TraceKind; parent: [number, number] | null }
  | { kind: "abort"; code: object; pc: number; reason: string; penalty: number; blacklisted: boolean }
  | { kind: "install"; trace: number; traceKind: TraceKind; code: object; pc: number; exits: number; bytes: number; link: TraceLink | null }
  | { kind: "exit"; trace: number; exit: number; count: number; sideStarted: boolean }
  | { kind: "retire"; trace: number; reason: string; permanent: boolean }
  | { kind: "flush"; reason: string; traces: number }
  | { kind: "baseline"; code: object; words: number; bytes: number; cost: number; saving: number; generic: GenericStep[] }
  | { kind: "note" }
));

/** A completed capture, or the reason the recording itself aborted. */
export type Capture = { abort: string } | {
  ir: string;
  plain: string;
  link: TraceLink;
  loopError: string | null;
  maxTop: number;
  maxFrames: number;
};

/** A handle to one trace; its methods look up the current trace and throw once it is gone. */
export interface Trace {
  readonly id: number;
  readonly kind: TraceKind;
  readonly code: object;
  readonly anchor: number;
  readonly parent: [trace: number, exit: number] | null;
  readonly title: string;
  readonly retired: boolean;

  /** Counters, machine-code addresses, and frame layout for the trace. */
  info(): {
    entries: number;
    fastEntries: number;
    runs: number;
    timed: [number, number];
    bytes: number;
    address: number;
    entry: number;
    link: TraceLink;
    floor: [number, number];
    maxTop: number;
    maxFrames: number;
    root: number;
    selfLink: boolean;
    recursive: boolean;
    intSlots: number[];
    carriedSlots: [slot: number, loaded: string, exit: number][];
  };
  /** One record per exit, in exit number order. */
  exits(): {
    exit: number;
    pc: number;
    kind: "guard" | "link_poll" | "sync" | "raise";
    count: number;
    side: number;
    aborts: number;
    depth: number;
    sunk: number;
    stores: number;
    fast: boolean;
  }[];
  /** Retained IR; pass `true` for the version before loop optimization. */
  ir(plain?: boolean | null): string;
  /** The machine-code body, stubs and data. */
  mcode(): Uint8Array;
  /** Offsets of the machine-code regions, and the exit-stub stride. */
  layout(): { start: number; entry: number; loop: number | null; stubs: number; data: number | null; stride: number };
  /** The retained listing annotations, as [offset, kind, text] tuples. */
  listing(): [offset: number, kind: "region" | "source" | "bytecode" | "ir", text: string][];
  /** Decoded machine code, using the listing's labels for branch targets. */
  disasm(): Instruction<string>[];
  /** Render the retained `--jit-dump=asm` listing. */
  render(): string;
  /** Retire this trace and cut its links. */
  flush(): undefined;
  /** Replace a root trace with edited IR. Experimental: malformed IR can miscompile or crash. */
  reinstall(text: string): Trace;
}

/** The sealed native class of handles returned by the trace queries. */
export const Trace: (abstract new (...args: never[]) => Trace) & { readonly prototype: Trace } = natives.Trace;

/** Whether an engine is installed. */
export const enabled: () => boolean = natives.enabled;

/** Whether the tracing and baseline tiers are installed. */
export const tiers: () => { jit: boolean; baseline: boolean } = natives.tiers;

/** Read engine counters and machine-code usage. */
export const stats: () => Stats = natives.stats;

/** Read the current recorder and optimizer settings. */
export const options: () => Options = natives.options;

/** List the available trace handles, including retained retired generations. */
export const traces: () => Trace[] = natives.traces;

/** Look up a trace by ID; throws when it is no longer available. */
export const trace: (id: number) => Trace = natives.trace;

/** List the traces rooted in this function or code object. */
export const tracesOf: (fnOrCode: unknown) => Trace[] = natives.tracesOf;

/** Return the live trace anchored at this word offset, or `null`. */
export const traceAt: (fnOrCode: unknown, pc: number) => Trace | null = natives.traceAt;

/** Inspect baseline code and metadata, or return `null` for uncompiled code. */
export const baseline: (fnOrCode: unknown) => Baseline | null = natives.baseline;

/** Report which tier will run the next call. */
export const tier: (fnOrCode: unknown) => Tier = natives.tier;

/** Report the caller's current tier, including the trace ID for a traced frame. */
export const tierHere: () => "interp" | "baseline" | `trace ${number}` = natives.tierHere;

/** Disassemble bytes for the host ISA, starting at `address` (default 0). */
export const disasm: (data: Uint8Array, address?: number | null) => Instruction<number>[] = natives.disasm;

/** Drain the diagnostic queue in order and enable capture of future events. */
export const events: () => Event[] = natives.events;

/** Allow this function or code object to record traces. */
export const on: (fnOrCode: unknown) => undefined = natives.on;

/** Disable tracing and retire traces anchored in this function or code object. */
export const off: (fnOrCode: unknown) => undefined = natives.off;

/** Set or clear the no-inlining policy (default: set). */
export const noInline: (fnOrCode: unknown, flag?: boolean | null) => undefined = natives.noInline;

/** Trip the hot counter on the function's next entry. */
export const trip: (fnOrCode: unknown) => undefined = natives.trip;

/** Trip the hot counter on the next back edge to this loop header. */
export const tripLoop: (fnOrCode: unknown, pc: number) => undefined = natives.tripLoop;

/** Retire traces anchored in the given code and its dependent traces; omit it to flush all. */
export const flush: (fnOrCode?: unknown) => undefined = natives.flush;

/** Compile this code in the baseline tier now, without waiting for a hot counter. */
export const compileBaseline: (fnOrCode: unknown) => undefined = natives.compileBaseline;

/** Discard this code's baseline record and entry slot. */
export const dropBaseline: (fnOrCode: unknown) => undefined = natives.dropBaseline;

/** Apply recorder and optimizer switches atomically and report the new settings. */
export const opt: (...switches: string[]) => Options = natives.opt;

/** Set comma-separated `--jit-dump` kinds; pass an empty string to turn printing off. */
export const dump: (kinds: string) => undefined = natives.dump;

/** Set the artifacts (`ir`, `asm`) to retain for newly installed traces. */
export const retain: (kinds: string) => undefined = natives.retain;

/** Deliver matching events to a callback at VM polls, not from inside the engine. */
export const attach: (callback: (event: Event) => unknown, kinds?: string | null) => undefined = natives.attach;

/** Stop delivering events to this callback. */
export const detach: (callback: (event: Event) => unknown) => undefined = natives.detach;

/** Capture the next recording at a loop header or function entry; optionally install it too. */
export const capture: (fnOrCode: unknown, pc?: number | null, install?: boolean | null) => undefined = natives.capture;

/** Read and clear the latest capture, or return `null` when no result is ready. */
export const captured: () => Capture | null = natives.captured;

/** Replace a root trace with edited IR. Experimental: malformed IR can miscompile or crash. */
export const installIr: (trace: Trace, text: string) => Trace = natives.installIr;
