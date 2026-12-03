//! Code-object materialisation from hand-built code units: every constant kind, the cache
//! arrays and the K-block header, and the table lookups.

mod support;

use abi::{Ins, Op, Value};
use compiler::{
    CallSite, CellDesc, CellSource, ClassPattern, CodeUnit, ConstIdx, Constant, ExceptionEntry,
    FunctionInputs, FunctionSpec, Int, Intrinsic, IterSite, Location, NameIdx, PositionEntry,
};
use frontend::ast::{PyStr, PyString};
use objects::string;
use objects::tuple::{self, Tuple};
use objects::{BuiltinType, Gc, bytes, intern};
use support::{config, describe_pending, function_unit, repr_of, start_vm as start, text};
use vm::Driver;
use vm::code::{self, Code};

const fn index(i: u32) -> ConstIdx {
    ConstIdx::new(i)
}

/// A unit holding one constant of every kind (and a nested unit), with sites and tables.
fn rich_unit() -> CodeUnit {
    let mut surrogate = PyString::new();
    surrogate.push_str("a");
    surrogate.push_code_point(0xd800);
    let mut child = function_unit(
        "child",
        &[],
        vec![Ins::ad(Op::ENTER, 0, 0), Ins::ad(Op::RETURN_NONE, 0, 0)],
    );
    child.qualname = "outer.<locals>.child".into();
    let mut unit = function_unit("outer", &["x", "g", "kw1", "kw2", "pat"], Vec::new());
    unit.argcount = 0;
    unit.nlocals = 0;
    unit.slot_names = Vec::new();
    unit.code = (0..12).map(|_| Ins::ad(Op::NOP, 0, 0)).collect();
    unit.code[0] = Ins::ad(Op::ENTER, 0, 0);
    unit.consts = vec![
        Constant::None,                     // 0
        Constant::Ellipsis,                 // 1
        Constant::Bool(true),               // 2
        Constant::Int(Int::Small(-3)),      // 3
        Constant::Int(Int::Small(1 << 50)), // 4
        Constant::Int(Int::Big {
            negative: true,
            magnitude: [0, 0, 1].into(),
        }), // 5
        Constant::float(-0.0),              // 6
        Constant::complex(1.5, -2.0),       // 7
        Constant::str(PyStr::new("abc")),   // 8
        Constant::str(PyStr::new("hello world")), // 9
        Constant::Str(surrogate),           // 10
        Constant::Bytes(b"ab\0".as_slice().into()), // 11
        Constant::Tuple([index(3), index(8)].into()), // 12
        Constant::FrozenSet([index(3), index(4)].into()), // 13
        Constant::Code(0),                  // 14
        Constant::Function(FunctionSpec {
            inputs: FunctionInputs::DEFAULTS | FunctionInputs::ANNOTATE,
            base: 300,
            cells: 7,
            env: None,
        }), // 15
        Constant::KwNames([NameIdx::new(2), NameIdx::new(3)].into()), // 16
        Constant::ClassPattern(ClassPattern {
            positional: 2,
            keywords: [NameIdx::new(4)].into(),
        }), // 17
        Constant::Template([index(8), index(9)].into()), // 18
        Constant::Intrinsic(Intrinsic::StopAsyncIteration), // 19
    ];
    unit.children = vec![child];
    unit.docstring = Some(index(9));
    unit.sites.attr = vec![NameIdx::new(0)];
    unit.sites.global = vec![NameIdx::new(1), NameIdx::new(0)];
    unit.sites.call = vec![
        CallSite {
            kwnames: Some(index(16)),
        },
        CallSite { kwnames: None },
    ];
    unit.sites.item = 2;
    unit.sites.iter = vec![IterSite::For, IterSite::YieldFrom];
    unit.cells = vec![CellDesc {
        name: NameIdx::new(0),
        source: CellSource::Closure(0),
        constant: false,
    }];
    unit.exceptions = vec![
        ExceptionEntry {
            start: 2,
            end: 4,
            target: 10,
            exc_dst: 0,
        },
        ExceptionEntry {
            start: 4,
            end: 6,
            target: 11,
            exc_dst: 1,
        },
        ExceptionEntry {
            start: 8,
            end: 9,
            target: 10,
            exc_dst: 2,
        },
    ];
    unit.positions = vec![
        PositionEntry {
            pc: 0,
            location: Location::line(1),
        },
        PositionEntry {
            pc: 3,
            location: Location {
                line: 2,
                end_line: 3,
                col: 4,
                end_col: 9,
            },
        },
        PositionEntry {
            pc: 7,
            location: Location::NONE,
        },
    ];
    unit.loops = vec![5];
    unit
}

