//! Oracle-derived regressions for symbol collection and lexical analysis.

use crate::ast::Mode;
use crate::dump::write_symtable;
use crate::parse::parse;
use crate::scope::{ScopeFlags, ScopeKey, SymbolScope};

use super::build;

#[test]
fn slots_follow_parameter_then_first_mention_order() {
    let mut ast = parse(
        "def f(a, /, b, *args, c, **kw):\n x=1\n return [lambda: i for i in items], a\n",
        Mode::Module,
    )
    .expect("valid oracle source");
    let table = build(&mut ast).expect("valid symbol table");
    let function = table
        .scopes
        .iter()
        .find(|scope| &ast[scope.name] == "f")
        .expect("function scope");
    for (slot, text) in ["a", "b", "c", "args", "kw", "x", "i"]
        .into_iter()
        .enumerate()
    {
        let name = ast.lookup_name(text).expect("interned symbol");
        assert_eq!(
            function.lookup(name).expect("function symbol").slot,
            Some(u32::try_from(slot).expect("small slot"))
        );
    }
    assert_eq!(function.slot_count, 7);
    let i = ast.lookup_name("i").expect("iteration variable");
    assert_eq!(
        function
            .lookup(i)
            .expect("captured iteration variable")
            .scope,
        SymbolScope::Cell
    );
    for scope in &table.scopes {
        if scope.flags.contains(ScopeFlags::COMP_INLINED) {
            assert!(scope.symbols().iter().all(|symbol| symbol.slot.is_none()));
            assert_eq!(scope.slot_count, 0);
        }
    }
}

#[test]
fn namespace_scopes_only_slot_inlined_comprehension_variables() {
    let mut ast = parse(
        "ordinary=1\nvalues=[lambda:i for i in data]\nclass C:\n values=[j for j in data]\n",
        Mode::Module,
    )
    .expect("valid oracle source");
    let table = build(&mut ast).expect("valid symbol table");
    let module = table.scope_for(ScopeKey::Module).expect("module scope");
    let ordinary = ast.lookup_name("ordinary").expect("ordinary name");
    let i = ast.lookup_name("i").expect("iteration name");
    assert_eq!(
        table[module]
            .lookup(ordinary)
            .expect("ordinary symbol")
            .slot,
        None
    );
    assert_eq!(
        table[module]
            .lookup(i)
            .expect("captured iteration symbol")
            .slot,
        Some(0)
    );
    assert_eq!(table[module].slot_count, 1);
    let class = table
        .scopes
        .iter()
        .find(|scope| &ast[scope.name] == "C")
        .expect("class scope");
    let j = ast.lookup_name("j").expect("class iteration name");
    assert_eq!(
        class.lookup(j).expect("class iteration symbol").slot,
        Some(0)
    );
    assert_eq!(class.slot_count, 1);
}

fn assert_oracle(source: &str, expected: &str) {
    let actual = match parse(source, Mode::Module).and_then(|mut ast| {
        let table = build(&mut ast)?;
        Ok(write_symtable(&ast, &table))
    }) {
        Ok(dump) => dump,
        Err(error) => format!("SyntaxError line={}\n", error.line),
    };
    assert_eq!(actual, expected);
}

#[test]
fn three_level_closure() {
    let source = "def outer(a):\n x=0\n def middle():\n  def inner():\n   nonlocal x\n   x += a\n   return x\n  return inner\n return middle\n";
    let expected = "scope module \"top\" line=0 nested=0\n  varnames\n  sym \"outer\" LOCAL DEF_LOCAL\n  scope annotation \"__annotate__\" line=1 nested=0\n    varnames \".format\"\n    sym \".format\" LOCAL DEF_PARAM|USE\n  scope function \"outer\" line=1 nested=0\n    varnames \"a\"\n    sym \"a\" CELL DEF_PARAM\n    sym \"middle\" LOCAL DEF_LOCAL|USE\n    sym \"x\" CELL DEF_LOCAL\n    scope annotation \"__annotate__\" line=3 nested=1\n      varnames \".format\"\n      sym \".format\" LOCAL DEF_PARAM|USE\n    scope function \"middle\" line=3 nested=1\n      varnames\n      sym \"a\" FREE -\n      sym \"inner\" LOCAL DEF_LOCAL|USE\n      sym \"x\" FREE -\n      scope annotation \"__annotate__\" line=4 nested=1\n        varnames \".format\"\n        sym \".format\" LOCAL DEF_PARAM|USE\n      scope function \"inner\" line=4 nested=1\n        varnames\n        sym \"a\" FREE USE\n        sym \"x\" FREE DEF_LOCAL|DEF_NONLOCAL|USE\n";
    assert_oracle(source, expected);
}

#[test]
fn class_between_functions() {
    let source = "def outer(x):\n class C:\n  x=1\n  def method(self):\n   return x, __class__, super\n return C\n";
    let expected = "scope module \"top\" line=0 nested=0\n  varnames\n  sym \"outer\" LOCAL DEF_LOCAL\n  scope annotation \"__annotate__\" line=1 nested=0\n    varnames \".format\"\n    sym \".format\" LOCAL DEF_PARAM|USE\n  scope function \"outer\" line=1 nested=0\n    varnames \"x\"\n    sym \"C\" LOCAL DEF_LOCAL|USE\n    sym \"x\" CELL DEF_PARAM\n    scope class \"C\" line=2 nested=1\n      varnames\n      sym \"method\" LOCAL DEF_LOCAL\n      sym \"x\" LOCAL DEF_LOCAL|DEF_FREE_CLASS\n      scope annotation \"__annotate__\" line=4 nested=1\n        varnames \".format\"\n        sym \".format\" LOCAL DEF_PARAM|USE\n        sym \"__classdict__\" FREE USE\n      scope function \"method\" line=4 nested=1\n        varnames \"self\"\n        sym \"__class__\" FREE USE\n        sym \"self\" LOCAL DEF_PARAM\n        sym \"super\" GLOBAL_IMPLICIT USE\n        sym \"x\" FREE USE\n";
    assert_oracle(source, expected);
}

