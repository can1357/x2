//! Injected positional arguments in generic class construction.

use abi::{Ins, Op};
use compiler::{CodeUnit, compile, verify};
use frontend::ast::Mode;
use frontend::parse::parse;
use frontend::symtable::build;

fn generic(source: &str) -> CodeUnit {
    let mut ast = parse(source, Mode::Module).expect("generic class parses");
    let symbols = build(&mut ast).expect("generic class resolves");
    let mut unit = compile(&ast, &symbols, "injected.py").expect("generic class compiles");
    verify(&unit).expect("generic class verifies");
    unit.children.remove(0)
}

fn instructions(unit: &CodeUnit) -> Vec<Ins> {
    let mut result = Vec::new();
    let mut pc = 0;
    while pc < unit.code.len() {
        let word = unit.code[pc];
        let op = word.op().expect("instruction");
        assert_ne!(op, Op::WIDE, "these examples need no widened operands");
        result.push(word);
        pc += op.words();
    }
    result
}

fn generic_slot(unit: &CodeUnit) -> usize {
    unit.slot_names
        .iter()
        .position(|&name| unit.name(name) == ".generic_base")
        .expect("injected generic-base local")
}

fn global_load(unit: &CodeUnit, words: &[Ins], name: &str) -> usize {
    words
        .iter()
        .position(|word| {
            word.op() == Some(Op::LOAD_GLOBAL) && unit.name(unit.sites.global[word.d()]) == name
        })
        .expect("global expression evaluated")
}

#[test]
fn plain_call_injects_after_bases_and_before_keywords() {
    let unit = generic("class C[T](base(), metaclass=meta()): pass\n");
    let words = instructions(&unit);
    let call = words
        .iter()
        .find(|word| word.op() == Some(Op::CALL_KW))
        .expect("class keyword call");
    assert_eq!(call.c(), 5, "body, name, base, injected base, metaclass");
    let injected = words
        .iter()
        .position(|word| {
            word.op() == Some(Op::MOVE)
                && word.a() == call.b() + 3
                && word.d() == generic_slot(&unit)
        })
        .expect("injected positional slot");
    assert!(global_load(&unit, &words, "base") < injected);
    assert!(injected < global_load(&unit, &words, "meta"));
    assert!(!words.iter().any(|word| word.op() == Some(Op::LIST_APPEND)));
}

#[test]
fn star_only_call_extends_then_appends_the_injected_base() {
    let unit = generic("class C[T](*bases()): pass\n");
    let words = instructions(&unit);
    let call = words
        .iter()
        .find(|word| word.op() == Some(Op::CALL_EX))
        .expect("expanded class call");
    let extended = words
        .iter()
        .position(|word| word.op() == Some(Op::LIST_EXTEND) && word.a() == call.b())
        .expect("base expansion");
    let injected = words
        .iter()
        .position(|word| {
            word.op() == Some(Op::LIST_APPEND)
                && word.a() == call.b()
                && word.d() == generic_slot(&unit)
        })
        .expect("generic base appended");
    assert!(extended < injected);
    assert!(
        words[injected + 1..]
            .iter()
            .any(|word| word.op() == Some(Op::LOAD_NONE) && word.a() == call.b() + 1)
    );
}

#[test]
fn double_star_only_call_appends_injection_before_keyword_evaluation() {
    let unit = generic("class C[T](base(), **keywords()): pass\n");
    let words = instructions(&unit);
    let injected = words
        .iter()
        .position(|word| word.op() == Some(Op::LIST_APPEND) && word.d() == generic_slot(&unit))
        .expect("generic base appended");
    assert!(global_load(&unit, &words, "base") < injected);
    assert!(injected < global_load(&unit, &words, "keywords"));
    assert!(!words.iter().any(|word| word.op() == Some(Op::LIST_EXTEND)));
}

#[test]
fn starred_bases_and_multiple_keyword_merges_surround_the_injection() {
    let unit = generic(
        "class C[T](base(), *bases(), tail(), **first(), metaclass=meta(), **last()): pass\n",
    );
    let words = instructions(&unit);
    let injected = words
        .iter()
        .position(|word| word.op() == Some(Op::LIST_APPEND) && word.d() == generic_slot(&unit))
        .expect("generic base appended");
    assert!(global_load(&unit, &words, "bases") < injected);
    assert!(global_load(&unit, &words, "tail") < injected);
    assert!(injected < global_load(&unit, &words, "first"));
    assert!(global_load(&unit, &words, "first") < global_load(&unit, &words, "meta"));
    assert!(global_load(&unit, &words, "meta") < global_load(&unit, &words, "last"));
    assert_eq!(
        words
            .iter()
            .filter(|word| word.op() == Some(Op::DICT_MERGE))
            .count(),
        3
    );
}
