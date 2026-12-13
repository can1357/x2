//! Expression contract examples and evaluation-order regressions.

use abi::{CmpFlags, CmpOp, Ins, Op};
use compiler::{CodeFlags, CodeUnit, Constant, Int, IterSite, compile, verify};
use frontend::ast::Mode;
use frontend::parse::parse;
use frontend::symtable::build;

fn module(source: &str) -> CodeUnit {
    let mut ast = parse(source, Mode::Module).expect("source parses");
    let symbols = build(&mut ast).expect("symbols resolve");
    let code = compile(&ast, &symbols, "expr.py").expect("source compiles");
    verify(&code).expect("compiled units verify");
    code
}

fn function(source: &str) -> CodeUnit {
    module(source).children.remove(0)
}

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

#[test]
fn arithmetic_example_pins_attribute_before_multiplication() {
    let code = function("def f(a, b): return a.x + b * 2\n");
    assert_eq!(
        ops(&code),
        [Op::ENTER, Op::LOAD_ATTR, Op::MULVK, Op::ADDVV, Op::RETURN]
    );
    assert_eq!(code.name(code.sites.attr[0]), "x");
    assert!(code.consts.contains(&Constant::Int(Int::Small(2))));
}

#[test]
fn constant_operand_forms_and_small_int_loads() {
    let code = function("def f(a): return 1 - a\n");
    assert_eq!(ops(&code), [Op::ENTER, Op::SUBKV, Op::RETURN]);
    for (source, expected) in [
        ("32767", Op::LOAD_SMALLINT),
        ("-32768", Op::LOAD_SMALLINT),
        ("32768", Op::LOAD_CONST),
    ] {
        let code = function(&format!("def f(): return {source}\n"));
        assert_eq!(ops(&code), [Op::ENTER, expected, Op::RETURN]);
    }
}

#[test]
fn literal_folding_is_bounded_and_retains_signed_zero() {
    let code =
        function("def f(): return (-0.0, -1j, ~18446744073709551616, +(1.5), (None, True))\n");
    assert_eq!(ops(&code), [Op::ENTER, Op::LOAD_CONST, Op::RETURN]);
    assert!(code.consts.contains(&Constant::Float((-0.0f64).to_bits())));
    assert!(code.consts.contains(&Constant::complex(-0.0, -1.0)));
    let inverted = Int::from_limbs(&[1, 0, 1]).negated();
    assert!(code.consts.contains(&Constant::Int(inverted)));
    let code = function("def f(): return 1 + 2\n");
    assert_eq!(ops(&code), [Op::ENTER, Op::LOAD_SMALLINT, Op::RETURN]);
    let code = function("def f(): return 2 ** 100\n");
    assert!(
        ops(&code).contains(&Op::POWVK),
        "results beyond i64 are not folded"
    );
    let code = function("def f(): return ~1.0\n");
    assert!(ops(&code).contains(&Op::INVERT));
}

#[test]
fn all_binary_and_unary_families() {
    for (operator, opcode) in [
        ("+", Op::ADDVK),
        ("-", Op::SUBVK),
        ("*", Op::MULVK),
        ("@", Op::MATMULVK),
        ("/", Op::TRUEDIVVK),
        ("//", Op::FLOORDIVVK),
        ("%", Op::MODVK),
        ("**", Op::POWVK),
        ("<<", Op::LSHIFTVK),
        (">>", Op::RSHIFTVK),
        ("&", Op::ANDVK),
        ("^", Op::XORVK),
        ("|", Op::ORVK),
    ] {
        let code = function(&format!("def f(a): return a {operator} 2\n"));
        assert_eq!(ops(&code), [Op::ENTER, opcode, Op::RETURN]);
    }
    for (operator, opcode) in [
        ("+", Op::POS),
        ("-", Op::NEG),
        ("~", Op::INVERT),
        ("not ", Op::NOT),
    ] {
        let code = function(&format!("def f(a): return {operator}a\n"));
        assert_eq!(ops(&code), [Op::ENTER, opcode, Op::RETURN]);
    }
}