#[test]
fn comprehensions_at_each_level() {
    let source = "a=[x for x in data]\nclass C:\n a={x for x in data}\ndef f():\n return {x:y for x,y in data}\ng=(x for x in data)\n";
    let expected = "scope module \"top\" line=0 nested=0\n  varnames\n  sym \"C\" LOCAL DEF_LOCAL\n  sym \"a\" LOCAL DEF_LOCAL\n  sym \"data\" GLOBAL_IMPLICIT USE\n  sym \"f\" LOCAL DEF_LOCAL\n  sym \"g\" LOCAL DEF_LOCAL\n  sym \"x\" LOCAL DEF_LOCAL|USE|DEF_COMP_ITER\n  scope class \"C\" line=2 nested=0\n    varnames\n    sym \"a\" LOCAL DEF_LOCAL\n    sym \"data\" GLOBAL_IMPLICIT USE\n    sym \"x\" LOCAL DEF_LOCAL|USE|DEF_COMP_ITER\n  scope annotation \"__annotate__\" line=4 nested=0\n    varnames \".format\"\n    sym \".format\" LOCAL DEF_PARAM|USE\n  scope function \"f\" line=4 nested=0\n    varnames\n    sym \"data\" GLOBAL_IMPLICIT USE\n    sym \"x\" LOCAL DEF_LOCAL|USE|DEF_COMP_ITER\n    sym \"y\" LOCAL DEF_LOCAL|USE|DEF_COMP_ITER\n  scope function \"<genexpr>\" line=6 nested=0\n    varnames \".0\"\n    sym \".0\" LOCAL DEF_PARAM\n    sym \"x\" LOCAL DEF_LOCAL|USE|DEF_COMP_ITER\n";
    assert_oracle(source, expected);
}

#[test]
fn comprehension_cells_and_shadowing() {
    let source = "i=1\na=[i for i in data]\ndef f():\n i=0\n return [(lambda:i) for i in data], [i for i in data]\n";
    let expected = "scope module \"top\" line=0 nested=0\n  varnames\n  sym \"a\" LOCAL DEF_LOCAL\n  sym \"data\" GLOBAL_IMPLICIT USE\n  sym \"f\" LOCAL DEF_LOCAL\n  sym \"i\" LOCAL DEF_LOCAL\n  scope annotation \"__annotate__\" line=3 nested=0\n    varnames \".format\"\n    sym \".format\" LOCAL DEF_PARAM|USE\n  scope function \"f\" line=3 nested=0\n    varnames\n    sym \"data\" GLOBAL_IMPLICIT USE\n    sym \"i\" CELL DEF_LOCAL|DEF_COMP_CELL\n    scope function \"<lambda>\" line=5 nested=1\n      varnames\n      sym \"i\" FREE USE\n";
    assert_oracle(source, expected);
}

#[test]
fn walrus_comprehensions() {
    let source = "a=[(saved:=x) for x in data]\ndef f():\n y=0\n return [(y:=x) for x in data], (z:=1), (z for x in data)\n";
    let expected = "scope module \"top\" line=0 nested=0\n  varnames\n  sym \"a\" LOCAL DEF_LOCAL\n  sym \"data\" GLOBAL_IMPLICIT USE\n  sym \"f\" LOCAL DEF_LOCAL\n  sym \"saved\" GLOBAL_EXPLICIT DEF_GLOBAL\n  sym \"x\" LOCAL DEF_LOCAL|USE|DEF_COMP_ITER\n  scope annotation \"__annotate__\" line=2 nested=0\n    varnames \".format\"\n    sym \".format\" LOCAL DEF_PARAM|USE\n  scope function \"f\" line=2 nested=0\n    varnames\n    sym \"data\" GLOBAL_IMPLICIT USE\n    sym \"x\" LOCAL DEF_LOCAL|USE|DEF_COMP_ITER\n    sym \"y\" LOCAL DEF_LOCAL\n    sym \"z\" CELL DEF_LOCAL\n    scope function \"<genexpr>\" line=4 nested=1\n      varnames \".0\"\n      sym \".0\" LOCAL DEF_PARAM\n      sym \"x\" LOCAL DEF_LOCAL|DEF_COMP_ITER\n      sym \"z\" FREE USE\n";
    assert_oracle(source, expected);
}

