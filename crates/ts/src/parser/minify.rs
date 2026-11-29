//! Minify already-linked JavaScript without regenerating its source tree. Grammar roles
//! distinguish e.g. a literal `true` from a method named `true`; all other tokens (in
//! particular regexps, template chunks and directives) retain their raw spelling.

use std::collections::{HashMap, HashSet};

use super::Parser;
use crate::ast::{ExportDecl, Program, Stmt};
use crate::scope::{self, BindKind};
use crate::token::{self, Token, TokenKind as K};
use crate::{CompileError, Dialect, Mode, ParseScratch, lexer};

pub(super) const BOOL: u8 = 1;
pub(super) const SHORTHAND: u8 = 2;
pub(super) const ASI: u8 = 4;
const EXPORT_SHORTHAND: u8 = 8;
pub(super) const NAME: u8 = 16;
pub(super) const IMPORT_SHORTHAND: u8 = 32;

// Never merge unrelated names, even across sibling scopes. Reserving all source
// identifiers also protects globals and hand-written names in banners and footers.
// Using one replacement per *original spelling* preserves shadowing, including a
// catch parameter shadowing a function-scoped `var` with the same declaration site.
fn short_name(mut n: usize) -> String {
    const FIRST: &[u8] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ$_";
    const REST: &[u8] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ$_0123456789";
    let mut out = String::new();
    out.push(char::from(FIRST[n % FIRST.len()]));
    n /= FIRST.len();
    while n != 0 { n -= 1; out.push(char::from(REST[n % REST.len()])); n /= REST.len(); }
    out
}

fn inferred_name(tokens: &[Token], index: usize) -> bool {
    if !matches!(tokens.get(index + 1).map(|t| t.kind), Some(K::Eq | K::AmpAmpEq | K::PipePipeEq | K::QuestionQuestionEq)) { return false; }
    // Parenthesized functions/arrow heads, or unparenthesized named evaluation.
    // Keeping other parenthesized initializers too is conservative and avoids a second parse.
    matches!(tokens.get(index + 2).map(|t| t.kind), Some(K::LParen | K::Function | K::Class | K::Ident("async"))) ||
        matches!(tokens.get(index + 3).map(|t| t.kind), Some(K::Arrow))
}

fn identifiers<'a>(tokens: &[Token<'a>], roles: &mut [u8], program: &Program<'a>, keep_names: bool)
    -> Result<HashMap<&'a str, String>, CompileError>
{
    let table = scope::analyze(program, Mode::Module)?;
    if !table.direct_evals.is_empty() { return Ok(HashMap::new()); }
    let mut reserved = HashSet::new();
    let mut pinned = HashSet::from(["arguments", "eval", "undefined"]);
    for b in &table.bindings {
        // Unlike specifier lists, a directly exported declaration has no separately
        // spelled public name. Class declarations bind two scopes with one token;
        // the shared replacement per original spelling handles both of them.
        if b.global || keep_names && matches!(b.kind, BindKind::Function | BindKind::FuncName | BindKind::Class | BindKind::ClassInner) {
            pinned.insert(b.name.as_ref());
        }
    }
    for stmt in program.body {
        if let Stmt::Export(ExportDecl::Named { source: None, decl: None, specifiers, .. }, _) = stmt {
            for spec in *specifiers {
                let i = tokens.partition_point(|t| t.span.start < spec.span.start);
                roles[i] |= NAME;
                if tokens[i].span.end == spec.span.end { roles[i] |= EXPORT_SHORTHAND; }
            }
        }
    }
    for (i, t) in tokens.iter().enumerate() {
        if let K::Ident(name) = t.kind {
            reserved.insert(name);
            if table.refs.get(t.span.start).is_some_and(|id| table.bindings[id].name == name) {
                roles[i] |= NAME;
                if keep_names && inferred_name(tokens, i) { pinned.insert(name); }
            }
        }
        if t.kind == K::Class && table.classes.contains_key(&t.span.start) {
            if matches!(tokens[i + 1].kind, K::Ident(_)) { roles[i + 1] |= NAME; }
        } else if let Some(id) = table.decls.get(t.span.start) {
            let name = table.bindings[id].name.as_ref();
            let mut j = i + usize::from(t.kind == K::Ident("async"));
            if tokens[j].kind == K::Function {
                j += 1;
                j += usize::from(tokens[j].kind == K::Star);
                if tokens[j].kind == K::Ident(name) { roles[j] |= NAME; }
                else { pinned.insert(name); }
                if keep_names { pinned.insert(name); }
            } else { pinned.insert(name); }
        }
    }
    let mut names = HashMap::new();
    let mut next = 0;
    for (t, &role) in tokens.iter().zip(&*roles) {
        let K::Ident(name) = t.kind else { continue };
        if role & NAME == 0 || name.len() <= 1 || pinned.contains(name) || names.contains_key(name) { continue; }
        loop {
            let candidate = short_name(next);
            next += 1;
            if reserved.contains(candidate.as_str()) || K::keyword_from_str(&candidate).is_some() ||
                token::is_contextual_keyword(&candidate) || matches!(candidate.as_str(), "arguments" | "eval" | "undefined") { continue; }
            if candidate.len() < name.len() { names.insert(name, candidate); } else { next -= 1; }
            break;
        }
    }
    Ok(names)
}

