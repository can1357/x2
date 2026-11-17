//! Exception-lowering shapes, including the tables from codegen.md §2.5.

use abi::Op;
use compiler::{CodeUnit, compile, verify};
use frontend::ast::Mode;
use frontend::parse::parse;
use frontend::symtable::build;

fn function(source: &str) -> CodeUnit {
    let mut ast = parse(source, Mode::Module).expect("source parses");
    let symbols = build(&mut ast).expect("symbol table builds");
    let mut module = compile(&ast, &symbols, "exception.py").expect("source compiles");
    verify(&module).expect("the entire code tree verifies");
    let index = module
        .children
        .iter()
        .position(|unit| &*unit.name == "f")
        .expect("function f exists");
    module.children.remove(index)
}

fn instructions(code: &CodeUnit) -> Vec<(usize, Op)> {
    let mut result = Vec::new();
    let mut pc = 0;
    while pc < code.code.len() {
        let op = code.code[pc].op().expect("valid opcode");
        assert_ne!(op, Op::WIDE, "these examples fit narrow operands");
        result.push((pc, op));
        pc += op.words();
    }
    result
}

fn assert_shape(code: &CodeUnit, expected: &[Op], regions: &[(u32, u32, u32)]) {
    assert_eq!(
        instructions(code)
            .iter()
            .map(|&(_, op)| op)
            .collect::<Vec<_>>(),
        expected
    );
    assert_eq!(
        code.exceptions
            .iter()
            .map(|entry| (entry.start, entry.end, entry.target))
            .collect::<Vec<_>>(),
        regions
    );
}

#[test]
fn try_except_else_finally_contract_example() {
    let code = function(
        "def f():\n try:\n  g()\n except E as e:\n  h(e)\n else:\n  k()\n finally:\n  z()\n",
    );
    assert_shape(
        &code,
        &[
            Op::ENTER,
            Op::NOP,
            Op::LOAD_GLOBAL,
            Op::CALL,
            Op::LOAD_GLOBAL,
            Op::CALL,
            Op::JMP,
            Op::EXC_ENTER,
            Op::LOAD_GLOBAL,
            Op::EXC_MATCH,
            Op::BR_FALSE,
            Op::MOVE,
            Op::LOAD_GLOBAL,
            Op::MOVE,
            Op::CALL,
            Op::EXC_LEAVE,
            Op::LOAD_NONE,
            Op::DELETE_LOCAL,
            Op::JMP,
            Op::LOAD_NONE,
            Op::DELETE_LOCAL,
            Op::RERAISE,
            Op::RERAISE,
            Op::EXC_LEAVE,
            Op::RERAISE,
            Op::LOAD_GLOBAL,
            Op::CALL,
            // The jump to the implicit return became a copy of it; the original, now
            // unreachable, is gone.
            Op::RETURN_NONE,
            Op::EXC_ENTER,
            Op::LOAD_GLOBAL,
            Op::CALL,
            Op::EXC_LEAVE,
            Op::RERAISE,
            Op::EXC_LEAVE,
            Op::RERAISE,
        ],
        &[
            (2, 5, 9),
            (5, 10, 32),
            (10, 14, 26),
            (14, 18, 22),
            (18, 26, 26),
            (26, 28, 32),
            (33, 36, 38),
        ],
    );
    let deletes = instructions(&code)
        .iter()
        .filter(|&&(_, op)| op == Op::DELETE_LOCAL)
        .count();
    assert_eq!(
        deletes, 2,
        "exception names are deleted on success and failure"
    );
}

#[test]
fn return_through_finally_contract_example() {
    let code = function("def f():\n try:\n  return g()\n finally:\n  z()\n");
    // `try:` keeps its line marker at pc 1. leave_blocks restores the lexical handlers before
    // the live RETURN at pc 8. Its coverage is inert (RETURN cannot raise); the finally copy
    // at 5..8 is correctly outside the original region, so errors from z() cannot re-enter it.
    assert_shape(
        &code,
        &[
            Op::ENTER,
            Op::NOP,
            Op::LOAD_GLOBAL,
            Op::CALL,
            Op::LOAD_GLOBAL,
            Op::CALL,
            Op::RETURN,
            Op::EXC_ENTER,
            Op::LOAD_GLOBAL,
            Op::CALL,
            Op::EXC_LEAVE,
            Op::RERAISE,
            Op::EXC_LEAVE,
            Op::RERAISE,
        ],
        &[(2, 5, 9), (10, 13, 15)],
    );
}

