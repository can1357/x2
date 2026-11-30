//! Prolog grammar: the XML/text declaration, DOCTYPE and markup declarations.
//!
//! Declarations are scanned as expat's prolog tokens; each handler event carries the
//! position of the token at which expat reports it.

use core::hint::cold_path;

use super::errors as code;
use super::scan::{Fail, Scan, Src};
use super::text::{is_char, is_name_char, is_name_start, is_pubid_char, is_space};

/// A content-particle quantifier (`XML_CQUANT_*`).
#[derive(Clone, Copy)]
pub(super) enum Quant {
    None = 0,
    Opt = 1,
    Rep = 2,
    Plus = 3,
}

impl Quant {
    const fn of(c: char) -> Self {
        match c {
            '?' => Self::Opt,
            '*' => Self::Rep,
            '+' => Self::Plus,
            _ => Self::None,
        }
    }
}

/// An element content model (`XML_CTYPE_*` with children).
pub(super) enum Model {
    Empty,
    Any,
    Mixed(Vec<String>, Quant),
    Name(String, Quant),
    Seq(Vec<Self>, Quant),
    Choice(Vec<Self>, Quant),
}

impl Drop for Model {
    fn drop(&mut self) {
        // Groups nest without bound (`((((a))))`): dropping the children recursively could
        // exhaust the native stack, so nested groups are emptied into a work list instead.
        let (Self::Seq(children, _) | Self::Choice(children, _)) = self else {
            return;
        };
        let mut pending = core::mem::take(children);
        while let Some(mut model) = pending.pop() {
            if let Self::Seq(children, _) | Self::Choice(children, _) = &mut model {
                pending.append(children);
            }
        }
    }
}

/// One prolog token.
pub(super) enum Tok {
    S,
    Name(String),
    NameQuant(String, Quant),
    Pound(String),
    /// A quoted literal: its raw characters and the index of the first one.
    Literal(Vec<char>, usize),
    Open,
    Close(Quant),
    Or,
    Comma,
    Percent,
    PeRef(String),
    DeclOpen(String),
    Gt,
    Lsqb,
    Rsqb,
    Pi(String, String),
    Comment(String),
    CondOpen,
}

/// A token and its extent.
pub(super) struct Token {
    pub(super) tok: Tok,
    pub(super) start: usize,
    pub(super) end: usize,
}

const fn invalid<T>(at: usize) -> Scan<T> {
    Err(Fail::Err(code::INVALID_TOKEN, at))
}

const fn syntax<T>(at: usize) -> Scan<T> {
    Err(Fail::Err(code::SYNTAX, at))
}

/// A DTD name (colons always allowed, digits allowed first for name tokens).
fn dtd_name(src: &Src<'_>, index: usize) -> Scan<(String, usize)> {
    let mut name = String::new();
    let mut j = index;
    loop {
        let c = src.at(j)?;
        if is_name_char(c) || c == ':' {
            name.push(c);
            j += 1;
        } else {
            return Ok((name, j));
        }
    }
}

