//! The verifier is also used on hostile serialized code, not only compiler output.

use std::panic::{AssertUnwindSafe, catch_unwind};

use abi::{Ins, Op};
use compiler::{
    CallSite, CellDesc, CellSource, ClassPattern, CodeFlags, CodeUnit, ConstIdx, Constant,
    ExceptionEntry, FunctionInputs, FunctionSpec, IterSite, Location, NameIdx, PositionEntry,
    Sites, VerifyError, compile, live_tops, verify,
};
use frontend::ast::{Mode, PyString};
use frontend::parse::parse;
use frontend::symtable::build;

fn unit(body: &[Ins]) -> CodeUnit {
    let mut code = vec![Ins::ad(Op::ENTER, 0, 0)];
    code.extend_from_slice(body);
    code.push(Ins::ad(Op::RETURN_NONE, 0, 0));
    CodeUnit {
        name: "f".into(),
        qualname: "f".into(),
        filename: "verify.py".into(),
        first_line: 1,
        flags: CodeFlags::OPTIMIZED,
        argcount: 0,
        posonly: 0,
        kwonly: 0,
        nlocals: 0,
        framesize: 8,
        code,
        consts: Vec::new(),
        children: Vec::new(),
        names: Vec::new(),
        slot_names: Vec::new(),
        virtual_tuples: Vec::new(),
        membership: Vec::new(),
        cells: Vec::new(),
        sites: Sites::default(),
        exceptions: Vec::new(),
        positions: vec![PositionEntry {
            pc: 0,
            location: Location::default(),
        }],
        loops: Vec::new(),
        docstring: None,
        live_tops: Vec::new(),
    }
}

fn accepted(code: &CodeUnit) {
    assert_eq!(verify(code), Ok(()), "valid neighbour: {}", code.qualname);
}

fn rejected(code: &CodeUnit, rule: &str) -> VerifyError {
    let error = verify(code).expect_err("malformed unit must be rejected");
    assert_eq!(error.rule, rule, "{error}");
    assert!(!error.qualname.is_empty());
    assert!(error.to_string().contains(&format!(": {rule}: ")));
    error
}

fn pair(rule: &str, valid: &CodeUnit, invalid: &CodeUnit) {
    accepted(valid);
    rejected(invalid, rule);
}

fn named_slot(code: &mut CodeUnit, name: &str) -> NameIdx {
    let index = NameIdx::new(code.names.len() as u32);
    code.names.push(name.into());
    code.slot_names.push(index);
    code.nlocals += 1;
    index
}

fn function() -> CodeUnit {
    let mut code = unit(&[Ins::abc(Op::MAKE_FUNCTION, 0, 0, 1)]);
    code.children.push(unit(&[]));
    code.consts.push(Constant::Code(0));
    code.consts.push(Constant::Function(FunctionSpec {
        inputs: FunctionInputs::empty(),
        base: 8,
        cells: 0,
        env: None,
    }));
    code
}

fn resumable(body: &[Ins]) -> CodeUnit {
    let mut code = unit(body);
    code.flags |= CodeFlags::GENERATOR;
    named_slot(&mut code, ".generator");
    code.code.insert(1, Ins::ad(Op::RESUME, 1, 0));
    code
}

#[test]
fn decode_rule() {
    let valid = unit(&[Ins::ad(Op::NOP, 0, 0)]);
    for bits in [0xd0, 0xe0, 0xf0, 0xff] {
        let mut invalid = valid.clone();
        invalid.code[1] = Ins::from_bits(bits);
        pair("decode", &valid, &invalid);
    }
    for tail in [
        vec![Ins::from_bits(u32::from(Op::WIDE32 as u8))],
        vec![Ins::from_bits(u32::from(Op::WIDE32 as u8)), Ins::x(0)],
        Ins::wide32_abc(Op::ADDVV, 1, 0x1_0000, 2).to_vec(),
        Ins::wide32_abc(Op::ADDVV, 1, 0, 2).to_vec(),
        vec![Ins::from_bits(0)],
        vec![Ins::from_bits(0), Ins::from_bits(0)],
        vec![Ins::abc(Op::GET_ITEM, 0, 0, 0)],
        vec![Ins::from_bits(0), Ins::abc(Op::GET_ITEM, 0, 0, 0)],
    ] {
        let mut invalid = unit(&[]);
        invalid.code.truncate(1);
        invalid.code.extend(tail);
        pair("decode", &valid, &invalid);
    }
}

#[test]
fn wide32_keeps_full_site_indices_and_payloads_off_instruction_boundaries() {
    let mut body = vec![Ins::aj(Op::BR_TRUE, 0, 0)];
    body.extend(Ins::wide32_abc(Op::LOAD_ATTR, 0, 0, 0x1_0000));
    let mut valid = unit(&body);
    valid.names.push("x".into());
    valid.sites.attr.resize(0x1_0001, NameIdx::new(0));
    accepted(&valid);
    valid.code[1] = Ins::aj(Op::BR_TRUE, 0, 1);
    rejected(&valid, "jump");
    valid.code[1] = Ins::aj(Op::BR_TRUE, 0, 0);
    valid.sites.attr.pop();
    rejected(&valid, "site");
}

#[test]
fn enter_rule() {
    let valid = unit(&[]);
    let mut invalid = valid.clone();
    invalid.code[0] = Ins::ad(Op::NOP, 0, 0);
    pair("enter", &valid, &invalid);
    let mut invalid = unit(&[Ins::ad(Op::ENTER, 0, 0)]);
    pair("enter", &valid, &invalid);
    invalid.code.clear();
    pair("enter", &valid, &invalid);
}

