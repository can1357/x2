//! Structural pattern matching grammar and pattern-specific diagnostics.

use crate::SyntaxError;
use crate::ast::{ConstId, ConstantKind, Expr, ExprId, List, Name, Pattern, PatternId, Singleton};
use crate::token::{Keyword, Span, TokenKind};

use super::{PResult, Parser};

impl Parser<'_> {
    /// Parse a case's single pattern or unparenthesized sequence pattern.
    pub(super) fn patterns(&mut self) -> PResult<PatternId> {
        let lo = self.peek().span.lo;
        let first = self.pattern_maybe_star()?;
        if self.eat(TokenKind::Comma).is_none() {
            if matches!(self.ast[first], Pattern::MatchStar { .. }) {
                return Err(self.error_here("invalid syntax"));
            }
            return Ok(first);
        }
        let patterns = self.pattern_sequence_items(first)?;
        Ok(self
            .ast
            .new_pattern(Pattern::MatchSequence { patterns }, self.span_from(lo)))
    }

    fn pattern(&mut self) -> PResult<PatternId> {
        let lo = self.peek().span.lo;
        let pattern = self.pattern_or()?;
        if self.eat_keyword(Keyword::As).is_none() {
            return Ok(pattern);
        }
        let name = self.pattern_as_target()?;
        Ok(self.ast.new_pattern(
            Pattern::MatchAs {
                pattern: Some(pattern),
                name: Some(name),
            },
            self.span_from(lo),
        ))
    }

    fn pattern_as_target(&mut self) -> PResult<Name> {
        let token = self.peek();
        if self.at_keyword(Keyword::Underscore) {
            return Err(self.error(token.span, "cannot use '_' as a target"));
        }
        if token.kind == TokenKind::Name
            && token.keyword.is_none_or(Keyword::is_soft)
            && !matches!(
                self.nth(1).kind,
                TokenKind::Dot | TokenKind::Lpar | TokenKind::Equal
            )
        {
            return Ok(self.identifier()?.0);
        }
        // The invalid-as production diagnoses an expression at its AST start,
        // which can be inside parentheses on a later line.
        let target = self.expression()?;
        let message = format!(
            "cannot use {} as pattern target",
            super::stmt::expr_name(&self.ast, target)
        );
        Err(self.error(self.ast.span(target), &message))
    }

    fn pattern_or(&mut self) -> PResult<PatternId> {
        let lo = self.peek().span.lo;
        let first = self.pattern_closed()?;
        if self.eat(TokenKind::Vbar).is_none() {
            return Ok(first);
        }
        let items = self.ast.begin::<PatternId>();
        self.ast.push(first);
        loop {
            let item = self.pattern_closed()?;
            self.ast.push(item);
            if self.eat(TokenKind::Vbar).is_none() {
                break;
            }
        }
        let patterns = self.ast.end(items);
        Ok(self
            .ast
            .new_pattern(Pattern::MatchOr { patterns }, self.span_from(lo)))
    }

    fn pattern_closed(&mut self) -> PResult<PatternId> {
        let token = self.peek();
        match token.kind {
            TokenKind::Number
            | TokenKind::Minus
            | TokenKind::Plus
            | TokenKind::String
            | TokenKind::FstringStart
            | TokenKind::TstringStart => {
                let value = self.pattern_literal()?;
                Ok(self
                    .ast
                    .new_pattern(Pattern::MatchValue { value }, self.span_from(token.span.lo)))
            }
            TokenKind::Name => {
                if let Some(value) = self.pattern_singleton() {
                    self.bump();
                    return Ok(self
                        .ast
                        .new_pattern(Pattern::MatchSingleton { value }, token.span));
                }
                if self.eat_keyword(Keyword::Underscore).is_some() {
                    return Ok(self.ast.new_pattern(
                        Pattern::MatchAs {
                            pattern: None,
                            name: None,
                        },
                        token.span,
                    ));
                }
                if matches!(self.nth(1).kind, TokenKind::Dot | TokenKind::Lpar) {
                    let value = self.dotted_name_expr()?;
                    if self.at(TokenKind::Lpar) {
                        return self.pattern_class(value);
                    }
                    self.pattern_capture_end()?;
                    return Ok(self.ast.new_pattern(
                        Pattern::MatchValue { value },
                        self.span_from(token.span.lo),
                    ));
                }
                let (name, span) = self.identifier()?;
                self.pattern_capture_end()?;
                Ok(self.ast.new_pattern(
                    Pattern::MatchAs {
                        pattern: None,
                        name: Some(name),
                    },
                    span,
                ))
            }
            TokenKind::Lpar | TokenKind::Lsqb => self.pattern_delimited_sequence(),
            TokenKind::Lbrace => self.pattern_mapping(),
            _ => Err(self.error_here("invalid syntax")),
        }
    }

    fn pattern_maybe_star(&mut self) -> PResult<PatternId> {
        let Some(star) = self.eat(TokenKind::Star) else {
            return self.pattern();
        };
        let name = if self.eat_keyword(Keyword::Underscore).is_some() {
            None
        } else {
            Some(self.identifier()?.0)
        };
        self.pattern_capture_end()?;
        Ok(self
            .ast
            .new_pattern(Pattern::MatchStar { name }, self.span_from(star.span.lo)))
    }

    fn pattern_delimited_sequence(&mut self) -> PResult<PatternId> {
        let open = self.bump();
        let close = if open.kind == TokenKind::Lpar {
            TokenKind::Rpar
        } else {
            TokenKind::Rsqb
        };
        if self.eat(close).is_some() {
            return Ok(self.ast.new_pattern(
                Pattern::MatchSequence {
                    patterns: List::EMPTY,
                },
                self.span_from(open.span.lo),
            ));
        }
        let first = self.pattern_maybe_star()?;
        if self.eat(TokenKind::Comma).is_none() {
            if open.kind == TokenKind::Lpar {
                if matches!(self.ast[first], Pattern::MatchStar { .. }) {
                    return Err(self.error_here("invalid syntax"));
                }
                self.expect(close)?;
                // Grouping does not change the enclosed pattern's source span.
                return Ok(first);
            }
            self.expect(close)?;
            let patterns = self.ast.list(&[first]);
            return Ok(self.ast.new_pattern(
                Pattern::MatchSequence { patterns },
                self.span_from(open.span.lo),
            ));
        }
        let patterns = self.pattern_sequence_items(first)?;
        self.expect(close)?;
        Ok(self.ast.new_pattern(
            Pattern::MatchSequence { patterns },
            self.span_from(open.span.lo),
        ))
    }

    fn pattern_sequence_items(&mut self, first: PatternId) -> PResult<List<PatternId>> {
        let items = self.ast.begin::<PatternId>();
        self.ast.push(first);
        while !self.pattern_sequence_end() {
            let item = self.pattern_maybe_star()?;
            self.ast.push(item);
            if self.eat(TokenKind::Comma).is_none() {
                break;
            }
        }
        Ok(self.ast.end(items))
    }

    fn pattern_mapping(&mut self) -> PResult<PatternId> {
        let open = self.expect(TokenKind::Lbrace)?;
        let keys = self.ast.begin::<ExprId>();
        let items = self.ast.begin::<PatternId>();
        let mut rest = None;
        while !self.at(TokenKind::Rbrace) {
            if self.eat(TokenKind::DoubleStar).is_some() {
                if self.at_keyword(Keyword::Underscore) {
                    return Err(self.error_here("invalid syntax"));
                }
                let (name, span) = self.identifier()?;
                rest = Some(name);
                self.pattern_capture_end()?;
                if self.eat(TokenKind::Comma).is_some() && !self.at(TokenKind::Rbrace) {
                    return Err(self.rest_not_last(span));
                }
                // A mapping's rest capture is necessarily its last entry.
                break;
            }
            let key = self.pattern_mapping_key()?;
            self.expect(TokenKind::Colon)?;
            let value = self.pattern()?;
            self.ast.push(key);
            self.ast.push(value);
            if self.eat(TokenKind::Comma).is_none() {
                break;
            }
        }
        self.expect(TokenKind::Rbrace)?;
        let keys = self.ast.end(keys);
        let patterns = self.ast.end(items);
        Ok(self.ast.new_pattern(
            Pattern::MatchMapping {
                keys,
                patterns,
                rest,
            },
            self.span_from(open.span.lo),
        ))
    }

    /// `invalid_mapping_pattern`: `items_pattern ','? '}'` after a `**rest` capture at
    /// `rest`.
    fn rest_not_last(&mut self, rest: Span) -> SyntaxError {
        let at = self.snapshot();
        let failure = self.invalid_syntax();
        self.second_pass(at, |p| {
            loop {
                p.pattern_mapping_key().ok()?;
                p.eat(TokenKind::Colon)?;
                p.pattern().ok()?;
                if p.eat(TokenKind::Comma).is_none() || p.at(TokenKind::Rbrace) {
                    break;
                }
            }
            p.eat(TokenKind::Rbrace)?;
            Some(p.error(
                rest,
                "double star pattern must be the last (right-most) subpattern in the mapping pattern",
            ))
        })
        .unwrap_or(failure)
    }

    fn pattern_mapping_key(&mut self) -> PResult<ExprId> {
        if self.at(TokenKind::Name) && self.pattern_singleton().is_none() {
            let value = self.dotted_name_expr()?;
            if !matches!(self.ast[value], Expr::Attribute { .. }) {
                return Err(self.error_here("invalid syntax"));
            }
            self.pattern_capture_end()?;
            return Ok(value);
        }
        self.pattern_literal()
    }

    fn pattern_class(&mut self, cls: ExprId) -> PResult<PatternId> {
        let lo = self.ast.span(cls).lo;
        self.expect(TokenKind::Lpar)?;
        let positional = self.ast.begin::<PatternId>();
        while !self.at(TokenKind::Rpar) && !self.pattern_keyword_start() {
            let item = self.pattern()?;
            self.ast.push(item);
            if self.eat(TokenKind::Comma).is_none() {
                self.expect(TokenKind::Rpar)?;
                let patterns = self.ast.end(positional);
                return Ok(self.ast.new_pattern(
                    Pattern::MatchClass {
                        cls,
                        patterns,
                        kwd_attrs: List::EMPTY,
                        kwd_patterns: List::EMPTY,
                    },
                    self.span_from(lo),
                ));
            }
        }
        // End the positional list before opening the same arena for keywords.
        let patterns = self.ast.end(positional);
        let attrs = self.ast.begin::<Name>();
        let keywords = self.ast.begin::<PatternId>();
        while !self.at(TokenKind::Rpar) {
            if !self.pattern_keyword_start() {
                return Err(self.positional_after_keywords());
            }
            let (attr, _) = self.identifier()?;
            self.expect(TokenKind::Equal)?;
            let item = self.pattern()?;
            self.ast.push(attr);
            self.ast.push(item);
            if self.eat(TokenKind::Comma).is_none() {
                break;
            }
        }
        self.expect(TokenKind::Rpar)?;
        let kwd_attrs = self.ast.end(attrs);
        let kwd_patterns = self.ast.end(keywords);
        Ok(self.ast.new_pattern(
            Pattern::MatchClass {
                cls,
                patterns,
                kwd_attrs,
                kwd_patterns,
            },
            self.span_from(lo),
        ))
    }

    /// `invalid_class_argument_pattern`: the positional patterns after the keyword patterns,
    /// from the current token: `positional patterns follow keyword patterns` spanning them.
    fn positional_after_keywords(&mut self) -> SyntaxError {
        let at = self.snapshot();
        let failure = self.invalid_syntax();
        self.second_pass(at, |p| {
            let first = match p.pattern() {
                Ok(first) => first,
                Err(error) => return (!super::is_generic(&error)).then_some(error),
            };
            let mut last = first;
            loop {
                let before = p.snapshot();
                if p.eat(TokenKind::Comma).is_none() {
                    break;
                }
                if let Ok(item) = p.pattern() {
                    last = item;
                } else {
                    p.restore(before);
                    break;
                }
            }
            Some(p.error(
                p.ast.span(first).to(p.ast.span(last)),
                "positional patterns follow keyword patterns",
            ))
        })
        .unwrap_or(failure)
    }

    fn pattern_keyword_start(&self) -> bool {
        self.at(TokenKind::Name) && self.nth(1).kind == TokenKind::Equal
    }

    fn pattern_sequence_end(&self) -> bool {
        matches!(
            self.peek().kind,
            TokenKind::Colon | TokenKind::Rpar | TokenKind::Rsqb
        ) || self.at_keyword(Keyword::If)
    }

    fn pattern_capture_end(&self) -> PResult<()> {
        if matches!(
            self.peek().kind,
            TokenKind::Dot | TokenKind::Lpar | TokenKind::Equal
        ) {
            Err(self.error_here("invalid syntax"))
        } else {
            Ok(())
        }
    }

    fn pattern_singleton(&self) -> Option<Singleton> {
        match self.peek().keyword {
            Some(Keyword::None) => Some(Singleton::None),
            Some(Keyword::True) => Some(Singleton::True),
            Some(Keyword::False) => Some(Singleton::False),
            _ => None,
        }
    }

    fn pattern_literal(&mut self) -> PResult<ExprId> {
        if let Some(singleton) = self.pattern_singleton() {
            let token = self.bump();
            let value = match singleton {
                Singleton::None => ConstId::NONE,
                Singleton::True => ConstId::TRUE,
                Singleton::False => ConstId::FALSE,
            };
            return Ok(self.ast.new_expr(
                Expr::Constant {
                    value,
                    kind: ConstantKind::Plain,
                },
                token.span,
            ));
        }
        match self.peek().kind {
            TokenKind::Number | TokenKind::Minus | TokenKind::Plus => self.signed_number(),
            // ast.parse accepts formatted/template strings here; compile's later
            // pattern validation rejects them, outside the parsing contract.
            TokenKind::String | TokenKind::FstringStart | TokenKind::TstringStart => self.strings(),
            _ => Err(self.error_here("invalid syntax")),
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::dump::{DumpKind, dump};

    #[test]
    fn nested_patterns_preserve_soft_names_and_positions() {
        let source = "match subject:\n case ({pkg.key: C([match, *case], attr=(1 | 2)), **type},) as result: pass\n";
        let expected = r#"Module
  body[0]: Match @1:0-2:75
    subject: Name @1:6-1:13
      id: "subject"
      ctx: Load
    cases[0]: match_case
      pattern: MatchAs @2:6-2:69
        pattern: MatchSequence @2:6-2:59
          patterns[0]: MatchMapping @2:7-2:57
            keys[0]: Attribute @2:8-2:15
              value: Name @2:8-2:11
                id: "pkg"
                ctx: Load
              attr: "key"
              ctx: Load
            patterns[0]: MatchClass @2:17-2:48
              cls: Name @2:17-2:18
                id: "C"
                ctx: Load
              patterns[0]: MatchSequence @2:19-2:33
                patterns[0]: MatchAs @2:20-2:25
                  pattern: None
                  name: "match"
                patterns[1]: MatchStar @2:27-2:32
                  name: "case"
              kwd_attrs[0]: "attr"
              kwd_patterns[0]: MatchOr @2:41-2:46
                patterns[0]: MatchValue @2:41-2:42
                  value: Constant @2:41-2:42
                    value: int 1
                    kind: None
                patterns[1]: MatchValue @2:45-2:46
                  value: Constant @2:45-2:46
                    value: int 2
                    kind: None
            rest: "type"
        name: "result"
      guard: None
      body[0]: Pass @2:71-2:75
  type_ignores: []
"#;
        assert_eq!(dump(DumpKind::AstPos, source.as_bytes()), expected);
    }

    #[test]
    fn negative_and_complex_literals_keep_expression_structure() {
        let source = "match x:\n case -1, -2.5, -3j, -4+5j, 6-7j: pass\n";
        let expected = r#"Module
  body[0]: Match @1:0-2:38
    subject: Name @1:6-1:7
      id: "x"
      ctx: Load
    cases[0]: match_case
      pattern: MatchSequence @2:6-2:32
        patterns[0]: MatchValue @2:6-2:8
          value: UnaryOp @2:6-2:8
            op: USub
            operand: Constant @2:7-2:8
              value: int 1
              kind: None
        patterns[1]: MatchValue @2:10-2:14
          value: UnaryOp @2:10-2:14
            op: USub
            operand: Constant @2:11-2:14
              value: float 0x4004000000000000
              kind: None
        patterns[2]: MatchValue @2:16-2:19
          value: UnaryOp @2:16-2:19
            op: USub
            operand: Constant @2:17-2:19
              value: complex 0x4008000000000000
              kind: None
        patterns[3]: MatchValue @2:21-2:26
          value: BinOp @2:21-2:26
            left: UnaryOp @2:21-2:23
              op: USub
              operand: Constant @2:22-2:23
                value: int 4
                kind: None
            op: Add
            right: Constant @2:24-2:26
              value: complex 0x4014000000000000
              kind: None
        patterns[4]: MatchValue @2:28-2:32
          value: BinOp @2:28-2:32
            left: Constant @2:28-2:29
              value: int 6
              kind: None
            op: Sub
            right: Constant @2:30-2:32
              value: complex 0x401c000000000000
              kind: None
      guard: None
      body[0]: Pass @2:34-2:38
  type_ignores: []
"#;
        assert_eq!(dump(DumpKind::AstPos, source.as_bytes()), expected);
    }

    #[test]
    fn a_tuple_comma_is_not_grouping() {
        let source = "match x:\n case ((capture),): pass\n case (capture): pass\n";
        let expected = r#"Module
  body[0]: Match @1:0-3:21
    subject: Name @1:6-1:7
      id: "x"
      ctx: Load
    cases[0]: match_case
      pattern: MatchSequence @2:6-2:18
        patterns[0]: MatchAs @2:8-2:15
          pattern: None
          name: "capture"
      guard: None
      body[0]: Pass @2:20-2:24
    cases[1]: match_case
      pattern: MatchAs @3:7-3:14
        pattern: None
        name: "capture"
      guard: None
      body[0]: Pass @3:17-3:21
  type_ignores: []
"#;
        assert_eq!(dump(DumpKind::AstPos, source.as_bytes()), expected);
    }

    #[test]
    fn literal_concatenation_singletons_and_anonymous_star() {
        let source = "match x:\n case [\"a\" \"b\", b\"c\", None, True, False, *_]: pass\n";
        let expected = r#"Module
  body[0]: Match @1:0-2:50
    subject: Name @1:6-1:7
      id: "x"
      ctx: Load
    cases[0]: match_case
      pattern: MatchSequence @2:6-2:44
        patterns[0]: MatchValue @2:7-2:14
          value: Constant @2:7-2:14
            value: str "ab"
            kind: None
        patterns[1]: MatchValue @2:16-2:20
          value: Constant @2:16-2:20
            value: bytes "c"
            kind: None
        patterns[2]: MatchSingleton @2:22-2:26
          value: None
        patterns[3]: MatchSingleton @2:28-2:32
          value: True
        patterns[4]: MatchSingleton @2:34-2:39
          value: False
        patterns[5]: MatchStar @2:41-2:43
          name: None
      guard: None
      body[0]: Pass @2:46-2:50
  type_ignores: []
"#;
        assert_eq!(dump(DumpKind::AstPos, source.as_bytes()), expected);
    }

    #[test]
    fn malformed_patterns_report_the_oracles_line() {
        let cases = [
            (
                "match x:\n case C(\n  key=1,\n  2\n ): pass\n",
                "SyntaxError line=4\n",
            ),
            (
                "match x:\n case {\n  **_\n }: pass\n",
                "SyntaxError line=3\n",
            ),
            (
                "match x:\n case (\n  _ as\n  _\n ): pass\n",
                "SyntaxError line=4\n",
            ),
            ("match x:\n case *name: pass\n", "SyntaxError line=2\n"),
            (
                // 3.15's `invalid_mapping_pattern` points at the rest capture.
                "match x:\n case {\n  **rest,\n  1: x\n }: pass\n",
                "SyntaxError line=3\n",
            ),
            (
                "match x:\n case (\n  *name\n ): pass\n",
                "SyntaxError line=4\n",
            ),
            (
                "match x:\n case [*\n  None]: pass\n",
                "SyntaxError line=3\n",
            ),
            (
                "match x:\n case (x as\n  value.attr): pass\n",
                "SyntaxError line=3\n",
            ),
            // `case +1` is valid since 3.15; a signed name is not.
            ("match x:\n case +x: pass\n", "SyntaxError line=2\n"),
            ("match x:\n case 1+2: pass\n", "SyntaxError line=2\n"),
        ];
        for (source, expected) in cases {
            assert_eq!(dump(DumpKind::Ast, source.as_bytes()), expected, "{source}");
            assert_eq!(
                dump(DumpKind::AstPos, source.as_bytes()),
                expected,
                "{source}"
            );
        }
    }
}
