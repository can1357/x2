// internal:bun/test/run — the execution phase of `bun test` (Bun's Order.rs, Execution.rs and
// the stepping of bun_test.rs) and the per-test report lines (test_command.rs
// `handle_test_completed`). A file's tests become concurrent groups of sequences
// (beforeEach hooks, the test, afterEach hooks); hooks of a describe become one-entry
// groups around its tests. Callbacks complete synchronously, through their promise or their
// `done` callback; the runner advances on the next task, enforces timeouts with the real
// clock, and attributes uncaught errors to the running test.

import { promiseState } from "internal:bun-test-native";
import * as loop from "internal:loop";
import { formatError } from "internal:bun/print-error";
import {
    type DescribeScope,
    Entry,
    type EntryCfg,
    type FileRun,
    type HookTag,
    MODE_FAILING,
    MODE_FILTERED_OUT,
    MODE_SKIP,
    MODE_TODO,
    ONLY_CONTAINS,
    ONLY_NO,
    nextDescribe,
    runner,
    takeQueued,
} from "internal:bun/test/collect";
import { formatThrown, prettyFmt } from "internal:bun/test/format";
import { type RunningTest, state } from "internal:bun/test/state";
import { real } from "internal:bun/test/timers";
import { Prng, shuffleWithIndex, wyhash } from "internal:bun/test/random";
import { basename } from "node:path";
import { resetCounts as resetSnapshotCounts } from "internal:bun/test/snapshot";

/** A JS value whose shape is only known at run time; x2 resolves every property access dynamically. */
// biome-ignore lint/suspicious/noExplicitAny: dynamic object-model boundary
type Dynamic = any;

/** Bun's `Execution::Result`. */
export type Result =
    | "pending"
    | "pass"
    | "skip"
    | "skipped_because_label"
    | "todo"
    | "fail"
    | "fail_timeout"
    | "fail_timeout_done"
    | "fail_hook_timeout"
    | "fail_hook_timeout_done"
    | "fail_failing_passed"
    | "fail_todo_passed"
    | "fail_has_assertions"
    | "fail_assertion_count";

type Basic = "pending" | "pass" | "fail" | "skip" | "todo";

function basicResult(result: Result): Basic {
    switch (result) {
        case "pending":
        case "pass":
        case "todo":
            return result;
        case "skip":
        case "skipped_because_label":
            return "skip";
        default:
            return "fail";
    }
}

function isFail(result: Result): boolean {
    return basicResult(result) === "fail";
}

/** One entry of a sequence: a test or a hook copy with its own deadline (Bun's cloned
 * `ExecutionEntry` with `next`/`failure_skip_past`). */
class Node {
    next: Node | undefined;
    /** On failure, continue after this node; `undefined` ends the sequence. */
    skipPast: Node | undefined;
    /** `performance.now()` deadline; 0 when unlimited or not started. */
    deadline = 0;

    constructor(
        readonly entry: Entry,
        readonly added: Entry["added"],
    ) {}
}

class Sequence {
    active: Node | undefined;
    result: Result = "pending";
    executing = false;
    startedAt = 0;
    maybeSkip = false;
    info: RunningTest;

    constructor(
        readonly first: Node | undefined,
        readonly test: Node | undefined,
        public retryLeft: number,
        public repeatLeft: number,
        readonly file: string,
    ) {
        this.active = first;
        this.info = newInfo(test?.entry ?? first?.entry, file);
    }
}

function scopeNames(entry: Entry | DescribeScope | undefined): string[] {
    const names: string[] = [];
    for (let scope = entry; scope !== undefined; scope = scope.parent) {
        if (scope.name !== undefined) names.push(scope.name);
    }
    return names.reverse();
}

function newInfo(entry: Entry | undefined, file: string): RunningTest {
    return { path: scopeNames(entry), file, expectCalls: 0, assertions: undefined, hasAssertions: false };
}

class Group {
    nextSequence = 0;
    executing = false;
    remaining: number;

    constructor(
        readonly start: number,
        public end: number,
        public failureSkipTo: number,
    ) {
        this.remaining = end - start;
    }
}

/** What a callback's completion refers to (Bun's `RefDataValue`). */
type Data =
    | { readonly kind: "start" }
    | { readonly kind: "collection"; readonly scope: DescribeScope }
    | {
          readonly kind: "execution";
          readonly group: number;
          readonly sequence: number;
          readonly node: Node | undefined;
          readonly repeat: number;
      }
    | { readonly kind: "done" };

const START: Data = { kind: "start" };

type StepResult = { complete: true } | { complete: false; deadline: number };

/** `Order`: turns the collected tree into groups and sequences. */
class Order {
    readonly groups: Group[] = [];
    readonly sequences: Sequence[] = [];
    previousConcurrent = false;