#[test]
fn unused_rule_in_core_and_wide_prefix() {
    let valid = unit(&[Ins::ad(Op::LOAD_NONE, 0, 0)]);
    let invalid = unit(&[Ins::ad(Op::LOAD_NONE, 0, 1)]);
    pair("unused", &valid, &invalid);
    let mut wide = unit(&Ins::wide_ad(Op::LOAD_NONE, 0, 0));
    accepted(&wide);
    wide.code[1] = Ins::from_bits(1 << 16);
    pair("unused", &valid, &wide);
    let mut wide = unit(&Ins::wide_abc(Op::DELETE_ATTR, 0, 0, 0));
    wide.names.push("x".into());
    wide.sites.attr.push(NameIdx::new(0));
    accepted(&wide);
    wide.code[1] = Ins::from_bits(1 << 24);
    rejected(&wide, "unused");
}

#[test]
fn reg_rule_in_narrow_and_wide_operands() {
    let valid = unit(&[Ins::ad(Op::MOVE, 7, 7)]);
    let invalid = unit(&[Ins::ad(Op::MOVE, 8, 7)]);
    pair("reg", &valid, &invalid);
    let invalid = unit(&[Ins::ad(Op::MOVE, 7, 8)]);
    pair("reg", &valid, &invalid);
    let mut valid = unit(&Ins::wide_ad(Op::MOVE, 256, 256));
    valid.framesize = 257;
    let mut invalid = valid.clone();
    invalid.framesize = 256;
    pair("reg", &valid, &invalid);
}

#[test]
fn checked_locals_must_be_fixed_slots() {
    for (good, bad) in [
        (Ins::ad(Op::LOAD_LOCAL, 2, 0), Ins::ad(Op::LOAD_LOCAL, 2, 1)),
        (
            Ins::ad(Op::DELETE_LOCAL, 0, 0),
            Ins::ad(Op::DELETE_LOCAL, 1, 0),
        ),
        (Ins::ad(Op::MAKE_CELL, 0, 0), Ins::ad(Op::MAKE_CELL, 1, 0)),
    ] {
        let mut valid = unit(&[good]);
        named_slot(&mut valid, "x");
        let mut invalid = valid.clone();
        invalid.code[1] = bad;
        pair("reg", &valid, &invalid);
    }
}

#[test]
fn slice_window_requires_two_or_three_bounds() {
    for count in [2, 3] {
        accepted(&unit(&[Ins::abc(Op::BUILD_SLICE, 0, 1, count)]));
    }
    let valid = unit(&[Ins::abc(Op::BUILD_SLICE, 0, 1, 2)]);
    for count in [0, 1, 4] {
        pair(
            "window",
            &valid,
            &unit(&[Ins::abc(Op::BUILD_SLICE, 0, 1, count)]),
        );
    }
}

#[test]
fn js_flags_are_range_checked() {
    use compiler::opflags::{
        JS_BINOP_K_LEFT, JS_BR_CMP_CONST, JS_BR_CMP_CONST_LEFT, JS_BR_CMP_MAX, JS_BR_IF_TRUE,
        JS_OP_MAX, JS_OP_PREPARE_KEY, JS_UNARY_MAX,
    };

    let binop = |flags| unit(&[Ins::abc(Op::JS_BINOP, 0, 1, 2), Ins::x(flags)]);
    pair("flags", &binop(JS_OP_PREPARE_KEY), &binop(JS_OP_PREPARE_KEY + 1));
    rejected(&binop(JS_BINOP_K_LEFT), "flags");
    accepted(&binop(0));

    let binop_k = |flags| {
        let mut code = unit(&[Ins::abc(Op::JS_BINOP_K, 0, 1, 0), Ins::x(flags)]);
        code.consts.push(Constant::Undefined);
        code
    };
    pair(
        "flags",
        &binop_k(JS_OP_MAX | JS_BINOP_K_LEFT),
        &binop_k(JS_OP_PREPARE_KEY | JS_BINOP_K_LEFT),
    );
    rejected(&binop_k(2 * JS_BINOP_K_LEFT), "flags");

    let unary = |flags| unit(&[Ins::abc(Op::JS_UNARY, 0, 0, flags)]);
    pair(
        "flags",
        &unary(JS_UNARY_MAX as u8),
        &unary(JS_UNARY_MAX as u8 + 1),
    );
    rejected(&unit(&[Ins::abc(
        Op::JS_UNARY, 0, 1, compiler::opflags::JS_UNARY_SLOPPY_THIS as u8,
    )]), "flags");

    let truthy = |flags| unit(&[Ins::abc(Op::JS_BR_TRUTHY, 0, flags, 0), Ins::x_jump(0)]);
    accepted(&truthy(0));
    pair(
        "flags",
        &truthy(JS_BR_IF_TRUE as u8),
        &truthy(JS_BR_IF_TRUE as u8 + 1),
    );

    let cmp = |flags| unit(&[Ins::abc(Op::JS_BR_CMP, 0, 1, flags), Ins::x_jump(0)]);
    accepted(&cmp(0));
    pair(
        "flags",
        &cmp(JS_BR_CMP_MAX as u8),
        &cmp(JS_BR_CMP_CONST_LEFT as u8),
    );

    let mut const_cmp = cmp((JS_BR_CMP_CONST | JS_BR_CMP_CONST_LEFT) as u8);
    const_cmp.consts.extend([Constant::None, Constant::Undefined]);
    accepted(&const_cmp);
    const_cmp.consts.pop();
    rejected(&const_cmp, "const");
}

