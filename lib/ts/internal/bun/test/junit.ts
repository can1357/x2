// internal:bun/test/junit — `bun test --reporter=junit --reporter-outfile=FILE` (Bun's
// test_command.rs `JunitReporter` and `TestFailure::record`): one `<testsuite>` per file and
// per describe scope, one `<testcase>` per test, written when the run ends.

import { writeFileSync } from "node:fs";
import { hostname } from "node:os";
import { relative } from "node:path";
import { parseStack } from "internal:bun/print-error";
import type { Result, TestCaseReport } from "internal:bun/test/run";
import { real } from "internal:bun/test/timers";

/** A JS value whose shape is only known at run time; x2 resolves every property access dynamically. */
// biome-ignore lint/suspicious/noExplicitAny: dynamic object-model boundary
type Dynamic = any;

const XML_ENTITIES: Record<string, string> = { "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&apos;" };

/** `escape_xml`: entities for markup characters, numeric references for tab/newline/CR,
 * other C0 controls dropped. */
export function escapeXml(text: string): string {
    // biome-ignore lint/suspicious/noControlCharactersInRegex: XML 1.0 forbids C0 controls
    return text.replace(/[&<>"'\x00-\x1f]/g, c => {
        const entity = XML_ENTITIES[c];
        if (entity !== undefined) return entity;
        if (c === "\t" || c === "\n" || c === "\r") return `&#${c.charCodeAt(0)};`;
        return "";
    });
}

interface Metrics {
    testCases: number;
    assertions: number;
    failures: number;
    skipped: number;
    /** Milliseconds of the suite's test cases. */
    elapsed: number;
}

interface Suite {
    readonly name: string;
    offset: number;
    readonly metrics: Metrics;
    readonly isFile: boolean;
    readonly startedMs: number;
}

/** `bun_fmt::trimmed_precision::<6>`. */
function trimmedPrecision(value: number): string {
    return value.toFixed(6).replace(/0+$/, "").replace(/\.$/, "");
}

/** A finished test as the JUnit report needs it: plain data, which an `--isolate` worker sends
 * to the runner. */
export interface JunitCase {
    /** Relative to the run's directory when inside it. */
    readonly file: string;
    readonly scopes: readonly { readonly name: string; readonly line: number }[];
    readonly name: string;
    readonly line: number;
    readonly status: Result;
    readonly assertions: number;
    readonly elapsedNs: number;
    readonly failure: JunitFailure | undefined;
}

/** `TestFailure`: the first error's name and message, and every error's text. */
interface JunitFailure {
    readonly name: string;
    readonly message: string;
    readonly body: string;
}

/** The JUnit record of a finished test. */
export function junitCase(report: TestCaseReport, cwd: string): JunitCase {
    return {
        file: report.file.startsWith(cwd) ? relative(cwd, report.file) : report.file,
        scopes: report.scopes,
        name: report.name,
        line: report.line,
        status: report.status,
        assertions: report.assertions,
        elapsedNs: report.elapsedNs,
        failure: failureOf(report.failure, cwd),
    };
}

