//! The URL Standard's basic URL parser (with state overrides, for the setters) and the URL
//! serializer, over code points. Ported from whatwg-url v14.2.0's `url-state-machine.js`
//! as `node:url` carried it; validation errors are not reported, as Node reports none.

use std::fmt::Write as _;

use super::encode::{self, C0, FRAGMENT, PATH, QUERY, SPECIAL_QUERY, USERINFO};
use super::host::{self, Host};
use crate::js_runtime::units::Unit;

/// The special schemes and their default ports (`file` has none).
const SPECIAL: [(&str, Option<u16>); 6] =
    [("ftp", Some(21)), ("file", None), ("http", Some(80)), ("https", Some(443)), ("ws", Some(80)), ("wss", Some(443))];

/// Whether `scheme` is special.
pub(crate) fn is_special(scheme: &str) -> bool {
    SPECIAL.iter().any(|&(name, _)| name == scheme)
}

/// The default port of a special scheme.
pub(crate) fn default_port(scheme: &str) -> Option<u16> {
    SPECIAL.iter().find(|&&(name, _)| name == scheme).and_then(|&(_, port)| port)
}

/// A URL's path: an opaque path or a list of segments.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum UrlPath {
    /// The path of a URL that cannot be a base (`mailto:x`).
    Opaque(String),
    /// Segments, each serialized after a `/`.
    List(Vec<String>),
}

/// A URL record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Record {
    pub scheme: String,
    pub username: String,
    pub password: String,
    pub host: Option<Host>,
    pub port: Option<u16>,
    pub path: UrlPath,
    pub query: Option<String>,
    pub fragment: Option<String>,
}

impl Default for Record {
    fn default() -> Self {
        Self {
            scheme: String::new(),
            username: String::new(),
            password: String::new(),
            host: None,
            port: None,
            path: UrlPath::List(Vec::new()),
            query: None,
            fragment: None,
        }
    }
}

impl Record {
    /// Whether the scheme is special.
    pub(crate) fn special(&self) -> bool {
        is_special(&self.scheme)
    }

    /// Whether the username or the password is not empty.
    pub(crate) fn includes_credentials(&self) -> bool {
        !self.username.is_empty() || !self.password.is_empty()
    }

    /// Whether the URL cannot have a username, password or port.
    pub(crate) fn cannot_have_credentials_or_port(&self) -> bool {
        self.host.as_ref().is_none_or(Host::is_empty) || self.scheme == "file"
    }

    /// Whether the path is opaque.
    pub(crate) const fn has_opaque_path(&self) -> bool {
        matches!(self.path, UrlPath::Opaque(_))
    }

    fn segments(&mut self) -> &mut Vec<String> {
        if let UrlPath::Opaque(_) = self.path {
            self.path = UrlPath::List(Vec::new());
        }
        match &mut self.path {
            UrlPath::List(segments) => segments,
            UrlPath::Opaque(_) => unreachable!("the path was just made a list"),
        }
    }

    fn shorten_path(&mut self) {
        let file = self.scheme == "file";
        let segments = self.segments();
        if segments.is_empty() || (file && segments.len() == 1 && is_normalized_drive_letter(&segments[0])) {
            return;
        }
        segments.pop();
    }

    /// Drops the trailing spaces of an opaque path once neither a query nor a fragment
    /// follows it.
    pub(crate) fn strip_trailing_spaces_from_opaque_path(&mut self) {
        if self.query.is_none()
            && self.fragment.is_none()
            && let UrlPath::Opaque(path) = &mut self.path
        {
            path.truncate(path.trim_end_matches(' ').len());
        }
    }

    /// `set the username`.
    pub(crate) fn set_username(&mut self, value: &[u32]) {
        self.username.clear();
        encode::string(value, USERINFO, false, &mut self.username);
    }

    /// `set the password`.
    pub(crate) fn set_password(&mut self, value: &[u32]) {
        self.password.clear();
        encode::string(value, USERINFO, false, &mut self.password);
    }
}

