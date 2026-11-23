// internal:bun/test/cli — `x2 test [flags] [filters|paths]`, the `bun test` command
// (Bun's test_command.rs `exec`/`run`, Arguments.rs test options, bunfig.rs `[test]`,
// Scanner.rs): reads bunfig.toml, finds the test files, loads preloads, runs each file's
// collection and execution, prints Bun's report and summary, and exits with Bun's status.

import { existsSync, mkdirSync, readdirSync, readFileSync, rmSync, statSync, writeFileSync } from "node:fs";
import { dirname, isAbsolute, relative, resolve } from "node:path";
import * as builtins from "py:builtins";
import * as operator from "py:_operator";
import * as os from "py:os";
import * as posix from "py:posix";
import * as sys from "py:sys";
import * as tomllib from "py:tomllib";
import * as modules from "internal:modules";
import * as testNative from "internal:bun-test-native";
import { clearSourceCache, formatError } from "internal:bun/print-error";
import { FileRun, runner } from "internal:bun/test/collect";
import { prettyFmt } from "internal:bun/test/format";
import { endFile as endMockFile, hasPendingModulePatches } from "internal:bun/test/mock";
import {
    beforePrint,
    FileExecution,
    onGlobalError,
    printUncaught,
    reporter,
    setCurrentExecution,
    summary,
    writeErr,
} from "internal:bun/test/run";
import { flush as flushSnapshots, resetCounts as resetSnapshotCounts, snapshotCounts } from "internal:bun/test/snapshot";
import { state } from "internal:bun/test/state";
import { real } from "internal:bun/test/timers";
import { type JunitCase, junitCase, writeJunit } from "internal:bun/test/junit";
import { spawnSync } from "node:child_process";
import { tmpdir } from "node:os";
import { Prng } from "internal:bun/test/random";
import * as testModule from "bun:test";

/** A JS value whose shape is only known at run time; x2 resolves every property access dynamically. */
// biome-ignore lint/suspicious/noExplicitAny: dynamic object-model boundary
type Dynamic = any;

/** Bun 1.4.4's `Global::package_json_version_with_sha`. */
const VERSION_WITH_SHA = "1.4.4 (38afee6c8)";

/** The names Bun's transpiler binds in a test file to `bun:test` when the file uses them
 * without importing them. */
const INJECTED_GLOBALS = [
    "describe",
    "it",
    "test",
    "expect",
    "beforeAll",
    "beforeEach",
    "afterAll",
    "afterEach",
    "jest",
    "vi",
    "xit",
    "xtest",
    "xdescribe",
    "expectTypeOf",
] as const;

/** Extensions Bun's loader treats as JavaScript (`is_javascript_like`). */
const JS_EXTENSIONS = [".js", ".jsx", ".ts", ".tsx", ".mjs", ".cjs", ".mts", ".cts"];
const TEST_SUFFIXES = [".test", "_test", ".spec", "_spec"];

/** The parsed command line and bunfig `[test]` settings (Bun's `TestOptions`). */
interface Options {
    positionals: string[];
    preloads: string[];
    configPath: string | undefined;
    root: string | undefined;
    timeout: number;
    updateSnapshots: boolean;
    rerunEach: number;
    retry: number;
    todo: boolean;
    only: boolean;
    passWithNoTests: boolean;
    concurrent: boolean;
    randomize: boolean;
    seed: number | undefined;
    bail: number;
    namePattern: string | undefined;
    reporter: string | undefined;
    reporterOutfile: string | undefined;
    dots: boolean;
    onlyFailures: boolean;
    maxConcurrency: number;
    pathIgnorePatterns: string[];
    shard: { index: number; count: number } | undefined;
    concurrentTestGlob: string[] | undefined;
    isolate: boolean;
}

function fail(message: string): never {
    writeErr(prettyFmt(`<r><red>error<r>: ${message}\n`, state.colors));
    exitNow(1);
}

/** Exits at once, like Bun after a test run: no `exit` listeners, no draining of the loop. */
function exitNow(code: number): never {
    try {
        sys.stdout.flush();
        sys.stderr.flush();
    } catch {}
    return os._exit(code);
}

function parseU32(text: string): number | undefined {
    return /^\d+$/.test(text) && Number(text) <= 4294967295 ? Number(text) : undefined;
}

/** Flags that take a value, and whether the value is optional (`--bail`). */
const VALUE_FLAGS: Record<string, "required" | "optional" | "multiple"> = {
    "--timeout": "required",
    "--rerun-each": "required",
    "--retry": "required",
    "--seed": "required",
    "--bail": "optional",
    "--test-name-pattern": "required",
    "--reporter": "required",
    "--reporter-outfile": "required",
    "--max-concurrency": "required",
    "--path-ignore-patterns": "multiple",
    "--preload": "multiple",
    "--config": "required",
    "--cwd": "required",
    "--shard": "required",
};

const ALIASES: Record<string, string> = {
    "-t": "--test-name-pattern",
    "--grep": "--test-name-pattern",
    "-u": "--update-snapshots",
    "-r": "--preload",
    "--require": "--preload",
    "--import": "--preload",
    "-c": "--config",
    "--dot": "--dots",
};

const BOOLEAN_FLAGS = new Set([
    "--isolate",
    "--no-isolate",
    "--update-snapshots",
    "--todo",
    "--only",
    "--pass-with-no-tests",
    "--concurrent",
    "--randomize",
    "--dots",
    "--only-failures",
]);

/** Flags of `bun test` this runner does not provide: they need a code-coverage profiler, git,
 * or a pool of concurrent workers. */
const UNSUPPORTED_FLAGS = new Set([
    "--coverage",
    "--coverage-reporter",
    "--coverage-dir",
    "--changed",
    "--parallel",
    "--parallel-delay",
    "--timings",
    "--update-timings",
    "--watch",
    "--hot",
]);