/** `TestFailure::record` over the values a test threw. */
function failureOf(thrown: readonly Dynamic[], cwd: string): JunitFailure | undefined {
    if (thrown.length === 0) return undefined;
    let name = "";
    let message = "";
    let body = "";
    for (const value of thrown) {
        const isError = value instanceof Error;
        const rawName = isError ? String(value.name ?? "") : "";
        // biome-ignore lint/suspicious/noControlCharactersInRegex: strips CSI escape sequences
        const text = (isError ? String(value.message ?? "") : typeof value === "string" ? value : "").replace(/\x1b\[[\x20-\x3f]*[\x40-\x7e]/g, "");
        const isAssertion = text.startsWith("expect(") && (rawName === "" || rawName === "Error");
        if (name === "") name = isAssertion ? "AssertionError" : rawName;
        if (message === "") message = text;
        if (body !== "") body += "\n";
        const header = isAssertion ? "AssertionError" : rawName;
        body += header === "" ? (text === "" ? "error" : text) : text === "" ? header : `${header}: ${text}`;
        body += "\n";
        const stack = isError && typeof value.stack === "string" ? value.stack : "";
        for (const frame of parseStack(stack)) {
            if (frame.file.startsWith("internal:") || frame.file.startsWith("bun:")) continue;
            const file = frame.file.startsWith(cwd) ? relative(cwd, frame.file) : frame.file;
            // The raw function name: an anonymous function's frame shows only its location.
            const func = frame.name;
            if (file === "" && func === "") continue;
            body += "      at ";
            if (func !== "") body += `${frame.isConstructor ? "new " : frame.isAsync ? "async " : ""}${func} (`;
            body += file;
            if (frame.line > 0 && frame.column > 0) body += `:${frame.line}:${frame.column}`;
            else if (frame.line > 0) body += `:${frame.line}`;
            if (func !== "") body += ")";
            body += "\n";
        }
    }
    return { name, message, body };
}

/** The JUnit document being built. */
class JunitReporter {
    contents = "";
    offsetOfTestsuites = 0;
    readonly total: Metrics = { testCases: 0, assertions: 0, failures: 0, skipped: 0, elapsed: 0 };
    readonly stack: Suite[] = [];
    currentFile = "";
    properties: string | undefined;

    private indent(depth: number): string {
        return " ".repeat(Math.min(80, (depth + 1) * 2));
    }

    private startDocument(): void {
        if (this.contents.length > 0) return;
        this.contents = '<?xml version="1.0" encoding="UTF-8"?>\n<testsuites name="bun test" ';
        this.offsetOfTestsuites = this.contents.length;
        this.contents += ">\n";
    }

    private propertiesList(): string {
        if (this.properties !== undefined) return this.properties;
        const env = process.env;
        let ci = "";
        if (env.GITHUB_RUN_ID && env.GITHUB_SERVER_URL && env.GITHUB_REPOSITORY) {
            ci = `${env.GITHUB_SERVER_URL}/${env.GITHUB_REPOSITORY}/actions/runs/${env.GITHUB_RUN_ID}`;
        } else if (env.CI_JOB_URL) {
            ci = env.CI_JOB_URL;
        }
        const commit = env.GITHUB_SHA || env.CI_COMMIT_SHA || env.GIT_SHA || "";
        if (ci === "" && commit === "") {
            this.properties = "";
            return "";
        }
        let list = "    <properties>\n";
        if (ci !== "") list += `      <property name="ci" value="${escapeXml(ci)}" />\n`;
        if (commit !== "") list += `      <property name="commit" value="${escapeXml(commit)}" />\n`;
        list += "    </properties>\n";
        this.properties = list;
        return list;
    }

    private beginSuite(name: string, line: number, isFile: boolean): void {
        this.startDocument();
        this.contents += `${this.indent(this.stack.length)}<testsuite name="${escapeXml(name)}"`;
        if (isFile) this.contents += ` file="${escapeXml(name)}"`;
        else if (this.currentFile !== "") this.contents += ` file="${escapeXml(this.currentFile)}"`;
        if (line > 0) this.contents += ` line="${line}"`;
        this.contents += " ";
        const offset = this.contents.length;
        this.contents += ">\n";
        if (isFile) this.contents += this.propertiesList();
        this.stack.push({
            name,
            offset,
            metrics: { testCases: 0, assertions: 0, failures: 0, skipped: 0, elapsed: 0 },
            isFile,
            startedMs: isFile ? real.performanceNow() : 0,
        });
        if (isFile) this.currentFile = name;
    }

    /** Closes the innermost suite; a file suite lasts `fileMs` when given, else until now. */
    private endSuite(fileMs?: number): void {
        const suite = this.stack.pop();
        if (suite === undefined) return;
        const seconds = suite.isFile ? (fileMs ?? real.performanceNow() - suite.startedMs) / 1000 : suite.metrics.elapsed / 1000;
        let host = "";
        try {
            host = escapeXml(hostname());
        } catch {}
        const m = suite.metrics;
        const summary = `tests="${m.testCases}" assertions="${m.assertions}" failures="${m.failures}" skipped="${m.skipped}" time="${String(seconds)}" hostname="${host}"`;
        this.contents = this.contents.slice(0, suite.offset) + summary + this.contents.slice(suite.offset);
        this.contents += `${this.indent(this.stack.length)}</testsuite>\n`;
        const parent = this.stack.at(-1)?.metrics ?? this.total;
        parent.testCases += m.testCases;
        parent.assertions += m.assertions;
        parent.failures += m.failures;
        parent.skipped += m.skipped;
    }

    /** Closes the current file's suites; `fileMs` is the file's duration when it ran elsewhere
     * (an `--isolate` worker), so the time until the next file reports is not charged to it. */
    endFile(fileMs?: number): void {
        while (this.stack.length > 0) this.endSuite(fileMs);
        this.currentFile = "";
    }

    record(t: JunitCase): void {
        const file = t.file;
        if (this.currentFile !== file) {
            this.endFile();
            this.beginSuite(file, 0, true);
        }
        const open = this.stack.slice(1);
        let keep = 0;
        while (keep < open.length && keep < t.scopes.length && open[keep].name === t.scopes[keep].name) keep++;
        for (let i = keep; i < open.length; i++) this.endSuite();
        for (const scope of t.scopes.slice(keep)) this.beginSuite(scope.name, scope.line, false);
        const className = [...t.scopes]
            .reverse()
            .map(scope => scope.name)
            .join(" > ");
        this.writeCase(t, file, className);
    }

    private bump(key: "failures" | "skipped"): void {
        const suite = this.stack.at(-1);
        if (suite !== undefined) suite.metrics[key]++;
    }

    private writeCase(t: JunitCase, file: string, className: string): void {
        const elapsedMs = t.elapsedNs / 1e6;
        const suite = this.stack.at(-1);
        if (suite !== undefined) {
            suite.metrics.elapsed += Math.trunc(elapsedMs);
            suite.metrics.testCases++;
            suite.metrics.assertions += t.assertions;
        }
        const indent = this.indent(this.stack.length);
        let out = `${indent}<testcase name="${escapeXml(t.name)}" classname="${escapeXml(className)}"`;
        out += ` time="${trimmedPrecision(elapsedMs / 1000)}" file="${escapeXml(file)}"`;
        if (t.line > 0) out += ` line="${t.line}"`;
        out += ` assertions="${t.assertions}"`;
        const close = (inner: string) => `>\n${indent}${inner}\n${indent}</testcase>\n`;
        const status: Result = t.status;
        switch (status) {
            case "pass":
                out += " />\n";
                break;
            case "fail": {
                this.bump("failures");
                const failure = t.failure;
                let element = `  <failure type="${escapeXml(failure?.name || "Error")}"`;
                if (failure !== undefined && failure.message !== "") element += ` message="${escapeXml(failure.message)}"`;
                element += failure !== undefined && failure.body !== "" ? `>${escapeXml(failure.body)}</failure>` : " />";
                out += close(element);
                break;
            }
            case "fail_failing_passed":
                this.bump("failures");
                out += close('  <failure message="test marked with .failing() did not throw" type="AssertionError"/>');
                break;
            case "fail_assertion_count":
                this.bump("failures");
                out += close(`  <failure message="Expected more assertions, but only received ${t.assertions}" type="AssertionError"/>`);
                break;
            case "fail_todo_passed":
                this.bump("failures");
                out += close('  <failure message="TODO passed" type="AssertionError"/>');
                break;
            case "fail_has_assertions":
                this.bump("failures");
                out += close('  <failure message="Expected to have assertions, but none were run" type="AssertionError"/>');
                break;
            case "skipped_because_label":
            case "skip":
                this.bump("skipped");
                out += close("  <skipped />");
                break;
            case "todo":
                this.bump("skipped");
                out += close('  <skipped message="TODO" />');
                break;
            default:
                this.bump("failures");
                out += close('  <failure type="TimeoutError" message="test timed out" />');
                break;
        }
        this.contents += out;
    }

    write(path: string): void {
        if (this.contents.length === 0) return;
        this.endFile();
        const m = this.total;
        const seconds = real.performanceNow() / 1000;
        const summary = `tests="${m.testCases}" assertions="${m.assertions}" failures="${m.failures}" skipped="${m.skipped}" time="${String(seconds)}"`;
        this.contents = `${this.contents.slice(0, this.offsetOfTestsuites)}${summary}${this.contents.slice(this.offsetOfTestsuites)}</testsuites>\n`;
        try {
            writeFileSync(path, this.contents);
        } catch (error) {
            process.stderr.write(`JUnitReportFailed: Failed to write JUnit report to ${path}\n${(error as Dynamic)?.message}\n`);
        }
    }
}

/** A JUnit reporter writing to `path` at the end of the run. `endFile` closes the current
 * file's suite with the duration an `--isolate` worker measured. */
export function writeJunit(path: string): {
    record: (report: JunitCase) => void;
    endFile: (elapsedMs: number) => void;
    write: () => void;
} {
    const reporter = new JunitReporter();
    return {
        record: report => reporter.record(report),
        endFile: elapsedMs => reporter.endFile(elapsedMs),
        write: () => reporter.write(path),
    };
}