/// Scans one prolog token at `index`.
pub(super) fn token(src: &Src<'_>, index: usize) -> Scan<Token> {
    let c = src.at(index)?;
    let single = |tok: Tok| {
        Ok(Token {
            tok,
            start: index,
            end: index + 1,
        })
    };
    match c {
        c if is_space(c) => {
            let mut j = index;
            while let Some(&c) = src.s.get(j) {
                if !is_space(c) {
                    break;
                }
                j += 1;
            }
            if j == src.s.len() && !src.fin {
                return Err(Fail::More);
            }
            Ok(Token {
                tok: Tok::S,
                start: index,
                end: j,
            })
        }
        '<' => match src.at(index + 1)? {
            '!' => match src.at(index + 2)? {
                '-' => {
                    if src.at(index + 3)? != '-' {
                        return invalid(index + 3);
                    }
                    match src.comment(index)? {
                        super::scan::Unit::Comment { end, text } => Ok(Token {
                            tok: Tok::Comment(text),
                            start: index,
                            end,
                        }),
                        _ => unreachable!("comment scanner yields comments"),
                    }
                }
                '[' => Ok(Token {
                    tok: Tok::CondOpen,
                    start: index,
                    end: index + 3,
                }),
                c if is_name_start(c) || c == ':' => {
                    let (name, j) = dtd_name(src, index + 2)?;
                    let next = src.at(j)?;
                    if !is_space(next) {
                        return invalid(j);
                    }
                    Ok(Token {
                        tok: Tok::DeclOpen(name),
                        start: index,
                        end: j,
                    })
                }
                _ => invalid(index + 2),
            },
            '?' => match src.pi(index)? {
                super::scan::Unit::Pi { end, target, data } => Ok(Token {
                    tok: Tok::Pi(target, data),
                    start: index,
                    end,
                }),
                _ => unreachable!("PI scanner yields PIs"),
            },
            _ => invalid(index + 1),
        },
        '"' | '\'' => {
            let mut j = index + 1;
            loop {
                let ch = src.at(j)?;
                if ch == c {
                    break;
                }
                if !is_char(ch) {
                    return invalid(j);
                }
                j += 1;
            }
            Ok(Token {
                tok: Tok::Literal(src.s[index + 1..j].to_vec(), index + 1),
                start: index,
                end: j + 1,
            })
        }
        '(' => single(Tok::Open),
        ')' => {
            let next = src.s.get(index + 1).copied();
            match next {
                None if !src.fin => Err(Fail::More),
                Some(q @ ('?' | '*' | '+')) => Ok(Token {
                    tok: Tok::Close(Quant::of(q)),
                    start: index,
                    end: index + 2,
                }),
                _ => single(Tok::Close(Quant::None)),
            }
        }
        '|' => single(Tok::Or),
        ',' => single(Tok::Comma),
        '>' => single(Tok::Gt),
        '[' => single(Tok::Lsqb),
        ']' => single(Tok::Rsqb),
        '%' => {
            let next = src.at(index + 1)?;
            if is_space(next) {
                return single(Tok::Percent);
            }
            if !(is_name_start(next) || next == ':') {
                return invalid(index + 1);
            }
            let (name, j) = dtd_name(src, index + 1)?;
            if src.at(j)? != ';' {
                return invalid(j);
            }
            Ok(Token {
                tok: Tok::PeRef(name),
                start: index,
                end: j + 1,
            })
        }
        '#' => {
            let next = src.at(index + 1)?;
            if !is_name_start(next) {
                return invalid(index + 1);
            }
            let (name, j) = dtd_name(src, index + 1)?;
            Ok(Token {
                tok: Tok::Pound(name),
                start: index,
                end: j,
            })
        }
        c if is_name_char(c) || c == ':' => {
            let (name, j) = dtd_name(src, index)?;
            let next = src.s.get(j).copied();
            match next {
                None if !src.fin => Err(Fail::More),
                Some(q @ ('?' | '*' | '+')) => Ok(Token {
                    tok: Tok::NameQuant(name, Quant::of(q)),
                    start: index,
                    end: j + 1,
                }),
                _ => Ok(Token {
                    tok: Tok::Name(name),
                    start: index,
                    end: j,
                }),
            }
        }
        _ => invalid(index),
    }
}

/// A parsed XML or text declaration.
pub(super) struct XmlDecl {
    pub(super) version: Option<String>,
    pub(super) encoding: Option<(String, usize)>,
    pub(super) standalone: i32,
    pub(super) end: usize,
}