#[test]
fn except_star_contract_example() {
    let code = function("def f():\n try:\n  g()\n except* A as e:\n  h(e)\n");
    assert_shape(
        &code,
        &[
            Op::ENTER,
            Op::NOP,
            Op::LOAD_GLOBAL,
            Op::CALL,
            Op::RETURN_NONE,
            Op::EXC_ENTER,
            Op::BUILD_LIST,
            Op::MOVE,
            Op::LOAD_GLOBAL,
            Op::EXC_GROUP_SPLIT,
            Op::BR_CMP_VK,
            Op::MOVE,
            Op::LOAD_GLOBAL,
            Op::MOVE,
            Op::CALL,
            Op::LOAD_NONE,
            Op::DELETE_LOCAL,
            Op::JMP,
            Op::LOAD_NONE,
            Op::DELETE_LOCAL,
            Op::LIST_APPEND,
            Op::LIST_APPEND,
            Op::EXC_GROUP_MERGE,
            Op::BR_CMP_VK,
            Op::EXC_LEAVE,
            Op::RERAISE,
            Op::EXC_LEAVE,
            Op::RETURN_NONE,
            Op::EXC_LEAVE,
            Op::RERAISE,
        ],
        &[(2, 5, 6), (7, 14, 32), (14, 18, 21), (18, 26, 32)],
    );
}

#[test]
fn with_contract_example() {
    let code = function("def f(m):\n with m as v:\n  g()\n");
    assert_shape(
        &code,
        &[
            Op::ENTER,
            Op::WITH_ENTER,
            Op::MOVE,
            Op::LOAD_GLOBAL,
            Op::CALL,
            Op::LOAD_NONE,
            Op::WITH_EXIT,
            Op::RETURN_NONE,
            Op::EXC_ENTER,
            Op::WITH_EXIT,
            Op::BR_TRUE,
            Op::RERAISE,
            Op::EXC_LEAVE,
            Op::RETURN_NONE,
            Op::EXC_LEAVE,
            Op::RERAISE,
        ],
        &[(2, 6, 9), (10, 13, 15)],
    );
}

#[test]
fn async_with_contract_example() {
    let code = function("async def f(m):\n async with m:\n  g()\n");
    assert_shape(
        &code,
        &[
            Op::ENTER,
            Op::RESUME,
            Op::ASYNC_WITH_ENTER,
            Op::LOAD_NONE,
            Op::SEND,
            Op::YIELD,
            Op::MOVE,
            Op::LOAD_GLOBAL,
            Op::CALL,
            Op::LOAD_NONE,
            Op::ASYNC_WITH_EXIT,
            Op::LOAD_NONE,
            Op::SEND,
            Op::YIELD,
            Op::MOVE,
            Op::RETURN_NONE,
            Op::EXC_ENTER,
            Op::ASYNC_WITH_EXIT,
            Op::LOAD_NONE,
            Op::SEND,
            Op::YIELD,
            Op::MOVE,
            Op::BR_TRUE,
            Op::RERAISE,
            Op::EXC_LEAVE,
            Op::RETURN_NONE,
            Op::EXC_LEAVE,
            Op::RERAISE,
        ],
        &[(8, 11, 19), (20, 28, 30)],
    );
    // Each narrow delegated YIELD resumes at its SEND: no backward jumps remain.
    assert!(code.loops.is_empty());
}

#[test]
fn raise_preserves_expression_order_and_flags() {
    let code =
        function("def f(a,b):\n if a:\n  raise make(a) from cause(b)\n if b:\n  raise a\n raise\n");
    let flags = instructions(&code)
        .into_iter()
        .filter(|&(_, op)| op == Op::RAISE)
        .map(|(pc, _)| code.code[pc].c())
        .collect::<Vec<_>>();
    assert_eq!(flags, [3, 1, 0]);
    let names = code
        .sites
        .global
        .iter()
        .map(|&name| code.name(name))
        .collect::<Vec<_>>();
    assert_eq!(names, ["make", "cause"]);
}

#[test]
fn two_except_star_clauses_collect_bare_reraise_and_new_errors() {
    let code = function(
        "def f():\n try:\n  g()\n except* A as e:\n  raise\n except* B:\n  raise make()\n",
    );
    let ops = instructions(&code)
        .iter()
        .map(|&(_, op)| op)
        .collect::<Vec<_>>();
    assert_eq!(
        ops.iter().filter(|&&op| op == Op::EXC_GROUP_SPLIT).count(),
        2
    );
    assert_eq!(
        ops.iter().filter(|&&op| op == Op::EXC_GROUP_MERGE).count(),
        1
    );
    assert_eq!(ops.iter().filter(|&&op| op == Op::LIST_APPEND).count(), 3);
    assert_eq!(ops.iter().filter(|&&op| op == Op::DELETE_LOCAL).count(), 1);
}