#[test]
fn comparison_chain_example_preserves_rich_results() {
    let code = function("def f(a, b, c): return a < b < c\n");
    assert_eq!(
        ops(&code),
        [Op::ENTER, Op::MOVE, Op::CMP_LT, Op::BR_FALSE, Op::CMP_LT, Op::RETURN]
    );
    let comparisons: Vec<_> = instructions(&code)
        .into_iter()
        .filter(|(_, word)| word.op() == Some(Op::CMP_LT))
        .collect();
    assert_eq!(comparisons[0].1.c(), comparisons[1].1.b());
}

#[test]
fn middle_call_in_comparison_chain_runs_once() {
    let code = function("def f(a, g, c, d): return a < g() < c < d\n");
    assert_eq!(ops(&code).iter().filter(|&&op| op == Op::CALL).count(), 1);
    assert_eq!(ops(&code).iter().filter(|&&op| op == Op::CMP_LT).count(), 3);
    assert_eq!(
        ops(&code).iter().filter(|&&op| op == Op::BR_FALSE).count(),
        2
    );
}

#[test]
fn branch_comparisons_fuse_and_not_flips_only_sense() {
    let code = function("def f(a, b, c):\n if not (a < b < c): return 1\n return 2\n");
    assert_eq!(
        ops(&code).iter().filter(|&&op| op == Op::BR_CMP_VV).count(),
        2
    );
    assert!(!ops(&code).contains(&Op::CMP_LT));
    for (_, word) in instructions(&code)
        .into_iter()
        .filter(|(_, word)| word.op() == Some(Op::BR_CMP_VV))
    {
        assert_eq!(
            CmpFlags::from_u8(word.c() as u8).expect("flags").op(),
            CmpOp::Lt
        );
    }
    let code = function("def f(a):\n if a is None: return 1\n return 2\n");
    assert!(ops(&code).contains(&Op::BR_CMP_VK));
}

#[test]
fn rich_value_comparisons_read_the_literal_from_the_pool() {
    for (expr, op, left) in [
        ("1 < x", CmpOp::Lt, true),
        ("x not in (1,)", CmpOp::NotIn, false),
    ] {
        let code = function(&format!("def f(x): return {expr}\n"));
        assert_eq!(ops(&code), [Op::ENTER, Op::CMP_K, Op::RETURN]);
        let flags = CmpFlags::from_u8(code.code[2].bits() as u8).unwrap();
        assert_eq!((flags.op(), flags.constant_left()), (op, left));
    }
}

#[test]
fn branch_constants_keep_source_order_across_a_chain() {
    let code = function("def f(x):\n if 1 < x < 5: return x\n return None\n");
    let branches: Vec<_> = instructions(&code)
        .into_iter()
        .filter(|(_, word)| word.op() == Some(Op::BR_CMP_VK))
        .map(|(_, word)| {
            let flags = CmpFlags::from_u8(word.c() as u8).unwrap();
            (flags.op(), flags.constant_left(), &code.consts[word.b()])
        })
        .collect();
    assert_eq!(
        branches,
        [
            (CmpOp::Lt, true, &Constant::Int(Int::Small(1))),
            (CmpOp::Lt, false, &Constant::Int(Int::Small(5))),
        ]
    );
    assert!(!ops(&code).contains(&Op::LOAD_SMALLINT));
}

#[test]
fn membership_folds_only_terminal_literal_displays() {
    for (container, frozen) in [("[1, 2]", false), ("{1, 2}", true)] {
        let code = function(&format!("def f(x): return x in {container}\n"));
        assert!(!ops(&code).contains(&Op::BUILD_LIST));
        assert!(!ops(&code).contains(&Op::BUILD_SET));
        assert!(code.consts.iter().any(|constant| if frozen {
            matches!(constant, Constant::FrozenSet(_))
        } else {
            matches!(constant, Constant::Tuple(_))
        }));
    }
    let code = function("def f(x, y): return x in [1, 2] == y\n");
    assert!(ops(&code).contains(&Op::BUILD_LIST));
}

/// The target and sense of the compare-and-branch at `pc`.
fn branch_at(code: &CodeUnit, pc: u32) -> (u32, bool) {
    let instruction = compiler::decode(&code.code)
        .expect("code decodes")
        .into_iter()
        .find(|instruction| instruction.pc == pc)
        .expect("an instruction starts at pc");
    let (target, _) = instruction.jump().expect("a branch");
    let flags = CmpFlags::from_u8(instruction.value(2) as u8).expect("comparison flags");
    (target as u32, flags.sense() == abi::BranchSense::IfTrue)
}

