//! `tokenize`, ported (docs/roadmap/stdlib-in-rust.md, P3 item 3.25; ADR 0217).
//!
//! The module-level statements run in Rust in the source's order: the imports (the lazy
//! `_colorize` import stays lazy, from the members file), `cookie_re` and `blank_re`,
//! `__all__`, the pattern strings (constants: the source builds them from literals with
//! `group`, `any` and `maybe`), `endpats`, `single_quoted`, `triple_quoted` and `tabsize`.
//! Every function and class is the source's, in `tokenize_/members.py`.

use objects::{Gc, PyResult, number, set, string};
use vm::VmThread;
use vm::binding::Value;
use vm::import::{LibraryPort, PortModule};

use super::port::{Data, attr, bind, build, builtin, call, import, lookup, members, reserve, star, str_list};

/// The `tokenize` port.
pub static PORT: LibraryPort = LibraryPort {
    name: "tokenize",
    doc: Some("Tokenization help for Python programs.\n\ntokenize(readline) is a generator that breaks a stream of bytes into\nPython tokens.  It decodes the bytes according to PEP-0263 for\ndetermining source file encoding.\n\nIt accepts a readline-like method which is called repeatedly to get the\nnext line of input (or b\"\" for EOF).  It generates 5-tuples with these\nmembers:\n\n    the token type (see token.py)\n    the token (a string)\n    the starting (row, column) indices of the token (a 2-tuple of ints)\n    the ending (row, column) indices of the token (a 2-tuple of ints)\n    the original line (string)\n\nIt is designed to match the working of the Python tokenizer exactly, except\nthat it produces COMMENT tokens for comments and gives type OP for all\noperators.  Additionally, all token lists start with an ENCODING token\nwhich tells you which encoding was used to decode the bytes stream.\n"),
    imports: &[],
    natives: &[],
    exec,
};

/// The module's names in the order the source binds them.
const ORDER: [&str; 144] = [
    "__author__",
    "__credits__",
    "_builtin_open",
    "lookup",
    "BOM_UTF8",
    "collections",
    "functools",
    "TextIOWrapper",
    "_itertools",
    "re",
    "sys",
    "tok_name",
    "ISTERMINAL",
    "ISNONTERMINAL",
    "ISEOF",
    "EXACT_TOKEN_TYPES",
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
    "_tokenize",
    "_colorize",
    "cookie_re",
    "blank_re",
    "__all__",
    "TokenInfo",
    "group",
    "any",
    "maybe",
    "Whitespace",
    "Comment",
    "Ignore",
    "Name",
    "Hexnumber",
    "Binnumber",
    "Octnumber",
    "Decnumber",
    "Intnumber",
    "Exponent",
    "Pointfloat",
    "Expfloat",
    "Floatnumber",
    "Imagnumber",
    "Number",
    "_all_string_prefixes",
    "_compile",
    "StringPrefix",
    "Single",
    "Double",
    "Single3",
    "Double3",
    "Triple",
    "String",
    "Special",
    "Funny",
    "PlainToken",
    "Token",
    "ContStr",
    "PseudoExtras",
    "PseudoToken",
    "endpats",
    "single_quoted",
    "triple_quoted",
    "tabsize",
    "TokenError",
    "Untokenizer",
    "untokenize",
    "_get_normal_name",
    "detect_encoding",
    "open",
    "tokenize",
    "generate_tokens",
    "_get_token_colors",
    "_format_tokens",
    "_main",
    "_transform_msg",
    "_generate_tokens_from_c_tokenizer",
];

