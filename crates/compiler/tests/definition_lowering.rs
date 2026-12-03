//! Definitions (P3): functions, lambdas, closures, comprehensions, generators, classes, type
//! parameters, type aliases and annotations, against the codegen.md listings and values
//! recorded from CPython 3.14.6.

use std::fmt::Write as _;

use abi::{Op, Role, Wide};
use compiler::{
    CellSource, CodeFlags, CodeUnit, ConstIdx, Constant, FunctionInputs, Intrinsic, IterSite,
    NameIdx, compile, verify,
};
use frontend::SyntaxError;
use frontend::ast::Mode;
use frontend::{parse, symtable};

fn compile_source(source: &str) -> Result<CodeUnit, SyntaxError> {
    let mut ast = parse::parse(source, Mode::Module)?;
    let symbols = symtable::build(&mut ast)?;
    compile(&ast, &symbols, "definition.py")
}

fn module(source: &str) -> CodeUnit {
    let code = compile_source(source).expect("the program compiles");
    verify(&code).expect("the program verifies");
    code
}

/// The unit with qualified name `qualname`, searched depth-first.
fn unit<'a>(code: &'a CodeUnit, qualname: &str) -> &'a CodeUnit {
    fn find<'a>(code: &'a CodeUnit, qualname: &str) -> Option<&'a CodeUnit> {
        if &*code.qualname == qualname {
            return Some(code);
        }
        code.children.iter().find_map(|child| find(child, qualname))
    }
    find(code, qualname).unwrap_or_else(|| panic!("no unit `{qualname}`"))
}

#[derive(Debug)]
struct Instruction {
    pc: usize,
    end: usize,
    op: Op,
    a: usize,
    b: usize,
    c: usize,
    d: usize,
    x: Option<u32>,
}

impl Instruction {
    fn target(&self) -> usize {
        let displacement = if self.op.info().x == Some(Role::Jump) {
            i64::from(self.x.expect("jump X word") as i32)
        } else if self.end - self.pc > self.op.words() {
            i64::from(self.d as i32)
        } else {
            i64::from(self.d as u16 as i16)
        };
        usize::try_from(self.end as i64 + displacement).expect("jump target")
    }
}

fn instructions(code: &CodeUnit) -> Vec<Instruction> {
    let mut decoded = Vec::new();
    let mut pc = 0;
    while pc < code.code.len() {
        let first = code.code[pc];
        let (core, a, b, c, d, prefix) = if first.op() == Some(Op::WIDE) {
            let wide = Wide::new(first, code.code[pc + 1]);
            (wide.core(), wide.a(), wide.b(), wide.c(), wide.d(), 1)
        } else {
            (first, first.a(), first.b(), first.c(), first.d(), 0)
        };
        let op = core.op().expect("opcode");
        let end = pc + prefix + op.words();
        let x = (op.x_words() == 1).then(|| code.code[end - 1].bits());
        decoded.push(Instruction {
            pc,
            end,
            op,
            a,
            b,
            c,
            d,
            x,
        });
        pc = end;
    }
    decoded
}

fn ops(code: &CodeUnit) -> Vec<Op> {
    instructions(code).into_iter().map(|ins| ins.op).collect()
}

fn first(code: &CodeUnit, op: Op) -> Instruction {
    instructions(code)
        .into_iter()
        .find(|ins| ins.op == op)
        .unwrap_or_else(|| panic!("no {op:?}"))
}

fn text(constant: &Constant) -> &str {
    let Constant::Str(text) = constant else {
        panic!("{constant:?} is not a str")
    };
    text.as_py_str().as_str().expect("UTF-8 text")
}

/// The `MAKE_FUNCTION` spec of instruction `ins`.
fn spec(code: &CodeUnit, ins: &Instruction) -> (FunctionInputs, u32, u32) {
    assert_eq!(ins.op, Op::MAKE_FUNCTION);
    let Constant::Function(spec) = &code.consts[ins.c] else {
        panic!("{:?} is not a spec", code.consts[ins.c])
    };
    (spec.inputs, spec.base, spec.cells)
}

/// The source line of the instruction at `pc`.
fn line_at(code: &CodeUnit, pc: usize) -> u32 {
    code.positions
        .iter()
        .rev()
        .find(|entry| entry.pc as usize <= pc)
        .expect("a position")
        .location
        .line
}

fn syntax_error(source: &str, message: &str, line: u32) {
    let error = compile_source(source).expect_err("a compile-time SyntaxError");
    assert_eq!((&*error.message, error.line), (message, line));
}

// ── §2.1, §2.4.2: closures and cells ─────────────────────────────────────────────

#[test]
fn generator_closing_over_a_parameter_cell() {
    let code = module("def g(x):\n    def h(): return x\n    yield h\n");
    let g = unit(&code, "g");
    assert_eq!(
        &ops(g)[..5],
        [
            Op::ENTER,
            Op::MAKE_CELL,
            Op::RESUME,
            Op::CELL_REF,
            Op::MAKE_FUNCTION
        ]
    );
    assert_eq!(ops(g).last(), Some(&Op::RETURN_NONE));
    assert!(ops(g).contains(&Op::YIELD));
    assert!(g.flags.contains(CodeFlags::GENERATOR));
    let decoded = instructions(g);
    assert_eq!((decoded[1].a, decoded[1].d), (1, 1), "MAKE_CELL r1, KEEP");
    assert_eq!(
        (decoded[3].a, decoded[4].a),
        (3, 2),
        "CELL_REF r3; MAKE_FUNCTION into h"
    );
    assert_eq!(spec(g, &decoded[4]), (FunctionInputs::empty(), 3, 1));
    let h = unit(&code, "g.<locals>.h");
    assert_eq!(ops(h), [Op::ENTER, Op::LOAD_CELL, Op::RETURN]);
    assert_eq!(h.free_vars().collect::<Vec<_>>(), ["x"]);
}

#[test]
fn closure_over_a_parameter_contract_example() {
    let code = module("def outer(y):\n    def inner(): return y\n    return inner\n");
    let outer = unit(&code, "outer");
    assert_eq!(
        ops(outer),
        [
            Op::ENTER,
            Op::MAKE_CELL,
            Op::CELL_REF,
            Op::MAKE_FUNCTION,
            Op::RETURN
        ]
    );
    let decoded = instructions(outer);
    assert_eq!(spec(outer, &decoded[3]), (FunctionInputs::empty(), 2, 1));
    let inner = unit(&code, "outer.<locals>.inner");
    assert_eq!(ops(inner), [Op::ENTER, Op::LOAD_CELL, Op::RETURN]);
    assert!(inner.flags.contains(CodeFlags::NESTED));
}

// ── §2.4.1: functions, defaults, decorators, annotations ─────────────────────────

#[test]
fn decorated_function_contract_example() {
    let code = module("@deco\ndef f(a, /, b=1, *c, d, e=2, **g) -> int: pass\n");
    assert_eq!(
        ops(&code),
        [
            Op::ENTER,
            Op::LOAD_NAME,
            Op::LOAD_CONST,
            Op::LOAD_CONST,
            Op::LOAD_SMALLINT,
            Op::BUILD_DICT,
            Op::MAKE_FUNCTION,
            Op::MAKE_FUNCTION,
            Op::CALL,
            Op::STORE_NAME,
            Op::RETURN_NONE,
        ]
    );
    let decoded = instructions(&code);
    assert_eq!(
        decoded[1].a, 3,
        "the decorator goes to the callee slot of window r1..r4"
    );
    assert_eq!(
        (decoded[2].a, &code.consts[decoded[2].d]),
        (6, &Constant::Tuple([ConstIdx::new(0)].into()))
    );
    assert_eq!((decoded[3].a, text(&code.consts[decoded[3].d])), (8, "e"));
    assert_eq!(
        (decoded[5].a, decoded[5].b, decoded[5].c),
        (7, 8, 1),
        "BUILD_DICT r7, r8, #1"
    );
    assert_eq!(decoded[6].a, 8);
    assert_eq!(spec(&code, &decoded[6]), (FunctionInputs::empty(), 9, 0));
    assert_eq!(
        decoded[7].a, 5,
        "the function lands in the decorator call's argument slot"
    );
    let inputs = FunctionInputs::DEFAULTS | FunctionInputs::KWDEFAULTS | FunctionInputs::ANNOTATE;
    assert_eq!(spec(&code, &decoded[7]), (inputs, 6, 0));
    assert_eq!((decoded[8].a, decoded[8].b, decoded[8].c), (1, 5, 1));
    let f = unit(&code, "f");
    assert_eq!((f.argcount, f.posonly, f.kwonly), (2, 1, 2));
    assert!(
        f.flags
            .contains(CodeFlags::VARARGS | CodeFlags::VARKEYWORDS)
    );
    let names: Vec<_> = f.slot_names.iter().map(|&name| f.name(name)).collect();
    assert_eq!(names, ["a", "b", "d", "e", "c", "g"]);
    assert_eq!(ops(f), [Op::ENTER, Op::RETURN_NONE]);
    let annotate = unit(&code, "f.__annotate__");
    assert_eq!(
        ops(annotate),
        [
            Op::ENTER,
            Op::BR_CMP_VK,
            Op::LOAD_COMMON_CONST,
            Op::RAISE,
            Op::LOAD_CONST,
            Op::LOAD_GLOBAL,
            Op::BUILD_DICT,
            Op::RETURN,
        ]
    );
    assert_eq!(annotate.name(annotate.slot_names[0]), "format");
    let decoded = instructions(annotate);
    assert_eq!(decoded[1].target(), decoded[4].pc);
    assert_eq!(code.consts.len(), 7);
}

