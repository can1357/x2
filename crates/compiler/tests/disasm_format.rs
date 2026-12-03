//! Exact structural checks independent of the lowering packages' register choices.

use abi::{BranchSense, CmpFlags, CmpOp, CommonConst, Ins, Op};
use compiler::{
    CallSite, CellDesc, CellSource, CodeFlags, CodeUnit, ConstIdx, Constant, ExceptionEntry,
    IterSite, Location, NameIdx, PositionEntry, compile, disassemble,
};
use compiler::disasm::{parse as parse_listing, parse_instruction, parse_instruction_at};
use frontend::ast::Mode;
use frontend::{parse, symtable};

fn unit(name: &str) -> CodeUnit {
    let mut ast = parse::parse("pass\n", Mode::Module).expect("parse");
    let symbols = symtable::build(&mut ast).expect("symbols");
    let mut code = compile(&ast, &symbols, "format.py").expect("compile");
    code.name = name.into();
    code.qualname = name.into();
    code
}

#[test]
fn wide_pc_lines_slots_cells_sites_and_tables_have_the_contract_layout() {
    let mut code = unit("f");
    code.flags = CodeFlags::OPTIMIZED | CodeFlags::NEWLOCALS;
    code.first_line = 42;
    code.nlocals = 2;
    code.framesize = 301;
    code.names = vec!["x".into(), "y".into(), "attr".into(), "global".into()];
    code.slot_names = vec![NameIdx::new(0), NameIdx::new(1)];
    code.cells = vec![
        CellDesc {
            name: NameIdx::new(0),
            source: CellSource::Slot(0),
            constant: false,
        },
        CellDesc {
            name: NameIdx::new(1),
            source: CellSource::Closure(0),
            constant: false,
        },
    ];
    code.consts = vec![Constant::KwNames(Box::new([NameIdx::new(0)]))];
    code.sites.attr = vec![NameIdx::new(2)];
    code.sites.global = vec![NameIdx::new(3)];
    code.sites.call = vec![
        CallSite {
            kwnames: Some(ConstIdx::new(0)),
        },
        CallSite { kwnames: None },
    ];
    code.sites.item = 1;
    code.sites.iter = vec![IterSite::For, IterSite::AsyncFor, IterSite::YieldFrom];
    code.code = vec![Ins::ad(Op::ENTER, 0, 0)];
    code.code
        .extend(Ins::wide_aj(Op::LOAD_SMALLINT, 300, -32769));
    code.code.extend(Ins::wide_aj(Op::BR_TRUE, 300, -5));
    code.code.extend([
        Ins::abc(Op::GET_ITEM, 0, 1, 2),
        Ins::x(0),
        Ins::ad(Op::RETURN_NONE, 0, 0),
    ]);
    code.positions = vec![
        PositionEntry {
            pc: 0,
            location: Location {
                line: 42,
                end_line: 42,
                col: 0,
                end_col: 1,
            },
        },
        PositionEntry {
            pc: 3,
            location: Location::default(),
        },
    ];
    code.exceptions = vec![ExceptionEntry {
        start: 1,
        end: 3,
        target: 7,
        exc_dst: 300,
    }];
    code.loops = vec![0];
    assert_eq!(
        disassemble(&code),
        concat!(
            "code f name=f file=format.py line=42\n",
            "  flags=OPTIMIZED|NEWLOCALS argcount=0 posonly=0 kwonly=0 nlocals=2 framesize=301\n",
            "  slots: r0 x, r1 y\n",
            "  cells: U0 x slot r0, U1 y closure 0\n",
            "  consts:\n",
            "    K0 = kwnames('x') [refs N0]\n",
            "  sites: attr attr; global global; call C0 kw=K0, C1; item 1; iter T0 for, T1 async-for, T2 yield-from\n",
            "  names: 'x', 'y', 'attr', 'global'\n",
            "  positions: 0:42:42:0:1, 3:0:0:0:0\n",
            "  code:\n",
            "      0    42  ENTER\n",
            "      1    42  LOAD_SMALLINT r300, -32769 [wide]\n",
            "      3     -  BR_TRUE r300, -> 0 [wide]\n",
            "      5     -  GET_ITEM r0, r1, r2 +I0\n",
            "      7     -  RETURN_NONE\n",
            "  exceptions:\n",
            "    [1, 3) -> 7 exc r300\n",
            "  loops: 0\n",
        )
    );
    assert_eq!(parse_listing(&disassemble(&code)).unwrap(), code);
}

#[test]
fn field_sites_round_trip_after_an_empty_or_filled_iterator_list() {
    for iter in [vec![], vec![IterSite::For]] {
        let mut code = unit("f");
        code.names = vec!["a".into(), "b".into()];
        code.sites.attr = vec![NameIdx::new(0), NameIdx::new(1)];
        code.sites.fields = vec![1];
        code.sites.iter = iter;
        let listing = disassemble(&code);
        assert!(listing.contains("; field 1\n"), "{listing}");
        assert_eq!(parse_listing(&listing).unwrap(), code);
    }
}

