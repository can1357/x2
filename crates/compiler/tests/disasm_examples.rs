//! Full bytecode goldens for the contract examples and opcode-table round trips.
//!
//! Regenerate goldens after integration with `X2_REWRITE_DISASM_GOLDENS=1`.

use std::env;
use std::fs;
use std::path::PathBuf;

use abi::{Op, Operands, Role};
use compiler::{CodeUnit, compile, disassemble};
use frontend::ast::Mode;
use frontend::{parse, symtable};

const EXAMPLES: &[(&str, &str)] = &[
    (
        "generator_closure",
        "def g(x):\n    def h(): return x\n    yield h\n",
    ),
    ("arithmetic", "def f(a, b): return a.x + b * 2\n"),
    ("comparison_chain", "def f(a, b, c): return a < b < c\n"),
    ("boolean_join", "def f(a, b): return a or b\n"),
    ("slice", "def f(a, n): return a[1:n]\n"),
    (
        "call_packs",
        "def f(g, a, x, m): return g(1, *a, x, k=2, **m)\n",
    ),
    (
        "inlined_comprehension",
        "def f(a): return [x * 2 for x in a if x]\n",
    ),
    ("generator_expression", "def f(a): return (x for x in a)\n"),
    ("format_string", "def f(x, w): return f\"a{x!r:>{w}}b\"\n"),
    (
        "template_string",
        "def f(x, y): return t\"a{x!r:>{y}}b{y=}\"\n",
    ),
    ("await", "async def f(a): return await a\n"),
    ("unpack_assignment", "def f(c):\n    a, *b = x = c()\n"),
    ("augmented_item", "def f(a, i): a[i] += 1\n"),
    (
        "imports",
        "def f():\n    import a.b.c as d\n    from ..m import e as g, h\n    import k.l\nfrom n import *\n",
    ),
    ("while", "def f(a):\n    while a:\n        a -= 1\n"),
    (
        "for_else",
        "def f(a):\n    for x in a:\n        if x: break\n        g(x)\n    else:\n        h()\n",
    ),
    (
        "async_for",
        "async def f(a):\n    async for x in a:\n        g(x)\n",
    ),
    (
        "decorated_function",
        "@deco\ndef f(a, /, b=1, *c, d, e=2, **g) -> int: pass\n",
    ),
    (
        "closure",
        "def outer(y):\n    def inner(): return y\n    return inner\n",
    ),
    (
        "class",
        "@d\nclass C(B, metaclass=M):\n    x: int = 1\n    def m(self): return __class__\n",
    ),
    ("type_alias", "type A = list[int]\n"),
    (
        "generic_function",
        "def first[T](xs: list[T]) -> T: return xs[0]\n",
    ),
    (
        "try_else_finally",
        "def f():\n    try:\n        g()\n    except E as e:\n        h(e)\n    else:\n        k()\n    finally:\n        z()\n",
    ),
    (
        "return_finally",
        "def f():\n    try:\n        return g()\n    finally:\n        z()\n",
    ),
    (
        "exception_group",
        "def f():\n    try:\n        g()\n    except* A as e:\n        h(e)\n",
    ),
    ("with", "def f(m):\n    with m as v:\n        g()\n"),
    (
        "async_with",
        "async def f(m):\n    async with m:\n        g()\n",
    ),
    (
        "match",
        "def f(x):\n    match x:\n        case [1, *r] if r: g(r)\n        case C(a, b=c): g(c)\n        case _: pass\n",
    ),
];

fn compiled(source: &str, filename: &str) -> CodeUnit {
    let mut ast = parse::parse(source, Mode::Module).expect("example parses");
    let symbols = symtable::build(&mut ast).expect("example has a valid symbol table");
    compile(&ast, &symbols, filename).expect("example compiles")
}

