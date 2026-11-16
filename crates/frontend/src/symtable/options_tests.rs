//! CPython 3.14.6 compile-flag and asynchronous-error regressions.

use crate::ast::Mode;
use crate::dump::write_symtable;
use crate::parse::parse;
use crate::scope::{ScopeFlags, ScopeId, ScopeKind};

use super::{SymtableOptions, build, build_with_options};

#[test]
fn module_coroutine_flags_match_compile_with_allow_top_level_await() {
    // compile(source, ..., flags=ast.PyCF_ALLOW_TOP_LEVEL_AWAIT,
    //         dont_inherit=True).co_flags is 128 exactly for these true cases.
    let cases = [
        ("await f()\n", Mode::Module, true),
        ("async for x in y: pass\n", Mode::Module, true),
        ("async with x: pass\n", Mode::Module, true),
        ("[x async for x in y]\n", Mode::Module, true),
        ("{x async for x in y}\n", Mode::Module, true),
        ("{x:x async for x in y}\n", Mode::Module, true),
        ("[await f(x) for x in y]\n", Mode::Module, true),
        ("[[x async for x in y] for z in data]\n", Mode::Module, true),
        (
            "[[await f(x) for x in y] for z in data]\n",
            Mode::Module,
            true,
        ),
        ("[x for x in (await f())]\n", Mode::Module, true),
        ("[x for x in data if await f(x)]\n", Mode::Module, true),
        ("[x async for x in y for z in data]\n", Mode::Module, true),
        ("(x async for x in y)\n", Mode::Module, false),
        ("(await f(x) for x in y)\n", Mode::Module, false),
        ("[z for z in (x async for x in y)]\n", Mode::Module, false),
        ("class C:\n xs=(x async for x in y)\n", Mode::Module, false),
        (
            "def f():\n return (x async for x in y)\n",
            Mode::Module,
            false,
        ),
        ("lambda: (x async for x in y)\n", Mode::Module, false),
        ("async def f():\n await g()\n", Mode::Module, false),
        ("pass\n", Mode::Module, false),
        ("await f()", Mode::Expression, true),
        ("(x async for x in y)", Mode::Expression, false),
        ("await f()\n", Mode::Interactive, true),
    ];
    let options = SymtableOptions {
        top_level_await: true,
        ..SymtableOptions::default()
    };
    for (source, mode, coroutine) in cases {
        let mut ast = parse(source, mode).expect("CPython accepts this source as an AST");
        let table =
            build_with_options(&mut ast, options).expect("CPython accepts these compile flags");
        assert_eq!(
            table[ScopeId::MODULE].flags.contains(ScopeFlags::COROUTINE),
            coroutine,
            "source: {source}",
        );
    }
}

#[test]
fn asynchronous_error_messages_match_compile_in_nested_scopes() {
    // Each message and line below was observed with compile(...,
    // dont_inherit=True), both with and without PyCF_ALLOW_TOP_LEVEL_AWAIT.
    let cases = [
        ("class C:\n await f()\n", 2, "'await' outside function"),
        (
            "def f():\n await g()\n",
            2,
            "'await' outside async function",
        ),
        ("lambda: await f()\n", 1, "'await' outside async function"),
        (
            "class C:\n async for x in y: pass\n",
            2,
            "'async for' outside async function",
        ),
        (
            "class C:\n async with x: pass\n",
            2,
            "'async with' outside async function",
        ),
        (
            "def f():\n async for x in y: pass\n",
            2,
            "'async for' outside async function",
        ),
        (
            "def f():\n async with x: pass\n",
            2,
            "'async with' outside async function",
        ),
        (
            "class C:\n xs=[x async for x in y]\n",
            2,
            "asynchronous comprehension outside of an asynchronous function",
        ),
        (
            "def f():\n return [x async for x in y]\n",
            2,
            "asynchronous comprehension outside of an asynchronous function",
        ),
        (
            "lambda: [x async for x in y]\n",
            1,
            "asynchronous comprehension outside of an asynchronous function",
        ),
        (
            "[lambda: await f() for x in y]\n",
            1,
            "'await' outside async function",
        ),
    ];
    for options in [
        SymtableOptions::default(),
        SymtableOptions {
            top_level_await: true,
            ..SymtableOptions::default()
        },
    ] {
        for (source, line, message) in cases {
            assert_error(source, options, line, message);
        }
    }
}

#[test]
fn asynchronous_error_messages_match_compile_without_module_option() {
    let cases = [
        ("await f()\n", "'await' outside function"),
        (
            "async for x in y: pass\n",
            "'async for' outside async function",
        ),
        (
            "async with x: pass\n",
            "'async with' outside async function",
        ),
        (
            "[x async for x in y]\n",
            "asynchronous comprehension outside of an asynchronous function",
        ),
        (
            "[await f(x) for x in y]\n",
            "asynchronous comprehension outside of an asynchronous function",
        ),
        (
            "[[x async for x in y] for z in data]\n",
            "asynchronous comprehension outside of an asynchronous function",
        ),
    ];
    for (source, message) in cases {
        assert_error(source, SymtableOptions::default(), 1, message);
    }
}

fn assert_error(source: &str, options: SymtableOptions, line: u32, message: &str) {
    let mut ast = parse(source, Mode::Module).expect("CPython accepts this source as an AST");
    let error =
        build_with_options(&mut ast, options).expect_err("CPython rejects this scope context");
    assert_eq!(error.line, line, "source: {source}");
    assert_eq!(&*error.message, message, "source: {source}");
}

#[test]
fn inherited_future_annotations_is_ored_with_source_future_import() {
    let plain = "x: T\ndef f(x: T)->U: pass\nclass C:\n y:T\n";
    let future = "from __future__ import annotations\nx: T\ndef f(x: T)->U: pass\nclass C:\n y:T\n";
    for (source, options, visible_annotations) in [
        (plain, SymtableOptions::default(), 3),
        (future, SymtableOptions::default(), 0),
        (
            plain,
            SymtableOptions {
                future_annotations: true,
                ..SymtableOptions::default()
            },
            0,
        ),
        (
            future,
            SymtableOptions {
                future_annotations: true,
                ..SymtableOptions::default()
            },
            0,
        ),
    ] {
        let mut ast = parse(source, Mode::Module).expect("valid annotated source");
        let table = build_with_options(&mut ast, options).expect("valid annotation options");
        let count = table
            .scopes
            .iter()
            .flat_map(|scope| &scope.children)
            .filter(|&&id| table[id].kind == ScopeKind::Annotation)
            .count();
        assert_eq!(count, visible_annotations);
    }
}

#[test]
fn default_entry_point_preserves_scope_dump_and_coroutine_flags() {
    let source = "from __future__ import annotations\ndef f(x: T)->U: pass\n(x async for x in y)\n";
    let mut ast = parse(source, Mode::Module).expect("valid default source");
    let default = build(&mut ast).expect("default symbol analysis succeeds");
    let explicit = build_with_options(&mut ast, SymtableOptions::default())
        .expect("explicit default options succeed");
    assert_eq!(
        write_symtable(&ast, &default),
        write_symtable(&ast, &explicit),
    );
    assert_eq!(
        default[ScopeId::MODULE].flags,
        explicit[ScopeId::MODULE].flags
    );
    assert!(
        !default[ScopeId::MODULE]
            .flags
            .contains(ScopeFlags::COROUTINE)
    );
}