#[test]
fn walrus_global_and_nonlocal() {
    let source = "def outer():\n y=0\n def f():\n  nonlocal y\n  global z\n  return [(y:=x, z:=x) for x in data]\n return f\n";
    let expected = "scope module \"top\" line=0 nested=0\n  varnames\n  sym \"outer\" LOCAL DEF_LOCAL\n  sym \"z\" GLOBAL_EXPLICIT DEF_GLOBAL\n  scope annotation \"__annotate__\" line=1 nested=0\n    varnames \".format\"\n    sym \".format\" LOCAL DEF_PARAM|USE\n  scope function \"outer\" line=1 nested=0\n    varnames\n    sym \"f\" LOCAL DEF_LOCAL|USE\n    sym \"y\" CELL DEF_LOCAL\n    scope annotation \"__annotate__\" line=3 nested=1\n      varnames \".format\"\n      sym \".format\" LOCAL DEF_PARAM|USE\n    scope function \"f\" line=3 nested=1\n      varnames\n      sym \"data\" GLOBAL_IMPLICIT USE\n      sym \"x\" LOCAL DEF_LOCAL|USE|DEF_COMP_ITER\n      sym \"y\" FREE DEF_LOCAL|DEF_NONLOCAL\n      sym \"z\" GLOBAL_EXPLICIT DEF_GLOBAL|DEF_LOCAL\n";
    assert_oracle(source, expected);
}

#[test]
fn function_type_parameters() {
    let source = "def f[T: Bound = Default, *Ts = *tuple[int], **P = [int]](x: T=default, *, y: T=other)->tuple[T,*Ts]:\n return T, Ts, P\n";
    let expected = "scope module \"top\" line=0 nested=0\n  varnames\n  sym \"default\" GLOBAL_IMPLICIT USE\n  sym \"f\" LOCAL DEF_LOCAL\n  sym \"other\" GLOBAL_IMPLICIT USE\n  scope type_parameters \"f\" line=1 nested=0\n    varnames \".defaults\" \".kwdefaults\"\n    sym \".defaults\" LOCAL DEF_PARAM\n    sym \".kwdefaults\" LOCAL DEF_PARAM\n    sym \"P\" CELL DEF_LOCAL|DEF_TYPE_PARAM\n    sym \"T\" CELL DEF_LOCAL|DEF_TYPE_PARAM\n    sym \"Ts\" CELL DEF_LOCAL|DEF_TYPE_PARAM\n    scope type_variable \"T\" line=1 nested=1\n      varnames \".format\"\n      sym \".format\" LOCAL DEF_PARAM|USE\n      sym \"Bound\" GLOBAL_IMPLICIT USE\n    scope type_variable \"T\" line=1 nested=1\n      varnames \".format\"\n      sym \".format\" LOCAL DEF_PARAM|USE\n      sym \"Default\" GLOBAL_IMPLICIT USE\n    scope type_variable \"Ts\" line=1 nested=1\n      varnames \".format\"\n      sym \".format\" LOCAL DEF_PARAM|USE\n      sym \"int\" GLOBAL_IMPLICIT USE\n      sym \"tuple\" GLOBAL_IMPLICIT USE\n    scope type_variable \"P\" line=1 nested=1\n      varnames \".format\"\n      sym \".format\" LOCAL DEF_PARAM|USE\n      sym \"int\" GLOBAL_IMPLICIT USE\n    scope annotation \"__annotate__\" line=1 nested=1\n      varnames \".format\"\n      sym \".format\" LOCAL DEF_PARAM|USE\n      sym \"T\" FREE USE\n      sym \"Ts\" FREE USE\n      sym \"tuple\" GLOBAL_IMPLICIT USE\n    scope function \"f\" line=1 nested=1\n      varnames \"x\" \"y\"\n      sym \"P\" FREE USE\n      sym \"T\" FREE USE\n      sym \"Ts\" FREE USE\n      sym \"x\" LOCAL DEF_PARAM\n      sym \"y\" LOCAL DEF_PARAM\n";
    assert_oracle(source, expected);
}

#[test]
fn class_type_parameters() {
    let source = "class C[T: Bound = Default](Base[T]):\n x: T\n def f(self)->T:\n  return T\n";
    let expected = "scope module \"top\" line=0 nested=0\n  varnames\n  sym \"C\" LOCAL DEF_LOCAL\n  scope type_parameters \"C\" line=1 nested=0\n    varnames\n    sym \".generic_base\" LOCAL DEF_LOCAL|USE\n    sym \".type_params\" CELL DEF_LOCAL|USE\n    sym \"Base\" GLOBAL_IMPLICIT USE\n    sym \"T\" CELL DEF_LOCAL|USE|DEF_TYPE_PARAM\n    scope type_variable \"T\" line=1 nested=1\n      varnames \".format\"\n      sym \".format\" LOCAL DEF_PARAM|USE\n      sym \"Bound\" GLOBAL_IMPLICIT USE\n    scope type_variable \"T\" line=1 nested=1\n      varnames \".format\"\n      sym \".format\" LOCAL DEF_PARAM|USE\n      sym \"Default\" GLOBAL_IMPLICIT USE\n    scope class \"C\" line=1 nested=1\n      varnames\n      sym \".type_params\" FREE USE\n      sym \"T\" FREE -\n      sym \"__type_params__\" LOCAL DEF_LOCAL\n      sym \"f\" LOCAL DEF_LOCAL\n      sym \"x\" LOCAL DEF_LOCAL|DEF_ANNOT\n      scope annotation \"__annotate__\" line=2 nested=1\n        varnames \".format\"\n        sym \".format\" LOCAL DEF_PARAM|USE\n        sym \"T\" FREE USE\n        sym \"__classdict__\" FREE USE\n      scope annotation \"__annotate__\" line=3 nested=1\n        varnames \".format\"\n        sym \".format\" LOCAL DEF_PARAM|USE\n        sym \"T\" FREE USE\n        sym \"__classdict__\" FREE USE\n      scope function \"f\" line=3 nested=1\n        varnames \"self\"\n        sym \"T\" FREE USE\n        sym \"self\" LOCAL DEF_PARAM\n";
    assert_oracle(source, expected);
}