#[test]
fn js_wide_constant_operands_validate_without_large_register_file() {
    use compiler::opflags::{JS_BINOP_K_LEFT, JS_BR_CMP_CONST, JS_BR_CMP_LT, JS_OP_SUB};

    let flags = JS_BR_CMP_CONST | (JS_BR_CMP_LT << 1);
    let [cmp_wide, cmp] = Ins::wide_abc(Op::JS_BR_CMP, 1, 300, flags as u16);
    let [bin_wide, bin] = Ins::wide_abc(Op::JS_BINOP_K, 2, 1, 300);
    let mut code = unit(&[
        cmp_wide,
        cmp,
        Ins::x_jump(3),
        bin_wide,
        bin,
        Ins::x(JS_OP_SUB | JS_BINOP_K_LEFT),
    ]);
    code.consts.extend((0..=300).map(|n| Constant::float(f64::from(n))));
    accepted(&code);
    let dump = compiler::disassemble(&code);
    assert!(dump.lines().any(|line| {
        line.contains("JS_BR_CMP_K r1, K300") && line.contains("[wide]")
    }), "{dump}");
    assert!(dump.lines().any(|line| {
        line.contains("JS_BINOP_KV r2, r1, K300") && line.contains("[wide]")
    }), "{dump}");
    code.consts.pop();
    rejected(&code, "const");
}

#[test]
fn format_without_spec_must_repeat_the_value_register() {
    for conversion in 0..=3 {
        let valid = unit(&[Ins::abc(Op::FORMAT_VALUE, 0, 1, 1), Ins::x(conversion)]);
        let invalid = unit(&[Ins::abc(Op::FORMAT_VALUE, 0, 1, 2), Ins::x(conversion)]);
        pair("flags", &valid, &invalid);
        accepted(&unit(&[
            Ins::abc(Op::FORMAT_VALUE, 0, 1, 2),
            Ins::x(conversion | 4),
        ]));
    }
}

#[test]
fn window_rule_for_every_span() {
    let cases = [
        (Ins::ad(Op::WITH_ENTER, 6, 0), Ins::ad(Op::WITH_ENTER, 7, 0)),
        (
            Ins::abc(Op::BUILD_LIST, 0, 7, 1),
            Ins::abc(Op::BUILD_LIST, 0, 7, 2),
        ),
        (
            Ins::abc(Op::BUILD_DICT, 0, 6, 1),
            Ins::abc(Op::BUILD_DICT, 0, 7, 1),
        ),
        (Ins::ad(Op::CLEAR, 7, 1), Ins::ad(Op::CLEAR, 7, 2)),
        (
            Ins::abc(Op::COPY_RANGE, 6, 6, 2),
            Ins::abc(Op::COPY_RANGE, 7, 6, 2),
        ),
    ];
    for (good, bad) in cases {
        pair("window", &unit(&[good]), &unit(&[bad]));
    }
    let valid = unit(&[Ins::abc(Op::UNPACK_EX, 6, 0, 0), Ins::x(1)]);
    let invalid = unit(&[Ins::abc(Op::UNPACK_EX, 6, 0, 0), Ins::x(u32::MAX)]);
    pair("window", &valid, &invalid);
    for (op, good_b, good_c, bad_b, bad_c) in [
        (Op::CALL, 8, 0, 3, 0),
        (Op::CALL, 7, 1, 7, 2),
        (Op::CALL_METHOD, 7, 0, 7, 1),
        (Op::CALL_EX, 6, 6, 7, 7),
        (Op::CALL_EX, 6, 6, 5, 6),
    ] {
        let mut valid = unit(&[Ins::abc(op, 0, good_b, good_c), Ins::x(0)]);
        valid.sites.call.push(CallSite { kwnames: None });
        let mut invalid = valid.clone();
        invalid.code[1] = Ins::abc(op, 0, bad_b, bad_c);
        pair("window", &valid, &invalid);
    }
    accepted(&unit(&[Ins::abc(Op::BUILD_LIST, 0, 7, 0)]));
    accepted(&unit(&[Ins::abc(Op::BUILD_LIST, 0, 8, 0)]));
}

#[test]
fn empty_data_windows_accept_any_decodable_base() {
    for base in [8, 9, u16::MAX] {
        for op in [
            Op::BUILD_LIST,
            Op::BUILD_TUPLE,
            Op::BUILD_SET,
            Op::BUILD_DICT,
            Op::BUILD_STR,
        ] {
            accepted(&unit(&Ins::wide_abc(op, 0, base, 0)));
        }
        accepted(&unit(&Ins::wide_ad(Op::CLEAR, base, 0)));
        accepted(&unit(&Ins::wide_abc(Op::UNPACK, base, 0, 0)));
        accepted(&unit(&Ins::wide_abc(Op::COPY_RANGE, base, base, 0)));
    }
    let mut code = unit(&Ins::wide_ad(Op::CLEAR, u16::MAX, 0));
    code.framesize = 0;
    accepted(&code);
}

#[test]
fn empty_calls_still_require_headers_and_unpack_ex_still_writes_a_list() {
    let mut valid = unit(&[Ins::abc(Op::CALL, 0, 8, 0), Ins::x(0)]);
    valid.sites.call.push(CallSite { kwnames: None });
    accepted(&valid);
    for base in [3, 9, u16::MAX] {
        let mut invalid = unit(&Ins::wide_abc(Op::CALL, 0, base, 0));
        invalid.code.insert(3, Ins::x(0));
        invalid.sites.call.push(CallSite { kwnames: None });
        pair("window", &valid, &invalid);
    }
    let valid = unit(&[Ins::abc(Op::UNPACK_EX, 7, 0, 0), Ins::x(0)]);
    let invalid = unit(&[Ins::abc(Op::UNPACK_EX, 8, 0, 0), Ins::x(0)]);
    pair("window", &valid, &invalid);
}