#[test]
fn decorators_are_evaluated_outermost_first_and_applied_innermost_first() {
    let code = module("@a\n@b(c)\ndef f(): pass\n");
    assert_eq!(
        ops(&code),
        [
            Op::ENTER,
            Op::LOAD_NAME,
            Op::LOAD_NAME,
            Op::LOAD_NAME,
            Op::CALL,
            Op::MAKE_FUNCTION,
            Op::CALL,
            Op::CALL,
            Op::STORE_NAME,
            Op::RETURN_NONE,
        ]
    );
    let decoded = instructions(&code);
    let names: Vec<_> = decoded[1..4]
        .iter()
        .map(|ins| code.name(NameIdx::new(ins.d as u32)))
        .collect();
    assert_eq!(names, ["a", "b", "c"]);
    let (inner, outer) = (&decoded[6], &decoded[7]);
    assert_eq!(
        decoded[5].a, inner.b,
        "the function is the inner decorator's argument"
    );
    assert_eq!(
        inner.a, outer.b,
        "the inner result is the outer decorator's argument"
    );
    assert_eq!((line_at(&code, inner.pc), line_at(&code, outer.pc)), (2, 1));
    assert_eq!(line_at(&code, decoded[8].pc), 3);
    assert_eq!(unit(&code, "f").first_line, 1);
}

#[test]
fn keyword_only_defaults_skip_parameters_without_one() {
    let code = module("def f(*, a, b=x, c, d=2): pass\n");
    let decoded = instructions(&code);
    let dict = first(&code, Op::BUILD_DICT);
    assert_eq!(dict.c, 2);
    let keys: Vec<_> = decoded
        .iter()
        .filter(|ins| ins.op == Op::LOAD_CONST)
        .map(|ins| text(&code.consts[ins.d]))
        .collect();
    assert_eq!(keys, ["b", "d"]);
    let make = first(&code, Op::MAKE_FUNCTION);
    assert_eq!(spec(&code, &make).0, FunctionInputs::KWDEFAULTS);
}

#[test]
fn private_keyword_default_and_annotation_keys_are_mangled() {
    let code = module("class C:\n    def m(self, __a: int, *, __k=1): pass\n");
    let class = unit(&code, "C");
    let keys: Vec<_> = class
        .consts
        .iter()
        .filter(|constant| matches!(constant, Constant::Str(_)))
        .map(text)
        .collect();
    assert!(keys.contains(&"_C__k"), "{keys:?}");
    let annotate = unit(&code, "C.m.__annotate__");
    let strs: Vec<_> = annotate
        .consts
        .iter()
        .filter(|constant| matches!(constant, Constant::Str(_)))
        .map(text)
        .collect();
    assert_eq!(strs, ["_C__a"]);
}

#[test]
fn annotation_keys_follow_cpython_order() {
    // CPython 3.15 (3.14 put positional-or-keyword first): positional-only,
    // positional-or-keyword, *args, keyword-only, **kwargs, return.
    let code = module("def f(a: 1, /, b: 2, *c: 3, d: 4, **e: 5) -> 6: pass\n");
    let annotate = unit(&code, "f.__annotate__");
    let decoded = instructions(annotate);
    let keys: Vec<_> = decoded
        .iter()
        .filter(|ins| ins.op == Op::LOAD_CONST)
        .map(|ins| text(&annotate.consts[ins.d]))
        .collect();
    assert_eq!(keys, ["a", "b", "c", "d", "e", "return"]);
    assert_eq!(first(annotate, Op::BUILD_DICT).c, 6);
}

#[test]
fn starred_annotation_unpacks_its_single_item() {
    let code = module("def g[*Ts](*args: *Ts): pass\n");
    let annotate = unit(&code, "__annotate__");
    let all = ops(annotate);
    assert_eq!(
        all[4..],
        [
            Op::LOAD_CONST,
            Op::LOAD_CELL,
            Op::UNPACK,
            Op::BUILD_DICT,
            Op::RETURN
        ]
    );
    assert_eq!(first(annotate, Op::UNPACK).c, 1);
}

#[test]
fn unannotated_functions_have_no_annotate_input() {
    let code = module("def f(a, b=1): pass\n");
    assert_eq!(
        spec(&code, &first(&code, Op::MAKE_FUNCTION)).0,
        FunctionInputs::DEFAULTS
    );
    assert_eq!(code.children.len(), 1);
}

#[test]
fn docstrings_are_cleaned_and_emit_nothing() {
    let code = module("def f():\n    \"\"\"  first\n    second\n\tthird\n    \"\"\"\n");
    let f = unit(&code, "f");
    assert_eq!(ops(f), [Op::ENTER, Op::RETURN_NONE]);
    let doc = f.docstring.expect("a docstring");
    // Oracle: the tab expands to column 8 and the common margin is 4.
    assert_eq!(text(&f.consts[doc.index()]), "first\nsecond\n    third\n");
    assert!(f.flags.contains(CodeFlags::HAS_DOCSTRING));
    let plain = module("def g():\n    x = 'not a docstring'\n");
    let g = unit(&plain, "g");
    assert_eq!(g.docstring, None);
}

#[test]
fn coroutine_and_generator_bodies() {
    let code = module(
        "async def c(a): return await a\nasync def ag(): yield 1\ndef relay(a): yield from a\n",
    );
    let c = unit(&code, "c");
    assert_eq!(
        ops(c),
        [
            Op::ENTER,
            Op::RESUME,
            Op::GET_AWAITABLE,
            Op::LOAD_NONE,
            Op::SEND,
            Op::YIELD,
            Op::MOVE,
            Op::RETURN
        ]
    );
    assert_eq!(c.flags.bits() & 0x3ff, 0x83);
    assert_eq!(unit(&code, "ag").flags.bits() & 0x3ff, 0x203);
    assert_eq!(unit(&code, "relay").flags.bits() & 0x3ff, 0x23);
}

// ── §2.2.7: lambdas ──────────────────────────────────────────────────────────────

#[test]
fn lambda_with_defaults_and_keyword_defaults() {
    let code = module("f = lambda a, b=1, *, c=2: a\n");
    let make = first(&code, Op::MAKE_FUNCTION);
    assert_eq!(
        spec(&code, &make).0,
        FunctionInputs::DEFAULTS | FunctionInputs::KWDEFAULTS
    );
    let lambda = unit(&code, "<lambda>");
    assert_eq!(
        (&*lambda.name, lambda.argcount, lambda.kwonly),
        ("<lambda>", 2, 1)
    );
    assert_eq!(ops(lambda), [Op::ENTER, Op::RETURN]);
    assert_eq!(first(lambda, Op::RETURN).a, 0);
    assert_eq!(lambda.flags.bits() & 0x3ff, 0x3);
}

#[test]
fn generator_lambda_returns_its_body() {
    // Oracle: `(lambda: (yield 1))()` returns the value sent to the yield.
    let code = module("f = lambda: (yield 1)\n");
    let lambda = unit(&code, "<lambda>");
    assert!(lambda.flags.contains(CodeFlags::GENERATOR));
    assert_eq!(
        ops(lambda),
        [
            Op::ENTER,
            Op::RESUME,
            Op::LOAD_SMALLINT,
            Op::YIELD,
            Op::RETURN
        ]
    );
}

// ── §2.2.8: comprehensions ───────────────────────────────────────────────────────

