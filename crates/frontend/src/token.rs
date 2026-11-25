//! Tokens, source spans and the two column conventions CPython reports.
//!
//! Token kinds map one-to-one onto the `tokenize` module's exact token types,
//! minus the ones the lexer never produces (`COMMENT`, `NL`, `ENCODING`, the
//! generic `OP`, `ERRORTOKEN` and `TYPE_IGNORE`), plus `TYPE_COMMENT`, which only
//! [`crate::lex::tokenize_prefix_with`] produces on request. Keywords and soft
//! keywords are `Name` tokens, as in `tokenize`; [`Token::keyword`] classifies
//! them so the parser does not compare text.

/// Byte range `lo..hi` into the decoded source text.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Span {
    /// Offset of the first byte.
    pub lo: u32,
    /// Offset one past the last byte.
    pub hi: u32,
}

impl Span {
    /// Span covering `lo..hi`.
    pub const fn new(lo: u32, hi: u32) -> Self {
        debug_assert!(lo <= hi);
        Self { lo, hi }
    }

    /// Zero-width span at `at`, used by synthesized tokens.
    pub const fn empty(at: u32) -> Self {
        Self { lo: at, hi: at }
    }

    /// Span from the start of `self` to the end of `last`.
    pub const fn to(self, last: Self) -> Self {
        Self::new(self.lo, last.hi)
    }

    /// Length in bytes.
    pub const fn len(self) -> u32 {
        self.hi - self.lo
    }

    /// Whether the span covers no bytes.
    pub const fn is_empty(self) -> bool {
        self.lo == self.hi
    }

    /// The covered text of `src`.
    pub fn text(self, src: &str) -> &str {
        &src[self.lo as usize..self.hi as usize]
    }
}

/// A (line, column) pair; lines start at 1, columns at 0.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Position {
    /// 1-based line number.
    pub line: u32,
    /// 0-based column; its unit depends on the convention that produced it.
    pub col: u32,
}

/// Start offset of every line of a decoded source, for offset → position lookups.
///
/// The decoded source uses `\n` only (see `lex::decode`), so a line starts at
/// offset 0 and after every `\n`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LineIndex {
    starts: Vec<u32>,
    len: u32,
}

impl LineIndex {
    /// Index the lines of `src`.
    pub fn new(src: &str) -> Self {
        let len = u32::try_from(src.len()).expect("decoded source exceeds u32 offsets");
        let mut starts = vec![0];
        starts.extend(
            xutf::lines::<xutf::Utf8>(src.as_bytes(), xutf::LineEnds::Lf)
                .filter(|line| !line.end().is_empty())
                .map(|line| (line.at() + line.with_end().len()) as u32),
        );
        Self { starts, len }
    }

    /// Index of a decoded source whose physical line starts were recorded by
    /// the lexer (zero followed by the offset after every LF).
    pub(crate) fn from_starts(starts: Vec<u32>, len: usize) -> Self {
        debug_assert_eq!(starts.first(), Some(&0));
        Self { starts, len: u32::try_from(len).expect("decoded source fits u32") }
    }

    /// 1-based line containing `offset`; `offset == len` belongs to the last line start at or before it.
    pub fn line(&self, offset: u32) -> u32 {
        self.starts.partition_point(|&start| start <= offset) as u32
    }

    /// Offset of the first byte of 1-based `line`.
    pub fn line_start(&self, line: u32) -> u32 {
        self.starts[line as usize - 1]
    }

    /// Position with the column in UTF-8 bytes, the `ast` module's convention.
    pub fn byte_position(&self, offset: u32) -> Position {
        let line = self.line(offset);
        Position {
            line,
            col: offset - self.line_start(line),
        }
    }

    /// Both ends of an AST span, in UTF-8 byte columns. Most expressions start
    /// and end on the same line: only search for the end line if necessary.
    pub fn byte_positions(&self, span: Span) -> (Position, Position) {
        let start = self.byte_position(span.lo);
        let line_start = span.lo - start.col;
        let end = if span.hi >= line_start
            && self.starts.get(start.line as usize).is_none_or(|&next| span.hi < next)
        {
            Position { line: start.line, col: span.hi - line_start }
        } else {
            self.byte_position(span.hi)
        };
        (start, end)
    }