#[test]
fn class_private_type_parameters() {
    let source = "class C[__T: __Bound](__Base[__T]):\n def __f(self, __x: __T):\n  return __x\n";
    let expected = "scope module \"top\" line=0 nested=0\n  varnames\n  sym \"C\" LOCAL DEF_LOCAL\n  scope type_parameters \"C\" line=1 nested=0\n    varnames\n    sym \".generic_base\" LOCAL DEF_LOCAL|USE\n    sym \".type_params\" CELL DEF_LOCAL|USE\n    sym \"_C__T\" CELL DEF_LOCAL|USE|DEF_TYPE_PARAM\n    sym \"__Base\" GLOBAL_IMPLICIT USE\n    scope type_variable \"__T\" line=1 nested=1\n      varnames \".format\"\n      sym \".format\" LOCAL DEF_PARAM|USE\n      sym \"__Bound\" GLOBAL_IMPLICIT USE\n    scope class \"C\" line=1 nested=1\n      varnames\n      sym \".type_params\" FREE USE\n      sym \"_C__T\" FREE -\n      sym \"_C__f\" LOCAL DEF_LOCAL\n      sym \"__type_params__\" LOCAL DEF_LOCAL\n      scope annotation \"__annotate__\" line=2 nested=1\n        varnames \".format\"\n        sym \".format\" LOCAL DEF_PARAM|USE\n        sym \"_C__T\" FREE USE\n        sym \"__classdict__\" FREE USE\n      scope function \"__f\" line=2 nested=1\n        varnames \"self\" \"_C__x\"\n        sym \"_C__x\" LOCAL DEF_PARAM|USE\n        sym \"self\" LOCAL DEF_PARAM\n";
    assert_oracle(source, expected);
}

#[test]
fn type_aliases() {
    let source = "type A[T: B = D] = tuple[T]\nclass C:\n X=1\n type B[T: X = X] = tuple[T,X]\n";
    let expected = "scope module \"top\" line=0 nested=0\n  varnames\n  sym \"A\" LOCAL DEF_LOCAL\n  sym \"C\" LOCAL DEF_LOCAL\n  scope type_parameters \"A\" line=1 nested=0\n    varnames\n    sym \"T\" CELL DEF_LOCAL|DEF_TYPE_PARAM\n    scope type_variable \"T\" line=1 nested=1\n      varnames \".format\"\n      sym \".format\" LOCAL DEF_PARAM|USE\n      sym \"B\" GLOBAL_IMPLICIT USE\n    scope type_variable \"T\" line=1 nested=1\n      varnames \".format\"\n      sym \".format\" LOCAL DEF_PARAM|USE\n      sym \"D\" GLOBAL_IMPLICIT USE\n    scope type_alias \"A\" line=1 nested=1\n      varnames \".format\"\n      sym \".format\" LOCAL DEF_PARAM|USE\n      sym \"T\" FREE USE\n      sym \"tuple\" GLOBAL_IMPLICIT USE\n  scope class \"C\" line=2 nested=0\n    varnames\n    sym \"B\" LOCAL DEF_LOCAL\n    sym \"X\" LOCAL DEF_LOCAL\n    scope type_parameters \"B\" line=4 nested=0\n      varnames\n      sym \"T\" CELL DEF_LOCAL|DEF_TYPE_PARAM\n      sym \"__classdict__\" FREE USE|DEF_FREE_CLASS\n      scope type_variable \"T\" line=4 nested=1\n        varnames \".format\"\n        sym \".format\" LOCAL DEF_PARAM|USE\n        sym \"X\" GLOBAL_IMPLICIT USE\n        sym \"__classdict__\" FREE USE\n      scope type_variable \"T\" line=4 nested=1\n        varnames \".format\"\n        sym \".format\" LOCAL DEF_PARAM|USE\n        sym \"X\" GLOBAL_IMPLICIT USE\n        sym \"__classdict__\" FREE USE\n      scope type_alias \"B\" line=4 nested=1\n        varnames \".format\"\n        sym \".format\" LOCAL DEF_PARAM|USE\n        sym \"T\" FREE USE\n        sym \"X\" GLOBAL_IMPLICIT USE\n        sym \"__classdict__\" FREE USE\n        sym \"tuple\" GLOBAL_IMPLICIT USE\n";
    assert_oracle(source, expected);
}

