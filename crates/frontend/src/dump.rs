//! Canonical text dumps of tokens, AST and symbol tables.
//!
//! These are the Rust half of the front end's test oracle: for every source
//! file, `dump(kind, bytes)` must equal the stdout of
//! `python3.14 corpus/oracles/dump.py --kind <kind> FILE` byte for byte. The
//! grammar of each format is in `docs/contracts/frontend.md`.

mod tree;

use std::borrow::Cow;
use std::fmt::{self, Display, Write};

use crate::ast::{Ast, Mode, PyStr};
use crate::scope::{ScopeId, SymbolFlags, SymbolTable};
use crate::token::{LineIndex, Position, Token, TokenKind};
use crate::{SyntaxError, lex, parse, symtable};

/// Which dump to produce; the names are the `--kind` / `--dump=` values.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DumpKind {
    /// `tokens`: kind and code-point span per token of a source that parses.
    Tokens,
    /// `ast`: every node and field, no positions.
    Ast,
    /// `ast-pos`: as `ast`, with positions on every node that has them.
    AstPos,
    /// `sym`: scopes, their parameters and their symbols' flags.
    Sym,
}

impl DumpKind {
    /// Every kind.
    pub const ALL: [Self; 4] = [Self::Tokens, Self::Ast, Self::AstPos, Self::Sym];

    /// Command-line spelling.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Tokens => "tokens",
            Self::Ast => "ast",
            Self::AstPos => "ast-pos",
            Self::Sym => "sym",
        }
    }

    /// Kind spelled `name` on the command line.
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|kind| kind.name() == name)
    }
}

/// Whether the AST dump carries node positions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Positions {
    /// Omit positions (`ast`).
    Hidden,
    /// Append ` @line:col-end_line:end_col` to positioned nodes (`ast-pos`).
    Shown,
}

/// Run the front end on file bytes and print the dump, or the one-line
/// `SyntaxError line=<n>` the contract prescribes for a rejected source.
pub fn dump(kind: DumpKind, raw: &[u8]) -> String {
    render(kind, raw).unwrap_or_else(|error| format!("SyntaxError line={}\n", error.line))
}

fn render(kind: DumpKind, raw: &[u8]) -> Result<String, SyntaxError> {
    let src: Cow<'_, str> = lex::decode(raw)?;
    Ok(match kind {
        DumpKind::Tokens => {
            // Token streams are compared only for sources that parse; a rejected
            // source reports the parser's line, as the `ast` kinds do.
            parse::parse(&src, Mode::Module)?;
            write_tokens(&src, &lex::tokenize(&src)?)
        }
        DumpKind::Ast => write_ast(&parse::parse(&src, Mode::Module)?, Positions::Hidden),
        DumpKind::AstPos => write_ast(&parse::parse(&src, Mode::Module)?, Positions::Shown),
        DumpKind::Sym => {
            let mut ast = parse::parse(&src, Mode::Module)?;
            let table = symtable::build(&mut ast)?;
            write_symtable(&ast, &table)
        }
    })
}

/// The `tokens` dump of `tokens` lexed from the decoded source `src`.
pub fn write_tokens(src: &str, tokens: &[Token]) -> String {
    let lines = LineIndex::new(src);
    let eof = lines.tokenize_eof();
    let mut out = Out::default();
    let mut cursor_offset = 0;
    let mut cursor = Position { line: 1, col: 0 };
    let mut position = |offset: u32| {
        let line = lines.line(offset);
        if line == cursor.line && offset >= cursor_offset {
            cursor.col += src[cursor_offset as usize..offset as usize].chars().count() as u32;
        } else {
            cursor = lines.char_position(src, offset);
        }
        cursor_offset = offset;
        cursor
    };
    for token in tokens {
        let at_eof = token.span.lo as usize == src.len();
        let (start, end) =
            if at_eof && matches!(token.kind, TokenKind::Dedent | TokenKind::EndMarker) {
                (eof, eof)
            } else if token.kind == TokenKind::Newline && !token.span.is_empty() {
                // The span is the `\n`; tokenize ends it on its own line, one column on,
                // where converting `hi` would give column 0 of the next line.
                let start = position(token.span.lo);
                (
                    start,
                    Position {
                        line: start.line,
                        col: start.col + 1,
                    },
                )
            } else {
                (position(token.span.lo), position(token.span.hi))
            };
        out.line(
            0,
            format_args!(
                "{} {}:{}-{}:{}",
                token.kind.name(),
                start.line,
                start.col,
                end.line,
                end.col
            ),
        );
    }
    out.text
}