#[test]
fn const_rule() {
    let mut valid = unit(&[Ins::ad(Op::LOAD_CONST, 0, 0)]);
    valid.consts.push(Constant::None);
    let mut invalid = valid.clone();
    invalid.code[1] = Ins::ad(Op::LOAD_CONST, 0, 1);
    pair("const", &valid, &invalid);
    for private in [
        Constant::Function(FunctionSpec {
            inputs: FunctionInputs::empty(),
            base: 8,
            cells: 0,
            env: None,
        }),
        Constant::ClassPattern(ClassPattern {
            positional: 0,
            keywords: Box::new([]),
        }),
        Constant::KwNames(Box::new([])),
        Constant::DictShape(Box::new([])),
    ] {
        invalid.consts = vec![private];
        invalid.code[1] = Ins::ad(Op::LOAD_CONST, 0, 0);
        pair("const", &valid, &invalid);
    }
    let valid = function();
    for index in [0, 1] {
        let mut invalid = valid.clone();
        // Keep the child reference when changing MAKE_FUNCTION's Code operand.
        invalid.consts.push(Constant::None);
        invalid.code[1] = if index == 0 {
            Ins::abc(Op::MAKE_FUNCTION, 0, 2, 1)
        } else {
            Ins::abc(Op::MAKE_FUNCTION, 0, 0, 2)
        };
        pair("const", &valid, &invalid);
    }
    let mut valid = unit(&[Ins::abc(Op::MATCH_CLASS, 0, 0, 0), Ins::x(0)]);
    valid.consts.push(Constant::ClassPattern(ClassPattern {
        positional: 0,
        keywords: Box::new([]),
    }));
    let mut invalid = valid.clone();
    invalid.consts[0] = Constant::None;
    pair("const", &valid, &invalid);
    let mut valid = unit(&[Ins::abc(Op::BUILD_TEMPLATE, 0, 0, 0), Ins::x(1)]);
    valid.consts = vec![
        Constant::Str(PyString::new()),
        Constant::Template(Box::new([ConstIdx::new(0)])),
    ];
    let mut invalid = valid.clone();
    invalid.code[1] = Ins::abc(Op::BUILD_TEMPLATE, 0, 0, 1);
    pair("const", &valid, &invalid);
}

#[test]
fn static_object_requires_distinct_shape_matching_the_value_window() {
    let mut code = unit(&[Ins::abc(Op::BUILD_DICT_SHAPE, 0, 0, 2), Ins::x(2)]);
    let shape = |a, b| Constant::DictShape(Box::new([ConstIdx::new(a), ConstIdx::new(b)]));
    code.consts = vec![Constant::None, Constant::Bool(false), shape(0, 1)];
    accepted(&code);
    for bad in [Constant::None, Constant::DictShape(Box::new([]))] {
        code.consts[2] = bad;
        rejected(&code, "const");
    }
    for bad in [shape(0, 0), shape(0, 2)] {
        code.consts[2] = bad;
        rejected(&code, "consts-order");
    }
    code.consts[2] = shape(0, 1);
    code.consts[1] = Constant::KwNames(Box::new([]));
    rejected(&code, "consts-order");
}

#[test]
fn name_rule() {
    let mut valid = unit(&[Ins::abc(Op::LOAD_FROM_DICT_OR_GLOBALS, 0, 0, 0)]);
    valid.names.push("x".into());
    let mut invalid = valid.clone();
    invalid.names.clear();
    pair("name", &valid, &invalid);
    let mut valid = unit(&[Ins::abc(Op::IMPORT_NAME, 0, 0, 0), Ins::x(0)]);
    valid.names.push("m".into());
    let mut invalid = valid.clone();
    invalid.code[2] = Ins::x(u32::MAX);
    pair("name", &valid, &invalid);
}

#[test]
fn import_name_mode_is_plain_lazy_or_eager() {
    for c in [0, 1, 2, 1 << 2 | 1, 3 << 2 | 2] {
        let mut valid = unit(&[Ins::abc(Op::IMPORT_NAME, 0, 0, c), Ins::x(0)]);
        valid.names.push("m".into());
        let mut invalid = valid.clone();
        invalid.code[1] = Ins::abc(Op::IMPORT_NAME, 0, 0, c | 3);
        pair("flags", &valid, &invalid);
    }
}

#[test]
fn cell_rule() {
    let mut valid = unit(&[Ins::ad(Op::LOAD_CELL, 0, 0)]);
    valid.names.push("x".into());
    valid.cells.push(CellDesc {
        name: NameIdx::new(0),
        source: CellSource::Closure(0),
        constant: false,
    });
    let mut invalid = valid.clone();
    invalid.code[1] = Ins::ad(Op::LOAD_CELL, 0, 1);
    pair("cell", &valid, &invalid);
}

#[test]
fn site_rule_unique_ownership_and_bounds() {
    let mut valid = unit(&[Ins::abc(Op::LOAD_ATTR, 0, 0, 0)]);
    valid.names.push("x".into());
    valid.sites.attr.push(NameIdx::new(0));
    let mut invalid = valid.clone();
    invalid.code[1] = Ins::abc(Op::LOAD_ATTR, 0, 0, 1);
    pair("site", &valid, &invalid);
    let mut invalid = valid.clone();
    invalid.code.insert(2, invalid.code[1]);
    pair("site", &valid, &invalid);
    let mut unused = valid.clone();
    unused.sites.attr.push(NameIdx::new(0));
    accepted(&unused);
    let mut valid = unit(&[Ins::ad(Op::LOAD_BUILD_CLASS, 0, 0)]);
    valid.names.push("__build_class__".into());
    valid.sites.global.push(NameIdx::new(0));
    let mut invalid = valid.clone();
    invalid.names[0] = "wrong".into();
    pair("site", &valid, &invalid);
    let mut valid = unit(&[Ins::abc(Op::GET_ITEM, 0, 0, 0), Ins::x(0)]);
    valid.sites.item = 1;
    let mut unused = valid;
    unused.sites.item = u32::MAX;
    accepted(&unused);
}

#[test]
fn site_rule_allows_sites_left_unused_by_dead_code() {
    let mut code = unit(&[]);
    code.names.push("unused".into());
    code.sites.attr.push(NameIdx::new(0));
    code.sites.global.push(NameIdx::new(0));
    code.sites.call.push(CallSite { kwnames: None });
    code.sites.item = u32::MAX;
    accepted(&code);
}