#[test]
fn every_constant_kind_materialises() {
    for stress in [false, true] {
        let mut vm = start(config(Driver::Match, false, stress));
        let code = vm
            .load_code(&rich_unit())
            .unwrap_or_else(|_| panic!("{}", describe_pending(&mut vm)));
        let k = code.consts().to_vec();
        assert_eq!(k.len(), 20);
        assert_eq!(
            (k[0], k[1], k[2], k[3]),
            (Value::NONE, Value::ELLIPSIS, Value::TRUE, support::int(-3))
        );
        assert!(k[4].is_bigint());
        assert_eq!(repr_of(&mut vm, k[4]), "1125899906842624");
        assert_eq!(repr_of(&mut vm, k[5]), "-18446744073709551616");
        assert_eq!(k[6].to_bits(), (-0.0f64).to_bits());
        assert_eq!(repr_of(&mut vm, k[7]), "(1.5-2j)");
        let abc = intern::intern_static(&mut vm.rt, "abc").expect("intern");
        assert_eq!(k[8], abc, "identifier-like strings are interned");
        assert_eq!(text(k[9]), "hello world");
        let other = intern::intern_static(&mut vm.rt, "hello world").expect("intern");
        assert_ne!(k[9], other, "other strings are not interned");
        assert_eq!(repr_of(&mut vm, k[10]), "'a\\ud800'");
        assert_eq!(bytes::len(k[11]), Some(3));
        let pair = Gc::<Tuple>::exact(k[12]).expect("tuple");
        assert_eq!(
            (tuple::len(pair), tuple::item(pair, 0), tuple::item(pair, 1)),
            (2, k[3], k[8])
        );
        assert!(vm.rt.is_exact(k[13], BuiltinType::FrozenSet));
        let child = Gc::<Code>::downcast(k[14]).expect("nested code");
        assert_eq!(text(child.qualname()), "outer.<locals>.child");
        let spec = code::function_spec(k[15]);
        assert_eq!(
            (spec.inputs, spec.base, spec.cells),
            (FunctionInputs::DEFAULTS | FunctionInputs::ANNOTATE, 300, 7)
        );
        let names = Gc::<Tuple>::exact(k[16]).expect("keyword names");
        let kw1 = intern::intern_static(&mut vm.rt, "kw1").expect("intern");
        assert_eq!((tuple::len(names), tuple::item(names, 0)), (2, kw1));
        let (positional, keywords) = code::class_pattern(k[17]);
        assert_eq!(positional, 2);
        assert_eq!(
            text(tuple::item(Gc::<Tuple>::exact(keywords).expect("tuple"), 0)),
            "pat"
        );
        assert_eq!(
            tuple::len(Gc::<Tuple>::exact(k[18]).expect("template strings")),
            2
        );
        assert_eq!(
            k[19],
            vm.rt.ty(BuiltinType::StopAsyncIteration).value(&vm.rt)
        );
        assert_eq!(code.docstring(), k[9]);
        vm.rt.heap().verify().expect("heap verifies");
    }
}

