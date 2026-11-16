//! Exact structural checks independent of the lowering packages' register choices.

use abi::{BranchSense, CmpFlags, CmpOp, CommonConst, Ins, Op};
use compiler::{
    CallSite, CellDesc, CellSource, CodeFlags, CodeUnit, ConstIdx, Constant, ExceptionEntry,
    IterSite, Location, NameIdx, PositionEntry, compile, disassemble,
};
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
        },
        CellDesc {
            name: NameIdx::new(1),
            source: CellSource::Closure(0),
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
            "    K0 = kwnames('x')\n",
            "  sites: attr attr; global global; call C0 kw=K0, C1; item 1; iter T0 for, T1 async-for, T2 yield-from\n",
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
}