/// Parses `<?xml ...?>` at `index` (already known to start with `<?xml`).
pub(super) fn xml_decl(src: &Src<'_>, index: usize, text_decl: bool) -> Scan<XmlDecl> {
    let error = if text_decl {
        code::TEXT_DECL
    } else {
        code::XML_DECL
    };
    let bad = |at: usize| Err(Fail::Err(error, at));
    let mut j = index + 5;
    let mut decl = XmlDecl {
        version: None,
        encoding: None,
        standalone: -1,
        end: 0,
    };
    let mut stage = 0;
    loop {
        let spaced = is_space(src.at(j)?);
        j = src.skip_space(j)?;
        let c = src.at(j)?;
        if c == '?' {
            if src.at(j + 1)? != '>' {
                return bad(j + 1);
            }
            if (!text_decl && decl.version.is_none()) || (text_decl && decl.encoding.is_none()) {
                return bad(j);
            }
            decl.end = j + 2;
            return Ok(decl);
        }
        if !spaced {
            return bad(j);
        }
        let name_at = j;
        let mut name = String::new();
        loop {
            let c = src.at(j)?;
            if is_space(c) || c == '=' || c == '?' || c == '"' || c == '\'' {
                break;
            }
            name.push(c);
            j += 1;
        }
        if name.is_empty() {
            return bad(j);
        }
        j = src.skip_space(j)?;
        if src.at(j)? != '=' {
            return bad(name_at);
        }
        j = src.skip_space(j + 1)?;
        let quote = src.at(j)?;
        if quote != '"' && quote != '\'' {
            return bad(name_at);
        }
        let value_at = j + 1;
        j = value_at;
        let mut value = String::new();
        loop {
            let c = src.at(j)?;
            if c == quote {
                break;
            }
            value.push(c);
            j += 1;
        }
        j += 1;
        let first_bad = |valid: &dyn Fn(usize, char) -> bool| {
            value
                .chars()
                .enumerate()
                .find(|&(k, c)| !valid(k, c))
                .map(|(k, _)| value_at + k)
        };
        match name.as_str() {
            "version" if stage == 0 => {
                if value.is_empty() {
                    return bad(value_at);
                }
                if let Some(at) = first_bad(&|_, c| {
                    c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | ':' | '-')
                }) {
                    return bad(at);
                }
                decl.version = Some(value);
                stage = 1;
            }
            "encoding" if stage <= 1 && (stage == 1 || text_decl) => {
                if value.is_empty() {
                    return bad(value_at);
                }
                if let Some(at) = first_bad(&|k, c| {
                    c.is_ascii_alphabetic()
                        || (k > 0 && (c.is_ascii_digit() || matches!(c, '.' | '_' | '-')))
                }) {
                    return bad(at);
                }
                decl.encoding = Some((value, value_at));
                stage = 2;
            }
            "standalone" if !text_decl && (stage == 1 || stage == 2) => {
                decl.standalone = match value.as_str() {
                    "yes" => 1,
                    "no" => 0,
                    _ => return bad(value_at),
                };
                stage = 3;
            }
            _ => return bad(name_at),
        }
    }
}

/// An attribute definition of an `ATTLIST` declaration.
pub(super) struct AttributeDecl {
    pub(super) name: String,
    pub(super) kind: String,
    /// The raw default literal and the index of its first character.
    pub(super) default: Option<(Vec<char>, usize)>,
    pub(super) required: bool,
    pub(super) at: usize,
}

/// A parsed markup declaration, with every token for default reporting.
pub(super) enum Decl {
    Element {
        name: String,
        model: Model,
        at: usize,
    },
    Attlist {
        element: String,
        attributes: Vec<AttributeDecl>,
    },
    Entity {
        name: String,
        parameter: bool,
        value: Option<(Vec<char>, usize)>,
        system: Option<String>,
        public: Option<String>,
        notation: Option<String>,
        at: usize,
    },
    Notation {
        name: String,
        system: Option<String>,
        public: Option<String>,
        at: usize,
    },
}

/// Tokens of one declaration being parsed, skipping white space.
pub(super) struct Cursor<'a, 'b> {
    pub(super) src: &'a Src<'b>,
    pub(super) index: usize,
    /// Every token, white space included: `(start, end)`.
    pub(super) tokens: Vec<(usize, usize)>,
}

impl Cursor<'_, '_> {
    /// The next token, white space skipped; `spaced` reports whether some preceded it.
    pub(super) fn next_spaced(&mut self) -> Scan<(Token, bool)> {
        let mut spaced = false;
        loop {
            let token = token(self.src, self.index)?;
            self.index = token.end;
            self.tokens.push((token.start, token.end));
            if matches!(token.tok, Tok::S) {
                spaced = true;
                continue;
            }
            return Ok((token, spaced));
        }
    }

    fn next(&mut self) -> Scan<Token> {
        Ok(self.next_spaced()?.0)
    }

    /// The next token, which white space must precede.
    fn after_space(&mut self) -> Scan<Token> {
        let (token, spaced) = self.next_spaced()?;
        if !spaced {
            return syntax(token.start);
        }
        Ok(token)
    }