#[test]
fn lowered_membership_displays_record_their_regions() {
    let source = "def f(x, a, b):\n    if x not in [a, b]:\n        return 1\n    \
                  return x in (a, 1, b, a, b, a, b, a)\n";
    let module = module(source);
    let code = &module.children[0];
    let [condition, value] = code.membership[..] else {
        panic!("two regions: {:?}", code.membership);
    };
    // `not in` branches to the else arm when the needle is found; CPython: `CONTAINS_OP 1`,
    // `POP_JUMP_IF_FALSE` to the else arm.
    assert_eq!((condition.items, condition.negated), (2, true));
    let last = code
        .code
        .iter()
        .enumerate()
        .take(condition.end as usize)
        .filter(|(_, word)| word.op() == Some(Op::BR_CMP_VV))
        .map(|(pc, _)| pc as u32)
        .last()
        .expect("the chain's last branch");
    let (target, if_true) = branch_at(code, last);
    assert!(if_true);
    assert_eq!(
        condition.jump,
        Some(compiler::MembershipJump {
            if_true: false,
            target
        })
    );
    assert_eq!((value.items, value.negated, value.jump), (8, false, None));
    for region in [condition, value] {
        assert!(matches!(
            code.code[region.start as usize].op(),
            Some(Op::BR_CMP_VV | Op::BR_CMP_VK)
        ));
    }
    // Every format that carries a unit carries its regions.
    let listing = compiler::disassemble(&module);
    assert!(listing.contains("membership: "), "{listing}");
    assert_eq!(compiler::disasm::parse(&listing).expect("listing parses"), module);
    let blob = compiler::cache::encode(&module);
    assert_eq!(compiler::cache::decode(&blob).expect("blob decodes"), module);
    // The verifier keeps the presentation well defined.
    for edit in [
        |code: &mut CodeUnit| code.membership[0].start += 1,
        |code: &mut CodeUnit| code.membership[0].end = code.membership[0].start + 1,
        |code: &mut CodeUnit| code.membership[1].start = code.membership[0].start,
        |code: &mut CodeUnit| code.membership[0].items = 9,
        |code: &mut CodeUnit| code.membership[1].end = code.code.len() as u32 + 1,
        // The first two checks, now outside the region, would jump to its hidden `True`.
        |code: &mut CodeUnit| code.membership[1].start += 4,
    ] {
        let mut broken = code.clone();
        edit(&mut broken);
        assert!(verify(&broken).is_err(), "{:?}", broken.membership);
    }
}

#[test]
fn boolean_join_example_and_conditional_expression() {
    let code = function("def f(a, b): return a or b\n");
    assert_eq!(
        ops(&code),
        [Op::ENTER, Op::MOVE, Op::BR_TRUE, Op::MOVE, Op::RETURN]
    );
    let code = function("def f(a, b, c): return a if c else b\n");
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
    let code = function("def f(a, b, c): return a and (b or c)\n");
    assert!(!ops(&code).contains(&Op::BOOL));
}

#[test]
fn boolean_conditions_and_constant_conditions_do_not_box() {
    let code = function("def f(a, b, c):\n if a and (b or not c): return 1\n return 2\n");
    assert!(!ops(&code).contains(&Op::BOOL));
    assert!(!ops(&code).contains(&Op::NOT));
    let code = function("def f():\n if True: return 1\n return 2\n");
    assert!(!ops(&code).contains(&Op::BR_TRUE));
    assert!(!ops(&code).contains(&Op::BR_FALSE));
}

#[test]
fn slice_example_and_constant_subscript() {
    let code = function("def f(a, n): return a[1:n]\n");
    assert_eq!(
        ops(&code),
        [
            Op::ENTER,
            Op::LOAD_SMALLINT,
            Op::MOVE,
            Op::BUILD_SLICE,
            Op::GET_ITEM,
            Op::RETURN
        ]
    );
    let code = function("def f(a): return a[1]\n");
    assert_eq!(ops(&code), [Op::ENTER, Op::GET_ITEM_K, Op::RETURN]);
    // CPython 3.14 folds a slice of literals (`:`) to a slice constant but builds `::-1`,
    // whose `-1` is a unary expression.
    let code = function("def f(a, i): return a[:, i, ::-1]\n");
    assert_eq!(
        ops(&code)
            .iter()
            .filter(|&&op| op == Op::BUILD_SLICE)
            .count(),
        1
    );
    assert!(ops(&code).contains(&Op::BUILD_TUPLE));
    assert!(
        code.consts
            .iter()
            .any(|constant| matches!(constant, Constant::Slice { .. }))
    );
}

