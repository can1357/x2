//! Structural pattern shapes and CPython 3.14 compile-time diagnostics.

use abi::Op;
use compiler::{CodeUnit, Constant, compile, verify};
use frontend::SyntaxError;
use frontend::ast::Mode;
use frontend::parse::parse;
use frontend::symtable::build;

fn module(source: &str) -> Result<CodeUnit, SyntaxError> {
    let mut ast = parse(source, Mode::Module)?;
    let symbols = build(&mut ast)?;
    let code = compile(&ast, &symbols, "pattern.py")?;
    verify(&code).expect("the entire code tree verifies");
    Ok(code)
}

fn function(source: &str) -> CodeUnit {
    let mut module = module(source).expect("source compiles");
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

#[test]
fn match_contract_example() {
    let code = function(
        "def f(x):\n match x:\n  case [1, *r] if r: g(r)\n  case C(a, b=c): g(c)\n  case _: pass\n",
    );
    let ops = instructions(&code)
        .iter()
        .map(|&(_, op)| op)
        .collect::<Vec<_>>();
    assert_eq!(
        ops,
        [
            Op::ENTER,
            // The subject `x` needs no instruction: its line marker.
            Op::NOP,
            Op::MATCH_SEQUENCE,
            Op::BR_FALSE,
            Op::GET_LEN,
            Op::BR_CMP_VK,
            Op::UNPACK_EX,
            Op::BR_CMP_VK,
            Op::MOVE,
            Op::BR_FALSE,
            Op::LOAD_GLOBAL,
            Op::MOVE,
            Op::CALL,
            // Each jump out of a case reaches the implicit return: a copy of it.
            Op::RETURN_NONE,
            Op::LOAD_GLOBAL,
            Op::MATCH_CLASS,
            Op::BR_CMP_VK,
            Op::UNPACK,
            Op::MOVE,
            Op::MOVE,
            Op::LOAD_GLOBAL,
            Op::MOVE,
            Op::CALL,
            Op::RETURN_NONE,
            // `case _: pass` keeps its line.
            Op::NOP,
            Op::RETURN_NONE,
        ],
    );
    assert!(code.exceptions.is_empty());
    let spec = code
        .consts
        .iter()
        .find_map(|constant| match constant {
            Constant::ClassPattern(spec) => Some(spec),
            _ => None,
        })
        .expect("a class pattern spec exists");
    assert_eq!(spec.positional, 1);
    assert_eq!(
        spec.keywords
            .iter()
            .map(|&name| code.name(name))
            .collect::<Vec<_>>(),
        ["b"]
    );
}

#[test]
fn every_pattern_kind_lowers() {
    let code = function(
        "def f(subject):\n match subject:\n  case None: pass\n  case True: pass\n  case False: pass\n  case -2: pass\n  case 1+2j: pass\n  case b'bytes': pass\n  case 'text': pass\n  case pkg.tag: pass\n  case []: pass\n  case [head, *tail, last]: pass\n  case [*_, 1]: pass\n  case {'k': v, 'j': w, **rest}: pass\n  case {pkg.key: value}: pass\n  case C(a, attr=[b]) as whole: pass\n  case [left, right] | (right, left): pass\n  case capture if guard(capture): pass\n  case _: pass\n",
    );
    let ops = instructions(&code)
        .iter()
        .map(|&(_, op)| op)
        .collect::<Vec<_>>();
    for required in [
        Op::BR_CMP_VK,
        Op::BR_CMP_VV,
        Op::MATCH_SEQUENCE,
        Op::UNPACK_EX,
        Op::MATCH_MAPPING,
        Op::MATCH_KEYS,
        Op::MATCH_CLASS,
        Op::DICT_UPDATE,
        Op::DEL_ITEM,
    ] {
        assert!(ops.contains(&required), "missing {required:?}");
    }
    assert!(code.exceptions.is_empty());
}

#[test]
fn or_patterns_use_first_alternative_binding_order() {
    let code = module("match subject:\n case [a,b] | (b,a): use(a,b)\n").expect("source compiles");
    let bindings = instructions(&code)
        .iter()
        .filter(|&&(_, op)| op == Op::STORE_NAME)
        .map(|&(pc, _)| &*code.names[code.code[pc].d()])
        .collect::<Vec<_>>();
    assert_eq!(bindings, ["a", "b"]);
    let unpacks = instructions(&code)
        .iter()
        .filter(|&&(_, op)| op == Op::UNPACK)
        .count();
    assert_eq!(unpacks, 2);
}

#[test]
fn nested_or_and_as_captures_keep_source_order() {
    let code = module("match subject:\n case ([a,b] | (b,a)) as whole: use(a,b,whole)\n")
        .expect("source compiles");
    let bindings = instructions(&code)
        .iter()
        .filter(|&&(_, op)| op == Op::STORE_NAME)
        .map(|&(pc, _)| &*code.names[code.code[pc].d()])
        .collect::<Vec<_>>();
    assert_eq!(bindings, ["a", "b", "whole"]);
}

#[test]
fn guard_runs_after_capture_stores_and_subject_runs_once() {
    let code = module("match subject():\n case [a] if guard(a): use(a)\n case _: pass\n")
        .expect("source compiles");
    let decoded = instructions(&code);
    let loads = decoded
        .iter()
        .filter(|&&(_, op)| op == Op::LOAD_NAME)
        .map(|&(pc, _)| (pc, &*code.names[code.code[pc].d()]))
        .collect::<Vec<_>>();
    assert_eq!(
        loads.iter().filter(|&&(_, name)| name == "subject").count(),
        1
    );
    let stored = decoded
        .iter()
        .find(|&&(_, op)| op == Op::STORE_NAME)
        .expect("capture store")
        .0;
    let guard = loads
        .iter()
        .find(|&&(_, name)| name == "guard")
        .expect("guard evaluated")
        .0;
    assert!(stored < guard);
    assert!(
        !decoded
            .iter()
            .any(|&(_, op)| matches!(op, Op::DELETE_NAME | Op::DELETE_LOCAL))
    );
}

#[test]
fn capture_rebinding_subject_and_walrus_guards_snapshot_it() {
    for source in [
        "def f(x):\n match x:\n  case [x] if False: pass\n  case _: use(x)\n",
        "def f(x):\n match x:\n  case 1 if (x := 2): pass\n  case _: use(x)\n",
    ] {
        let code = function(source);
        assert_eq!(code.code[1].op(), Some(Op::MOVE));
        assert_eq!(
            code.code[1].d(),
            0,
            "snapshot the original subject parameter"
        );
    }
}

#[test]
fn mapping_capture_order_and_dynamic_keys() {
    let code = module("match subject:\n case {pkg.k: v, 'j': w, **rest}: use(v,w,rest)\n")
        .expect("source compiles");
    let bindings = instructions(&code)
        .iter()
        .filter(|&&(_, op)| op == Op::STORE_NAME)
        .map(|&(pc, _)| &*code.names[code.code[pc].d()])
        .collect::<Vec<_>>();
    assert_eq!(bindings, ["v", "w", "rest"]);
    let ops = instructions(&code)
        .iter()
        .map(|&(_, op)| op)
        .collect::<Vec<_>>();
    assert!(ops.contains(&Op::BUILD_TUPLE));
    assert_eq!(ops.iter().filter(|&&op| op == Op::DEL_ITEM).count(), 2);
}

#[test]
fn empty_mapping_patterns_do_not_call_len_or_get() {
    for pattern in ["{}", "{**rest}"] {
        let code = function(&format!("def f(x):\n match x:\n  case {pattern}: pass\n"));
        let ops = instructions(&code)
            .iter()
            .map(|&(_, op)| op)
            .collect::<Vec<_>>();
        assert!(ops.contains(&Op::MATCH_MAPPING));
        assert!(!ops.contains(&Op::GET_LEN));
        assert!(!ops.contains(&Op::MATCH_KEYS));
    }
}

#[test]
fn class_keyword_names_are_not_private_mangled() {
    let code = module("class C:\n def f(self,x):\n  match x:\n   case C(__x=value): pass\n")
        .expect("source compiles");
    let method = code
        .children
        .iter()
        .find(|unit| &*unit.name == "C")
        .expect("class body")
        .children
        .iter()
        .find(|unit| &*unit.name == "f")
        .expect("method");
    let keyword = method.consts.iter().find_map(|constant| match constant {
        Constant::ClassPattern(spec) => Some(method.name(spec.keywords[0])),
        _ => None,
    });
    assert_eq!(keyword, Some("__x"));
}

#[test]
fn all_pattern_diagnostics_have_oracle_messages_and_lines() {
    let cases = [
        (
            "match x:\n case capture: pass\n case _: pass\n",
            "name capture 'capture' makes remaining patterns unreachable",
            2,
        ),
        (
            "match x:\n case _: pass\n case 1: pass\n",
            "wildcard makes remaining patterns unreachable",
            2,
        ),
        (
            "match x:\n case [\n  a,\n  a\n ]: pass\n",
            "multiple assignments to name 'a' in pattern",
            4,
        ),
        (
            "match x:\n case [x] | [y]: pass\n",
            "alternative patterns bind different names",
            2,
        ),
        (
            "match x:\n case [\n  *a,\n  *b\n ]: pass\n",
            "multiple starred names in sequence pattern",
            2,
        ),
        (
            "match x:\n case {\n  'k': a,\n  'k': b\n }: pass\n",
            "mapping pattern checks duplicate key ('k')",
            2,
        ),
        (
            "match x:\n case C(\n  a=x,\n  a=y\n ): pass\n",
            "attribute name repeated in class pattern: a",
            4,
        ),
        (
            "match x:\n case (\n  x\n  |1\n ): pass\n",
            "name capture 'x' makes remaining patterns unreachable",
            3,
        ),
        (
            "match x:\n case f'x': pass\n",
            "patterns may only match literals and attribute lookups",
            2,
        ),
        (
            "match x:\n case {\n  t'x': value\n }: pass\n",
            "mapping pattern keys may only match literals and attribute lookups",
            3,
        ),
    ];
    for (source, message, line) in cases {
        let error = module(source).expect_err("pattern must be rejected");
        assert_eq!(&*error.message, message, "{source}");
        assert_eq!(error.line, line, "{source}");
    }
}

#[test]
fn dead_match_and_handler_bodies_still_validate_patterns() {
    for source in [
        "def f():\n return\n match x:\n  case [a,a]: pass\n",
        "def f():\n return\n try: pass\n except E:\n  match x:\n   case [a,a]: pass\n",
    ] {
        let error = module(source).expect_err("dead pattern is invalid");
        assert_eq!(
            &*error.message,
            "multiple assignments to name 'a' in pattern"
        );
    }
}

#[test]
fn mapping_duplicate_keys_use_python_numeric_equality_and_repr() {
    for (keys, shown) in [
        ("1:a, True:b", "True"),
        ("1:a, 1.0:b", "1.0"),
        ("0:a, -0.0:b", "-0.0"),
        ("1:a, 1+0j:b", "(1+0j)"),
        ("1+2j:a, 1+2j:b", "(1+2j)"),
        ("-0.0+0j:a, -0.0+0j:b", "0j"),
        ("1-0j:a, 1-0j:b", "(1-0j)"),
        ("1e999:a, 1e999:b", "inf"),
        (
            "18446744073709551616:a, 1.8446744073709552e19:b",
            "1.8446744073709552e+19",
        ),
        ("'a\\\'b':a, \"a'b\":b", "\"a'b\""),
        ("b'\\xff':a, b'\\xff':b", "b'\\xff'"),
        ("'\\ud800':a, '\\ud800':b", "'\\ud800'"),
        ("'\\u0300':a, '\\u0300':b", "'\u{300}'"),
    ] {
        let error =
            module(&format!("match x:\n case {{{keys}}}: pass\n")).expect_err("keys compare equal");
        assert_eq!(
            &*error.message,
            format!("mapping pattern checks duplicate key ({shown})")
        );
        assert_eq!(error.line, 2);
    }
    module("match x:\n case {9007199254740993:a, 9007199254740992.0:b}: pass\n")
        .expect("unequal numeric keys remain distinct");
    let oversized = "9".repeat(400);
    let error = module(&format!("match x:\n case {oversized}+1j: pass\n"))
        .expect_err("overflow prevents a complex literal");
    assert_eq!(
        &*error.message,
        "patterns may only match literals and attribute lookups"
    );
}
