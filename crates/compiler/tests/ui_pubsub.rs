//! Tests for opt-in Svelte-style UI pub/sub bytecode emission (`Options::ui_pubsub`),
//! including the JIT-friendly `__sui_mask__` bitmask precheck.

use abi::Op;
use compiler::ui_pubsub::{
    PUB_HELPER_NAME, PUB_MASK_NAME, PUB_OBJ_BIT, PUB_VAR_BITS, pub_var_mask,
};
use compiler::{
    CodeUnit, Constant, Int, Options, compile_with_options, decode, disassemble, verify,
};
use frontend::ast::Mode;
use frontend::{parse, symtable};

fn compile_unit(source: &str, ui_pubsub: bool) -> CodeUnit {
    let mut ast = parse::parse(source, Mode::Module).expect("valid python");
    let symbols = symtable::build(&mut ast).expect("valid symtable");
    let options = Options {
        ui_pubsub,
        ..Options::default()
    };
    let unit = compile_with_options(&ast, &symbols, "component.sui", options).expect("compiles");
    verify(&unit).expect("bytecode verifies");
    unit
}

fn child<'a>(unit: &'a CodeUnit, name: &str) -> &'a CodeUnit {
    unit.children
        .iter()
        .find(|c| &*c.name == name)
        .unwrap_or_else(|| panic!("child function `{name}` not found"))
}

fn has_global_ref(unit: &CodeUnit, name: &str) -> bool {
    unit.names.iter().any(|n| &**n == name)
        || unit.children.iter().any(|c| has_global_ref(c, name))
}

fn is_global_load(unit: &CodeUnit, ins: &compiler::Instruction, name: &str) -> bool {
    ins.op == Op::LOAD_GLOBAL && unit.name(unit.sites.global[ins.value(1) as usize]) == name
}

fn count_pub_loads(unit: &CodeUnit) -> usize {
    decode(&unit.code)
        .expect("decodes")
        .into_iter()
        .filter(|ins| is_global_load(unit, ins, PUB_HELPER_NAME))
        .count()
}

fn count_mask_loads(unit: &CodeUnit) -> usize {
    decode(&unit.code)
        .expect("decodes")
        .into_iter()
        .filter(|ins| is_global_load(unit, ins, PUB_MASK_NAME))
        .count()
}

fn str_consts(unit: &CodeUnit) -> Vec<String> {
    unit.consts
        .iter()
        .filter_map(|c| match c {
            Constant::Str(s) => s.as_py_str().as_str().map(str::to_owned),
            _ => None,
        })
        .collect()
}

fn small_int_consts(unit: &CodeUnit) -> Vec<i64> {
    unit.consts
        .iter()
        .filter_map(|c| match c {
            Constant::Int(Int::Small(v)) => Some(*v),
            _ => None,
        })
        .collect()
}

fn line_at_pc(unit: &CodeUnit, pc: u32) -> Option<u32> {
    unit.positions
        .iter()
        .rev()
        .find(|p| p.pc <= pc)
        .map(|p| p.location.line)
}

#[test]
fn pub_var_mask_is_deterministic_single_bit_and_fits_small_int() {
    assert_eq!(pub_var_mask("count"), pub_var_mask("count"));
    assert_eq!(PUB_OBJ_BIT, 1i64 << PUB_VAR_BITS);
    assert!(abi::Value::int(PUB_OBJ_BIT).is_some());

    let mut union = PUB_OBJ_BIT;
    for name in ["count", "items", "cursor", "state", "filter", "a", "x", "y"] {
        let bit = pub_var_mask(name);
        assert_eq!(bit.count_ones(), 1, "mask for `{name}` must be a single bit");
        assert!(bit > 0 && bit < PUB_OBJ_BIT);
        assert!(abi::Value::int(bit | PUB_OBJ_BIT).is_some());
        union |= bit;
    }
    assert!(abi::Value::int(union).is_some());
}

#[test]
fn disabled_by_default_emits_zero_pub_or_mask_references() {
    let src = "\
x = 1
x += 1
x.y = 2
x[0] = 3
a.b[0].c = 4
del x[0]
items.append(1)

def bump():
    global count
    count += 1

def touch(obj):
    obj.v = 1
";
    let unit = compile_unit(src, false);
    assert!(
        !has_global_ref(&unit, PUB_HELPER_NAME),
        "ui_pubsub=false must emit zero __sui_pub__ references"
    );
    assert!(
        !has_global_ref(&unit, PUB_MASK_NAME),
        "ui_pubsub=false must emit zero __sui_mask__ references"
    );
}