    pub(super) fn name(&mut self) -> Scan<(String, usize)> {
        let token = self.after_space()?;
        match token.tok {
            Tok::Name(name) => Ok((name, token.start)),
            _ => syntax(token.start),
        }
    }

    fn literal(&mut self) -> Scan<(Vec<char>, usize, usize)> {
        let token = self.after_space()?;
        match token.tok {
            Tok::Literal(chars, at) => Ok((chars, at, token.start)),
            _ => syntax(token.start),
        }
    }

    fn close(&mut self) -> Scan<usize> {
        let token = self.next()?;
        match token.tok {
            Tok::Gt => Ok(token.start),
            _ => syntax(token.start),
        }
    }
}

/// Validates a public identifier literal.
fn public_id(chars: &[char], at: usize) -> Scan<String> {
    if let Some(k) = chars.iter().position(|&c| !is_pubid_char(c)) {
        return Err(Fail::Err(code::PUBLICID, at + k));
    }
    // Public identifiers are normalized: runs of white space become one space, trimmed.
    let text: String = chars.iter().collect();
    Ok(text.split_whitespace().collect::<Vec<_>>().join(" "))
}

/// `SYSTEM "s"` or `PUBLIC "p" "s"` after the keyword token; `system_optional` for notations.
/// Returns `(system, public, position of the system literal)`.
pub(super) fn external_id(
    cursor: &mut Cursor<'_, '_>,
    keyword: &str,
    system_optional: bool,
) -> Scan<(Option<String>, Option<String>, Option<usize>)> {
    if keyword == "SYSTEM" {
        let (chars, _, start) = cursor.literal()?;
        return Ok((Some(chars.iter().collect()), None, Some(start)));
    }
    let (chars, at, _) = cursor.literal()?;
    let public = public_id(&chars, at)?;
    if system_optional {
        let save = (cursor.index, cursor.tokens.len());
        let (token, spaced) = cursor.next_spaced()?;
        if let Tok::Literal(chars, _) = token.tok {
            if !spaced {
                return syntax(token.start);
            }
            return Ok((
                Some(chars.iter().collect()),
                Some(public),
                Some(token.start),
            ));
        }
        cursor.index = save.0;
        cursor.tokens.truncate(save.1);
        return Ok((None, Some(public), None));
    }
    let (chars, _, start) = cursor.literal()?;
    Ok((Some(chars.iter().collect()), Some(public), Some(start)))
}

/// Parses the declaration whose `<!NAME` token was already read into `cursor`.
pub(super) fn declaration(
    cursor: &mut Cursor<'_, '_>,
    keyword: &str,
    open_at: usize,
) -> Scan<Decl> {
    match keyword {
        "ENTITY" => entity(cursor),
        "ELEMENT" => element(cursor),
        "ATTLIST" => attlist(cursor),
        "NOTATION" => notation(cursor),
        _ => syntax(open_at),
    }
}

fn entity(cursor: &mut Cursor<'_, '_>) -> Scan<Decl> {
    let mut token = cursor.after_space()?;
    let parameter = matches!(token.tok, Tok::Percent);
    if parameter {
        token = cursor.after_space()?;
    }
    let Tok::Name(name) = token.tok else {
        return syntax(token.start);
    };
    let token = cursor.after_space()?;
    match token.tok {
        Tok::Literal(chars, at) => {
            cursor.close()?;
            Ok(Decl::Entity {
                name,
                parameter,
                value: Some((chars, at)),
                system: None,
                public: None,
                notation: None,
                at: token.start,
            })
        }
        Tok::Name(keyword) if keyword == "SYSTEM" || keyword == "PUBLIC" => {
            let (system, public, _) = external_id(cursor, &keyword, false)?;
            let (next, spaced) = cursor.next_spaced()?;
            match next.tok {
                Tok::Gt => Ok(Decl::Entity {
                    name,
                    parameter,
                    value: None,
                    system,
                    public,
                    notation: None,
                    at: next.start,
                }),
                Tok::Name(ndata) if ndata == "NDATA" && spaced && !parameter => {
                    let (notation, at) = cursor.name()?;
                    cursor.close()?;
                    Ok(Decl::Entity {
                        name,
                        parameter,
                        value: None,
                        system,
                        public,
                        notation: Some(notation),
                        at,
                    })
                }
                _ => syntax(next.start),
            }
        }
        _ => syntax(token.start),
    }
}