#[test]
fn cache_arrays_and_kblock_header() {
    let mut vm = start(config(Driver::Threaded, false, false));
    let unit = rich_unit();
    let code = vm.load_code(&unit).expect("load");
    let x = intern::intern_static(&mut vm.rt, "x").expect("intern");
    let g = intern::intern_static(&mut vm.rt, "g").expect("intern");
    // Before the first execution: descriptors only, no cache arrays, a lazy entry.
    assert!(!code.is_materialised());
    assert!(code.attr_sites().is_empty() && code.call_sites().is_empty());
    assert_eq!(code.attr_site_count(), 1);
    assert_eq!(code.attr_name(0), x);
    assert_eq!((code.global_name(0), code.global_name(1)), (g, x));
    assert_eq!(code.call_kwnames(0), code.consts()[16]);
    assert_eq!(code.call_kwnames(1), Value::NONE);
    assert_eq!(code.item_site_count(), 2);
    assert_eq!(
        (code.iter_site_kind(0), code.iter_site_kind(1)),
        (IterSite::For, IterSite::YieldFrom)
    );
    assert_eq!(code.execution_op(0), Some(Op::ENTER));
    // SAFETY: word 0 of the execution copy exists.
    assert_eq!(unsafe { code.at(0).read() }.op_byte(), code::LAZY_ENTRY);
    // SAFETY: `kbase` is the code's own K block.
    let header = unsafe { code::kblock_header(code.kbase()) };
    assert!(header.attr.is_null() && header.iter.is_null());
    // The canonical words of code that never ran: the execution copy's with `ENTER` at the
    // entry, in a cache block holding only them, which `materialise` completes in place.
    assert_eq!(code.instruction_bytes(), 4 * unit.code.len());
    assert_eq!(code.canon(), unit.code.as_slice());
    let canon = code.canon().as_ptr();
    assert_eq!(code.instruction_bytes(), 8 * unit.code.len());
    assert!(!code.is_materialised() && code.attr_sites().is_empty());
    code::materialise(&mut vm, code).expect("materialise");
    assert!(code.is_materialised());
    assert_eq!(
        code.canon().as_ptr(),
        canon,
        "the canonical words stay in place"
    );
    // SAFETY: as above.
    assert_eq!(unsafe { code.at(0).read() }, unit.code[0], "ENTER restored");
    assert_eq!(
        code.attr_sites()
            .iter()
            .map(|site| site.name)
            .collect::<Vec<_>>(),
        [x]
    );
    assert_eq!(
        code.global_sites()
            .iter()
            .map(|site| site.name)
            .collect::<Vec<_>>(),
        [g, x]
    );
    assert_eq!(code.call_sites()[0].kwnames, code.consts()[16]);
    assert_eq!(code.call_sites()[1].kwnames, Value::NONE);
    assert_eq!(code.item_sites().len(), 2);
    assert_eq!(
        code.iter_sites()
            .iter()
            .map(|site| site.site)
            .collect::<Vec<_>>(),
        [IterSite::For, IterSite::YieldFrom]
    );
    // SAFETY: `kbase` is the code's own K block.
    let header = unsafe { code::kblock_header(code.kbase()) };
    assert_eq!(header.code, code.value(&vm.rt));
    assert_eq!(header.attr.cast_const(), code.attr_sites().as_ptr());
    assert_eq!(header.global.cast_const(), code.global_sites().as_ptr());
    assert_eq!(header.call.cast_const(), code.call_sites().as_ptr());
    assert_eq!(header.item.cast_const(), code.item_sites().as_ptr());
    assert_eq!(header.iter.cast_const(), code.iter_sites().as_ptr());
    assert_eq!(code.canon(), unit.code.as_slice());
    assert_eq!(code.words().cast_const(), code.at(0));
    assert_ne!(
        code.words().cast_const(),
        code.canon().as_ptr(),
        "the execution copy is separate"
    );
    assert_eq!(
        // SAFETY: the entry counter and one loop slot (one loop header).
        unsafe { (code.entry_counter().read(), code.hot().read()) },
        (vm::hot::DEFAULT_HOT_FUNC, vm::hot::DEFAULT_HOT_LOOP)
    );
    assert_eq!(header.hot_entry, vm::hot::DEFAULT_HOT_FUNC);
    assert_eq!(header.hot.cast_const(), code.hot().cast_const());
    assert_eq!(header.hot_mask, 0);
    assert_eq!(code.loop_counter(5), code.hot());
    assert_eq!(code.loops(), [5]);
    assert_eq!(code.cells().len(), 1);
    assert_eq!(text(code.name()), "outer");
    assert_eq!(text(code.filename()), "<test>");
    vm.rt.heap().verify().expect("heap verifies");
}

#[test]
fn exception_and_position_table_lookups() {
    let mut vm = start(config(Driver::Match, false, false));
    let code = vm.load_code(&rich_unit()).expect("load");
    let target = |pc| code.handler_at(pc).map(|entry| entry.target);
    assert_eq!(target(0), None);
    assert_eq!(target(1), None);
    assert_eq!(target(2), Some(10), "start is inclusive");
    assert_eq!(target(3), Some(10));
    assert_eq!(target(4), Some(11), "end is exclusive; adjacent regions");
    assert_eq!(target(5), Some(11));
    assert_eq!(target(6), None);
    assert_eq!(target(7), None);
    assert_eq!(target(8), Some(10));
    assert_eq!(target(9), None);
    assert_eq!(target(u32::MAX), None);
    assert_eq!(code.location(0).line, 1);
    assert_eq!(code.location(2).line, 1);
    assert_eq!(
        code.location(3),
        Location {
            line: 2,
            end_line: 3,
            col: 4,
            end_col: 9
        }
    );
    assert_eq!(code.location(6).line, 2);
    assert_eq!(code.location(7), Location::NONE);
    assert_eq!(code.location(1000), Location::NONE);

    let empty = vm
        .load_code(&function_unit("empty", &[], vec![Ins::ad(Op::ENTER, 0, 0)]))
        .expect("load");
    assert_eq!(empty.handler_at(0), None);
    assert_eq!(empty.docstring(), Value::NONE);
    // SAFETY: `at(1)` points one past the sole instruction in this code.
    assert_eq!(unsafe { empty.pc_of(empty.at(1)) }, 1);
}