#[test]
fn module_level_writes_and_mutations_emit_mask_guarded_pub_with_var_name() {
    let cases = [
        ("x = 1\n", "x"),
        ("x += 1\n", "x"),
        ("x: int = 1\n", "x"),
        ("x.y = 2\n", "x"),
        ("x.y += 2\n", "x"),
        ("x[0] = 3\n", "x"),
        ("x[0] += 3\n", "x"),
        ("a.b[0].c = 4\n", "a"),
        ("del x.y\n", "x"),
        ("del x[0]\n", "x"),
        ("items.append(1)\n", "items"),
        ("state.items.pop()\n", "state"),
        ("d.update(k=1)\n", "d"),
        ("s.add(1)\n", "s"),
        ("s.discard(1)\n", "s"),
    ];

    for (src, expected_root) in cases {
        let unit = compile_unit(src, true);
        let listing = disassemble(&unit);
        assert_eq!(count_mask_loads(&unit), 1, "expected 1 mask load for `{src}`:\n{listing}");
        assert_eq!(count_pub_loads(&unit), 1, "expected 1 pub call for `{src}`:\n{listing}");
        assert!(
            str_consts(&unit).contains(&expected_root.to_owned()),
            "expected root name `{expected_root}` constant for `{src}`:\n{listing}"
        );
        let expected_mask = pub_var_mask(expected_root) | PUB_OBJ_BIT;
        assert!(
            small_int_consts(&unit).contains(&expected_mask),
            "expected mask constant {expected_mask:#x} for `{src}`:\n{listing}"
        );

        let decoded = decode(&unit.code).expect("decodes");
        let mask_idx = decoded
            .iter()
            .position(|ins| is_global_load(&unit, ins, PUB_MASK_NAME))
            .expect("mask load");
        let pub_idx = decoded
            .iter()
            .position(|ins| is_global_load(&unit, ins, PUB_HELPER_NAME))
            .expect("pub load");
        assert!(mask_idx < pub_idx, "mask check must precede __sui_pub__:\n{listing}");
        assert_eq!(decoded[mask_idx + 1].op, Op::ANDVK, "mask check uses ANDVK:\n{listing}");
        assert_eq!(decoded[mask_idx + 2].op, Op::BR_FALSE, "mask check branches with BR_FALSE:\n{listing}");
        assert_eq!(
            unit.branch_hint_at(decoded[mask_idx + 2].pc),
            compiler::BranchHint::Likely,
            "mask precheck BR_FALSE should carry BranchHint::Likely:\n{listing}"
        );
        let (target_pc, _) = decoded[mask_idx + 2].jump().expect("branch target");
        let call_pc = decoded[pub_idx..]
            .iter()
            .find(|ins| ins.op == Op::CALL)
            .expect("pub CALL")
            .next;
        assert!(
            target_pc as u32 >= call_pc,
            "BR_FALSE must jump past the __sui_pub__ CALL (target={target_pc}, call_next={call_pc}):\n{listing}"
        );
    }
}

#[test]
fn delete_module_var_uses_var_only_mask_and_passes_none() {
    let unit = compile_unit("del count\n", true);
    let listing = disassemble(&unit);
    assert_eq!(count_mask_loads(&unit), 1, "{listing}");
    assert_eq!(count_pub_loads(&unit), 1, "{listing}");
    assert!(str_consts(&unit).contains(&"count".to_owned()));
    // `del count` passes None as second arg so only `pub_var_mask("count")` (without PUB_OBJ_BIT) is checked.
    assert!(
        small_int_consts(&unit).contains(&pub_var_mask("count")),
        "del count should check pub_var_mask(\"count\") without PUB_OBJ_BIT:\n{listing}"
    );

    let decoded = decode(&unit.code).expect("decodes");
    let has_count_load = decoded.iter().any(|ins| match ins.op {
        Op::LOAD_NAME => unit.name(compiler::NameIdx::new(ins.value(1))) == "count",
        Op::LOAD_GLOBAL => unit.name(unit.sites.global[ins.value(1) as usize]) == "count",
        _ => false,
    });
    assert!(!has_count_load, "del count must not load `count` after deletion:\n{listing}");
    assert!(
        decoded.iter().any(|ins| ins.op == Op::LOAD_NONE),
        "del count must pass None as second argument:\n{listing}"
    );
}