#[test]
fn part_two_examples_match_full_format_goldens() {
    // Cargo's value when the test runs: it does not recompile the test for a target directory
    // copied from another checkout, whose compiled-in path names that checkout.
    let directory = env::var_os("CARGO_MANIFEST_DIR")
        .map_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")), PathBuf::from)
        .join("tests/golden");
    let rewrite = env::var_os("X2_REWRITE_DISASM_GOLDENS").is_some_and(|value| value == "1");
    if rewrite {
        fs::create_dir_all(&directory).expect("create golden directory");
    }
    for &(name, source) in EXAMPLES {
        let actual = disassemble(&compiled(source, &format!("{name}.py")));
        let path = directory.join(format!("disasm_{name}.txt"));
        if rewrite {
            fs::write(&path, &actual).expect("write integrated compiler's golden");
        }
        let expected = fs::read_to_string(&path).unwrap_or_else(|error| {
            panic!("{}: {error}; generate with X2_REWRITE_DISASM_GOLDENS=1 cargo test -p compiler --test disasm_examples", path.display())
        });
        assert_eq!(actual, expected, "golden {name}");
    }
}

fn operand_count(op: Op) -> usize {
    let fields = match op.info().operands {
        Operands::Abc { a, b, c } => {
            usize::from(a != Role::Unused)
                + usize::from(b != Role::Unused)
                + usize::from(c != Role::Unused)
        }
        Operands::Ad { a, d } => usize::from(a != Role::Unused) + usize::from(d != Role::Unused),
    };
    fields + usize::from(op.info().x.is_some())
}

fn expected_instructions(code: &CodeUnit, out: &mut Vec<(usize, Op, usize)>) {
    let mut pc = 0;
    while pc < code.code.len() {
        let start = pc;
        if code.code[pc].op() == Some(Op::WIDE) {
            pc += 1;
        }
        let op = code.code[pc].op().expect("compiled opcode");
        out.push((start, op, operand_count(op)));
        pc += op.words();
    }
    for child in &code.children {
        expected_instructions(child, out);
    }
}

fn assert_round_trip(code: &CodeUnit) {
    let mut expected = Vec::new();
    expected_instructions(code, &mut expected);
    let dump = disassemble(code);
    let mut actual = Vec::new();
    for line in dump.lines() {
        let line = line.trim_start();
        let Some((pc, remainder)) = line.split_once(char::is_whitespace) else {
            continue;
        };
        let Ok(pc) = pc.parse::<usize>() else {
            continue;
        };
        let remainder = remainder.trim_start();
        let (_, remainder) = remainder
            .split_once(char::is_whitespace)
            .expect("line column");
        let instruction = remainder.trim_start();
        let (mnemonic, operands) = instruction.split_once(' ').unwrap_or((instruction, ""));
        let op = Op::from_name(mnemonic).expect("mnemonic from ABI table");
        let operands = operands.strip_suffix(" [wide]").unwrap_or(operands);
        let (core, x) = operands
            .split_once(" +")
            .map_or((operands, false), |(core, _)| (core, true));
        let count = if core.is_empty() {
            0
        } else {
            core.split(", ").count()
        } + usize::from(x);
        actual.push((pc, op, count));
    }
    assert_eq!(actual, expected, "{dump}");
}

#[test]
fn every_example_instruction_round_trips_through_the_opcode_table() {
    for &(name, source) in EXAMPLES {
        assert_round_trip(&compiled(source, name));
    }
}

#[test]
fn generated_small_programs_round_trip_through_the_opcode_table() {
    let arithmetic = ["+", "-", "*", "//", "%", "**", "<<", "|", "&", "^"];
    let comparisons = [
        "<", "<=", ">", ">=", "==", "!=", "is", "is not", "in", "not in",
    ];
    let mut state = 0x5eed_u64;
    for _ in 0..96 {
        state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
        let operator = arithmetic[state as usize % arithmetic.len()];
        let comparison = comparisons[(state >> 16) as usize % comparisons.len()];
        let literal = (state >> 32) as i16;
        let source = format!(
            "def f(a, b):\n    x = a {operator} {literal}\n    if x {comparison} b:\n        return g(x, k=b)\n    return a and b or x\n"
        );
        assert_round_trip(&compiled(&source, "generated.py"));
    }
}
