//! Tokens produced by the lexer and consumed by the parser.
//!
//! The lexer turns the whole source into an arena-backed token vector ending in exactly one
//! [`TokenKind::Eof`]; the parser walks that vector by index, so speculative parses
//! (generic arrows, generic calls) checkpoint and rewind by saving the index.
//!
//! # Conventions every lexer and parser follows
//!
//! - **Contextual keywords are identifiers.** Only the words `ECMAScript` reserves in
//!   strict code (plus `await`, `yield` and `enum`) get their own [`TokenKind`]
//!   variant. `let`, `static`, `async`, `of`, `from`, `as`, `get`, `set`, `type`,
//!   `namespace`, `declare`, `readonly`, … arrive as [`TokenKind::Ident`], so variables
//!   with those names keep working; the parser recognizes them with
//!   [`TokenKind::is_ident_named`] (see [`CONTEXTUAL_KEYWORDS`]).
//! - **Every `>` is its own [`TokenKind::Gt`].** The lexer never produces
//!   [`TokenKind::GtEq`], [`TokenKind::Shr`], [`TokenKind::UShr`],
//!   [`TokenKind::ShrEq`] or [`TokenKind::UShrEq`]: the type-argument parser must be
//!   able to close `Array<Array<number>>` one `>` at a time. In operator position the
//!   parser calls [`glue_greater`], which fuses adjacent `>`/`=` tokens back into the
//!   compound operator (the scheme the `TypeScript` compiler's scanner uses).
//! - **Regular expressions** are recognized by the lexer from the previous significant
//!   token ([`TokenKind::allows_regex_after`]).
//! - **Template literals** are split at `${`/`}` into [`TokenKind::TemplateHead`],
//!   [`TokenKind::TemplateMiddle`] and [`TokenKind::TemplateTail`] pieces (or one
//!   [`TokenKind::TemplateNoSub`]), with the substitution expressions' tokens in between.
//! - **JSX** (`.tsx`, `.jsx` and `.js` files) is lexed whole where an expression may start:
//!   an element arrives as [`TokenKind::JsxTagStart`], [`TokenKind::JsxName`]s, `.`, `=`,
//!   attribute strings ([`TokenKind::Str`]), `/`, `>`, [`TokenKind::JsxText`] children,
//!   and the ordinary tokens of each `{…}` expression container between `{` and `}`.

use std::fmt;

use frontend::ast::PyString;

/// A half-open byte range of the source plus the position of its first character.
///
/// `start`/`end` are byte offsets into the UTF-8 source. `line` and `col` locate
/// `start` and are both 1-based; `col` counts `char`s from the start of the line.
/// [`Span::default`] (all zero) marks a node the parser synthesized without source text.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Span {
    /// Byte offset of the first byte.
    pub start: u32,
    /// Byte offset one past the last byte.
    pub end: u32,
    /// 1-based line of `start`.
    pub line: u32,
    /// 1-based column of `start`, in `char`s.
    pub col: u32,
}

impl Span {
    /// A span from its four parts.
    pub const fn new(start: u32, end: u32, line: u32, col: u32) -> Self {
        Self {
            start,
            end,
            line,
            col,
        }
    }

    /// The span from the start of `self` to the end of `last` (`last` must not start
    /// before `self`); line and column stay those of `self`.
    pub const fn to(self, last: Self) -> Self {
        Self {
            start: self.start,
            end: last.end,
            line: self.line,
            col: self.col,
        }
    }
}

/// A UTF-8 string that can additionally contain encoded lone surrogate code points.
/// Source strings and arena-stored literal values have the same representation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Literal<'a>(&'a [u8]);

impl<'a> Literal<'a> {
    /// A literal borrowed directly from UTF-8 source.
    pub const fn text(text: &'a str) -> Self {
        Self(text.as_bytes())
    }

    /// `bytes` came from the lexer literal builder (UTF-8 with lone surrogates).
    pub(crate) const fn decoded(bytes: &'a [u8]) -> Self {
        Self(bytes)
    }