/** `x2 test --help`: Bun's usage line and the flags this runner takes. */
const HELP = `Usage: x2 test [flags] [<patterns>]
  Run all matching test files and print the results to stderr (Bun's \`bun test\`)

Flags:
      --timeout=<val>                 Set the per-test timeout in milliseconds, default is 5000.
  -u, --update-snapshots              Update snapshot files
      --rerun-each=<val>              Re-run each test file <NUMBER> times, helps catch certain bugs
      --retry=<val>                   Default retry count for all tests, overridden by per-test { retry: N }
      --todo                          Include tests that are marked with "test.todo()"
      --only                          Run only tests that are marked with "test.only()" or "describe.only()"
      --pass-with-no-tests            Exit with code 0 when no tests are found
      --concurrent                    Treat all tests as \`test.concurrent()\` tests
      --randomize                     Run tests in random order
      --seed=<val>                    Set the random seed for test randomization
      --bail=<val>                    Exit the test suite after <NUMBER> failures. If you do not specify a number, it defaults to 1.
  -t, --test-name-pattern=<val>       Run only tests with a name that matches the given regex.
      --reporter=<val>                Test output reporter format. Available: 'junit' (requires --reporter-outfile), 'dots'.
      --reporter-outfile=<val>        Output file path for the reporter format (required with --reporter).
      --dots                          Enable dots reporter. Shorthand for --reporter=dots.
      --only-failures                 Only display test failures, hiding passing tests.
      --max-concurrency=<val>         Maximum number of concurrent tests to execute at once. Default is 20.
      --path-ignore-patterns=<val>    Glob patterns for test file paths to ignore.
      --shard=<val>                   Run the index/count shard of the test files (e.g. 1/3).
      --isolate                       Run each test file in a fresh global object. Leaked handles from one file cannot affect another.
  -r, --preload=<val>                 Import a module before other modules are loaded
  -c, --config=<val>                  Specify path to Bun config file
      --cwd=<val>                     Absolute path to resolve files & entry points from.
  -h, --help                          Display this menu and exit
`;

/** Parses `bun test`'s arguments. */
function parseArguments(argv: readonly string[]): { flags: Map<string, string[]>; positionals: string[] } {
    const flags = new Map<string, string[]>();
    const positionals: string[] = [];
    for (let i = 0; i < argv.length; i++) {
        const arg = argv[i];
        if (arg === "--") {
            positionals.push(...argv.slice(i + 1));
            break;
        }
        if (!arg.startsWith("-") || arg === "-") {
            positionals.push(arg);
            continue;
        }
        if (arg === "-h" || arg === "--help") {
            process.stdout.write(HELP);
            exitNow(0);
        }
        const eq = arg.indexOf("=");
        let name = eq >= 0 ? arg.slice(0, eq) : arg;
        name = ALIASES[name] ?? name;
        let value: string | undefined = eq >= 0 ? arg.slice(eq + 1) : undefined;
        if (UNSUPPORTED_FLAGS.has(name)) fail(`x2 test does not support ${name}`);
        const kind = VALUE_FLAGS[name];
        if (kind === undefined) {
            if (!BOOLEAN_FLAGS.has(name)) fail(`Unknown option "${arg}"`);
            flags.set(name, ["true"]);
            continue;
        }
        if (value === undefined) {
            if (kind === "optional") {
                const next = argv[i + 1];
                if (next !== undefined && /^\d+$/.test(next)) {
                    value = next;
                    i++;
                } else {
                    value = "";
                }
            } else {
                value = argv[++i];
                if (value === undefined) fail(`Missing value for ${name}`);
            }
        }
        const list = flags.get(name) ?? [];
        list.push(value);
        flags.set(name, list);
    }
    return { flags, positionals };
}

/** Reads `bunfig.toml` (`--config`, else the current directory's) into `options`. */
function readBunfig(options: Options, cwd: string): void {
    const path = options.configPath !== undefined ? resolve(cwd, options.configPath) : resolve(cwd, "bunfig.toml");
    if (!existsSync(path)) {
        if (options.configPath !== undefined) fail(`config file not found: "${options.configPath}"`);
        return;
    }
    let config: Dynamic;
    try {
        config = tomllib.loads(readFileSync(path, "utf8"));
    } catch (error) {
        fail(`${path}: ${(error as Dynamic).message}`);
    }
    const test = config.test;
    if (test === undefined) return;
    const base = dirname(path);
    if (typeof test.root === "string") options.root = test.root;
    if (test.preload !== undefined) {
        const list = typeof test.preload === "string" ? [test.preload] : Array.from(test.preload as string[]);
        for (const preload of list) options.preloads.push(resolvePreload(preload, base));
    }
    if (typeof test.onlyFailures === "boolean") options.onlyFailures = test.onlyFailures;
    if (test.reporter !== undefined) {
        if (typeof test.reporter.junit === "string" && test.reporter.junit.length > 0) {
            options.reporter = "junit";
            options.reporterOutfile = test.reporter.junit;
        }
        const dots = test.reporter.dots ?? test.reporter.dot;
        if (typeof dots === "boolean") options.dots = dots;
    }
    if (test.coverage === true) fail("x2 test does not support bunfig [test] coverage");
    if (typeof test.randomize === "boolean") options.randomize = test.randomize;
    if (typeof test.seed === "number") {
        if (!options.randomize) fail(`${path}: "seed" can only be used when "randomize" is true`);
        options.seed = test.seed >>> 0;
    }
    if (typeof test.rerunEach === "number") {
        if (options.retry !== 0) fail(`${path}: "rerunEach" cannot be used with "retry"`);
        options.rerunEach = test.rerunEach >>> 0;
    }
    if (typeof test.retry === "number") {
        if (options.rerunEach !== 0) fail(`${path}: "retry" cannot be used with "rerunEach"`);
        options.retry = test.retry >>> 0;
    }
    if (test.concurrentTestGlob !== undefined) {
        const globs =
            typeof test.concurrentTestGlob === "string" ? [test.concurrentTestGlob] : Array.from(test.concurrentTestGlob as string[]);
        if (globs.length === 0) fail(`${path}: concurrentTestGlob array cannot be empty`);
        for (const glob of globs) {
            if (typeof glob !== "string") fail(`${path}: concurrentTestGlob array must contain only strings`);
            if (glob.length === 0) fail(`${path}: concurrentTestGlob patterns cannot be empty strings`);
        }
        options.concurrentTestGlob = globs;
    }
    if (test.pathIgnorePatterns !== undefined) {
        options.pathIgnorePatterns =
            typeof test.pathIgnorePatterns === "string" ? [test.pathIgnorePatterns] : Array.from(test.pathIgnorePatterns as string[]);
    }
}