#[test]
fn units_are_depth_first_with_exactly_one_blank_separator() {
    let mut root = unit("root");
    let mut first = unit("first");
    first.children.push(unit("grandchild"));
    root.children = vec![first, unit("last")];
    let output = disassemble(&root);
    let names: Vec<_> = output
        .lines()
        .filter_map(|line| line.strip_prefix("code "))
        .map(|line| line.split_whitespace().next().expect("qualname"))
        .collect();
    assert_eq!(names, ["root", "first", "grandchild", "last"]);
    assert_eq!(output.matches("\n\ncode ").count(), 3);
    assert!(!output.contains("\n\n\n"));
    assert!(output.ends_with('\n'));
    assert_eq!(parse_listing(&output).unwrap(), root);
}

#[test]
fn empty_tables_and_all_flag_operand_names() {
    let mut code = unit("flags");
    code.nlocals = 0;
    code.slot_names.clear();
    code.flags = CodeFlags::empty();
    code.code = vec![Ins::ad(Op::ENTER, 0, 0)];
    let mut expected = Vec::new();
    for (op, value, spelling) in [
        (Op::LOAD_BOOL, 0, "0"),
        (Op::LOAD_BOOL, 1, "1"),
        (Op::MAKE_CELL, 0, "0"),
        (Op::MAKE_CELL, 1, "KEEP"),
        (Op::RESUME, 0, "START"),
        (Op::RERAISE, 0, "0"),
        (Op::ASSERT_FAIL, 0, "0"),
        (Op::ASSERT_FAIL, 1, "NO_MESSAGE"),
    ] {
        code.code.push(Ins::ad(op, 0, value));
        expected.push(format!("{} r0, {spelling}", op.name()));
    }
    for common in [
        CommonConst::AssertionError,
        CommonConst::NotImplementedError,
        CommonConst::Tuple,
        CommonConst::All,
        CommonConst::Any,
    ] {
        code.code
            .push(Ins::ad(Op::LOAD_COMMON_CONST, 0, common as u16));
        expected.push(format!("LOAD_COMMON_CONST r0, {common:?}"));
    }
    for (op, value, spelling) in [
        (Op::YIELD, 0, "VALUE"),
        (Op::YIELD, 1, "DELEGATED"),
        (Op::RAISE, 0, "0"),
        (Op::RAISE, 1, "EXC"),
        (Op::RAISE, 3, "EXC|CAUSE"),
    ] {
        code.code.push(Ins::abc(op, 0, 0, value));
        expected.push(format!("{} r0, r0, {spelling}", op.name()));
    }
    for comparison in CmpOp::ALL {
        for sense in [BranchSense::IfTrue, BranchSense::IfFalse] {
            code.code.extend([
                Ins::abc(
                    Op::BR_CMP_VV,
                    0,
                    0,
                    CmpFlags::new(comparison, sense).to_u8(),
                ),
                Ins::x_jump(0),
            ]);
            expected.push(format!(
                "BR_CMP_VV r0, r0, {}|{sense:?}, ->",
                comparison.name()
            ));
        }
    }
    for (value, spelling) in [(0, "NONE"), (1, "STR"), (2, "REPR"), (3, "ASCII")] {
        code.code
            .push(Ins::abc(Op::BUILD_INTERPOLATION, 0, 0, value));
        expected.push(format!("BUILD_INTERPOLATION r0, r0, {spelling}"));
        for spec in [0, 4] {
            code.code.extend([
                Ins::abc(Op::FORMAT_VALUE, 0, 0, 0),
                Ins::x(u32::from(value + spec)),
            ]);
            expected.push(format!(
                "FORMAT_VALUE r0, r0, r0 +X {spelling}{}",
                if spec == 0 { "" } else { "|HAS_SPEC" }
            ));
        }
    }
    code.code.push(Ins::ad(Op::RETURN_NONE, 0, 0));
    let output = disassemble(&code);
    assert!(output.contains("  flags=0 "));
    for label in ["slots:", "cells:", "consts:", "exceptions:", "loops:"] {
        assert!(!output.contains(label), "empty {label}");
    }
    for instruction in expected {
        assert!(
            output.contains(&instruction),
            "missing {instruction}: {output}"
        );
    }
    assert_eq!(parse_listing(&output).unwrap(), code);
}