#[test]
fn module_class_and_local_annotations() {
    let source = "x: T\nif test:\n y: U\nclass C:\n z: X\n if test:\n  z: Y\n def f(self, arg: Z)->R:\n  local: Local\n";
    let expected = "scope module \"top\" line=0 nested=0\n  varnames\n  sym \"C\" LOCAL DEF_LOCAL\n  sym \"__conditional_annotations__\" GLOBAL_IMPLICIT USE\n  sym \"test\" GLOBAL_IMPLICIT USE\n  sym \"x\" LOCAL DEF_LOCAL|DEF_ANNOT\n  sym \"y\" LOCAL DEF_LOCAL|DEF_ANNOT\n  scope annotation \"__annotate__\" line=1 nested=0\n    varnames \".format\"\n    sym \".format\" LOCAL DEF_PARAM|USE\n    sym \"T\" GLOBAL_IMPLICIT USE\n    sym \"U\" GLOBAL_IMPLICIT USE\n  scope class \"C\" line=4 nested=0\n    varnames\n    sym \"__conditional_annotations__\" GLOBAL_IMPLICIT USE\n    sym \"f\" LOCAL DEF_LOCAL\n    sym \"test\" GLOBAL_IMPLICIT USE\n    sym \"z\" LOCAL DEF_LOCAL|DEF_ANNOT\n    scope annotation \"__annotate__\" line=5 nested=0\n      varnames \".format\"\n      sym \".format\" LOCAL DEF_PARAM|USE\n      sym \"X\" GLOBAL_IMPLICIT USE\n      sym \"Y\" GLOBAL_IMPLICIT USE\n      sym \"__classdict__\" FREE USE\n    scope annotation \"__annotate__\" line=8 nested=0\n      varnames \".format\"\n      sym \".format\" LOCAL DEF_PARAM|USE\n      sym \"R\" GLOBAL_IMPLICIT USE\n      sym \"Z\" GLOBAL_IMPLICIT USE\n      sym \"__classdict__\" FREE USE\n    scope function \"f\" line=8 nested=0\n      varnames \"self\" \"arg\"\n      sym \"arg\" LOCAL DEF_PARAM\n      sym \"local\" LOCAL DEF_LOCAL|DEF_ANNOT\n      sym \"self\" LOCAL DEF_PARAM\n      scope annotation \"__annotate__\" line=9 nested=1\n        varnames \".format\"\n        sym \".format\" LOCAL DEF_PARAM|USE\n";
    assert_oracle(source, expected);
}

#[test]
fn annotation_comprehensions() {
    let source = "x: [i for i in data]\nclass C:\n x: [i for i in data]\n";
    let expected = "scope module \"top\" line=0 nested=0\n  varnames\n  sym \"C\" LOCAL DEF_LOCAL\n  sym \"__conditional_annotations__\" GLOBAL_IMPLICIT USE\n  sym \"x\" LOCAL DEF_LOCAL|DEF_ANNOT\n  scope annotation \"__annotate__\" line=1 nested=0\n    varnames \".format\"\n    sym \".format\" LOCAL DEF_PARAM|USE\n    sym \"data\" GLOBAL_IMPLICIT USE\n    sym \"i\" LOCAL DEF_LOCAL|USE|DEF_COMP_ITER\n  scope class \"C\" line=2 nested=0\n    varnames\n    sym \"x\" LOCAL DEF_LOCAL|DEF_ANNOT\n    scope annotation \"__annotate__\" line=3 nested=0\n      varnames \".format\"\n      sym \".format\" LOCAL DEF_PARAM|USE\n      sym \"__classdict__\" FREE USE\n      sym \"data\" GLOBAL_IMPLICIT USE\n      scope function \"<listcomp>\" line=3 nested=1\n        varnames \".0\"\n        sym \".0\" LOCAL DEF_PARAM\n        sym \"i\" LOCAL DEF_LOCAL|USE|DEF_COMP_ITER\n";
    assert_oracle(source, expected);
}

#[test]
fn local_annotation_nested_scope() {
    let source = "def f(x):\n local: (lambda: x)\n return local\n";
    let expected = "scope module \"top\" line=0 nested=0\n  varnames\n  sym \"f\" LOCAL DEF_LOCAL\n  scope annotation \"__annotate__\" line=1 nested=0\n    varnames \".format\"\n    sym \".format\" LOCAL DEF_PARAM|USE\n  scope function \"f\" line=1 nested=0\n    varnames \"x\"\n    sym \"local\" LOCAL DEF_LOCAL|USE|DEF_ANNOT\n    sym \"x\" CELL DEF_PARAM\n    scope annotation \"__annotate__\" line=2 nested=1\n      varnames \".format\"\n      sym \".format\" LOCAL DEF_PARAM|USE\n      sym \"x\" FREE -\n      scope function \"<lambda>\" line=2 nested=1\n        varnames\n        sym \"x\" FREE USE\n";
    assert_oracle(source, expected);
}

#[test]
fn future_annotations() {
    let source = "from __future__ import annotations\nx: T\ndef f(x: T)->U:\n y: V\nclass C:\n z: X\n def f(self, x: T)->U: pass\n";
    let expected = "scope module \"top\" line=0 nested=0\n  varnames\n  sym \"C\" LOCAL DEF_LOCAL\n  sym \"__conditional_annotations__\" GLOBAL_IMPLICIT USE\n  sym \"annotations\" LOCAL DEF_IMPORT\n  sym \"f\" LOCAL DEF_LOCAL\n  sym \"x\" LOCAL DEF_LOCAL|DEF_ANNOT\n  scope function \"f\" line=3 nested=0\n    varnames \"x\"\n    sym \"x\" LOCAL DEF_PARAM\n    sym \"y\" LOCAL DEF_LOCAL|DEF_ANNOT\n  scope class \"C\" line=5 nested=0\n    varnames\n    sym \"f\" LOCAL DEF_LOCAL\n    sym \"z\" LOCAL DEF_LOCAL|DEF_ANNOT\n    scope function \"f\" line=7 nested=0\n      varnames \"self\" \"x\"\n      sym \"self\" LOCAL DEF_PARAM\n      sym \"x\" LOCAL DEF_PARAM\n";
    assert_oracle(source, expected);
}