/// Where a URL's components lie in its serialization, so getters slice it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Offsets {
    /// The `:` after the scheme.
    pub scheme_end: u32,
    pub username_start: u32,
    pub username_end: u32,
    pub password_start: u32,
    pub password_end: u32,
    pub host_start: u32,
    pub host_end: u32,
    /// The end of `host[:port]`.
    pub port_end: u32,
    pub path_start: u32,
    /// The `?`, or the end when there is no query.
    pub query_start: u32,
    /// The `#`, or the end when there is no fragment.
    pub fragment_start: u32,
    /// [`HAS_HOST`], [`OPAQUE_PATH`], [`HAS_QUERY`], [`HAS_FRAGMENT`].
    pub flags: u8,
}

/// The host is not null.
pub(crate) const HAS_HOST: u8 = 1;
/// The path is opaque.
pub(crate) const OPAQUE_PATH: u8 = 2;
/// The query is not null.
pub(crate) const HAS_QUERY: u8 = 4;
/// The fragment is not null.
pub(crate) const HAS_FRAGMENT: u8 = 8;
/// The port is not null.
pub(crate) const HAS_PORT: u8 = 16;

/// The URL serializer: the href and the offsets of its components.
pub(crate) fn serialize(url: &Record) -> (String, Offsets) {
    let mut out = String::with_capacity(
        url.scheme.len() + url.path_len() + url.query.as_ref().map_or(0, String::len) + 32,
    );
    let mut at = Offsets::default();
    out.push_str(&url.scheme);
    at.scheme_end = out.len() as u32;
    out.push(':');
    if let Some(host) = &url.host {
        at.flags |= HAS_HOST;
        out.push_str("//");
        at.username_start = out.len() as u32;
        out.push_str(&url.username);
        at.username_end = out.len() as u32;
        if url.password.is_empty() {
            at.password_start = at.username_end;
        } else {
            out.push(':');
            at.password_start = out.len() as u32;
            out.push_str(&url.password);
        }
        at.password_end = out.len() as u32;
        if url.includes_credentials() {
            out.push('@');
        }
        at.host_start = out.len() as u32;
        host.serialize(&mut out);
        at.host_end = out.len() as u32;
        if let Some(port) = url.port {
            at.flags |= HAS_PORT;
            let _ = write!(out, ":{port}");
        }
        at.port_end = out.len() as u32;
    } else {
        let end = out.len() as u32;
        (at.username_start, at.username_end, at.password_start, at.password_end) = (end, end, end, end);
        (at.host_start, at.host_end, at.port_end) = (end, end, end);
        if let UrlPath::List(segments) = &url.path
            && segments.len() > 1
            && segments[0].is_empty()
        {
            out.push_str("/.");
        }
    }
    at.path_start = out.len() as u32;
    match &url.path {
        UrlPath::Opaque(path) => {
            at.flags |= OPAQUE_PATH;
            out.push_str(path);
        }
        UrlPath::List(segments) => {
            for segment in segments {
                out.push('/');
                out.push_str(segment);
            }
        }
    }
    at.query_start = out.len() as u32;
    if let Some(query) = &url.query {
        at.flags |= HAS_QUERY;
        out.push('?');
        out.push_str(query);
    }
    at.fragment_start = out.len() as u32;
    if let Some(fragment) = &url.fragment {
        at.flags |= HAS_FRAGMENT;
        out.push('#');
        out.push_str(fragment);
    }
    (out, at)
}

impl Record {
    fn path_len(&self) -> usize {
        match &self.path {
            UrlPath::Opaque(path) => path.len(),
            UrlPath::List(segments) => segments.iter().map(|segment| segment.len() + 1).sum(),
        }
    }