#[test]
fn missing_intrinsics_fail_to_load() {
    let mut vm = start(config(Driver::Match, false, false));
    let mut unit = function_unit("f", &[], vec![Ins::ad(Op::ENTER, 0, 0)]);
    unit.consts = vec![Constant::Intrinsic(Intrinsic::PrintExpr)];
    assert!(vm.load_code(&unit).is_err());
    assert_eq!(
        describe_pending(&mut vm),
        "SystemError: x2: intrinsic PrintExpr is not installed"
    );
}

/// `_imp._fix_co_filename`, CPython's rule: the code and every nested code constant that
/// carried the original filename get the new one; a nested code with another filename (and
/// its own children) is left alone.
#[test]
fn fix_filename_renames_matching_code_recursively() {
    let mut vm = start(config(Driver::Match, false, true));
    let body = || vec![Ins::ad(Op::ENTER, 0, 0), Ins::ad(Op::RETURN_NONE, 0, 0)];
    let mut grandchild = function_unit("inner", &[], body());
    grandchild.filename = "old.py".into();
    let mut same = function_unit("same", &[], body());
    same.filename = "old.py".into();
    same.consts = vec![Constant::Code(0)];
    same.children = vec![grandchild.clone()];
    let mut other = function_unit("other", &[], body());
    other.filename = "elsewhere.py".into();
    other.consts = vec![Constant::Code(0)];
    other.children = vec![grandchild];
    let mut unit = function_unit("<module>", &[], body());
    unit.filename = "old.py".into();
    unit.consts = vec![Constant::Code(0), Constant::Code(1)];
    unit.children = vec![same, other];
    let code = vm
        .load_code(&unit)
        .unwrap_or_else(|_| panic!("load failed: {}", describe_pending(&mut vm)));
    let new_name = string::from_str(&mut vm.rt, "new.py").expect("str");
    code::fix_filename(&mut vm.rt, code, new_name).expect("renames");
    let child = |code: Gc<Code>, index: usize| {
        Gc::<Code>::downcast(code.consts()[index]).expect("a code constant")
    };
    assert_eq!(text(code.filename()), "new.py");
    assert_eq!(text(child(code, 0).filename()), "new.py");
    assert_eq!(text(child(child(code, 0), 0).filename()), "new.py");
    let other = child(code, 1);
    assert_eq!(text(other.filename()), "elsewhere.py");
    assert!(
        !other.is_prepared(),
        "the other filename's subtree was skipped"
    );
    code::prepare(&mut vm, other).expect("load other constants");
    assert_eq!(text(child(other, 0).filename()), "old.py");
    assert!(code::fix_filename(&mut vm.rt, code, Value::NONE).is_err());
    assert_eq!(
        describe_pending(&mut vm),
        "TypeError: _fix_co_filename() argument 2 must be str, not None"
    );
}