    constructor(
        readonly alwaysUseHooks: boolean,
        readonly file: string,
        /** `--randomize`: shuffles each describe scope's entries in place. */
        readonly prng: Prng | undefined,
    ) {}

    allOrder(entries: readonly Entry[]): [number, number] {
        const start = this.groups.length;
        for (const entry of entries) {
            const node = new Node(entry, entry.added);
            const index = this.sequences.length;
            this.sequences.push(new Sequence(node, undefined, 0, 0, this.file));
            this.groups.push(new Group(index, index + 1, this.groups.length + 1));
            this.previousConcurrent = false;
        }
        return [start, this.groups.length];
    }

    setFailureSkipTo([start, end]: [number, number]): void {
        if (start === 0 && end === 0) return;
        const skipTo = this.groups.length;
        for (let i = start; i < end; i++) this.groups[i].failureSkipTo = skipTo;
    }

    describe(scope: DescribeScope): void {
        if (scope.failed) return;
        const useHooks = this.alwaysUseHooks || scope.hasCallback;
        const beforeAll: [number, number] = useHooks ? this.allOrder(scope.beforeAll) : [0, 0];
        if (this.prng !== undefined) shuffleWithIndex(this.prng, scope.entries);
        for (const child of scope.entries) {
            if (scope.only === ONLY_CONTAINS && child.only === ONLY_NO) continue;
            if (child instanceof Entry) this.test(child);
            else this.describe(child);
        }
        this.setFailureSkipTo(beforeAll);
        const afterAll: [number, number] = useHooks ? this.allOrder(scope.afterAll) : [0, 0];
        this.setFailureSkipTo(afterAll);
    }

    test(entry: Entry): void {
        const nodes: Node[] = [];
        if (entry.hasCallback) {
            const before: Node[] = [];
            for (let scope = entry.parent; scope !== undefined; scope = scope.parent) {
                for (let i = scope.beforeEach.length - 1; i >= 0; i--) {
                    before.push(new Node(scope.beforeEach[i], scope.beforeEach[i].added));
                }
            }
            nodes.push(...before.reverse());
        }
        const testNode = new Node(entry, entry.added);
        nodes.push(testNode);
        if (entry.hasCallback) {
            for (let scope = entry.parent; scope !== undefined; scope = scope.parent) {
                for (const hook of scope.afterEach) nodes.push(new Node(hook, hook.added));
            }
        }
        let skipPast: Node | undefined = testNode;
        for (let i = 0; i < nodes.length; i++) {
            nodes[i].next = nodes[i + 1];
            nodes[i].skipPast = skipPast;
            if (nodes[i] === skipPast) skipPast = undefined;
        }
        const index = this.sequences.length;
        this.sequences.push(new Sequence(nodes[0], testNode, entry.retry, entry.repeats, this.file));
        const concurrent = entry.concurrent;
        const previous = this.previousConcurrent;
        this.previousConcurrent = concurrent;
        if (concurrent && previous && this.groups.length > 0) {
            const last = this.groups[this.groups.length - 1];
            if (last.end === index) {
                last.end = index + 1;
                last.remaining = last.end - last.start;
                return;
            }
        }
        this.groups.push(new Group(index, index + 1, this.groups.length + 1));
    }
}

/** Process-wide totals the summary prints (Bun's `Summary`). */
export const summary = {
    pass: 0,
    skip: 0,
    todo: 0,
    fail: 0,
    expectations: 0,
    files: 0,
    skippedBecauseLabel: 0,
    unhandledErrors: 0,
};

/** Reporter options and buffers (Bun's `CommandLineReporter`). */
export const reporter = {
    dots: false,
    onlyFailures: false,
    lastPrintedDot: false,
    bail: 0,
    /** Called when `--bail` is reached; never returns. */
    onBail: undefined as (() => never) | undefined,
    /** `--reporter=junit` collector, if any. */
    onTestCase: undefined as ((report: TestCaseReport) => void) | undefined,
    failures: "",
    skips: "",
    todos: "",
    /** The file header, printed lazily with `--dots`/`--only-failures`. */
    pendingHeader: undefined as string | undefined,
    /** Root of x2's library sources when they load from disk; their frames stay hidden. */
    hiddenRoot: undefined as string | undefined,
};

/** What the JUnit reporter records for one finished test. */
export interface TestCaseReport {
    readonly file: string;
    /** Enclosing named describe scopes, outermost first, with their lines (0 unless JUnit). */
    readonly scopes: readonly { readonly name: string; readonly line: number }[];
    readonly name: string;
    readonly line: number;
    readonly status: Result;
    readonly assertions: number;
    readonly elapsedNs: number;
    /** The values the test threw, in order. */
    readonly failure: readonly Dynamic[];
}