#[test]
fn site_rule_keyword_and_iterator_kinds() {
    let mut valid = unit(&[Ins::abc(Op::CALL_KW, 0, 4, 1), Ins::x(0)]);
    valid.names.push("k".into());
    valid
        .consts
        .push(Constant::KwNames(Box::new([NameIdx::new(0)])));
    valid.sites.call.push(CallSite {
        kwnames: Some(ConstIdx::new(0)),
    });
    let mut invalid = valid.clone();
    invalid.sites.call[0].kwnames = None;
    pair("site", &valid, &invalid);
    let mut invalid = valid.clone();
    invalid.code[1] = Ins::abc(Op::CALL_KW, 0, 4, 0);
    pair("site", &valid, &invalid);
    let mut invalid = valid.clone();
    invalid.code[1] = Ins::abc(Op::CALL, 0, 4, 1);
    pair("site", &valid, &invalid);
    let mut method = valid.clone();
    method.code[1] = Ins::abc(Op::CALL_METHOD, 0, 4, 1);
    let mut invalid = method.clone();
    invalid.code[1] = Ins::abc(Op::CALL_METHOD, 0, 4, 0);
    pair("site", &method, &invalid);
    for (op, kind) in [
        (Op::GET_ITER, IterSite::For),
        (Op::GET_AITER, IterSite::AsyncFor),
        (Op::GET_ITER, IterSite::YieldFrom),
    ] {
        let mut valid = unit(&[Ins::ad(op, 0, 0), Ins::x(0)]);
        valid.sites.iter.push(kind);
        let mut invalid = valid.clone();
        invalid.code.splice(3..3, [Ins::ad(op, 0, 0), Ins::x(0)]);
        pair("site", &valid, &invalid);
        let mut invalid = valid.clone();
        invalid.sites.iter[0] = if kind == IterSite::AsyncFor {
            IterSite::For
        } else {
            IterSite::AsyncFor
        };
        pair("site", &valid, &invalid);
    }
    let mut valid = unit(&[Ins::abc(Op::ITER_NEXT, 0, 0, 0), Ins::x_jump(0)]);
    valid.sites.iter.push(IterSite::For);
    let mut invalid = valid.clone();
    invalid.sites.iter[0] = IterSite::YieldFrom;
    pair("site", &valid, &invalid);
}

#[test]
fn constant_value_comparison_checks_id_order_and_reserved_bits() {
    let mut valid = unit(&[Ins::abc(Op::CMP_K, 0, 1, 0), Ins::x(0x12)]);
    valid.consts.push(Constant::None);
    accepted(&valid);
    for bad in [10, 0x1a, 0x20, 0x80, 0x100] {
        let mut invalid = valid.clone();
        invalid.code[2] = Ins::x(bad);
        rejected(&invalid, "flags");
    }
}

#[test]
fn flags_rule_for_all_selectors() {
    for (op, good, bad) in [
        (Op::LOAD_BOOL, 1, 2),
        (Op::MAKE_CELL, 1, 2),
        (Op::RERAISE, 0, 1),
        (Op::ASSERT_FAIL, 1, 2),
        (Op::LOAD_COMMON_CONST, 4, 5),
    ] {
        let mut valid = unit(&[Ins::ad(op, 0, good)]);
        if op == Op::MAKE_CELL {
            named_slot(&mut valid, "x");
        }
        let mut invalid = valid.clone();
        invalid.code[1] = Ins::ad(op, 0, bad);
        pair("flags", &valid, &invalid);
    }
    let valid = resumable(&[Ins::abc(Op::YIELD, 1, 1, 0)]);
    let mut invalid = valid.clone();
    invalid.code[2] = Ins::abc(Op::YIELD, 1, 1, 2);
    pair("flags", &valid, &invalid);
    let mut invalid = valid.clone();
    invalid.code[1] = Ins::ad(Op::RESUME, 1, 1);
    pair("flags", &valid, &invalid);
    pair(
        "flags",
        &unit(&[Ins::abc(Op::RAISE, 0, 0, 3)]),
        &unit(&[Ins::abc(Op::RAISE, 0, 0, 2)]),
    );
    pair(
        "flags",
        &unit(&[Ins::abc(Op::BUILD_INTERPOLATION, 0, 1, 3)]),
        &unit(&[Ins::abc(Op::BUILD_INTERPOLATION, 0, 1, 4)]),
    );
    pair(
        "flags",
        &unit(&[Ins::abc(Op::FORMAT_VALUE, 0, 1, 1), Ins::x(7)]),
        &unit(&[Ins::abc(Op::FORMAT_VALUE, 0, 1, 1), Ins::x(8)]),
    );
    pair(
        "flags",
        &unit(&[Ins::abc(Op::BR_CMP_VV, 0, 0, 0x89), Ins::x_jump(0)]),
        &unit(&[Ins::abc(Op::BR_CMP_VV, 0, 0, 0x10), Ins::x_jump(0)]),
    );
    let valid = unit(&[Ins::abc(Op::BR_CMP_VV, 0, 0, 0), Ins::x_jump(0)]);
    let invalid = unit(&[
        Ins::wide_abc(Op::BR_CMP_VV, 0, 0, 256)[0],
        Ins::wide_abc(Op::BR_CMP_VV, 0, 0, 256)[1],
        Ins::x_jump(0),
    ]);
    pair("flags", &valid, &invalid);
}

