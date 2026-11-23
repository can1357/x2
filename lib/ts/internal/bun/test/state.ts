// internal:bun/test/state — the runner state every part of `bun:test` shares: the file being
// collected or run, the running test, output colors and snapshot policy.

/** A test (or hook of a test) that is running right now. */
export interface RunningTest {
    /** Names from the outermost `describe` to the test itself. */
    readonly path: readonly string[];
    /** Absolute path of the test file. */
    readonly file: string;
    /** `expect()` calls made while this test ran. */
    expectCalls: number;
    /** `expect.assertions(n)`: the number of `expect()` calls the test must make. */
    assertions: number | undefined;
    /** `expect.hasAssertions()`: the test must make at least one `expect()` call. */
    hasAssertions: boolean;
}

export interface RunnerState {
    /** Whether output (matcher messages, diffs, the report) uses ANSI colors (Bun's
     * `Output.enable_ansi_colors_stderr`). */
    colors: boolean;
    /** Whether the run is in an AI agent session (`AGENT=1`, `CLAUDECODE`, ...): Bun's quiet
     * reporter and diff style (`Output.is_ai_agent`). */
    agent: boolean;
    /** `--update-snapshots`/`-u`: rewrite mismatching snapshots instead of failing. */
    updateSnapshots: boolean;
    /** CI mode (`CI` set and not `false`): new snapshots are not written and `.only` throws. */
    ci: boolean;
    /** Absolute path of the test file being collected or run; `undefined` outside `bun test`. */
    file: string | undefined;
    /** The running test; `undefined` between tests and while a file is collected. */
    test: RunningTest | undefined;
    /** Matcher calls made outside a running test (at a file's top level, in a describe
     * callback, in a concurrent test): Bun adds them to the summary's "expect() calls" at
     * once; a test's own calls are added when it completes. */
    expectCalls: number;
    /** Whether the process runs under `x2 test` (tests are registered and run by the runner). */
    active: boolean;
    /** Under GitHub Actions (`GITHUB_ACTIONS`, not an agent): the workspace directory that
     * `::error` annotations name files relative to; `undefined` otherwise. */
    githubWorkspace: string | undefined;
}

export const state: RunnerState = {
    colors: false,
    agent: false,
    updateSnapshots: false,
    ci: false,
    file: undefined,
    test: undefined,
    expectCalls: 0,
    active: false,
    githubWorkspace: undefined,
};
