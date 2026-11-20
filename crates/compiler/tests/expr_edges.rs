//! Boundary cases for expression windows, folding and source positions.

use abi::Op;
use compiler::{CodeUnit, Constant, Int, compile, verify};
use frontend::ast::Mode;
use frontend::parse::parse;
use frontend::symtable::build;

fn code(source: &str) -> CodeUnit {
    let mut ast = parse(source, Mode::Module).expect("parses");
    let symbols = build(&mut ast).expect("symbols");
    let mut unit = compile(&ast, &symbols, "edges.py").expect("compiles");
    verify(&unit).expect("verifies");
    unit.children.remove(0)
}

fn ops(unit: &CodeUnit) -> Vec<Op> {
    let mut pc = 0;
    let mut result = Vec::new();
    while pc < unit.code.len() {
        if unit.code[pc].op() == Some(Op::WIDE) {
            pc += 1;
        }
        let op = unit.code[pc].op().expect("opcode");
        result.push(op);
        pc += op.words();
    }
    result
}

#[test]
fn empty_builders_and_static_strings_have_valid_windows() {
    for source in [
        "def f(): return []\n",
        "def f(): return {}\n",
        "def f(): return ()\n",
        "def f(): return f''\n",
        "def f(): return t''\n",
        "def f(): return t'abc'\n",
        "def f(x): return [*x]\n",
        "def f(x): return {*x}\n",
        "def f(x): return {**x}\n",
    ] {
        let _ = code(source);
    }
}

#[test]
fn ordinary_display_builders_take_one_consecutive_window() {
    for (display, opcode) in [
        ("[a, b]", Op::BUILD_LIST),
        ("(a, b)", Op::BUILD_TUPLE),
        ("{a, b}", Op::BUILD_SET),
        ("{a: b}", Op::BUILD_DICT),
    ] {
        let unit = code(&format!("def f(a, b): return {display}\n"));
        assert_eq!(ops(&unit).iter().filter(|&&op| op == opcode).count(), 1);
    }
}

#[test]
fn displays_of_consecutive_bound_locals_read_them_in_place() {
    for display in ["(a, b)", "[a, b]", "[a]"] {
        let unit = code(&format!("def f(a, b): return {display}\n"));
        let ops = ops(&unit);
        assert_eq!(ops.len(), 3, "{display}: {ops:?}");
        assert_eq!(unit.code[1].b(), 0, "{display} builds from r0 in place");
    }
    // Out of slot order, a maybe-unbound local, or a set (hashing may run Python) still copy
    // into a window of temporaries.
    for source in [
        "def f(a, b): return (b, a)\n",
        "def f(a, b):\n    if a:\n        c = 1\n    return (b, c)\n",
        "def f(a, b): return {a, b}\n",
    ] {
        let unit = code(source);
        assert!(
            ops(&unit)
                .iter()
                .any(|&op| matches!(op, Op::MOVE | Op::LOAD_LOCAL)),
            "{source}"
        );
    }
}

#[test]
fn integer_unary_folding_crosses_small_and_big_boundaries() {
    for (expression, expected) in [
        ("-9223372036854775808", Int::Small(i64::MIN)),
        ("--9223372036854775808", Int::from_limbs(&[0, 0x8000_0000])),
        ("~-9223372036854775809", Int::from_limbs(&[0, 0x8000_0000])),
        (
            "~18446744073709551615",
            Int::from_limbs(&[0, 0, 1]).negated(),
        ),
    ] {
        let unit = code(&format!("def f(): return {expression}\n"));
        assert_eq!(ops(&unit), [Op::ENTER, Op::LOAD_CONST, Op::RETURN]);
        assert!(unit.consts.contains(&Constant::Int(expected)));
    }
}

#[test]
fn direct_keyword_attribute_call_uses_the_method_window() {
    let unit = code("def f(o): return o.m(1, k=2)\n");
    let ops = ops(&unit);
    assert!(ops.contains(&Op::LOAD_METHOD) && ops.contains(&Op::CALL_METHOD));
    assert!(!ops.contains(&Op::LOAD_ATTR) && !ops.contains(&Op::CALL_KW));
    let names = unit.sites.call[0].kwnames.expect("keyword method site");
    let Constant::KwNames(names) = &unit.consts[names.index()] else {
        panic!("keyword names constant");
    };
    assert_eq!(names.len(), 1);
    assert_eq!(&*unit.names[names[0].index()], "k");
}

#[test]
fn starred_positionals_precede_textually_earlier_keyword_values() {
    let unit = code("def f(g, keyword, positional): return g(k=keyword(), *positional())\n");
    // The parameter slots make the two otherwise identical nested calls distinguishable.
    let moves: Vec<_> = unit
        .code
        .iter()
        .filter(|word| word.op() == Some(Op::MOVE))
        .collect();
    let positional = moves
        .iter()
        .position(|word| word.d() == 2)
        .expect("positional callee staged");
    let keyword = moves
        .iter()
        .position(|word| word.d() == 1)
        .expect("keyword callee staged");
    assert!(positional < keyword);
}

#[test]
fn chained_walrus_and_nested_boolean_calls_keep_register_ownership() {
    for source in [
        "def f(x): return x < (x := 2) < (x := 3)\n",
        "def f(a, b, c, g): return g(a or b, b if a else c, a and g(c))\n",
        "def f(a, b, c, g): return (a + g()) < (b + g()) < (c + g())\n",
        "def f(g, a, b): return g(*a, **b) if (x := g()) else (x and g())\n",
        "def f(x, w): return f'{(x := w)!r:{(w := x)}}'\n",
        "def f(x, w): return t'{(x := w)!r:{(w := x)}}'\n",
    ] {
        let _ = code(source);
    }
}

#[test]
fn raising_attribute_has_its_own_source_span() {
    let unit = code("def f(a):\n return a.missing + 1\n");
    let pc = unit
        .code
        .iter()
        .position(|word| word.op() == Some(Op::LOAD_ATTR))
        .expect("attribute") as u32;
    let position = unit
        .positions
        .iter()
        .rev()
        .find(|entry| entry.pc <= pc)
        .expect("position")
        .location;
    assert_eq!((position.line, position.col, position.end_col), (2, 8, 17));
}