#[test]
fn literal_slices_are_slice_constants() {
    // Oracle: `a[1:2]` is `LOAD_CONST slice(1, 2, None)` + subscript in CPython 3.14.
    let code = function("def f(a): return a[1:2]\n");
    assert_eq!(ops(&code), [Op::ENTER, Op::GET_ITEM_K, Op::RETURN]);
    let Some(&Constant::Slice { start, stop, step }) = code
        .consts
        .iter()
        .find(|constant| matches!(constant, Constant::Slice { .. }))
    else {
        panic!("a slice constant")
    };
    assert_eq!(
        [
            &code.consts[start.index()],
            &code.consts[stop.index()],
            &code.consts[step.index()]
        ],
        [
            &Constant::Int(Int::Small(1)),
            &Constant::Int(Int::Small(2)),
            &Constant::None
        ]
    );
    let code = function("def f(a, v):\n    a[:] = v\n");
    assert!(ops(&code).contains(&Op::SET_ITEM_K));
    assert!(!ops(&code).contains(&Op::BUILD_SLICE));
}

#[test]
fn calls_choose_plain_keyword_and_method_windows() {
    for (source, opcode, lookup) in [
        ("def f(g, a): return g(a)\n", Op::CALL, Op::MOVE),
        ("def f(g, a): return g(a, k=1)\n", Op::CALL_KW, Op::MOVE),
        (
            "def f(o, a): return o.m(a)\n",
            Op::CALL_METHOD,
            Op::LOAD_METHOD,
        ),
        (
            "def f(o, a): return o.m(a, k=1)\n",
            Op::CALL_METHOD,
            Op::LOAD_METHOD,
        ),
    ] {
        let code = function(source);
        assert!(ops(&code).contains(&opcode));
        assert!(ops(&code).contains(&lookup));
    }
    let code = function("def f(g, a): return g(a, k=1)\n");
    let names = code.sites.call[0].kwnames.expect("keyword site");
    let Constant::KwNames(names) = &code.consts[names.index()] else {
        panic!("keyword tuple")
    };
    assert_eq!(code.name(names[0]), "k");
}

#[test]
fn expanded_call_contract_example() {
    let code = function("def f(g, a, x, m): return g(1, *a, x, k=2, **m)\n");
    assert_eq!(
        ops(&code),
        [
            Op::ENTER,
            Op::MOVE,
            Op::LOAD_SMALLINT,
            Op::BUILD_LIST,
            Op::LIST_EXTEND,
            Op::LIST_APPEND,
            Op::LOAD_SMALLINT,
            Op::BUILD_DICT_SHAPE,
            Op::DICT_MERGE,
            Op::CALL_EX,
            Op::RETURN
        ]
    );
    let (_, call) = instructions(&code)
        .into_iter()
        .find(|(_, word)| word.op() == Some(Op::CALL_EX))
        .expect("expanded call");
    assert_eq!(call.b(), call.c());
}

#[test]
fn single_star_and_mixed_star_have_different_error_paths() {
    let single = function("def f(g): return g(*1)\n");
    assert!(!ops(&single).contains(&Op::LIST_EXTEND));
    assert!(!ops(&single).contains(&Op::BUILD_LIST));
    let mixed = function("def f(g): return g(1, *2)\n");
    assert!(ops(&mixed).contains(&Op::LIST_EXTEND));
    assert!(ops(&mixed).contains(&Op::BUILD_LIST));
}

#[test]
fn keyword_merge_runs_and_nested_argument_calls() {
    let code = function("def f(g, a, m, n, h): return g(*a, x=h(), **m, y=h(), z=h(), **n)\n");
    assert_eq!(
        ops(&code)
            .iter()
            .filter(|&&op| op == Op::DICT_MERGE)
            .count(),
        3
    );
    assert_eq!(ops(&code).iter().filter(|&&op| op == Op::CALL).count(), 3);
    assert_eq!(
        ops(&code).iter().filter(|&&op| op == Op::CALL_EX).count(),
        1
    );
}