#[test]
fn jump_rule_includes_wide_and_x_boundaries() {
    let valid = unit(&[Ins::aj(Op::JMP, 0, 0)]);
    for displacement in [-3, 1, i16::MAX] {
        pair("jump", &valid, &unit(&[Ins::aj(Op::JMP, 0, displacement)]));
    }
    let mut valid = unit(&[Ins::aj(Op::JMP, 0, -1)]);
    valid.loops.push(1);
    let mut invalid = valid.clone();
    invalid.loops.clear();
    pair("jump", &valid, &invalid);
    let valid = unit(&[Ins::abc(Op::BR_CMP_VV, 0, 0, 0), Ins::x_jump(0)]);
    let invalid = unit(&[Ins::abc(Op::BR_CMP_VV, 0, 0, 0), Ins::x_jump(-1)]);
    pair("jump", &valid, &invalid);
    let mut valid = unit(&[Ins::aj(Op::JMP, 0, 0)]);
    valid.code.splice(2..2, Ins::wide_ad(Op::LOAD_NONE, 0, 0));
    let mut invalid = valid.clone();
    invalid.code[1] = Ins::aj(Op::JMP, 0, 1);
    pair("jump", &valid, &invalid);
    let mut body = Vec::from(Ins::wide_aj(Op::JMP, 0, 0));
    let valid = unit(&body);
    body.copy_from_slice(&Ins::wide_aj(Op::JMP, 0, i32::MIN));
    pair("jump", &valid, &unit(&body));
}

#[test]
fn fallthrough_rule() {
    let valid = unit(&[Ins::ad(Op::NOP, 0, 0)]);
    let mut invalid = valid.clone();
    invalid.code.pop();
    pair("fallthrough", &valid, &invalid);
}

#[test]
fn exceptions_rule() {
    let mut valid = unit(&[Ins::ad(Op::NOP, 0, 0), Ins::ad(Op::NOP, 0, 0)]);
    valid.exceptions.push(ExceptionEntry {
        start: 1,
        end: 2,
        target: 3,
        exc_dst: 7,
    });
    for entry in [
        ExceptionEntry {
            start: 2,
            end: 2,
            target: 3,
            exc_dst: 7,
        },
        ExceptionEntry {
            start: 1,
            end: 5,
            target: 3,
            exc_dst: 7,
        },
        ExceptionEntry {
            start: 1,
            end: 2,
            target: 1,
            exc_dst: 7,
        },
        ExceptionEntry {
            start: 1,
            end: 2,
            target: 4,
            exc_dst: 7,
        },
        ExceptionEntry {
            start: 1,
            end: 2,
            target: 3,
            exc_dst: 8,
        },
    ] {
        let mut invalid = valid.clone();
        invalid.exceptions[0] = entry;
        pair("exceptions", &valid, &invalid);
    }
    let mut invalid = valid.clone();
    invalid.exceptions.push(invalid.exceptions[0]);
    pair("exceptions", &valid, &invalid);
    valid.exceptions[0] = ExceptionEntry {
        start: 1,
        end: 4,
        target: 0,
        exc_dst: 7,
    };
    accepted(&valid);
}

#[test]
fn positions_rule() {
    let valid = unit(&[]);
    for pcs in [vec![], vec![1], vec![0, 0], vec![0, 2]] {
        let mut invalid = valid.clone();
        invalid.positions = pcs
            .into_iter()
            .map(|pc| PositionEntry {
                pc,
                location: Location::default(),
            })
            .collect();
        pair("positions", &valid, &invalid);
    }
}

#[test]
fn loops_rule() {
    let mut valid = unit(&[Ins::aj(Op::JMP, 0, -1)]);
    valid.loops.push(1);
    for loops in [vec![1, 1], vec![1, 0], vec![0, 1], vec![1, u32::MAX]] {
        let mut invalid = valid.clone();
        invalid.loops = loops;
        pair("loops", &valid, &invalid);
    }
}

#[test]
fn consts_order_rule() {
    for make in [Constant::Tuple, Constant::FrozenSet, Constant::Template] {
        let mut valid = unit(&[]);
        valid.consts = vec![
            Constant::Str(PyString::new()),
            make(Box::new([ConstIdx::new(0)])),
        ];
        let mut invalid = valid.clone();
        invalid.consts[1] = make(Box::new([ConstIdx::new(1)]));
        pair("consts-order", &valid, &invalid);
    }
    let mut valid = unit(&[]);
    valid.consts = vec![
        Constant::Str(PyString::new()),
        Constant::Template(Box::new([ConstIdx::new(0)])),
    ];
    let mut invalid = valid.clone();
    invalid.consts[0] = Constant::None;
    pair("consts-order", &valid, &invalid);
    let valid = function();
    for index in [0, 1] {
        let mut invalid = valid.clone();
        invalid.consts.push(Constant::Code(index));
        pair("consts-order", &valid, &invalid);
    }
    let mut invalid = valid.clone();
    invalid.children.push(unit(&[]));
    pair("consts-order", &valid, &invalid);
    let mut invalid = valid.clone();
    invalid.consts[1] = Constant::Function(FunctionSpec {
        inputs: FunctionInputs::empty(),
        base: 8,
        cells: 1,
        env: None,
    });
    pair("consts-order", &valid, &invalid);
    let mut invalid = valid.clone();
    invalid.consts[1] = Constant::Function(FunctionSpec {
        inputs: FunctionInputs::empty(),
        base: 0,
        cells: 1,
        env: None,
    });
    pair("consts-order", &valid, &invalid);
    // A shared environment: a fixed slot below the window, one in-range target per entry,
    // and a child whose closure indices all lie inside the tuple.
    let shared = |slot, len, base, targets: &[u32]| {
        Constant::Function(FunctionSpec {
            inputs: FunctionInputs::empty(),
            base,
            cells: targets.len() as u32,
            env: Some(compiler::EnvSpec { slot, len, targets: targets.into() }),
        })
    };
    let mut valid = function();
    valid.flags |= CodeFlags::JS;
    named_slot(&mut valid, ".env");
    valid.framesize = valid.framesize.max(12);
    valid.live_tops = vec![];
    let child = &mut valid.children[0];
    child.flags |= CodeFlags::JS;
    child.names.push("x".into());
    child.cells = vec![
        CellDesc { name: NameIdx::new(0), source: CellSource::Closure(2), constant: false },
        CellDesc { name: NameIdx::new(0), source: CellSource::Value(0), constant: false },
    ];
    valid.consts[1] = shared(0, 3, 8, &[2, 0]);
    for spec in [
        shared(1, 3, 8, &[2, 0]),
        shared(0, 3, 8, &[3, 0]),
        shared(0, 2, 8, &[1, 0]),
        shared(0, 0, 8, &[]),
    ] {
        let mut invalid = valid.clone();
        invalid.consts[1] = spec;
        pair("consts-order", &valid, &invalid);
    }
    let mut invalid = valid.clone();
    invalid.children[0].cells[1].source = CellSource::Value(2);
    pair("children", &valid, &invalid);
    for descriptor in [
        Constant::KwNames(Box::new([NameIdx::new(0)])),
        Constant::ClassPattern(ClassPattern {
            positional: 0,
            keywords: Box::new([NameIdx::new(0)]),
        }),
    ] {
        let mut invalid = unit(&[]);
        invalid.consts.push(descriptor);
        pair("consts-order", &unit(&[]), &invalid);
    }
}

