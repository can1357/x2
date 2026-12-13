//! `token`, ported (docs/roadmap/stdlib-in-rust.md, P3 item 3.25; ADR 0217): the token
//! numbers, `tok_name` (computed from the namespace as the source computes it), `__all__`
//! and `EXACT_TOKEN_TYPES` are built in Rust; `ISTERMINAL`, `ISNONTERMINAL` and `ISEOF` are
//! the source's, in `token_/members.py`.

use objects::string::Str;
use objects::{Gc, PyResult, dict, list};
use vm::VmThread;
use vm::import::{LibraryPort, PortModule};

use super::port::{Data, bind, build, members, public, reserve, str_list};

/// The `token` port.
pub static PORT: LibraryPort = LibraryPort {
    name: "token",
    doc: Some("Token constants."),
    imports: &[],
    natives: &[],
    exec,
};

/// The module's names in the order the source binds them.
const ORDER: [&str; 77] = [
    "__all__",
    "ENDMARKER",
    "NAME",
    "NUMBER",
    "STRING",
    "NEWLINE",
    "INDENT",
    "DEDENT",
    "LPAR",
    "RPAR",
    "LSQB",
    "RSQB",
    "COLON",
    "COMMA",
    "SEMI",
    "PLUS",
    "MINUS",
    "STAR",
    "SLASH",
    "VBAR",
    "AMPER",
    "LESS",
    "GREATER",
    "EQUAL",
    "DOT",
    "PERCENT",
    "LBRACE",
    "RBRACE",
    "EQEQUAL",
    "NOTEQUAL",
    "LESSEQUAL",
    "GREATEREQUAL",
    "TILDE",
    "CIRCUMFLEX",
    "LEFTSHIFT",
    "RIGHTSHIFT",
    "DOUBLESTAR",
    "PLUSEQUAL",
    "MINEQUAL",
    "STAREQUAL",
    "SLASHEQUAL",
    "PERCENTEQUAL",
    "AMPEREQUAL",
    "VBAREQUAL",
    "CIRCUMFLEXEQUAL",
    "LEFTSHIFTEQUAL",
    "RIGHTSHIFTEQUAL",
    "DOUBLESTAREQUAL",
    "DOUBLESLASH",
    "DOUBLESLASHEQUAL",
    "AT",
    "ATEQUAL",
    "RARROW",
    "ELLIPSIS",
    "COLONEQUAL",
    "EXCLAMATION",
    "OP",
    "TYPE_IGNORE",
    "TYPE_COMMENT",
    "SOFT_KEYWORD",
    "FSTRING_START",
    "FSTRING_MIDDLE",
    "FSTRING_END",
    "TSTRING_START",
    "TSTRING_MIDDLE",
    "TSTRING_END",
    "COMMENT",
    "NL",
    "ERRORTOKEN",
    "ENCODING",
    "N_TOKENS",
    "NT_OFFSET",
    "tok_name",
    "EXACT_TOKEN_TYPES",
    "ISTERMINAL",
    "ISNONTERMINAL",
    "ISEOF",
];

/// The token numbers, in the source's order.
const CONSTANTS: [(&str, i64); 71] = [
    ("ENDMARKER", 0),
    ("NAME", 1),
    ("NUMBER", 2),
    ("STRING", 3),
    ("NEWLINE", 4),
    ("INDENT", 5),
    ("DEDENT", 6),
    ("LPAR", 7),
    ("RPAR", 8),
    ("LSQB", 9),
    ("RSQB", 10),
    ("COLON", 11),
    ("COMMA", 12),
    ("SEMI", 13),
    ("PLUS", 14),
    ("MINUS", 15),
    ("STAR", 16),
    ("SLASH", 17),
    ("VBAR", 18),
    ("AMPER", 19),
    ("LESS", 20),
    ("GREATER", 21),
    ("EQUAL", 22),
    ("DOT", 23),
    ("PERCENT", 24),
    ("LBRACE", 25),
    ("RBRACE", 26),
    ("EQEQUAL", 27),
    ("NOTEQUAL", 28),
    ("LESSEQUAL", 29),
    ("GREATEREQUAL", 30),
    ("TILDE", 31),
    ("CIRCUMFLEX", 32),
    ("LEFTSHIFT", 33),
    ("RIGHTSHIFT", 34),
    ("DOUBLESTAR", 35),
    ("PLUSEQUAL", 36),
    ("MINEQUAL", 37),
    ("STAREQUAL", 38),
    ("SLASHEQUAL", 39),
    ("PERCENTEQUAL", 40),
    ("AMPEREQUAL", 41),
    ("VBAREQUAL", 42),
    ("CIRCUMFLEXEQUAL", 43),
    ("LEFTSHIFTEQUAL", 44),
    ("RIGHTSHIFTEQUAL", 45),
    ("DOUBLESTAREQUAL", 46),
    ("DOUBLESLASH", 47),
    ("DOUBLESLASHEQUAL", 48),
    ("AT", 49),
    ("ATEQUAL", 50),
    ("RARROW", 51),
    ("ELLIPSIS", 52),
    ("COLONEQUAL", 53),
    ("EXCLAMATION", 54),
    ("OP", 55),
    ("TYPE_IGNORE", 56),
    ("TYPE_COMMENT", 57),
    ("SOFT_KEYWORD", 58),
    ("FSTRING_START", 59),
    ("FSTRING_MIDDLE", 60),
    ("FSTRING_END", 61),
    ("TSTRING_START", 62),
    ("TSTRING_MIDDLE", 63),
    ("TSTRING_END", 64),
    ("COMMENT", 65),
    ("NL", 66),
    ("ERRORTOKEN", 67),
    ("ENCODING", 68),
    ("N_TOKENS", 69),
    ("NT_OFFSET", 256),
];