/// The pattern strings the source builds with `group`, `any` and `maybe`, in its order
/// (constant: they depend only on the source).
const PATTERNS: [(&str, &str); 29] = [
    ("Whitespace", "[ \\f\\t]*"),
    ("Comment", "#[^\\r\\n]*"),
    ("Ignore", "[ \\f\\t]*(\\\\\\r?\\n[ \\f\\t]*)*(#[^\\r\\n]*)?"),
    ("Name", "\\w+"),
    ("Hexnumber", "0[xX](?:_?[0-9a-fA-F])+"),
    ("Binnumber", "0[bB](?:_?[01])+"),
    ("Octnumber", "0[oO](?:_?[0-7])+"),
    ("Decnumber", "(?:0(?:_?0)*|[1-9](?:_?[0-9])*)"),
    ("Intnumber", "(0[xX](?:_?[0-9a-fA-F])+|0[bB](?:_?[01])+|0[oO](?:_?[0-7])+|(?:0(?:_?0)*|[1-9](?:_?[0-9])*))"),
    ("Exponent", "[eE][-+]?[0-9](?:_?[0-9])*"),
    ("Pointfloat", "([0-9](?:_?[0-9])*\\.(?:[0-9](?:_?[0-9])*)?|\\.[0-9](?:_?[0-9])*)([eE][-+]?[0-9](?:_?[0-9])*)?"),
    ("Expfloat", "[0-9](?:_?[0-9])*[eE][-+]?[0-9](?:_?[0-9])*"),
    ("Floatnumber", "(([0-9](?:_?[0-9])*\\.(?:[0-9](?:_?[0-9])*)?|\\.[0-9](?:_?[0-9])*)([eE][-+]?[0-9](?:_?[0-9])*)?|[0-9](?:_?[0-9])*[eE][-+]?[0-9](?:_?[0-9])*)"),
    ("Imagnumber", "([0-9](?:_?[0-9])*[jJ]|(([0-9](?:_?[0-9])*\\.(?:[0-9](?:_?[0-9])*)?|\\.[0-9](?:_?[0-9])*)([eE][-+]?[0-9](?:_?[0-9])*)?|[0-9](?:_?[0-9])*[eE][-+]?[0-9](?:_?[0-9])*)[jJ])"),
    ("Number", "(([0-9](?:_?[0-9])*[jJ]|(([0-9](?:_?[0-9])*\\.(?:[0-9](?:_?[0-9])*)?|\\.[0-9](?:_?[0-9])*)([eE][-+]?[0-9](?:_?[0-9])*)?|[0-9](?:_?[0-9])*[eE][-+]?[0-9](?:_?[0-9])*)[jJ])|(([0-9](?:_?[0-9])*\\.(?:[0-9](?:_?[0-9])*)?|\\.[0-9](?:_?[0-9])*)([eE][-+]?[0-9](?:_?[0-9])*)?|[0-9](?:_?[0-9])*[eE][-+]?[0-9](?:_?[0-9])*)|(0[xX](?:_?[0-9a-fA-F])+|0[bB](?:_?[01])+|0[oO](?:_?[0-7])+|(?:0(?:_?0)*|[1-9](?:_?[0-9])*)))"),
    ("StringPrefix", "(|rt|rB|Br|Rt|B|u|tr|BR|RB|f|br|Rb|F|Rf|T|t|tR|R|Fr|TR|FR|rF|RF|Tr|rT|bR|U|rf|RT|fR|r|fr|rb|b)"),
    ("Single", "[^'\\\\]*(?:\\\\.[^'\\\\]*)*'"),
    ("Double", "[^\"\\\\]*(?:\\\\.[^\"\\\\]*)*\""),
    ("Single3", "[^'\\\\]*(?:(?:\\\\.|'(?!''))[^'\\\\]*)*'''"),
    ("Double3", "[^\"\\\\]*(?:(?:\\\\.|\"(?!\"\"))[^\"\\\\]*)*\"\"\""),
    ("Triple", "((|rt|rB|Br|Rt|B|u|tr|BR|RB|f|br|Rb|F|Rf|T|t|tR|R|Fr|TR|FR|rF|RF|Tr|rT|bR|U|rf|RT|fR|r|fr|rb|b)'''|(|rt|rB|Br|Rt|B|u|tr|BR|RB|f|br|Rb|F|Rf|T|t|tR|R|Fr|TR|FR|rF|RF|Tr|rT|bR|U|rf|RT|fR|r|fr|rb|b)\"\"\")"),
    ("String", "((|rt|rB|Br|Rt|B|u|tr|BR|RB|f|br|Rb|F|Rf|T|t|tR|R|Fr|TR|FR|rF|RF|Tr|rT|bR|U|rf|RT|fR|r|fr|rb|b)'[^\\n'\\\\]*(?:\\\\.[^\\n'\\\\]*)*'|(|rt|rB|Br|Rt|B|u|tr|BR|RB|f|br|Rb|F|Rf|T|t|tR|R|Fr|TR|FR|rF|RF|Tr|rT|bR|U|rf|RT|fR|r|fr|rb|b)\"[^\\n\"\\\\]*(?:\\\\.[^\\n\"\\\\]*)*\")"),
    ("Special", "(\\~|\\}|\\|=|\\||\\{|\\^=|\\^|\\]|\\[|@=|@|>>=|>>|>=|>|==|=|<=|<<=|<<|<|;|:=|:|/=|//=|//|/|\\.\\.\\.|\\.|\\->|\\-=|\\-|,|\\+=|\\+|\\*=|\\*\\*=|\\*\\*|\\*|\\)|\\(|\\&=|\\&|%=|%|!=|!)"),
    ("Funny", "(\\r?\\n|(\\~|\\}|\\|=|\\||\\{|\\^=|\\^|\\]|\\[|@=|@|>>=|>>|>=|>|==|=|<=|<<=|<<|<|;|:=|:|/=|//=|//|/|\\.\\.\\.|\\.|\\->|\\-=|\\-|,|\\+=|\\+|\\*=|\\*\\*=|\\*\\*|\\*|\\)|\\(|\\&=|\\&|%=|%|!=|!))"),
    ("PlainToken", "((([0-9](?:_?[0-9])*[jJ]|(([0-9](?:_?[0-9])*\\.(?:[0-9](?:_?[0-9])*)?|\\.[0-9](?:_?[0-9])*)([eE][-+]?[0-9](?:_?[0-9])*)?|[0-9](?:_?[0-9])*[eE][-+]?[0-9](?:_?[0-9])*)[jJ])|(([0-9](?:_?[0-9])*\\.(?:[0-9](?:_?[0-9])*)?|\\.[0-9](?:_?[0-9])*)([eE][-+]?[0-9](?:_?[0-9])*)?|[0-9](?:_?[0-9])*[eE][-+]?[0-9](?:_?[0-9])*)|(0[xX](?:_?[0-9a-fA-F])+|0[bB](?:_?[01])+|0[oO](?:_?[0-7])+|(?:0(?:_?0)*|[1-9](?:_?[0-9])*)))|(\\r?\\n|(\\~|\\}|\\|=|\\||\\{|\\^=|\\^|\\]|\\[|@=|@|>>=|>>|>=|>|==|=|<=|<<=|<<|<|;|:=|:|/=|//=|//|/|\\.\\.\\.|\\.|\\->|\\-=|\\-|,|\\+=|\\+|\\*=|\\*\\*=|\\*\\*|\\*|\\)|\\(|\\&=|\\&|%=|%|!=|!))|((|rt|rB|Br|Rt|B|u|tr|BR|RB|f|br|Rb|F|Rf|T|t|tR|R|Fr|TR|FR|rF|RF|Tr|rT|bR|U|rf|RT|fR|r|fr|rb|b)'[^\\n'\\\\]*(?:\\\\.[^\\n'\\\\]*)*'|(|rt|rB|Br|Rt|B|u|tr|BR|RB|f|br|Rb|F|Rf|T|t|tR|R|Fr|TR|FR|rF|RF|Tr|rT|bR|U|rf|RT|fR|r|fr|rb|b)\"[^\\n\"\\\\]*(?:\\\\.[^\\n\"\\\\]*)*\")|\\w+)"),
    ("Token", "[ \\f\\t]*(\\\\\\r?\\n[ \\f\\t]*)*(#[^\\r\\n]*)?((([0-9](?:_?[0-9])*[jJ]|(([0-9](?:_?[0-9])*\\.(?:[0-9](?:_?[0-9])*)?|\\.[0-9](?:_?[0-9])*)([eE][-+]?[0-9](?:_?[0-9])*)?|[0-9](?:_?[0-9])*[eE][-+]?[0-9](?:_?[0-9])*)[jJ])|(([0-9](?:_?[0-9])*\\.(?:[0-9](?:_?[0-9])*)?|\\.[0-9](?:_?[0-9])*)([eE][-+]?[0-9](?:_?[0-9])*)?|[0-9](?:_?[0-9])*[eE][-+]?[0-9](?:_?[0-9])*)|(0[xX](?:_?[0-9a-fA-F])+|0[bB](?:_?[01])+|0[oO](?:_?[0-7])+|(?:0(?:_?0)*|[1-9](?:_?[0-9])*)))|(\\r?\\n|(\\~|\\}|\\|=|\\||\\{|\\^=|\\^|\\]|\\[|@=|@|>>=|>>|>=|>|==|=|<=|<<=|<<|<|;|:=|:|/=|//=|//|/|\\.\\.\\.|\\.|\\->|\\-=|\\-|,|\\+=|\\+|\\*=|\\*\\*=|\\*\\*|\\*|\\)|\\(|\\&=|\\&|%=|%|!=|!))|((|rt|rB|Br|Rt|B|u|tr|BR|RB|f|br|Rb|F|Rf|T|t|tR|R|Fr|TR|FR|rF|RF|Tr|rT|bR|U|rf|RT|fR|r|fr|rb|b)'[^\\n'\\\\]*(?:\\\\.[^\\n'\\\\]*)*'|(|rt|rB|Br|Rt|B|u|tr|BR|RB|f|br|Rb|F|Rf|T|t|tR|R|Fr|TR|FR|rF|RF|Tr|rT|bR|U|rf|RT|fR|r|fr|rb|b)\"[^\\n\"\\\\]*(?:\\\\.[^\\n\"\\\\]*)*\")|\\w+)"),
    ("ContStr", "((|rt|rB|Br|Rt|B|u|tr|BR|RB|f|br|Rb|F|Rf|T|t|tR|R|Fr|TR|FR|rF|RF|Tr|rT|bR|U|rf|RT|fR|r|fr|rb|b)'[^\\n'\\\\]*(?:\\\\.[^\\n'\\\\]*)*('|\\\\\\r?\\n)|(|rt|rB|Br|Rt|B|u|tr|BR|RB|f|br|Rb|F|Rf|T|t|tR|R|Fr|TR|FR|rF|RF|Tr|rT|bR|U|rf|RT|fR|r|fr|rb|b)\"[^\\n\"\\\\]*(?:\\\\.[^\\n\"\\\\]*)*(\"|\\\\\\r?\\n))"),
    ("PseudoExtras", "(\\\\\\r?\\n|\\z|#[^\\r\\n]*|((|rt|rB|Br|Rt|B|u|tr|BR|RB|f|br|Rb|F|Rf|T|t|tR|R|Fr|TR|FR|rF|RF|Tr|rT|bR|U|rf|RT|fR|r|fr|rb|b)'''|(|rt|rB|Br|Rt|B|u|tr|BR|RB|f|br|Rb|F|Rf|T|t|tR|R|Fr|TR|FR|rF|RF|Tr|rT|bR|U|rf|RT|fR|r|fr|rb|b)\"\"\"))"),
    ("PseudoToken", "[ \\f\\t]*((\\\\\\r?\\n|\\z|#[^\\r\\n]*|((|rt|rB|Br|Rt|B|u|tr|BR|RB|f|br|Rb|F|Rf|T|t|tR|R|Fr|TR|FR|rF|RF|Tr|rT|bR|U|rf|RT|fR|r|fr|rb|b)'''|(|rt|rB|Br|Rt|B|u|tr|BR|RB|f|br|Rb|F|Rf|T|t|tR|R|Fr|TR|FR|rF|RF|Tr|rT|bR|U|rf|RT|fR|r|fr|rb|b)\"\"\"))|(([0-9](?:_?[0-9])*[jJ]|(([0-9](?:_?[0-9])*\\.(?:[0-9](?:_?[0-9])*)?|\\.[0-9](?:_?[0-9])*)([eE][-+]?[0-9](?:_?[0-9])*)?|[0-9](?:_?[0-9])*[eE][-+]?[0-9](?:_?[0-9])*)[jJ])|(([0-9](?:_?[0-9])*\\.(?:[0-9](?:_?[0-9])*)?|\\.[0-9](?:_?[0-9])*)([eE][-+]?[0-9](?:_?[0-9])*)?|[0-9](?:_?[0-9])*[eE][-+]?[0-9](?:_?[0-9])*)|(0[xX](?:_?[0-9a-fA-F])+|0[bB](?:_?[01])+|0[oO](?:_?[0-7])+|(?:0(?:_?0)*|[1-9](?:_?[0-9])*)))|(\\r?\\n|(\\~|\\}|\\|=|\\||\\{|\\^=|\\^|\\]|\\[|@=|@|>>=|>>|>=|>|==|=|<=|<<=|<<|<|;|:=|:|/=|//=|//|/|\\.\\.\\.|\\.|\\->|\\-=|\\-|,|\\+=|\\+|\\*=|\\*\\*=|\\*\\*|\\*|\\)|\\(|\\&=|\\&|%=|%|!=|!))|((|rt|rB|Br|Rt|B|u|tr|BR|RB|f|br|Rb|F|Rf|T|t|tR|R|Fr|TR|FR|rF|RF|Tr|rT|bR|U|rf|RT|fR|r|fr|rb|b)'[^\\n'\\\\]*(?:\\\\.[^\\n'\\\\]*)*('|\\\\\\r?\\n)|(|rt|rB|Br|Rt|B|u|tr|BR|RB|f|br|Rb|F|Rf|T|t|tR|R|Fr|TR|FR|rF|RF|Tr|rT|bR|U|rf|RT|fR|r|fr|rb|b)\"[^\\n\"\\\\]*(?:\\\\.[^\\n\"\\\\]*)*(\"|\\\\\\r?\\n))|\\w+)"),
];