#[test]
fn inlined_list_comprehension_contract_example() {
    let code = module("def f(a): return [x * 2 for x in a if x]\n");
    let f = unit(&code, "f");
    assert_eq!(
        ops(f),
        [
            Op::ENTER,
            Op::BUILD_LIST,
            Op::GET_ITER,
            Op::MOVE,
            Op::CLEAR,
            Op::JMP,
            Op::BR_FALSE,
            Op::MULVK,
            Op::LIST_APPEND,
            Op::ITER_NEXT,
            Op::MOVE,
            Op::RETURN,
            Op::MOVE,
            Op::RERAISE,
        ]
    );
    let d = instructions(f);
    assert_eq!((d[1].a, d[1].b, d[1].c), (2, 2, 0), "BUILD_LIST r2, r2, #0");
    assert_eq!((d[2].a, d[2].d), (3, 0), "GET_ITER r3, r0");
    assert_eq!((d[3].a, d[3].d), (4, 1), "save x");
    assert_eq!((d[4].a, d[4].d), (1, 1), "CLEAR r1, #1");
    assert_eq!(d[5].target(), d[9].pc);
    assert_eq!(d[6].target(), d[9].pc, "a false `if` skips to ITER_NEXT");
    assert_eq!((d[8].a, d[8].d), (2, 6), "LIST_APPEND r2, r6");
    assert_eq!((d[9].a, d[9].b, d[9].target()), (1, 3, d[6].pc));
    assert_eq!((d[10].a, d[10].d), (1, 4), "restore x");
    assert_eq!(d[11].a, 2, "the jump to `RETURN r2` is a copy of it");
    assert_eq!((d[12].a, d[12].d), (1, 4), "the handler restores x too");
    assert_eq!((d[13].a, d[13].d), (5, 0), "RERAISE r5, 0");
    assert_eq!(f.exceptions.len(), 1);
    let region = f.exceptions[0];
    assert_eq!(
        (
            region.start as usize,
            region.end as usize,
            region.target as usize,
            region.exc_dst
        ),
        (d[5].pc, d[10].pc, d[12].pc, 5)
    );
    assert_eq!(f.loops, [d[6].pc as u32]);
    assert_eq!(f.sites.iter, [IterSite::For]);
    assert!(f.children.is_empty());
}

#[test]
fn counted_bit_filter_branches_around_the_entire_materializing_call() {
    let code = module(
        "def pure(xs): return len([x*x - 3 for x in xs if x & 8])\n\
         def effect(xs): return len([f(x) for x in xs if x & 8])\n\
         def raises(xs): return len([4 // x for x in xs if x & 8])\n",
    );
    let pure = unit(&code, "pure");
    let guard = first(pure, Op::TRY_COUNT_RANGE_BIT);
    assert!(guard.pc < first(pure, Op::BUILD_LIST).pc);
    assert!(guard.target() > first(pure, Op::CALL).pc);
    assert_eq!(guard.c & 63, 3);
    for f in ["effect", "raises"] {
        assert!(!ops(unit(&code, f)).contains(&Op::TRY_COUNT_RANGE_BIT));
    }
}

#[test]
fn inlined_comprehension_cell_variable_gets_a_fresh_cell() {
    let code = module("def f(a): return [lambda: x for x in a]\n");
    let f = unit(&code, "f");
    assert_eq!(
        ops(f),
        [
            Op::ENTER,
            Op::MAKE_CELL,
            Op::BUILD_LIST,
            Op::GET_ITER,
            Op::MOVE,
            Op::CLEAR,
            Op::MAKE_CELL,
            Op::JMP,
            Op::STORE_CELL,
            Op::CELL_REF,
            Op::MAKE_FUNCTION,
            Op::LIST_APPEND,
            Op::ITER_NEXT,
            Op::MOVE,
            Op::RETURN,
            Op::MOVE,
            Op::RERAISE,
        ]
    );
    let d = instructions(f);
    assert_eq!(
        (d[6].a, d[6].d),
        (1, 0),
        "MAKE_CELL r1, 0: a fresh empty cell per evaluation"
    );
    assert_eq!(
        d[8].d, d[12].a,
        "the item arrives in a temporary and is stored into the cell"
    );
    assert_eq!(
        unit(&code, "f.<locals>.<lambda>")
            .free_vars()
            .collect::<Vec<_>>(),
        ["x"]
    );
}

#[test]
fn module_level_comprehension_is_inlined_with_save_and_restore() {
    let code = module("x = [y for y in a]\n");
    assert_eq!(
        ops(&code),
        [
            Op::ENTER,
            Op::BUILD_LIST,
            Op::LOAD_NAME,
            Op::GET_ITER,
            Op::MOVE,
            Op::CLEAR,
            Op::JMP,
            Op::LIST_APPEND,
            Op::ITER_NEXT,
            Op::MOVE,
            Op::JMP,
            Op::MOVE,
            Op::RERAISE,
            Op::STORE_NAME,
            Op::RETURN_NONE,
        ]
    );
    assert_eq!(code.exceptions.len(), 1);
    assert!(code.children.is_empty());
}

#[test]
fn set_and_dict_comprehensions() {
    let code = module("def f(a): return {x for x in a}, {k: v for k, v in a}\n");
    let f = unit(&code, "f");
    let all = ops(f);
    assert!(all.contains(&Op::BUILD_SET) && all.contains(&Op::SET_ADD));
    assert!(
        all.contains(&Op::BUILD_DICT) && all.contains(&Op::DICT_SET) && all.contains(&Op::UNPACK)
    );
    let insert = first(f, Op::DICT_SET);
    let names: Vec<_> = f.slot_names.iter().map(|&name| f.name(name)).collect();
    assert_eq!(
        (names[insert.b], names[insert.c]),
        ("k", "v"),
        "key before value"
    );
    assert_eq!(f.exceptions.len(), 2);
}

#[test]
fn nested_clauses_take_a_new_iterator_per_outer_item() {
    let code = module("def f(a): return [y for x in a if x for y in x if y]\n");
    let f = unit(&code, "f");
    let all = ops(f);
    assert_eq!(all.iter().filter(|&&op| op == Op::GET_ITER).count(), 2);
    assert_eq!(all.iter().filter(|&&op| op == Op::ITER_NEXT).count(), 2);
    assert_eq!(f.loops.len(), 2);
    assert_eq!(f.sites.iter, [IterSite::For, IterSite::For]);
}

#[test]
fn single_item_clause_binds_without_a_loop() {
    // CPython's fast path for `for y in [f(x)]`.
    let code = module("def f(a): return [y for x in a for y in [x]]\n");
    let f = unit(&code, "f");
    let all = ops(f);
    assert_eq!(all.iter().filter(|&&op| op == Op::ITER_NEXT).count(), 1);
    assert_eq!(all.iter().filter(|&&op| op == Op::BUILD_LIST).count(), 1);
}

#[test]
fn generator_expression_contract_example() {
    let code = module("def f(a): return (x for x in a)\n");
    let f = unit(&code, "f");
    assert_eq!(
        ops(f),
        [
            Op::ENTER,
            Op::MAKE_FUNCTION,
            Op::GET_ITER,
            Op::CALL,
            Op::RETURN
        ]
    );
    let d = instructions(f);
    assert_eq!(
        d[1].a, 3,
        "the function goes to the callee slot of window r1..r4"
    );
    assert_eq!(spec(f, &d[1]), (FunctionInputs::empty(), 5, 0));
    assert_eq!(
        (d[2].a, d[2].d),
        (5, 0),
        "GET_ITER straight into the argument slot"
    );
    assert_eq!((d[3].a, d[3].b, d[3].c), (1, 5, 1));
    let genexpr = unit(&code, "f.<locals>.<genexpr>");
    assert_eq!(
        ops(genexpr),
        [
            Op::ENTER,
            Op::RESUME,
            Op::JMP,
            Op::YIELD,
            Op::ITER_NEXT,
            Op::RETURN_NONE
        ]
    );
    let g = instructions(genexpr);
    assert_eq!((g[3].a, g[3].b), (2, 3), "YIELD r2, r3, VALUE");
    assert_eq!(
        (g[4].a, g[4].b, g[4].target()),
        (2, 1, g[3].pc),
        "ITER_NEXT r2, r1 (.0)"
    );
    assert_eq!(genexpr.loops, [g[3].pc as u32]);
    assert_eq!(genexpr.argcount, 1);
    assert_eq!(genexpr.flags.bits() & 0x3ff, 0x33);
}