/** A preload path: relative ones are resolved against `base`. */
function resolvePreload(path: string, base: string): string {
    return path.startsWith("./") || path.startsWith("../") ? resolve(base, path) : path;
}

/** Applies the command-line flags over bunfig's settings. */
function applyFlags(options: Options, flags: Map<string, string[]>, cwd: string): void {
    const one = (name: string) => flags.get(name)?.at(-1);
    const timeout = one("--timeout");
    if (timeout !== undefined && timeout !== "") {
        const value = parseU32(timeout);
        if (value === undefined) fail(`Invalid timeout: "${timeout}"`);
        options.timeout = value;
    }
    const maxConcurrency = one("--max-concurrency");
    if (maxConcurrency !== undefined && maxConcurrency !== "") {
        const value = parseU32(maxConcurrency);
        if (value === undefined) fail(`Invalid max-concurrency: "${maxConcurrency}"`);
        options.maxConcurrency = value;
    }
    const outfile = one("--reporter-outfile");
    if (outfile !== undefined) options.reporterOutfile = outfile;
    const reporterName = one("--reporter");
    if (reporterName !== undefined) {
        if (reporterName === "junit") {
            if (options.reporterOutfile === undefined) {
                writeErr(
                    prettyFmt(
                        "<r><red>error<r><d>:<r> --reporter=junit requires --reporter-outfile [file] to specify where to save the XML report\n",
                        state.colors,
                    ),
                );
                exitNow(1);
            }
            options.reporter = "junit";
        } else if (reporterName === "dots" || reporterName === "dot") {
            options.dots = true;
        } else {
            writeErr(
                prettyFmt(
                    `<r><red>error<r><d>:<r> unsupported reporter format '${reporterName}'. Available options: 'junit' (for XML test results), 'dots'\n`,
                    state.colors,
                ),
            );
            exitNow(1);
        }
    }
    if (flags.has("--dots")) options.dots = true;
    if (flags.has("--only-failures")) options.onlyFailures = true;
    const ignore = flags.get("--path-ignore-patterns");
    if (ignore !== undefined) options.pathIgnorePatterns = ignore;
    const bail = one("--bail");
    if (bail !== undefined) {
        if (bail === "") {
            options.bail = 1;
        } else {
            const value = parseU32(bail);
            if (value === undefined) fail(`--bail expects a number: error.InvalidCharacter`);
            if (value === 0) fail("--bail expects a number greater than 0");
            options.bail = value;
        }
    }
    const rerun = one("--rerun-each");
    if (rerun !== undefined && rerun !== "") {
        const value = parseU32(rerun);
        if (value === undefined) fail("--rerun-each expects a number: error.InvalidCharacter");
        options.rerunEach = value;
    }
    const retry = one("--retry");
    if (retry !== undefined && retry !== "") {
        const value = parseU32(retry);
        if (value === undefined) fail("--retry expects a number: error.InvalidCharacter");
        options.retry = value;
    }
    if (options.retry !== 0 && options.rerunEach !== 0) fail("--retry cannot be used with --rerun-each");
    const pattern = one("--test-name-pattern");
    if (pattern !== undefined) {
        try {
            new RegExp(pattern);
        } catch {
            fail(`--test-name-pattern expects a valid regular expression but received ${JSON.stringify(pattern)}`);
        }
        options.namePattern = pattern;
    }
    const shard = one("--shard");
    if (shard !== undefined) {
        const slash = shard.indexOf("/");
        if (slash < 0) fail("--shard expects <d>'<r>index/count<d>'<r>, e.g. --shard=1/3");
        const indexText = shard.slice(0, slash);
        const countText = shard.slice(slash + 1);
        const index = parseU32(indexText);
        if (index === undefined) fail(`--shard index must be a positive integer, got "${indexText}"`);
        const count = parseU32(countText);
        if (count === undefined) fail(`--shard count must be a positive integer, got "${countText}"`);
        if (count === 0) fail("--shard count must be greater than 0");
        if (index === 0 || index > count) fail(`--shard index must be between 1 and ${count}, got ${index}`);
        options.shard = { index, count };
    }
    if (flags.has("--update-snapshots")) options.updateSnapshots = true;
    if (flags.has("--todo")) options.todo = true;
    if (flags.has("--only")) options.only = true;
    if (flags.has("--pass-with-no-tests")) options.passWithNoTests = true;
    if (flags.has("--concurrent")) options.concurrent = true;
    if (flags.has("--randomize")) options.randomize = true;
    options.isolate = flags.has("--isolate") && !flags.has("--no-isolate");
    const seed = one("--seed");
    if (seed !== undefined) {
        options.randomize = true;
        const value = parseU32(seed);
        if (value === undefined) fail(`Invalid seed value: ${seed}`);
        options.seed = value;
    }
    for (const preload of flags.get("--preload") ?? []) options.preloads.push(resolvePreload(preload, cwd));
}

/** Bun's `ci_info::is_ci`: `CI` (unless `false`) or a known CI vendor's variable. */
function isCi(env: Record<string, string | undefined>): boolean {
    const ci = env.CI;
    if (ci !== undefined) return ci !== "false" && ci !== "0";
    return [
        "GITHUB_ACTIONS",
        "BUILDKITE",
        "GITLAB_CI",
        "CIRCLECI",
        "TRAVIS",
        "JENKINS_URL",
        "TEAMCITY_VERSION",
        "TF_BUILD",
        "BITBUCKET_BUILD_NUMBER",
        "CODEBUILD_BUILD_ID",
        "DRONE",
        "APPVEYOR",
        "SEMAPHORE",
        "BUILD_ID",
    ].some(name => env[name] !== undefined && env[name] !== "");
}