#[test]
fn listing_preserves_hidden_metadata_and_exact_constant_references() {
    use compiler::{ClassPattern, FunctionInputs, FunctionSpec, Int, Intrinsic, Sites};
    use frontend::ast::{PyStr, PyString};

    let mut code = unit(" q'name");
    code.filename = "demo line=3, unicode: \u{2028}\t".into();
    code.flags = CodeFlags::from_bits_retain(0x800);
    code.names = vec!["same".into(), "same".into(), "".into(), "q', ;@".into()];
    code.slot_names = vec![NameIdx::new(1)];
    code.sites = Sites {
        attr: vec![NameIdx::new(1), NameIdx::new(0)],
        global: vec![NameIdx::new(2), NameIdx::new(3)],
        ..Sites::default()
    };
    code.code = vec![
        Ins::ad(Op::ENTER, 0, 0),
        Ins::abc(Op::LOAD_ATTR, 0, 0, 1),
        Ins::abc(Op::LOAD_ATTR, 0, 0, 0),
        Ins::ad(Op::LOAD_GLOBAL, 0, 0),
        Ins::ad(Op::LOAD_GLOBAL, 0, 1),
        Ins::ad(Op::LOAD_NAME, 0, 1),
        Ins::ad(Op::RETURN_NONE, 0, 0),
    ];
    code.live_tops = vec![1; code.code.len()];
    code.children = vec![unit("duplicate"), unit("duplicate")];
    let mut surrogate = PyString::new();
    surrogate.push_code_point(0xd800);
    code.consts = vec![
        Constant::str(PyStr::new("'quotes', \\n")),
        Constant::str(PyStr::new("'quotes', \\n")),
        Constant::Str(surrogate),
        Constant::Bytes(Box::new([b'\\', b'"', b'\'', 0xff])),
        Constant::Int(Int::Small(i64::MIN)),
        Constant::BigInt(Int::from_limbs(&[1, 2, 3]).negated()),
        Constant::Float(0xfff8_0000_0000_0101),
        Constant::complex(-0.0, -f64::INFINITY),
        Constant::complex(f64::NAN, f64::NAN),
        Constant::Float(f64::NAN.to_bits()),
        Constant::None,
        Constant::Ellipsis,
        Constant::Undefined,
        Constant::Bool(true),
        Constant::Tuple(Box::new([ConstIdx::new(1), ConstIdx::new(2)])),
        Constant::FrozenSet(Box::new([ConstIdx::new(1), ConstIdx::new(4)])),
        Constant::Slice { start: ConstIdx::new(4), stop: ConstIdx::new(10), step: ConstIdx::new(10) },
        Constant::DictShape(Box::new([ConstIdx::new(1)])),
        Constant::Template(Box::new([ConstIdx::new(1), ConstIdx::new(2)])),
        Constant::KwNames(Box::new([NameIdx::new(1)])),
        Constant::ClassPattern(ClassPattern { positional: 2, keywords: Box::new([NameIdx::new(1)]) }),
        Constant::Code(1),
        Constant::Code(0),
        Constant::Function(FunctionSpec { inputs: FunctionInputs::from_bits_retain(16), base: 0, cells: 0, env: None }),
        Constant::Function(FunctionSpec {
            inputs: FunctionInputs::empty(),
            base: 3,
            cells: 2,
            env: Some(compiler::EnvSpec { slot: 0, len: 9, targets: Box::new([8, 0]) }),
        }),
        Constant::Function(FunctionSpec {
            inputs: FunctionInputs::empty(),
            base: 3,
            cells: 0,
            env: Some(compiler::EnvSpec { slot: 0, len: 1, targets: Box::new([]) }),
        }),
        Constant::Intrinsic(Intrinsic::JsReferenceApply),
        Constant::Filename,
    ];
    code.docstring = Some(ConstIdx::new(1));
    let listing = disassemble(&code);
    assert!(listing.contains("LOAD_ATTR r0, r0, @same@1"));
    assert!(listing.contains("LOAD_ATTR r0, r0, @same@0"));
    assert!(listing.contains("LOAD_NAME r0, N'same'@1"));
    assert_eq!(parse_listing(&listing).unwrap(), code);
    assert!(parse_instruction(&code, "LOAD_ATTR r0, r0, @same").is_err());
}

#[test]
fn instruction_parser_encodes_width_and_absolute_jump_from_the_instruction_end() {
    let mut code = unit("instructions");
    code.consts.resize(65_537, Constant::None);
    assert_eq!(
        parse_instruction(&code, "MAKE_FUNCTION r1, K65536, K0 [wide32]").unwrap(),
        Ins::wide32_abc(Op::MAKE_FUNCTION, 1, 65_536, 0),
    );
    assert_eq!(
        parse_instruction_at(&code, 20, "BR_TRUE r300, -> 10 [wide]").unwrap(),
        Ins::wide_aj(Op::BR_TRUE, 300, -12),
    );
    assert_eq!(
        parse_instruction_at(&code, 20, "JS_BR_CMP_K r1, K0, LT|IfTrue|KLeft, -> 25").unwrap(),
        [Ins::abc(Op::JS_BR_CMP, 1, 0, 0b11_1001), Ins::x_jump(3)],
    );
    assert!(parse_instruction(&code, "LOAD_ATTR_SLOT r0, r1, @x").is_err());
}

#[test]
fn listing_errors_report_the_original_line() {
    let listing = disassemble(&unit("invalid"));
    let expected = listing.lines().position(|line| line.contains("  ENTER")).unwrap() + 1;
    let error = parse_listing(&listing.replacen("  ENTER\n", "  NO_SUCH_OP\n", 1)).unwrap_err();
    assert_eq!(error.line, expected);
    assert!(error.to_string().starts_with(&format!("line {expected}: ")));
}