/// The `ast` or `ast-pos` dump of a parsed tree.
pub fn write_ast(ast: &Ast, positions: Positions) -> String {
    tree::write(ast, positions)
}

/// The `sym` dump of the symbol table built for `ast`.
pub fn write_symtable(ast: &Ast, table: &SymbolTable) -> String {
    let mut out = Out::default();
    write_scope(&mut out, ast, table, ScopeId::MODULE, 0);
    out.text
}

fn write_scope(out: &mut Out, ast: &Ast, table: &SymbolTable, id: ScopeId, depth: usize) {
    let scope = &table[id];
    out.line(
        depth,
        format_args!(
            "scope {} {} line={} nested={}",
            scope.kind.name(),
            Quoted::text(&ast[scope.name]),
            scope.lineno,
            u8::from(scope.nested),
        ),
    );
    let mut varnames = String::from("varnames");
    for &name in &scope.varnames {
        // Writing into a String cannot fail.
        let _ = write!(varnames, " {}", Quoted::text(&ast[name]));
    }
    out.line(depth + 1, format_args!("{varnames}"));
    let mut symbols: Vec<_> = scope.symbols().iter().collect();
    symbols.sort_unstable_by(|a, b| ast[a.name].cmp(&ast[b.name]));
    for symbol in symbols {
        out.line(
            depth + 1,
            format_args!(
                "sym {} {} {}",
                Quoted::text(&ast[symbol.name]),
                symbol.scope.name(),
                FlagNames(symbol.flags)
            ),
        );
    }
    for &child in &scope.children {
        write_scope(out, ast, table, child, depth + 1);
    }
}

/// `DEF_LOCAL|USE`-style flag list; `-` when empty, unknown bits as hex.
struct FlagNames(SymbolFlags);

impl Display for FlagNames {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut known = 0;
        let mut separator = "";
        for &(flag, name) in SymbolFlags::NAMED {
            known |= flag.bits();
            if self.0.contains(flag) {
                write!(f, "{separator}{name}")?;
                separator = "|";
            }
        }
        let unknown = self.0.bits() & !known;
        if unknown != 0 {
            write!(f, "{separator}{unknown:#x}")?;
            separator = "|";
        }
        if separator.is_empty() {
            f.write_str("-")
        } else {
            Ok(())
        }
    }
}

/// A string printed in the dumps' quoting: `"`, printable ASCII literal
/// except `"` → `\"` and `\` → `\\`, anything else `\u{hex}`.
enum Quoted<'a> {
    Str(PyStr<'a>),
    Bytes(&'a [u8]),
}

impl<'a> Quoted<'a> {
    const fn text(text: &'a str) -> Self {
        Self::Str(PyStr::new(text))
    }
}

impl Display for Quoted<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_char('"')?;
        match *self {
            Self::Str(text) => text
                .code_points()
                .try_for_each(|unit| write_unit(f, unit))?,
            Self::Bytes(bytes) => bytes
                .iter()
                .try_for_each(|&unit| write_unit(f, u32::from(unit)))?,
        }
        f.write_char('"')
    }
}

fn write_unit(f: &mut fmt::Formatter<'_>, unit: u32) -> fmt::Result {
    match unit {
        0x22 => f.write_str("\\\""),
        0x5c => f.write_str("\\\\"),
        0x20..=0x7e => f.write_char(char::from(unit as u8)),
        _ => write!(f, "\\u{{{unit:x}}}"),
    }
}

