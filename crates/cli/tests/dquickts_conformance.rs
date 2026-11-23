//! The dquickts (`QuickJS`) conformance tests, ported from `tests/` at dquickts commit
//! 6a051e88d97c, run through the `x2` binary. The fixtures are in
//! `tests/data/dquickts/upstream/` under the upstream MIT license (`upstream/LICENSE`). Each
//! fixture's first lines name its upstream file and functions and list every change.
//!
//! Upstream runs `test_typescript.ts`, `test_using.js`, `test_language.js`, `test_builtin.js`,
//! `test_closure.js` and `test_loop.js` as one program each, and `std.evalScript` checks single
//! sources. Here each upstream test function, or a group of related functions, is a separate
//! module that ends by printing `ok`. Each module runs with the interpreter alone and again with
//! the tracing JIT. An `assertSyntaxError` source is written to a file of its own; it must fail
//! to compile with a `SyntaxError` and no traceback. `test_bigint.js` runs unchanged.
//!
//! The selected upstream files are ported except for these host-specific cases:
//! - Script goal. x2 compiles every file as a strict module and has no entry point for
//!   sloppy scripts. Not ported: `test_closure.js` `test_with`; `test_language.js`
//!   `test_argument_scope`, `test_global_var_opt`, the non-strict cases of
//!   `test_function_expr_name`, the `with` statement of `test_labels` and `01.a` in
//!   `test_number_literals`; `test_loop.js` `for (var k = 2 in ...)` in `test_for_in`;
//!   `test_using.js` `"using x = null;"` and `"(function () { using await = null; using yield =
//!   null; return 1; })()"`; `test_typescript.ts` `"using x: Disposable = null;"`.
//! - qjs reference counting. These tests have no portable assertion: `test_builtin.js`
//!   `test_weak_map` and `test_weak_map_cycles` (no assertion, only a `std.gc()` crash
//!   regression), `test_weak_ref` (asserts `deref()` is `undefined` right after the last
//!   reference is dropped, which contradicts `KeepDuringJob`) and `test_finalization_registry`.
//! - qjs `Error.prototype.stack` positions: `test_builtin.js` `test_line_column_numbers` and the
//!   two `assert_json_error` cases of `test_json`.
//!
//! Implemented fixtures are the default regression suite. Remaining portable fixtures are
//! individually named ignored tests with a recorded blocker. Use `-- --include-ignored` to
//! run the entire port and see the current failures without dropping any upstream checks.
//!
//! Cases that need direct or indirect `eval` or the `Function` constructor are in `eval/`
//! (`eval_and_function_constructor`), so the other partitions do not depend on them.
//! `focused/` holds x2-authored `using` fixtures; they are not from upstream.
//! `ts_wasm_e2e`'s `dquickts_language_fixtures` runs a subset of these fixtures.

mod support;

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;

/// Every fixture runs with the interpreter alone and with the tracing JIT.
const MODES: [&[&str]; 2] = [
    &["--jit=off", "--baseline=off"],
    &["--jit=on", "--jit-hotloop=4"],
];

/// Distinguishes scratch directories of tests running in parallel in one process.
static COUNTER: AtomicUsize = AtomicUsize::new(0);

/// A fresh directory for one test's files, removed on drop.
struct Scratch {
    dir: PathBuf,
}

impl Scratch {
    fn new(name: &str) -> Self {
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("x2_dquickts_{name}_{}_{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create the scratch directory");
        Self { dir }
    }