/// `endpats`, as the source's loop over `_all_string_prefixes()` fills it.
static ENDPATS: Data = Data::Dict(&[
    (Data::Str("'"), Data::Str("[^'\\\\]*(?:\\\\.[^'\\\\]*)*'")),
    (Data::Str("\""), Data::Str("[^\"\\\\]*(?:\\\\.[^\"\\\\]*)*\"")),
    (Data::Str("'''"), Data::Str("[^'\\\\]*(?:(?:\\\\.|'(?!''))[^'\\\\]*)*'''")),
    (Data::Str("\"\"\""), Data::Str("[^\"\\\\]*(?:(?:\\\\.|\"(?!\"\"))[^\"\\\\]*)*\"\"\"")),
    (Data::Str("rt'"), Data::Str("[^'\\\\]*(?:\\\\.[^'\\\\]*)*'")),
    (Data::Str("rt\""), Data::Str("[^\"\\\\]*(?:\\\\.[^\"\\\\]*)*\"")),
    (Data::Str("rt'''"), Data::Str("[^'\\\\]*(?:(?:\\\\.|'(?!''))[^'\\\\]*)*'''")),
    (Data::Str("rt\"\"\""), Data::Str("[^\"\\\\]*(?:(?:\\\\.|\"(?!\"\"))[^\"\\\\]*)*\"\"\"")),
    (Data::Str("rB'"), Data::Str("[^'\\\\]*(?:\\\\.[^'\\\\]*)*'")),
    (Data::Str("rB\""), Data::Str("[^\"\\\\]*(?:\\\\.[^\"\\\\]*)*\"")),
    (Data::Str("rB'''"), Data::Str("[^'\\\\]*(?:(?:\\\\.|'(?!''))[^'\\\\]*)*'''")),
    (Data::Str("rB\"\"\""), Data::Str("[^\"\\\\]*(?:(?:\\\\.|\"(?!\"\"))[^\"\\\\]*)*\"\"\"")),
    (Data::Str("Br'"), Data::Str("[^'\\\\]*(?:\\\\.[^'\\\\]*)*'")),
    (Data::Str("Br\""), Data::Str("[^\"\\\\]*(?:\\\\.[^\"\\\\]*)*\"")),
    (Data::Str("Br'''"), Data::Str("[^'\\\\]*(?:(?:\\\\.|'(?!''))[^'\\\\]*)*'''")),
    (Data::Str("Br\"\"\""), Data::Str("[^\"\\\\]*(?:(?:\\\\.|\"(?!\"\"))[^\"\\\\]*)*\"\"\"")),
    (Data::Str("Rt'"), Data::Str("[^'\\\\]*(?:\\\\.[^'\\\\]*)*'")),
    (Data::Str("Rt\""), Data::Str("[^\"\\\\]*(?:\\\\.[^\"\\\\]*)*\"")),
    (Data::Str("Rt'''"), Data::Str("[^'\\\\]*(?:(?:\\\\.|'(?!''))[^'\\\\]*)*'''")),
    (Data::Str("Rt\"\"\""), Data::Str("[^\"\\\\]*(?:(?:\\\\.|\"(?!\"\"))[^\"\\\\]*)*\"\"\"")),
    (Data::Str("B'"), Data::Str("[^'\\\\]*(?:\\\\.[^'\\\\]*)*'")),
    (Data::Str("B\""), Data::Str("[^\"\\\\]*(?:\\\\.[^\"\\\\]*)*\"")),
    (Data::Str("B'''"), Data::Str("[^'\\\\]*(?:(?:\\\\.|'(?!''))[^'\\\\]*)*'''")),
    (Data::Str("B\"\"\""), Data::Str("[^\"\\\\]*(?:(?:\\\\.|\"(?!\"\"))[^\"\\\\]*)*\"\"\"")),
    (Data::Str("u'"), Data::Str("[^'\\\\]*(?:\\\\.[^'\\\\]*)*'")),
    (Data::Str("u\""), Data::Str("[^\"\\\\]*(?:\\\\.[^\"\\\\]*)*\"")),
    (Data::Str("u'''"), Data::Str("[^'\\\\]*(?:(?:\\\\.|'(?!''))[^'\\\\]*)*'''")),
    (Data::Str("u\"\"\""), Data::Str("[^\"\\\\]*(?:(?:\\\\.|\"(?!\"\"))[^\"\\\\]*)*\"\"\"")),
    (Data::Str("tr'"), Data::Str("[^'\\\\]*(?:\\\\.[^'\\\\]*)*'")),
    (Data::Str("tr\""), Data::Str("[^\"\\\\]*(?:\\\\.[^\"\\\\]*)*\"")),
    (Data::Str("tr'''"), Data::Str("[^'\\\\]*(?:(?:\\\\.|'(?!''))[^'\\\\]*)*'''")),
    (Data::Str("tr\"\"\""), Data::Str("[^\"\\\\]*(?:(?:\\\\.|\"(?!\"\"))[^\"\\\\]*)*\"\"\"")),
    (Data::Str("BR'"), Data::Str("[^'\\\\]*(?:\\\\.[^'\\\\]*)*'")),
    (Data::Str("BR\""), Data::Str("[^\"\\\\]*(?:\\\\.[^\"\\\\]*)*\"")),
    (Data::Str("BR'''"), Data::Str("[^'\\\\]*(?:(?:\\\\.|'(?!''))[^'\\\\]*)*'''")),
    (Data::Str("BR\"\"\""), Data::Str("[^\"\\\\]*(?:(?:\\\\.|\"(?!\"\"))[^\"\\\\]*)*\"\"\"")),
    (Data::Str("RB'"), Data::Str("[^'\\\\]*(?:\\\\.[^'\\\\]*)*'")),
    (Data::Str("RB\""), Data::Str("[^\"\\\\]*(?:\\\\.[^\"\\\\]*)*\"")),
    (Data::Str("RB'''"), Data::Str("[^'\\\\]*(?:(?:\\\\.|'(?!''))[^'\\\\]*)*'''")),
    (Data::Str("RB\"\"\""), Data::Str("[^\"\\\\]*(?:(?:\\\\.|\"(?!\"\"))[^\"\\\\]*)*\"\"\"")),
    (Data::Str("f'"), Data::Str("[^'\\\\]*(?:\\\\.[^'\\\\]*)*'")),
    (Data::Str("f\""), Data::Str("[^\"\\\\]*(?:\\\\.[^\"\\\\]*)*\"")),
    (Data::Str("f'''"), Data::Str("[^'\\\\]*(?:(?:\\\\.|'(?!''))[^'\\\\]*)*'''")),
    (Data::Str("f\"\"\""), Data::Str("[^\"\\\\]*(?:(?:\\\\.|\"(?!\"\"))[^\"\\\\]*)*\"\"\"")),
    (Data::Str("br'"), Data::Str("[^'\\\\]*(?:\\\\.[^'\\\\]*)*'")),
    (Data::Str("br\""), Data::Str("[^\"\\\\]*(?:\\\\.[^\"\\\\]*)*\"")),
    (Data::Str("br'''"), Data::Str("[^'\\\\]*(?:(?:\\\\.|'(?!''))[^'\\\\]*)*'''")),
    (Data::Str("br\"\"\""), Data::Str("[^\"\\\\]*(?:(?:\\\\.|\"(?!\"\"))[^\"\\\\]*)*\"\"\"")),
    (Data::Str("Rb'"), Data::Str("[^'\\\\]*(?:\\\\.[^'\\\\]*)*'")),
    (Data::Str("Rb\""), Data::Str("[^\"\\\\]*(?:\\\\.[^\"\\\\]*)*\"")),
    (Data::Str("Rb'''"), Data::Str("[^'\\\\]*(?:(?:\\\\.|'(?!''))[^'\\\\]*)*'''")),
    (Data::Str("Rb\"\"\""), Data::Str("[^\"\\\\]*(?:(?:\\\\.|\"(?!\"\"))[^\"\\\\]*)*\"\"\"")),
    (Data::Str("F'"), Data::Str("[^'\\\\]*(?:\\\\.[^'\\\\]*)*'")),
    (Data::Str("F\""), Data::Str("[^\"\\\\]*(?:\\\\.[^\"\\\\]*)*\"")),
    (Data::Str("F'''"), Data::Str("[^'\\\\]*(?:(?:\\\\.|'(?!''))[^'\\\\]*)*'''")),
    (Data::Str("F\"\"\""), Data::Str("[^\"\\\\]*(?:(?:\\\\.|\"(?!\"\"))[^\"\\\\]*)*\"\"\"")),
    (Data::Str("Rf'"), Data::Str("[^'\\\\]*(?:\\\\.[^'\\\\]*)*'")),
    (Data::Str("Rf\""), Data::Str("[^\"\\\\]*(?:\\\\.[^\"\\\\]*)*\"")),
    (Data::Str("Rf'''"), Data::Str("[^'\\\\]*(?:(?:\\\\.|'(?!''))[^'\\\\]*)*'''")),
    (Data::Str("Rf\"\"\""), Data::Str("[^\"\\\\]*(?:(?:\\\\.|\"(?!\"\"))[^\"\\\\]*)*\"\"\"")),
    (Data::Str("T'"), Data::Str("[^'\\\\]*(?:\\\\.[^'\\\\]*)*'")),
    (Data::Str("T\""), Data::Str("[^\"\\\\]*(?:\\\\.[^\"\\\\]*)*\"")),
    (Data::Str("T'''"), Data::Str("[^'\\\\]*(?:(?:\\\\.|'(?!''))[^'\\\\]*)*'''")),
    (Data::Str("T\"\"\""), Data::Str("[^\"\\\\]*(?:(?:\\\\.|\"(?!\"\"))[^\"\\\\]*)*\"\"\"")),
    (Data::Str("t'"), Data::Str("[^'\\\\]*(?:\\\\.[^'\\\\]*)*'")),
    (Data::Str("t\""), Data::Str("[^\"\\\\]*(?:\\\\.[^\"\\\\]*)*\"")),
    (Data::Str("t'''"), Data::Str("[^'\\\\]*(?:(?:\\\\.|'(?!''))[^'\\\\]*)*'''")),
    (Data::Str("t\"\"\""), Data::Str("[^\"\\\\]*(?:(?:\\\\.|\"(?!\"\"))[^\"\\\\]*)*\"\"\"")),
    (Data::Str("tR'"), Data::Str("[^'\\\\]*(?:\\\\.[^'\\\\]*)*'")),
    (Data::Str("tR\""), Data::Str("[^\"\\\\]*(?:\\\\.[^\"\\\\]*)*\"")),
    (Data::Str("tR'''"), Data::Str("[^'\\\\]*(?:(?:\\\\.|'(?!''))[^'\\\\]*)*'''")),
    (Data::Str("tR\"\"\""), Data::Str("[^\"\\\\]*(?:(?:\\\\.|\"(?!\"\"))[^\"\\\\]*)*\"\"\"")),
    (Data::Str("R'"), Data::Str("[^'\\\\]*(?:\\\\.[^'\\\\]*)*'")),
    (Data::Str("R\""), Data::Str("[^\"\\\\]*(?:\\\\.[^\"\\\\]*)*\"")),
    (Data::Str("R'''"), Data::Str("[^'\\\\]*(?:(?:\\\\.|'(?!''))[^'\\\\]*)*'''")),
    (Data::Str("R\"\"\""), Data::Str("[^\"\\\\]*(?:(?:\\\\.|\"(?!\"\"))[^\"\\\\]*)*\"\"\"")),
    (Data::Str("Fr'"), Data::Str("[^'\\\\]*(?:\\\\.[^'\\\\]*)*'")),
    (Data::Str("Fr\""), Data::Str("[^\"\\\\]*(?:\\\\.[^\"\\\\]*)*\"")),
    (Data::Str("Fr'''"), Data::Str("[^'\\\\]*(?:(?:\\\\.|'(?!''))[^'\\\\]*)*'''")),
    (Data::Str("Fr\"\"\""), Data::Str("[^\"\\\\]*(?:(?:\\\\.|\"(?!\"\"))[^\"\\\\]*)*\"\"\"")),
    (Data::Str("TR'"), Data::Str("[^'\\\\]*(?:\\\\.[^'\\\\]*)*'")),
    (Data::Str("TR\""), Data::Str("[^\"\\\\]*(?:\\\\.[^\"\\\\]*)*\"")),
    (Data::Str("TR'''"), Data::Str("[^'\\\\]*(?:(?:\\\\.|'(?!''))[^'\\\\]*)*'''")),
    (Data::Str("TR\"\"\""), Data::Str("[^\"\\\\]*(?:(?:\\\\.|\"(?!\"\"))[^\"\\\\]*)*\"\"\"")),
    (Data::Str("FR'"), Data::Str("[^'\\\\]*(?:\\\\.[^'\\\\]*)*'")),
    (Data::Str("FR\""), Data::Str("[^\"\\\\]*(?:\\\\.[^\"\\\\]*)*\"")),
    (Data::Str("FR'''"), Data::Str("[^'\\\\]*(?:(?:\\\\.|'(?!''))[^'\\\\]*)*'''")),
    (Data::Str("FR\"\"\""), Data::Str("[^\"\\\\]*(?:(?:\\\\.|\"(?!\"\"))[^\"\\\\]*)*\"\"\"")),
    (Data::Str("rF'"), Data::Str("[^'\\\\]*(?:\\\\.[^'\\\\]*)*'")),
    (Data::Str("rF\""), Data::Str("[^\"\\\\]*(?:\\\\.[^\"\\\\]*)*\"")),
    (Data::Str("rF'''"), Data::Str("[^'\\\\]*(?:(?:\\\\.|'(?!''))[^'\\\\]*)*'''")),
    (Data::Str("rF\"\"\""), Data::Str("[^\"\\\\]*(?:(?:\\\\.|\"(?!\"\"))[^\"\\\\]*)*\"\"\"")),
    (Data::Str("RF'"), Data::Str("[^'\\\\]*(?:\\\\.[^'\\\\]*)*'")),
    (Data::Str("RF\""), Data::Str("[^\"\\\\]*(?:\\\\.[^\"\\\\]*)*\"")),
    (Data::Str("RF'''"), Data::Str("[^'\\\\]*(?:(?:\\\\.|'(?!''))[^'\\\\]*)*'''")),
    (Data::Str("RF\"\"\""), Data::Str("[^\"\\\\]*(?:(?:\\\\.|\"(?!\"\"))[^\"\\\\]*)*\"\"\"")),
    (Data::Str("Tr'"), Data::Str("[^'\\\\]*(?:\\\\.[^'\\\\]*)*'")),
    (Data::Str("Tr\""), Data::Str("[^\"\\\\]*(?:\\\\.[^\"\\\\]*)*\"")),
    (Data::Str("Tr'''"), Data::Str("[^'\\\\]*(?:(?:\\\\.|'(?!''))[^'\\\\]*)*'''")),
    (Data::Str("Tr\"\"\""), Data::Str("[^\"\\\\]*(?:(?:\\\\.|\"(?!\"\"))[^\"\\\\]*)*\"\"\"")),
    (Data::Str("rT'"), Data::Str("[^'\\\\]*(?:\\\\.[^'\\\\]*)*'")),
    (Data::Str("rT\""), Data::Str("[^\"\\\\]*(?:\\\\.[^\"\\\\]*)*\"")),
    (Data::Str("rT'''"), Data::Str("[^'\\\\]*(?:(?:\\\\.|'(?!''))[^'\\\\]*)*'''")),
    (Data::Str("rT\"\"\""), Data::Str("[^\"\\\\]*(?:(?:\\\\.|\"(?!\"\"))[^\"\\\\]*)*\"\"\"")),
    (Data::Str("bR'"), Data::Str("[^'\\\\]*(?:\\\\.[^'\\\\]*)*'")),
    (Data::Str("bR\""), Data::Str("[^\"\\\\]*(?:\\\\.[^\"\\\\]*)*\"")),
    (Data::Str("bR'''"), Data::Str("[^'\\\\]*(?:(?:\\\\.|'(?!''))[^'\\\\]*)*'''")),
    (Data::Str("bR\"\"\""), Data::Str("[^\"\\\\]*(?:(?:\\\\.|\"(?!\"\"))[^\"\\\\]*)*\"\"\"")),
    (Data::Str("U'"), Data::Str("[^'\\\\]*(?:\\\\.[^'\\\\]*)*'")),
    (Data::Str("U\""), Data::Str("[^\"\\\\]*(?:\\\\.[^\"\\\\]*)*\"")),
    (Data::Str("U'''"), Data::Str("[^'\\\\]*(?:(?:\\\\.|'(?!''))[^'\\\\]*)*'''")),
    (Data::Str("U\"\"\""), Data::Str("[^\"\\\\]*(?:(?:\\\\.|\"(?!\"\"))[^\"\\\\]*)*\"\"\"")),
    (Data::Str("rf'"), Data::Str("[^'\\\\]*(?:\\\\.[^'\\\\]*)*'")),
    (Data::Str("rf\""), Data::Str("[^\"\\\\]*(?:\\\\.[^\"\\\\]*)*\"")),
    (Data::Str("rf'''"), Data::Str("[^'\\\\]*(?:(?:\\\\.|'(?!''))[^'\\\\]*)*'''")),
    (Data::Str("rf\"\"\""), Data::Str("[^\"\\\\]*(?:(?:\\\\.|\"(?!\"\"))[^\"\\\\]*)*\"\"\"")),
    (Data::Str("RT'"), Data::Str("[^'\\\\]*(?:\\\\.[^'\\\\]*)*'")),
    (Data::Str("RT\""), Data::Str("[^\"\\\\]*(?:\\\\.[^\"\\\\]*)*\"")),
    (Data::Str("RT'''"), Data::Str("[^'\\\\]*(?:(?:\\\\.|'(?!''))[^'\\\\]*)*'''")),
    (Data::Str("RT\"\"\""), Data::Str("[^\"\\\\]*(?:(?:\\\\.|\"(?!\"\"))[^\"\\\\]*)*\"\"\"")),
    (Data::Str("fR'"), Data::Str("[^'\\\\]*(?:\\\\.[^'\\\\]*)*'")),
    (Data::Str("fR\""), Data::Str("[^\"\\\\]*(?:\\\\.[^\"\\\\]*)*\"")),
    (Data::Str("fR'''"), Data::Str("[^'\\\\]*(?:(?:\\\\.|'(?!''))[^'\\\\]*)*'''")),
    (Data::Str("fR\"\"\""), Data::Str("[^\"\\\\]*(?:(?:\\\\.|\"(?!\"\"))[^\"\\\\]*)*\"\"\"")),
    (Data::Str("r'"), Data::Str("[^'\\\\]*(?:\\\\.[^'\\\\]*)*'")),
    (Data::Str("r\""), Data::Str("[^\"\\\\]*(?:\\\\.[^\"\\\\]*)*\"")),
    (Data::Str("r'''"), Data::Str("[^'\\\\]*(?:(?:\\\\.|'(?!''))[^'\\\\]*)*'''")),
    (Data::Str("r\"\"\""), Data::Str("[^\"\\\\]*(?:(?:\\\\.|\"(?!\"\"))[^\"\\\\]*)*\"\"\"")),
    (Data::Str("fr'"), Data::Str("[^'\\\\]*(?:\\\\.[^'\\\\]*)*'")),
    (Data::Str("fr\""), Data::Str("[^\"\\\\]*(?:\\\\.[^\"\\\\]*)*\"")),
    (Data::Str("fr'''"), Data::Str("[^'\\\\]*(?:(?:\\\\.|'(?!''))[^'\\\\]*)*'''")),
    (Data::Str("fr\"\"\""), Data::Str("[^\"\\\\]*(?:(?:\\\\.|\"(?!\"\"))[^\"\\\\]*)*\"\"\"")),
    (Data::Str("rb'"), Data::Str("[^'\\\\]*(?:\\\\.[^'\\\\]*)*'")),
    (Data::Str("rb\""), Data::Str("[^\"\\\\]*(?:\\\\.[^\"\\\\]*)*\"")),
    (Data::Str("rb'''"), Data::Str("[^'\\\\]*(?:(?:\\\\.|'(?!''))[^'\\\\]*)*'''")),
    (Data::Str("rb\"\"\""), Data::Str("[^\"\\\\]*(?:(?:\\\\.|\"(?!\"\"))[^\"\\\\]*)*\"\"\"")),
    (Data::Str("b'"), Data::Str("[^'\\\\]*(?:\\\\.[^'\\\\]*)*'")),
    (Data::Str("b\""), Data::Str("[^\"\\\\]*(?:\\\\.[^\"\\\\]*)*\"")),
    (Data::Str("b'''"), Data::Str("[^'\\\\]*(?:(?:\\\\.|'(?!''))[^'\\\\]*)*'''")),
    (Data::Str("b\"\"\""), Data::Str("[^\"\\\\]*(?:(?:\\\\.|\"(?!\"\"))[^\"\\\\]*)*\"\"\"")),
]);

