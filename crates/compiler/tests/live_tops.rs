//! The live-top table of compiled code (codegen.md §1.3): exact enough that dead temporaries
//! fall outside it, never so small that a later read finds a cleared slot.

use abi::{Ins, Op};
use compiler::{CodeUnit, compile, live_tops, verify};
use frontend::ast::Mode;
use frontend::parse::parse;
use frontend::symtable::build;

fn module(source: &str) -> CodeUnit {
    let mut ast = parse(source, Mode::Module).expect("source parses");
    let symbols = build(&mut ast).expect("symbol table builds");
    fn materialize(unit: &mut CodeUnit) {
        assert!(unit.live_tops.is_empty());
        unit.live_tops = live_tops(unit).expect("emitted code has a live-top table");
        for child in &mut unit.children {
            materialize(child);
        }
    }
    let mut unit = compile(&ast, &symbols, "live.py").expect("source compiles");
    materialize(&mut unit);
    unit
}

fn function<'c>(module: &'c CodeUnit, name: &str) -> &'c CodeUnit {
    module
        .children
        .iter()
        .find(|child| &*child.name == name)
        .unwrap_or_else(|| panic!("no unit {name}"))
}

/// `(pc, op, core word)` of every instruction.
fn steps(code: &CodeUnit) -> Vec<(usize, Op, Ins)> {
    let mut steps = Vec::new();
    let mut pc = 0;
    while pc < code.code.len() {
        let word = code.code[pc];
        let op = word.op().expect("an opcode");
        assert_ne!(op, Op::WIDE, "these programs need no WIDE");
        steps.push((pc, op, word));
        pc += op.words();
    }
    steps
}

fn find(code: &CodeUnit, op: Op) -> Vec<(usize, Ins)> {
    steps(code)
        .into_iter()
        .filter(|&(_, found, _)| found == op)
        .map(|(pc, _, word)| (pc, word))
        .collect()
}

fn top(code: &CodeUnit, pc: usize) -> u32 {
    u32::from(code.live_tops[pc])
}

/// `code` with the live top of the instruction at `pc` lowered to `value`, which the verifier
/// must reject: some register the instruction touches, or a later read, needs it.
fn assert_tight(code: &CodeUnit, pc: usize, value: u32) {
    let mut lowered = code.clone();
    let op = code.code[pc].op().expect("an opcode");
    let value = u16::try_from(value).expect("small frame");
    lowered.live_tops[pc..pc + op.words()].fill(value);
    let error = verify(&lowered).expect_err("a live top below a live register is rejected");
    assert_eq!(error.rule, "live", "{error}");
}

#[test]
fn every_unit_has_a_verified_table() {
    for source in [
        "x = f(g(1), h(2))\n",
        "def f(a):\n    for y in a:\n        yield y\n",
        "async def f(a):\n    async for y in a:\n        await y\n    async with a as b:\n        return b\n",
        "def f():\n    try:\n        g()\n    except E as e:\n        h(e)\n    finally:\n        z()\n",
        "def f(x):\n    match x:\n        case [1, *r] if r: return r\n        case {'k': v}: return v\n        case C(a, b=c): return c\n",
        "def f(a):\n    return {k: [v for v in a if v] for k in a}\n",
        "class C:\n    x: int = 1\n    def m(self, *a, **k): return super().m(*a, **k)\n",
        "def f(a):\n    return (y async for y in a)\n",
        "def f(a, b):\n    with a as x, b as y:\n        return x, y\n",
    ] {
        let module = module(source);
        assert_eq!(verify(&module), Ok(()), "{source}");
        let mut pending = vec![&module];
        while let Some(unit) = pending.pop() {
            assert_eq!(
                unit.live_tops.len(),
                unit.code.len(),
                "{source}: {}",
                unit.qualname
            );
            assert!(
                unit.live_tops
                    .iter()
                    .all(|&top| unit.nlocals <= u32::from(top) && u32::from(top) <= unit.framesize),
                "{source}: {}",
                unit.qualname
            );
            pending.extend(&unit.children);
        }
    }
}