// Only called at a boundary which contained trivia. Operators originally adjacent
// (notably the parser's split `>` tokens) are copied without inserting anything.
fn needs_space(left: u8, right: u8, regex: bool) -> bool {
    let word = |b: u8| b.is_ascii_alphanumeric() || b >= 128 || matches!(b, b'_' | b'$' | b'\\');
    (word(left) || regex) && word(right) ||
        matches!((left, right), (b'+', b'+') | (b'-', b'-' | b'>') | (b'/', b'/' | b'*') |
            (b'*', b'*' | b'/') | (b'?', b'?' | b'.') | (b'&', b'&') | (b'|', b'|') |
            (b'<', b'<' | b'!') | (b'>', b'>') | (b'.', b'.') |
            (b'=' | b'!' | b'<' | b'>' | b'+' | b'-' | b'*' | b'/' | b'%' | b'^' | b'&' | b'|' | b'?', b'=') | (b'=', b'>')) ||
        left.is_ascii_digit() && right == b'.' || left == b'.' && right.is_ascii_digit()
}

// The printer groups each binary expression. In a delimited `(<int> op <int>)`
// the interior is a complete expression (also when these are call parentheses).
// Only fold exact safe-integer operations, so rounding, NaN and signed zero are untouched.
fn folded_integer(tokens: &[Token], at: usize) -> Option<i64> {
    if at == 0 || tokens[at - 1].kind != K::LParen { return None; }
    let [left, op, right, close] = tokens.get(at..at + 4)? else { return None };
    let (K::Int(a), K::Int(b), K::RParen) = (left.kind, right.kind, close.kind) else { return None };
    const MAX_SAFE: u64 = (1 << 53) - 1;
    if a.unsigned_abs() > MAX_SAFE || b.unsigned_abs() > MAX_SAFE { return None; }
    let n = match op.kind { K::Plus => a.checked_add(b), K::Minus => a.checked_sub(b), K::Star => a.checked_mul(b), _ => None }?;
    (n.unsigned_abs() <= MAX_SAFE).then_some(n)
}

/// Minify a linked JS artifact. Bits 0–4 select whitespace, syntax, identifiers,
/// keeping function/class names, and preserving generated lines for source maps.
///
/// # Errors
/// Returns a positioned error if the supplied program is not valid JavaScript.
pub fn minify_bundle(source: &str, flags: u8) -> Result<String, CompileError> {
    let arena = ParseScratch::new(source.len());
    let mut p = Parser::new(lexer::lex(source, &arena)?, &arena, Mode::Module, Dialect::JavaScript);
    p.minify_marks = Some(Vec::new());
    let body = p.parse_program_body()?.into_bump_slice();
    let program = Program { body, is_module: true, has_export: p.has_export, top_level_return: p.top_level_return, lower_callable_source: false };
    let tokens = p.tokens;
    let mut roles = vec![0; tokens.len()];
    for (i, role) in p.minify_marks.unwrap() { roles[i] |= role; }
    let names = if flags & 4 != 0 { identifiers(tokens, &mut roles, &program, flags & 8 != 0)? } else { HashMap::new() };
    let whitespace = flags & 1 != 0;
    let keep_lines = flags & 16 != 0;
    let mut result = String::with_capacity(source.len());
    let mut end = 0;
    if whitespace && source.starts_with("#!") {
        end = source.find(['\r', '\n', '\u{2028}', '\u{2029}']).unwrap_or(source.len());
        result.push_str(&source[..end]);
    }
    let mut i = 0;
    while i < tokens.len() {
        let t = &tokens[i];
        let start = t.span.start as usize;
        let gap = &source[end..start];
        end = t.span.end as usize;
        let raw = &source[start..end];
        let role = roles[i];
        let renamed = if let K::Ident(name) = t.kind && role & NAME != 0 { names.get(name) } else { None };
        let mut text = raw;
        let folded;
        let mut consumed = 1;
        if flags & 2 != 0 && role & BOOL != 0 {
            // Unary `!` has lower precedence than a member/call/tag or exponentiation.
            let grouped = matches!(tokens[i + 1].kind, K::Dot | K::QuestionDot | K::LBracket | K::LParen | K::StarStar | K::TemplateHead(_) | K::TemplateNoSub(_)) ||
                i > 0 && matches!(tokens[i - 1].kind, K::New | K::Extends);
            text = match (t.kind == K::True, grouped) { (true, false) => "!0", (false, false) => "!1", (true, true) => "(!0)", _ => "(!1)" };
        } else if flags & 2 != 0 && matches!(t.kind, K::Int(_)) && let Some(n) = folded_integer(tokens, i) &&
            !source[start..tokens[i + 2].span.end as usize].contains(['\n', '\r', '\u{2028}', '\u{2029}'])
        {
            end = tokens[i + 2].span.end as usize;
            consumed = 3;
            folded = n.to_string();
            text = &folded;
        } else if let Some(name) = renamed && role & (SHORTHAND | IMPORT_SHORTHAND) == 0 { text = name; }
        if !whitespace { result.push_str(gap); }
        else if !gap.is_empty() {
            let before = result.len();
            if keep_lines { for b in gap.bytes().filter(|&b| b == b'\n') { result.push(char::from(b)); } }
            if before == result.len() {
                if role & ASI != 0 || i == 0 && source.starts_with("#!") && !raw.is_empty() ||
                    t.has_newline_before && i > 0 && tokens[i - 1].kind == K::Ident("async") { result.push(if keep_lines { '\r' } else { '\n' }); }
                else if let (Some(&left), Some(&right)) = (result.as_bytes().last(), text.as_bytes().first()) &&
                    needs_space(left, right, i != 0 && matches!(tokens[i - 1].kind, K::Regex(_))) { result.push(' '); }
            }
        }
        result.push_str(text);
        if let Some(name) = renamed {
            if role & SHORTHAND != 0 { result.push(':'); result.push_str(name); }
            else if role & EXPORT_SHORTHAND != 0 { result.push_str(" as "); result.push_str(raw); }
            else if role & IMPORT_SHORTHAND != 0 { result.push_str(" as "); result.push_str(name); }
        }
        i += consumed;
    }
    Ok(result)
}