    /// Rebuilds the record a serialization came from (the setters' starting point). A
    /// host comes back as its serialized text, which every algorithm treats alike.
    pub(crate) fn from_parts(href: &str, at: &Offsets) -> Self {
        let slice = |start: u32, end: u32| href[start as usize..end as usize].to_owned();
        let path = slice(at.path_start, at.query_start);
        Self {
            scheme: slice(0, at.scheme_end),
            username: slice(at.username_start, at.username_end),
            password: slice(at.password_start, at.password_end),
            host: (at.flags & HAS_HOST != 0).then(|| Host::Name(slice(at.host_start, at.host_end))),
            port: (at.flags & HAS_PORT != 0).then(|| href[at.host_end as usize + 1..at.port_end as usize].parse().unwrap_or(0)),
            path: if at.flags & OPAQUE_PATH != 0 {
                UrlPath::Opaque(path)
            } else if path.is_empty() {
                UrlPath::List(Vec::new())
            } else {
                UrlPath::List(path[1..].split('/').map(str::to_owned).collect())
            },
            query: (at.flags & HAS_QUERY != 0).then(|| slice(at.query_start + 1, at.fragment_start)),
            fragment: (at.flags & HAS_FRAGMENT != 0).then(|| href[at.fragment_start as usize + 1..].to_owned()),
        }
    }
}

/// A state of the basic URL parser; the setters start in some of them (`state override`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum State {
    SchemeStart,
    Scheme,
    NoScheme,
    SpecialRelativeOrAuthority,
    PathOrAuthority,
    Relative,
    RelativeSlash,
    SpecialAuthoritySlashes,
    SpecialAuthorityIgnoreSlashes,
    Authority,
    Host,
    Hostname,
    Port,
    File,
    FileSlash,
    FileHost,
    PathStart,
    Path,
    OpaquePath,
    Query,
    Fragment,
}

/// What a state's step does next.
enum Step {
    Continue,
    /// "Return": the algorithm ends with the URL as it is.
    Stop,
    /// Failure.
    Fail,
}

const fn is_alpha(c: u32) -> bool {
    matches!(c, 0x41..=0x5A | 0x61..=0x7A)
}

const fn is_digit(c: u32) -> bool {
    matches!(c, 0x30..=0x39)
}

const fn lower(c: u32) -> u32 {
    if matches!(c, 0x41..=0x5A) { c + 0x20 } else { c }
}

const fn ch(c: u8) -> Option<u32> {
    Some(c as u32)
}

fn is_drive_letter(text: &[u32]) -> bool {
    text.len() == 2 && is_alpha(text[0]) && (text[1] == u32::from(b':') || text[1] == u32::from(b'|'))
}

fn is_normalized_drive_letter(text: &str) -> bool {
    let bytes = text.as_bytes();
    bytes.len() == 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
}

fn is_single_dot(buffer: &[u32]) -> bool {
    match buffer {
        [c] => *c == u32::from(b'.'),
        [p, a, b] => *p == u32::from(b'%') && *a == u32::from(b'2') && lower(*b) == u32::from(b'e'),
        _ => false,
    }
}

fn is_double_dot(buffer: &[u32]) -> bool {
    let dot = |s: &[u32]| is_single_dot(s);
    match buffer.len() {
        2 => dot(&buffer[..1]) && dot(&buffer[1..]),
        4 => (dot(&buffer[..1]) && dot(&buffer[1..])) || (dot(&buffer[..3]) && dot(&buffer[3..])),
        6 => dot(&buffer[..3]) && dot(&buffer[3..]),
        _ => false,
    }
}

fn text(points: &[u32]) -> String {
    points.iter().map(|&cp| char::from_u32(cp).unwrap_or(char::REPLACEMENT_CHARACTER)).collect()
}

struct Machine<'a, U: Unit> {
    input: &'a [U],
    pointer: isize,
    base: Option<&'a Record>,
    url: &'a mut Record,
    state_override: Option<State>,
    state: State,
    buffer: Vec<u32>,
    at_sign_seen: bool,
    inside_brackets: bool,
    password_token_seen: bool,
}