/// Line-oriented output with two-space indentation per depth.
#[derive(Default)]
struct Out {
    text: String,
}

impl Out {
    fn line(&mut self, depth: usize, content: fmt::Arguments<'_>) {
        for _ in 0..depth {
            self.text.push_str("  ");
        }
        // Writing into a String cannot fail.
        let _ = self.text.write_fmt(content);
        self.text.push('\n');
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ast::{PyString, Stmt};
    use crate::scope::{Scope, ScopeKey, ScopeKind, SymbolScope};
    use crate::token::{Keyword, Span};

    #[test]
    fn quoting_needs_no_unicode_tables() {
        let mut text = PyString::new();
        text.push_str("a\"\\ \né");
        text.push_code_point(0xd800);
        let escaped = |hex: &str| format!("\\u{{{hex}}}");
        let expected = format!(
            r#""a\"\\ {}{}{}""#,
            escaped("a"),
            escaped("e9"),
            escaped("d800")
        );
        assert_eq!(Quoted::Str(text.as_py_str()).to_string(), expected);
        let expected = format!(r#""{}~{}{}""#, escaped("0"), escaped("7f"), escaped("ff"));
        assert_eq!(Quoted::Bytes(&[0, b'~', 0x7f, 0xff]).to_string(), expected);
        assert_eq!(Quoted::text("").to_string(), r#""""#);
    }

    #[test]
    fn tokens_at_eof_follow_tokenize() {
        let src = "x";
        let tokens = [
            Token {
                kind: TokenKind::Name,
                keyword: None,
                span: Span::new(0, 1),
            },
            Token {
                kind: TokenKind::Newline,
                keyword: None,
                span: Span::empty(1),
            },
            Token {
                kind: TokenKind::EndMarker,
                keyword: None,
                span: Span::empty(1),
            },
        ];
        assert_eq!(
            write_tokens(src, &tokens),
            "NAME 1:0-1:1\nNEWLINE 1:1-1:1\nENDMARKER 2:0-2:0\n"
        );
        let empty = [Token {
            kind: TokenKind::EndMarker,
            keyword: None,
            span: Span::empty(0),
        }];
        assert_eq!(write_tokens("", &empty), "ENDMARKER 1:0-1:0\n");
    }

    /// Expected output pasted from `dump.py --kind tokens` for `x = 1⏎if y:⏎    z⏎`.
    const NEWLINE_TOKENS: &str = "\
NAME 1:0-1:1
EQUAL 1:2-1:3
NUMBER 1:4-1:5
NEWLINE 1:5-1:6
NAME 2:0-2:2
NAME 2:3-2:4
COLON 2:4-2:5
NEWLINE 2:5-2:6
INDENT 3:0-3:4
NAME 3:4-3:5
NEWLINE 3:5-3:6
DEDENT 4:0-4:0
ENDMARKER 4:0-4:0
";

    #[test]
    fn newline_tokens_end_on_their_own_line() {
        let src = "x = 1\nif y:\n    z\n";
        let token = |kind, lo, hi| Token {
            kind,
            keyword: None,
            span: Span::new(lo, hi),
        };
        let tokens = [
            token(TokenKind::Name, 0, 1),
            token(TokenKind::Equal, 2, 3),
            token(TokenKind::Number, 4, 5),
            token(TokenKind::Newline, 5, 6),
            Token {
                kind: TokenKind::Name,
                keyword: Some(Keyword::If),
                span: Span::new(6, 8),
            },
            token(TokenKind::Name, 9, 10),
            token(TokenKind::Colon, 10, 11),
            token(TokenKind::Newline, 11, 12),
            token(TokenKind::Indent, 12, 16),
            token(TokenKind::Name, 16, 17),
            token(TokenKind::Newline, 17, 18),
            token(TokenKind::Dedent, 18, 18),
            token(TokenKind::EndMarker, 18, 18),
        ];
        assert_eq!(write_tokens(src, &tokens), NEWLINE_TOKENS);
    }

    /// `\n`, `\r\n` and a lone `\r` all decode to `\n`; the oracle prints the same dump for each.
    #[test]
    fn every_line_terminator_dumps_like_the_oracle() {
        let sources: [&[u8]; 3] = [
            b"x = 1\nif y:\n    z\n",
            b"x = 1\r\nif y:\r\n    z\r\n",
            b"x = 1\rif y:\r    z\r",
        ];
        for raw in sources {
            assert_eq!(dump(DumpKind::Tokens, raw), NEWLINE_TOKENS, "{raw:?}");
        }
        // Oracle: `x = 1⏎yé` without a final newline.
        let expected = "\
NAME 1:0-1:1
EQUAL 1:2-1:3
NUMBER 1:4-1:5
NEWLINE 1:5-1:6
NAME 2:0-2:2
NEWLINE 2:2-2:2
ENDMARKER 3:0-3:0
";
        assert_eq!(dump(DumpKind::Tokens, "x = 1\nyé".as_bytes()), expected);
    }

    #[test]
    fn token_columns_count_code_points() {
        let src = "é=1\n";
        let tokens = [
            Token {
                kind: TokenKind::Name,
                keyword: None,
                span: Span::new(0, 2),
            },
            Token {
                kind: TokenKind::Equal,
                keyword: None,
                span: Span::new(2, 3),
            },
        ];
        assert_eq!(write_tokens(src, &tokens), "NAME 1:0-1:1\nEQUAL 1:1-1:2\n");
    }

    #[test]
    fn token_columns_handle_multiline_and_out_of_order_spans() {
        let src = "éx\n😀z";
        let token = |lo, hi| Token {
            kind: TokenKind::Name,
            keyword: None,
            span: Span::new(lo, hi),
        };
        assert_eq!(
            write_tokens(src, &[token(0, 9), token(4, 8), token(2, 3)]),
            "NAME 1:0-2:2\nNAME 2:0-2:1\nNAME 1:1-1:2\n"
        );
    }

    #[test]
    fn symtable_dump_sorts_symbols_and_nests_children() {
        let mut ast = Ast::new("");
        let (top, f, x, b_upper) = (
            ast.intern("top"),
            ast.intern("f"),
            ast.intern("x"),
            ast.intern("B"),
        );
        let def = ast.new_stmt(Stmt::Pass, Span::empty(0));
        let mut table = SymbolTable::default();
        let module = table.add(
            ScopeKey::Module,
            Scope::new(ScopeKind::Module, top, 0, None),
        );
        table[module].entry(f).flags = SymbolFlags::DEF_LOCAL;
        table[module].entry(f).scope = SymbolScope::Local;
        table[module].entry(b_upper).scope = SymbolScope::GlobalImplicit;
        let mut function = Scope::new(ScopeKind::Function, f, 1, Some(module));
        function.varnames.push(x);
        function.entry(x).flags = SymbolFlags::DEF_PARAM | SymbolFlags::USE;
        function.entry(x).scope = SymbolScope::Cell;
        let function = table.add(ScopeKey::Function(def), function);
        table[module].children.push(function);
        let expected = "\
scope module \"top\" line=0 nested=0
  varnames
  sym \"B\" GLOBAL_IMPLICIT -
  sym \"f\" LOCAL DEF_LOCAL
  scope function \"f\" line=1 nested=0
    varnames \"x\"
    sym \"x\" CELL DEF_PARAM|USE
";
        assert_eq!(write_symtable(&ast, &table), expected);
    }

    #[test]
    fn kind_names_round_trip() {
        for kind in DumpKind::ALL {
            assert_eq!(DumpKind::from_name(kind.name()), Some(kind));
        }
        assert_eq!(DumpKind::from_name("ast_pos"), None);
    }
}