/** Bun's env-var booleans: set and not `0`/`false`. */
function envFlag(value: string | undefined): boolean {
    return value !== undefined && value !== "0" && value !== "false";
}

/** `Output::enable_ansi_colors_*`: `FORCE_COLOR`, else `NO_COLOR`, else whether `fd` is a TTY. */
function colorsFor(fd: number, env: Record<string, string | undefined>): boolean {
    const force = env.FORCE_COLOR;
    if (force !== undefined && force !== "0" && force !== "false") return true;
    if (envFlag(env.NO_COLOR)) return false;
    return os.isatty(fd);
}

/** `Output::is_ai_agent`. */
function isAiAgent(env: Record<string, string | undefined>): boolean {
    if (env.AGENT !== undefined) return env.AGENT === "1";
    if (envFlag(env.RUNNER_DEBUG)) return false;
    return envFlag(env.CLAUDECODE) || envFlag(env.REPL_ID);
}

function hasJsExtension(name: string): boolean {
    const dot = name.lastIndexOf(".");
    return dot > 0 && JS_EXTENSIONS.includes(name.slice(dot).toLowerCase());
}

function hasTestSuffix(name: string): boolean {
    const dot = name.lastIndexOf(".");
    const stem = name.slice(0, dot);
    return TEST_SUFFIXES.some(suffix => stem.endsWith(suffix));
}

/** A glob (`*`, `**`, `?`, `[...]`, `{a,b}`) as a regular expression over a whole path. */
function globToRegExp(glob: string): RegExp {
    let out = "";
    for (let i = 0; i < glob.length; i++) {
        const c = glob[i];
        if (c === "*") {
            if (glob[i + 1] === "*") {
                i++;
                if (glob[i + 1] === "/") {
                    i++;
                    out += "(?:.*/)?";
                } else {
                    out += ".*";
                }
            } else {
                out += "[^/]*";
            }
        } else if (c === "?") {
            out += "[^/]";
        } else if (c === "[") {
            const end = glob.indexOf("]", i + 1);
            if (end < 0) {
                out += "\\[";
            } else {
                let body = glob.slice(i + 1, end);
                if (body.startsWith("!")) body = `^${body.slice(1)}`;
                out += `[${body.replace(/\\/g, "\\\\")}]`;
                i = end;
            }
        } else if (c === "{") {
            const end = glob.indexOf("}", i + 1);
            if (end < 0) {
                out += "\\{";
            } else {
                out += `(?:${glob
                    .slice(i + 1, end)
                    .split(",")
                    .map(part => globToRegExp(part).source.slice(1, -1))
                    .join("|")})`;
                i = end;
            }
        } else {
            out += c.replace(/[.+^$()|\\/]/g, "\\$&");
        }
    }
    return new RegExp(`^${out}$`);
}

/** Bun's `Scanner`: the test files for the positional filters, in discovery order. */
function findTestFiles(
    options: Options,
    cwd: string,
): { files: string[]; searched: number; missingPath: string | undefined; missingRoot: string | undefined } {
    const ignore = options.pathIgnorePatterns.map(pattern => ({ regexp: globToRegExp(pattern), deep: pattern.includes("**") }));
    const ignored = (path: string) => {
        if (ignore.length === 0) return false;
        const rel = relative(cwd, path);
        return ignore.some(({ regexp, deep }) => regexp.test(rel) || (deep && rel !== "" && regexp.test(`${rel}/`)));
    };
    const files: string[] = [];
    const seen = new Set<string>();
    let searched = 0;
    const filters = options.positionals;
    const pathMode = filters.some(arg => isAbsolute(arg) || arg.startsWith("./") || arg.startsWith("../"));
    const matchesFilter = (path: string) => filters.length === 0 || filters.some(filter => path.includes(filter));
    const scanDirectory = (start: string) => {
        const queue = [start];
        while (queue.length > 0) {
            const dir = queue.shift() as string;
            let names: string[];
            try {
                names = readdirSync(dir);
            } catch {
                continue;
            }
            names.sort((a, b) => (a.toLowerCase() < b.toLowerCase() ? -1 : a.toLowerCase() > b.toLowerCase() ? 1 : 0));
            for (const name of names) {
                const path = resolve(dir, name);
                let isDir: boolean;
                try {
                    isDir = statSync(path).isDirectory();
                } catch {
                    continue;
                }
                const lower = name.toLowerCase();
                if (isDir) {
                    if (lower.startsWith(".") || lower === "node_modules") continue;
                    if (ignored(path)) continue;
                    searched++;
                    queue.push(path);
                    continue;
                }
                searched++;
                if (!hasJsExtension(lower) || !hasTestSuffix(lower)) continue;
                if (!pathMode && filters.length > 0 && !filters.some(f => path.startsWith(f)) && !matchesFilter(relative(cwd, path))) {
                    continue;
                }
                if (ignored(path) || seen.has(path)) continue;
                seen.add(path);
                files.push(path);
            }
        }
    };
    if (pathMode) {
        let missingPath: string | undefined;
        for (const arg of filters) {
            const path = resolve(cwd, arg);
            if (!existsSync(path)) {
                if (filters.length === 1) missingPath = arg;
                continue;
            }
            if (statSync(path).isDirectory()) {
                scanDirectory(path);
            } else if (hasJsExtension(path) && !ignored(path) && !seen.has(path)) {
                seen.add(path);
                files.push(path);
            }
        }
        return { files, searched, missingPath, missingRoot: undefined };
    }
    const root = options.root !== undefined ? resolve(cwd, options.root) : cwd;
    if (!existsSync(root)) return { files, searched, missingPath: undefined, missingRoot: root };
    scanDirectory(root);
    return { files, searched, missingPath: undefined, missingRoot: undefined };
}

/** Escapes a test name pattern the way Bun prints it in "matched 0 tests". */
function quoted(text: string): string {
    return JSON.stringify(text);
}