#[test]
fn binding_forms() {
    let source = "import a.b, c as d\nfrom e import f as g\ndef f(a, /, b=default, *args, c=other, **kw):\n del erased\n x += 1\n x: Annotation\n for u,v in data:\n  with manager as target:\n   pass\n try:\n  pass\n except Error as exc:\n  pass\n match value:\n  case {\"a\":capture, **rest}: pass\n  case C(first, name=second): pass\n return a,b,args,c,kw\n";
    let expected = "scope module \"top\" line=0 nested=0\n  varnames\n  sym \"a\" LOCAL DEF_IMPORT\n  sym \"d\" LOCAL DEF_IMPORT\n  sym \"default\" GLOBAL_IMPLICIT USE\n  sym \"f\" LOCAL DEF_LOCAL\n  sym \"g\" LOCAL DEF_IMPORT\n  sym \"other\" GLOBAL_IMPLICIT USE\n  scope annotation \"__annotate__\" line=3 nested=0\n    varnames \".format\"\n    sym \".format\" LOCAL DEF_PARAM|USE\n  scope function \"f\" line=3 nested=0\n    varnames \"a\" \"b\" \"c\" \"args\" \"kw\"\n    sym \"C\" GLOBAL_IMPLICIT USE\n    sym \"Error\" GLOBAL_IMPLICIT USE\n    sym \"a\" LOCAL DEF_PARAM|USE\n    sym \"args\" LOCAL DEF_PARAM|USE\n    sym \"b\" LOCAL DEF_PARAM|USE\n    sym \"c\" LOCAL DEF_PARAM|USE\n    sym \"capture\" LOCAL DEF_LOCAL\n    sym \"data\" GLOBAL_IMPLICIT USE\n    sym \"erased\" LOCAL DEF_LOCAL\n    sym \"exc\" LOCAL DEF_LOCAL\n    sym \"first\" LOCAL DEF_LOCAL\n    sym \"kw\" LOCAL DEF_PARAM|USE\n    sym \"manager\" GLOBAL_IMPLICIT USE\n    sym \"rest\" LOCAL DEF_LOCAL\n    sym \"second\" LOCAL DEF_LOCAL\n    sym \"target\" LOCAL DEF_LOCAL\n    sym \"u\" LOCAL DEF_LOCAL\n    sym \"v\" LOCAL DEF_LOCAL\n    sym \"value\" GLOBAL_IMPLICIT USE\n    sym \"x\" LOCAL DEF_LOCAL|DEF_ANNOT\n    scope annotation \"__annotate__\" line=6 nested=1\n      varnames \".format\"\n      sym \".format\" LOCAL DEF_PARAM|USE\n";
    assert_oracle(source, expected);
}

#[test]
fn async_generator() {
    let source = "async def f():\n await call()\n x=[await call(i) async for i in items]\n yield x\nasync def g():\n return (await call(i) async for i in items)\n";
    let expected = "scope module \"top\" line=0 nested=0\n  varnames\n  sym \"f\" LOCAL DEF_LOCAL\n  sym \"g\" LOCAL DEF_LOCAL\n  scope annotation \"__annotate__\" line=1 nested=0\n    varnames \".format\"\n    sym \".format\" LOCAL DEF_PARAM|USE\n  scope function \"f\" line=1 nested=0\n    varnames\n    sym \"call\" GLOBAL_IMPLICIT USE\n    sym \"i\" LOCAL DEF_LOCAL|USE|DEF_COMP_ITER\n    sym \"items\" GLOBAL_IMPLICIT USE\n    sym \"x\" LOCAL DEF_LOCAL|USE\n  scope annotation \"__annotate__\" line=5 nested=0\n    varnames \".format\"\n    sym \".format\" LOCAL DEF_PARAM|USE\n  scope function \"g\" line=5 nested=0\n    varnames\n    sym \"items\" GLOBAL_IMPLICIT USE\n    scope function \"<genexpr>\" line=6 nested=1\n      varnames \".0\"\n      sym \".0\" LOCAL DEF_PARAM\n      sym \"call\" GLOBAL_IMPLICIT USE\n      sym \"i\" LOCAL DEF_LOCAL|USE|DEF_COMP_ITER\n";
    assert_oracle(source, expected);
}

#[test]
fn class_namespace_annotation_resolution() {
    let source = "def f(x):\n class C:\n  x=1\n  y:x\n  def m(self,a:x)->x: return x\n return C\n";
    let expected = "scope module \"top\" line=0 nested=0\n  varnames\n  sym \"f\" LOCAL DEF_LOCAL\n  scope annotation \"__annotate__\" line=1 nested=0\n    varnames \".format\"\n    sym \".format\" LOCAL DEF_PARAM|USE\n  scope function \"f\" line=1 nested=0\n    varnames \"x\"\n    sym \"C\" LOCAL DEF_LOCAL|USE\n    sym \"x\" CELL DEF_PARAM\n    scope class \"C\" line=2 nested=1\n      varnames\n      sym \"m\" LOCAL DEF_LOCAL\n      sym \"x\" LOCAL DEF_LOCAL|DEF_FREE_CLASS\n      sym \"y\" LOCAL DEF_LOCAL|DEF_ANNOT\n      scope annotation \"__annotate__\" line=4 nested=1\n        varnames \".format\"\n        sym \".format\" LOCAL DEF_PARAM|USE\n        sym \"__classdict__\" FREE USE\n        sym \"x\" GLOBAL_IMPLICIT USE\n      scope annotation \"__annotate__\" line=5 nested=1\n        varnames \".format\"\n        sym \".format\" LOCAL DEF_PARAM|USE\n        sym \"__classdict__\" FREE USE\n        sym \"x\" GLOBAL_IMPLICIT USE\n      scope function \"m\" line=5 nested=1\n        varnames \"self\" \"a\"\n        sym \"a\" LOCAL DEF_PARAM\n        sym \"self\" LOCAL DEF_PARAM\n        sym \"x\" FREE USE\n";
    assert_oracle(source, expected);
}