#[test]
fn frame_rule() {
    let mut valid = unit(&[]);
    let name = named_slot(&mut valid, "x");
    valid.argcount = 1;
    valid.cells.push(CellDesc {
        name,
        source: CellSource::Slot(0),
        constant: false,
    });
    for slot in [1, u32::MAX] {
        let mut invalid = valid.clone();
        invalid.cells[0].source = CellSource::Slot(slot);
        pair("frame", &valid, &invalid);
    }
    let mut invalid = valid.clone();
    invalid.nlocals = 2;
    pair("frame", &valid, &invalid);
    let mut invalid = valid.clone();
    invalid.argcount = u32::MAX;
    invalid.kwonly = u32::MAX;
    pair("frame", &valid, &invalid);
    let mut invalid = valid.clone();
    invalid.framesize = 0;
    pair("frame", &valid, &invalid);
    valid.cells.push(CellDesc {
        name,
        source: CellSource::Closure(0),
        constant: false,
    });
    let mut invalid = valid.clone();
    invalid.cells.swap(0, 1);
    pair("frame", &valid, &invalid);
    let mut invalid = valid.clone();
    invalid.cells[1].source = CellSource::Closure(1);
    pair("frame", &valid, &invalid);
}

#[test]
fn kind_rule() {
    let valid = resumable(&[Ins::abc(Op::YIELD, 1, 1, 0)]);
    let mut invalid = valid.clone();
    invalid.flags |= CodeFlags::COROUTINE;
    pair("kind", &valid, &invalid);
    let mut invalid = valid.clone();
    invalid.flags = CodeFlags::OPTIMIZED;
    pair("kind", &valid, &invalid);
    let mut invalid = valid.clone();
    invalid.code.remove(1);
    pair("kind", &valid, &invalid);
    let mut invalid = valid.clone();
    invalid.code.insert(2, Ins::ad(Op::RESUME, 1, 0));
    pair("kind", &valid, &invalid);
    let mut invalid = valid.clone();
    invalid.code.insert(1, Ins::ad(Op::NOP, 0, 0));
    pair("kind", &valid, &invalid);
    let mut valid = unit(&[Ins::ad(Op::LOAD_NAME, 0, 0)]);
    valid.flags = CodeFlags::empty();
    named_slot(&mut valid, ".locals");
    let mut invalid = valid.clone();
    invalid.flags = CodeFlags::OPTIMIZED;
    pair("kind", &valid, &invalid);
}

#[test]
fn delegate_rule() {
    let mut valid = resumable(&[
        Ins::abc(Op::SEND, 2, 1, 2),
        Ins::x_jump(2),
        Ins::abc(Op::YIELD, 2, 2, 1),
        Ins::aj(Op::JMP, 0, -4),
        Ins::ad(Op::MOVE, 1, 2),
    ]);
    valid.loops.push(2);
    for send in [Ins::abc(Op::SEND, 2, 0, 2), Ins::abc(Op::SEND, 2, 1, 1)] {
        let mut invalid = valid.clone();
        invalid.code[2] = send;
        pair("delegate", &valid, &invalid);
    }
    let mut invalid = valid.clone();
    invalid.code[4] = Ins::abc(Op::YIELD, 2, 2, 0);
    pair("delegate", &valid, &invalid);
    let valid = resumable(&[Ins::abc(Op::YIELD, 2, 2, 0)]);
    let mut invalid = valid.clone();
    invalid.code[2] = Ins::abc(Op::YIELD, 2, 2, 1);
    pair("delegate", &valid, &invalid);
}

#[test]
fn merge_rule() {
    let mut valid = unit(&[
        Ins::ad(Op::DICT_MERGE, 5, 0),
        Ins::abc(Op::CALL_EX, 0, 4, 4),
        Ins::x(0),
    ]);
    valid.sites.call.push(CallSite { kwnames: None });
    let mut invalid = valid.clone();
    invalid.code[1] = Ins::ad(Op::DICT_MERGE, 2, 0);
    pair("merge", &valid, &invalid);
    let mut invalid = valid.clone();
    invalid.code[1] = Ins::ad(Op::DICT_MERGE, 6, 0);
    pair("merge", &valid, &invalid);
    let mut invalid = valid.clone();
    invalid.code.swap(1, 2);
    // Keep CALL_EX's X word with the call when moving it before the merge.
    invalid.code[2] = Ins::x(0);
    invalid.code[3] = Ins::ad(Op::DICT_MERGE, 5, 0);
    pair("merge", &valid, &invalid);
}