/** Bun's `print_start_end`: whole elapsed milliseconds since the process started. */
function startEnd(colors: boolean): string {
    const elapsed = Math.trunc(real.performanceNow());
    if (Math.round(elapsed) <= 1500) return prettyFmt(`<r><d>[<b>${elapsed.toFixed(2)}ms<r><d>]<r>`, colors);
    return prettyFmt(`<r><d>[<b>${(elapsed / 1000).toFixed(2)}s<r><d>]<r>`, colors);
}

/** Runs one test file: loads it (collecting its tests), then executes them. */
async function runFile(
    path: string,
    first: boolean,
    last: boolean,
    concurrent: boolean,
    repeat: number,
    repeats: number,
    cwd: string,
    preloads: readonly string[],
): Promise<boolean> {
    const title = relative(cwd, path);
    const colors = state.colors;
    // Under GitHub Actions each file's output is a collapsible group.
    const prefix = state.githubWorkspace !== undefined ? "::group::" : "";
    const header =
        repeats > 1
            ? prettyFmt(`<r>\n${prefix}${title}: <d>(run #${repeat + 1})<r>\n`, colors)
            : prettyFmt(`<r>\n${prefix}${title}:\n`, colors);
    if (reporter.dots || reporter.onlyFailures) reporter.pendingHeader = header;
    else writeErr(header);
    // An `--isolate` worker runs the preloads after the header, as Bun does for each file.
    await runPreloads(preloads);

    const file = new FileRun(path, concurrent, first, last);
    const execution = new FileExecution(file);
    runner.file = file;
    state.file = path;
    setCurrentExecution(execution);
    clearSourceCache();
    process.argv = [process.execPath, path];
    let loaded = true;
    try {
        // The test file is chosen at run time.
        await import(path);
    } catch (error) {
        loaded = false;
        printUncaught(error, true, undefined);
    }
    // Tests start once top-level `mock.module()` calls with an async factory have patched
    // their modules.
    while (loaded && hasPendingModulePatches()) {
        const { promise, resolve } = Promise.withResolvers<void>();
        real.setImmediate(resolve);
        await promise;
    }
    if (repeat === 0) summary.files++;
    if (!loaded) {
        summary.fail++;
        if (reporter.bail !== 0 && summary.fail === reporter.bail) reporter.onBail?.();
        finishFile();
        return false;
    }
    execution.addResult({ kind: "start" });
    // Start from a task of its own: the runner drains microtasks around each test, which it
    // cannot do from inside this async function's own microtask.
    real.setImmediate(() => execution.run());
    await execution.done;
    if (state.githubWorkspace !== undefined) writeErr(prettyFmt("<r>\n::endgroup::\n", colors));
    finishFile();
    return true;
}

function finishFile(): void {
    runner.file = undefined;
    state.file = undefined;
    state.test = undefined;
    setCurrentExecution(undefined);
    endMockFile();
}

/** Loads the preloads from bunfig and the command line; a failure is reported and exits. */
async function runPreloads(preloads: readonly string[]): Promise<void> {
    if (preloads.length === 0) return;
    runner.inPreload = true;
    try {
        // Preloads are chosen at run time.
        for (const preload of preloads) await import(preload);
    } catch (error) {
        writeErr(formatError(error, state.colors, { hiddenRoot: reporter.hiddenRoot }));
        exitNow(1);
    } finally {
        runner.inPreload = false;
    }
}

/** Set in the environment of an `--isolate` worker: its `WorkerSpec` as JSON. */
const WORKER_VARIABLE = "X2_BUN_TEST_WORKER";

/** What an `--isolate` worker is told: the file it runs (taken as selected, without
 * rediscovery), where to write its results, and whether to record JUnit cases. */
interface WorkerSpec {
    readonly file: string;
    readonly out: string;
    readonly junit: boolean;
}

/** Takes the worker spec out of the environment, the native one too, so a test that runs
 * `x2 test` itself starts an ordinary run instead of reporting to this worker's runner. */
function takeWorkerSpec(): WorkerSpec | undefined {
    const text = process.env[WORKER_VARIABLE];
    if (text === undefined) return undefined;
    delete process.env[WORKER_VARIABLE];
    const key = builtins.bytes(WORKER_VARIABLE, "ascii");
    if (operator.contains(posix.environ, key)) operator.delitem(posix.environ, key);
    posix.unsetenv(WORKER_VARIABLE);
    return JSON.parse(text);
}

/** What an `--isolate` worker reports for its file. */
interface WorkerResult {
    readonly summary: typeof summary;
    readonly snapshots: { total: number; passed: number; failed: number; added: number };
    readonly snapshotsWritten: boolean;
    readonly skips: string;
    readonly todos: string;
    readonly failures: string;
    readonly junit: readonly JunitCase[];
    /** Milliseconds from the file's first JUnit case to the end of its run. */
    readonly junitElapsedMs: number;
    readonly bailed: boolean;
}

/** The arguments an `--isolate` worker gets: this run's flags without the ones the runner
 * itself acts on (file selection, ordering, reporters, `--bail`, `--isolate`). */
function workerArguments(argv: readonly string[]): string[] {
    const dropped = new Set([
        "--isolate",
        "--no-isolate",
        "--bail",
        "--reporter",
        "--reporter-outfile",
        "--randomize",
        "--seed",
        "--shard",
        "--path-ignore-patterns",
        "--cwd",
        "--dots",
        "--only-failures",
    ]);
    const out: string[] = [];
    for (let i = 0; i < argv.length; i++) {
        const arg = argv[i];
        if (arg === "--") break;
        if (!arg.startsWith("-") || arg === "-") continue;
        const eq = arg.indexOf("=");
        const name = ALIASES[eq >= 0 ? arg.slice(0, eq) : arg] ?? (eq >= 0 ? arg.slice(0, eq) : arg);
        const kind = VALUE_FLAGS[name];
        const takesNext = eq < 0 && (kind === "required" || kind === "multiple" || (kind === "optional" && /^\d+$/.test(argv[i + 1] ?? "")));
        if (dropped.has(name)) {
            if (takesNext) i++;
            continue;
        }
        out.push(arg);
        if (takesNext && i + 1 < argv.length) out.push(argv[++i]);
    }
    return out;
}