    /// As [`Self::byte_positions`], with a 1-based hint for a compiler walking
    /// nearby expressions. A stale or out-of-range hint changes no position.
    #[inline]
    pub fn byte_positions_near(&self, span: Span, hint: u32) -> (Position, Position) {
        if let Some(&lo) = self.starts.get(hint.wrapping_sub(1) as usize)
            && lo <= span.lo && lo <= span.hi
            && self.starts.get(hint as usize).is_none_or(|&hi| span.lo < hi && span.hi < hi)
        {
            return (
                Position { line: hint, col: span.lo - lo },
                Position { line: hint, col: span.hi - lo },
            );
        }
        self.byte_positions(span)
    }

    /// Position with the column in code points, the `tokenize` module's convention.
    pub fn char_position(&self, src: &str, offset: u32) -> Position {
        let line = self.line(offset);
        let start = self.line_start(line) as usize;
        let col = src[start..offset as usize].chars().count() as u32;
        Position { line, col }
    }

    /// Where `tokenize` puts `ENDMARKER` and end-of-file `DEDENT`s.
    ///
    /// `tokenize` behaves as if the source ended with a newline: column 0 of
    /// the line after the last line holding any character, `1:0` when empty.
    pub fn tokenize_eof(&self) -> Position {
        let newlines = self.starts.len() as u32 - 1;
        let unterminated = self.starts.last().is_some_and(|&start| start < self.len);
        Position {
            line: newlines + u32::from(unterminated) + 1,
            col: 0,
        }
    }
}

/// One token: its kind, keyword classification and source span.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Token {
    /// The `tokenize` exact type.
    pub kind: TokenKind,
    /// For `Name` tokens spelling a keyword or soft keyword, which one.
    pub keyword: Option<Keyword>,
    /// Source bytes; zero width for synthesized `NEWLINE`, `DEDENT`, `ENDMARKER`.
    pub span: Span,
}

macro_rules! token_kinds {
    ($($variant:ident $name:literal $text:literal $doc:literal;)*) => {
        /// Token kind, one per `tokenize` exact token type the lexer emits.
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
        #[repr(u8)]
        pub enum TokenKind {
            $(#[doc = $doc] $variant,)*
        }

        impl TokenKind {
            /// Every kind, in `token` module numbering order.
            pub const ALL: &[Self] = &[$(Self::$variant,)*];

            /// The `tokenize.tok_name` spelling used by the `tokens` dump.
            pub const fn name(self) -> &'static str {
                match self {
                    $(Self::$variant => $name,)*
                }
            }

            /// Source spelling of an operator or delimiter kind.
            pub const fn operator_text(self) -> Option<&'static str> {
                let text = match self {
                    $(Self::$variant => $text,)*
                };
                if text.is_empty() { None } else { Some(text) }
            }
        }
    };
}