    /// Writes `contents` to `name` inside the directory and returns its path.
    fn write(&self, name: &str, contents: &str) -> PathBuf {
        let path = self.dir.join(name);
        std::fs::write(&path, contents).expect("write a scratch file");
        path
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn upstream() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/dquickts/upstream")
}

/// Runs `x2 <flags> <script>` with deterministic hashing, inside the script's directory.
fn run(flags: &[&str], script: &Path) -> Output {
    Command::new(support::x2())
        .args(flags)
        .arg(script)
        .current_dir(script.parent().expect("script directory"))
        .env("PYTHONHASHSEED", "0")
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .output()
        .expect("run x2")
}

/// The exit status and the last lines of both streams, for a failure report.
fn describe(output: &Output) -> String {
    fn tail(bytes: &[u8]) -> String {
        let text = String::from_utf8_lossy(bytes);
        let lines: Vec<&str> = text.lines().collect();
        lines[lines.len().saturating_sub(12)..].join("\n")
    }
    format!(
        "{:?}\n  stdout:\n{}\n  stderr:\n{}",
        output.status,
        tail(&output.stdout),
        tail(&output.stderr)
    )
}

/// `f` over `items` on a few threads; the results keep the order of `items`.
fn parallel<T: Sync, R: Send>(items: &[T], f: impl Fn(&T) -> R + Sync) -> Vec<R> {
    let next = AtomicUsize::new(0);
    let workers = thread::available_parallelism().map_or(4, |n| n.get().min(8));
    let mut results: Vec<(usize, R)> = thread::scope(|scope| {
        let handles: Vec<_> = (0..workers)
            .map(|_| {
                scope.spawn(|| {
                    let mut done = Vec::new();
                    loop {
                        let i = next.fetch_add(1, Ordering::Relaxed);
                        let Some(item) = items.get(i) else { break done };
                        done.push((i, f(item)));
                    }
                })
            })
            .collect();
        handles
            .into_iter()
            .flat_map(|h| h.join().expect("worker thread"))
            .collect()
    });
    results.sort_by_key(|(i, _)| *i);
    results.into_iter().map(|(_, r)| r).collect()
}

/// Panics with every failure, so that one run reports a whole partition.
fn report(what: &str, total: usize, failures: &[String]) {
    assert!(
        failures.is_empty(),
        "{} of {total} {what} failed:\n\n{}",
        failures.len(),
        failures.join("\n\n")
    );
}

/// What a fixture's successful run looks like.
#[derive(Clone, Copy)]
enum Expect {
    /// Exits with status 0 and prints `ok` last: the end of the module ran.
    Ok,
    /// Exits with status 0 (an unchanged synchronous upstream file prints nothing).
    Exit0,
}

/// Runs each fixture (relative to `upstream/`) in every mode.
fn run_fixtures(fixtures: &[&str], expect: Expect) {
    let root = upstream();
    for rel in fixtures {
        assert!(root.join(rel).is_file(), "missing fixture {rel}");
    }
    let jobs: Vec<(&str, &[&str])> = fixtures
        .iter()
        .flat_map(|rel| MODES.iter().map(move |flags| (*rel, *flags)))
        .collect();
    let failures: Vec<String> = parallel(&jobs, |&(rel, flags)| {
        let output = run(flags, &root.join(rel));
        let printed_ok = String::from_utf8_lossy(&output.stdout).lines().last() == Some("ok");
        let passed = output.status.success() && (matches!(expect, Expect::Exit0) || printed_ok);
        (!passed).then(|| format!("{rel} {flags:?}: {}", describe(&output)))
    })
    .into_iter()
    .flatten()
    .collect();
    report("fixture runs", jobs.len(), &failures);
}

/// One upstream source that must not compile.
struct Rejected {
    /// The upstream file and function the source comes from.
    origin: &'static str,
    /// The extension of the file it is compiled from: `ts` or `js`.
    ext: &'static str,
    source: String,
}

fn rejected(origin: &'static str, ext: &'static str, sources: &[&str]) -> Vec<Rejected> {
    sources
        .iter()
        .map(|source| Rejected {
            origin,
            ext,
            source: (*source).to_owned(),
        })
        .collect()
}

/// Compiles each source as a file of its own: each must fail to compile with a
/// `SyntaxError`, not compile and run, nor fail at run time.
fn expect_syntax_errors(name: &str, cases: &[Rejected]) {
    let scratch = Scratch::new(name);
    let files: Vec<PathBuf> = cases
        .iter()
        .enumerate()
        .map(|(i, case)| scratch.write(&format!("case{i}.{}", case.ext), &case.source))
        .collect();
    let jobs: Vec<(&Rejected, &PathBuf)> = cases.iter().zip(&files).collect();
    let failures: Vec<String> = parallel(&jobs, |&(case, file)| {
        let output = run(&[], file);
        let stderr = String::from_utf8_lossy(&output.stderr);
        let passed = !output.status.success()
            && stderr.contains("SyntaxError")
            && !stderr.contains("Traceback");
        (!passed).then(|| {
            format!(
                "{} ({}): {:?}\n  expected a compile-time SyntaxError, got {}",
                case.origin,
                case.ext,
                case.source,
                describe(&output)
            )
        })
    })
    .into_iter()
    .flatten()
    .collect();
    report("rejected sources", cases.len(), &failures);
}

/// `test_typescript.ts`: type erasure, the type grammar, TS expressions and statements,
/// classes, parameter properties, enums, const enums and namespaces.
#[test]
fn typescript_parse_and_codegen() {
    run_fixtures(
        &[
            "ts/type-grammar.ts",
            "ts/asi-contextual-keywords.ts",
            "ts/classes.ts",
        ],
        Expect::Ok,
    );
}

/// `test_typescript.ts` `test_modules`: import elision, `.js` specifiers for `.ts` files,
/// extensionless and `.mjs` → `.mts` specifiers, cross-module enums and namespaces.
#[test]
fn typescript_modules() {
    run_fixtures(&["ts/modules.ts"], Expect::Ok);
}

/// `test_typescript.ts` `test_using`: typed `using` and `await using` declarations.
#[test]
fn typescript_using() {
    run_fixtures(&["ts/using.ts"], Expect::Ok);
}

/// The `assertSyntaxError` sources of `test_typescript.ts`, compiled as TypeScript.
#[test]
fn typescript_compile_errors() {
    let mut cases = rejected(
        "test_typescript.ts test_const_enums",
        "ts",
        &[
            "let x = 1; const enum Bad { A = x }",
            "const enum Bad { A = Math.PI }",
        ],
    );
    cases.extend(rejected(
        "test_typescript.ts test_namespaces",
        "ts",
        &["namespace N { return; }"],
    ));
    cases.extend(rejected(
        "test_typescript.ts test_rejected",
        "ts",
        &[
            "class C { m(@dec x) {} }",
            "@dec function f() {}",
            "const enum E { A = 1, B = Math.random() }",
            "enum E { A = Math.random(), B }",
            "declare function f() {}",
            "let x: = 1;",
            "function f(x: number: string) {}",
        ],
    ));
    cases.extend(rejected(
        "test_typescript.ts test_using",
        "ts",
        &[
            "function f() { using x: Disposable; }",
            "function f() { using { x }: Disposable = null; }",
            "declare using x: Disposable;",
        ],
    ));
    expect_syntax_errors("ts_errors", &cases);
}

/// `test_typescript.ts` `test_rejected`: "TypeScript syntax is not JavaScript", the
/// sources upstream evaluates with `{ typescript: false }`, here as `.js` files.
#[test]
#[ignore = "CLI has no JavaScript-only grammar yet"]
fn javascript_files_reject_typescript_syntax() {
    let cases = rejected(
        "test_typescript.ts test_rejected",
        "js",
        &[
            "let x: number = 1;",
            "enum E { A }",
            "function f<T>(x: T) {}",
            "type T = number;",
        ],
    );
    expect_syntax_errors("js_dialect", &cases);
}

/// `test_typescript.ts` `test_js_compatibility`: code valid in both languages means the same
/// as TypeScript and as JavaScript.
#[test]
fn javascript_and_typescript_agree() {
    let js = upstream().join("ts/js-compatibility.js");
    let scratch = Scratch::new("compat");
    let ts = scratch.write(
        "js-compatibility.ts",
        &std::fs::read_to_string(&js).expect("read js-compatibility.js"),
    );
    let mut outputs = Vec::new();
    for file in [&js, &ts] {
        let output = run(&[], file);
        assert!(
            output.status.success(),
            "{}: {}",
            file.display(),
            describe(&output)
        );
        outputs.push(String::from_utf8_lossy(&output.stdout).into_owned());
    }
    assert!(
        !outputs[0].trim().is_empty(),
        "js-compatibility printed nothing"
    );
    assert_eq!(
        outputs[0], outputs[1],
        "JavaScript and TypeScript results differ"
    );
}

/// `test_using.js`: `using` and `await using` scopes, loops, generators, errors, the
/// contextual keyword, `DisposableStack`, `AsyncDisposableStack`, iterator disposal and
/// `SuppressedError`.
#[test]
fn resource_management_upstream() {
    run_fixtures(
        &[
            "using/scopes.js",
            "using/loops.js",
            "using/generators.js",
            "using/await-using.js",
            "using/disposable-stack.js",
            "using/suppressed-error.js",
        ],
        Expect::Ok,
    );
}

/// x2-authored `using` fixtures: sync scopes, async disposal, exceptions, and per-iteration
/// disposal in loops hot enough for the JIT.
#[test]
fn resource_management_focused() {
    run_fixtures(
        &[
            "focused/using-sync.js",
            "focused/using-async.js",
            "focused/using-exceptions.js",
            "focused/using-loops.js",
        ],
        Expect::Ok,
    );
}

/// The `assertSyntaxError` sources of `test_using.js` `test_syntax` that keep their meaning
/// in module code.
#[test]
fn resource_management_compile_errors() {
    let cases = rejected(
        "test_using.js test_syntax",
        "js",
        &[
            "switch (1) { case 1: using x = null; }",
            "(function () { switch (1) { default: using x = null; } })",
            "(function () { if (1) using x = null; })",
            "(function () { l: using x = null; })",
            "(function () { while (0) using x = null; })",
            "(function () { for (using x in {}); })",
            "(function () { for (using x = null of []); })",
            "(function () { using x; })",
            "(function () { using x = null, y; })",
            "(function () { using x = null, [y] = []; })",
            "(function () { using x = null, { y } = {}; })",
            "(function () { using let = null; })",
            "(function () { using x = null; let x; })",
            "(function* () { using yield = null; })",
            "(function () { await using x = null; })",
            "(async function () { await\nusing x = null; })",
            "(async function () { if (1) await using x = null; })",
            "(async function () { switch (1) { case 1: await using x = null; } })",
        ],
    );
    expect_syntax_errors("using_errors", &cases);
}

/// `test_builtin.js` `test_symbol`.
#[test]
fn builtin_symbol() {
    run_fixtures(&["builtin/symbol.js"], Expect::Ok);
}

/// `test_bigint.js`, unchanged.
#[test]
fn builtin_bigint() {
    run_fixtures(&["test_bigint.js"], Expect::Exit0);
}

/// `test_builtin.js`: the other built-in objects.
#[test]
fn builtin_runtime() {
    run_fixtures(
        &[
            "builtin/property-order.js",
            "builtin/string.js",
            "builtin/string-search.js",
            "builtin/generator.js",
        ],
        Expect::Ok,
    );
}

/// `test_language.js`, `test_closure.js` and `test_loop.js`.
#[test]
fn language_runtime() {
    run_fixtures(
        &[
            "language/operators.js",
            "language/arguments.js",
            "language/regexp-skip.js",
            "language/labels.js",
            "language/function-expr-name.js",
            "language/number-literals.js",
            "closure/closures.js",
            "loop/loops.js",
        ],
        Expect::Ok,
    );
}

/// The `test_language.js` sources upstream expects `eval` to reject: `test_number_literals`
/// `0.a`, and the `test_many_bindings` redeclarations, in a small function and in one with
/// 80 bindings (hash-indexed lookups).
#[test]
fn language_compile_errors() {
    let mut cases = rejected("test_language.js test_number_literals", "js", &["0.a"]);
    let pad: String = (0..40)
        .map(|i| format!("var pv{i} = {i}; let pl{i} = {i};\n"))
        .collect();
    for error in [
        "let z; var z;",
        "let z; { var z; }",
        "const c; ",
        "let d; let d;",
    ] {
        for padding in ["", pad.as_str()] {
            cases.push(Rejected {
                origin: "test_language.js test_many_bindings",
                ext: "js",
                source: format!("(function () {{{padding}{error}}})"),
            });
        }
    }
    expect_syntax_errors("language_errors", &cases);
}

macro_rules! pending_fixture {
    ($test:ident, $file:literal, $blocker:literal) => {
        #[test]
        #[ignore = $blocker]
        fn $test() {
            run_fixtures(&[$file], Expect::Ok);
        }
    };
}

pending_fixture!(typescript_type_erasure, "ts/type-erasure.ts", "object accessors");
pending_fixture!(typescript_expressions, "ts/expressions.ts", "tagged template raw strings");
pending_fixture!(typescript_parameter_properties, "ts/parameter-properties.ts", "parameter properties initialized from a super call in an arrow");
pending_fixture!(typescript_enums, "ts/enums.ts", "earlier enum member references in computed initializers");
pending_fixture!(typescript_const_enums, "ts/const-enums.ts", "property accessors and preserved function source");
pending_fixture!(typescript_namespaces, "ts/namespaces.ts", "unqualified exports across merged namespace blocks");
pending_fixture!(using_errors, "using/errors.js", "property descriptor reflection and symbol accessors");
pending_fixture!(using_syntax, "using/syntax.js", "object accessors");
pending_fixture!(using_async_disposable_stack, "using/async-disposable-stack.js", "QuickJS Error.prepareStackTrace hook");
pending_fixture!(using_iterator_disposal, "using/iterators.js", "Iterator and AsyncIterator disposable prototypes");
pending_fixture!(builtin_function, "builtin/function.js", "Reflect.apply and bound constructors");
pending_fixture!(builtin_object, "builtin/object.js", "object accessors and descriptors");
pending_fixture!(builtin_array, "builtin/array.js", "nonconfigurable array index descriptors");
pending_fixture!(builtin_string_append, "builtin/string-append.js", "computed super methods");
pending_fixture!(builtin_math_number, "builtin/math-number.js", "Math.sumPrecise");
pending_fixture!(builtin_json, "builtin/json.js", "incomplete JSON error semantics");
pending_fixture!(builtin_date, "builtin/date.js", "missing Date");
pending_fixture!(builtin_regexp, "builtin/regexp.js", "regexp result index and descriptors");
pending_fixture!(builtin_map, "builtin/map.js", "identity keys for dict-backed JS objects");
pending_fixture!(builtin_typed_array, "builtin/typed-array.js", "typed-array property descriptor reflection");
pending_fixture!(builtin_immutable_buffer, "builtin/immutable-array-buffer.js", "immutable ArrayBuffer methods");
pending_fixture!(builtin_queue_microtask, "builtin/queue-microtask.js", "queueMicrotask arity");
pending_fixture!(builtin_base64_dom_exception, "builtin/base64-dom-exception.js", "missing btoa, atob and DOMException");
pending_fixture!(language_delete, "language/delete.js", "runtime errors for delete super properties");
pending_fixture!(language_prototype, "language/prototype.js", "function prototype objects");
pending_fixture!(language_class, "language/class.js", "computed super and accessor descriptors");
pending_fixture!(language_template, "language/template.js", "String.raw");
pending_fixture!(language_object_literal, "language/object-literal.js", "object accessors");
pending_fixture!(language_destructuring_spread, "language/destructuring-spread.js", "array length reflection");
pending_fixture!(language_parse, "language/parse.js", "this binding for parenthesized optional property calls");
pending_fixture!(language_for_in, "loop/for-in.js", "prototype mutation for exact dict objects");
pending_fixture!(language_for_in_proxy, "loop/for-in-proxy.js", "missing Proxy");

#[test]
#[ignore = "the frontend deliberately supports TypeScript import-equals in modules"]
fn typescript_rejects_import_equals() {
    expect_syntax_errors(
        "import_equals",
        &rejected("test_typescript.ts test_rejected", "ts", &["import x = require('x');"]),
    );
}

/// The upstream cases that need direct or indirect `eval` or the `Function` constructor.
#[test]
#[ignore = "direct and indirect eval and Function source compilation are not implemented"]
fn eval_and_function_constructor() {
    run_fixtures(
        &[
            "eval/ts-enum-block-scope.ts",
            "eval/ts-direct-eval-is-javascript.ts",
            "eval/using-scopes-eval.js",
            "eval/closure-arrow-function.js",
            "eval/closure-eval.js",
            "eval/language-function-expr-name.js",
            "eval/language-parse-arrow-function.js",
            "eval/language-many-bindings.js",
            "eval/builtin-eval.js",
            "eval/builtin-function-constructor.js",
            "eval/builtin-string-nul.js",
            "eval/builtin-regexp-nul.js",
            "eval/builtin-immutable-array-buffer.js",
        ],
        Expect::Ok,
    );
}