/** `bun test`'s `exec`: `argv` are the arguments after `test`. Never returns. */
export async function main(argv: readonly string[]): Promise<never> {
    const worker = takeWorkerSpec();
    // `bun test` never reports tsconfig problems, and resolves `@jest/globals` and `vitest`
    // to `bun:test`.
    modules.setTsconfigDiagnostics(false);
    testNative.setBunTestAliases(true);
    const env = process.env as Record<string, string | undefined>;
    const { flags, positionals } = parseArguments(argv);
    const cwdFlag = flags.get("--cwd")?.at(-1);
    if (cwdFlag !== undefined) process.chdir(cwdFlag);
    const cwd = process.cwd();

    state.colors = colorsFor(2, env);
    state.agent = isAiAgent(env);
    state.ci = isCi(env);
    if (envFlag(env.GITHUB_ACTIONS) && !state.agent) state.githubWorkspace = env.GITHUB_WORKSPACE ?? cwd;
    const stdoutColors = colorsFor(1, env);

    if (worker === undefined) {
        process.stdout.write(prettyFmt(`<r><b>bun test <r><d>v${VERSION_WITH_SHA}<r>\n`, stdoutColors));
    }

    const options: Options = {
        positionals,
        preloads: [],
        configPath: flags.get("--config")?.at(-1),
        root: undefined,
        timeout: 5000,
        updateSnapshots: false,
        rerunEach: 0,
        retry: 0,
        todo: false,
        only: false,
        passWithNoTests: false,
        concurrent: false,
        randomize: false,
        seed: undefined,
        bail: 0,
        namePattern: undefined,
        reporter: undefined,
        reporterOutfile: undefined,
        dots: false,
        onlyFailures: false,
        maxConcurrency: 20,
        pathIgnorePatterns: [],
        shard: undefined,
        concurrentTestGlob: undefined,
        isolate: false,
    };
    readBunfig(options, cwd);
    applyFlags(options, flags, cwd);

    if (env.NODE_ENV === undefined) process.env.NODE_ENV = "test";
    if (env.TZ === undefined) process.env.TZ = "Etc/UTC";

    runner.active = true;
    runner.only = options.only;
    runner.runTodo = options.todo;
    runner.filter = options.namePattern === undefined ? undefined : new RegExp(options.namePattern);
    runner.defaultTimeout = options.timeout;
    runner.retry = options.retry;
    runner.concurrent = options.concurrent;
    runner.maxConcurrency = options.maxConcurrency;
    runner.ci = state.ci;
    state.updateSnapshots = options.updateSnapshots;
    reporter.dots = options.dots;
    reporter.onlyFailures = options.onlyFailures || state.agent;
    reporter.bail = options.bail;
    const junit = options.reporter === "junit" && worker === undefined ? writeJunit(options.reporterOutfile as string) : undefined;
    const junitCases: JunitCase[] = [];
    let junitStartedMs: number | undefined;
    if (junit !== undefined) reporter.onTestCase = report => junit.record(junitCase(report, cwd));
    else if (worker?.junit) {
        reporter.onTestCase = report => {
            junitStartedMs ??= real.performanceNow();
            junitCases.push(junitCase(report, cwd));
        };
    }
    runner.captureLines = junit !== undefined || worker?.junit === true;
    // When the library loads from source files (X2_TS_LIB), its frames carry file paths.
    const self = String(import.meta.url);
    const suffix = "/internal/bun/test/cli.ts";
    if (self.endsWith(suffix)) {
        reporter.hiddenRoot = self.slice(0, -suffix.length);
        runner.hiddenRoot = reporter.hiddenRoot;
    }

    const seed = options.randomize ? (options.seed ?? Math.floor(Math.random() * 4294967296)) : 0;
    runner.randomizeSeed = options.randomize ? seed : undefined;

    const printSummaryLine = () => {
        const tests = summary.fail + summary.pass + summary.skip + summary.todo;
        writeErr(
            prettyFmt(
                `Ran ${tests} test${tests === 1 ? "" : "s"} across ${summary.files} file${summary.files === 1 ? "" : "s"}. `,
                state.colors,
            ),
        );
        writeErr(startEnd(state.colors));
    };
    const finishWorker = (bailed: boolean): never => {
        const spec = worker as WorkerSpec;
        summary.expectations += state.expectCalls;
        state.expectCalls = 0;
        const snapshotsWritten = bailed || flushSnapshots();
        const result: WorkerResult = {
            summary,
            snapshots: snapshotCounts(),
            snapshotsWritten,
            skips: reporter.skips,
            todos: reporter.todos,
            failures: reporter.failures,
            junit: junitCases,
            junitElapsedMs: junitStartedMs === undefined ? 0 : real.performanceNow() - junitStartedMs,
            bailed,
        };
        writeFileSync(spec.out, JSON.stringify(result));
        exitNow(0);
    };
    reporter.onBail = () => {
        if (worker !== undefined) finishWorker(true);
        printSummaryLine();
        writeErr(prettyFmt(`\nBailed out after ${options.bail} failure${options.bail === 1 ? "" : "s"}<r>\n`, state.colors));
        junit?.write();
        exitNow(1);
    };

    process.on("uncaughtException", (error: Dynamic) => onGlobalError(error, true));
    process.on("unhandledRejection", (reason: Dynamic) => onGlobalError(reason, false));

    const { files: allFiles, searched, missingPath, missingRoot } =
        worker !== undefined
            ? { files: [worker.file], searched: 1, missingPath: undefined, missingRoot: undefined }
            : findTestFiles(options, cwd);
    if (missingPath !== undefined) {
        writeErr(
            state.agent
                ? prettyFmt(`Test filter <b>${quoted(missingPath)}<r> had no matches in --cwd=${quoted(cwd)}\n`, state.colors)
                : prettyFmt(`Test filter <b>${quoted(missingPath)}<r> had no matches\n`, state.colors),
        );
        exitNow(1);
    }
    if (missingRoot !== undefined) {
        writeErr(
            state.agent
                ? prettyFmt(
                      `<red>Failed to scan non-existent root directory for tests:<r> ${quoted(missingRoot)} in --cwd=${quoted(cwd)}\n`,
                      state.colors,
                  )
                : prettyFmt(`<red>Failed to scan non-existent root directory for tests:<r> ${quoted(missingRoot)}\n`, state.colors),
        );
        exitNow(1);
    }

    let files = allFiles;
    let passWithNoTestsFromFilter = false;
    if (options.shard !== undefined && files.length > 0) {
        const { index, count } = options.shard;
        const sorted = [...files].sort();
        const selected = sorted.filter((_, i) => i % count === index - 1);
        writeErr(
            prettyFmt(
                `<r><d>--shard=${index}/${count}:<r> running ${selected.length}/${sorted.length} test file${sorted.length === 1 ? "" : "s"}\n`,
                state.colors,
            ),
        );
        if (selected.length === 0) passWithNoTestsFromFilter = true;
        files = selected;
    }
    if (options.randomize && files.length > 1) {
        const prng = new Prng(BigInt(seed));
        for (let i = files.length - 1; i > 0; i--) {
            const j = Number((prng.nextU64() * BigInt(i + 1)) >> 64n);
            [files[i], files[j]] = [files[j], files[i]];
        }
    }

    // Under `--isolate` the preloads run in each worker, not in the runner.
    if (!options.isolate) await runPreloads(options.preloads);

    for (const name of INJECTED_GLOBALS) {
        if (!(name in globalThis)) {
            Object.defineProperty(globalThis, name, { value: (testModule as Dynamic)[name], writable: true, configurable: true, enumerable: false });
        }
    }

    const snapshots = { total: 0, passed: 0, failed: 0, added: 0 };
    let snapshotsWritten = true;
    if (options.isolate && worker === undefined) {
        // `--isolate`: each file runs in a process of its own, so no global, module or handle
        // of one file reaches the next; the workers' results are summed here.
        const scratch = `${tmpdir()}/x2-test-isolate-${process.pid}-${Date.now()}`;
        mkdirSync(scratch, { recursive: true });
        const base = workerArguments(argv);
        if (options.randomize) base.push(`--seed=${seed}`);
        let bailed = false;
        try {
            for (const path of files) {
                const out = `${scratch}/result.json`;
                const args = ["test", ...base];
                if (options.bail !== 0) args.push(`--bail=${options.bail - summary.fail}`);
                if (reporter.dots) args.push("--dots");
                if (options.onlyFailures) args.push("--only-failures");
                rmSync(out, { force: true });
                beforePrint();
                const spec: WorkerSpec = { file: path, out, junit: junit !== undefined };
                spawnSync(process.execPath, args, {
                    stdio: "inherit",
                    env: { ...process.env, [WORKER_VARIABLE]: JSON.stringify(spec) },
                });
                let result: WorkerResult;
                try {
                    result = JSON.parse(readFileSync(out, "utf8"));
                } catch {
                    // The worker died before reporting: its file counts as failed to load.
                    summary.files++;
                    summary.fail++;
                    if (reporter.bail !== 0 && summary.fail >= reporter.bail) {
                        bailed = true;
                        break;
                    }
                    continue;
                }
                for (const key of Object.keys(summary) as (keyof typeof summary)[]) summary[key] += result.summary[key];
                snapshots.total += result.snapshots.total;
                snapshots.passed += result.snapshots.passed;
                snapshots.failed += result.snapshots.failed;
                snapshots.added += result.snapshots.added;
                snapshotsWritten &&= result.snapshotsWritten;
                reporter.skips += result.skips;
                reporter.todos += result.todos;
                reporter.failures += result.failures;
                for (const record of result.junit) junit?.record(record);
                if (result.junit.length > 0) junit?.endFile(result.junitElapsedMs);
                if (result.bailed) {
                    bailed = true;
                    break;
                }
            }
        } finally {
            rmSync(scratch, { recursive: true, force: true });
        }
        // `onBail` exits, so it runs once the scratch directory is gone.
        if (bailed) reporter.onBail?.();
    }

    const concurrentGlobs = options.concurrentTestGlob?.map(globToRegExp);
    const repeats = Math.max(1, options.rerunEach);
    for (let i = 0; i < (options.isolate && worker === undefined ? 0 : files.length); i++) {
        const path = files[i];
        const rel = relative(cwd, path);
        const concurrent = concurrentGlobs?.some(glob => glob.test(rel) || glob.test(path)) ?? false;
        for (let repeat = 0; repeat < repeats; repeat++) {
            if (repeat > 0) {
                delete sys.modules[path];
                resetSnapshotCounts();
            }
            const preloads = worker !== undefined && repeat === 0 ? options.preloads : [];
            const ok = await runFile(path, i === 0, i === files.length - 1, concurrent, repeat, repeats, cwd, preloads);
            if (!ok) break;
        }
        runner.timeoutOverride = -1;
    }

    if (worker !== undefined) finishWorker(false);
    summary.expectations += state.expectCalls;
    snapshotsWritten &&= flushSnapshots();
    {
        const own = snapshotCounts();
        snapshots.total += own.total;
        snapshots.passed += own.passed;
        snapshots.failed += own.failed;
        snapshots.added += own.added;
    }
    if (summary.pass > 20 && !state.agent && !reporter.dots && !reporter.onlyFailures) {
        if (summary.skip > 0) {
            writeErr(prettyFmt(`\n<r><d>${summary.skip} tests skipped:<r>\n`, state.colors));
            writeErr(reporter.skips);
        }
        if (summary.todo > 0) {
            if (summary.skip > 0) writeErr("\n");
            writeErr(prettyFmt(`\n<r><d>${summary.todo} tests todo:<r>\n`, state.colors));
            writeErr(reporter.todos);
        }
        if (summary.fail > 0) {
            if (summary.skip > 0 || summary.todo > 0) writeErr("\n");
            writeErr(prettyFmt(`\n<r><d>${summary.fail} tests failed:<r>\n`, state.colors));
            writeErr(reporter.failures);
        }
    }

    const colors = state.colors;
    let failedToFindTests = false;
    if (files.length === 0 && !passWithNoTestsFromFilter) {
        failedToFindTests = true;
        if (positionals.length === 0) {
            if (state.agent) {
                writeErr(
                    prettyFmt(
                        `<r><red>error<r><d>:<r> 0 test files matching **{.test,.spec,_test_,_spec_}.{js,ts,jsx,tsx} in --cwd=${quoted(cwd)}\n`,
                        colors,
                    ),
                );
            } else {
                writeErr(
                    prettyFmt(
                        '<yellow>No tests found!<r>\n\nTests need ".test", "_test_", ".spec" or "_spec_" in the filename <d>(ex: "MyApp.test.ts")<r>\n\n',
                        colors,
                    ),
                );
            }
        } else {
            writeErr(
                state.agent
                    ? prettyFmt(`<yellow>The following filters did not match any test files in --cwd=${quoted(cwd)}:<r>\n`, colors)
                    : prettyFmt("<yellow>The following filters did not match any test files:<r>\n", colors),
            );
            let fileLike: string | undefined;
            for (const filter of positionals) {
                writeErr(` ${filter}`);
                if (fileLike === undefined && /\.(ts|tsx|js|jsx)$/.test(filter)) fileLike = filter;
            }
            if (searched > 0) {
                writeErr(prettyFmt(`\n${searched} files were searched `, colors));
                writeErr(startEnd(colors));
            }
            writeErr(
                prettyFmt(
                    '\n\n<blue>note<r><d>:<r> Tests need ".test", "_test_", ".spec" or "_spec_" in the filename <d>(ex: "MyApp.test.ts")<r>\n',
                    colors,
                ),
            );
            if (fileLike !== undefined) {
                writeErr(
                    prettyFmt(
                        `<blue>note<r><d>:<r> To treat the "${fileLike}" filter as a path, run "bun test ./${fileLike}"<r>\n`,
                        colors,
                    ),
                );
            }
        }
        if (!state.agent) writeErr(prettyFmt("\nLearn more about bun test: <magenta>https://bun.com/docs/cli/test<r>", colors));
    } else {
        writeErr("\n");
        const labelFilteredAll =
            summary.skippedBecauseLabel > 0 &&
            summary.pass + summary.skip + summary.todo + summary.fail + summary.expectations === 0 &&
            summary.unhandledErrors === 0;
        if (!labelFilteredAll) {
            const indent = reporter.dots ? "" : " ";
            if (reporter.dots) writeErr("\n");
            if (options.randomize) writeErr(prettyFmt(`${indent}<r>--seed=${seed}<r>\n`, colors));
            if (summary.pass > 0) writeErr(prettyFmt("<r><green>", colors));
            writeErr(prettyFmt(`${indent}${String(summary.pass).padStart(1)} pass<r>\n`, colors));
            if (summary.skip > 0) writeErr(prettyFmt(`${indent}<r><yellow>${summary.skip} skip<r>\n`, colors));
            else if (summary.skippedBecauseLabel > 0) {
                writeErr(prettyFmt(`${indent}<r><d>${summary.skippedBecauseLabel} filtered out<r>\n`, colors));
            }
            if (summary.todo > 0) writeErr(prettyFmt(`${indent}<r><magenta>${summary.todo} todo<r>\n`, colors));
            writeErr(prettyFmt(summary.fail > 0 ? "<r><red>" : "<r><d>", colors));
            writeErr(prettyFmt(`${indent}${summary.fail} fail<r>\n`, colors));
            if (summary.unhandledErrors > 0) {
                writeErr(
                    prettyFmt(
                        `${indent}<r><red>${summary.unhandledErrors} error${summary.unhandledErrors > 1 ? "s" : ""}<r>\n`,
                        colors,
                    ),
                );
            }
            let printExpectCalls = summary.expectations > 0;
            if (snapshots.total > 0) {
                if (printExpectCalls && snapshots.added === 0 && snapshots.failed === 0) {
                    printExpectCalls = false;
                    writeErr(prettyFmt(`${indent}${snapshots.total} snapshots, ${summary.expectations} expect() calls`, colors));
                } else {
                    writeErr(prettyFmt("<d>snapshots:<r> ", colors));
                    let first = true;
                    if (snapshots.passed > 0) {
                        writeErr(prettyFmt(`<d>${snapshots.passed} passed<r>`, colors));
                        first = false;
                    }
                    if (snapshots.added > 0) {
                        writeErr(prettyFmt(first ? `<b>+${snapshots.added} added<r>` : `<b>, ${snapshots.added} added<r>`, colors));
                        first = false;
                    }
                    if (snapshots.failed > 0) {
                        writeErr(
                            prettyFmt(first ? `<red>${snapshots.failed} failed<r>` : `, <red>${snapshots.failed} failed<r>`, colors),
                        );
                    }
                }
                writeErr("\n");
            }
            if (printExpectCalls) writeErr(prettyFmt(`${indent}${summary.expectations} expect() calls\n`, colors));
            printSummaryLine();
        } else {
            writeErr(
                prettyFmt(
                    `<red>error<r><d>:<r> regex <b>${quoted(options.namePattern as string)}<r> matched 0 tests. Searched ${summary.files} file${summary.files === 1 ? "" : "s"} (skipping ${summary.skippedBecauseLabel} test${summary.skippedBecauseLabel === 1 ? "" : "s"}) `,
                    colors,
                ),
            );
            writeErr(startEnd(colors));
        }
    }
    writeErr("\n");
    junit?.write();

    const labelFilteredAll =
        summary.skippedBecauseLabel > 0 &&
        summary.pass + summary.skip + summary.todo + summary.fail + summary.expectations === 0;
    const failOnNoTests = !options.passWithNoTests && (failedToFindTests || labelFilteredAll);
    const code = failOnNoTests || summary.fail > 0 || !snapshotsWritten || summary.unhandledErrors > 0 ? 1 : 0;
    exitNow(code);
}