impl<U: Unit> Machine<'_, U> {
    #[inline]
    fn at(&self, index: isize) -> Option<u32> {
        usize::try_from(index).ok().and_then(|index| self.input.get(index)).map(|unit| unit.cp())
    }

    fn run(&mut self) -> bool {
        let len = self.input.len() as isize;
        while self.pointer <= len {
            let c = self.at(self.pointer);
            let step = match self.state {
                State::SchemeStart => self.scheme_start(c),
                State::Scheme => self.scheme(c),
                State::NoScheme => self.no_scheme(c),
                State::SpecialRelativeOrAuthority => self.special_relative_or_authority(c),
                State::PathOrAuthority => self.path_or_authority(c),
                State::Relative => self.relative(c),
                State::RelativeSlash => self.relative_slash(c),
                State::SpecialAuthoritySlashes => self.special_authority_slashes(c),
                State::SpecialAuthorityIgnoreSlashes => self.special_authority_ignore_slashes(c),
                State::Authority => self.authority(c),
                State::Host | State::Hostname => self.host(c),
                State::Port => self.port(c),
                State::File => self.file(c),
                State::FileSlash => self.file_slash(c),
                State::FileHost => self.file_host(c),
                State::PathStart => self.path_start(c),
                State::Path => self.path(c),
                State::OpaquePath => self.opaque_path(c),
                State::Query => self.query(c),
                State::Fragment => self.fragment(c),
            };
            match step {
                Step::Continue => {}
                Step::Stop => return true,
                Step::Fail => return false,
            }
            self.pointer += 1;
        }
        true
    }

    fn scheme_start(&mut self, c: Option<u32>) -> Step {
        match c {
            Some(c) if is_alpha(c) => {
                self.buffer.push(lower(c));
                self.state = State::Scheme;
            }
            _ if self.state_override.is_none() => {
                self.state = State::NoScheme;
                self.pointer -= 1;
            }
            _ => return Step::Fail,
        }
        Step::Continue
    }

    fn scheme(&mut self, c: Option<u32>) -> Step {
        match c {
            Some(c) if is_alpha(c) || is_digit(c) || c == 0x2B || c == 0x2D || c == 0x2E => self.buffer.push(lower(c)),
            Some(0x3A) => {
                let buffer = text(&self.buffer);
                if self.state_override.is_some() {
                    let (was, will) = (self.url.special(), is_special(&buffer));
                    if was != will
                        || ((self.url.includes_credentials() || self.url.port.is_some()) && buffer == "file")
                        || (self.url.scheme == "file" && self.url.host.as_ref().is_some_and(Host::is_empty))
                    {
                        return Step::Stop;
                    }
                }
                self.url.scheme = buffer;
                if self.state_override.is_some() {
                    if self.url.port.is_some() && self.url.port == default_port(&self.url.scheme) {
                        self.url.port = None;
                    }
                    return Step::Stop;
                }
                self.buffer.clear();
                if self.url.scheme == "file" {
                    self.state = State::File;
                } else if self.url.special() && self.base.is_some_and(|base| base.scheme == self.url.scheme) {
                    self.state = State::SpecialRelativeOrAuthority;
                } else if self.url.special() {
                    self.state = State::SpecialAuthoritySlashes;
                } else if self.at(self.pointer + 1) == ch(b'/') {
                    self.state = State::PathOrAuthority;
                    self.pointer += 1;
                } else {
                    self.url.path = UrlPath::Opaque(String::new());
                    self.state = State::OpaquePath;
                }
            }
            _ if self.state_override.is_none() => {
                self.buffer.clear();
                self.state = State::NoScheme;
                self.pointer = -1;
            }
            _ => return Step::Fail,
        }
        Step::Continue
    }

    fn no_scheme(&mut self, c: Option<u32>) -> Step {
        let Some(base) = self.base else { return Step::Fail };
        if base.has_opaque_path() {
            if c != ch(b'#') {
                return Step::Fail;
            }
            self.url.scheme.clone_from(&base.scheme);
            self.url.path = base.path.clone();
            self.url.query.clone_from(&base.query);
            self.url.fragment = Some(String::new());
            self.state = State::Fragment;
        } else if base.scheme == "file" {
            self.state = State::File;
            self.pointer -= 1;
        } else {
            self.state = State::Relative;
            self.pointer -= 1;
        }
        Step::Continue
    }

    fn special_relative_or_authority(&mut self, c: Option<u32>) -> Step {
        if c == ch(b'/') && self.at(self.pointer + 1) == ch(b'/') {
            self.state = State::SpecialAuthorityIgnoreSlashes;
            self.pointer += 1;
        } else {
            self.state = State::Relative;
            self.pointer -= 1;
        }
        Step::Continue
    }

    fn path_or_authority(&mut self, c: Option<u32>) -> Step {
        if c == ch(b'/') {
            self.state = State::Authority;
        } else {
            self.state = State::Path;
            self.pointer -= 1;
        }
        Step::Continue
    }

    fn copy_authority(&mut self) {
        let base = self.base.expect("the relative states run with a base");
        self.url.username.clone_from(&base.username);
        self.url.password.clone_from(&base.password);
        self.url.host.clone_from(&base.host);
        self.url.port = base.port;
    }

    fn relative(&mut self, c: Option<u32>) -> Step {
        let base = self.base.expect("the relative states run with a base");
        self.url.scheme.clone_from(&base.scheme);
        if c == ch(b'/') || (self.url.special() && c == ch(b'\\')) {
            self.state = State::RelativeSlash;
            return Step::Continue;
        }
        self.copy_authority();
        self.url.path = base.path.clone();
        self.url.query.clone_from(&base.query);
        if c == ch(b'?') {
            self.url.query = Some(String::new());
            self.state = State::Query;
        } else if c == ch(b'#') {
            self.url.fragment = Some(String::new());
            self.state = State::Fragment;
        } else if c.is_some() {
            self.url.query = None;
            self.url.segments().pop();
            self.state = State::Path;
            self.pointer -= 1;
        }
        Step::Continue
    }

    fn relative_slash(&mut self, c: Option<u32>) -> Step {
        if self.url.special() && (c == ch(b'/') || c == ch(b'\\')) {
            self.state = State::SpecialAuthorityIgnoreSlashes;
        } else if c == ch(b'/') {
            self.state = State::Authority;
        } else {
            self.copy_authority();
            self.state = State::Path;
            self.pointer -= 1;
        }
        Step::Continue
    }

    fn special_authority_slashes(&mut self, c: Option<u32>) -> Step {
        self.state = State::SpecialAuthorityIgnoreSlashes;
        if c == ch(b'/') && self.at(self.pointer + 1) == ch(b'/') {
            self.pointer += 1;
        } else {
            self.pointer -= 1;
        }
        Step::Continue
    }

    fn special_authority_ignore_slashes(&mut self, c: Option<u32>) -> Step {
        if c != ch(b'/') && c != ch(b'\\') {
            self.state = State::Authority;
            self.pointer -= 1;
        }
        Step::Continue
    }

    fn ends_authority(&self, c: Option<u32>) -> bool {
        c.is_none() || c == ch(b'/') || c == ch(b'?') || c == ch(b'#') || (self.url.special() && c == ch(b'\\'))
    }

    fn authority(&mut self, c: Option<u32>) -> Step {
        if c == ch(b'@') {
            if self.at_sign_seen {
                // A second `@`: the first one becomes part of the userinfo, as `%40`.
                let mut prefixed = vec![0x25, 0x34, 0x30];
                prefixed.extend_from_slice(&self.buffer);
                self.buffer = prefixed;
            }
            self.at_sign_seen = true;
            let buffer = core::mem::take(&mut self.buffer);
            for &cp in &buffer {
                if cp == u32::from(b':') && !self.password_token_seen {
                    self.password_token_seen = true;
                    continue;
                }
                let target = if self.password_token_seen { &mut self.url.password } else { &mut self.url.username };
                encode::code_point(cp, USERINFO, target);
            }
        } else if self.ends_authority(c) {
            if self.at_sign_seen && self.buffer.is_empty() {
                return Step::Fail;
            }
            self.pointer -= self.buffer.len() as isize + 1;
            self.buffer.clear();
            self.state = State::Host;
        } else if let Some(c) = c {
            self.buffer.push(c);
        }
        Step::Continue
    }

    fn host(&mut self, c: Option<u32>) -> Step {
        if self.state_override.is_some() && self.url.scheme == "file" {
            self.pointer -= 1;
            self.state = State::FileHost;
        } else if c == ch(b':') && !self.inside_brackets {
            if self.buffer.is_empty() {
                return Step::Fail;
            }
            if self.state_override == Some(State::Hostname) {
                return Step::Stop;
            }
            let Some(host) = host::parse(&self.buffer, !self.url.special()) else { return Step::Fail };
            self.url.host = Some(host);
            self.buffer.clear();
            self.state = State::Port;
        } else if self.ends_authority(c) {
            self.pointer -= 1;
            if self.url.special() && self.buffer.is_empty() {
                return Step::Fail;
            }
            if self.state_override.is_some()
                && self.buffer.is_empty()
                && (self.url.includes_credentials() || self.url.port.is_some())
            {
                return Step::Stop;
            }
            let Some(host) = host::parse(&self.buffer, !self.url.special()) else { return Step::Fail };
            self.url.host = Some(host);
            self.buffer.clear();
            self.state = State::PathStart;
            if self.state_override.is_some() {
                return Step::Stop;
            }
        } else if let Some(c) = c {
            if c == u32::from(b'[') {
                self.inside_brackets = true;
            } else if c == u32::from(b']') {
                self.inside_brackets = false;
            }
            self.buffer.push(c);
        }
        Step::Continue
    }

    fn port(&mut self, c: Option<u32>) -> Step {
        if let Some(c) = c
            && is_digit(c)
        {
            self.buffer.push(c);
        } else if self.ends_authority(c) || self.state_override.is_some() {
            if !self.buffer.is_empty() {
                let mut port: u32 = 0;
                for &digit in &self.buffer {
                    port = port.saturating_mul(10).saturating_add(digit - 0x30);
                }
                let Ok(port) = u16::try_from(port) else { return Step::Fail };
                self.url.port = if default_port(&self.url.scheme) == Some(port) { None } else { Some(port) };
                self.buffer.clear();
            }
            if self.state_override.is_some() {
                return Step::Stop;
            }
            self.state = State::PathStart;
            self.pointer -= 1;
        } else {
            return Step::Fail;
        }
        Step::Continue
    }

    /// Whether the code points from `pointer` start with a Windows drive letter.
    fn starts_with_drive_letter(&self, pointer: isize) -> bool {
        let remaining = self.input.len() as isize - pointer;
        let (Some(first), Some(second)) = (self.at(pointer), self.at(pointer + 1)) else { return false };
        remaining >= 2
            && is_alpha(first)
            && (second == u32::from(b':') || second == u32::from(b'|'))
            && (remaining == 2 || matches!(self.at(pointer + 2), Some(0x2F | 0x5C | 0x3F | 0x23)))
    }

    fn file(&mut self, c: Option<u32>) -> Step {
        self.url.scheme = "file".to_owned();
        self.url.host = Some(Host::Name(String::new()));
        if c == ch(b'/') || c == ch(b'\\') {
            self.state = State::FileSlash;
        } else if let Some(base) = self.base
            && base.scheme == "file"
        {
            self.url.host.clone_from(&base.host);
            self.url.path = base.path.clone();
            self.url.query.clone_from(&base.query);
            if c == ch(b'?') {
                self.url.query = Some(String::new());
                self.state = State::Query;
            } else if c == ch(b'#') {
                self.url.fragment = Some(String::new());
                self.state = State::Fragment;
            } else if c.is_some() {
                self.url.query = None;
                if self.starts_with_drive_letter(self.pointer) {
                    self.url.path = UrlPath::List(Vec::new());
                } else {
                    self.url.shorten_path();
                }
                self.state = State::Path;
                self.pointer -= 1;
            }
        } else {
            self.state = State::Path;
            self.pointer -= 1;
        }
        Step::Continue
    }

    fn file_slash(&mut self, c: Option<u32>) -> Step {
        if c == ch(b'/') || c == ch(b'\\') {
            self.state = State::FileHost;
            return Step::Continue;
        }
        if let Some(base) = self.base
            && base.scheme == "file"
        {
            if !self.starts_with_drive_letter(self.pointer)
                && let UrlPath::List(segments) = &base.path
                && let Some(first) = segments.first()
                && is_normalized_drive_letter(first)
            {
                let first = first.clone();
                self.url.segments().push(first);
            }
            self.url.host.clone_from(&base.host);
        }
        self.state = State::Path;
        self.pointer -= 1;
        Step::Continue
    }

    fn file_host(&mut self, c: Option<u32>) -> Step {
        if !(c.is_none() || matches!(c, Some(0x2F | 0x5C | 0x3F | 0x23))) {
            if let Some(c) = c {
                self.buffer.push(c);
            }
            return Step::Continue;
        }
        self.pointer -= 1;
        if self.state_override.is_none() && is_drive_letter(&self.buffer) {
            // The buffer is kept: the path state takes it as the first segment.
            self.state = State::Path;
        } else if self.buffer.is_empty() {
            self.url.host = Some(Host::Name(String::new()));
            if self.state_override.is_some() {
                return Step::Stop;
            }
            self.state = State::PathStart;
        } else {
            let Some(mut host) = host::parse(&self.buffer, !self.url.special()) else { return Step::Fail };
            if host == Host::Name("localhost".to_owned()) {
                host = Host::Name(String::new());
            }
            self.url.host = Some(host);
            if self.state_override.is_some() {
                return Step::Stop;
            }
            self.buffer.clear();
            self.state = State::PathStart;
        }
        Step::Continue
    }

    fn path_start(&mut self, c: Option<u32>) -> Step {
        if self.url.special() {
            self.state = State::Path;
            if c != ch(b'/') && c != ch(b'\\') {
                self.pointer -= 1;
            }
        } else if self.state_override.is_none() && c == ch(b'?') {
            self.url.query = Some(String::new());
            self.state = State::Query;
        } else if self.state_override.is_none() && c == ch(b'#') {
            self.url.fragment = Some(String::new());
            self.state = State::Fragment;
        } else if c.is_some() {
            self.state = State::Path;
            if c != ch(b'/') {
                self.pointer -= 1;
            }
        } else if self.state_override.is_some() && self.url.host.is_none() {
            self.url.segments().push(String::new());
        }
        Step::Continue
    }

    fn path(&mut self, c: Option<u32>) -> Step {
        let special = self.url.special();
        let slash = c == ch(b'/') || (special && c == ch(b'\\'));
        if c.is_none() || slash || (self.state_override.is_none() && (c == ch(b'?') || c == ch(b'#'))) {
            if is_double_dot(&self.buffer) {
                self.url.shorten_path();
                if !slash {
                    self.url.segments().push(String::new());
                }
            } else if is_single_dot(&self.buffer) {
                if !slash {
                    self.url.segments().push(String::new());
                }
            } else {
                let first = self.url.segments().is_empty();
                if self.url.scheme == "file" && first && is_drive_letter(&self.buffer) {
                    self.buffer[1] = u32::from(b':');
                }
                let segment = text(&self.buffer);
                self.url.segments().push(segment);
            }
            self.buffer.clear();
            if c == ch(b'?') {
                self.url.query = Some(String::new());
                self.state = State::Query;
            }
            if c == ch(b'#') {
                self.url.fragment = Some(String::new());
                self.state = State::Fragment;
            }
        } else if let Some(c) = c {
            let buffer = &mut self.buffer;
            encode::each_byte(c, PATH, |byte| buffer.push(u32::from(byte)));
        }
        Step::Continue
    }

    fn opaque_path(&mut self, c: Option<u32>) -> Step {
        let UrlPath::Opaque(path) = &mut self.url.path else { return Step::Fail };
        match c {
            Some(0x3F) => {
                self.url.query = Some(String::new());
                self.state = State::Query;
            }
            Some(0x23) => {
                self.url.fragment = Some(String::new());
                self.state = State::Fragment;
            }
            Some(0x20) => {
                let next = self.input.get(self.pointer as usize + 1).map(|unit| unit.cp());
                path.push_str(if matches!(next, Some(0x3F | 0x23)) { "%20" } else { " " });
            }
            Some(c) => encode::code_point(c, C0, path),
            None => {}
        }
        Step::Continue
    }

    fn query(&mut self, c: Option<u32>) -> Step {
        if (self.state_override.is_none() && c == ch(b'#')) || c.is_none() {
            let set = if self.url.special() { SPECIAL_QUERY } else { QUERY };
            let query = self.url.query.get_or_insert_with(String::new);
            encode::string(&self.buffer, set, false, query);
            self.buffer.clear();
            if c == ch(b'#') {
                self.url.fragment = Some(String::new());
                self.state = State::Fragment;
            }
        } else if let Some(c) = c {
            self.buffer.push(c);
        }
        Step::Continue
    }

    fn fragment(&mut self, c: Option<u32>) -> Step {
        if let Some(c) = c {
            encode::code_point(c, FRAGMENT, self.url.fragment.get_or_insert_with(String::new));
        }
        Step::Continue
    }
}

