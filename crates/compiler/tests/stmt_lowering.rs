//! Statement-lowering contract examples and evaluation-order regressions.

use abi::{Op, Role, Wide};
use compiler::{
    CodeUnit, Constant, Intrinsic, IterSite, Options, compile, compile_with_options, verify,
};
use frontend::SyntaxError;
use frontend::ast::Mode;
use frontend::{parse, symtable};

fn compile_mode(source: &str, mode: Mode) -> Result<CodeUnit, SyntaxError> {
    let mut ast = parse::parse(source, mode)?;
    let symbols = symtable::build(&mut ast)?;
    compile(&ast, &symbols, "stmt.py")
}

fn module(source: &str) -> CodeUnit {
    let code = compile_mode(source, Mode::Module).expect("valid statement program");
    verify(&code).expect("statement bytecode verifies");
    code
}

fn function(source: &str) -> CodeUnit {
    module(source)
        .children
        .into_iter()
        .find(|child| &*child.name == "f")
        .expect("function f")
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

fn count(code: &CodeUnit, op: Op) -> usize {
    ops(code).into_iter().filter(|&actual| actual == op).count()
}

fn syntax(source: &str, message: &str, line: u32) {
    let error = compile_mode(source, Mode::Module).expect_err("compile-time SyntaxError");
    assert_eq!(&*error.message, message);
    assert_eq!(error.line, line);
}

#[test]
fn chained_unpack_contract_example() {
    let code = function("def f(c):\n    a, *b = x = c()\n");
    assert_eq!(
        ops(&code),
        [
            Op::ENTER,
            Op::MOVE,
            Op::CALL,
            Op::UNPACK_EX,
            Op::MOVE,
            Op::MOVE,
            Op::MOVE,
            Op::RETURN_NONE
        ]
    );
    let decoded = instructions(&code);
    let unpack = decoded
        .iter()
        .find(|ins| ins.op == Op::UNPACK_EX)
        .expect("starred unpack");
    assert_eq!((unpack.c, unpack.x), (1, Some(0)));
    assert!(code.exceptions.is_empty());
}

#[test]
fn augmented_subscript_contract_example() {
    let code = function("def f(a, i):\n    a[i] += 1\n");
    assert_eq!(
        ops(&code),
        [
            Op::ENTER,
            Op::GET_ITEM,
            Op::IADDVK,
            Op::SET_ITEM,
            Op::RETURN_NONE
        ]
    );
    assert_eq!(code.sites.item, 2);
    let decoded = instructions(&code);
    let load = &decoded[1];
    let store = &decoded[3];
    assert_eq!((load.b, load.c), (store.b, store.c));
}

#[test]
fn while_rotation_contract_example() {
    let code = function("def f(a):\n    while a:\n        a -= 1\n");
    assert_eq!(
        ops(&code),
        [Op::ENTER, Op::JMP, Op::ISUBVK, Op::BR_TRUE, Op::RETURN_NONE]
    );
    let decoded = instructions(&code);
    assert_eq!(decoded[1].target(), decoded[3].pc);
    assert_eq!(decoded[3].target(), decoded[2].pc);
    assert_eq!(code.loops, [decoded[2].pc as u32]);
}

#[test]
fn for_rotation_else_break_contract_example() {
    let code = function(
        "def f(a):\n    for x in a:\n        if x: break\n        g(x)\n    else:\n        h()\n",
    );
    assert_eq!(
        ops(&code),
        [
            Op::ENTER,
            Op::GET_ITER,
            Op::JMP,
            Op::BR_TRUE,
            Op::LOAD_GLOBAL,
            Op::MOVE,
            Op::CALL,
            Op::ITER_NEXT,
            Op::LOAD_GLOBAL,
            Op::CALL,
            Op::RETURN_NONE,
            // The `break` branch's own copy of the implicit return, at its line.
            Op::RETURN_NONE
        ]
    );
    let decoded = instructions(&code);
    let next = decoded
        .iter()
        .find(|ins| ins.op == Op::ITER_NEXT)
        .expect("bottom next");
    assert_eq!(next.target(), decoded[3].pc);
    assert_eq!(decoded[2].target(), next.pc);
    // `if x: break` is one inverted branch to the loop exit.
    assert_eq!(decoded[3].target(), decoded.last().expect("return").pc);
    assert_eq!(code.sites.iter, [IterSite::For]);
    assert_eq!(code.loops, [decoded[3].pc as u32]);
}

#[test]
fn async_for_contract_example() {
    let code = function("async def f(a):\n    async for x in a:\n        g(x)\n");
    assert_eq!(
        ops(&code),
        [
            Op::ENTER,
            Op::RESUME,
            Op::GET_AITER,
            Op::AITER_NEXT,
            Op::LOAD_NONE,
            Op::SEND,
            Op::YIELD,
            Op::MOVE,
            Op::LOAD_GLOBAL,
            Op::MOVE,
            Op::CALL,
            Op::JMP,
            Op::LOAD_CONST,
            Op::EXC_MATCH,
            Op::BR_TRUE,
            Op::RERAISE,
            Op::RETURN_NONE,
            // The handler's branch on StopAsyncIteration gets its own copy, at its line.
            Op::RETURN_NONE
        ]
    );
    assert_eq!(code.sites.iter, [IterSite::AsyncFor]);
    assert_eq!(code.exceptions.len(), 1);
    assert!(
        code.consts
            .contains(&Constant::Intrinsic(Intrinsic::StopAsyncIteration))
    );
    let decoded = instructions(&code);
    let region = code.exceptions[0];
    let send = decoded
        .iter()
        .find(|ins| ins.op == Op::SEND)
        .expect("delegation");
    assert_eq!(region.start as usize, decoded[4].pc);
    assert_eq!(region.end as usize, decoded[8].pc);
    assert_eq!(region.target as usize, decoded[12].pc);
    // The delegated YIELD resumes at `send`, which no backward jump targets.
    assert_eq!(code.loops, [decoded[3].pc as u32]);
    assert_eq!(decoded[6].op, Op::YIELD);
    assert_eq!(decoded[5].pc, send.pc);
    assert_eq!(decoded[3].target(), decoded[decoded.len() - 2].pc);
}

#[test]
fn import_contract_example() {
    let code = function(
        "def f():\n    import a.b.c as d\n    from ..m import e as g, h\n    import k.l\n",
    );
    assert_eq!(count(&code, Op::IMPORT_NAME), 3);
    assert_eq!(count(&code, Op::IMPORT_FROM), 4);
    let decoded = instructions(&code);
    let walks: Vec<_> = decoded
        .iter()
        .filter(|ins| ins.op == Op::IMPORT_FROM)
        .map(|ins| &*code.names[ins.d])
        .collect();
    assert_eq!(walks, ["b", "c", "e", "h"]);
    // C packs the level above the PEP 810 mode; every import in a function is eager.
    for ins in decoded.iter().filter(|ins| ins.op == Op::IMPORT_NAME) {
        let level = if &*code.names[ins.x.expect("module name") as usize] == "m" {
            2
        } else {
            0
        };
        assert_eq!(ins.c, level << 2 | 2);
    }
}

/// `(module name, mode)` of every `IMPORT_NAME` in `code` and its children, in order.
fn import_modes(code: &CodeUnit, out: &mut Vec<(String, usize)>) {
    for ins in instructions(code) {
        if ins.op == Op::IMPORT_NAME {
            let name = &code.names[ins.x.expect("module name") as usize];
            out.push((name.to_string(), ins.c & 3));
        }
    }
    for child in &code.children {
        import_modes(child, out);
    }
}

#[test]
fn import_modes_follow_cpython_lazy_and_eager_contexts() {
    // Modes probed on CPython 3.15.2 (`IMPORT_NAME` oparg bits 0-1): 1 lazy, 2 eager.
    let code = module(concat!(
        "lazy import a.b as c\n",
        "lazy from . import d\n",
        "import e\n",
        "with x:\n    import f\n",
        "try:\n    import g\nexcept E:\n    import h\nelse:\n    import i\n",
        "try:\n    pass\nfinally:\n    import j\n",
        "from k import *\n",
        "class C:\n    import l\n",
        "def f():\n    import m\n",
        "for y in z:\n    try:\n        break\n    finally:\n        import n\n",
        "try:\n    pass\nexcept* E:\n    import o\n",
    ));
    let mut modes = Vec::new();
    import_modes(&code, &mut modes);
    // CPython's order; x2 lays handlers out differently, so compare as multisets.
    let expected = [
        ("a.b", 1),
        ("", 1),
        ("e", 0),
        ("f", 0),
        ("g", 2),
        ("i", 0),
        ("j", 0),
        ("k", 2),
        ("n", 0),
        ("h", 2),
        ("j", 2),
        ("n", 2),
        ("o", 2),
        ("l", 2),
        ("m", 2),
    ];
    let mut expected: Vec<_> = expected
        .iter()
        .map(|&(name, mode)| (name.to_owned(), mode))
        .collect();
    modes.sort();
    expected.sort();
    assert_eq!(modes, expected);
}

#[test]
fn lazy_import_placement_errors() {
    syntax(
        "def f():\n    lazy import a\n",
        "lazy import not allowed inside functions",
        2,
    );
    syntax(
        "class C:\n    lazy from a import b\n",
        "lazy from ... import not allowed inside classes",
        2,
    );
    syntax(
        "try:\n    pass\nfinally:\n    lazy import a\n",
        "lazy import not allowed inside try/except blocks",
        4,
    );
    syntax(
        "try:\n    def f():\n        lazy import a\nexcept E:\n    pass\n",
        "lazy import not allowed inside functions",
        3,
    );
    syntax(
        "def f():\n    try:\n        lazy import a\n    except E:\n        pass\n",
        "lazy import not allowed inside try/except blocks",
        3,
    );
    syntax(
        "lazy from a import *\n",
        "lazy from ... import * is not allowed",
        1,
    );
    syntax(
        "def f():\n    lazy from a import *\n",
        "lazy from ... import not allowed inside functions",
        2,
    );
}

#[test]
fn plain_and_relative_star_imports() {
    let code = module(
        "from __future__ import annotations\nimport a.b\nimport c as d\nfrom . import e as f\nfrom ..g import *\n",
    );
    assert_eq!(count(&code, Op::IMPORT_STAR), 1);
    assert_eq!(count(&code, Op::IMPORT_NAME), 5);
    assert!(code.names.iter().any(|name| name.is_empty()));
    assert!(code.names.iter().any(|name| &**name == "a"));
}

#[test]
fn private_import_mangling_distinguishes_fromlist_and_dotted_walks() {
    let code = module(
        "class C:\n    import __m\n    import a.__b as __alias\n    from __n import __x as __y\n",
    );
    let class = code
        .children
        .iter()
        .find(|child| &*child.name == "C")
        .expect("class");
    let decoded = instructions(class);
    let modules: Vec<_> = decoded
        .iter()
        .filter(|ins| ins.op == Op::IMPORT_NAME)
        .map(|ins| &*class.names[ins.x.expect("module") as usize])
        .collect();
    assert_eq!(modules, ["_C__m", "a.__b", "_C__n"]);
    let members: Vec<_> = decoded
        .iter()
        .filter(|ins| ins.op == Op::IMPORT_FROM)
        .map(|ins| &*class.names[ins.d])
        .collect();
    assert_eq!(members, ["__b", "_C__x"]);
    assert!(class.consts.iter().any(|constant| match constant {
        Constant::Str(text) => text.as_py_str().as_str() == Some("__x"),
        _ => false,
    }));
}

#[test]
fn attribute_augmented_assignment_is_excluded_from_static_attributes() {
    let code = module(
        "class C:\n    def f(self):\n        self.written = 1\n        self.augmented += 1\n",
    );
    let class = code
        .children
        .iter()
        .find(|child| &*child.name == "C")
        .expect("class");
    let attributes = class
        .consts
        .iter()
        .find_map(|constant| match constant {
            Constant::Tuple(items) if items.len() == 1 => match &class.consts[items[0].index()] {
                Constant::Str(text) if text.as_py_str().as_str() == Some("written") => Some(items),
                _ => None,
            },
            _ => None,
        })
        .expect("the static-attribute tuple contains only the plain assignment");
    assert_eq!(attributes.len(), 1);
}

#[test]
fn delete_targets_run_left_to_right_with_checked_local_deletion() {
    let code = function("def f(x, obj, key):\n    del x, obj().a, [obj()[key()], obj()[1:2]]\n");
    let sequence = ops(&code);
    assert_eq!(sequence[1], Op::DELETE_LOCAL);
    assert_eq!(count(&code, Op::DELETE_ATTR), 1);
    assert_eq!(count(&code, Op::DEL_ITEM), 2);
    assert_eq!(count(&code, Op::CALL), 4);
    let attr = sequence
        .iter()
        .position(|&op| op == Op::DELETE_ATTR)
        .expect("attribute delete");
    let item = sequence
        .iter()
        .position(|&op| op == Op::DEL_ITEM)
        .expect("item delete");
    assert!(attr < item);
}

#[test]
fn tuple_swap_never_builds_or_unpacks_a_tuple() {
    let code = function("def f(a, b):\n    a, b = b, a\n    return a\n");
    // A swap through one temporary: `MOVE t, b; MOVE b, a; MOVE a, t`.
    assert_eq!(
        ops(&code),
        [Op::ENTER, Op::MOVE, Op::MOVE, Op::MOVE, Op::RETURN]
    );
    let decoded = instructions(&code);
    let temp = decoded[1].a;
    assert!(temp >= 2, "the first value is copied to a temporary");
    assert_eq!(decoded[1].d, 1);
    assert_eq!(
        (decoded[2].a, decoded[2].d),
        (1, 0),
        "the last value goes straight to b"
    );
    assert_eq!((decoded[3].a, decoded[3].d), (0, temp));
}

#[test]
fn conditional_expression_assigned_to_a_local_has_no_join_temporary() {
    let code = function("def f(a, b, c):\n    x = a if c else b\n    return x\n");
    assert_eq!(
        ops(&code),
        [
            Op::ENTER,
            Op::BR_FALSE,
            Op::MOVE,
            Op::RETURN,
            Op::MOVE,
            Op::RETURN
        ]
    );
    let decoded = instructions(&code);
    assert_eq!((decoded[2].a, decoded[2].d), (3, 0));
    assert_eq!((decoded[4].a, decoded[4].d), (3, 1));
}

#[test]
fn parallel_assignment_writes_the_last_value_in_place() {
    // `x, y = z, x + 1`: `z` is stored from where it is and `x + 1` is computed into `y`.
    let code = function("def f(x, y, z):\n    x, y = z, x + 1\n    return x, y\n");
    let decoded = instructions(&code);
    assert_eq!(decoded[1].op, Op::ADDVK);
    assert_eq!(decoded[1].a, 1, "x + 1 goes straight to y");
    assert_eq!(
        (decoded[2].op, decoded[2].a, decoded[2].d),
        (Op::MOVE, 0, 2)
    );
    // Repeated targets keep the temporaries: the last store must win.
    let code = function("def f(a):\n    a, a = 1, 2\n    return a\n");
    assert_eq!(
        ops(&code)
            .iter()
            .filter(|&&op| op == Op::LOAD_SMALLINT)
            .count(),
        2
    );
    let last = instructions(&code)
        .into_iter()
        .rfind(|ins| ins.op == Op::MOVE)
        .expect("stores");
    assert_eq!(last.a, 0);
}

#[test]
fn chained_target_retains_rhs_before_destructuring_rebinds_it() {
    let code = function("def f(a):\n    a, b = c = a\n    return c\n");
    let decoded = instructions(&code);
    assert_eq!(decoded[1].op, Op::MOVE);
    let original = decoded[1].a;
    assert_eq!(decoded[1].d, 0);
    let unpack = decoded
        .iter()
        .find(|ins| ins.op == Op::UNPACK)
        .expect("unpack");
    assert_eq!(unpack.b, original);
    assert!(
        decoded
            .iter()
            .skip_while(|ins| ins.pc <= unpack.pc)
            .any(|ins| ins.op == Op::MOVE && ins.d == original)
    );
}

#[test]
fn nested_list_tuple_and_starred_targets() {
    let code = function("def f(v):\n    [a, (b, *c, d)] = v\n    return c\n");
    assert_eq!(count(&code, Op::UNPACK), 1);
    assert_eq!(count(&code, Op::UNPACK_EX), 1);
    let decoded = instructions(&code);
    let starred = decoded
        .iter()
        .find(|ins| ins.op == Op::UNPACK_EX)
        .expect("extended unpack");
    assert_eq!((starred.c, starred.x), (1, Some(1)));
}

#[test]
fn assignment_targets_evaluate_after_rhs_left_to_right() {
    let code = function("def f(rhs, obj, key):\n    obj().x = obj()[key()] = rhs()\n");
    assert_eq!(count(&code, Op::CALL), 4);
    let sequence = ops(&code);
    let attr = sequence
        .iter()
        .position(|&op| op == Op::STORE_ATTR)
        .expect("attribute store");
    let item = sequence
        .iter()
        .position(|&op| op == Op::SET_ITEM)
        .expect("item store");
    assert_eq!(
        sequence[..attr]
            .iter()
            .filter(|&&op| op == Op::CALL)
            .count(),
        2
    );
    assert_eq!(
        sequence[..item]
            .iter()
            .filter(|&&op| op == Op::CALL)
            .count(),
        4
    );
}

#[test]
fn slice_assignment_and_delete_build_slice_windows() {
    let code = function("def f(a, lo, hi, step, v):\n    a[lo:hi] = v\n    del a[lo:hi:step]\n");
    assert_eq!(count(&code, Op::BUILD_SLICE), 2);
    assert_eq!(count(&code, Op::SET_ITEM), 1);
    assert_eq!(count(&code, Op::DEL_ITEM), 1);
    let widths: Vec<_> = instructions(&code)
        .iter()
        .filter(|ins| ins.op == Op::BUILD_SLICE)
        .map(|ins| ins.c)
        .collect();
    assert_eq!(widths, [2, 3]);
}

#[test]
fn augmented_targets_are_evaluated_once() {
    let code = function("def f(obj, key, rhs):\n    obj().x += rhs()\n    obj()[key()] *= rhs()\n");
    assert_eq!(count(&code, Op::CALL), 5);
    assert_eq!(count(&code, Op::LOAD_ATTR), 1);
    assert_eq!(count(&code, Op::STORE_ATTR), 1);
    assert_eq!(count(&code, Op::GET_ITEM), 1);
    assert_eq!(count(&code, Op::SET_ITEM), 1);
    assert_eq!(count(&code, Op::IADDVV), 1);
    assert_eq!(count(&code, Op::IMULVV), 1);
    assert_eq!(code.sites.attr.len(), 2);
}

#[test]
fn augmented_local_preserves_value_before_rhs_walrus() {
    let code = function("def f(x, y):\n    x += (x := y)\n    return x\n");
    let decoded = instructions(&code);
    let inplace = decoded
        .iter()
        .find(|ins| ins.op == Op::IADDVV)
        .expect("in-place operation");
    assert_eq!(inplace.a, 0);
    assert_ne!(inplace.b, 0);
    assert!(
        decoded.iter().any(|ins| ins.pc < inplace.pc
            && ins.op == Op::MOVE
            && ins.a == inplace.b
            && ins.d == 0)
    );
}

#[test]
fn annotation_only_targets_do_not_load_attributes_items_or_annotations() {
    let code = function(
        "def f(obj, key):\n    obj().x: missing\n    obj()[key():key():key()]: missing\n    obj()[key(), key()]: missing\n    (name): missing\n",
    );
    assert_eq!(count(&code, Op::CALL), 8);
    assert_eq!(count(&code, Op::LOAD_ATTR), 0);
    assert_eq!(count(&code, Op::GET_ITEM), 0);
    assert_eq!(count(&code, Op::BUILD_SLICE), 0);
    assert_eq!(count(&code, Op::BUILD_TUPLE), 0);
    assert!(!code.names.iter().any(|name| &**name == "missing"));
}

#[test]
fn annotated_value_is_an_ordinary_assignment_inside_function() {
    let code = function("def f(g):\n    x: missing = g()\n    return x\n");
    assert_eq!(ops(&code), [Op::ENTER, Op::MOVE, Op::CALL, Op::RETURN]);
    assert!(!code.names.iter().any(|name| &**name == "missing"));
}

#[test]
fn conditional_annotations_record_source_order_indices() {
    let code = module("if flag:\n    x: int = 1\ny: str\n");
    assert_eq!(count(&code, Op::SET_ADD), 2);
    let decoded = instructions(&code);
    let indices: Vec<_> = decoded
        .windows(2)
        .filter(|pair| pair[0].op == Op::LOAD_SMALLINT && pair[1].op == Op::SET_ADD)
        .map(|pair| pair[0].d)
        .collect();
    assert_eq!(indices, [0, 1]);
}

#[test]
fn class_conditional_annotations_use_the_hidden_cell() {
    let module = module("class C:\n    if flag:\n        x: int\n");
    let class = module
        .children
        .iter()
        .find(|child| &*child.name == "C")
        .expect("class body");
    assert_eq!(count(class, Op::SET_ADD), 1);
    let cell = class
        .cells
        .iter()
        .position(|cell| &*class.names[cell.name.index()] == "__conditional_annotations__")
        .expect("annotation cell");
    assert!(
        instructions(class)
            .iter()
            .any(|ins| ins.op == Op::LOAD_CELL && ins.d == cell)
    );
}

fn annotation_stores(code: &CodeUnit) -> usize {
    count(code, Op::SET_ITEM) + count(code, Op::SET_ITEM_K)
}

fn has_string(code: &CodeUnit, expected: &str) -> bool {
    code.consts.iter().any(|constant| matches!(constant, Constant::Str(text) if text.as_py_str().as_str() == Some(expected)))
}

#[test]
fn future_module_annotations_store_text_after_optional_assignment() {
    let code = module(
        "from __future__ import annotations\nif flag:\n    x: list[int] = value()\ny: Missing\n",
    );
    assert_eq!(annotation_stores(&code), 2);
    assert_eq!(count(&code, Op::SET_ADD), 0);
    assert_eq!(count(&code, Op::CALL), 1);
    assert!(code.children.is_empty());
    for text in ["x", "y", "list[int]", "Missing"] {
        assert!(has_string(&code, text));
    }
    let decoded = instructions(&code);
    let assigned = decoded
        .iter()
        .find(|ins| ins.op == Op::STORE_NAME && &*code.names[ins.d] == "x")
        .expect("value assignment");
    let annotated = decoded
        .iter()
        .find(|ins| matches!(ins.op, Op::SET_ITEM | Op::SET_ITEM_K))
        .expect("annotation store");
    assert!(assigned.pc < annotated.pc);
    assert!(
        !decoded.iter().any(|ins| ins.op == Op::LOAD_NAME
            && matches!(&*code.names[ins.d], "list" | "int" | "Missing"))
    );
}

#[test]
fn future_class_annotations_mangle_keys_and_ignore_parenthesized_names() {
    let code = module(
        "from __future__ import annotations\nclass C:\n    if flag:\n        __x: Missing\n    (y): Other\n",
    );
    let class = code
        .children
        .iter()
        .find(|child| &*child.name == "C")
        .expect("class body");
    assert_eq!(annotation_stores(class), 1);
    assert_eq!(count(class, Op::SET_ADD), 0);
    assert!(class.children.is_empty());
    assert!(has_string(class, "_C__x"));
    assert!(has_string(class, "Missing"));
    assert!(!has_string(class, "Other"));
    assert!(!has_string(class, "y"));
}

#[test]
fn future_non_simple_annotations_still_evaluate_module_target_parts_only() {
    let code = module(
        "from __future__ import annotations\nobj().x: Missing\nobj()[key()]: Missing\n(x): Missing\n",
    );
    assert_eq!(count(&code, Op::CALL), 3);
    assert_eq!(count(&code, Op::LOAD_ATTR), 0);
    assert_eq!(count(&code, Op::GET_ITEM), 0);
    assert_eq!(annotation_stores(&code), 0);
    assert_eq!(count(&code, Op::SET_ADD), 0);
    assert!(code.children.is_empty());
    assert!(!has_string(&code, "Missing"));
}

#[test]
fn future_non_simple_class_annotations_evaluate_only_target_parts() {
    let code = module(
        "from __future__ import annotations\nclass C:\n    obj().x: Missing\n    obj()[key()]: Missing\n    (x): Missing\n",
    );
    let class = code
        .children
        .iter()
        .find(|child| &*child.name == "C")
        .expect("class body");
    assert_eq!(count(class, Op::CALL), 3);
    assert_eq!(count(class, Op::LOAD_ATTR), 0);
    assert_eq!(count(class, Op::GET_ITEM), 0);
    assert_eq!(annotation_stores(class), 0);
    assert_eq!(count(class, Op::SET_ADD), 0);
    assert!(class.children.is_empty());
    assert!(!has_string(class, "Missing"));
}

#[test]
fn future_function_annotations_remain_unevaluated_but_targets_and_values_run() {
    let code = function(
        "from __future__ import annotations\ndef f(obj, key, rhs):\n    obj().x: Missing\n    obj()[key()]: Missing\n    (x): Missing\n    x: Missing\n    y: Missing = rhs()\n",
    );
    assert_eq!(count(&code, Op::CALL), 4);
    assert_eq!(count(&code, Op::LOAD_ATTR), 0);
    assert_eq!(count(&code, Op::GET_ITEM), 0);
    assert_eq!(annotation_stores(&code), 0);
    assert_eq!(count(&code, Op::SET_ADD), 0);
    assert!(code.children.is_empty());
    assert!(!has_string(&code, "Missing"));
}

#[test]
fn delete_all_target_kinds_in_order() {
    let code = function("def f(a, i, x, y):\n    del (x, [a.x, a[i], y])\n");
    assert_eq!(
        ops(&code),
        [
            Op::ENTER,
            Op::DELETE_LOCAL,
            Op::DELETE_ATTR,
            Op::DEL_ITEM,
            Op::DELETE_LOCAL,
            Op::RETURN_NONE
        ]
    );
}

#[test]
fn assertions_always_emit_unshadowable_assert_fail() {
    let code = function("def f(test, msg):\n    assert test\n    assert test, msg()\n");
    assert_eq!(count(&code, Op::ASSERT_FAIL), 2);
    assert_eq!(count(&code, Op::CALL), 1);
    let decoded = instructions(&code);
    let flags: Vec<_> = decoded
        .iter()
        .filter(|ins| ins.op == Op::ASSERT_FAIL)
        .map(|ins| ins.d)
        .collect();
    assert_eq!(flags, [1, 0]);
    assert!(!code.names.iter().any(|name| &**name == "AssertionError"));
    for branch in decoded.iter().filter(|ins| ins.op == Op::BR_TRUE) {
        assert!(branch.target() > branch.pc);
    }
}

#[test]
fn optimized_assertions_omit_both_test_and_message() {
    let mut ast = parse::parse(
        "def f(test, message):\n    assert test(), message()\n",
        Mode::Module,
    )
    .expect("assertion source");
    let symbols = symtable::build(&mut ast).expect("assertion symbols");
    for optimize in [0, 1, 2] {
        let options = Options {
            optimize,
            ..Options::default()
        };
        let code = compile_with_options(&ast, &symbols, "stmt.py", options)
            .expect("assertion compilation");
        verify(&code).expect("optimized assertion bytecode verifies");
        let function = code
            .children
            .iter()
            .find(|child| &*child.name == "f")
            .expect("function f");
        if optimize == 0 {
            assert_eq!(count(function, Op::CALL), 2);
            assert_eq!(count(function, Op::ASSERT_FAIL), 1);
            assert_eq!(count(function, Op::BR_TRUE), 1);
        } else {
            assert_eq!(ops(function), [Op::ENTER, Op::RETURN_NONE]);
            assert!(function.sites.call.is_empty());
        }
    }
}

#[test]
fn tuple_assert_remains_an_ordinary_truth_test_without_compile_warning() {
    let code = function("def f(x, y):\n    assert (x, y)\n");
    assert_eq!(count(&code, Op::BUILD_TUPLE), 1);
    assert_eq!(count(&code, Op::BR_TRUE), 1);
    assert_eq!(count(&code, Op::ASSERT_FAIL), 1);
}

#[test]
fn literal_expression_statements_are_silent_but_interactive_literals_display() {
    let code = module("1\nNone\nTrue\n'not a docstring'\n");
    // Lines 1 to 3 keep a line marker (`ENTER` is at line 0, as CPython's module `RESUME`);
    // line 4 is the return's.
    assert_eq!(
        ops(&code),
        [Op::ENTER, Op::NOP, Op::NOP, Op::NOP, Op::RETURN_NONE]
    );
    let interactive = compile_mode("42\n", Mode::Interactive).expect("interactive expression");
    verify(&interactive).expect("interactive code verifies");
    assert!(
        interactive
            .consts
            .contains(&Constant::Intrinsic(Intrinsic::PrintExpr))
    );
    assert_eq!(count(&interactive, Op::CALL), 1);
}

#[test]
fn interactive_function_body_does_not_display_its_expressions() {
    let code =
        compile_mode("def f():\n    g()\n\n", Mode::Interactive).expect("interactive definition");
    let function = code
        .children
        .iter()
        .find(|child| &*child.name == "f")
        .expect("function");
    assert!(
        !function
            .consts
            .contains(&Constant::Intrinsic(Intrinsic::PrintExpr))
    );
    assert_eq!(count(function, Op::CALL), 1);
}

#[test]
fn while_true_has_no_condition_or_else_code() {
    let code = function("def f():\n    while True:\n        g()\n    else:\n        h()\n");
    // The `while True:` line marker runs once, before the loop; the back edge carries the line.
    assert_eq!(
        ops(&code),
        [Op::ENTER, Op::NOP, Op::LOAD_GLOBAL, Op::CALL, Op::JMP]
    );
    let decoded = instructions(&code);
    let globals: Vec<_> = decoded
        .iter()
        .filter(|ins| ins.op == Op::LOAD_GLOBAL)
        .map(|ins| &*code.names[code.sites.global[ins.d].index()])
        .collect();
    assert_eq!(globals, ["g"]);
    assert_eq!(decoded.last().expect("backedge").target(), decoded[2].pc);
    let line = |pc: usize| {
        code.positions
            .iter()
            .rev()
            .find(|entry| entry.pc as usize <= pc)
            .expect("position run")
            .location
            .line
    };
    assert_eq!(line(decoded[1].pc), 2);
    assert_eq!(line(decoded.last().expect("backedge").pc), 2);
}

#[test]
fn while_false_only_compiles_else() {
    let code = function("def f():\n    while False:\n        g()\n    else:\n        h()\n");
    // The dead loop leaves one line marker for the `while False:` line, as in CPython.
    assert_eq!(
        ops(&code),
        [
            Op::ENTER,
            Op::NOP,
            Op::LOAD_GLOBAL,
            Op::CALL,
            Op::RETURN_NONE
        ]
    );
    let decoded = instructions(&code);
    let global = decoded
        .iter()
        .find(|ins| ins.op == Op::LOAD_GLOBAL)
        .expect("else call");
    assert_eq!(&*code.names[code.sites.global[global.d].index()], "h");
    assert!(code.loops.is_empty());
}

#[test]
fn while_true_return_has_no_unused_loop_header() {
    let code = function("def f():\n    while True:\n        return 1\n");
    assert_eq!(
        ops(&code),
        [Op::ENTER, Op::NOP, Op::LOAD_SMALLINT, Op::RETURN]
    );
    assert!(code.loops.is_empty());
}

#[test]
fn for_continue_targets_bottom_and_break_skips_else() {
    let code = function(
        "def f(xs):\n    for x in xs:\n        if x: continue\n        break\n    else:\n        g()\n",
    );
    let decoded = instructions(&code);
    let next = decoded
        .iter()
        .find(|ins| ins.op == Op::ITER_NEXT)
        .expect("next");
    let jumps: Vec<_> = decoded.iter().filter(|ins| ins.op == Op::JMP).collect();
    assert_eq!(jumps.len(), 1);
    assert_eq!(jumps[0].target(), next.pc);
    // `if x: continue` is one inverted branch to the bottom `ITER_NEXT`.
    assert!(
        decoded
            .iter()
            .any(|ins| ins.op == Op::BR_TRUE && ins.target() == next.pc)
    );
    // `break` skips the `else` by returning in place: its jump to the implicit return became
    // a copy of it, inside the loop body.
    let returns: Vec<_> = decoded
        .iter()
        .filter(|ins| ins.op == Op::RETURN_NONE)
        .collect();
    assert_eq!(returns.len(), 2);
    assert!(returns[0].pc < next.pc);
    assert_eq!(returns[1].pc, decoded.last().expect("return").pc);
}

#[test]
fn for_destructuring_and_return_inside_loop() {
    let code = function(
        "def f(xs):\n    for a, *b in xs:\n        return b\n    else:\n        return None\n",
    );
    assert_eq!(count(&code, Op::UNPACK_EX), 1);
    assert_eq!(count(&code, Op::ITER_NEXT), 1);
    assert_eq!(count(&code, Op::RETURN), 1);
    assert_eq!(count(&code, Op::RETURN_NONE), 1);
}

#[test]
fn async_for_else_break_and_continue_use_distinct_exits() {
    let code = function(
        "async def f(xs):\n    async for x in xs:\n        if x: continue\n        break\n    else:\n        g()\n",
    );
    let decoded = instructions(&code);
    let next = decoded
        .iter()
        .find(|ins| ins.op == Op::AITER_NEXT)
        .expect("async next");
    let otherwise = next.target();
    let returned = decoded.last().expect("return").pc;
    assert!(otherwise < returned);
    assert!(
        decoded
            .iter()
            .any(|ins| ins.op == Op::BR_TRUE && ins.pc > next.pc && ins.target() == next.pc),
        "`if x: continue` is one inverted branch back to AITER_NEXT"
    );
    // `break` returns in place: a copy of the implicit return before the `else`.
    assert!(
        decoded
            .iter()
            .any(|ins| ins.op == Op::RETURN_NONE && ins.pc < otherwise)
    );
    assert_eq!(code.exceptions.len(), 1);
}

#[test]
fn global_nonlocal_pass_emit_no_instructions() {
    let code = module(
        "def outer():\n    x = 1\n    def f():\n        global g\n        nonlocal x\n        pass\n    return f\n",
    );
    let outer = code
        .children
        .iter()
        .find(|child| &*child.name == "outer")
        .expect("outer");
    let inner = outer
        .children
        .iter()
        .find(|child| &*child.name == "f")
        .expect("inner");
    assert_eq!(ops(inner), [Op::ENTER, Op::RETURN_NONE]);
}

#[test]
fn unreachable_statements_do_not_leave_a_nonterminal_tail() {
    let code = function("def f():\n    return 1\n    x = g()\n    for y in z:\n        h()\n");
    assert_eq!(ops(&code), [Op::ENTER, Op::LOAD_SMALLINT, Op::RETURN]);
}

#[test]
fn statement_errors_report_cpython_lines_even_in_dead_code() {
    for (source, message, line) in [
        ("\nreturn 1\n", "'return' outside function", 2),
        ("\nbreak\n", "'break' outside loop", 2),
        ("\ncontinue\n", "'continue' not properly in loop", 2),
        ("if False:\n    return 1\n", "'return' outside function", 2),
        (
            "while False:\n    break\nelse:\n    continue\n",
            "'continue' not properly in loop",
            4,
        ),
        (
            "def f():\n    return\n    break\n",
            "'break' outside loop",
            3,
        ),
        (
            "while True:\n    def f():\n        continue\n",
            "'continue' not properly in loop",
            3,
        ),
        (
            "async def f():\n    yield 1\n    return 2\n",
            "'return' with value in async generator",
            3,
        ),
        (
            "if False:\n    async def f():\n        yield 1\n        return 2\n",
            "'return' with value in async generator",
            4,
        ),
        (
            "def f():\n    *a = x\n",
            "starred assignment target must be in a list or tuple",
            2,
        ),
        (
            "def f():\n    a, *b, *c = x\n",
            "multiple starred expressions in assignment",
            2,
        ),
        (
            "(a,\n *b,\n *c) = x\n",
            "multiple starred expressions in assignment",
            1,
        ),
        (
            "if False:\n    (a,\n     *b,\n     *c) = x\n",
            "multiple starred expressions in assignment",
            2,
        ),
        ("a[*f()]: int\n", "can't use starred expression here", 1),
    ] {
        syntax(source, message, line);
    }
}

#[test]
fn post_return_lowering_preserves_diagnostics_without_emitting_dead_code() {
    let code = function("def f():\n    return\n    g()\n    while True:\n        h()\n");
    assert_eq!(ops(&code), [Op::ENTER, Op::RETURN_NONE]);
    assert!(code.loops.is_empty());
    syntax(
        "if False:\n    class C:\n        yield 1\n",
        "'yield' outside function",
        3,
    );
    syntax(
        "def f():\n    return\n    a, *b, *c = values\n",
        "multiple starred expressions in assignment",
        3,
    );
}

#[test]
fn dead_loop_bodies_and_else_clauses_still_validate_break_context() {
    syntax(
        "while False:\n    def f():\n        break\n",
        "'break' outside loop",
        3,
    );
    syntax(
        "while True:\n    pass\nelse:\n    continue\n",
        "'continue' not properly in loop",
        4,
    );
}

#[test]
fn stores_and_return_keep_statement_positions() {
    let code = function("def f(a, g):\n    a.x = g()\n    return a\n");
    let decoded = instructions(&code);
    let store = decoded
        .iter()
        .find(|ins| ins.op == Op::STORE_ATTR)
        .expect("store");
    let returned = decoded
        .iter()
        .find(|ins| ins.op == Op::RETURN)
        .expect("return");
    let line = |pc| {
        code.positions
            .iter()
            .rev()
            .find(|position| position.pc as usize <= pc)
            .expect("position")
            .location
            .line
    };
    assert_eq!(line(store.pc), 2);
    assert_eq!(line(returned.pc), 3);
}

#[test]
fn return_finally_cleanup_cannot_replace_the_saved_return_value() {
    let code = function("def f(x):\n    try:\n        return x\n    finally:\n        x = 2\n");
    let decoded = instructions(&code);
    let returned = decoded
        .iter()
        .find(|ins| ins.op == Op::RETURN)
        .expect("return");
    assert_ne!(returned.a, 0);
    assert!(decoded.iter().any(|ins| ins.pc < returned.pc
        && ins.op == Op::MOVE
        && ins.a == returned.a
        && ins.d == 0));
}

#[test]
fn finally_return_overrides_pending_return() {
    let code = function("def f():\n    try:\n        return 1\n    finally:\n        return 2\n");
    let decoded = instructions(&code);
    let returned = decoded
        .iter()
        .find(|ins| ins.op == Op::RETURN)
        .expect("replacement return");
    let replacement = decoded
        .iter()
        .rev()
        .find(|ins| ins.pc < returned.pc && ins.op == Op::LOAD_SMALLINT)
        .expect("replacement value");
    assert_eq!(replacement.d, 2);
    assert_eq!(replacement.a, returned.a);
}

#[test]
fn break_and_continue_through_with_and_finally_emit_cleanups() {
    let code = function(
        "def f(xs, manager):\n    for x in xs:\n        try:\n            with manager:\n                if x: continue\n                break\n        finally:\n            cleanup()\n    else:\n        exhausted()\n",
    );
    assert!(count(&code, Op::WITH_EXIT) >= 3);
    assert!(count(&code, Op::CALL) >= 3);
    assert!(!code.exceptions.is_empty());
    let decoded = instructions(&code);
    let next = decoded
        .iter()
        .find(|ins| ins.op == Op::ITER_NEXT)
        .expect("next");
    assert!(
        decoded
            .iter()
            .any(|ins| ins.op == Op::JMP && ins.pc < next.pc && ins.target() == next.pc)
    );
}

/// The lines of `code` that have at least one instruction.
fn lines_with_instructions(code: &CodeUnit) -> Vec<u32> {
    let mut lines: Vec<u32> = code
        .positions
        .iter()
        .filter(|entry| (entry.pc as usize) < code.code.len())
        .map(|entry| entry.location.line)
        .collect();
    lines.sort_unstable();
    lines.dedup();
    lines
}

#[test]
fn statements_without_an_instruction_keep_a_line_marker() {
    // CPython 3.14.6 reports a `line` event for lines 2, 3, 4, 5, 6 and 8 here (line 7 is
    // dead): `try:`, `pass`, `...` and `if 0:` each keep an instruction on their line.
    let code = function(
        "def f(x):\n    try:\n        pass\n    except E:\n        ...\n    if 0:\n        g()\n    return x\n",
    );
    let lines = lines_with_instructions(&code);
    for line in [2, 3, 4, 5, 6, 8] {
        assert!(lines.contains(&line), "line {line} in {lines:?}");
    }
    assert!(
        !lines.contains(&7),
        "the dead `g()` emits nothing: {lines:?}"
    );
    assert!(count(&code, Op::NOP) >= 2, "`try:` and `if 0:` are NOPs");
}

#[test]
fn a_line_marker_next_to_an_instruction_of_its_line_is_dropped() {
    let code = function("def f(x):\n    if x: pass\n    for y in x: pass\n    return x\n");
    assert_eq!(count(&code, Op::NOP), 0, "{:?}", ops(&code));
}

#[test]
fn an_empty_loop_body_is_a_marker_the_loop_runs() {
    // CPython 3.14.6 reports line 3 on every iteration of `for y in x: pass`.
    let code = function("def f(x):\n    for y in x:\n        pass\n");
    let decoded = instructions(&code);
    let next = decoded
        .iter()
        .find(|ins| ins.op == Op::ITER_NEXT)
        .expect("loop bottom");
    let body = decoded
        .iter()
        .find(|ins| ins.pc == next.target())
        .expect("loop body");
    assert_eq!(body.op, Op::NOP);
}

#[test]
fn a_docstring_only_function_returns_on_its_def_line() {
    // CPython 3.14.6: `line` and `return` events on line 1 (the `def`), none on line 2.
    let code = function("def f():\n    \"\"\"doc\"\"\"\n");
    assert_eq!(ops(&code), [Op::ENTER, Op::RETURN_NONE]);
    assert_eq!(lines_with_instructions(&code), [1]);
}

#[test]
fn compile_time_warnings_follow_cpython() {
    // Expected (line, message) pairs from CPython 3.15.2's `compile` under "always"; the
    // `finally` copy compiled for the exceptional path issues none, a `break`-inlined one does.
    let source = "def f(y):\n    try:\n        pass\n    finally:\n        return 1\nassert (y, \"msg\")\nx = y is 1\nx = y is not ()\nif y is \"a\" or y: pass\n(1, 2)(3)\nNone[0]\n\"abc\"[\"a\"]\nfor i in y:\n    try:\n        break\n    finally:\n        print(1 is 2)\n";
    let (result, warnings) =
        compiler::compile_source(source, Mode::Module, "w.py", Options::default());
    result.expect("valid source");
    let actual: Vec<_> = warnings
        .iter()
        .map(|warning| (warning.line, &*warning.message))
        .collect();
    assert_eq!(
        actual,
        [
            (5, "'return' in a 'finally' block"),
            (6, "assertion is always true, perhaps remove parentheses?"),
            (7, "\"is\" with 'int' literal. Did you mean \"==\"?"),
            (8, "\"is not\" with 'tuple' literal. Did you mean \"!=\"?"),
            (9, "\"is\" with 'str' literal. Did you mean \"==\"?"),
            (
                10,
                "'tuple' object is not callable; perhaps you missed a comma?"
            ),
            (
                11,
                "'NoneType' object is not subscriptable; perhaps you missed a comma?"
            ),
            (
                12,
                "str indices must be integers or slices, not str; perhaps you missed a comma?"
            ),
            (17, "\"is\" with 'int' literal. Did you mean \"==\"?"),
            (17, "\"is\" with 'int' literal. Did you mean \"==\"?"),
        ]
    );
    assert!(warnings.iter().all(|warning| !warning.error.source_text));
    let quiet = "x = y is None\nx = y is (1, z)\nx = y is -1\nx = 'a'[0]\nx = [1][1:2]\nx = f(1)\n";
    let (_, warnings) = compiler::compile_source(quiet, Mode::Module, "q.py", Options::default());
    assert!(warnings.is_empty(), "{warnings:?}");
}