fn notation(cursor: &mut Cursor<'_, '_>) -> Scan<Decl> {
    let (name, _) = cursor.name()?;
    let token = cursor.after_space()?;
    let keyword = match token.tok {
        Tok::Name(keyword) if keyword == "SYSTEM" || keyword == "PUBLIC" => keyword,
        _ => return syntax(token.start),
    };
    let (system, public, system_at) = external_id(cursor, &keyword, true)?;
    let close = cursor.close()?;
    Ok(Decl::Notation {
        name,
        system,
        public,
        at: system_at.unwrap_or(close),
    })
}

fn element(cursor: &mut Cursor<'_, '_>) -> Scan<Decl> {
    let (name, _) = cursor.name()?;
    let token = cursor.after_space()?;
    let (model, at) = match token.tok {
        Tok::Name(keyword) if keyword == "EMPTY" => (Model::Empty, token.start),
        Tok::Name(keyword) if keyword == "ANY" => (Model::Any, token.start),
        Tok::Open => group(cursor)?,
        _ => return syntax(token.start),
    };
    cursor.close()?;
    Ok(Decl::Element { name, model, at })
}

/// A content-model group still being read: its particles so far and its separator
/// (`Some(true)` for `|`, `Some(false)` for `,`).
struct Frame {
    children: Vec<Model>,
    separator: Option<bool>,
}

impl Frame {
    const fn new() -> Self {
        Self {
            children: Vec::new(),
            separator: None,
        }
    }
}

/// A parenthesized content model after its `(`; returns the model and the closing token.
///
/// Nested groups are kept on an explicit stack: a model may nest arbitrarily deep.
fn group(cursor: &mut Cursor<'_, '_>) -> Scan<(Model, usize)> {
    let mut frames = vec![Frame::new()];
    // `token` starts the next particle of the innermost open group.
    let mut token = cursor.next()?;
    loop {
        // Only the outermost group can be mixed content (`(#PCDATA | a)*`), as in expat.
        let outermost = frames.len() == 1 && frames[0].children.is_empty();
        let mut completed = match token.tok {
            Tok::Pound(keyword) if outermost => return mixed(cursor, &keyword, token.start),
            Tok::Open => {
                frames.push(Frame::new());
                token = cursor.next()?;
                continue;
            }
            Tok::Name(name) => Model::Name(name, Quant::None),
            Tok::NameQuant(name, quant) => Model::Name(name, quant),
            _ => return syntax(token.start),
        };
        token = loop {
            frames
                .last_mut()
                .expect("an open group")
                .children
                .push(completed);
            let next = cursor.next()?;
            match next.tok {
                Tok::Close(quant) => {
                    let frame = frames.pop().expect("an open group");
                    let model = if frame.separator == Some(true) {
                        Model::Choice(frame.children, quant)
                    } else {
                        Model::Seq(frame.children, quant)
                    };
                    if frames.is_empty() {
                        return Ok((model, next.start));
                    }
                    completed = model;
                }
                Tok::Or | Tok::Comma => {
                    let choice = matches!(next.tok, Tok::Or);
                    let frame = frames.last_mut().expect("an open group");
                    if frame.separator.is_some_and(|previous| previous != choice) {
                        cold_path();
                        return syntax(next.start);
                    }
                    frame.separator = Some(choice);
                    break cursor.next()?;
                }
                _ => {
                    cold_path();
                    return syntax(next.start);
                }
            }
        };
    }
}

/// The rest of a mixed content model (`(#PCDATA | a | b)*`) after its `#keyword` at `at`;
/// returns the model and the closing token.
fn mixed(cursor: &mut Cursor<'_, '_>, keyword: &str, at: usize) -> Scan<(Model, usize)> {
    if keyword != "PCDATA" {
        return syntax(at);
    }
    let mut names = Vec::new();
    loop {
        let token = cursor.next()?;
        match token.tok {
            Tok::Close(quant) => {
                let quant = match quant {
                    Quant::None if names.is_empty() => Quant::None,
                    Quant::Rep => Quant::Rep,
                    _ => return syntax(token.start),
                };
                return Ok((Model::Mixed(names, quant), token.start));
            }
            Tok::Or => {
                let token = cursor.next()?;
                match token.tok {
                    Tok::Name(name) => names.push(name),
                    _ => return syntax(token.start),
                }
            }
            _ => return syntax(token.start),
        }
    }
}

