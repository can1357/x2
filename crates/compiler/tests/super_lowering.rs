//! `super().attr` lowering to `LOAD_SUPER_ATTR`/`LOAD_SUPER_METHOD` (CPython 3.14's
//! `can_optimize_super_call`), and the cases that keep the plain call.

use abi::{Ins, Op};
use compiler::opflags::{SUPER_TWO_ARGS, SUPER_ZERO_ARGS};
use compiler::{CodeUnit, compile, verify};
use frontend::ast::Mode;
use frontend::parse::parse;
use frontend::symtable::build;

fn module(source: &str) -> CodeUnit {
    let mut ast = parse(source, Mode::Module).expect("source parses");
    let symbols = build(&mut ast).expect("symbols resolve");
    let code = compile(&ast, &symbols, "super.py").expect("source compiles");
    verify(&code).expect("compiled units verify");
    code
}

/// The unit with `qualname`, searched depth first.
fn unit<'a>(code: &'a CodeUnit, qualname: &str) -> &'a CodeUnit {
    fn find<'a>(code: &'a CodeUnit, qualname: &str) -> Option<&'a CodeUnit> {
        if &*code.qualname == qualname {
            return Some(code);
        }
        code.children.iter().find_map(|child| find(child, qualname))
    }
    find(code, qualname).unwrap_or_else(|| panic!("no unit {qualname}"))
}

/// `(pc, core word)` of every instruction.
fn instructions(code: &CodeUnit) -> Vec<(usize, Ins)> {
    let mut instructions = Vec::new();
    let mut pc = 0;
    while pc < code.code.len() {
        let mut word = code.code[pc];
        if word.op() == Some(Op::WIDE) {
            pc += 1;
            word = code.code[pc];
        }
        let op = word.op().expect("canonical instruction");
        instructions.push((pc, word));
        pc += op.words();
    }
    instructions
}

fn ops(code: &CodeUnit) -> Vec<Op> {
    instructions(code)
        .into_iter()
        .map(|(_, word)| word.op().expect("opcode"))
        .collect()
}

/// The one `LOAD_SUPER_*` instruction of `code`: its core word and X flags.
fn super_load(code: &CodeUnit) -> (Ins, u32) {
    let (pc, word) = instructions(code)
        .into_iter()
        .find(|(_, word)| matches!(word.op(), Some(Op::LOAD_SUPER_ATTR | Op::LOAD_SUPER_METHOD)))
        .expect("a LOAD_SUPER_* instruction");
    (word, code.code[pc + 1].bits())
}

const CLASSES: &str = "class A:\n    def m(self, *a): return a\n    x = 1\n";

#[test]
fn zero_argument_method_call_stages_super_class_cell_and_self() {
    let code = module(&format!(
        "{CLASSES}class B(A):\n    def m(self):\n        return super().m(1)\n"
    ));
    let method = unit(&code, "B.m");
    assert_eq!(
        ops(method),
        [
            Op::ENTER,
            Op::LOAD_GLOBAL,
            Op::LOAD_CELL,
            Op::MOVE,
            Op::LOAD_SUPER_METHOD,
            Op::LOAD_SMALLINT,
            Op::CALL_METHOD,
            Op::RETURN,
        ]
    );
    let words = instructions(method);
    let (global, cell, copy) = (words[1].1, words[2].1, words[3].1);
    let (load, flags) = super_load(method);
    assert_eq!(flags, SUPER_ZERO_ARGS);
    // The window: `super`, `__class__`, `self` in consecutive temporaries.
    assert_eq!(global.a(), load.b());
    assert_eq!(cell.a(), load.b() + 1);
    assert_eq!((copy.a(), copy.d()), (load.b() + 2, 0));
    assert_eq!(method.name(method.sites.attr[load.c()]), "m");
    // F6: the callable goes to the call window's callee slot, B - 2 of the CALL_METHOD.
    let call = words[6].1;
    assert_eq!(load.a() + 2, call.b());
}