    /// The literal as UTF-8, unless it contains a lone surrogate.
    pub fn as_str(self) -> Option<&'a str> {
        std::str::from_utf8(self.0).ok()
    }

    /// Whether the literal has no code points.
    pub const fn is_empty(self) -> bool {
        self.0.is_empty()
    }

    /// Materializes an owned literal when emitting a code constant.
    pub(crate) fn to_py_string(self) -> PyString {
        if let Some(text) = self.as_str() {
            return PyString::from_utf8(text.to_owned());
        }
        let mut out = PyString::new();
        self.append_to(&mut out);
        out
    }

    pub(crate) fn append_to(self, out: &mut PyString) {
        let mut rest = self.0;
        loop {
            match std::str::from_utf8(rest) {
                Ok(text) => { out.push_str(text); break; }
                Err(error) => {
                    let (valid, next) = rest.split_at(error.valid_up_to());
                    out.push_str(std::str::from_utf8(valid).expect("validated prefix"));
                    // The lexer encodes lone surrogates in the usual three UTF-8 bytes.
                    let value = u32::from(next[0] & 15) << 12
                        | u32::from(next[1] & 63) << 6
                        | u32::from(next[2] & 63);
                    out.push_code_point(value);
                    rest = &next[3..];
                }
            }
        }
    }
}

/// One lexed token.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Token<'a> {
    /// What the token is, with its decoded payload.
    pub kind: TokenKind<'a>,
    /// Where the token's source text lies.
    pub span: Span,
    /// Whether a line terminator (including one inside a multi-line comment)
    /// separates this token from the previous one; drives automatic semicolon
    /// insertion and the `[no LineTerminator here]` restrictions.
    pub has_newline_before: bool,
}

/// One piece of a template literal between backticks, `${` and `}`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TemplateChunk<'a> {
    /// The cooked value with escapes processed, or `None` when the chunk contains an
    /// escape that is invalid in a template (legal only in tagged templates, where the
    /// tag receives `undefined` for it). Surrogate escapes such as `\uD800` are kept as
    /// code points; an escaped surrogate pair becomes one astral code point.
    pub cooked: Option<Literal<'a>>,
    /// The raw source text between the delimiters, with `\r\n` and `\r` normalized
    /// to `\n` (what `String.raw` and `strings.raw` expose).
    pub raw: &'a str,
}

/// The two slices of a regex literal. Like template chunks, this less common
/// payload is arena-backed so it does not determine the size of every token.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RegexLiteral<'a> {
    /// The source text between the slashes, verbatim.
    pub pattern: &'a str,
    /// The flag letters after the closing slash, verbatim.
    pub flags: &'a str,
}