/** Writes to stderr. */
export function writeErr(text: string): void {
    if (text.length > 0) process.stderr.write(text);
}

/** Bun's `on_before_print`: finishes a line of dots and prints a deferred file header. */
export function beforePrint(): void {
    if (reporter.dots && reporter.lastPrintedDot) {
        writeErr(prettyFmt("<r>\n", state.colors));
        reporter.lastPrintedDot = false;
    }
    if (reporter.pendingHeader !== undefined) {
        const header = reporter.pendingHeader;
        reporter.pendingHeader = undefined;
        writeErr(header);
    }
}

/** Bun's `ElapsedFormatter`. */
function elapsedText(ns: number, colors: boolean): string {
    const ms = (ns / 1e6).toFixed(2);
    if (ns <= 10e6) return prettyFmt(`<r><d>[${ms}ms<r><d>]<r>`, colors);
    if (ns >= 8000e6) return prettyFmt(`<r><d>[<r><yellow>${ms}ms<r><d>]<r>`, colors);
    return prettyFmt(`<r><d>[<b>${ms}ms<r><d>]<r>`, colors);
}

function statusText(result: Result, colors: boolean): string {
    const basic = basicResult(result);
    if (colors) {
        return prettyFmt(
            {
                pending: "<r><d>…<r>",
                pass: "<r><green>✓<r>",
                fail: "<r><red>✗<r>",
                skip: "<r><yellow>»<d>",
                todo: "<r><magenta>✎<r>",
            }[basic],
            true,
        );
    }
    return prettyFmt(
        {
            pending: "<r><d>(pending)<r>",
            pass: "<r><green>(pass)<r>",
            fail: "<r><red>(fail)<r>",
            skip: "<r><yellow>(skip)<d>",
            todo: "<r><magenta>(todo)<r>",
        }[basic],
        false,
    );
}

function plural(count: number): string {
    return count === 1 ? "" : "s";
}