/// The members of `single_quoted` and `triple_quoted`.
static SINGLE_QUOTED: Data = Data::List(&[
    Data::Str("\""),
    Data::Str("'"),
    Data::Str("B\""),
    Data::Str("B'"),
    Data::Str("BR\""),
    Data::Str("BR'"),
    Data::Str("Br\""),
    Data::Str("Br'"),
    Data::Str("F\""),
    Data::Str("F'"),
    Data::Str("FR\""),
    Data::Str("FR'"),
    Data::Str("Fr\""),
    Data::Str("Fr'"),
    Data::Str("R\""),
    Data::Str("R'"),
    Data::Str("RB\""),
    Data::Str("RB'"),
    Data::Str("RF\""),
    Data::Str("RF'"),
    Data::Str("RT\""),
    Data::Str("RT'"),
    Data::Str("Rb\""),
    Data::Str("Rb'"),
    Data::Str("Rf\""),
    Data::Str("Rf'"),
    Data::Str("Rt\""),
    Data::Str("Rt'"),
    Data::Str("T\""),
    Data::Str("T'"),
    Data::Str("TR\""),
    Data::Str("TR'"),
    Data::Str("Tr\""),
    Data::Str("Tr'"),
    Data::Str("U\""),
    Data::Str("U'"),
    Data::Str("b\""),
    Data::Str("b'"),
    Data::Str("bR\""),
    Data::Str("bR'"),
    Data::Str("br\""),
    Data::Str("br'"),
    Data::Str("f\""),
    Data::Str("f'"),
    Data::Str("fR\""),
    Data::Str("fR'"),
    Data::Str("fr\""),
    Data::Str("fr'"),
    Data::Str("r\""),
    Data::Str("r'"),
    Data::Str("rB\""),
    Data::Str("rB'"),
    Data::Str("rF\""),
    Data::Str("rF'"),
    Data::Str("rT\""),
    Data::Str("rT'"),
    Data::Str("rb\""),
    Data::Str("rb'"),
    Data::Str("rf\""),
    Data::Str("rf'"),
    Data::Str("rt\""),
    Data::Str("rt'"),
    Data::Str("t\""),
    Data::Str("t'"),
    Data::Str("tR\""),
    Data::Str("tR'"),
    Data::Str("tr\""),
    Data::Str("tr'"),
    Data::Str("u\""),
    Data::Str("u'"),
]);
static TRIPLE_QUOTED: Data = Data::List(&[
    Data::Str("\"\"\""),
    Data::Str("'''"),
    Data::Str("B\"\"\""),
    Data::Str("B'''"),
    Data::Str("BR\"\"\""),
    Data::Str("BR'''"),
    Data::Str("Br\"\"\""),
    Data::Str("Br'''"),
    Data::Str("F\"\"\""),
    Data::Str("F'''"),
    Data::Str("FR\"\"\""),
    Data::Str("FR'''"),
    Data::Str("Fr\"\"\""),
    Data::Str("Fr'''"),
    Data::Str("R\"\"\""),
    Data::Str("R'''"),
    Data::Str("RB\"\"\""),
    Data::Str("RB'''"),
    Data::Str("RF\"\"\""),
    Data::Str("RF'''"),
    Data::Str("RT\"\"\""),
    Data::Str("RT'''"),
    Data::Str("Rb\"\"\""),
    Data::Str("Rb'''"),
    Data::Str("Rf\"\"\""),
    Data::Str("Rf'''"),
    Data::Str("Rt\"\"\""),
    Data::Str("Rt'''"),
    Data::Str("T\"\"\""),
    Data::Str("T'''"),
    Data::Str("TR\"\"\""),
    Data::Str("TR'''"),
    Data::Str("Tr\"\"\""),
    Data::Str("Tr'''"),
    Data::Str("U\"\"\""),
    Data::Str("U'''"),
    Data::Str("b\"\"\""),
    Data::Str("b'''"),
    Data::Str("bR\"\"\""),
    Data::Str("bR'''"),
    Data::Str("br\"\"\""),
    Data::Str("br'''"),
    Data::Str("f\"\"\""),
    Data::Str("f'''"),
    Data::Str("fR\"\"\""),
    Data::Str("fR'''"),
    Data::Str("fr\"\"\""),
    Data::Str("fr'''"),
    Data::Str("r\"\"\""),
    Data::Str("r'''"),
    Data::Str("rB\"\"\""),
    Data::Str("rB'''"),
    Data::Str("rF\"\"\""),
    Data::Str("rF'''"),
    Data::Str("rT\"\"\""),
    Data::Str("rT'''"),
    Data::Str("rb\"\"\""),
    Data::Str("rb'''"),
    Data::Str("rf\"\"\""),
    Data::Str("rf'''"),
    Data::Str("rt\"\"\""),
    Data::Str("rt'''"),
    Data::Str("t\"\"\""),
    Data::Str("t'''"),
    Data::Str("tR\"\"\""),
    Data::Str("tR'''"),
    Data::Str("tr\"\"\""),
    Data::Str("tr'''"),
    Data::Str("u\"\"\""),
    Data::Str("u'''"),
]);