token_kinds! {
    EndMarker "ENDMARKER" "" "End of input; always the last token.";
    Name "NAME" "" "Identifier, keyword or soft keyword.";
    Number "NUMBER" "" "Integer, float or imaginary literal.";
    String "STRING" "" "Complete string or bytes literal, prefix and quotes included.";
    Newline "NEWLINE" "" "End of a logical line.";
    Indent "INDENT" "" "Indentation increase; spans the leading whitespace.";
    Dedent "DEDENT" "" "Indentation decrease; zero width at the next token.";
    Lpar "LPAR" "(" "`(`";
    Rpar "RPAR" ")" "`)`";
    Lsqb "LSQB" "[" "`[`";
    Rsqb "RSQB" "]" "`]`";
    Colon "COLON" ":" "`:`";
    Comma "COMMA" "," "`,`";
    Semi "SEMI" ";" "`;`";
    Plus "PLUS" "+" "`+`";
    Minus "MINUS" "-" "`-`";
    Star "STAR" "*" "`*`";
    Slash "SLASH" "/" "`/`";
    Vbar "VBAR" "|" "`|`";
    Amper "AMPER" "&" "`&`";
    Less "LESS" "<" "`<`";
    Greater "GREATER" ">" "`>`";
    Equal "EQUAL" "=" "`=`";
    Dot "DOT" "." "`.`";
    Percent "PERCENT" "%" "`%`";
    Lbrace "LBRACE" "{" "`{`";
    Rbrace "RBRACE" "}" "`}`";
    EqEqual "EQEQUAL" "==" "`==`";
    NotEqual "NOTEQUAL" "!=" "`!=`";
    LessEqual "LESSEQUAL" "<=" "`<=`";
    GreaterEqual "GREATEREQUAL" ">=" "`>=`";
    Tilde "TILDE" "~" "`~`";
    Circumflex "CIRCUMFLEX" "^" "`^`";
    LeftShift "LEFTSHIFT" "<<" "`<<`";
    RightShift "RIGHTSHIFT" ">>" "`>>`";
    DoubleStar "DOUBLESTAR" "**" "`**`";
    PlusEqual "PLUSEQUAL" "+=" "`+=`";
    MinEqual "MINEQUAL" "-=" "`-=`";
    StarEqual "STAREQUAL" "*=" "`*=`";
    SlashEqual "SLASHEQUAL" "/=" "`/=`";
    PercentEqual "PERCENTEQUAL" "%=" "`%=`";
    AmperEqual "AMPEREQUAL" "&=" "`&=`";
    VbarEqual "VBAREQUAL" "|=" "`|=`";
    CircumflexEqual "CIRCUMFLEXEQUAL" "^=" "`^=`";
    LeftShiftEqual "LEFTSHIFTEQUAL" "<<=" "`<<=`";
    RightShiftEqual "RIGHTSHIFTEQUAL" ">>=" "`>>=`";
    DoubleStarEqual "DOUBLESTAREQUAL" "**=" "`**=`";
    DoubleSlash "DOUBLESLASH" "//" "`//`";
    DoubleSlashEqual "DOUBLESLASHEQUAL" "//=" "`//=`";
    At "AT" "@" "`@`";
    AtEqual "ATEQUAL" "@=" "`@=`";
    Rarrow "RARROW" "->" "`->`";
    Ellipsis "ELLIPSIS" "..." "`...`";
    ColonEqual "COLONEQUAL" ":=" "`:=`";
    Exclamation "EXCLAMATION" "!" "`!`, the conversion marker inside f/t-string replacement fields.";
    FstringStart "FSTRING_START" "" "f-string prefix and opening quote, e.g. `rf'''`.";
    FstringMiddle "FSTRING_MIDDLE" "" "Literal text of an f-string or of a format spec, raw source with `{{`/`}}` undecoded.";
    FstringEnd "FSTRING_END" "" "f-string closing quote.";
    TstringStart "TSTRING_START" "" "t-string prefix and opening quote.";
    TstringMiddle "TSTRING_MIDDLE" "" "Literal text of a t-string or of a format spec inside one.";
    TstringEnd "TSTRING_END" "" "t-string closing quote.";
    TypeComment "TYPE_COMMENT" "" "Text of a `# type:` comment after the prefix; only when type comments are requested.";
}

impl TokenKind {
    /// Operator or delimiter kind spelled `text`, if any.
    pub fn from_operator(text: &str) -> Option<Self> {
        Self::ALL
            .iter()
            .copied()
            .find(|kind| kind.operator_text() == Some(text))
    }
}

/// Hard and soft keywords; the lexer tags `Name` tokens with these.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum Keyword {
    /// `False`
    False,
    /// `None`
    None,
    /// `True`
    True,
    /// `and`
    And,
    /// `as`
    As,
    /// `assert`
    Assert,
    /// `async`
    Async,
    /// `await`
    Await,
    /// `break`
    Break,
    /// `class`
    Class,
    /// `continue`
    Continue,
    /// `def`
    Def,
    /// `del`
    Del,
    /// `elif`
    Elif,
    /// `else`
    Else,
    /// `except`
    Except,
    /// `finally`
    Finally,
    /// `for`
    For,
    /// `from`
    From,
    /// `global`
    Global,
    /// `if`
    If,
    /// `import`
    Import,
    /// `in`
    In,
    /// `is`
    Is,
    /// `lambda`
    Lambda,
    /// `nonlocal`
    Nonlocal,
    /// `not`
    Not,
    /// `or`
    Or,
    /// `pass`
    Pass,
    /// `raise`
    Raise,
    /// `return`
    Return,
    /// `try`
    Try,
    /// `while`
    While,
    /// `with`
    With,
    /// `yield`
    Yield,
    /// Soft keyword `_` (wildcard pattern).
    Underscore,
    /// Soft keyword `case`.
    Case,
    /// Soft keyword `lazy` (PEP 810 lazy imports).
    Lazy,
    /// Soft keyword `match`.
    Match,
    /// Soft keyword `type`.
    Type,
}