#[test]
fn a_dead_argument_copy_is_above_the_next_calls_top() {
    // `o = C(); r = weakref.ref(o); del o; gc.collect()`: the copy of `o` staged for the first
    // call must not stay a root during the second.
    let module = module("def f(o):\n    g(o)\n    h()\n");
    let f = function(&module, "f");
    let [(_, first), (second_pc, second)] = find(f, Op::CALL)[..] else {
        panic!("two calls")
    };
    assert_eq!(first.b(), second.b(), "both windows start at the same base");
    let copy = first.b() as u32;
    assert_eq!(
        top(f, second_pc),
        second.b() as u32,
        "callee and header only"
    );
    assert!(copy >= top(f, second_pc));
    assert_tight(f, second_pc, top(f, second_pc) - 1);
}

#[test]
fn a_nested_call_keeps_the_outer_arguments_live() {
    let module = module("def f(a):\n    return g(a, h(a))\n");
    let f = function(&module, "f");
    let [(inner_pc, _), (_, outer)] = find(f, Op::CALL)[..] else {
        panic!("two calls")
    };
    let staged = outer.b() as u32;
    assert!(top(f, inner_pc) > staged, "the staged `a` stays a root");
    assert_tight(f, inner_pc, staged);
}

#[test]
fn a_for_loop_keeps_its_iterator_live_through_the_body() {
    let module = module("def f(a):\n    for y in a:\n        z = y\n");
    let f = function(&module, "f");
    let [(_, next)] = find(f, Op::ITER_NEXT)[..] else {
        panic!("one ITER_NEXT")
    };
    let iterator = next.b() as u32;
    assert!(iterator >= f.nlocals);
    let (body, _, _) = steps(f)
        .into_iter()
        .find(|&(_, op, word)| matches!(op, Op::MOVE | Op::LOAD_LOCAL) && word.a() == 2)
        .expect("z = y");
    assert_eq!(top(f, body), iterator + 1);
    assert_tight(f, body, iterator);
}

#[test]
fn a_with_body_keeps_the_exit_live() {
    let module = module("def f(m):\n    with m:\n        x = 1\n");
    let f = function(&module, "f");
    let [(_, enter)] = find(f, Op::WITH_ENTER)[..] else {
        panic!("one WITH_ENTER")
    };
    let exit = enter.a() as u32;
    let (body, _, _) = steps(f)
        .into_iter()
        .find(|&(_, op, word)| op == Op::LOAD_SMALLINT && word.a() == 1)
        .expect("x = 1");
    assert_eq!(top(f, body), exit + 1);
    assert_tight(f, body, exit);
}

#[test]
fn a_pending_return_value_stays_live_through_finally() {
    let module = module("def f():\n    try:\n        return g()\n    finally:\n        x = 1\n");
    let f = function(&module, "f");
    let [(_, ret)] = find(f, Op::RETURN)[..] else {
        panic!("one RETURN")
    };
    let value = ret.a() as u32;
    let (copy, _, _) = steps(f)
        .into_iter()
        .find(|&(_, op, word)| op == Op::LOAD_SMALLINT && word.a() == 0)
        .expect("the normal-path copy of x = 1");
    assert!(top(f, copy) > value);
    assert_tight(f, copy, value);
}

#[test]
fn an_inlined_comprehension_keeps_its_result_and_iterator_live() {
    let module = module("def f(a):\n    return [y for y in a]\n");
    let f = function(&module, "f");
    let [(append_pc, append)] = find(f, Op::LIST_APPEND)[..] else {
        panic!("one LIST_APPEND")
    };
    let [(_, next)] = find(f, Op::ITER_NEXT)[..] else {
        panic!("one ITER_NEXT")
    };
    // The outer value of `y`, saved above the iterator, is live too until the loop restores it.
    let [(_, save)] = find(f, Op::MOVE)
        .into_iter()
        .filter(|&(pc, _)| pc < append_pc)
        .collect::<Vec<_>>()[..]
    else {
        panic!("one save before the loop")
    };
    let highest = (append.a() as u32)
        .max(next.b() as u32)
        .max(save.a() as u32);
    assert_eq!(top(f, append_pc), highest + 1);
    assert_tight(f, append_pc, highest);
}