/// `input` without its tab and newline code points, if it holds any.
fn without_tabs_and_newlines<U: Unit>(input: &[U]) -> Option<Vec<U>> {
    let strip = |unit: &U| matches!(unit.cp(), 0x09 | 0x0A | 0x0D);
    input.iter().any(strip).then(|| input.iter().copied().filter(|unit| !strip(unit)).collect())
}

fn run<U: Unit>(input: &[U], base: Option<&Record>, url: &mut Record, state_override: Option<State>) -> bool {
    let mut machine = Machine {
        input,
        pointer: 0,
        base,
        url,
        state_override,
        state: state_override.unwrap_or(State::SchemeStart),
        buffer: Vec::new(),
        at_sign_seen: false,
        inside_brackets: false,
        password_token_seen: false,
    };
    machine.run()
}

/// The basic URL parser without a URL or state override: `input` against `base`.
pub(in crate::js_runtime) fn parse<U: Unit>(input: &[U], base: Option<&Record>) -> Option<Record> {
    let start = input.iter().position(|unit| unit.cp() > 0x20).unwrap_or(input.len());
    let end = input.iter().rposition(|unit| unit.cp() > 0x20).map_or(start, |end| end + 1);
    let input = &input[start..end];
    let mut url = Record::default();
    let ok = match without_tabs_and_newlines(input) {
        Some(filtered) => run(&filtered, base, &mut url, None),
        None => run(input, base, &mut url, None),
    };
    ok.then_some(url)
}

/// The basic URL parser on `url` with a state override (the setters); whether it did not
/// fail.
pub(in crate::js_runtime) fn parse_into<U: Unit>(input: &[U], url: &mut Record, state: State) -> bool {
    match without_tabs_and_newlines(input) {
        Some(filtered) => run(&filtered, None, url, Some(state)),
        None => run(input, None, url, Some(state)),
    }
}