/** `print_test_line`. */
function testLine(result: Result, sequence: Sequence, entry: Entry, elapsedNs: number, dim: boolean): string {
    const colors = state.colors;
    const attempts = entry.retry - sequence.retryLeft + 1;
    const repeats = entry.repeats - sequence.repeatLeft + 1;
    let out = "";
    if (result === "fail_assertion_count") {
        const expected = sequence.info.assertions ?? 0;
        const actual = sequence.info.expectCalls;
        writeErr(
            prettyFmt(
                `<red>AssertionError<r><d>:<r> expected <green>${expected} assertion${plural(expected)}<r>, but test ended with <red>${actual} assertion${plural(actual)}<r>\n`,
                colors,
            ),
        );
    } else if (result === "fail_has_assertions") {
        writeErr(
            prettyFmt(
                "<r><red>AssertionError<r><d>:<r> received <red>0 assertions<r>, but expected <green>at least one assertion<r> to be called\n",
                colors,
            ),
        );
    }
    if (
        state.githubWorkspace !== undefined &&
        (result === "fail_timeout" ||
            result === "fail_hook_timeout" ||
            result === "fail_timeout_done" ||
            result === "fail_hook_timeout_done")
    ) {
        const label = (entry.name ?? "(unnamed)").replace(/\x1b\[[^m]{0,3}m?|[%\r\n:,]/g, c =>
            c.startsWith("\x1b") ? "" : ({ "%": "%25", "\r": "%0D", "\n": "%0A", ":": "%3A", ",": "%2C" })[c] as string,
        );
        writeErr(`::error title=error: Test "${label}" timed out after ${entry.timeout}ms::\n`);
    }
    for (let scope = entry.parent, names: string[] = []; ; scope = scope.parent) {
        if (scope === undefined) {
            for (const name of names.reverse()) {
                out += colors ? ` ${prettyFmt(dim ? "<r><d>" : "<r>", true)}${name}${prettyFmt("<d>", true)} >` : ` ${name} >`;
            }
            break;
        }
        if (scope.name !== undefined && scope.name !== "") names.push(scope.name);
    }
    const label = entry.name ?? "(unnamed)";
    out += colors ? `${prettyFmt(dim ? "<r><d> " : "<r><b> ", true)}${label}${prettyFmt("<r>", true)}` : ` ${label}`;
    if (attempts > 1) out += prettyFmt(` <d>(attempt ${attempts})<r>`, colors);
    if (repeats > 1) out += prettyFmt(` <d>(run ${repeats})<r>`, colors);
    if (elapsedNs > 10_000) out += ` ${elapsedText(elapsedNs, colors)}`;
    out += "\n";
    switch (result) {
        case "fail_failing_passed":
            out += prettyFmt(
                "  <d>^<r> <red>this test is marked as failing but it passed.<r> <d>Remove `.failing` if tested behavior now works<r>\n",
                colors,
            );
            break;
        case "fail_todo_passed":
            out += prettyFmt(
                "  <d>^<r> <red>this test is marked as todo but passes.<r> <d>Remove `.todo` if tested behavior now works<r>\n",
                colors,
            );
            break;
        case "fail_timeout":
            out += prettyFmt(`  <d>^<r> <red>this test timed out after ${entry.timeout}ms.<r>\n`, colors);
            break;
        case "fail_hook_timeout":
            out += prettyFmt("  <d>^<r> <red>a beforeEach/afterEach hook timed out for this test.<r>\n", colors);
            break;
        case "fail_timeout_done":
            out += prettyFmt(
                `  <d>^<r> <red>this test timed out after ${entry.timeout}ms, before its done callback was called.<r> <d>If a done callback was not intended, remove the last parameter from the test callback function<r>\n`,
                colors,
            );
            break;
        case "fail_hook_timeout_done":
            out += prettyFmt(
                "  <d>^<r> <red>a beforeEach/afterEach hook timed out before its done callback was called.<r> <d>If a done callback was not intended, remove the last parameter from the hook callback function<r>\n",
                colors,
            );
            break;
        default:
            break;
    }
    return out;
}

/** `handle_test_completed`: prints the test's line and counts it. */
function testCompleted(sequence: Sequence, entry: Entry, elapsedNs: number, failure: readonly Dynamic[]): void {
    const result = sequence.result;
    const colors = state.colors;
    let line = "";
    if (result !== "skipped_because_label") {
        const basic = basicResult(result);
        const quiet = state.agent && basic !== "fail";
        if (reporter.dots && basic !== "fail") {
            line = prettyFmt(
                { pass: "<r><green>.<r>", skip: "<r><yellow>.<d>", todo: "<r><magenta>.<r>", pending: "<r><d>.<r>", fail: "" }[basic],
                colors,
            );
            reporter.lastPrintedDot = true;
        } else if (!(basic !== "fail" && reporter.onlyFailures) && !quiet) {
            beforePrint();
            const dim = basic === "todo" ? !runner.runTodo : basic === "skip" || basic === "pending";
            line = statusText(result, colors) + testLine(result, sequence, entry, elapsedNs, dim);
        } else if (quiet) {
            testLineSideEffects(result, sequence);
        }
    }
    writeErr(line);
    const scopes: { name: string; line: number }[] = [];
    for (let scope = entry.parent; scope !== undefined; scope = scope.parent) {
        if (scope.name !== undefined && scope.name !== "") scopes.push({ name: scope.name, line: scope.line });
    }
    reporter.onTestCase?.({
        file: sequence.file,
        scopes: scopes.reverse(),
        name: entry.name ?? "(unnamed)",
        line: entry.line,
        status: result,
        assertions: sequence.info.expectCalls,
        elapsedNs,
        failure,
    });
    if (!reporter.dots && !reporter.onlyFailures) {
        const basic = basicResult(result);
        if (basic === "skip") reporter.skips += line;
        else if (basic === "todo") reporter.todos += line;
        else if (basic === "fail") reporter.failures += line;
    }
    switch (basicResult(result)) {
        case "pass":
            summary.pass++;
            break;
        case "skip":
            if (result === "skip") summary.skip++;
            else summary.skippedBecauseLabel++;
            break;
        case "todo":
            summary.todo++;
            break;
        case "fail":
            summary.fail++;
            if (summary.fail === reporter.bail) reporter.onBail?.();
            break;
        default:
            break;
    }
    summary.expectations += sequence.info.expectCalls;
}

/** The assertion-count errors are printed even when the line itself is not (agent mode). */
function testLineSideEffects(result: Result, sequence: Sequence): void {
    if (result === "fail_assertion_count" || result === "fail_has_assertions") {
        testLine(result, sequence, (sequence.test ?? sequence.first)?.entry as Entry, 0, false);
    }
}

/** One file's execution (Bun's `BunTest` stepping plus `Execution`). */
export class FileExecution {
    groups: Group[] = [];
    sequences: Sequence[] = [];
    groupIndex = 0;
    readonly queue: Data[] = [];
    inRunLoop = false;
    timer: Dynamic = undefined;
    timerDeadline = 0;
    /** The values the running sequence threw, for the JUnit report. */
    thrown: Dynamic[] = [];
    private finished!: () => void;
    readonly done: Promise<void>;

    constructor(readonly file: FileRun) {
        const { promise, resolve } = Promise.withResolvers<void>();
        this.done = promise;
        this.finished = resolve;
        file.execution = {
            addRuntimeHook: (tag, callback, cfg) => this.addRuntimeHook(tag, callback, cfg),
        };
    }

    addResult(data: Data): void {
        this.queue.push(data);
    }

    /** `run_next_tick`: steps the runner on the next task, not inside the caller's stack. */
    runNextTick(data: Data): void {
        this.addResult(data);
        real.setImmediate(() => this.run());
    }

    /** `BunTest::run`. */
    run(): void {
        if (this.inRunLoop) return;
        this.inRunLoop = true;
        let minDeadline = 0;
        try {
            while (this.queue.length > 0) {
                const data = this.queue.shift() as Data;
                let step: StepResult;
                try {
                    step =
                        this.file.phase === "collection"
                            ? this.collectionStep(data)
                            : this.file.phase === "execution"
                              ? this.executionStep(data)
                              : { complete: true };
                } catch (error) {
                    this.onUncaught(error, false, data);
                    continue;
                }
                if (!step.complete) {
                    if (step.deadline !== 0 && (minDeadline === 0 || step.deadline < minDeadline)) minDeadline = step.deadline;
                    continue;
                }
                if (this.advance()) {
                    this.clearTimer();
                    this.finished();
                    return;
                }
                this.addResult(START);
            }
        } finally {
            this.inRunLoop = false;
        }
        this.updateTimer(minDeadline);
    }

    private clearTimer(): void {
        if (this.timer !== undefined) real.clearTimeout(this.timer);
        this.timer = undefined;
        this.timerDeadline = 0;
    }

    /** Arms the timeout timer when `deadline` is sooner than the armed one. */
    private updateTimer(deadline: number): void {
        if (deadline === 0) return;
        if (this.timerDeadline !== 0 && this.timerDeadline <= deadline) return;
        this.clearTimer();
        this.timerDeadline = deadline;
        this.timer = real.setTimeout(
            () => {
                this.timer = undefined;
                this.timerDeadline = 0;
                if (this.file.phase === "execution") this.addResult(START);
                this.run();
            },
            Math.max(0, deadline - real.performanceNow()),
        );
    }

    /** `advance`: collection → execution → done; true when the file is done. */
    private advance(): boolean {
        if (this.file.phase === "collection") {
            this.file.phase = "execution";
            // A per-file generator from the seed and the file's base name, so a file's order
            // depends only on them (Bun's `--randomize`).
            const seed = runner.randomizeSeed;
            const prng =
                seed === undefined
                    ? undefined
                    : new Prng(wyhash(new TextEncoder().encode(basename(this.file.path))) + BigInt(seed));
            const order = new Order(this.file.root.only === ONLY_NO && runner.filter === undefined, this.file.path, prng);
            const beforeAll: [number, number] = this.file.first ? order.allOrder(runner.hookScope.beforeAll) : [0, 0];
            order.describe(this.file.root);
            order.setFailureSkipTo(beforeAll);
            const afterAll: [number, number] = this.file.last ? order.allOrder(runner.hookScope.afterAll) : [0, 0];
            order.setFailureSkipTo(afterAll);
            this.groups = order.groups;
            this.sequences = order.sequences;
            return false;
        }
        this.file.phase = "done";
        state.test = undefined;
        return true;
    }

    // ---------------------------------------------------------------------------------
    // Collection.
    // ---------------------------------------------------------------------------------

    private collectionStep(data: Data): StepResult {
        if (data.kind === "collection") this.file.active = data.scope;
        takeQueued(this.file);
        const next = nextDescribe(this.file);
        if (next === undefined) return { complete: true };
        const result = this.runCallback(next.callback, false, { kind: "collection", scope: next.activeScope });
        if (result !== undefined) this.addResult(result);
        return { complete: false, deadline: 0 };
    }

    // ---------------------------------------------------------------------------------
    // Execution.
    // ---------------------------------------------------------------------------------

    private executionStep(data: Data): StepResult {
        if (data.kind === "start") return this.stepGroup();
        const current = this.validSequence(data);
        if (current === undefined) return { complete: false, deadline: 0 };
        const [sequence, group] = current;
        const sequenceIndex = (data as Extract<Data, { kind: "execution" }>).sequence;
        this.advanceSequence(sequence, group);
        const status = this.stepSequence(group, sequenceIndex);
        if (status !== 0) return { complete: false, deadline: status };
        while (group.nextSequence < group.end - group.start) {
            if (this.sequences[group.start + group.nextSequence].executing) {
                group.nextSequence++;
                continue;
            }
            const next = this.stepSequence(group, group.nextSequence);
            if (next === 0) {
                group.nextSequence++;
                continue;
            }
            return { complete: false, deadline: next };
        }
        if (group.remaining === 0) return this.stepGroup();
        return { complete: false, deadline: 0 };
    }

    /** `get_current_and_valid_execution_sequence`. */
    private validSequence(data: Data): [Sequence, Group] | undefined {
        if (data.kind !== "execution" || data.node === undefined) return undefined;
        if (data.group !== this.groupIndex || this.groupIndex >= this.groups.length) return undefined;
        const group = this.groups[data.group];
        const index = group.start + data.sequence;
        if (index >= group.end) return undefined;
        const sequence = this.sequences[index];
        if (sequence.repeatLeft !== data.repeat || sequence.active !== data.node) return undefined;
        return [sequence, group];
    }

    /** `get_current_state_data`. */
    currentData(): Data {
        if (this.file.phase === "collection") return { kind: "collection", scope: this.file.active };
        if (this.file.phase === "done") return { kind: "done" };
        const group = this.groups[this.groupIndex];
        if (group === undefined) return { kind: "done" };
        if (group.end - group.start !== 1) {
            return { kind: "execution", group: this.groupIndex, sequence: 0, node: undefined, repeat: 0 };
        }
        const sequence = this.sequences[group.start];
        return {
            kind: "execution",
            group: this.groupIndex,
            sequence: 0,
            node: sequence.active,
            repeat: sequence.repeatLeft,
        };
    }

    private stepGroup(): StepResult {
        for (;;) {
            const group = this.groups[this.groupIndex];
            if (group === undefined) return { complete: true };
            group.executing = true;
            const deadline = this.stepGroupOne(group);
            if (deadline !== 0) return { complete: false, deadline: deadline === Infinity ? 0 : deadline };
            group.executing = false;
            let allFailed = true;
            for (let i = group.start; i < group.end; i++) {
                if (!isFail(this.sequences[i].result)) {
                    allFailed = false;
                    break;
                }
            }
            this.groupIndex = allFailed ? group.failureSkipTo : this.groupIndex + 1;
        }
    }

    /** Starts up to `--max-concurrency` sequences of `group`; the soonest deadline (Infinity
     * for "waiting without a deadline"), or 0 when every sequence is done. */
    private stepGroupOne(group: Group): number {
        let deadline = 0;
        let active = 0;
        for (let i = 0; i < group.end - group.start; i++) {
            const status = this.stepSequence(group, i);
            if (status === 0) continue;
            deadline = deadline === 0 ? status : Math.min(deadline, status);
            active++;
            if (runner.maxConcurrency !== 0 && active >= runner.maxConcurrency) break;
        }
        return deadline;
    }

    /** `step_sequence`: 0 when the sequence is done, else its deadline (Infinity: none). */
    private stepSequence(group: Group, sequenceIndex: number): number {
        for (;;) {
            const sequence = this.sequences[group.start + sequenceIndex];
            if (sequence.executing) {
                const node = sequence.active as Node;
                if (this.evaluateTimeout(node, sequence, real.performanceNow())) {
                    this.advanceSequence(sequence, group);
                    continue;
                }
                return node.deadline === 0 ? Infinity : node.deadline;
            }
            const node = sequence.active;
            if (node === undefined) return 0;
            sequence.executing = true;
            if (node === sequence.first) this.sequenceStarted(sequence);
            node.deadline =
                node.entry.callback === undefined || node.entry.timeout === 0 ? 0 : real.performanceNow() + node.entry.timeout;
            const entry = node.entry;
            if (entry.callback !== undefined) {
                const data: Data = {
                    kind: "execution",
                    group: this.groupIndex,
                    sequence: sequenceIndex,
                    node,
                    repeat: sequence.repeatLeft,
                };
                const single = group.end - group.start === 1;
                state.test = single ? sequence.info : undefined;
                const result = this.runCallback(entry.callback, entry.hasDone, data);
                if (!single) state.test = undefined;
                if (result !== undefined) {
                    this.evaluateTimeout(node, sequence, real.performanceNow());
                    this.advanceSequence(sequence, group);
                    continue;
                }
                return node.deadline === 0 ? Infinity : node.deadline;
            }
            if (sequence.result === "pending") {
                if (entry.mode === MODE_SKIP) sequence.result = "skip";
                else if (entry.mode === MODE_TODO) sequence.result = "todo";
                else if (entry.mode === MODE_FILTERED_OUT) sequence.result = "skipped_because_label";
            }
            this.advanceSequence(sequence, group);
        }
    }

    private sequenceStarted(sequence: Sequence): void {
        if (sequence.test !== undefined && sequence.test.entry.callback === undefined) return;
        sequence.startedAt = real.performanceNow();
    }

    /** `evaluate_timeout`. */
    private evaluateTimeout(node: Node, sequence: Sequence, now: number): boolean {
        if (node.deadline === 0 || node.deadline >= now) return false;
        const isTest = sequence.test === node;
        sequence.result = isTest
            ? node.entry.hasDone
                ? "fail_timeout_done"
                : "fail_timeout"
            : node.entry.hasDone
              ? "fail_hook_timeout_done"
              : "fail_hook_timeout";
        sequence.maybeSkip = true;
        return true;
    }

    /** `advance_sequence`: moves past the active node; completes, retries or repeats. */
    private advanceSequence(sequence: Sequence, group: Group): void {
        const node = sequence.active;
        if (node === undefined) return;
        sequence.executing = false;
        if (sequence.maybeSkip) {
            sequence.maybeSkip = false;
            sequence.active = node.skipPast?.next;
        } else {
            sequence.active = node.next;
        }
        if (sequence.active !== undefined) return;
        const failed = isFail(sequence.result);
        if (failed && sequence.retryLeft > 0) {
            sequence.retryLeft--;
            this.thrown = [];
            this.resetSequence(sequence);
            return;
        }
        if (!failed && sequence.repeatLeft > 0) {
            sequence.repeatLeft--;
            this.thrown = [];
            this.resetSequence(sequence);
            return;
        }
        this.sequenceCompleted(sequence);
        group.remaining--;
        if (state.test === sequence.info) state.test = undefined;
    }

    private resetSequence(sequence: Sequence): void {
        for (let node = sequence.first; node !== undefined; node = node.next) {
            while (node.next !== undefined && node.next.added === "execution") node.next = node.next.next;
            node.deadline = 0;
        }
        sequence.active = sequence.first;
        sequence.result = "pending";
        sequence.executing = false;
        sequence.startedAt = 0;
        sequence.maybeSkip = false;
        sequence.info = newInfo(sequence.test?.entry ?? sequence.first?.entry, sequence.file);
        resetSnapshotCounts();
    }

    /** `on_sequence_completed`. */
    private sequenceCompleted(sequence: Sequence): void {
        const elapsedNs = sequence.startedAt === 0 ? 0 : Math.round((real.performanceNow() - sequence.startedAt) * 1e6);
        const info = sequence.info;
        const passing = basicResult(sequence.result) !== "fail";
        if (info.assertions !== undefined) {
            if (info.expectCalls !== info.assertions && passing) sequence.result = "fail_assertion_count";
        } else if (info.hasAssertions) {
            if (info.expectCalls === 0 && passing) sequence.result = "fail_has_assertions";
        }
        if (sequence.result === "pending") {
            const mode = sequence.test?.entry.mode;
            sequence.result = mode === MODE_FAILING ? "fail_failing_passed" : mode === MODE_TODO ? "fail_todo_passed" : "pass";
        }
        const first = sequence.first;
        if (first !== undefined && (sequence.test !== undefined || sequence.result !== "pass")) {
            testCompleted(sequence, (sequence.test ?? first).entry, elapsedNs, this.thrown);
        }
        this.thrown = [];
    }

    /** `Execution::handle_uncaught_exception`. */
    private executionUncaught(data: Data): "hide" | "show" | "between" {
        const current = this.validSequence(data);
        if (current === undefined) return "between";
        const [sequence] = current;
        sequence.maybeSkip = true;
        if (sequence.active !== sequence.test) {
            if (sequence.result === "pending") sequence.result = "fail";
            return "show";
        }
        const mode = sequence.test?.entry.mode;
        if (mode === MODE_FAILING) {
            if (sequence.result === "pending") sequence.result = "pass";
            return "hide";
        }
        if (mode === MODE_TODO) {
            if (sequence.result === "pending") sequence.result = "todo";
            return "show";
        }
        if (sequence.result === "pending") sequence.result = "fail";
        return "show";
    }

    /** `BunTest::on_uncaught_exception`. */
    onUncaught(error: Dynamic, isRejection: boolean, data: Data): void {
        let status: "hide" | "show" | "between" | "describe";
        if (this.file.phase === "collection") {
            this.file.active.failed = true;
            status = "describe";
        } else if (this.file.phase === "execution") {
            status = this.executionUncaught(data);
        } else {
            status = "between";
        }
        if (status === "hide") return;
        printUncaught(error, status !== "show", status === "show" ? this : undefined, !isRejection);
    }

    /** `run_test_callback`: calls `callback`; returns `data` when it completed synchronously,
     * `undefined` when its promise or `done` callback will complete it. */
    private runCallback(callback: Dynamic, hasDone: boolean, data: Data): Data | undefined {
        let refs = 0;
        let doneCalled = false;
        let doneWaiting = false;
        const complete = (force: boolean) => {
            refs--;
            if (refs <= 0 || force) this.runNextTick(data);
        };
        const args: Dynamic[] = [];
        if (hasDone) {
            args.push((error?: Dynamic) => {
                const wasError = error !== undefined && error !== null;
                if (!doneCalled && wasError) onGlobalError(error, false);
                doneCalled = true;
                if (!doneWaiting) return;
                doneWaiting = false;
                complete(wasError);
            });
        }
        let result: Dynamic;
        try {
            result = callback.apply(undefined, args);
        } catch (error) {
            this.onUncaught(error, false, data);
            loop.runMicrotasks();
            return data;
        }
        if (hasDone && !doneCalled) {
            doneWaiting = true;
            refs++;
        }
        // Bun drains microtasks after the callback (`run_callback_with_result_and_forcefully_
        // drain_microtasks`), then reports the rejections left unhandled while the test is still
        // the running one. The test's own promise is handled first, so its rejection fails the
        // test instead of counting as unhandled.
        if (result instanceof Promise) {
            const [status, value] = promiseState(result);
            if (status === 0) {
                refs++;
                result.then(
                    () => complete(false),
                    (error: Dynamic) => {
                        this.onUncaught(error, true, data);
                        complete(true);
                    },
                );
                loop.runMicrotasks();
                return undefined;
            }
            loop.runMicrotasks();
            if (status === 2) this.onUncaught(value, true, data);
            return data;
        }
        loop.runMicrotasks();
        return doneWaiting ? undefined : data;
    }

    /** `afterEach`/`afterAll`/`onTestFinished` called while the file executes. */
    addRuntimeHook(tag: HookTag | "onTestFinished", callback: Dynamic, cfg: EntryCfg): void {
        const data = this.currentData();
        const current = this.validSequence(data);
        if (current === undefined) {
            throw new Error(
                tag === "onTestFinished"
                    ? `Cannot call ${tag}() here. It cannot be called inside a concurrent test. Use test.serial or remove test.concurrent.`
                    : `Cannot call ${tag}() here. It cannot be called inside a concurrent test. Call it inside describe() instead.`,
            );
        }
        const [sequence] = current;
        let append: Node | undefined;
        if (tag === "afterAll" || tag === "afterEach") {
            for (let node = sequence.active; node !== undefined; node = node.next) {
                if (node === sequence.test) {
                    append = node;
                    break;
                }
            }
            append ??= sequence.active;
            if (append === undefined) throw new Error(`Cannot call ${tag}() here. Call it inside describe() instead.`);
        } else if (tag === "onTestFinished") {
            append = sequence.active;
            if (append === undefined) throw new Error(`Cannot call ${tag}() here. Call it inside a test instead.`);
            while (append.next !== undefined) append = append.next;
        } else {
            throw new Error(`Cannot call ${tag}() inside a test. Call it inside describe() instead.`);
        }
        const entry = new Entry(undefined, callback, cfg, undefined, { concurrent: 0, mode: 0, only: false }, "execution", false);
        const node = new Node(entry, "execution");
        node.next = append.next;
        append.next = node;
    }
}

/** The file being executed, for errors raised outside any callback. */
let currentExecution: FileExecution | undefined;

/** Makes `execution` the target of uncaught errors (`undefined` between files). */
export function setCurrentExecution(execution: FileExecution | undefined): void {
    currentExecution = execution;
}

/** Prints an uncaught error, inside the "Unhandled error between tests" frame when it does
 * not belong to a test (and counts it). A test callback's synchronous throw prints without
 * the error's own properties, as Bun prints the exception it catches there. */
export function printUncaught(error: Dynamic, between: boolean, execution: FileExecution | undefined, sync = false): void {
    beforePrint();
    const colors = state.colors;
    const options = { hiddenRoot: reporter.hiddenRoot, githubWorkspace: state.githubWorkspace };
    const text = sync ? formatError(error, colors, options) : formatThrown(error, colors, options);
    if (between) {
        summary.unhandledErrors++;
        writeErr(
            prettyFmt("<r>\n<b><d>#<r> <red><b>Unhandled error<r><d> between tests<r>\n<d>-------------------------------<r>\n", colors),
        );
    }
    writeErr(text);
    if (between) writeErr(prettyFmt("<r><d>-------------------------------<r>\n\n", colors));
    execution?.thrown.push(error);
}

/** Bun's `on_unhandled_rejection` / uncaught-exception path while a file runs: the error
 * fails the running test (or counts as an error between tests) and the runner advances.
 * `thrown` is an exception thrown by a `throw` (an uncaught exception), which Bun prints
 * without the value's own properties; a rejection's value is printed with them. */
export function onGlobalError(error: Dynamic, thrown: boolean): void {
    const execution = currentExecution;
    if (execution === undefined) {
        printUncaught(error, true, undefined, thrown);
        return;
    }
    let data = execution.currentData();
    if (data.kind === "execution" && data.node !== undefined) {
        const group = execution.groups[data.group];
        const sequence = execution.sequences[group.start + data.sequence];
        if (sequence.test !== data.node) data = START;
    }
    execution.onUncaught(error, !thrown, data);
    // Bun steps the runner at once; stepping on the next task keeps the host's error
    // reporting frames (x2 reports through `process.emit`) off the next tests' stacks.
    execution.runNextTick(data);
}