#[test]
fn class_call_can_pack_its_already_staged_leading_arguments() {
    let code = module("class C(*bases, metaclass=M, **kw): pass\n");
    assert!(ops(&code).contains(&Op::BUILD_LIST));
    assert!(ops(&code).contains(&Op::LIST_EXTEND));
    assert!(ops(&code).contains(&Op::CALL_EX));
}

#[test]
fn f_string_example_formats_fields_then_builds_one_string_per_level() {
    let code = function("def f(x, w): return f\"a{x!r:>{w}}b\"\n");
    assert_eq!(
        ops(&code),
        [
            Op::ENTER,
            Op::LOAD_CONST,
            Op::LOAD_CONST,
            Op::FORMAT_VALUE,
            Op::BUILD_STR,
            Op::FORMAT_VALUE,
            Op::LOAD_CONST,
            Op::BUILD_STR,
            Op::RETURN
        ]
    );
    let code = function("def f(x): return f'{x}'\n");
    assert_eq!(ops(&code), [Op::ENTER, Op::FORMAT_VALUE, Op::RETURN]);
}

#[test]
fn template_example_records_static_strings_and_interpolations() {
    let code = function("def f(x, y): return t\"a{x!r:>{y}}b{y=}\"\n");
    assert_eq!(
        ops(&code)
            .iter()
            .filter(|&&op| op == Op::BUILD_INTERPOLATION)
            .count(),
        2
    );
    assert_eq!(
        ops(&code)
            .iter()
            .filter(|&&op| op == Op::BUILD_TEMPLATE)
            .count(),
        1
    );
    let Constant::Template(strings) = code
        .consts
        .iter()
        .find(|constant| matches!(constant, Constant::Template(_)))
        .expect("template strings")
    else {
        unreachable!()
    };
    let text: Vec<_> = strings
        .iter()
        .map(|index| {
            let Constant::Str(value) = &code.consts[index.index()] else {
                panic!("static string")
            };
            value.as_py_str().as_str().expect("ASCII static string")
        })
        .collect();
    assert_eq!(text, ["a", "by=", ""]);
    let code = function("def f(x, y): return t'{x}{y}'\n");
    let Constant::Template(strings) = code
        .consts
        .iter()
        .find(|constant| matches!(constant, Constant::Template(_)))
        .expect("template strings")
    else {
        unreachable!()
    };
    assert_eq!(strings.len(), 3);
}

#[test]
fn displays_unpack_with_the_correct_container_operations() {
    for (source, build, add, extend) in [
        (
            "def f(a, b, c): return [a, *b, c]\n",
            Op::BUILD_LIST,
            Op::LIST_APPEND,
            Op::LIST_EXTEND,
        ),
        (
            "def f(a, b, c): return {a, *b, c}\n",
            Op::BUILD_SET,
            Op::SET_ADD,
            Op::SET_UPDATE,
        ),
    ] {
        let code = function(source);
        assert!(ops(&code).contains(&build));
        assert!(ops(&code).contains(&add));
        assert!(ops(&code).contains(&extend));
    }
    let code = function("def f(a, b): return (a, *b)\n");
    assert!(ops(&code).contains(&Op::LOAD_COMMON_CONST));
    assert!(ops(&code).contains(&Op::CALL));
    assert!(!ops(&code).contains(&Op::LOAD_GLOBAL));
    let code = function("def f(a, b, c): return {'a': a, **b, 'c': c}\n");
    assert!(ops(&code).contains(&Op::DICT_UPDATE));
    assert!(ops(&code).contains(&Op::DICT_SET));
}