#[test]
fn async_comprehension_inlined_in_a_coroutine() {
    let code = module("async def f(a): return [x async for x in a]\n");
    let f = unit(&code, "f");
    assert_eq!(
        ops(f),
        [
            Op::ENTER,
            Op::RESUME,
            Op::BUILD_LIST,
            Op::GET_AITER,
            Op::MOVE,
            Op::CLEAR,
            Op::AITER_NEXT,
            Op::LOAD_NONE,
            Op::SEND,
            Op::YIELD,
            Op::MOVE,
            Op::LIST_APPEND,
            Op::JMP,
            Op::LOAD_CONST,
            Op::EXC_MATCH,
            Op::BR_TRUE,
            Op::RERAISE,
            Op::MOVE,
            Op::RETURN,
            Op::MOVE,
            Op::RERAISE,
        ]
    );
    assert_eq!(f.sites.iter, [IterSite::AsyncFor]);
    assert!(
        f.consts
            .contains(&Constant::Intrinsic(Intrinsic::StopAsyncIteration))
    );
    let d = instructions(f);
    assert_eq!(
        d[6].target(),
        d[17].pc,
        "an exhausted iterator leaves the loop"
    );
    assert_eq!(d[12].target(), d[6].pc, "the loop goes back to AITER_NEXT");
    let stop = f
        .exceptions
        .iter()
        .find(|entry| entry.target as usize == d[13].pc)
        .expect("the anext region");
    assert_eq!(
        (stop.start as usize, stop.end as usize),
        (d[7].pc, d[11].pc)
    );
    let restore = f
        .exceptions
        .iter()
        .filter(|entry| entry.target as usize == d[19].pc)
        .count();
    assert!(
        restore >= 1,
        "the save/restore region covers the loop and its handler"
    );
}

#[test]
fn async_generator_expression_iterates_its_parameter_asynchronously() {
    let code = module("async def f(a): return (x async for x in a)\n");
    let f = unit(&code, "f");
    assert_eq!(
        ops(f),
        [
            Op::ENTER,
            Op::RESUME,
            Op::MAKE_FUNCTION,
            Op::GET_AITER,
            Op::CALL,
            Op::RETURN
        ]
    );
    let genexpr = unit(&code, "f.<locals>.<genexpr>");
    assert_eq!(genexpr.flags.bits() & 0x3ff, 0x213);
    assert_eq!(genexpr.sites.iter, [IterSite::AsyncFor]);
    assert!(
        !ops(genexpr).contains(&Op::GET_AITER),
        "`.0` is already the async iterator"
    );
    assert!(ops(genexpr).contains(&Op::AITER_NEXT));
}

// ── §2.4.4: generic functions ────────────────────────────────────────────────────

#[test]
fn generic_function_contract_example() {
    // The symbol table gives the type-parameter scope a `.defaults` parameter even without
    // defaults (as CPython's does); it receives `None`.
    let code = module("def first[T](xs: list[T]) -> T: return xs[0]\n");
    assert_eq!(
        ops(&code),
        [
            Op::ENTER,
            Op::LOAD_NONE,
            Op::MAKE_FUNCTION,
            Op::CALL,
            Op::STORE_NAME,
            Op::RETURN_NONE
        ]
    );
    let d = instructions(&code);
    assert_eq!((d[1].a, d[2].a), (5, 3));
    assert_eq!((d[3].a, d[3].b, d[3].c), (1, 5, 1));
    let params = unit(&code, "<generic parameters of first>");
    let names: Vec<_> = params
        .slot_names
        .iter()
        .map(|&name| params.name(name))
        .collect();
    assert_eq!(names, [".defaults", "T"]);
    assert_eq!(
        ops(params),
        [
            Op::ENTER,
            Op::MAKE_CELL,
            Op::LOAD_CONST,
            Op::LOAD_CONST,
            Op::CALL,
            Op::STORE_CELL,
            Op::CELL_REF,
            Op::MAKE_FUNCTION,
            Op::LOAD_CELL,
            Op::BUILD_TUPLE,
            Op::MAKE_FUNCTION,
            Op::RETURN,
        ]
    );
    let p = instructions(params);
    assert_eq!(
        params.consts[p[2].d],
        Constant::Intrinsic(Intrinsic::TypeVar)
    );
    assert_eq!(text(&params.consts[p[3].d]), "T");
    assert_eq!(
        spec(params, &p[7]).2,
        1,
        "the annotate function closes over T"
    );
    assert_eq!(
        spec(params, &p[10]).0,
        FunctionInputs::ANNOTATE | FunctionInputs::TYPE_PARAMS
    );
    assert_eq!(p[11].a, p[10].a);
    assert_eq!(unit(&code, "first").flags.bits() & 0x3ff, 0x13);
}

#[test]
fn generic_function_receives_its_defaults_from_outside() {
    let code = module("def f[T](a=x, *, k=2): pass\n");
    let call = first(&code, Op::CALL);
    assert_eq!(call.c, 2, "`.defaults` and `.kwdefaults`");
    let params = unit(&code, "<generic parameters of f>");
    assert_eq!(params.argcount, 2);
    let make = instructions(params)
        .into_iter()
        .rfind(|ins| ins.op == Op::MAKE_FUNCTION)
        .expect("f");
    let inputs =
        FunctionInputs::DEFAULTS | FunctionInputs::KWDEFAULTS | FunctionInputs::TYPE_PARAMS;
    assert_eq!(spec(params, &make).0, inputs);
    let moves: Vec<_> = instructions(params)
        .into_iter()
        .filter(|ins| ins.op == Op::MOVE)
        .map(|ins| ins.d)
        .collect();
    assert_eq!(
        moves[..2],
        [0, 1],
        "the defaults come from the two parameters"
    );
}

#[test]
fn type_parameter_bounds_constraints_and_defaults_are_lazy() {
    let code = module("def f[T: int, U: (int, str), *Ts = *tuple[int], **P = [int]](): pass\n");
    let params = unit(&code, "<generic parameters of f>");
    let intrinsics: Vec<_> = params
        .consts
        .iter()
        .filter_map(|constant| match constant {
            Constant::Intrinsic(intrinsic) => Some(*intrinsic),
            _ => None,
        })
        .collect();
    assert_eq!(
        intrinsics,
        [
            Intrinsic::TypeVarWithBound,
            Intrinsic::TypeVarWithConstraints,
            Intrinsic::SetTypeParamDefault,
            Intrinsic::TypeVarTuple,
            Intrinsic::ParamSpec,
        ]
    );
    let bound = &params.children[0];
    assert_eq!(
        (&*bound.name, bound.name(bound.slot_names[0])),
        ("T", ".format")
    );
    assert_eq!(
        ops(bound),
        [
            Op::ENTER,
            Op::BR_CMP_VK,
            Op::LOAD_COMMON_CONST,
            Op::RAISE,
            Op::LOAD_GLOBAL,
            Op::RETURN
        ]
    );
    // Oracle: `T.evaluate_bound.__defaults__ == (1,)`.
    let lazy = instructions(params)
        .into_iter()
        .find(|ins| ins.op == Op::MAKE_FUNCTION)
        .expect("the bound");
    assert_eq!(spec(params, &lazy).0, FunctionInputs::DEFAULTS);
    let starred = params
        .children
        .iter()
        .find(|child| &*child.name == "Ts")
        .expect("the Ts default");
    assert!(
        ops(starred).contains(&Op::UNPACK),
        "`*tuple[int]` is unpacked to its item"
    );
}

#[test]
fn non_default_type_parameter_after_a_default_is_an_error() {
    syntax_error(
        "def f[T=int, U](): pass\n",
        "non-default type parameter 'U' follows default type parameter",
        1,
    );
}

// ── qualified names and flags (oracle: co_qualname, co_flags & 0x3ff) ──────────────

fn qualnames_and_flags(code: &CodeUnit, out: &mut Vec<(String, u32)>) {
    out.push((code.qualname.to_string(), code.flags.bits() & 0x3ff));
    for child in &code.children {
        qualnames_and_flags(child, out);
    }
}