#[test]
fn children_rule_preserves_child_context() {
    let mut valid = function();
    valid.children[0].qualname = "f.child".into();
    let mut invalid = valid.clone();
    invalid.children[0].code[0] = Ins::ad(Op::NOP, 0, 0);
    pair("children", &valid, &invalid);
    let error = rejected(&invalid, "children");
    assert_eq!(&*error.qualname, "f.child");
    assert_eq!(error.pc, Some(0));
    assert!(error.detail.contains("enter"));
}

#[test]
fn diagnostics_have_stable_display() {
    let error = rejected(&unit(&[Ins::ad(Op::MOVE, 8, 0)]), "reg");
    assert_eq!(
        error.to_string(),
        "f pc 1: reg: register r8 exceeds the frame"
    );
    let mut invalid = unit(&[]);
    invalid.nlocals = 1;
    assert!(
        rejected(&invalid, "frame")
            .to_string()
            .starts_with("f pc -: frame: ")
    );
}

#[test]
fn random_and_truncated_words_never_panic() {
    let mut seed = 0x971f_082b_65d3_a409_u64;
    let mut random = || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed as u32
    };
    for _ in 0..2_000 {
        let mut code = unit(&[]);
        code.code = (0..random() % 64)
            .map(|_| Ins::from_bits(random()))
            .collect();
        for length in 0..=code.code.len() {
            let mut truncated = code.clone();
            truncated.code.truncate(length);
            assert!(catch_unwind(AssertUnwindSafe(|| verify(&truncated))).is_ok());
        }
    }
    // Structured mutations reach table and operand checks past the decoder.
    for _ in 0..2_000 {
        let mut code = function();
        match random() % 10 {
            0 => {
                code.argcount = random();
                code.kwonly = random();
                code.posonly = random();
            }
            1 => code.framesize = random(),
            2 => code.sites.item = random(),
            3 => code.loops = vec![random()],
            4 => code.exceptions.push(ExceptionEntry {
                start: random(),
                end: random(),
                target: random(),
                exc_dst: random(),
            }),
            5 => code.positions.push(PositionEntry {
                pc: random(),
                location: Location::default(),
            }),
            6 => code
                .consts
                .push(Constant::Tuple(Box::new([ConstIdx::new(random())]))),
            7 => code.consts[0] = Constant::Code(random()),
            8 => {
                code.consts[1] = Constant::Function(FunctionSpec {
                    inputs: FunctionInputs::DEFAULTS,
                    base: random(),
                    cells: random(),
                    env: None,
                });
            }
            _ => code.docstring = Some(ConstIdx::new(random())),
        }
        assert!(catch_unwind(AssertUnwindSafe(|| verify(&code))).is_ok());
    }
}

#[test]
fn real_programs_verify_through_public_compile() {
    for source in [
        "pass\n",
        "x = 1\ny = x + 2\n",
        "def f(a, b): return a.x + b * 2\n",
        "def f(a, b): return a or b\n",
        "def f(a):\n while a:\n  a -= 1\n",
        "def f(a):\n for x in a:\n  if x: break\n else:\n  return None\n",
        "def outer(y):\n def inner(): return y\n return inner\n",
        "def g(x):\n yield x\n",
        "async def f(a): return await a\n",
        "def f():\n try:\n  g()\n except E as e:\n  h(e)\n finally:\n  z()\n",
        "def f(m):\n with m as v:\n  g(v)\n",
        "def f(x):\n match x:\n  case [1, *r]: return r\n  case _: return None\n",
        "class C:\n def m(self): return __class__\n",
        "def f(a): return [x * 2 for x in a if x]\n",
        "def f(x, y): return t'a{x}b{y}'\n",
    ] {
        let mut ast = parse(source, Mode::Module).expect("valid program parses");
        let symbols = build(&mut ast).expect("valid program has a symbol table");
        let code = compile(&ast, &symbols, "verify.py").expect("valid program compiles");
        assert_eq!(verify(&code), Ok(()), "{source}");
    }
}

/// `code` with its computed live-top table.
fn with_live_tops(mut code: CodeUnit) -> CodeUnit {
    code.live_tops = live_tops(&code).expect("hand-built code decodes");
    code
}

#[test]
fn live_rule() {
    // r1 is written at pc 1, kept across the NOP at pc 2 and read at pc 3.
    let valid = with_live_tops(unit(&[
        Ins::ad(Op::LOAD_NONE, 1, 0),
        Ins::ad(Op::NOP, 0, 0),
        Ins::ad(Op::MOVE, 2, 1),
    ]));
    assert_eq!(valid.live_tops, [0, 2, 2, 3, 0]);
    accepted(&valid);
    let mut no_table = valid.clone();
    no_table.live_tops.clear();
    accepted(&no_table);

    let mut short = valid.clone();
    short.live_tops.pop();
    pair("live", &valid, &short);
    let mut touched = valid.clone();
    touched.live_tops[3] = 2;
    pair("live", &valid, &touched);
    let mut dropped = valid.clone();
    dropped.live_tops[2] = 1;
    let error = rejected(&dropped, "live");
    assert_eq!(error.pc, Some(3), "the read finds a cleared slot");
    let mut beyond = valid;
    beyond.live_tops[2] = 9;
    rejected(&beyond, "live");
}

#[test]
fn live_rule_treats_a_callee_frame_as_overwriting_the_window() {
    let call = |read: u8| {
        let mut code = unit(&[
            Ins::ad(Op::LOAD_NONE, 2, 0),
            Ins::ad(Op::LOAD_NONE, 5, 0),
            Ins::abc(Op::CALL, 0, 4, 0),
            Ins::x(0),
            Ins::ad(Op::MOVE, 6, u16::from(read)),
        ]);
        code.sites.call.push(CallSite { kwnames: None });
        with_live_tops(code)
    };
    // The result survives the call; r5, above the callee's header, does not.
    pair("live", &call(0), &call(5));
}