#[test]
fn fixed_key_dict_runs_share_the_value_window_builder() {
    let code = function("def f(x, m): return {'x !': x, **m, '2': x, '1': x}\n");
    let builders: Vec<_> = instructions(&code).into_iter()
        .filter(|(_, ins)| ins.op() == Some(Op::BUILD_DICT_SHAPE))
        .map(|(pc, ins)| {
            let Constant::DictShape(keys) = &code.consts[code.code[pc + 1].bits() as usize] else {
                panic!("missing ordered key descriptor")
            };
            assert_eq!(keys.len(), ins.c());
            keys.iter().map(|key| {
                let Constant::Str(text) = &code.consts[key.index()] else { panic!("not str") };
                text.as_py_str().as_str().unwrap()
            }).collect::<Vec<_>>()
        }).collect();
    assert_eq!(builders, [vec!["x !"], vec!["2", "1"]]);
    let grows = function("def f(x):\n d = {}\n d['first'] = x\n return d\n");
    assert!(ops(&grows).contains(&Op::BUILD_DICT_SHAPE));
    let dynamic = function("def f(k, x):\n d = {}\n d[k] = x\n return d\n");
    assert!(!ops(&dynamic).contains(&Op::BUILD_DICT_SHAPE));
    for display in ["{'x': x, 'x': x}", "{'x': x, x: x}", "{}"] {
        let code = function(&format!("def f(x): return {display}\n"));
        assert!(ops(&code).contains(&Op::BUILD_DICT));
        assert!(!ops(&code).contains(&Op::BUILD_DICT_SHAPE));
    }
}

#[test]
fn dict_pair_runs_are_evaluated_before_their_keys_are_hashed() {
    let code = function("def f(m, a, b, c, d): return {**m, a(): b(), c(): d()}\n");
    let operations = ops(&code);
    let builds: Vec<_> = operations
        .iter()
        .enumerate()
        .filter_map(|(index, &op)| (op == Op::BUILD_DICT).then_some(index))
        .collect();
    assert_eq!(builds.len(), 2);
    assert_eq!(
        operations[..builds[1]]
            .iter()
            .filter(|&&op| op == Op::CALL)
            .count(),
        4
    );
    assert!(!operations.contains(&Op::DICT_SET));
}

#[test]
fn walrus_snapshots_left_local_and_keeps_nonlocal_value_without_reload() {
    let code = function("def f(x): return x + (x := 2)\n");
    assert_eq!(
        ops(&code),
        [
            Op::ENTER,
            Op::MOVE,
            Op::LOAD_SMALLINT,
            Op::ADDVV,
            Op::RETURN
        ]
    );
    let code = function("def f():\n global x\n return (x := g())\n");
    assert_eq!(
        ops(&code)
            .iter()
            .filter(|&&op| op == Op::LOAD_GLOBAL)
            .count(),
        1
    );
    assert!(ops(&code).contains(&Op::STORE_GLOBAL));
}

#[test]
fn attribute_left_operand_is_computed_before_call_on_right() {
    let code = function("def f(a, g): return a.b + g()\n");
    let operations = ops(&code);
    assert!(
        operations
            .iter()
            .position(|&op| op == Op::LOAD_ATTR)
            .expect("attribute")
            < operations
                .iter()
                .position(|&op| op == Op::CALL)
                .expect("call")
    );
    let words = instructions(&code);
    let attribute = words
        .iter()
        .find(|(_, word)| word.op() == Some(Op::LOAD_ATTR))
        .expect("attribute")
        .1;
    let call = words
        .iter()
        .find(|(_, word)| word.op() == Some(Op::CALL))
        .expect("call")
        .1;
    assert!(attribute.a() < call.b() - 4);
}

#[test]
fn await_example_uses_the_fixed_delegation_shape() {
    let code = function("async def f(a): return await a\n");
    assert!(code.flags.contains(CodeFlags::COROUTINE));
    assert_eq!(
        ops(&code),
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
    // The YIELD resumes at its SEND: the delegation loop has no backward jump.
    assert!(code.loops.is_empty());
}

#[test]
fn yield_and_yield_from_share_the_resumable_protocol() {
    let code = function("def f(a):\n x = yield a\n yield\n return (yield from x)\n");
    assert!(code.flags.contains(CodeFlags::GENERATOR));
    assert_eq!(code.sites.iter, [IterSite::YieldFrom]);
    assert_eq!(ops(&code).iter().filter(|&&op| op == Op::YIELD).count(), 3);
    assert_eq!(ops(&code).iter().filter(|&&op| op == Op::SEND).count(), 1);
}

#[test]
fn invalid_top_level_yield_reports_its_source_line() {
    let mut ast = parse("pass\nyield 1\n", Mode::Module).expect("yield parses");
    let symbols = build(&mut ast).expect("module yield reaches code generation");
    let error = compile(&ast, &symbols, "expr.py").expect_err("module yield is invalid");
    assert_eq!(error.line, 2);
    assert_eq!(&*error.message, "'yield' outside function");
}