#[test]
fn qualified_names_and_flags_match_cpython() {
    let source = "\
def outer(a):
    def inner(): return a
    lam = lambda x, *y, **z: (x, y, z)
    g = (i for i in a)
    l = [lambda: i for i in a]
    async def co(): await a
    async def ag(): yield 1
    def relay(): yield from a
    return inner
class C:
    def m(self): return __class__
    @staticmethod
    def s(): return (j for j in ())
    lam = lambda self: 1
    g = (k for k in ())
    class D:
        def n(self): pass
async def top():
    x = [i async for i in top()]
    y = (i async for i in top())
    z = (await i for i in top())
def gfun[T](x: T) -> T: return x
x = [lambda: 1 for _ in ()]
";
    let mut actual = Vec::new();
    qualnames_and_flags(&module(source), &mut actual);
    let expected = [
        ("<module>", 0x0),
        ("outer", 0x3),
        ("outer.<locals>.inner", 0x13),
        ("outer.<locals>.<lambda>", 0x1f),
        ("outer.<locals>.<genexpr>", 0x33),
        ("outer.<locals>.<lambda>", 0x13),
        ("outer.<locals>.co", 0x93),
        ("outer.<locals>.ag", 0x213),
        ("outer.<locals>.relay", 0x33),
        ("C", 0x0),
        ("C.m", 0x3),
        ("C.s", 0x3),
        ("C.s.<locals>.<genexpr>", 0x33),
        ("C.<lambda>", 0x3),
        ("C.<genexpr>", 0x23),
        ("C.D", 0x0),
        ("C.D.n", 0x3),
        ("top", 0x83),
        ("top.<locals>.<genexpr>", 0x213),
        ("top.<locals>.<genexpr>", 0x213),
        ("<generic parameters of gfun>", 0x3),
        ("__annotate__", 0x13),
        ("gfun", 0x13),
        ("<lambda>", 0x13),
    ];
    let expected: Vec<_> = expected
        .iter()
        .map(|&(name, flags)| (name.to_owned(), flags))
        .collect();
    assert_eq!(actual, expected);
}

#[test]
fn qualified_names_of_annotation_and_type_parameter_units() {
    let source = "\
def f(x: int): pass
def outer():
    def g(y: int) -> str: pass
    return [lambda z=1: z for _ in ()], (k for k in ())
class C:
    def m(self, a: int): pass
    def pick[T: int = str](self, t: T): pass
def h[T](): pass
";
    let mut actual = Vec::new();
    qualnames_and_flags(&module(source), &mut actual);
    let expected = [
        ("<module>", 0x0),
        ("f.__annotate__", 0x3),
        ("f", 0x3),
        ("outer", 0x3),
        ("outer.<locals>.g.__annotate__", 0x13),
        ("outer.<locals>.g", 0x13),
        ("outer.<locals>.<lambda>", 0x13),
        ("outer.<locals>.<genexpr>", 0x33),
        ("C", 0x0),
        ("C.m.__annotate__", 0x3),
        ("C.m", 0x3),
        ("C.<generic parameters of pick>", 0x3),
        ("C.T", 0x13),
        ("C.T", 0x13),
        ("C.pick.__annotate__", 0x13),
        ("C.pick", 0x13),
        ("<generic parameters of h>", 0x3),
        ("h", 0x13),
    ];
    let expected: Vec<_> = expected
        .iter()
        .map(|&(name, flags)| (name.to_owned(), flags))
        .collect();
    assert_eq!(actual, expected);
}

// ── `from __future__ import annotations` ───────────────────────────────────────────

/// The annotation dict of the annotate unit of `f`, as (key, value) source texts.
fn future_annotations(source: &str) -> Vec<(String, String)> {
    let code = module(source);
    let annotate = unit(&code, "f.__annotate__");
    let texts: Vec<String> = instructions(annotate)
        .iter()
        .filter(|ins| ins.op == Op::LOAD_CONST)
        .map(|ins| text(&annotate.consts[ins.d]).to_owned())
        .collect();
    texts
        .chunks(2)
        .map(|pair| (pair[0].clone(), pair[1].clone()))
        .collect()
}