#[test]
fn nested_nonlocal_exits_run_handler_with_and_finally_cleanup() {
    let code = function(
        "def f(xs,m):\n for x in xs:\n  try:\n   with m:\n    try:\n     g()\n    except E as e:\n     if x == 0: continue\n     if x == 1: break\n     return e\n  finally:\n   z()\n",
    );
    let ops = instructions(&code)
        .iter()
        .map(|&(_, op)| op)
        .collect::<Vec<_>>();
    let cleanup = [
        Op::EXC_LEAVE,
        Op::LOAD_NONE,
        Op::DELETE_LOCAL,
        Op::LOAD_NONE,
        Op::WITH_EXIT,
        Op::LOAD_GLOBAL,
        Op::CALL,
    ];
    assert_eq!(
        ops.windows(cleanup.len())
            .filter(|window| *window == cleanup)
            .count(),
        3
    );
    assert_eq!(ops.iter().filter(|&&op| op == Op::RETURN).count(), 1);
}

#[test]
fn multiple_with_items_nest_and_protect_target_unpacking() {
    let code = function("def f(a,b):\n with a as (x,y), b as z:\n  use(x,y,z)\n");
    let decoded = instructions(&code);
    let enters = decoded
        .iter()
        .filter(|&&(_, op)| op == Op::WITH_ENTER)
        .map(|&(pc, _)| pc as u32)
        .collect::<Vec<_>>();
    assert_eq!(enters.len(), 2);
    let unpack = decoded
        .iter()
        .find(|&&(_, op)| op == Op::UNPACK)
        .expect("binding unpacks")
        .0 as u32;
    assert!(
        code.exceptions
            .iter()
            .any(|entry| entry.start <= unpack && unpack < entry.end)
    );
    assert!(
        code.exceptions
            .iter()
            .any(|entry| entry.start <= enters[1] && enters[1] < entry.end)
    );
}

#[test]
fn async_multiple_items_delegate_each_enter_and_exit() {
    let code = function("async def f(a,b):\n async with a as x, b as y:\n  return x,y\n");
    let ops = instructions(&code)
        .iter()
        .map(|&(_, op)| op)
        .collect::<Vec<_>>();
    let count = |wanted| ops.iter().filter(|&&op| op == wanted).count();
    assert_eq!(count(Op::ASYNC_WITH_ENTER), 2);
    assert!(count(Op::ASYNC_WITH_EXIT) >= 4);
    assert_eq!(
        count(Op::SEND),
        count(Op::ASYNC_WITH_ENTER) + count(Op::ASYNC_WITH_EXIT)
    );
}

#[test]
fn with_exit_uses_the_context_expression_location_on_every_path() {
    let code = function("def f(m):\n with m:\n  return value()\n");
    for (pc, op) in instructions(&code) {
        if op == Op::WITH_EXIT {
            let position = code
                .positions
                .iter()
                .rev()
                .find(|entry| entry.pc <= pc as u32)
                .expect("position run");
            assert_eq!(position.location.line, 2);
            assert_eq!((position.location.col, position.location.end_col), (6, 7));
        }
    }
}

#[test]
fn dead_finally_and_with_bodies_still_report_diagnostics() {
    for (source, message, line) in [
        (
            "def f():\n return\n try: pass\n finally:\n  break\n",
            "'break' outside loop",
            5,
        ),
        (
            "def f():\n return\n with manager:\n  continue\n",
            "'continue' not properly in loop",
            4,
        ),
    ] {
        let mut ast = parse(source, Mode::Module).expect("source parses");
        let symbols = build(&mut ast).expect("symbol table builds");
        let error = compile(&ast, &symbols, "dead.py").expect_err("dead code is still validated");
        assert_eq!(&*error.message, message);
        assert_eq!(error.line, line);
    }
}

#[test]
fn finally_return_replaces_the_pending_return_without_fallthrough() {
    let code = function(
        "def f(m):\n with m:\n  try:\n   return first()\n  finally:\n   return second()\n",
    );
    let ops = instructions(&code)
        .iter()
        .map(|&(_, op)| op)
        .collect::<Vec<_>>();
    assert_eq!(
        ops.iter().filter(|&&op| op == Op::RETURN).count(),
        2,
        "normal and exceptional finally copies return second()"
    );
    assert!(
        ops.contains(&Op::RETURN_NONE),
        "a context manager may suppress an exception from either call"
    );
}