#[test]
fn global_effect_on_module() {
    let source = "def f():\n global x\n x=1\n return x\n";
    let expected = "scope module \"top\" line=0 nested=0\n  varnames\n  sym \"f\" LOCAL DEF_LOCAL\n  sym \"x\" GLOBAL_EXPLICIT DEF_GLOBAL\n  scope annotation \"__annotate__\" line=1 nested=0\n    varnames \".format\"\n    sym \".format\" LOCAL DEF_PARAM|USE\n  scope function \"f\" line=1 nested=0\n    varnames\n    sym \"x\" GLOBAL_EXPLICIT DEF_GLOBAL|DEF_LOCAL|USE\n";
    assert_oracle(source, expected);
}

#[test]
fn non_simple_annotations() {
    let source = "(x): T\na.attr: U\na[index]: V = value\n";
    let expected = "scope module \"top\" line=0 nested=0\n  varnames\n  sym \"__conditional_annotations__\" GLOBAL_IMPLICIT USE\n  sym \"a\" GLOBAL_IMPLICIT USE\n  sym \"index\" GLOBAL_IMPLICIT USE\n  sym \"value\" GLOBAL_IMPLICIT USE\n  scope annotation \"__annotate__\" line=1 nested=0\n    varnames \".format\"\n    sym \".format\" LOCAL DEF_PARAM|USE\n    sym \"T\" GLOBAL_IMPLICIT USE\n    sym \"U\" GLOBAL_IMPLICIT USE\n    sym \"V\" GLOBAL_IMPLICIT USE\n";
    assert_oracle(source, expected);
}

#[test]
fn placement_checked_after_symtable() {
    let source = "yield 1\nreturn 1\nbreak\ncontinue\nclass C:\n yield 1\n";
    let expected = "scope module \"top\" line=0 nested=0\n  varnames\n  sym \"C\" LOCAL DEF_LOCAL\n  scope class \"C\" line=5 nested=0\n    varnames\n";
    assert_oracle(source, expected);
}

#[test]
fn duplicate_parameter_multiline() {
    let source = "def f(\n x,\n x\n): pass\n";
    let expected = "SyntaxError line=3\n";
    assert_oracle(source, expected);
}

#[test]
fn nonlocal_after_assignment() {
    let source = "def f():\n x=1\n nonlocal x\n";
    let expected = "SyntaxError line=3\n";
    assert_oracle(source, expected);
}

#[test]
fn nonlocal_type_parameter() {
    let source = "def f[T]():\n def g():\n  nonlocal T\n";
    let expected = "SyntaxError line=3\n";
    assert_oracle(source, expected);
}

#[test]
fn future_unknown() {
    let source = "from __future__ import unknown\n";
    let expected = "SyntaxError line=1\n";
    assert_oracle(source, expected);
}

#[test]
fn future_braces() {
    let source = "from __future__ import braces\n";
    let expected = "SyntaxError line=1\n";
    assert_oracle(source, expected);
}

#[test]
fn future_misplaced() {
    let source = "x=1\nfrom __future__ import annotations\n";
    let expected = "SyntaxError line=2\n";
    assert_oracle(source, expected);
}

#[test]
fn future_nested() {
    let source = "def f():\n from __future__ import annotations\n";
    let expected = "SyntaxError line=2\n";
    assert_oracle(source, expected);
}

#[test]
fn annotation_walrus() {
    let source = "x: (y:=int)\n";
    let expected = "SyntaxError line=1\n";
    assert_oracle(source, expected);
}

#[test]
fn annotation_yield() {
    let source = "def f(x: (yield 1)):pass\n";
    let expected = "SyntaxError line=1\n";
    assert_oracle(source, expected);
}

#[test]
fn annotation_await() {
    let source = "async def f(x: await call()):pass\n";
    let expected = "SyntaxError line=1\n";
    assert_oracle(source, expected);
}

#[test]
fn alias_walrus() {
    let source = "type A = (x:=int)\n";
    let expected = "SyntaxError line=1\n";
    assert_oracle(source, expected);
}

#[test]
fn type_bound_yield() {
    let source = "type A[T: (yield 1)] = T\n";
    let expected = "SyntaxError line=1\n";
    assert_oracle(source, expected);
}

#[test]
fn reserved_type_parameter() {
    let source = "type A[__classdict__] = int\n";
    let expected = "SyntaxError line=1\n";
    assert_oracle(source, expected);
}

#[test]
fn comprehension_inner_loop_walrus_conflict() {
    let source = "[(y:=x) for x in data for y in other]\n";
    let expected = "SyntaxError line=1\n";
    assert_oracle(source, expected);
}