/// `__credits__`.
const CREDITS: &str = "GvR, ESR, Tim Peters, Thomas Wouters, Fred Drake, Skip Montanaro, Raymond Hettinger, Trent Nelson, Michael Foord";

/// The names `__all__` adds to `token.__all__`.
const ALL: [&str; 7] = ["tokenize", "generate_tokens", "detect_encoding", "untokenize", "TokenInfo", "open", "TokenError"];

/// Builds `tokenize` in `target`.
fn exec(vm: &mut VmThread, target: &PortModule<'_>) -> PyResult<()> {
    let namespace = target.namespace;
    reserve(vm, namespace, &ORDER)?;
    let author = string::from_str(&mut vm.rt, "Ka-Ping Yee <ping@lfw.org>")?;
    bind(vm, namespace, "__author__", author)?;
    let credits = string::from_str(&mut vm.rt, CREDITS)?;
    bind(vm, namespace, "__credits__", credits)?;
    // from builtins import open as _builtin_open
    let open = builtin(vm, "open")?;
    bind(vm, namespace, "_builtin_open", open)?;
    // from codecs import lookup, BOM_UTF8
    let codecs = import(vm, "codecs")?;
    for name in ["lookup", "BOM_UTF8"] {
        let value = attr(vm, codecs, name)?;
        bind(vm, namespace, name, value)?;
    }
    for name in ["collections", "functools"] {
        let module = import(vm, name)?;
        bind(vm, namespace, name, module)?;
    }
    // from io import TextIOWrapper
    let io = import(vm, "io")?;
    let wrapper = attr(vm, io, "TextIOWrapper")?;
    bind(vm, namespace, "TextIOWrapper", wrapper)?;
    // import itertools as _itertools; import re; import sys
    let itertools = import(vm, "itertools")?;
    bind(vm, namespace, "_itertools", itertools)?;
    let re = import(vm, "re")?;
    bind(vm, namespace, "re", re)?;
    let sys = import(vm, "sys")?;
    bind(vm, namespace, "sys", sys)?;
    // from token import *; from token import EXACT_TOKEN_TYPES
    let token = import(vm, "token")?;
    star(vm, namespace, token)?;
    let exact = attr(vm, token, "EXACT_TOKEN_TYPES")?;
    bind(vm, namespace, "EXACT_TOKEN_TYPES", exact)?;
    // import _tokenize
    let native = import(vm, "_tokenize")?;
    bind(vm, namespace, "_tokenize", native)?;
    // cookie_re = re.compile(br'...', re.ASCII); blank_re = re.compile(br'...', re.ASCII)
    let compile = attr(vm, re, "compile")?;
    let ascii = attr(vm, re, "ASCII")?;
    for (name, pattern) in [
        ("cookie_re", &br"^[ \t\f]*#.*?coding[:=][ \t]*([-\w.]+)"[..]),
        ("blank_re", &br"^[ \t\f]*(?:[#\r\n]|$)"[..]),
    ] {
        let pattern = objects::bytes::from_bytes(&mut vm.rt, pattern)?;
        let compiled = call(vm, compile, &[pattern, ascii])?;
        bind(vm, namespace, name, compiled)?;
    }
    // import token; __all__ = token.__all__ + [...]; del token
    let token_all = attr(vm, token, "__all__")?;
    let tail = str_list(vm, &ALL)?;
    let tail = tail.value(&vm.rt);
    let all = number::binary_op(&mut vm.rt, number::BinOp::Add, token_all, tail)?;
    bind(vm, namespace, "__all__", all)?;
    for (name, pattern) in PATTERNS {
        let value = string::from_str(&mut vm.rt, pattern)?;
        bind(vm, namespace, name, value)?;
    }
    let endpats = build(vm, &ENDPATS)?;
    bind(vm, namespace, "endpats", endpats)?;
    for (name, items) in [("single_quoted", &SINGLE_QUOTED), ("triple_quoted", &TRIPLE_QUOTED)] {
        let items = build(vm, items)?;
        let made = set::new(&mut vm.rt)?;
        let target_set = Gc::<set::Set>::downcast(made).expect("a new set");
        set::update(&mut vm.rt, target_set, items)?;
        bind(vm, namespace, name, made)?;
    }
    bind(vm, namespace, "tabsize", Value::int(8).expect("a small int"))?;
    members::instantiate(vm, target, &members::TOKENIZE_)?;
    // if __name__ == "__main__": _main()
    let name = lookup(vm, namespace, "__name__")?.unwrap_or(Value::NONE);
    let main_name = string::from_str(&mut vm.rt, "__main__")?;
    if objects::compare::eq(&mut vm.rt, name, main_name)? {
        let main = lookup(vm, namespace, "_main")?.expect("a member");
        call(vm, main, &[])?;
    }
    Ok(())
}