#[test]
fn global_mutation_in_function_emits_mask_guarded_named_pub() {
    let src = "\
count = 0
def bump():
    global count
    count += 1
";
    let unit = compile_unit(src, true);
    let bump = child(&unit, "bump");
    let listing = disassemble(bump);
    assert_eq!(count_mask_loads(bump), 1, "{listing}");
    assert_eq!(count_pub_loads(bump), 1, "{listing}");
    assert!(str_consts(bump).contains(&"count".to_owned()));
    assert!(small_int_consts(bump).contains(&(pub_var_mask("count") | PUB_OBJ_BIT)));
}

#[test]
fn local_param_attr_and_method_mutation_checks_obj_bit_only() {
    let src = "\
def touch(obj):
    obj.v = 1

def inc(obj):
    obj.count += 1

def push_local(items, v):
    items.append(v)

def del_local_item(items):
    del items[0]
";
    let unit = compile_unit(src, true);

    for fn_name in ["touch", "inc", "push_local", "del_local_item"] {
        let f = child(&unit, fn_name);
        let listing = disassemble(f);
        assert_eq!(count_mask_loads(f), 1, "`{fn_name}` mask load:\n{listing}");
        assert_eq!(count_pub_loads(f), 1, "`{fn_name}` pub load:\n{listing}");
        assert!(
            small_int_consts(f).contains(&PUB_OBJ_BIT),
            "`{fn_name}` must check PUB_OBJ_BIT only:\n{listing}"
        );
        assert!(
            str_consts(f).is_empty(),
            "`{fn_name}` must pass None as arg0 (object-identity publish), found consts {:?}:\n{listing}",
            str_consts(f)
        );
        let decoded = decode(&f.code).expect("decodes");
        assert!(decoded.iter().any(|ins| ins.op == Op::LOAD_NONE));
    }
}

#[test]
fn plain_local_variable_writes_emit_zero_pub_or_mask_calls() {
    let src = "\
def compute(n):
    total = 0
    i = 0
    while i < n:
        total += i
        i += 1
    return total
";
    let unit = compile_unit(src, true);
    let compute = child(&unit, "compute");
    assert_eq!(count_mask_loads(compute), 0, "{}", disassemble(compute));
    assert_eq!(count_pub_loads(compute), 0, "{}", disassemble(compute));
}

#[test]
fn mutating_method_call_used_as_expression_still_publishes() {
    let src = "\
items = [1, 2, 3]
def take():
    last = items.pop()
    return last
";
    let unit = compile_unit(src, true);
    let take = child(&unit, "take");
    assert_eq!(count_mask_loads(take), 1, "{}", disassemble(take));
    assert_eq!(count_pub_loads(take), 1, "{}", disassemble(take));
    assert!(str_consts(take).contains(&"items".to_owned()));
    assert!(small_int_consts(take).contains(&(pub_var_mask("items") | PUB_OBJ_BIT)));
}

#[test]
fn closure_cell_object_mutation_checks_obj_bit_and_publishes_object_identity() {
    let src = "\
def make_mutator(box):
    def mutate():
        box.value = 42
    return mutate
";
    let unit = compile_unit(src, true);
    let make = child(&unit, "make_mutator");
    let mutate = child(make, "mutate");
    assert_eq!(count_mask_loads(mutate), 1, "{}", disassemble(mutate));
    assert_eq!(count_pub_loads(mutate), 1, "{}", disassemble(mutate));
    assert!(small_int_consts(mutate).contains(&PUB_OBJ_BIT));
    assert!(str_consts(mutate).is_empty());
    let decoded = decode(&mutate.code).expect("decodes");
    assert!(decoded.iter().any(|ins| ins.op == Op::LOAD_CELL));
}

#[test]
fn emitted_mask_and_pub_instructions_preserve_exact_source_lines() {
    let src = "\
x = 1
y = 2
x.z = 3
items.append(4)
";
    let unit = compile_unit(src, true);
    let decoded = decode(&unit.code).expect("decodes");
    let mask_lines: Vec<u32> = decoded
        .iter()
        .filter(|ins| is_global_load(&unit, ins, PUB_MASK_NAME))
        .map(|ins| line_at_pc(&unit, ins.pc).expect("line info"))
        .collect();
    let pub_lines: Vec<u32> = decoded
        .iter()
        .filter(|ins| is_global_load(&unit, ins, PUB_HELPER_NAME))
        .map(|ins| line_at_pc(&unit, ins.pc).expect("line info"))
        .collect();
    assert_eq!(mask_lines, vec![1, 2, 3, 4], "{}", disassemble(&unit));
    assert_eq!(pub_lines, vec![1, 2, 3, 4], "{}", disassemble(&unit));
}