#[test]
fn comprehension_nested_iteration_conflict() {
    let source = "[[(x:=1) for y in other] for x in data]\n";
    let expected = "SyntaxError line=1\n";
    assert_oracle(source, expected);
}

#[test]
fn comprehension_lambda_iterable_walrus() {
    let source = "[x for x in (lambda:(y:=items))()]\n";
    let expected = "SyntaxError line=1\n";
    assert_oracle(source, expected);
}

#[test]
fn comprehension_yield() {
    let source = "def f():\n return [(yield x) for x in data]\n";
    let expected = "SyntaxError line=2\n";
    assert_oracle(source, expected);
}

#[test]
fn asynchronous_comprehension_outside() {
    let source = "[x async for x in items]\n";
    let expected = "SyntaxError line=1\n";
    assert_oracle(source, expected);
}

#[test]
fn await_sync_function() {
    let source = "def f():\n await call()\n";
    let expected = "SyntaxError line=2\n";
    assert_oracle(source, expected);
}

#[test]
fn async_for_sync_function() {
    let source = "def f():\n async for x in items: pass\n";
    let expected = "SyntaxError line=2\n";
    assert_oracle(source, expected);
}

#[test]
fn async_with_outside() {
    let source = "async with manager: pass\n";
    let expected = "SyntaxError line=1\n";
    assert_oracle(source, expected);
}

#[test]
fn assign_debug() {
    let source = "__debug__ = 1\n";
    let expected = "SyntaxError line=1\n";
    assert_oracle(source, expected);
}

#[test]
fn delete_debug() {
    let source = "del __debug__\n";
    let expected = "SyntaxError line=1\n";
    assert_oracle(source, expected);
}

#[test]
fn duplicate_type_parameter_l1() {
    let source =
        "type Alias[T, T] = tuple[T]\n\n# Invalid syntax case.\n\n# Invalid syntax case.\n";
    let expected = "SyntaxError line=1\n";
    assert_oracle(source, expected);
}

#[test]
fn annotated_global_l4() {
    let source = "def f():\n    global value\n    pass\n    value: int\n# end\n";
    let expected = "SyntaxError line=4\n";
    assert_oracle(source, expected);
}

#[test]
fn await_outside_l2() {
    let source = "# no async function\nawait operation()\npass\npass\npass\n";
    let expected = "SyntaxError line=2\n";
    assert_oracle(source, expected);
}

#[test]
fn duplicate_parameters_l2() {
    let source = "# duplicate parameter\ndef f(value, value):\n    pass\n# end\n# end\n";
    let expected = "SyntaxError line=2\n";
    assert_oracle(source, expected);
}

#[test]
fn global_after_assignment_l4() {
    let source = "def f():\n    value = 1\n    pass\n    global value\n# end\n";
    let expected = "SyntaxError line=4\n";
    assert_oracle(source, expected);
}

#[test]
fn global_after_use_l4() {
    let source = "def f():\n    consume(value)\n    pass\n    global value\n# end\n";
    let expected = "SyntaxError line=4\n";
    assert_oracle(source, expected);
}

#[test]
fn global_nonlocal_l4() {
    let source = "def outer():\n    value = 1\n    def inner():\n        global value\n        nonlocal value\n";
    let expected = "SyntaxError line=4\n";
    assert_oracle(source, expected);
}

#[test]
fn global_parameter_l3() {
    let source = "def f(value):\n    pass\n    global value\n# end\n# end\n";
    let expected = "SyntaxError line=3\n";
    assert_oracle(source, expected);
}

#[test]
fn import_star_function_l3() {
    let source = "def f():\n    pass\n    from package import *\n# end\n# end\n";
    let expected = "SyntaxError line=3\n";
    assert_oracle(source, expected);
}

#[test]
fn nonlocal_after_use_l5() {
    let source = "def outer():\n    value = 1\n    def inner():\n        consume(value)\n        nonlocal value\n";
    let expected = "SyntaxError line=5\n";
    assert_oracle(source, expected);
}

#[test]
fn nonlocal_missing_l3() {
    let source = "def f():\n    pass\n    nonlocal missing\n# end\n# end\n";
    let expected = "SyntaxError line=3\n";
    assert_oracle(source, expected);
}

#[test]
fn nonlocal_module_l2() {
    let source = "# nonlocal in module\nnonlocal value\npass\npass\npass\n";
    let expected = "SyntaxError line=2\n";
    assert_oracle(source, expected);
}

#[test]
fn nonlocal_parameter_l3() {
    let source = "def f(value):\n    pass\n    nonlocal value\n# end\n# end\n";
    let expected = "SyntaxError line=3\n";
    assert_oracle(source, expected);
}

#[test]
fn walrus_comprehension_class_l3() {
    let source = "class C:\n    pass\n    values = [(saved := x) for x in items]\n# end\n# end\n";
    let expected = "SyntaxError line=3\n";
    assert_oracle(source, expected);
}

#[test]
fn walrus_comprehension_iterable_l2() {
    let source = "# named expression in comprehension iterable\nvalues = [x for x in (saved := items)]\npass\npass\npass\n";
    let expected = "SyntaxError line=2\n";
    assert_oracle(source, expected);
}

#[test]
fn walrus_iteration_variable_l2() {
    let source = "# iteration binding cannot be rebound\nvalues = [(x := 1) for x in items]\npass\npass\npass\n";
    let expected = "SyntaxError line=2\n";
    assert_oracle(source, expected);
}