impl Keyword {
    /// Every keyword: the 35 hard ones in `keyword.kwlist` order, then the soft ones.
    pub const ALL: [Self; 40] = [
        Self::False,
        Self::None,
        Self::True,
        Self::And,
        Self::As,
        Self::Assert,
        Self::Async,
        Self::Await,
        Self::Break,
        Self::Class,
        Self::Continue,
        Self::Def,
        Self::Del,
        Self::Elif,
        Self::Else,
        Self::Except,
        Self::Finally,
        Self::For,
        Self::From,
        Self::Global,
        Self::If,
        Self::Import,
        Self::In,
        Self::Is,
        Self::Lambda,
        Self::Nonlocal,
        Self::Not,
        Self::Or,
        Self::Pass,
        Self::Raise,
        Self::Return,
        Self::Try,
        Self::While,
        Self::With,
        Self::Yield,
        Self::Underscore,
        Self::Case,
        Self::Lazy,
        Self::Match,
        Self::Type,
    ];

    /// Source spelling.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::False => "False",
            Self::None => "None",
            Self::True => "True",
            Self::And => "and",
            Self::As => "as",
            Self::Assert => "assert",
            Self::Async => "async",
            Self::Await => "await",
            Self::Break => "break",
            Self::Class => "class",
            Self::Continue => "continue",
            Self::Def => "def",
            Self::Del => "del",
            Self::Elif => "elif",
            Self::Else => "else",
            Self::Except => "except",
            Self::Finally => "finally",
            Self::For => "for",
            Self::From => "from",
            Self::Global => "global",
            Self::If => "if",
            Self::Import => "import",
            Self::In => "in",
            Self::Is => "is",
            Self::Lambda => "lambda",
            Self::Nonlocal => "nonlocal",
            Self::Not => "not",
            Self::Or => "or",
            Self::Pass => "pass",
            Self::Raise => "raise",
            Self::Return => "return",
            Self::Try => "try",
            Self::While => "while",
            Self::With => "with",
            Self::Yield => "yield",
            Self::Underscore => "_",
            Self::Case => "case",
            Self::Lazy => "lazy",
            Self::Match => "match",
            Self::Type => "type",
        }
    }

    /// Keyword spelled exactly `ident`, if any.
    pub fn from_ident(ident: &str) -> Option<Self> {
        Some(match ident {
            "False" => Self::False,
            "None" => Self::None,
            "True" => Self::True,
            "and" => Self::And,
            "as" => Self::As,
            "assert" => Self::Assert,
            "async" => Self::Async,
            "await" => Self::Await,
            "break" => Self::Break,
            "class" => Self::Class,
            "continue" => Self::Continue,
            "def" => Self::Def,
            "del" => Self::Del,
            "elif" => Self::Elif,
            "else" => Self::Else,
            "except" => Self::Except,
            "finally" => Self::Finally,
            "for" => Self::For,
            "from" => Self::From,
            "global" => Self::Global,
            "if" => Self::If,
            "import" => Self::Import,
            "in" => Self::In,
            "is" => Self::Is,
            "lambda" => Self::Lambda,
            "nonlocal" => Self::Nonlocal,
            "not" => Self::Not,
            "or" => Self::Or,
            "pass" => Self::Pass,
            "raise" => Self::Raise,
            "return" => Self::Return,
            "try" => Self::Try,
            "while" => Self::While,
            "with" => Self::With,
            "yield" => Self::Yield,
            "_" => Self::Underscore,
            "case" => Self::Case,
            "lazy" => Self::Lazy,
            "match" => Self::Match,
            "type" => Self::Type,
            _ => return None,
        })
    }

    /// Whether this is a soft keyword, valid as an ordinary name outside its statement.
    pub const fn is_soft(self) -> bool {
        matches!(
            self,
            Self::Underscore | Self::Case | Self::Lazy | Self::Match | Self::Type
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn operators_round_trip_and_longest_spellings_are_distinct() {
        for &kind in TokenKind::ALL {
            if let Some(text) = kind.operator_text() {
                assert_eq!(TokenKind::from_operator(text), Some(kind), "{text}");
            }
        }
        assert_eq!(
            TokenKind::from_operator("**="),
            Some(TokenKind::DoubleStarEqual)
        );
        assert_eq!(TokenKind::from_operator("$"), None);
        assert_eq!(TokenKind::from_operator(""), None);
        assert_eq!(TokenKind::from_operator("<>"), None);
    }

    #[test]
    fn keyword_lookup_is_exact() {
        assert_eq!(Keyword::from_ident("match"), Some(Keyword::Match));
        assert_eq!(Keyword::from_ident("None"), Some(Keyword::None));
        assert_eq!(Keyword::from_ident("none"), None);
        assert_eq!(Keyword::from_ident("print"), None);
        for kw in Keyword::ALL {
            assert_eq!(Keyword::from_ident(kw.as_str()), Some(kw));
        }
        assert_eq!(Keyword::ALL.iter().filter(|kw| !kw.is_soft()).count(), 35);
        // `keyword.softkwlist` of CPython 3.15.2, in order.
        let soft: Vec<_> = Keyword::ALL
            .iter()
            .filter(|kw| kw.is_soft())
            .map(|kw| kw.as_str())
            .collect();
        assert_eq!(soft, ["_", "case", "lazy", "match", "type"]);
    }

    #[test]
    fn positions_use_bytes_for_ast_and_code_points_for_tokenize() {
        let src = "é = 1\nxy\n";
        let index = LineIndex::new(src);
        let one = src.find('1').unwrap() as u32;
        assert_eq!(index.byte_position(one), Position { line: 1, col: 5 });
        assert_eq!(index.char_position(src, one), Position { line: 1, col: 4 });
        assert_eq!(
            index.byte_position(src.len() as u32),
            Position { line: 3, col: 0 }
        );
        assert_eq!(index.byte_position(0), Position { line: 1, col: 0 });
        for hi in [one, one + 1, index.line_start(2), src.len() as u32] {
            let span = Span::new(one, hi);
            let expected = (index.byte_position(one), index.byte_position(hi));
            assert_eq!(index.byte_positions(span), expected);
            for hint in [0, 1, 2, 3, u32::MAX] {
                assert_eq!(index.byte_positions_near(span, hint), expected);
            }
        }
    }

    #[test]
    fn line_index_retains_empty_and_unterminated_lines() {
        let src = format!("{}\n\né\nlast", "a".repeat(100));
        let index = LineIndex::new(&src);
        assert_eq!(index.line_start(2), 101);
        assert_eq!(index.line_start(3), 102);
        assert_eq!(index.line_start(4), 105);
        assert_eq!(index.tokenize_eof(), Position { line: 5, col: 0 });
    }

    #[test]
    fn tokenize_eof_pretends_a_final_newline() {
        assert_eq!(
            LineIndex::new("").tokenize_eof(),
            Position { line: 1, col: 0 }
        );
        assert_eq!(
            LineIndex::new("x").tokenize_eof(),
            Position { line: 2, col: 0 }
        );
        assert_eq!(
            LineIndex::new("x\n").tokenize_eof(),
            Position { line: 2, col: 0 }
        );
        assert_eq!(
            LineIndex::new("x\n\n").tokenize_eof(),
            Position { line: 3, col: 0 }
        );
        assert_eq!(
            LineIndex::new("x\n# c").tokenize_eof(),
            Position { line: 3, col: 0 }
        );
    }

    #[test]
    fn span_helpers() {
        let span = Span::new(2, 5);
        assert_eq!(span.text("abcdefg"), "cde");
        assert_eq!(span.len(), 3);
        assert!(Span::empty(4).is_empty());
        assert_eq!(Span::new(1, 2).to(Span::new(7, 9)), Span::new(1, 9));
    }
}