/// The kind of a [`Token`] together with its decoded payload.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum TokenKind<'a> {
    // ── Literals ────────────────────────────────────────────────────────────
    /// A numeric literal whose value is an integer in `0..=2^53 - 1`
    /// (`Number.MAX_SAFE_INTEGER`), whatever its spelling: `42`, `0x2a`, `0b101`,
    /// `0o17`, `1_000`, `1.0`, `1e3` all lex as `Int`. Exact, so codegen can emit
    /// `LOAD_SMALLINT` / `Constant::Int` without float rounding.
    Int(i64),
    /// Any other numeric literal (fractional, or beyond the safe-integer range),
    /// rounded to the nearest `f64` as `ECMAScript` specifies.
    Float(f64),
    /// A `BigInt` literal: its digits with numeric separators and the trailing `n`
    /// removed, keeping any radix prefix (`123n` → `"123"`, `0xFF_FFn` → `"0xFFFF"`).
    BigInt(&'a str),
    /// A string literal's value with escapes processed (lone surrogates allowed,
    /// escaped surrogate pairs combined).
    Str(Literal<'a>),
    /// A whole template literal without substitutions: `` `text` ``.
    TemplateNoSub(&'a TemplateChunk<'a>),
    /// The first piece of a template literal, from `` ` `` up to the first `${`.
    TemplateHead(&'a TemplateChunk<'a>),
    /// A piece between a substitution's `}` and the next `${`.
    TemplateMiddle(&'a TemplateChunk<'a>),
    /// The last piece, from a substitution's `}` to the closing `` ` ``.
    TemplateTail(&'a TemplateChunk<'a>),
    /// A regular expression literal `/pattern/flags`.
    Regex(&'a RegexLiteral<'a>),

    // ── Names ───────────────────────────────────────────────────────────────
    /// An identifier, with `\u` escapes decoded. Also every contextual keyword.
    Ident(&'a str),
    /// A private name `#name`; the payload omits the `#`.
    PrivateIdent(&'a str),

    // ── Reserved words ──────────────────────────────────────────────────────
    /// `await`
    Await,
    /// `break`
    Break,
    /// `case`
    Case,
    /// `catch`
    Catch,
    /// `class`
    Class,
    /// `const`
    Const,
    /// `continue`
    Continue,
    /// `debugger`
    Debugger,
    /// `default`
    Default,
    /// `delete`
    Delete,
    /// `do`
    Do,
    /// `else`
    Else,
    /// `enum`
    Enum,
    /// `export`
    Export,
    /// `extends`
    Extends,
    /// `false`
    False,
    /// `finally`
    Finally,
    /// `for`
    For,
    /// `function`
    Function,
    /// `if`
    If,
    /// `import`
    Import,
    /// `in`
    In,
    /// `instanceof`
    Instanceof,
    /// `new`
    New,
    /// `null`
    Null,
    /// `return`
    Return,
    /// `super`
    Super,
    /// `switch`
    Switch,
    /// `this`
    This,
    /// `throw`
    Throw,
    /// `true`
    True,
    /// `try`
    Try,
    /// `typeof`
    Typeof,
    /// `var`
    Var,
    /// `void`
    Void,
    /// `while`
    While,
    /// `with`
    With,
    /// `yield`
    Yield,

    // ── Punctuators ─────────────────────────────────────────────────────────
    /// `(`
    LParen,
    /// `)`
    RParen,
    /// `[`
    LBracket,
    /// `]`
    RBracket,
    /// `{`
    LBrace,
    /// `}`
    RBrace,
    /// `.`
    Dot,
    /// `...`
    Ellipsis,
    /// `;`
    Semi,
    /// `,`
    Comma,
    /// `<`
    Lt,
    /// `>` (the lexer emits one per `>` character; see [`glue_greater`])
    Gt,
    /// `<=`
    LtEq,
    /// `>=` (formed only by [`glue_greater`])
    GtEq,
    /// `==`
    EqEq,
    /// `!=`
    NotEq,
    /// `===`
    EqEqEq,
    /// `!==`
    NotEqEq,
    /// `+`
    Plus,
    /// `-`
    Minus,
    /// `*`
    Star,
    /// `/`
    Slash,
    /// `%`
    Percent,
    /// `**`
    StarStar,
    /// `++`
    PlusPlus,
    /// `--`
    MinusMinus,
    /// `<<`
    Shl,
    /// `>>` (formed only by [`glue_greater`])
    Shr,
    /// `>>>` (formed only by [`glue_greater`])
    UShr,
    /// `&`
    Amp,
    /// `|`
    Pipe,
    /// `^`
    Caret,
    /// `!`
    Bang,
    /// `~`
    Tilde,
    /// `&&`
    AmpAmp,
    /// `||`
    PipePipe,
    /// `??`
    QuestionQuestion,
    /// `?`
    Question,
    /// `?.` (never followed by a decimal digit: `a?.5:b` lexes as `?` `.5` `:`)
    QuestionDot,
    /// `:`
    Colon,
    /// `=`
    Eq,
    /// `+=`
    PlusEq,
    /// `-=`
    MinusEq,
    /// `*=`
    StarEq,
    /// `/=`
    SlashEq,
    /// `%=`
    PercentEq,
    /// `**=`
    StarStarEq,
    /// `<<=`
    ShlEq,
    /// `>>=` (formed only by [`glue_greater`])
    ShrEq,
    /// `>>>=` (formed only by [`glue_greater`])
    UShrEq,
    /// `&=`
    AmpEq,
    /// `|=`
    PipeEq,
    /// `^=`
    CaretEq,
    /// `&&=`
    AmpAmpEq,
    /// `||=`
    PipePipeEq,
    /// `??=`
    QuestionQuestionEq,
    /// `=>`
    Arrow,
    /// `@`
    At,

    // ── JSX ─────────────────────────────────────────────────────────────────
    /// The `<` opening a JSX element, fragment or closing tag (`<div`, `<>`, `</div>`).
    JsxTagStart,
    /// A name inside a JSX tag: the tag name or one part of a member tag (`A.B`), or an
    /// attribute name. It may contain `-` and one `ns:` prefix (`data-x`, `xlink:href`).
    JsxName(&'a str),
    /// The text between JSX tags and expression containers, with entities decoded and
    /// line breaks collapsed as Babel does; never empty.
    JsxText(Literal<'a>),

    /// End of input; always the last token, exactly once.
    Eof,
}

/// The identifiers the parser treats as keywords in some positions only.
///
/// They lex as [`TokenKind::Ident`]; outside their special positions they are
/// ordinary names (`let type = 1; type += from.as;`).
pub const CONTEXTUAL_KEYWORDS: &[&str] = &[
    "abstract",
    "accessor",
    "as",
    "asserts",
    "async",
    "declare",
    "from",
    "get",
    "implements",
    "infer",
    "interface",
    "is",
    "keyof",
    "let",
    "module",
    "namespace",
    "of",
    "out",
    "override",
    "private",
    "protected",
    "public",
    "readonly",
    "satisfies",
    "set",
    "static",
    "type",
    "unique",
    "using",
];

/// Whether `name` is one of the [`CONTEXTUAL_KEYWORDS`].
pub fn is_contextual_keyword(name: &str) -> bool {
    CONTEXTUAL_KEYWORDS.contains(&name)
}

impl<'a> TokenKind<'a> {
    /// The reserved-word token spelled `text`, if `text` is a reserved word.
    ///
    /// Contextual keywords return `None`: they lex as [`TokenKind::Ident`].
    pub fn keyword_from_str(text: &str) -> Option<Self> {
        Some(match (text.len(), *text.as_bytes().first()?) {
            (2, b'd') if text == "do" => Self::Do,
            (2, b'i') if text == "if" => Self::If,
            (2, b'i') if text == "in" => Self::In,
            (3, b'f') if text == "for" => Self::For,
            (3, b'n') if text == "new" => Self::New,
            (3, b't') if text == "try" => Self::Try,
            (3, b'v') if text == "var" => Self::Var,
            (4, b'c') if text == "case" => Self::Case,
            (4, b'e') if text == "else" => Self::Else,
            (4, b'e') if text == "enum" => Self::Enum,
            (4, b'n') if text == "null" => Self::Null,
            (4, b't') if text == "this" => Self::This,
            (4, b't') if text == "true" => Self::True,
            (4, b'v') if text == "void" => Self::Void,
            (4, b'w') if text == "with" => Self::With,
            (5, b'a') if text == "await" => Self::Await,
            (5, b'b') if text == "break" => Self::Break,
            (5, b'c') if text == "catch" => Self::Catch,
            (5, b'c') if text == "class" => Self::Class,
            (5, b'c') if text == "const" => Self::Const,
            (5, b'f') if text == "false" => Self::False,
            (5, b's') if text == "super" => Self::Super,
            (5, b't') if text == "throw" => Self::Throw,
            (5, b'w') if text == "while" => Self::While,
            (5, b'y') if text == "yield" => Self::Yield,
            (6, b'd') if text == "delete" => Self::Delete,
            (6, b'e') if text == "export" => Self::Export,
            (6, b'i') if text == "import" => Self::Import,
            (6, b'r') if text == "return" => Self::Return,
            (6, b's') if text == "switch" => Self::Switch,
            (6, b't') if text == "typeof" => Self::Typeof,
            (7, b'd') if text == "default" => Self::Default,
            (7, b'e') if text == "extends" => Self::Extends,
            (7, b'f') if text == "finally" => Self::Finally,
            (8, b'c') if text == "continue" => Self::Continue,
            (8, b'd') if text == "debugger" => Self::Debugger,
            (8, b'f') if text == "function" => Self::Function,
            (10, b'i') if text == "instanceof" => Self::Instanceof,
            _ => return None,
        })
    }

    /// The spelling of a reserved-word token, or `None` for any other token.
    pub const fn keyword_str(&self) -> Option<&'static str> {
        Some(match self {
            Self::Await => "await",
            Self::Break => "break",
            Self::Case => "case",
            Self::Catch => "catch",
            Self::Class => "class",
            Self::Const => "const",
            Self::Continue => "continue",
            Self::Debugger => "debugger",
            Self::Default => "default",
            Self::Delete => "delete",
            Self::Do => "do",
            Self::Else => "else",
            Self::Enum => "enum",
            Self::Export => "export",
            Self::Extends => "extends",
            Self::False => "false",
            Self::Finally => "finally",
            Self::For => "for",
            Self::Function => "function",
            Self::If => "if",
            Self::Import => "import",
            Self::In => "in",
            Self::Instanceof => "instanceof",
            Self::New => "new",
            Self::Null => "null",
            Self::Return => "return",
            Self::Super => "super",
            Self::Switch => "switch",
            Self::This => "this",
            Self::Throw => "throw",
            Self::True => "true",
            Self::Try => "try",
            Self::Typeof => "typeof",
            Self::Var => "var",
            Self::Void => "void",
            Self::While => "while",
            Self::With => "with",
            Self::Yield => "yield",
            _ => return None,
        })
    }

    /// The spelling of a punctuator token, or `None` for any other token.
    pub const fn punct_str(&self) -> Option<&'static str> {
        Some(match self {
            Self::LParen => "(",
            Self::RParen => ")",
            Self::LBracket => "[",
            Self::RBracket => "]",
            Self::LBrace => "{",
            Self::RBrace => "}",
            Self::Dot => ".",
            Self::Ellipsis => "...",
            Self::Semi => ";",
            Self::Comma => ",",
            Self::Lt => "<",
            Self::Gt => ">",
            Self::LtEq => "<=",
            Self::GtEq => ">=",
            Self::EqEq => "==",
            Self::NotEq => "!=",
            Self::EqEqEq => "===",
            Self::NotEqEq => "!==",
            Self::Plus => "+",
            Self::Minus => "-",
            Self::Star => "*",
            Self::Slash => "/",
            Self::Percent => "%",
            Self::StarStar => "**",
            Self::PlusPlus => "++",
            Self::MinusMinus => "--",
            Self::Shl => "<<",
            Self::Shr => ">>",
            Self::UShr => ">>>",
            Self::Amp => "&",
            Self::Pipe => "|",
            Self::Caret => "^",
            Self::Bang => "!",
            Self::Tilde => "~",
            Self::AmpAmp => "&&",
            Self::PipePipe => "||",
            Self::QuestionQuestion => "??",
            Self::Question => "?",
            Self::QuestionDot => "?.",
            Self::Colon => ":",
            Self::Eq => "=",
            Self::PlusEq => "+=",
            Self::MinusEq => "-=",
            Self::StarEq => "*=",
            Self::SlashEq => "/=",
            Self::PercentEq => "%=",
            Self::StarStarEq => "**=",
            Self::ShlEq => "<<=",
            Self::ShrEq => ">>=",
            Self::UShrEq => ">>>=",
            Self::AmpEq => "&=",
            Self::PipeEq => "|=",
            Self::CaretEq => "^=",
            Self::AmpAmpEq => "&&=",
            Self::PipePipeEq => "||=",
            Self::QuestionQuestionEq => "??=",
            Self::Arrow => "=>",
            Self::At => "@",
            _ => return None,
        })
    }

    /// The name of an [`TokenKind::Ident`] token (contextual keywords included).
    pub const fn as_ident(&self) -> Option<&'a str> {
        match self {
            Self::Ident(name) => Some(name),
            _ => None,
        }
    }

    /// Whether this is the identifier `name`, e.g. `is_ident_named("of")` for the
    /// contextual keyword in `for (x of xs)`.
    pub fn is_ident_named(&self, name: &str) -> bool {
        self.as_ident() == Some(name)
    }

    /// The text of the token as an `IdentifierName`: identifiers and reserved words
    /// alike. Property names (`obj.default`, `{ class: 1 }`), import/export
    /// specifier names and class member names accept either.
    pub const fn identifier_name(&self) -> Option<&'a str> {
        match self {
            Self::Ident(name) => Some(name),
            _ => self.keyword_str(),
        }
    }

    /// Whether a `/` right after this token starts a regular expression rather than
    /// a division.
    ///
    /// True after punctuators and keywords that leave the parser expecting an
    /// operand (`(`, `,`, `=`, `return`, `typeof`, `=>`, `}`, …, and the start of
    /// input), false after tokens that end an operand: names, literals, `this`,
    /// `super`, `true`, `false`, `null`, `)`, `]`, `++`, `--`. `}` counts as
    /// operand-expecting because a regex starting a statement after a block is far
    /// more common than dividing an object literal.
    pub const fn allows_regex_after(&self) -> bool {
        !matches!(
            self,
            Self::Int(_)
                | Self::Float(_)
                | Self::BigInt(_)
                | Self::Str(_)
                | Self::TemplateNoSub(_)
                | Self::TemplateTail(_)
                | Self::Regex(_)
                | Self::Ident(_)
                | Self::PrivateIdent(_)
                | Self::This
                | Self::Super
                | Self::True
                | Self::False
                | Self::Null
                | Self::RParen
                | Self::RBracket
                | Self::PlusPlus
                | Self::MinusMinus
                | Self::JsxName(_)
                | Self::JsxText(_)
        )
    }
}

/// Fuses the `>` at `tokens[0]` with the directly adjacent `>`/`=` tokens after it.
///
/// Returns the compound operator ([`TokenKind::Gt`], [`TokenKind::GtEq`],
/// [`TokenKind::Shr`], [`TokenKind::ShrEq`], [`TokenKind::UShr`] or
/// [`TokenKind::UShrEq`]) and how many tokens it spans, or `None` when `tokens[0]`
/// is not a `>`. Tokens are adjacent when no byte separates them
/// (`next.span.start == prev.span.end`), so `a > > b` stays two `>`s.
/// The parser calls this wherever a binary or assignment operator may appear.
pub fn glue_greater(tokens: &[Token<'_>]) -> Option<(TokenKind<'static>, usize)> {
    let first = tokens.first()?;
    if first.kind != TokenKind::Gt {
        return None;
    }
    let adjacent = |index: usize, kind: &TokenKind| {
        tokens.get(index).is_some_and(|token| {
            &token.kind == kind && token.span.start == tokens[index - 1].span.end
        })
    };
    let mut count = 1;
    while count < 3 && adjacent(count, &TokenKind::Gt) {
        count += 1;
    }
    let assign = adjacent(count, &TokenKind::Eq);
    let kind = match (count, assign) {
        (1, false) => TokenKind::Gt,
        (1, true) => TokenKind::GtEq,
        (2, false) => TokenKind::Shr,
        (2, true) => TokenKind::ShrEq,
        (_, false) => TokenKind::UShr,
        (_, true) => TokenKind::UShrEq,
    };
    Some((kind, count + usize::from(assign)))
}

impl fmt::Display for TokenKind<'_> {
    /// How error messages name the token: ``"`{`"``, ``"`class`"``,
    /// ``"identifier `foo`"``, `"number"`, `"end of input"`, ….
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(text) = self.keyword_str().or_else(|| self.punct_str()) {
            return write!(f, "`{text}`");
        }
        match self {
            Self::Ident(name) => write!(f, "identifier `{name}`"),
            Self::PrivateIdent(name) => write!(f, "private name `#{name}`"),
            Self::Int(_) | Self::Float(_) => f.write_str("number"),
            Self::BigInt(_) => f.write_str("bigint literal"),
            Self::Str(_) => f.write_str("string"),
            Self::TemplateNoSub(_)
            | Self::TemplateHead(_)
            | Self::TemplateMiddle(_)
            | Self::TemplateTail(_) => f.write_str("template literal"),
            Self::Regex(_) => f.write_str("regular expression"),
            Self::JsxTagStart => f.write_str("`<`"),
            Self::JsxName(name) => write!(f, "JSX name `{name}`"),
            Self::JsxText(_) => f.write_str("JSX text"),
            Self::Eof => f.write_str("end of input"),
            _ => unreachable!("keywords and punctuators are spelled above"),
        }
    }
}