#[test]
fn zero_argument_attribute_load_and_keyword_call() {
    let code = module(&format!(
        "{CLASSES}class B(A):\n def x(s): return super().x\n def k(s): return super().m(k=1)\n"
    ));
    let load = unit(&code, "B.x");
    assert_eq!(
        ops(load),
        [
            Op::ENTER,
            Op::LOAD_GLOBAL,
            Op::LOAD_CELL,
            Op::MOVE,
            Op::LOAD_SUPER_ATTR,
            Op::RETURN,
        ]
    );
    assert_eq!(super_load(load).1, SUPER_ZERO_ARGS);
    let keywords = unit(&code, "B.k");
    let ops = ops(keywords);
    assert!(ops.contains(&Op::LOAD_SUPER_METHOD), "{ops:?}");
    assert!(ops.contains(&Op::CALL_METHOD), "{ops:?}");
}

#[test]
fn two_argument_form_stages_its_arguments_in_order() {
    let code = module(&format!(
        "{CLASSES}class B(A):\n    def m(self):\n        return super(B, self).m()\n"
    ));
    let method = unit(&code, "B.m");
    assert_eq!(
        ops(method),
        [
            Op::ENTER,
            Op::LOAD_GLOBAL,
            Op::LOAD_GLOBAL,
            Op::MOVE,
            Op::LOAD_SUPER_METHOD,
            Op::CALL_METHOD,
            Op::RETURN,
        ]
    );
    assert_eq!(super_load(method).1, SUPER_TWO_ARGS);
    // A two-argument call needs no `__class__` cell, at module level either.
    let code = module(&format!(
        "{CLASSES}class B(A): pass\ndef f(b):\n    return super(B, b).x\n"
    ));
    assert!(ops(unit(&code, "f")).contains(&Op::LOAD_SUPER_ATTR));
}

#[test]
fn cases_cpython_does_not_optimise_keep_the_call() {
    for (source, qualname) in [
        // `super` bound locally, declared global, or mentioned by the module itself.
        (
            "class B:\n def m(self):\n  super = 1\n  return super().m()\n",
            "B.m",
        ),
        (
            "class B:\n def m(self):\n  global super\n  return super().m()\n",
            "B.m",
        ),
        (
            "super\nclass B:\n def m(self):\n  return super().m()\n",
            "B.m",
        ),
        // `__class__` itself, keyword or starred arguments, one argument.
        (
            "class B:\n def m(self):\n  return super().__class__\n",
            "B.m",
        ),
        ("class B:\n def m(self, a):\n  return super(*a).m\n", "B.m"),
        ("class B:\n def m(self):\n  return super(B, *()).m\n", "B.m"),
        ("class B:\n def m(self):\n  return super(B).m\n", "B.m"),
        // No positional parameter, or no `__class__` cell.
        ("class B:\n def m(*a):\n  return super().m()\n", "B.m"),
        (
            "class B:\n def m(s):\n  def f():\n   return super().m()\n",
            "B.m.<locals>.f",
        ),
        ("def f(self):\n return super().m()\n", "f"),
        // Not an attribute of the call.
        ("class B:\n def m(self):\n  return super()\n", "B.m"),
    ] {
        let code = module(source);
        let ops = ops(unit(&code, qualname));
        assert!(
            !ops.contains(&Op::LOAD_SUPER_ATTR) && !ops.contains(&Op::LOAD_SUPER_METHOD),
            "{source}: {ops:?}"
        );
    }
}

#[test]
fn nested_lambdas_and_comprehensions_follow_cpython() {
    // A nested function with a parameter, a lambda and an inlined comprehension see
    // `__class__` as free and have a first parameter; a generator expression's is `.0`.
    for (source, qualname) in [
        (
            "class B:\n def m(s):\n  def f(x):\n   return super().m()\n",
            "B.m.<locals>.f",
        ),
        ("class B:\n f = lambda self: super().x\n", "B.<lambda>"),
        (
            "class B:\n def m(self):\n  return [super().x for _ in self]\n",
            "B.m",
        ),
        (
            "class B:\n def m(self):\n  return (super().x for _ in self)\n",
            "B.m.<locals>.<genexpr>",
        ),
    ] {
        let code = module(source);
        let ops = ops(unit(&code, qualname));
        let lowered = ops.contains(&Op::LOAD_SUPER_ATTR) || ops.contains(&Op::LOAD_SUPER_METHOD);
        assert!(lowered, "{source}: {ops:?}");
    }
}