/// A stand-in code object (`types.CodeType` with empty bytecode, Cython's traceback carrier):
/// the requested signature and names, every position on the first line, and its fields as
/// given (CPython 3.15.2: `co_varnames ('a', 'b', 'k', 'loc')`, `co_firstlineno 42`).
#[test]
fn stand_in_code_carries_metadata_and_lines() {
    let mut vm = start(config(Driver::Match, false, true));
    let rt = &mut vm.rt;
    let filename = string::from_str(rt, "x.pyx").expect("filename");
    let name = string::from_str(rt, "fn").expect("name");
    let qualname = string::from_str(rt, "Mod.fn").expect("qualname");
    let fields = tuple::from_slice(rt, &[name, qualname, filename]).expect("fields");
    let spec = code::StandIn {
        argcount: 2,
        posonly: 1,
        kwonly: 1,
        flags: 0x3 | 0x8,
        first_line: 42,
        filename,
        name,
        qualname,
        fields,
    };
    let code = code::new_stand_in(&mut vm, &spec).expect("stand-in");
    assert_eq!(text(code.name()), "fn");
    assert_eq!(text(code.qualname()), "Mod.fn");
    assert_eq!(text(code.filename()), "x.pyx");
    assert_eq!(code.first_line(), 42);
    assert_eq!(code.argcount(), 2);
    assert_eq!(code.posonly(), 1);
    assert_eq!(code.kwonly(), 1);
    assert_eq!(code.flags() & 0x8, 0x8);
    assert!((0..code.canon().len()).all(|pc| code.location(pc as u32).line == 42));
    assert_eq!(code.stand_in().map(|t| t.value(&vm.rt)), Some(fields));
}

/// `code.replace(co_firstlineno=N)` moves every position by the change, as CPython's
/// relative line table does (CPython 3.15.2: lines `[2, 3, 4]` → `[100, 101, 102]` for
/// `co_firstlineno` 2 → 100).
#[test]
fn replacing_the_first_line_moves_positions() {
    let mut vm = start(config(Driver::Match, false, true));
    let mut unit = function_unit(
        "f",
        &[],
        vec![Ins::ad(Op::ENTER, 0, 0), Ins::ad(Op::RETURN_NONE, 0, 0)],
    );
    unit.first_line = 2;
    unit.positions = vec![
        PositionEntry {
            pc: 0,
            location: Location::line(2),
        },
        PositionEntry {
            pc: 1,
            location: Location::line(4),
        },
    ];
    let code = vm.load_code(&unit).expect("load");
    let changes = code::CodeReplace {
        first_line: Some(100),
        ..code::CodeReplace::default()
    };
    let moved = code::replace(&mut vm, code, &changes).expect("replace");
    assert_eq!(moved.first_line(), 100);
    assert_eq!(moved.location(0).line, 100);
    assert_eq!(moved.location(1).line, 102);
    assert_eq!(code.location(1).line, 4);
}

/// Position runs are stored in eight bytes when every run fits (lines within 65,535 of
/// `co_firstlineno`, spans of at most 255 lines, columns below 256) and as full entries
/// otherwise; both forms give back exactly the runs the unit had.
#[test]
fn position_runs_round_trip_in_both_forms() {
    let mut vm = start(config(Driver::Match, false, true));
    let words = vec![
        Ins::ad(Op::ENTER, 0, 0),
        Ins::ad(Op::RETURN_NONE, 0, 0),
        Ins::ad(Op::RETURN_NONE, 0, 0),
    ];
    let runs = |col: u32| {
        vec![
            PositionEntry {
                pc: 0,
                location: Location::line(7),
            },
            PositionEntry {
                pc: 1,
                location: Location::NONE,
            },
            PositionEntry {
                pc: 2,
                location: Location {
                    line: 8,
                    end_line: 263,
                    col,
                    end_col: 255,
                },
            },
        ]
    };
    for (col, bytes) in [(255, 3 * 8), (256, 3 * 20)] {
        let mut unit = function_unit("f", &[], words.clone());
        unit.first_line = 7;
        unit.positions = runs(col);
        let code = vm.load_code(&unit).expect("load");
        assert_eq!(code.position_bytes(), bytes, "column {col}");
        assert_eq!(&*code.positions(), runs(col).as_slice(), "column {col}");
        assert_eq!(code.location(0), Location::line(7));
        assert_eq!(code.location(1), Location::NONE);
        assert_eq!(code.location(2).col, col);
        assert_eq!(code.location(2).end_line, 263);
        assert_eq!(code.location(100), runs(col)[2].location);
    }
}

#[test]
fn relative_position_at_the_last_u32_line_round_trips_through_the_blob() {
    let mut unit = function_unit(
        "f",
        &[],
        vec![Ins::ad(Op::ENTER, 0, 0), Ins::ad(Op::RETURN_NONE, 0, 0)],
    );
    unit.first_line = u32::MAX;
    unit.positions = vec![PositionEntry {
        pc: 0,
        location: Location::line(u32::MAX),
    }];
    let blob = compiler::cache::Blob::new(compiler::cache::encode(&unit)).expect("encode");
    assert_eq!(blob.root().positions().collect::<Vec<_>>(), unit.positions);
}