#[test]
fn a_suspended_generator_keeps_its_iterator() {
    // The image of a generator suspended at YIELD keeps only the slots below its live top.
    let module = module("def f(a):\n    for y in a:\n        yield y\n");
    let f = function(&module, "f");
    let [(yield_pc, _)] = find(f, Op::YIELD)[..] else {
        panic!("one YIELD")
    };
    let [(_, next)] = find(f, Op::ITER_NEXT)[..] else {
        panic!("one ITER_NEXT")
    };
    let iterator = next.b() as u32;
    assert!(top(f, yield_pc) > iterator);
    assert_tight(f, yield_pc, iterator);
}

#[test]
fn an_await_keeps_its_delegate_and_value_live() {
    let module = module("async def f(a):\n    return await a\n");
    let f = function(&module, "f");
    let [(yield_pc, delegated)] = find(f, Op::YIELD)[..] else {
        panic!("one YIELD")
    };
    let value = delegated.a() as u32;
    assert_eq!(top(f, yield_pc), value + 1, "delegate at A-1, value at A");
    assert_tight(f, yield_pc, value);
}

#[test]
fn a_match_keeps_the_subject_live_across_cases() {
    let module = module(
        "def f():\n    match g():\n        case [a, b]: return a\n        case _: return 0\n",
    );
    let f = function(&module, "f");
    let [(match_pc, matched)] = find(f, Op::MATCH_SEQUENCE)[..] else {
        panic!("one MATCH_SEQUENCE")
    };
    let subject = matched.d() as u32;
    assert!(subject >= f.nlocals, "the subject is a temporary");
    assert!(top(f, match_pc) > subject);
    assert_tight(f, match_pc, subject);
}

#[test]
fn live_sets_follow_a_for_loop_and_print_through_dump_live() {
    let module = module(
        "def f(n):\n    t = 0\n    for i in range(n):\n        t = t + i * 2\n    return t\n",
    );
    let code = function(&module, "f");
    let sets = compiler::live_sets(code).expect("emitted code has live sets");
    let temporaries = |pc: u32| -> Vec<u32> {
        let index = sets.index_of(pc).expect("an instruction start");
        sets.registers(index)
            .filter(|&reg| reg >= code.nlocals)
            .collect()
    };
    let loop_pc = code.loops[0];
    let (header_pc, header_row) = sets.loop_headers()[0];
    assert_eq!(header_pc, loop_pc);
    assert_eq!(sets.index_of(loop_pc), Some(header_row));
    // Around the back edge only the iterator is live. The body snapshots `t` at the header
    // (the product's `__mul__` could rebind it through `frame.f_locals`), then writes the
    // product temporary; the add reads both.
    let iterator = find(code, Op::GET_ITER)[0].1.a() as u32;
    assert_eq!(temporaries(loop_pc), vec![iterator]);
    let (add_pc, add) = find(code, Op::ADDVV)[0];
    let mut expected = vec![iterator, add.b() as u32, add.c() as u32];
    expected.sort_unstable();
    assert_eq!(temporaries(add_pc as u32), expected);
    let (return_pc, _) = find(code, Op::RETURN)[0];
    assert!(temporaries(return_pc as u32).is_empty());
    for index in 0..sets.len() {
        assert!(
            (0..code.nlocals).all(|reg| sets.contains(index, reg)),
            "fixed slots are always live"
        );
    }
    let dump = compiler::dump_live(&module);
    assert!(dump.contains("code f name=f file=live.py line=1\n  nlocals=3 framesize=8\n"));
    assert!(dump.contains(&format!("  {loop_pc:5}  {:<24} {{r{iterator}}}\n", "MOVE")));
    assert!(dump.contains(&format!("  loops: {loop_pc} {{r{iterator}}}\n")));
}