fn attlist(cursor: &mut Cursor<'_, '_>) -> Scan<Decl> {
    let (element, _) = cursor.name()?;
    let mut attributes = Vec::new();
    loop {
        let (token, spaced) = cursor.next_spaced()?;
        let name = match token.tok {
            Tok::Gt => {
                return Ok(Decl::Attlist {
                    element,
                    attributes,
                });
            }
            Tok::Name(name) if spaced => name,
            _ => return syntax(token.start),
        };
        let token = cursor.after_space()?;
        let kind = match token.tok {
            Tok::Name(keyword)
                if matches!(
                    keyword.as_str(),
                    "CDATA"
                        | "ID"
                        | "IDREF"
                        | "IDREFS"
                        | "ENTITY"
                        | "ENTITIES"
                        | "NMTOKEN"
                        | "NMTOKENS"
                ) =>
            {
                keyword
            }
            Tok::Name(keyword) if keyword == "NOTATION" => {
                let open = cursor.after_space()?;
                if !matches!(open.tok, Tok::Open) {
                    return syntax(open.start);
                }
                format!("NOTATION{}", enumeration(cursor)?)
            }
            Tok::Open => enumeration(cursor)?,
            _ => return syntax(token.start),
        };
        let token = cursor.after_space()?;
        let (default, required, at) = match token.tok {
            Tok::Pound(keyword) if keyword == "REQUIRED" => (None, true, token.start),
            Tok::Pound(keyword) if keyword == "IMPLIED" => (None, false, token.start),
            Tok::Pound(keyword) if keyword == "FIXED" => {
                let (chars, at, start) = cursor.literal()?;
                (Some((chars, at)), true, start)
            }
            Tok::Literal(chars, at) => (Some((chars, at)), false, token.start),
            _ => return syntax(token.start),
        };
        attributes.push(AttributeDecl {
            name,
            kind,
            default,
            required,
            at,
        });
    }
}

/// `(a|b|c)` after its `(`, rendered without white space.
fn enumeration(cursor: &mut Cursor<'_, '_>) -> Scan<String> {
    let mut text = String::from("(");
    loop {
        let token = cursor.next()?;
        match token.tok {
            Tok::Name(name) => text.push_str(&name),
            _ => return syntax(token.start),
        }
        let token = cursor.next()?;
        match token.tok {
            Tok::Or => text.push('|'),
            Tok::Close(Quant::None) => {
                text.push(')');
                return Ok(text);
            }
            _ => return syntax(token.start),
        }
    }
}

/// Expands character references and validates an entity value literal; parameter-entity
/// references are illegal in the internal subset.
pub(super) fn entity_value(chars: &[char], at: usize) -> Scan<Vec<char>> {
    let view = Src {
        s: chars,
        ns: false,
        fin: true,
    };
    let mut value = Vec::with_capacity(chars.len());
    let mut index = 0;
    while index < chars.len() {
        match chars[index] {
            '\r' => {
                value.push('\n');
                index += if chars.get(index + 1) == Some(&'\n') {
                    2
                } else {
                    1
                };
            }
            '%' => return Err(Fail::Err(code::PARAM_ENTITY_REF, at + index)),
            '&' => match view.reference(index) {
                Ok((super::scan::Reference::Char(ch), end)) => {
                    value.push(ch);
                    index = end;
                }
                Ok((super::scan::Reference::Name(_), end)) => {
                    value.extend_from_slice(&chars[index..end]);
                    index = end;
                }
                Err(Fail::Err(code, k)) => return Err(Fail::Err(code, at + k)),
                Err(Fail::More) => return invalid(at + chars.len()),
            },
            _ => {
                value.push(chars[index]);
                index += 1;
            }
        }
    }
    Ok(value)
}