#[test]
fn future_annotations_are_cpython_source_text() {
    // Expected strings recorded from CPython 3.14.6 (`f.__annotations__`).
    let source = r#"from __future__ import annotations
def f(
    a: 1 + 2,
    b: -1,
    c: (1, 2),
    d: "a" "b",
    e: __debug__,
    g: not 1,
    h: f"{x!r:>{w}} {{",
    i: lambda q, /, r=1, *s, t, **u: q,
    j: x[1:2, ::3],
    l: [i for i in a if b],
    m: {**d, 1: 2},
    n: 1e400,
    o: 1e16,
    p: 1e-5,
    q: 0.0001,
    r: 2j,
    s: 1e400j,
    t: u'x',
    v: b'\x00"\'',
    w: "it's",
    x2: 'a"b\'',
    y: 10**30,
    z: a.b.c(d, *e, k=1, **f),
    bb: t'a{x!r:{y}}b',
    cc: ...,
    dd: (a for b in c),
    ee: f(a for b in c),
    ff: (1).real,
    gg: 1 .real,
    hh: a if b else c,
    ii: -(-1),
    jj: a ** -b,
    kk: (-a) ** b,
    ll: (a, *b),
    nn: x is not y in z,
    oo: "\u200b\x7f\ud800\U0001F600",
    pp: lambda *a: 0,
    qq: 1.5,
    rr: 123456789012345678901234567890,
) -> -(1): pass
"#;
    let expected = [
        ("a", "1 + 2"),
        ("b", "-1"),
        ("c", "(1, 2)"),
        ("d", "'ab'"),
        ("e", "__debug__"),
        ("g", "not 1"),
        ("h", "f'{x!r:>{w}} {{'"),
        ("i", "lambda q, /, r=1, *s, t, **u: q"),
        ("j", "x[1:2, ::3]"),
        ("l", "[i for i in a if b]"),
        ("m", "{**d, 1: 2}"),
        ("n", "1e309"),
        ("o", "1e+16"),
        ("p", "1e-05"),
        ("q", "0.0001"),
        ("r", "2j"),
        ("s", "1e309j"),
        ("t", "u'x'"),
        ("v", r#"b'\x00"\''"#),
        ("w", r#""it's""#),
        ("x2", r#"'a"b\''"#),
        ("y", "10 ** 30"),
        ("z", "a.b.c(d, *e, k=1, **f)"),
        ("bb", "t'a{x!r:{y}}b'"),
        ("cc", "..."),
        ("dd", "(a for b in c)"),
        ("ee", "f(a for b in c)"),
        ("ff", "1 .real"),
        ("gg", "1 .real"),
        ("hh", "a if b else c"),
        ("ii", "--1"),
        ("jj", "a ** (-b)"),
        ("kk", "(-a) ** b"),
        ("ll", "(a, *b)"),
        ("nn", "x is not y in z"),
        ("oo", "'\\u200b\\x7f\\ud800\u{1F600}'"),
        ("pp", "lambda*a: 0"),
        ("qq", "1.5"),
        ("rr", "123456789012345678901234567890"),
        ("return", "-1"),
    ];
    let expected: Vec<_> = expected
        .iter()
        .map(|&(key, value)| (key.to_owned(), value.to_owned()))
        .collect();
    assert_eq!(future_annotations(source), expected);
}

#[test]
fn future_annotations_still_make_an_annotate_function() {
    let code = module("from __future__ import annotations\ndef f(a: int, *b: str) -> None: pass\n");
    let annotate = unit(&code, "f.__annotate__");
    assert!(
        !ops(annotate).contains(&Op::LOAD_GLOBAL),
        "nothing is evaluated"
    );
    assert!(
        !ops(annotate).contains(&Op::UNPACK),
        "a starred annotation is text too"
    );
    assert!(annotate.flags.contains(CodeFlags::FUTURE_ANNOTATIONS));
    let pairs = future_annotations(
        "from __future__ import annotations\ndef f(a: int, *b: *Ts) -> None: pass\n",
    );
    assert_eq!(pairs[1], ("b".to_owned(), "*Ts".to_owned()));
}

// ── closure-cell comprehension variables ───────────────────────────────────────────

#[test]
fn comprehension_cell_sharing_a_free_name_rebinds_the_closure_cell() {
    // Oracle: `outer()()` is `(1, [1, 1])`: the comprehension's `x` is the free `x`.
    let source = "\
def outer():
    x = 0
    def inner():
        r = [lambda: x for x in range(2)]
        return x, [q() for q in r]
    return inner
";
    let code = module(source);
    let inner = unit(&code, "outer.<locals>.inner");
    let all = ops(inner);
    assert!(
        !all.contains(&Op::MAKE_CELL),
        "no fresh cell: x is the closure cell"
    );
    assert_eq!(
        all.iter().filter(|&&op| op == Op::CLEAR).count(),
        1,
        "only `q` is saved and cleared"
    );
    let store = first(inner, Op::STORE_CELL);
    let cell = inner.cells[store.a];
    assert_eq!(
        (inner.name(cell.name), cell.source),
        ("x", CellSource::Closure(0))
    );
}

// ── §2.4.3: classes ──────────────────────────────────────────────────────────────

/// The names `STORE_NAME` binds, in code order.
fn stored_names(code: &CodeUnit) -> Vec<&str> {
    instructions(code)
        .into_iter()
        .filter(|ins| ins.op == Op::STORE_NAME)
        .map(|ins| code.name(NameIdx::new(ins.d as u32)))
        .collect()
}

/// The names in `__static_attributes__` of class body `class`.
fn static_attributes(class: &CodeUnit) -> Vec<&str> {
    let decoded = instructions(class);
    let store = decoded
        .iter()
        .position(|ins| {
            ins.op == Op::STORE_NAME
                && class.name(NameIdx::new(ins.d as u32)) == "__static_attributes__"
        })
        .expect("__static_attributes__ is stored");
    let load = &decoded[store - 1];
    assert_eq!(load.op, Op::LOAD_CONST);
    let Constant::Tuple(items) = &class.consts[load.d] else {
        panic!("a tuple constant")
    };
    items
        .iter()
        .map(|&item| text(&class.consts[item.index()]))
        .collect()
}

#[test]
fn class_contract_example() {
    let source =
        "@d\nclass C(B, metaclass=M):\n    x: int = 1\n    def m(self): return __class__\n";
    let code = module(source);
    assert_eq!(
        ops(&code),
        [
            Op::ENTER,
            Op::LOAD_NAME,
            Op::LOAD_BUILD_CLASS,
            Op::MAKE_FUNCTION,
            Op::LOAD_CONST,
            Op::LOAD_NAME,
            Op::LOAD_NAME,
            Op::CALL_KW,
            Op::CALL,
            Op::STORE_NAME,
            Op::RETURN_NONE,
        ]
    );
    let d = instructions(&code);
    assert_eq!(d[1].a, 3);
    assert_eq!(
        d[2].a, 8,
        "LOAD_BUILD_CLASS into the callee slot of window r6..r9"
    );
    assert_eq!(code.name(code.sites.global[d[2].d]), "__build_class__");
    assert_eq!(d[3].a, 10);
    assert_eq!(spec(&code, &d[3]), (FunctionInputs::empty(), 11, 0));
    assert_eq!((d[4].a, text(&code.consts[d[4].d])), (11, "C"));
    assert_eq!((d[7].a, d[7].b, d[7].c), (5, 10, 4), "CALL_KW r5, r10, #4");
    assert_eq!((d[8].a, d[8].b, d[8].c), (1, 5, 1));
    let class = unit(&code, "C");
    assert_eq!(
        ops(class),
        [
            Op::ENTER,
            Op::MAKE_CELL,
            Op::MAKE_CELL,
            Op::LOAD_NAME,
            Op::STORE_NAME,
            Op::LOAD_CONST,
            Op::STORE_NAME,
            Op::LOAD_SMALLINT,
            Op::STORE_NAME,
            Op::LOAD_LOCALS,
            Op::STORE_CELL,
            Op::LOAD_SMALLINT,
            Op::STORE_NAME,
            Op::CELL_REF,
            Op::MAKE_FUNCTION,
            Op::STORE_NAME,
            Op::CELL_REF,
            Op::MAKE_FUNCTION,
            Op::STORE_NAME,
            Op::LOAD_CONST,
            Op::STORE_NAME,
            Op::CELL_REF,
            Op::STORE_NAME,
            Op::CELL_REF,
            Op::STORE_NAME,
            Op::RETURN,
        ]
    );
    assert_eq!(
        stored_names(class),
        [
            "__module__",
            "__qualname__",
            "__firstlineno__",
            "x",
            "m",
            "__annotate_func__",
            "__static_attributes__",
            "__classdictcell__",
            "__classcell__",
        ]
    );
    let c = instructions(class);
    assert_eq!(c[7].d, 1, "__firstlineno__ is the decorator's line");
    assert_eq!(class.name(class.cells[c[23].d].name), "__class__");
    assert_eq!(c[25].a, c[23].a, "the class returns its __class__ cell");
    assert!(static_attributes(class).is_empty());
    let m = unit(&code, "C.m");
    assert_eq!(ops(m), [Op::ENTER, Op::LOAD_CELL, Op::RETURN]);
    assert!(m.flags.contains(CodeFlags::METHOD));
    let annotate = unit(&code, "C.__annotate__");
    assert_eq!(
        ops(annotate),
        [
            Op::ENTER,
            Op::BR_CMP_VK,
            Op::LOAD_COMMON_CONST,
            Op::RAISE,
            Op::LOAD_CONST,
            Op::LOAD_CELL,
            Op::LOAD_FROM_DICT_OR_GLOBALS,
            Op::BUILD_DICT,
            Op::RETURN,
        ]
    );
    assert_eq!(annotate.free_vars().collect::<Vec<_>>(), ["__classdict__"]);
}

#[test]
fn class_docstring_bases_with_stars_and_keywords() {
    let code = module("class C(A, *bs, k=1, **kw):\n    \"\"\"  doc\n      more\"\"\"\n");
    let all = ops(&code);
    for op in [
        Op::LOAD_BUILD_CLASS,
        Op::BUILD_LIST,
        Op::LIST_EXTEND,
        Op::DICT_MERGE,
        Op::CALL_EX,
    ] {
        assert!(all.contains(&op), "{op:?} in {all:?}");
    }
    let class = unit(&code, "C");
    assert_eq!(
        stored_names(class),
        [
            "__module__",
            "__qualname__",
            "__firstlineno__",
            "__doc__",
            "__static_attributes__"
        ]
    );
    let d = instructions(class);
    let doc = d
        .iter()
        .rfind(|ins| ins.op == Op::LOAD_CONST && matches!(class.consts[ins.d], Constant::Str(_)));
    assert_eq!(
        text(&class.consts[doc.expect("the docstring").d]),
        "doc\nmore"
    );
    assert_eq!(class.flags.bits() & 0x3ff, 0);
}

#[test]
fn static_attributes_follow_cpython() {
    // Oracle: ('a', 'b', 'c', 'i', 'k', 'o', 't', 'u', 'w', 'y'); `Inner` gets ('d',).
    let source = "\
class C:
    def f(self):
        self.b = 1
        self.a = 2
        self.z += 1
        self.y: int = 3
        (self.t, self.u) = 1, 2
        for self.w in (): pass
        def g():
            self.c = 3
        class Inner:
            def h(other):
                self.d = 4
                other.e = 5
            self.i = 6
        x = [self.k for self.k in ()]
        del self.q
    def s(this):
        this.n = 1
        self.o = 2
    self.p = 3
";
    let code = module(source);
    assert_eq!(
        static_attributes(unit(&code, "C")),
        ["a", "b", "c", "i", "k", "o", "t", "u", "w", "y"]
    );
    assert_eq!(static_attributes(unit(&code, "C.f.<locals>.Inner")), ["d"]);
}

#[test]
fn conditional_class_annotations_test_the_closed_over_set() {
    let code = module("class C:\n    x: int\n    if c:\n        y: str\n");
    let class = unit(&code, "C");
    let names: Vec<_> = class
        .cells
        .iter()
        .map(|cell| class.name(cell.name))
        .collect();
    assert_eq!(names, ["__classdict__", "__conditional_annotations__"]);
    assert!(ops(class).contains(&Op::BUILD_SET));
    assert!(stored_names(class).contains(&"__annotate_func__"));
    let annotate = unit(&code, "C.__annotate__");
    assert_eq!(
        annotate.free_vars().collect::<Vec<_>>(),
        ["__classdict__", "__conditional_annotations__"]
    );
    let all = ops(annotate);
    assert_eq!(all[4], Op::BUILD_DICT, "a dict started empty");
    assert_eq!(all.iter().filter(|&&op| op == Op::DICT_SET).count(), 2);
    let d = instructions(annotate);
    let tests: Vec<_> = d
        .iter()
        .filter(|ins| {
            ins.op == Op::BR_CMP_VK
                && abi::CmpFlags::from_u8(ins.c as u8)
                    .is_some_and(|flags| flags.op() == abi::CmpOp::In && flags.constant_left())
        })
        .collect();
    assert_eq!(tests.len(), 2);
    let sets: Vec<_> = d.iter().filter(|ins| ins.op == Op::DICT_SET).collect();
    assert_eq!(
        tests[0].target(),
        sets[0].end,
        "a missing entry skips its DICT_SET"
    );
    let loads_set = |ins: &Instruction| {
        ins.op == Op::LOAD_CELL
            && annotate.name(annotate.cells[ins.d].name) == "__conditional_annotations__"
    };
    assert!(d.iter().any(loads_set));
}

#[test]
fn module_annotations_prelude() {
    let code = module("\"\"\"doc\"\"\"\nx: int = 1\nif c:\n    y: str\n");
    assert_eq!(
        &ops(&code)[..5],
        [
            Op::ENTER,
            Op::MAKE_FUNCTION,
            Op::STORE_NAME,
            Op::BUILD_SET,
            Op::STORE_NAME
        ]
    );
    assert_eq!(
        &stored_names(&code)[..3],
        ["__annotate__", "__conditional_annotations__", "__doc__"]
    );
    let annotate = unit(&code, "__annotate__");
    assert_eq!(annotate.name(annotate.slot_names[0]), "format");
    let globals: Vec<_> = annotate
        .sites
        .global
        .iter()
        .map(|&name| annotate.name(name))
        .collect();
    assert_eq!(
        globals,
        [
            "__conditional_annotations__",
            "int",
            "__conditional_annotations__",
            "str"
        ]
    );
    let keys: Vec<_> = instructions(annotate)
        .iter()
        .filter(|ins| ins.op == Op::LOAD_CONST)
        .map(|ins| text(&annotate.consts[ins.d]).to_owned())
        .collect();
    assert_eq!(keys, ["x", "y"]);
}

#[test]
fn future_annotations_fill_the_annotations_dict_as_the_body_runs() {
    let source = "from __future__ import annotations\nx: list[int] = 1\nclass C:\n    a: 'q'\n";
    let code = module(source);
    let stored = stored_names(&code);
    assert!(!stored.contains(&"__annotate__"));
    assert_eq!(
        &stored[..2],
        ["__conditional_annotations__", "__annotations__"]
    );
    let all = ops(&code);
    assert_eq!(
        &all[..7],
        [
            Op::ENTER,
            Op::BUILD_SET,
            Op::STORE_NAME,
            Op::LOAD_LOCALS,
            Op::BR_CMP_VK,
            Op::BUILD_DICT,
            Op::STORE_NAME,
        ]
    );
    let d = instructions(&code);
    assert_eq!(
        d[4].target(),
        d[7].pc,
        "an existing __annotations__ is kept"
    );
    let store = first(&code, Op::SET_ITEM_K);
    assert_eq!(text(&code.consts[store.c]), "x");
    assert!(
        code.consts
            .iter()
            .any(|constant| matches!(constant, Constant::Str(_)) && text(constant) == "list[int]")
    );
    assert_eq!(code.children.len(), 1, "no __annotate__ code");
    let class = unit(&code, "C");
    assert!(!stored_names(class).contains(&"__annotate_func__"));
    assert!(ops(class).contains(&Op::LOAD_LOCALS));
    let store = first(class, Op::SET_ITEM_K);
    assert_eq!(text(&class.consts[store.c]), "a");
    assert!(
        class
            .consts
            .iter()
            .any(|constant| matches!(constant, Constant::Str(_)) && text(constant) == "'q'")
    );
}

// ── §2.4.4: generic classes and type aliases ────────────────────────────────────────

#[test]
fn type_alias_contract_example() {
    let code = module("type A = list[int]\n");
    assert_eq!(
        ops(&code),
        [
            Op::ENTER,
            Op::LOAD_CONST,
            Op::LOAD_CONST,
            Op::LOAD_NONE,
            Op::LOAD_CONST,
            Op::MAKE_FUNCTION,
            Op::CALL,
            Op::STORE_NAME,
            Op::RETURN_NONE,
        ]
    );
    let d = instructions(&code);
    assert_eq!(
        code.consts[d[1].d],
        Constant::Intrinsic(Intrinsic::TypeAlias)
    );
    assert_eq!((d[2].a, text(&code.consts[d[2].d])), (5, "A"));
    assert_eq!(d[3].a, 6);
    assert_eq!(spec(&code, &d[5]), (FunctionInputs::DEFAULTS, 8, 0));
    assert_eq!((d[6].a, d[6].b, d[6].c), (1, 5, 3));
    let value = unit(&code, "A");
    assert_eq!(value.name(value.slot_names[0]), ".format");
    assert_eq!(
        ops(value),
        [
            Op::ENTER,
            Op::BR_CMP_VK,
            Op::LOAD_COMMON_CONST,
            Op::RAISE,
            Op::LOAD_GLOBAL,
            Op::LOAD_GLOBAL,
            Op::GET_ITEM,
            Op::RETURN,
        ]
    );
}

#[test]
fn generic_type_alias() {
    let code = module("type A[V] = list[V]\n");
    assert_eq!(
        ops(&code),
        [
            Op::ENTER,
            Op::MAKE_FUNCTION,
            Op::CALL,
            Op::STORE_NAME,
            Op::RETURN_NONE
        ]
    );
    let params = unit(&code, "<generic parameters of A>");
    assert_eq!(
        ops(params),
        [
            Op::ENTER,
            Op::MAKE_CELL,
            Op::LOAD_CONST,
            Op::LOAD_CONST,
            Op::CALL,
            Op::STORE_CELL,
            Op::LOAD_CONST,
            Op::LOAD_CONST,
            Op::LOAD_CELL,
            Op::BUILD_TUPLE,
            Op::LOAD_CONST,
            Op::CELL_REF,
            Op::MAKE_FUNCTION,
            Op::CALL,
            Op::RETURN,
        ]
    );
    let value = unit(&code, "A");
    assert_eq!(value.free_vars().collect::<Vec<_>>(), ["V"]);
}

#[test]
fn type_alias_in_a_class_sees_the_class_namespace() {
    let code = module("class K:\n    type X = K\n");
    let class = unit(&code, "K");
    assert!(
        class
            .cells
            .iter()
            .any(|cell| class.name(cell.name) == "__classdict__")
    );
    let value = unit(&code, "K.X");
    assert_eq!(value.free_vars().collect::<Vec<_>>(), ["__classdict__"]);
    assert!(ops(value).contains(&Op::LOAD_FROM_DICT_OR_GLOBALS));
}

#[test]
fn generic_class_appends_its_generic_base() {
    let code = module("class C[T](B, metaclass=M): pass\n");
    assert_eq!(
        ops(&code),
        [
            Op::ENTER,
            Op::MAKE_FUNCTION,
            Op::CALL,
            Op::STORE_NAME,
            Op::RETURN_NONE
        ]
    );
    let params = unit(&code, "<generic parameters of C>");
    assert_eq!(
        ops(params),
        [
            Op::ENTER,
            Op::MAKE_CELL,
            Op::LOAD_CONST,
            Op::LOAD_CONST,
            Op::CALL,
            Op::MOVE,
            Op::BUILD_TUPLE,
            Op::STORE_CELL,
            Op::LOAD_BUILD_CLASS,
            Op::CELL_REF,
            Op::MAKE_FUNCTION,
            Op::LOAD_CONST,
            Op::LOAD_CONST,
            Op::LOAD_CELL,
            Op::CALL,
            Op::LOAD_GLOBAL,
            Op::MOVE,
            Op::LOAD_GLOBAL,
            Op::CALL_KW,
            Op::RETURN,
        ]
    );
    let p = instructions(params);
    assert_eq!(
        params.consts[p[12].d],
        Constant::Intrinsic(Intrinsic::SubscriptGeneric)
    );
    let names: Vec<_> = params
        .slot_names
        .iter()
        .map(|&name| params.name(name))
        .collect();
    assert_eq!(names, [".type_params", ".generic_base", "T"]);
    assert_eq!(
        p[14].a, 1,
        "Generic[*.type_params] is kept in .generic_base"
    );
    assert_eq!(p[16].d, 1, "and passed after the bases");
    assert_eq!(p[18].c, 5, "body, name, B, the generic base, metaclass");
    let class = unit(&code, "C");
    assert_eq!(
        stored_names(class),
        [
            "__module__",
            "__qualname__",
            "__firstlineno__",
            "__type_params__",
            "__static_attributes__"
        ]
    );
    assert!(ops(class).contains(&Op::LOAD_FROM_DICT_OR_DEREF));
    assert_eq!(class.free_vars().collect::<Vec<_>>(), [".type_params"]);
}

#[test]
fn generic_class_with_starred_bases_and_keywords() {
    let code = module("class C[T](*bs, **kw): pass\n");
    let params = unit(&code, "<generic parameters of C>");
    let all = ops(params);
    let tail = &all[all
        .iter()
        .position(|&op| op == Op::BUILD_LIST)
        .expect("the positional pack")..];
    assert_eq!(
        tail,
        [
            Op::BUILD_LIST,
            Op::LOAD_GLOBAL,
            Op::LIST_EXTEND,
            Op::LIST_APPEND,
            Op::BUILD_DICT,
            Op::LOAD_GLOBAL,
            Op::DICT_MERGE,
            Op::CALL_EX,
            Op::RETURN,
        ]
    );
    let d = instructions(params);
    let build = d
        .iter()
        .find(|ins| ins.op == Op::BUILD_LIST)
        .expect("the positional pack");
    assert_eq!(build.c, 2, "the body function and the name head the list");
}

#[test]
fn qualified_names_and_flags_of_generic_classes_and_methods() {
    let source = "\
class Box[T](list[T], metaclass=type):
    def m(self) -> T:
        self.v = 1
        return __class__
    class Nested[U]:
        def n[V](self, v: V) -> U: pass
";
    let code = module(source);
    let mut actual = Vec::new();
    qualnames_and_flags(&code, &mut actual);
    let expected = [
        ("<module>", 0x0),
        ("<generic parameters of Box>", 0x3),
        ("Box", 0x0),
        ("Box.m.__annotate__", 0x13),
        ("Box.m", 0x13),
        ("Box.<generic parameters of Nested>", 0x13),
        ("Box.Nested", 0x0),
        ("Box.Nested.<generic parameters of n>", 0x13),
        ("Box.Nested.n.__annotate__", 0x13),
        ("Box.Nested.n", 0x13),
    ];
    let expected: Vec<_> = expected
        .iter()
        .map(|&(name, flags)| (name.to_owned(), flags))
        .collect();
    assert_eq!(actual, expected);
    // Oracle: co_freevars / co_cellvars.
    let class = unit(&code, "Box");
    assert_eq!(class.free_vars().collect::<Vec<_>>(), [".type_params", "T"]);
    assert_eq!(
        unit(&code, "Box.m.__annotate__")
            .free_vars()
            .collect::<Vec<_>>(),
        ["T", "__classdict__"]
    );
    assert_eq!(static_attributes(class), ["v"]);
}

// ── the `from __future__ import annotations` unparser ──────────────────────────────

#[test]
fn unparser_matches_cpython_on_a_wide_set_of_expressions() {
    // Each case and the text CPython 3.14.6 stores for it as an annotation.
    let cases = [
        ("(a or b) and c", "(a or b) and c"),
        ("not (a and b)", "not (a and b)"),
        ("a and not b or c", "a and not b or c"),
        ("-(a ** b)", "-a ** b"),
        ("a ** b ** c", "a ** b ** c"),
        ("(a ** b) ** c", "(a ** b) ** c"),
        ("a if (b if c else d) else e", "a if (b if c else d) else e"),
        ("(a if b else c) if d else e", "(a if b else c) if d else e"),
        ("(lambda: 1)()", "(lambda: 1)()"),
        ("(a, b)[0]", "(a, b)[0]"),
        ("x[a, b]", "x[a, b]"),
        ("x[(a, b)]", "x[a, b]"),
        ("x[()]", "x[()]"),
        ("x[:]", "x[:]"),
        ("x[::]", "x[:]"),
        ("x[a:]", "x[a:]"),
        ("x[:b]", "x[:b]"),
        ("x[::c]", "x[::c]"),
        ("x[a:b, c]", "x[a:b, c]"),
        ("x[*a]", "x[*a,]"),
        ("x[*a, b]", "x[*a, b]"),
        ("(a < b) < c", "(a < b) < c"),
        ("a < (b < c)", "a < (b < c)"),
        ("a | b & c ^ d << e", "a | b & c ^ d << e"),
        ("(a | b) & c", "(a | b) & c"),
        ("a - (b - c)", "a - (b - c)"),
        ("(a - b) - c", "a - b - c"),
        ("a / (b * c)", "a / (b * c)"),
        ("~-a", "~-a"),
        ("not -a", "not -a"),
        ("-(not a)", "-(not a)"),
        ("f(x)[y].z", "f(x)[y].z"),
        ("f(*a, *b, **c, d=1)", "f(*a, *b, **c, d=1)"),
        ("f(a, b=1, *c)", "f(a, *c, b=1)"),
        ("[*a, b]", "[*a, b]"),
        ("{*a, b}", "{*a, b}"),
        ("{**a, 'b': 1}", "{**a, 'b': 1}"),
        (
            "{k: v for k, v in x if k if v}",
            "{k: v for k, v in x if k if v}",
        ),
        ("{a for a in b for c in d}", "{a for a in b for c in d}"),
        ("[a for a in b if c if d]", "[a for a in b if c if d]"),
        ("f\"{a!a}\"", "f'{a!a}'"),
        ("f\"{a:{b}{c}d}\"", "f'{a:{b}{c}d}'"),
        ("f\"{ {a: b} }\"", "f'{ {a: b}}'"),
        ("f\"{(lambda: 1)}\"", "f'{(lambda: 1)}'"),
        ("f\"{a=}\"", "f'a={a!r}'"),
        ("f\"{a!r:^10}\"", "f'{a!r:^10}'"),
        ("f'{\"q\"}'", "f\"{'q'}\""),
        ("\"a'b\\\"c\"", "'a\\'b\"c'"),
        ("b'\\''", "b\"'\""),
        ("0x10", "16"),
        ("1_000", "1000"),
        ("0o7", "7"),
        ("1+2j", "1 + 2j"),
        ("1.", "1.0"),
        (".5", "0.5"),
        ("1e-10", "1e-10"),
        ("1e100", "1e+100"),
        ("-1.5", "-1.5"),
        ("3.14159265358979", "3.14159265358979"),
        ("None", "None"),
        ("True", "True"),
        ("...", "..."),
        ("a.b.c", "a.b.c"),
        ("f(**a)", "f(**a)"),
        ("(*a,)", "(*a,)"),
        ("x if y else (lambda q: q)", "x if y else lambda q: q"),
        ("lambda *, a: a", "lambda*, a: a"),
        ("lambda a, /: a", "lambda a, /: a"),
        (
            "lambda a, b=1, /, c=2, *d, e, f=3, **g: 0",
            "lambda a, b=1, /, c=2, *d, e, f=3, **g: 0",
        ),
        ("lambda **k: 0", "lambda**k: 0"),
        ("(a for b in c if d)", "(a for b in c if d)"),
        ("[(a, b) for a, b in c]", "[(a, b) for a, b in c]"),
        ("a @ b", "a @ b"),
        ("a // b % c", "a // b % c"),
        ("a.b(c)[d:e]", "a.b(c)[d:e]"),
        ("(1).bit_length", "1 .bit_length"),
        ("1 .real.imag", "1 .real.imag"),
        ("\"\".join", "''.join"),
        ("x[a:b:c]", "x[a:b:c]"),
        ("x[-1]", "x[-1]"),
        ("-x[1]", "-x[1]"),
        ("(-x)[1]", "(-x)[1]"),
        ("t\"{a!r:{b}} {{c}}\"", "t'{a!r:{b}} {{c}}'"),
        ("t\"{ a }\"", "t'{ a }'"),
        ("f\"{x!s:{'>'}10}\"", "f\"{x!s:{'>'}10}\""),
        (
            "'\\x00\\u1234\\U0001F600\\t'",
            "'\\x00\u{1234}\u{1F600}\\t'",
        ),
        ("f\"a\" \"b\" f\"{c}\"", "f'ab{c}'"),
        ("u\"x\" \"y\"", "u'xy'"),
    ];
    let mut source = String::from("from __future__ import annotations\ndef f(\n");
    for (index, (case, _)) in cases.iter().enumerate() {
        writeln!(source, "    p{index}: {case},").expect("writing to a String");
    }
    source.push_str("): pass\n");
    let actual = future_annotations(&source);
    assert_eq!(actual.len(), cases.len());
    for ((key, value), (index, (case, expected))) in actual.iter().zip(cases.iter().enumerate()) {
        assert_eq!(key, &format!("p{index}"));
        assert_eq!(value, expected, "{case}");
    }
}