/// `EXACT_TOKEN_TYPES`.
static EXACT_TOKEN_TYPES: Data = Data::Dict(&[
    (Data::Str("!"), Data::Int(54)),
    (Data::Str("!="), Data::Int(28)),
    (Data::Str("%"), Data::Int(24)),
    (Data::Str("%="), Data::Int(40)),
    (Data::Str("&"), Data::Int(19)),
    (Data::Str("&="), Data::Int(41)),
    (Data::Str("("), Data::Int(7)),
    (Data::Str(")"), Data::Int(8)),
    (Data::Str("*"), Data::Int(16)),
    (Data::Str("**"), Data::Int(35)),
    (Data::Str("**="), Data::Int(46)),
    (Data::Str("*="), Data::Int(38)),
    (Data::Str("+"), Data::Int(14)),
    (Data::Str("+="), Data::Int(36)),
    (Data::Str(","), Data::Int(12)),
    (Data::Str("-"), Data::Int(15)),
    (Data::Str("-="), Data::Int(37)),
    (Data::Str("->"), Data::Int(51)),
    (Data::Str("."), Data::Int(23)),
    (Data::Str("..."), Data::Int(52)),
    (Data::Str("/"), Data::Int(17)),
    (Data::Str("//"), Data::Int(47)),
    (Data::Str("//="), Data::Int(48)),
    (Data::Str("/="), Data::Int(39)),
    (Data::Str(":"), Data::Int(11)),
    (Data::Str(":="), Data::Int(53)),
    (Data::Str(";"), Data::Int(13)),
    (Data::Str("<"), Data::Int(20)),
    (Data::Str("<<"), Data::Int(33)),
    (Data::Str("<<="), Data::Int(44)),
    (Data::Str("<="), Data::Int(29)),
    (Data::Str("="), Data::Int(22)),
    (Data::Str("=="), Data::Int(27)),
    (Data::Str(">"), Data::Int(21)),
    (Data::Str(">="), Data::Int(30)),
    (Data::Str(">>"), Data::Int(34)),
    (Data::Str(">>="), Data::Int(45)),
    (Data::Str("@"), Data::Int(49)),
    (Data::Str("@="), Data::Int(50)),
    (Data::Str("["), Data::Int(9)),
    (Data::Str("]"), Data::Int(10)),
    (Data::Str("^"), Data::Int(32)),
    (Data::Str("^="), Data::Int(43)),
    (Data::Str("{"), Data::Int(25)),
    (Data::Str("|"), Data::Int(18)),
    (Data::Str("|="), Data::Int(42)),
    (Data::Str("}"), Data::Int(26)),
    (Data::Str("~"), Data::Int(31)),
]);

/// `__all__` before the token names are added.
const ALL: [&str; 5] = ["tok_name", "ISTERMINAL", "ISNONTERMINAL", "ISEOF", "EXACT_TOKEN_TYPES"];

/// Builds `token` in `target`.
fn exec(vm: &mut VmThread, target: &PortModule<'_>) -> PyResult<()> {
    let namespace = target.namespace;
    reserve(vm, namespace, &ORDER)?;
    let all = str_list(vm, &ALL)?;
    bind(vm, namespace, "__all__", all.value(&vm.rt))?;
    for (name, value) in CONSTANTS {
        let value = objects::int::from_i64(&mut vm.rt, value)?;
        bind(vm, namespace, name, value)?;
    }
    // tok_name = {value: name for name, value in globals().items()
    //             if isinstance(value, int) and not name.startswith('_')}
    let names = dict::new(&mut vm.rt)?;
    let table = Gc::<dict::Dict>::exact(names).expect("a new dict");
    let mut cursor = 0;
    while let Some((key, value)) = dict::next_item(namespace, &mut cursor) {
        let is_int = vm.rt.is_exact(value, objects::BuiltinType::Int) || vm.rt.is_exact(value, objects::BuiltinType::Bool);
        if is_int && Gc::<Str>::downcast(key).is_some_and(public) {
            dict::setitem(&mut vm.rt, table, value, key)?;
        }
    }
    bind(vm, namespace, "tok_name", names)?;
    // __all__.extend(tok_name.values())
    let mut cursor = 0;
    while let Some((_, name)) = dict::next_item(table, &mut cursor) {
        list::append(&mut vm.rt, all, name)?;
    }
    let exact = build(vm, &EXACT_TOKEN_TYPES)?;
    bind(vm, namespace, "EXACT_TOKEN_TYPES", exact)?;
    members::instantiate(vm, target, &members::TOKEN_)
}
