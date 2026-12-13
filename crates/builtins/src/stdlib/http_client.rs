//! `http.client`, ported (docs/roadmap/stdlib-in-rust.md, P3 item 3.9; ADR 0217, ADR 0228).
//!
//! The source's imports, functions and classes are the members file
//! `http_client/members.py`; its `import ssl` is a `lazy import`, and `HTTPSConnection` (the
//! source's `else:` branch of that import) is defined when the interpreter can find `_ssl`,
//! so plain HTTP does not load OpenSSL. `__all__`, the connection-state strings, the
//! `HTTPStatus` members the source copies into its globals, `responses`, the limits, the
//! validators the source compiles, `_METHODS_EXPECTING_BODY` and `error` are bound in Rust.
//!
//! Natives run what every request runs where they measured faster than the compiled source
//! ([`super::port::methods`]): `parse_headers` (the module function; the members' function
//! stays behind it as the source) and the connection's request path (`putrequest`,
//! `putheader`, `endheaders`, `_send_output`, `send` and the helpers they call); the
//! response keeps its source's methods. They follow their source through the attribute and call protocols and
//! read the module's globals at call time (`_MAXLINE`, `_is_legal_header_name`,
//! `_read_headers`, ...), so overrides and patches behave as with the source.
//! `parse_headers` reads the fields of a plain header block itself when the globals it would
//! call are the module's own: from an exact `BufferedReader`'s read-ahead without copying, or
//! line by line through `readline`; any other block goes to `_parse_header_lines` (the
//! `email` parser), as the source does.

use objects::compare::RichOp;
use objects::list::{self, List};
use objects::string::{self, Str};
use objects::{BuiltinType, Gc, PyResult, Rt, container, descr, dict, tuple};
use vm::binding::{MethodDef, Name, This, Value, native, protocol};
use vm::import::{LibraryPort, PortModule};
use vm::{StateKey, VmThread};

use super::port::methods::{self, call_original};
use super::port::ops::{self, add, call, get, set, text, truthy};
use super::port::{attr, bind, import, lookup, members, reserve, str_list, take};

/// The `http.client` port.
pub static PORT: LibraryPort = LibraryPort {
    name: "http.client",
    doc: Some(DOC),
    imports: &[],
    natives: &[],
    exec,
};

/// The module docstring.
const DOC: &str = "HTTP/1.1 client library\n\n<intro stuff goes here>\n<other stuff, too>\n\nHTTPConnection goes through a number of \"states\", which define when a client\nmay legally make another request or fetch the response for a particular\nrequest. This diagram details these state transitions:\n\n    (null)\n      |\n      | HTTPConnection()\n      v\n    Idle\n      |\n      | putrequest()\n      v\n    Request-started\n      |\n      | ( putheader() )*  endheaders()\n      v\n    Request-sent\n      |\\_____________________________\n      |                              | getresponse() raises\n      | response = getresponse()     | ConnectionError\n      v                              v\n    Unread-response                Idle\n    [Response-headers-read]\n      |\\____________________\n      |                     |\n      | response.read()     | putrequest()\n      v                     v\n    Idle                  Req-started-unread-response\n                     ______/|\n                   /        |\n   response.read() |        | ( putheader() )*  endheaders()\n                   v        v\n       Request-started    Req-sent-unread-response\n                            |\n                            | response.read()\n                            v\n                          Request-sent\n\nThis diagram presents the following rules:\n  -- a second request may not be started until {response-headers-read}\n  -- a response [object] cannot be retrieved until {request-sent}\n  -- there is no differentiation between an unread response body and a\n     partially read response body\n\nNote: this enforcement is applied by the HTTPConnection class. The\n      HTTPResponse class does not enforce this state machine, which\n      implies sophisticated clients may accelerate the request/response\n      pipeline. Caution should be taken, though: accelerating the states\n      beyond the above pattern may imply knowledge of the server's\n      connection-close behavior for certain requests. For example, it\n      is impossible to tell whether the server will close the connection\n      UNTIL the response headers have been read; this means that further\n      requests cannot be placed into the pipeline until it is known that\n      the server will NOT be closing the connection.\n\nLogical State                  __state            __response\n-------------                  -------            ----------\nIdle                           _CS_IDLE           None\nRequest-started                _CS_REQ_STARTED    None\nRequest-sent                   _CS_REQ_SENT       None\nUnread-response                _CS_IDLE           <response_class>\nReq-started-unread-response    _CS_REQ_STARTED    <response_class>\nReq-sent-unread-response       _CS_REQ_SENT       <response_class>\n";

/// `__all__` as the source starts it.
const ALL: [&str; 18] = [
    "HTTPResponse",
    "HTTPConnection",
    "HTTPException",
    "NotConnected",
    "UnknownProtocol",
    "UnknownTransferEncoding",
    "UnimplementedFileMode",
    "IncompleteRead",
    "InvalidURL",
    "ImproperConnectionState",
    "CannotSendRequest",
    "CannotSendHeader",
    "ResponseNotReady",
    "BadStatusLine",
    "LineTooLong",
    "RemoteDisconnected",
    "error",
    "responses",
];

/// The names the source binds before it copies `HTTPStatus`'s members into its globals.
const EARLY: [&str; 16] = [
    "email",
    "errno",
    "http",
    "io",
    "re",
    "socket",
    "sys",
    "collections",
    "urlsplit",
    "__all__",
    "HTTP_PORT",
    "HTTPS_PORT",
    "_UNKNOWN",
    "_CS_IDLE",
    "_CS_REQ_STARTED",
    "_CS_REQ_SENT",
];

/// The names the source binds after them, in its order.
const LATE: [&str; 36] = [
    "responses",
    "_MAXLINE",
    "_MAXHEADERS",
    "_MAXINTERIMRESPONSES",
    "_MIN_READ_BUF_SIZE",
    "_is_legal_header_name",
    "_is_illegal_header_value",
    "_contains_disallowed_url_pchar_re",
    "_contains_disallowed_method_pchar_re",
    "_METHODS_EXPECTING_BODY",
    "_encode",
    "_strip_ipv6_iface",
    "HTTPMessage",
    "_read_headers",
    "_parse_header_lines",
    "parse_headers",
    "HTTPResponse",
    "_create_https_context",
    "HTTPConnection",
    "ssl",
    "HTTPSConnection",
    "HTTPException",
    "NotConnected",
    "InvalidURL",
    "UnknownProtocol",
    "UnknownTransferEncoding",
    "UnimplementedFileMode",
    "IncompleteRead",
    "ImproperConnectionState",
    "CannotSendRequest",
    "CannotSendHeader",
    "ResponseNotReady",
    "BadStatusLine",
    "LineTooLong",
    "RemoteDisconnected",
    "error",
];

// The module globals the natives read at call time.
static G_BAD_STATUS_LINE: ops::ModuleGlobal =
    ops::ModuleGlobal::new("http.client", "BadStatusLine");
static G_CANNOT_SEND_HEADER: ops::ModuleGlobal =
    ops::ModuleGlobal::new("http.client", "CannotSendHeader");
static G_CANNOT_SEND_REQUEST: ops::ModuleGlobal =
    ops::ModuleGlobal::new("http.client", "CannotSendRequest");
static G_CONTINUE: ops::ModuleGlobal = ops::ModuleGlobal::new("http.client", "CONTINUE");
static G_HTTP_EXCEPTION: ops::ModuleGlobal = ops::ModuleGlobal::new("http.client", "HTTPException");
static G_INVALID_URL: ops::ModuleGlobal = ops::ModuleGlobal::new("http.client", "InvalidURL");
static G_LINE_TOO_LONG: ops::ModuleGlobal = ops::ModuleGlobal::new("http.client", "LineTooLong");
static G_METHOD_PATTERN: ops::ModuleGlobal =
    ops::ModuleGlobal::new("http.client", "_contains_disallowed_method_pchar_re");
static G_NO_CONTENT: ops::ModuleGlobal = ops::ModuleGlobal::new("http.client", "NO_CONTENT");
static G_NOT_CONNECTED: ops::ModuleGlobal = ops::ModuleGlobal::new("http.client", "NotConnected");
static G_NOT_MODIFIED: ops::ModuleGlobal = ops::ModuleGlobal::new("http.client", "NOT_MODIFIED");
static G_PARSE_HEADERS: ops::ModuleGlobal = ops::ModuleGlobal::new("http.client", "parse_headers");
static G_REMOTE_DISCONNECTED: ops::ModuleGlobal =
    ops::ModuleGlobal::new("http.client", "RemoteDisconnected");
static G_UNKNOWN_PROTOCOL: ops::ModuleGlobal =
    ops::ModuleGlobal::new("http.client", "UnknownProtocol");
static G_URL_PATTERN: ops::ModuleGlobal =
    ops::ModuleGlobal::new("http.client", "_contains_disallowed_url_pchar_re");
static G_VALUE_ERROR: ops::ModuleGlobal = ops::ModuleGlobal::new("http.client", "ValueError");
static G_COLLECTIONS: ops::ModuleGlobal = ops::ModuleGlobal::new("http.client", "collections");
static G_CS_IDLE: ops::ModuleGlobal = ops::ModuleGlobal::new("http.client", "_CS_IDLE");
static G_CS_REQ_SENT: ops::ModuleGlobal = ops::ModuleGlobal::new("http.client", "_CS_REQ_SENT");
static G_CS_REQ_STARTED: ops::ModuleGlobal =
    ops::ModuleGlobal::new("http.client", "_CS_REQ_STARTED");
static G_EMAIL: ops::ModuleGlobal = ops::ModuleGlobal::new("http.client", "email");
static G_IS_ILLEGAL_HEADER_VALUE: ops::ModuleGlobal =
    ops::ModuleGlobal::new("http.client", "_is_illegal_header_value");
static G_IS_LEGAL_HEADER_NAME: ops::ModuleGlobal =
    ops::ModuleGlobal::new("http.client", "_is_legal_header_name");
static G_MAXHEADERS: ops::ModuleGlobal = ops::ModuleGlobal::new("http.client", "_MAXHEADERS");
static G_MAXINTERIM: ops::ModuleGlobal =
    ops::ModuleGlobal::new("http.client", "_MAXINTERIMRESPONSES");
static G_MAXLINE: ops::ModuleGlobal = ops::ModuleGlobal::new("http.client", "_MAXLINE");
static G_PARSE_HEADER_LINES: ops::ModuleGlobal =
    ops::ModuleGlobal::new("http.client", "_parse_header_lines");
static G_PRINT: ops::ModuleGlobal = ops::ModuleGlobal::new("http.client", "print");
static G_READ_HEADERS: ops::ModuleGlobal = ops::ModuleGlobal::new("http.client", "_read_headers");
static G_STRIP_IPV6_IFACE: ops::ModuleGlobal =
    ops::ModuleGlobal::new("http.client", "_strip_ipv6_iface");
static G_SYS: ops::ModuleGlobal = ops::ModuleGlobal::new("http.client", "sys");
static G_UNICODE_ENCODE_ERROR: ops::ModuleGlobal =
    ops::ModuleGlobal::new("http.client", "UnicodeEncodeError");
static G_URLSPLIT: ops::ModuleGlobal = ops::ModuleGlobal::new("http.client", "urlsplit");

/// What the natives compare the module's globals with: the members' `parse_headers`,
/// `_read_headers`, `_parse_header_lines` and `HTTPMessage`, the compiled validators, and
/// `email.parser.Parser`, as the module made or imported them.
static ORIGINALS: StateKey = StateKey::new("http.client.originals");

/// [`ORIGINALS`]' entries.
#[derive(Clone, Copy)]
enum Original {
    ParseHeaders = 0,
    ReadHeaders,
    ParseHeaderLines,
    HttpMessage,
    LegalHeaderName,
    IllegalHeaderValue,
    UrlPattern,
    MethodPattern,
    Parser,
    ParseHeadersNative,
    MessageGet,
    Compat32,
    Continue,
    NoContent,
    NotModified,
}

/// The replaced functions of `HTTPResponse`.
static RESPONSE: StateKey = StateKey::new("http.client.HTTPResponse");

/// `HTTPResponse`'s natives (ADR 0228).
const RESPONSE_METHODS: [(&str, &MethodDef); 3] = [
    ("_read_status", Response::PY__READ_STATUS),
    ("begin", Response::PY_BEGIN),
    ("_check_close", Response::PY__CHECK_CLOSE),
];

const READ_STATUS_INDEX: usize = 0;
const BEGIN_INDEX: usize = 1;
const CHECK_CLOSE_INDEX: usize = 2;

/// The replaced functions of `HTTPConnection`.
static CONNECTION: StateKey = StateKey::new("http.client.HTTPConnection");

/// `HTTPConnection`'s natives, in the class's order; `_send_output` runs its source for a body
/// other than `None` or an exact `bytes`.
const CONNECTION_METHODS: [(&str, &MethodDef); 10] = [
    ("_send_output", Connection::PY__SEND_OUTPUT),
    ("send", Connection::PY_SEND),
    ("_output", Connection::PY__OUTPUT),
    ("putrequest", Connection::PY_PUTREQUEST),
    ("_encode_request", Connection::PY__ENCODE_REQUEST),
    ("_validate_method", Connection::PY__VALIDATE_METHOD),
    ("_validate_path", Connection::PY__VALIDATE_PATH),
    ("_validate_host", Connection::PY__VALIDATE_HOST),
    ("putheader", Connection::PY_PUTHEADER),
    ("endheaders", Connection::PY_ENDHEADERS),
];

/// `_send_output`'s index in [`CONNECTION_METHODS`].
const SEND_OUTPUT: usize = 0;

/// `send`'s index in [`CONNECTION_METHODS`] (its source runs for data other than an exact
/// `bytes`).
const SEND_INDEX: usize = 1;

/// Builds `http.client` in `target`.
fn exec(vm: &mut VmThread, target: &PortModule<'_>) -> PyResult<()> {
    let namespace = target.namespace;
    reserve(vm, namespace, &EARLY)?;
    let all = str_list(vm, &ALL)?;
    bind(vm, namespace, "__all__", all.value(&vm.rt))?;
    bind(
        vm,
        namespace,
        "HTTP_PORT",
        Value::int(80).expect("a small int"),
    )?;
    bind(
        vm,
        namespace,
        "HTTPS_PORT",
        Value::int(443).expect("a small int"),
    )?;
    for (name, value) in [
        ("_UNKNOWN", "UNKNOWN"),
        ("_CS_IDLE", "Idle"),
        ("_CS_REQ_STARTED", "Request-started"),
        ("_CS_REQ_SENT", "Request-sent"),
    ] {
        let value = string::from_str(&mut vm.rt, value)?;
        bind(vm, namespace, name, value)?;
    }

    // globals().update(http.HTTPStatus.__members__)
    // responses = {v: v.phrase for v in http.HTTPStatus.__members__.values()}
    let http = import(vm, "http")?;
    let status = attr(vm, http, "HTTPStatus")?;
    let members_map = attr(vm, status, "__members__")?;
    let items = attr(vm, members_map, "items")?;
    let items = super::port::call(vm, items, &[])?;
    let items = container::iter(&mut vm.rt, items)?;
    let mut statuses = Vec::new();
    while let Some(item) = container::next(&mut vm.rt, items)? {
        let [name, member] = ops::unpack::<2>(&mut vm.rt, item)?;
        dict::setitem(&mut vm.rt, namespace, name, member)?;
        statuses.push(member);
    }
    reserve(vm, namespace, &LATE)?;
    let responses = dict::new(&mut vm.rt)?;
    let responses_dict = Gc::<dict::Dict>::exact(responses).expect("a new dict");
    for member in statuses {
        let phrase = attr(vm, member, "phrase")?;
        dict::setitem(&mut vm.rt, responses_dict, member, phrase)?;
    }
    bind(vm, namespace, "responses", responses)?;
    bind(
        vm,
        namespace,
        "_MAXLINE",
        Value::int(65536).expect("a small int"),
    )?;
    bind(
        vm,
        namespace,
        "_MAXHEADERS",
        Value::int(100).expect("a small int"),
    )?;
    bind(
        vm,
        namespace,
        "_MAXINTERIMRESPONSES",
        Value::int(100).expect("a small int"),
    )?;
    bind(
        vm,
        namespace,
        "_MIN_READ_BUF_SIZE",
        Value::int(1 << 20).expect("a small int"),
    )?;

    let re = import(vm, "re")?;
    let compile = attr(vm, re, "compile")?;
    let patterns: [(&str, &[u8], Option<&str>); 4] = [
        (
            "_is_legal_header_name",
            b"[^:\\s][^:\\r\\n]*",
            Some("fullmatch"),
        ),
        (
            "_is_illegal_header_value",
            b"\\n(?![ \\t])|\\r(?![ \\t\\n])",
            Some("search"),
        ),
        (
            "_contains_disallowed_url_pchar_re",
            b"[\x00-\x20\x7f]",
            None,
        ),
        ("_contains_disallowed_method_pchar_re", b"[\x00-\x1f]", None),
    ];
    let mut validators = [Value::NONE; 4];
    for (index, (name, pattern, method)) in patterns.into_iter().enumerate() {
        // The first two patterns are bytes literals, the others str literals.
        let pattern = if method.is_some() {
            objects::bytes::from_bytes(&mut vm.rt, pattern)?
        } else {
            string::from_latin1(&mut vm.rt, pattern)?
        };
        let compiled = super::port::call(vm, compile, &[pattern])?;
        let value = match method {
            Some(method) => attr(vm, compiled, method)?,
            None => compiled,
        };
        validators[index] = value;
        bind(vm, namespace, name, value)?;
    }
    let methods_set = objects::set::new(&mut vm.rt)?;
    let set = Gc::<objects::set::Set>::downcast(methods_set).expect("a new set");
    for method in ["PATCH", "POST", "PUT"] {
        let method = string::from_str(&mut vm.rt, method)?;
        objects::set::add(&mut vm.rt, set, method)?;
    }
    bind(vm, namespace, "_METHODS_EXPECTING_BODY", methods_set)?;

    members::instantiate(vm, target, &members::HTTP_CLIENT)?;

    let ssl = ssl_available(vm)?;
    if ssl {
        let all = lookup(vm, namespace, "__all__")?.expect("bound above");
        let name = string::from_str(&mut vm.rt, "HTTPSConnection")?;
        let append = attr(vm, all, "append")?;
        super::port::call(vm, append, &[name])?;
    } else {
        take(vm, namespace, "ssl")?;
        take(vm, namespace, "HTTPSConnection")?;
    }
    let exception = lookup(vm, namespace, "HTTPException")?.expect("a member");
    bind(vm, namespace, "error", exception)?;

    let mut originals = Vec::with_capacity(15);
    for name in [
        "parse_headers",
        "_read_headers",
        "_parse_header_lines",
        "HTTPMessage",
    ] {
        originals.push(lookup(vm, namespace, name)?.expect("a member"));
    }
    let http_message = originals[Original::HttpMessage as usize];
    originals.extend(validators);
    let email = lookup(vm, namespace, "email")?.expect("imported");
    let parser = attr(vm, email, "parser")?;
    originals.push(attr(vm, parser, "Parser")?);
    let function =
        descr::new_native_function(&mut vm.rt, Functions::PY_PARSE_HEADERS, target.module)?;
    originals.push(function);
    originals.push(attr(vm, http_message, "get")?);
    let policybase = attr(vm, email, "_policybase")?;
    originals.push(attr(vm, policybase, "compat32")?);
    for name in ["CONTINUE", "NO_CONTENT", "NOT_MODIFIED"] {
        originals.push(lookup(vm, namespace, name)?.expect("bound from HTTPStatus"));
    }
    let kept = tuple::from_slice(&mut vm.rt, &originals)?;
    vm.set_state(&ORIGINALS, kept);

    bind(vm, namespace, "parse_headers", function)?;
    let response = lookup(vm, namespace, "HTTPResponse")?.expect("a member");
    methods::install(vm, target, response, &RESPONSE_METHODS, &RESPONSE)?;
    let connection = lookup(vm, namespace, "HTTPConnection")?.expect("a member");
    methods::install(vm, target, connection, &CONNECTION_METHODS, &CONNECTION)
}

/// Whether `import ssl` can find `_ssl`: imported already, or a finder on `sys.meta_path`
/// has a spec for it (what `importlib.util.find_spec` asks), without loading it.
pub(super) fn ssl_available(vm: &mut VmThread) -> PyResult<bool> {
    let sys = import(vm, "sys")?;
    let modules = attr(vm, sys, "modules")?;
    let name = string::from_str(&mut vm.rt, "_ssl")?;
    if container::contains(&mut vm.rt, modules, name)? {
        return Ok(true);
    }
    let finders = attr(vm, sys, "meta_path")?;
    let finders = container::iter(&mut vm.rt, finders)?;
    let find_spec = objects::intern::intern_static(&mut vm.rt, "find_spec")?;
    while let Some(finder) = container::next(&mut vm.rt, finders)? {
        let Some(find) = objects::attribute::getattr_opt(&mut vm.rt, finder, find_spec)? else {
            continue;
        };
        let spec = objects::call::call(&mut vm.rt, find, &[name, Value::NONE], Value::NONE)?;
        if !spec.is_none() {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The original `which`, as the module made it.
fn original(rt: &mut Rt, which: Original) -> PyResult<Value> {
    // SAFETY: natives run in the VmThread whose runtime they receive.
    let kept = unsafe { VmThread::from_rt(rt) }.state(&ORIGINALS);
    let kept = Gc::<tuple::Tuple>::exact(kept)
        .ok_or_else(|| rt.raise(objects::Exc::SystemError, "http.client is not initialized"))?;
    Ok(tuple::item(kept, which as usize))
}

/// Whether the module global `name` still holds the original `which`.
fn unpatched(
    rt: &mut Rt,
    owner: Value,
    name: &'static ops::ModuleGlobal,
    which: Original,
) -> PyResult<bool> {
    let current = ops::global(rt, owner, name)?;
    Ok(current == original(rt, which)?)
}

/// `name(*args)` for the module global `name` (an exception class), raised.
fn raise_global(
    rt: &mut Rt,
    owner: Value,
    name: &'static ops::ModuleGlobal,
    args: &[Value],
) -> objects::Raised {
    match ops::global(rt, owner, name) {
        Ok(class) => ops::raise_new(rt, class, args),
        Err(raised) => raised,
    }
}

/// `print(*args)`, through the builtin the module's code would find.
fn print(rt: &mut Rt, owner: Value, args: &[Value]) -> PyResult<()> {
    let print = ops::global(rt, owner, &G_PRINT)?;
    objects::call::call(rt, print, args, Value::NONE).map(drop)
}

/// `self.debuglevel > 0`.
fn debugging(rt: &mut Rt, this: Value) -> PyResult<bool> {
    let level = get(rt, this, &DEBUGLEVEL)?;
    if level.is_int() {
        return Ok(level.as_int() > 0);
    }
    objects::compare::compare_bool(rt, level, Value::int(0).expect("zero"), RichOp::Gt)
}

/// A module global that must be a small non-negative int for the Rust paths.
fn limit(rt: &mut Rt, owner: Value, name: &'static ops::ModuleGlobal) -> PyResult<Option<usize>> {
    let value = ops::global(rt, owner, name)?;
    Ok(if value.is_int() {
        usize::try_from(value.as_int()).ok()
    } else {
        None
    })
}

// Attribute, global and literal names.
static BUFFER: Name = Name::new("_buffer");
static DEBUGLEVEL: Name = Name::new("debuglevel");
static DECODE: Name = Name::new("decode");
static DEFAULT_PORT: Name = Name::new("default_port");
static ENCODE: Name = Name::new("encode");
static ENCODE_REQUEST: Name = Name::new("_encode_request");
static HOST: Name = Name::new("host");
static HTTP_VSN: Name = Name::new("_http_vsn");
static HTTP_VSN_STR: Name = Name::new("_http_vsn_str");
static ISCLOSED: Name = Name::new("isclosed");
static METHOD: Name = Name::new("_method");
static OUTPUT: Name = Name::new("_output");
static PARSER: Name = Name::new("parser");
static PARSER_CLASS: Name = Name::new("Parser");
static PAYLOAD: Name = Name::new("_payload");
static PORT_NAME: Name = Name::new("port");
static RAW_HEADERS: Name = Name::new("_headers");
static READLINE: Name = Name::new("readline");
static RESPONSE_NAME: Name = Name::new("_HTTPConnection__response");
static SEND: Name = Name::new("send");
static SEND_OUTPUT_NAME: Name = Name::new("_send_output");
static STATE: Name = Name::new("_HTTPConnection__state");
static TUNNEL_HOST: Name = Name::new("_tunnel_host");
static TUNNEL_PORT: Name = Name::new("_tunnel_port");
static PUTHEADER: Name = Name::new("putheader");
static VALIDATE_METHOD: Name = Name::new("_validate_method");
static VALIDATE_PATH: Name = Name::new("_validate_path");
static ENCODE_CHUNKED: Name = Name::new("encode_chunked");
static CLASS_KEYWORD: Name = Name::new("_class");
static MAX_HEADERS_KEYWORD: Name = Name::new("_max_headers");
static FP: Name = Name::new("fp");
static HEADERS_ATTR: Name = Name::new("headers");
static MSG_ATTR: Name = Name::new("msg");
static CODE_ATTR: Name = Name::new("code");
static STATUS_ATTR: Name = Name::new("status");
static REASON_ATTR: Name = Name::new("reason");
static VERSION_ATTR: Name = Name::new("version");
static CHUNKED_ATTR: Name = Name::new("chunked");
static CHUNK_LEFT_ATTR: Name = Name::new("chunk_left");
static WILL_CLOSE_ATTR: Name = Name::new("will_close");
static LENGTH_ATTR: Name = Name::new("length");
static MAX_HEADERS_ATTR: Name = Name::new("_max_headers");
static CLOSE_CONN: Name = Name::new("_close_conn");
static READ_STATUS_NAME: Name = Name::new("_read_status");
static CHECK_CLOSE_NAME: Name = Name::new("_check_close");
static GET: Name = Name::new("get");
static POLICY: Name = Name::new("policy");
static SPLIT: Name = Name::new("split");
static STRIP: Name = Name::new("strip");
static S_STATUS_LINE: Name = Name::new("status line");
static S_REMOTE_CLOSED: Name =
    Name::new("Remote end closed connection without response");
static S_HTTP_PREFIX: Name = Name::new("HTTP/");
static S_HTTP_10: Name = Name::new("HTTP/1.0");
static S_HTTP_09: Name = Name::new("HTTP/0.9");
static S_HTTP_1_DOT: Name = Name::new("HTTP/1.");
static S_HEAD: Name = Name::new("HEAD");
static S_TRANSFER_ENCODING: Name = Name::new("transfer-encoding");
static S_CONTENT_LENGTH: Name = Name::new("content-length");
static S_CHUNKED: Name = Name::new("chunked");
static S_INTERIM_SUFFIX: Name = Name::new(" interim responses");

static S_BAD_METHOD: Name = Name::new("method can't contain control characters. ");
static S_BAD_URL: Name = Name::new("URL can't contain control characters. ");
static S_FOUND_AT_LEAST: Name = Name::new(" (found at least ");
static S_CLOSE_PAREN: Name = Name::new(")");
static S_EMPTY: Name = Name::new("");
static S_HTTP_CLIENT_SEND: Name = Name::new("http.client.send");
static S_SEND_LABEL: Name = Name::new("send:");
static S_DATA_TYPE: Name = Name::new("data should be a bytes-like object or an iterable, got %r");
static SOCK: Name = Name::new("sock");
static SENDALL: Name = Name::new("sendall");
static AUTO_OPEN: Name = Name::new("auto_open");
static CONNECT: Name = Name::new("connect");
static AUDIT: Name = Name::new("audit");
static ABC: Name = Name::new("abc");
static ITERABLE: Name = Name::new("Iterable");
static S_SLASH: Name = Name::new("/");
static S_COLON: Name = Name::new(":");
static S_HTTP: Name = Name::new("http");
static S_ASCII: Name = Name::new("ascii");
static S_IDNA: Name = Name::new("idna");
static S_LATIN_1: Name = Name::new("latin-1");
static S_HOST: Name = Name::new("Host");
static S_ACCEPT_ENCODING: Name = Name::new("Accept-Encoding");
static S_IDENTITY: Name = Name::new("identity");
static S_REQUEST: Name = Name::new("%s %s %s");
static S_HOST_PORT: Name = Name::new("%s:%s");
static S_INVALID_NAME: Name = Name::new("Invalid header name %r");
static S_INVALID_VALUE: Name = Name::new("Invalid header value %r");
static S_HEADER_LINE: Name = Name::new("header line");
static S_ZERO_CHUNK: Name = Name::new("Zero length chunk ignored");
static S_GOT_MORE: Name = Name::new("got more than ");
static S_HEADERS_SUFFIX: Name = Name::new(" headers");

// ── header fields ────────────────────────────────────────────────────────────────────────

/// Compat32 raw fields: printable ASCII name, first colon, discard only leading OWS.
/// Keep the reference parser for defects, continuations and MIME types with submessages.
fn field(body: &[u8]) -> Option<(&[u8], &[u8])> {
    let colon = memchr::memchr(b':', body)?;
    let name = &body[..colon];
    if name.is_empty() || !name.iter().all(u8::is_ascii_graphic) {
        return None;
    }
    let raw = &body[colon + 1..];
    if memchr::memchr(b'\r', raw).is_some() {
        return None;
    }
    let start = raw
        .iter()
        .position(|b| !matches!(b, b' ' | b'\t'))
        .unwrap_or(raw.len());
    let value = &raw[start..];
    if name.eq_ignore_ascii_case(b"content-type") {
        // Unusual whitespace (including non-ASCII Latin-1) has Python str.strip rules.
        let media = value.split(|&b| b == b';').next()?;
        if !media
            .iter()
            .all(|&b| b.is_ascii_graphic() || matches!(b, b' ' | b'\t'))
            || media
                .get(..8)
                .is_some_and(|p| p.eq_ignore_ascii_case(b"message/"))
            || media
                .get(..10)
                .is_some_and(|p| p.eq_ignore_ascii_case(b"multipart/"))
        {
            return None;
        }
    }
    Some((name, value))
}

/// The fields of the complete header lines `lines` (each ending in LF, CR LF allowed), as
/// `(name, value)` tuples, or `None` when one needs the reference parser.
fn fields_of<'a>(
    rt: &mut Rt,
    lines: impl Iterator<Item = &'a [u8]>,
    count: usize,
) -> PyResult<Option<Value>> {
    let fields = list::with_capacity(rt, count)?;
    for line in lines {
        let Some(body) = line.strip_suffix(b"\n") else {
            return Ok(None);
        };
        let body = body.strip_suffix(b"\r").unwrap_or(body);
        let Some((name, value)) = field(body) else {
            return Ok(None);
        };
        // SAFETY: `field` verified that every name byte is printable ASCII.
        let key = unsafe { string::from_ascii_unchecked(rt, name)? };
        let value = string::from_latin1(rt, value)?;
        let pair = tuple::from_slice(rt, &[key, value])?;
        list::append(rt, fields, pair)?;
    }
    Ok(Some(fields.value(rt)))
}

/// The header block at the start of `bytes` (a reader's read-ahead): its length through the
/// blank line and its fields, or `None` when the window does not hold a complete plain
/// block within the limits (the line-by-line path then decides).
fn buffered_fields(
    rt: &mut Rt,
    bytes: &[u8],
    line_limit: usize,
    field_limit: usize,
) -> PyResult<Option<(usize, Value)>> {
    // Don't monopolize the GIL on a user-specified, unusually large window.
    let bytes = &bytes[..bytes.len().min(super::io::DEFAULT_BUFFER_SIZE)];
    let mut offset = 0;
    let mut count = 0;
    // Bound each search by readline's limit. Find the blank line before allocating: partial
    // windows and oversized lines replay the line-by-line loop.
    let end = loop {
        let tail = &bytes[offset..];
        let Some(lf) = memchr::memchr(b'\n', &tail[..tail.len().min(line_limit)]) else {
            return Ok(None);
        };
        let end = offset + lf + 1;
        if matches!(&tail[..lf], b"" | b"\r") {
            break end;
        }
        if count == field_limit {
            return Ok(None);
        }
        count += 1;
        offset = end;
    };
    let lines = bytes[..offset].split_inclusive(|&b| b == b'\n');
    Ok(fields_of(rt, lines, count)?.map(|fields| (end, fields)))
}

/// `_class()` with the raw `fields` and an empty payload: what the `email` parser makes of a
/// plain header block.
fn message(rt: &mut Rt, class: Value, fields: Value) -> PyResult<Value> {
    let message = objects::call::call(rt, class, &[], Value::NONE)?;
    set(rt, message, &RAW_HEADERS, fields)?;
    let empty = text(rt, &S_EMPTY)?;
    set(rt, message, &PAYLOAD, empty)?;
    Ok(message)
}

/// `_read_headers(fp, max_headers)` as the source runs it: the list of the lines it read, which
/// keeps each one rooted while `readline` reads the next (docs/contracts/gc.md, rule G1).
fn read_headers(rt: &mut Rt, owner: Value, fp: Value, max_headers: Value) -> PyResult<Value> {
    let headers = list::from_slice(rt, &[])?;
    let lines = Gc::<List>::exact(headers).expect("a new list");
    let max_headers = if max_headers.is_none() {
        ops::global(rt, owner, &G_MAXHEADERS)?
    } else {
        max_headers
    };
    loop {
        let maxline = ops::global(rt, owner, &G_MAXLINE)?;
        let one = Value::int(1).expect("one");
        let size = add(rt, maxline, one)?;
        let line = call(rt, fp, &READLINE, &[size])?;
        let length = container::len(rt, line)?;
        let maxline = ops::global(rt, owner, &G_MAXLINE)?;
        let length_value =
            Value::int(i64::try_from(length).unwrap_or(i64::MAX)).unwrap_or(Value::NONE);
        if objects::compare::compare_bool(rt, length_value, maxline, RichOp::Gt)? {
            let what = text(rt, &S_HEADER_LINE)?;
            return Err(raise_global(rt, owner, &G_LINE_TOO_LONG, &[what]));
        }
        let blank = match ops::exact_bytes(rt, line) {
            Some(data) => matches!(objects::bytes::as_bytes(&data), b"\r\n" | b"\n" | b""),
            None => {
                let mut blank = false;
                for candidate in [&b"\r\n"[..], b"\n", b""] {
                    let candidate = objects::bytes::from_bytes(rt, candidate)?;
                    if objects::compare::eq(rt, candidate, line)? {
                        blank = true;
                        break;
                    }
                }
                blank
            }
        };
        if blank {
            return Ok(headers);
        }
        list::append(rt, lines, line)?;
        let count =
            Value::int(i64::try_from(list::len(lines)).unwrap_or(i64::MAX)).unwrap_or(Value::NONE);
        if objects::compare::compare_bool(rt, count, max_headers, RichOp::Gt)? {
            let head = text(rt, &S_GOT_MORE)?;
            let tail = text(rt, &S_HEADERS_SUFFIX)?;
            let message = ops::fstring(rt, &[head, max_headers, tail])?;
            return Err(raise_global(rt, owner, &G_HTTP_EXCEPTION, &[message]));
        }
    }
}

/// The natives that are module functions of `http.client`.
struct Functions;

#[native(py, open, module = "http.client", name = "")]
impl Functions {
    /// Reads and parses one header block from `fp`.
    #[native(
        signature = "(fp, _class=HTTPMessage, *, _max_headers=None)",
        doc = "Parses only RFC 5322 headers from a file pointer."
    )]
    fn parse_headers(
        rt: &mut Rt,
        fp: Value,
        class: Option<Value>,
        max_headers: Option<Value>,
    ) -> PyResult<Value> {
        let message_class = original(rt, Original::HttpMessage)?;
        let class = class.unwrap_or(message_class);
        let max_headers = max_headers.unwrap_or(Value::NONE);
        let own = class == message_class
            && unpatched(rt, Value::NONE, &G_READ_HEADERS, Original::ReadHeaders)?
            && unpatched(
                rt,
                Value::NONE,
                &G_PARSE_HEADER_LINES,
                Original::ParseHeaderLines,
            )?
            && {
                let email = ops::global(rt, Value::NONE, &G_EMAIL)?;
                let parser = get(rt, email, &PARSER)?;
                get(rt, parser, &PARSER_CLASS)? == original(rt, Original::Parser)?
            };
        if !own {
            let function = original(rt, Original::ParseHeaders)?;
            return ops::call_keywords(
                rt,
                function,
                &[fp, class, max_headers],
                &[&CLASS_KEYWORD, &MAX_HEADERS_KEYWORD],
            );
        }
        let line_limit = limit(rt, Value::NONE, &G_MAXLINE)?;
        let field_limit = if max_headers.is_none() {
            limit(rt, Value::NONE, &G_MAXHEADERS)?
        } else if max_headers.is_int() {
            usize::try_from(max_headers.as_int()).ok()
        } else {
            None
        };
        if let (Some(line_limit), Some(field_limit)) = (line_limit, field_limit) {
            let fields = super::io::consume_read_ahead(rt, fp, |rt, window| {
                buffered_fields(rt, window, line_limit, field_limit)
            })?;
            if !fields.is_none() {
                return message(rt, class, fields);
            }
        }
        // `lines` stays live past `fields_of`, which borrows its items.
        let lines = read_headers(rt, Value::NONE, fp, max_headers)?;
        let items = Gc::<List>::exact(lines).expect("read_headers makes a list");
        let exact: Option<Vec<Gc<objects::bytes::Bytes>>> = (0..list::len(items))
            .map(|index| list::item_at(items, index).and_then(|line| ops::exact_bytes(rt, line)))
            .collect();
        if let Some(exact) = exact {
            let spans = exact.iter().map(objects::bytes::as_bytes);
            if let Some(fields) = fields_of(rt, spans, exact.len())? {
                return message(rt, class, fields);
            }
        }
        let parse = ops::global(rt, Value::NONE, &G_PARSE_HEADER_LINES)?;
        objects::call::call(rt, parse, &[lines, class], Value::NONE)
    }
}

// ── requests ─────────────────────────────────────────────────────────────────────────────

/// `value.startswith(prefix)`, in place for an exact `str`.
fn starts_with(rt: &mut Rt, value: Value, prefix: &'static Name) -> PyResult<bool> {
    if let Some(found) = Gc::<Str>::exact(value)
        && let Some(units) = string::narrow_units(&found)
    {
        return Ok(units.starts_with(prefix.text().as_bytes()));
    }
    static STARTSWITH: Name = Name::new("startswith");
    let prefix = text(rt, prefix)?;
    let result = call(rt, value, &STARTSWITH, &[prefix])?;
    truthy(rt, result)
}

/// `value.encode(encoding)`; with `fallback`, `UnicodeEncodeError` retries with it (the
/// source's `try: x.encode("ascii") except UnicodeEncodeError: x.encode("idna")`).
fn encode(
    rt: &mut Rt,
    owner: Value,
    value: Value,
    encoding: &'static Name,
    fallback: Option<&'static Name>,
) -> PyResult<Value> {
    if let Some(found) = Gc::<Str>::exact(value)
        && let Some(units) = string::narrow_units(&found)
        && (string::is_ascii(found) || encoding.text() == "latin-1")
    {
        return objects::bytes::from_bytes(rt, units);
    }
    let name = text(rt, encoding)?;
    let raised = match call(rt, value, &ENCODE, &[name]) {
        Ok(encoded) => return Ok(encoded),
        Err(raised) => raised,
    };
    let Some(fallback) = fallback else {
        return Err(raised);
    };
    let error = rt.take_exception();
    ops::with_handled(rt, error, |rt| {
        let class = ops::global(rt, owner, &G_UNICODE_ENCODE_ERROR)?;
        if !ops::isinstance(rt, error, class)? {
            return Err(rt.raise_value(error));
        }
        let name = text(rt, fallback)?;
        call(rt, value, &ENCODE, &[name])
    })
}

/// `hasattr(value, 'encode')`: true for an exact `str`, false for an exact `bytes`.
fn has_encode(rt: &mut Rt, value: Value) -> PyResult<bool> {
    if Gc::<Str>::exact(value).is_some() {
        return Ok(true);
    }
    if ops::exact_bytes(rt, value).is_some() {
        return Ok(false);
    }
    ops::has(rt, value, &ENCODE)
}

/// `_is_legal_header_name(header)` is truthy, in place when the global is the module's own
/// validator and `header` an exact `bytes`.
fn legal_header_name(rt: &mut Rt, owner: Value, header: Value) -> PyResult<bool> {
    let validator = ops::global(rt, owner, &G_IS_LEGAL_HEADER_NAME)?;
    if validator == original(rt, Original::LegalHeaderName)?
        && let Some(data) = ops::exact_bytes(rt, header)
    {
        // `[^:\s][^:\r\n]*`, matched in full.
        let units = objects::bytes::as_bytes(&data);
        return Ok(units.split_first().is_some_and(|(&first, rest)| {
            first != b':'
                && !matches!(first, b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c)
                && !rest
                    .iter()
                    .any(|&unit| matches!(unit, b':' | b'\r' | b'\n'))
        }));
    }
    let found = objects::call::call(rt, validator, &[header], Value::NONE)?;
    truthy(rt, found)
}

/// `_is_illegal_header_value(value)` is truthy, in place when the global is the module's own
/// validator and `value` an exact `bytes`.
fn illegal_header_value(rt: &mut Rt, owner: Value, value: Value) -> PyResult<bool> {
    let validator = ops::global(rt, owner, &G_IS_ILLEGAL_HEADER_VALUE)?;
    if validator == original(rt, Original::IllegalHeaderValue)?
        && let Some(data) = ops::exact_bytes(rt, value)
    {
        // `\n(?![ \t])|\r(?![ \t\n])`, searched.
        let units = objects::bytes::as_bytes(&data);
        return Ok(units.iter().enumerate().any(|(index, &unit)| {
            let next = units.get(index + 1).copied();
            match unit {
                b'\n' => !matches!(next, Some(b' ' | b'\t')),
                b'\r' => !matches!(next, Some(b' ' | b'\t' | b'\n')),
                _ => false,
            }
        }));
    }
    let found = objects::call::call(rt, validator, &[value], Value::NONE)?;
    truthy(rt, found)
}

/// `a + b` for two byte strings, in one copy for exact `bytes`.
fn concat_bytes(rt: &mut Rt, a: Value, b: Value) -> PyResult<Value> {
    if let (Some(left), Some(right)) = (ops::exact_bytes(rt, a), ops::exact_bytes(rt, b)) {
        return objects::bytes::from_parts(
            rt,
            &[
                objects::bytes::as_bytes(&left),
                objects::bytes::as_bytes(&right),
            ],
        );
    }
    add(rt, a, b)
}

/// `separator.join(parts)` for a bytes `separator`, in one copy for exact `bytes` parts.
fn join_bytes(rt: &mut Rt, separator: &[u8], parts: Value) -> PyResult<Value> {
    if let Some(items) = Gc::<List>::exact(parts) {
        let values: Vec<Value> = (0..list::len(items))
            .filter_map(|index| list::item_at(items, index))
            .collect();
        let exact: Option<Vec<Gc<objects::bytes::Bytes>>> = values
            .iter()
            .map(|&item| ops::exact_bytes(rt, item))
            .collect();
        if let Some(exact) = exact {
            let mut spans: Vec<&[u8]> = Vec::with_capacity(exact.len() * 2);
            for (index, part) in exact.iter().enumerate() {
                if index > 0 {
                    spans.push(separator);
                }
                spans.push(objects::bytes::as_bytes(part));
            }
            return objects::bytes::from_parts(rt, &spans);
        }
    }
    static JOIN: Name = Name::new("join");
    let separator = objects::bytes::from_bytes(rt, separator)?;
    call(rt, separator, &JOIN, &[parts])
}

/// The natives of `HTTPResponse` (ADR 0228).
struct Response;

#[native(py, open, module = "http.client", name = "HTTPResponse")]
impl Response {
    /// Reads and parses the HTTP status line.
    #[native(signature = "(self)", doc = "")]
    fn _read_status(this: This, rt: &mut Rt) -> PyResult<Value> {
        let response = this.value();
        if debugging(rt, response)? {
            return call_original(rt, &RESPONSE, READ_STATUS_INDEX, response, &[]);
        }
        let (version, status, reason) = read_status_parts(rt, response)?;
        tuple::from_slice(rt, &[version, status, reason])
    }

    /// Reads the status line and headers, then sets response framing attributes.
    #[native(signature = "(self, *, _max_headers=None)", doc = "")]
    fn begin(this: This, rt: &mut Rt, max_headers: Option<Value>) -> PyResult<()> {
        let response = this.value();
        let max_headers = max_headers.unwrap_or(Value::NONE);
        if !get(rt, response, &HEADERS_ATTR)?.is_none() {
            return Ok(());
        }
        let fast = !debugging(rt, response)?
            && unpatched(
                rt,
                response,
                &G_PARSE_HEADERS,
                Original::ParseHeadersNative,
            )?
            && unpatched(rt, response, &G_CONTINUE, Original::Continue)?
            && unpatched(rt, response, &G_NO_CONTENT, Original::NoContent)?
            && unpatched(rt, response, &G_NOT_MODIFIED, Original::NotModified)?
            && protocol::method(rt, response, &READ_STATUS_NAME)?.is(Self::PY__READ_STATUS)
            && limit(rt, response, &G_MAXLINE)?.is_some()
            && limit(rt, response, &G_MAXINTERIM)?.is_some_and(|n| n >= 1);
        if !fast {
            let function = methods::original(rt, &RESPONSE, BEGIN_INDEX)?;
            return ops::call_keywords(
                rt,
                function,
                &[response, max_headers],
                &[&MAX_HEADERS_KEYWORD],
            )
            .map(drop);
        }
        set(rt, response, &MAX_HEADERS_ATTR, max_headers)?;
        let max_interim = limit(rt, response, &G_MAXINTERIM)?.expect("checked above");
        let mut parsed = None;
        for _ in 0..max_interim {
            let (version, status, reason) = read_status_parts(rt, response)?;
            if status.is_int() && status.as_int() == 100 {
                let fp = get(rt, response, &FP)?;
                let read_fn = ops::global(rt, response, &G_READ_HEADERS)?;
                objects::call::call(rt, read_fn, &[fp, max_headers], Value::NONE)?;
                continue;
            }
            parsed = Some((version, status, reason));
            break;
        }
        let Some((version, status, reason)) = parsed else {
            let head = text(rt, &S_GOT_MORE)?;
            let limit_val = ops::global(rt, response, &G_MAXINTERIM)?;
            let tail = text(rt, &S_INTERIM_SUFFIX)?;
            let message = ops::fstring(rt, &[head, limit_val, tail])?;
            return Err(raise_global(rt, response, &G_HTTP_EXCEPTION, &[message]));
        };
        set(rt, response, &CODE_ATTR, status)?;
        set(rt, response, &STATUS_ATTR, status)?;
        let stripped = strip_reason(rt, reason)?;
        set(rt, response, &REASON_ATTR, stripped)?;
        let version_num = parse_version_code(rt, version)?;
        let Some(version_num) = version_num else {
            return Err(raise_global(rt, response, &G_UNKNOWN_PROTOCOL, &[version]));
        };
        set(
            rt,
            response,
            &VERSION_ATTR,
            Value::int(version_num).expect("10 or 11"),
        )?;
        let fp = get(rt, response, &FP)?;
        let headers = Functions::parse_headers(rt, fp, None, Some(max_headers))?;
        set(rt, response, &HEADERS_ATTR, headers)?;
        set(rt, response, &MSG_ATTR, headers)?;

        let scanned = fast_scan_http_message(rt, headers)?;
        let tr_enc = match &scanned {
            Some(s) => s.transfer_encoding.unwrap_or(Value::NONE),
            None => {
                let key = text(rt, &S_TRANSFER_ENCODING)?;
                call(rt, headers, &GET, &[key])?
            }
        };
        let chunked = is_chunked_header(rt, tr_enc)?;
        set(rt, response, &CHUNKED_ATTR, Value::from_bool(chunked))?;
        if chunked {
            set(rt, response, &CHUNK_LEFT_ATTR, Value::NONE)?;
        }

        let check_close = protocol::method(rt, response, &CHECK_CLOSE_NAME)?;
        let will_close = if check_close.is(Self::PY__CHECK_CLOSE) {
            if let Some(s) = &scanned {
                check_close_scanned(version_num, s)
            } else {
                let value = Self::_check_close(this, rt)?;
                truthy(rt, value)?
            }
        } else {
            let value = check_close.call(rt, &[], Value::NONE)?;
            truthy(rt, value)?
        };
        set(rt, response, &WILL_CLOSE_ATTR, Value::from_bool(will_close))?;

        let raw_length = match &scanned {
            Some(s) => s.content_length.unwrap_or(Value::NONE),
            None => {
                let key = text(rt, &S_CONTENT_LENGTH)?;
                call(rt, headers, &GET, &[key])?
            }
        };
        let mut length = if !chunked && truthy(rt, raw_length)? {
            parse_content_length(rt, raw_length)?
        } else {
            Value::NONE
        };
        let status_i64 = if status.is_int() { status.as_int() } else { -1 };
        let no_body_status =
            status_i64 == 204 || status_i64 == 304 || (100..200).contains(&status_i64);
        let is_head = if no_body_status {
            false
        } else {
            let method = get(rt, response, &METHOD)?;
            Gc::<Str>::exact(method).is_some_and(|s| string::narrow_units(&s) == Some(b"HEAD"))
                || (!method.is_none()
                    && !method.is_str()
                    && ops::compare_text(rt, method, RichOp::Eq, &S_HEAD)?)
        };
        if no_body_status || is_head {
            length = Value::int(0).expect("zero");
        }
        set(rt, response, &LENGTH_ATTR, length)?;
        if !will_close && !chunked && length.is_none() {
            set(rt, response, &WILL_CLOSE_ATTR, Value::TRUE)?;
        }
        Ok(())
    }

    /// Whether the connection will close at the end of this response.
    #[native(signature = "(self)", doc = "")]
    fn _check_close(this: This, rt: &mut Rt) -> PyResult<Value> {
        let response = this.value();
        let headers = get(rt, response, &HEADERS_ATTR)?;
        if let Some(scanned) = fast_scan_http_message(rt, headers)? {
            let version = get(rt, response, &VERSION_ATTR)?;
            let version_num = if version.is_int() {
                if version.as_int() == 11 { 11 } else { 0 }
            } else if objects::compare::compare_bool(
                rt,
                version,
                Value::int(11).expect("11"),
                RichOp::Eq,
            )? {
                11
            } else {
                0
            };
            return Ok(Value::from_bool(check_close_scanned(version_num, &scanned)));
        }
        call_original(rt, &RESPONSE, CHECK_CLOSE_INDEX, response, &[])
    }
}

const fn is_ascii_ws(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c)
}

const fn is_latin1_extra_ws(b: u8) -> bool {
    matches!(b, 0x1c..=0x1f | 0x85 | 0xa0)
}

/// Fast ASCII status-line split matching `str.split(None, 2)` for standard `HTTP/x.y NNN ...` lines.
fn parse_plain_status(bytes: &[u8]) -> Option<(&[u8], i64, &[u8])> {
    if !bytes.starts_with(b"HTTP/") {
        return None;
    }
    let ver_end = bytes
        .iter()
        .position(|&b| is_ascii_ws(b) || is_latin1_extra_ws(b))?;
    if is_latin1_extra_ws(bytes[ver_end]) || !bytes[..ver_end].is_ascii() {
        return None;
    }
    let version = &bytes[..ver_end];
    let mut i = ver_end;
    while i < bytes.len() && is_ascii_ws(bytes[i]) {
        i += 1;
    }
    if i + 3 > bytes.len() {
        return None;
    }
    let (d0, d1, d2) = (bytes[i], bytes[i + 1], bytes[i + 2]);
    if !(b'1'..=b'9').contains(&d0) || !d1.is_ascii_digit() || !d2.is_ascii_digit() {
        return None;
    }
    let after_status = i + 3;
    if after_status < bytes.len() && !is_ascii_ws(bytes[after_status]) {
        return None;
    }
    let status = i64::from(d0 - b'0') * 100 + i64::from(d1 - b'0') * 10 + i64::from(d2 - b'0');
    let mut j = after_status;
    while j < bytes.len() && is_ascii_ws(bytes[j]) {
        j += 1;
    }
    if j < bytes.len() && is_latin1_extra_ws(bytes[j]) {
        return None;
    }
    Some((version, status, &bytes[j..]))
}

/// Reads one status line from `response.fp` and returns `(version, status, reason)`.
fn read_status_parts(rt: &mut Rt, response: Value) -> PyResult<(Value, Value, Value)> {
    let maxline_val = ops::global(rt, response, &G_MAXLINE)?;
    let one = Value::int(1).expect("one");
    let size = add(rt, maxline_val, one)?;
    let fp = get(rt, response, &FP)?;
    let raw = call(rt, fp, &READLINE, &[size])?;
    if let Some(data) = ops::exact_bytes(rt, raw)
        && let Some(maxline) = maxline_val
            .is_int()
            .then(|| usize::try_from(maxline_val.as_int()).ok())
            .flatten()
    {
        let bytes = objects::bytes::as_bytes(&data);
        if bytes.len() > maxline {
            let what = text(rt, &S_STATUS_LINE)?;
            return Err(raise_global(rt, response, &G_LINE_TOO_LONG, &[what]));
        }
        if bytes.is_empty() {
            let msg = text(rt, &S_REMOTE_CLOSED)?;
            return Err(raise_global(rt, response, &G_REMOTE_DISCONNECTED, &[msg]));
        }
        if let Some((ver_bytes, status, reason_bytes)) = parse_plain_status(bytes) {
            // SAFETY: `parse_plain_status` checked that `ver_bytes` is ASCII.
            let version = unsafe { string::from_ascii_unchecked(rt, ver_bytes)? };
            let reason = if reason_bytes.is_empty() {
                text(rt, &S_EMPTY)?
            } else {
                string::from_latin1(rt, reason_bytes)?
            };
            return Ok((version, Value::int(status).expect("100..=999"), reason));
        }
        let line = string::from_latin1(rt, bytes)?;
        return finish_read_status(rt, response, line);
    }
    let encoding = text(rt, &S_LATIN_1)?;
    let str_class = rt.ty(BuiltinType::Str).value(rt);
    let line = objects::call::call(rt, str_class, &[raw, encoding], Value::NONE)?;
    let len = Value::int(i64::try_from(container::len(rt, line)?).unwrap_or(i64::MAX))
        .unwrap_or(Value::NONE);
    let maxline_val = ops::global(rt, response, &G_MAXLINE)?;
    if objects::compare::compare_bool(rt, len, maxline_val, RichOp::Gt)? {
        let what = text(rt, &S_STATUS_LINE)?;
        return Err(raise_global(rt, response, &G_LINE_TOO_LONG, &[what]));
    }
    if !truthy(rt, line)? {
        let msg = text(rt, &S_REMOTE_CLOSED)?;
        return Err(raise_global(rt, response, &G_REMOTE_DISCONNECTED, &[msg]));
    }
    finish_read_status(rt, response, line)
}

/// Reference fallback for unusual or invalid status lines already read into `line`.
fn finish_read_status(rt: &mut Rt, response: Value, line: Value) -> PyResult<(Value, Value, Value)> {
    let two = Value::int(2).expect("two");
    let parts = call(rt, line, &SPLIT, &[Value::NONE, two])?;
    let count = container::len(rt, parts)?;
    let (version, status_str, reason) = if count == 3 {
        let [v, s, r] = ops::unpack::<3>(rt, parts)?;
        (v, s, r)
    } else if count == 2 {
        let [v, s] = ops::unpack::<2>(rt, parts)?;
        (v, s, text(rt, &S_EMPTY)?)
    } else {
        (text(rt, &S_EMPTY)?, Value::NONE, text(rt, &S_EMPTY)?)
    };
    if !starts_with(rt, version, &S_HTTP_PREFIX)? {
        call(rt, response, &CLOSE_CONN, &[])?;
        return Err(raise_global(rt, response, &G_BAD_STATUS_LINE, &[line]));
    }
    let int_class = rt.ty(BuiltinType::Int).value(rt);
    let status = match objects::call::call(rt, int_class, &[status_str], Value::NONE) {
        Ok(value) => value,
        Err(_) if rt.pending_matches(objects::Exc::ValueError) => {
            let err = rt.take_exception();
            return ops::with_handled(rt, err, |rt| {
                let class = ops::global(rt, response, &G_BAD_STATUS_LINE)?;
                Err(ops::raise_in_handler(rt, err, class, &[line]))
            });
        }
        Err(raised) => return Err(raised),
    };
    let low = Value::int(100).expect("100");
    let high = Value::int(999).expect("999");
    if objects::compare::compare_bool(rt, status, low, RichOp::Lt)?
        || objects::compare::compare_bool(rt, status, high, RichOp::Gt)?
    {
        return Err(raise_global(rt, response, &G_BAD_STATUS_LINE, &[line]));
    }
    Ok((version, status, reason))
}

/// `reason.strip()`, avoiding a Python call for narrow strings without extra Latin-1 whitespace.
fn strip_reason(rt: &mut Rt, reason: Value) -> PyResult<Value> {
    if let Some(s) = Gc::<Str>::exact(reason)
        && let Some(bytes) = string::narrow_units(&s)
    {
        let mut start = 0;
        let mut end = bytes.len();
        while start < end && is_ascii_ws(bytes[start]) {
            start += 1;
        }
        while end > start && is_ascii_ws(bytes[end - 1]) {
            end -= 1;
        }
        if start == end {
            return text(rt, &S_EMPTY);
        }
        if !is_latin1_extra_ws(bytes[start]) && !is_latin1_extra_ws(bytes[end - 1]) {
            if start == 0 && end == bytes.len() {
                return Ok(reason);
            }
            return string::from_latin1(rt, &bytes[start..end]);
        }
    }
    call(rt, reason, &STRIP, &[])
}

/// Maps `"HTTP/1.0"`/`"HTTP/0.9"` -> `10`, `"HTTP/1.*"` -> `11`, anything else -> `None`.
fn parse_version_code(rt: &mut Rt, version: Value) -> PyResult<Option<i64>> {
    if let Some(s) = Gc::<Str>::exact(version)
        && let Some(bytes) = string::narrow_units(&s)
    {
        return Ok(match bytes {
            b"HTTP/1.0" | b"HTTP/0.9" => Some(10),
            b if b.starts_with(b"HTTP/1.") => Some(11),
            _ => None,
        });
    }
    if ops::compare_text(rt, version, RichOp::Eq, &S_HTTP_10)?
        || ops::compare_text(rt, version, RichOp::Eq, &S_HTTP_09)?
    {
        Ok(Some(10))
    } else if starts_with(rt, version, &S_HTTP_1_DOT)? {
        Ok(Some(11))
    } else {
        Ok(None)
    }
}

/// First values of the five headers `HTTPResponse.begin` / `_check_close` inspect.
#[derive(Default)]
struct ScannedHeaders {
    transfer_encoding: Option<Value>,
    connection: Option<Value>,
    keep_alive: Option<Value>,
    proxy_connection: Option<Value>,
    content_length: Option<Value>,
}

/// Scans an exact, unpatched `HTTPMessage`'s `_headers` list in one pass when all entries are
/// narrow `(str, str)` pairs under `compat32`.
fn fast_scan_http_message(rt: &mut Rt, headers: Value) -> PyResult<Option<ScannedHeaders>> {
    if rt.type_of(headers).value(rt) != original(rt, Original::HttpMessage)? {
        return Ok(None);
    }
    let found = protocol::method(rt, headers, &GET)?;
    if found.receiver() != headers || found.callable() != original(rt, Original::MessageGet)? {
        return Ok(None);
    }
    if get(rt, headers, &POLICY)? != original(rt, Original::Compat32)? {
        return Ok(None);
    }
    let raw = get(rt, headers, &RAW_HEADERS)?;
    let Some(items) = Gc::<List>::exact(raw) else {
        return Ok(None);
    };
    let mut out = ScannedHeaders::default();
    for index in 0..list::len(items) {
        let Some(entry) = list::item_at(items, index) else {
            return Ok(None);
        };
        let Some(pair) = Gc::<tuple::Tuple>::exact(entry) else {
            return Ok(None);
        };
        if tuple::len(pair) != 2 {
            return Ok(None);
        }
        let key = tuple::item(pair, 0);
        let val = tuple::item(pair, 1);
        let (Some(key_str), Some(val_str)) = (Gc::<Str>::exact(key), Gc::<Str>::exact(val)) else {
            return Ok(None);
        };
        let (Some(name), Some(_)) = (string::narrow_units(&key_str), string::narrow_units(&val_str))
        else {
            return Ok(None);
        };
        match name.len() {
            10 if out.connection.is_none() && name.eq_ignore_ascii_case(b"connection") => {
                out.connection = Some(val);
            }
            10 if out.keep_alive.is_none() && name.eq_ignore_ascii_case(b"keep-alive") => {
                out.keep_alive = Some(val);
            }
            14 if out.content_length.is_none() && name.eq_ignore_ascii_case(b"content-length") => {
                out.content_length = Some(val);
            }
            16 if out.proxy_connection.is_none()
                && name.eq_ignore_ascii_case(b"proxy-connection") =>
            {
                out.proxy_connection = Some(val);
            }
            17 if out.transfer_encoding.is_none()
                && name.eq_ignore_ascii_case(b"transfer-encoding") =>
            {
                out.transfer_encoding = Some(val);
            }
            _ => {}
        }
    }
    Ok(Some(out))
}

fn contains_ignore_ascii_case(haystack: &[u8], needle: &[u8]) -> bool {
    haystack
        .windows(needle.len())
        .any(|window| window.eq_ignore_ascii_case(needle))
}

fn value_contains_ci(value: Option<Value>, needle: &[u8]) -> bool {
    value
        .and_then(Gc::<Str>::exact)
        .and_then(|s| string::narrow_units(&s).map(|b| contains_ignore_ascii_case(b, needle)))
        .unwrap_or(false)
}

fn value_nonempty(value: Option<Value>) -> bool {
    value
        .and_then(Gc::<Str>::exact)
        .is_some_and(|s| string::len(s) > 0)
}

/// `HTTPResponse._check_close` on [`ScannedHeaders`].
fn check_close_scanned(version: i64, scanned: &ScannedHeaders) -> bool {
    if version == 11 {
        return value_contains_ci(scanned.connection, b"close");
    }
    if value_nonempty(scanned.keep_alive) {
        return false;
    }
    if value_contains_ci(scanned.connection, b"keep-alive") {
        return false;
    }
    if value_contains_ci(scanned.proxy_connection, b"keep-alive") {
        return false;
    }
    true
}

/// `bool(tr_enc and tr_enc.lower() == "chunked")`.
fn is_chunked_header(rt: &mut Rt, tr_enc: Value) -> PyResult<bool> {
    if tr_enc.is_none() {
        return Ok(false);
    }
    if let Some(s) = Gc::<Str>::exact(tr_enc)
        && let Some(bytes) = string::narrow_units(&s)
    {
        return Ok(bytes.eq_ignore_ascii_case(b"chunked"));
    }
    if !truthy(rt, tr_enc)? {
        return Ok(false);
    }
    ops::lower_equals(rt, tr_enc, &S_CHUNKED)
}

/// Parses a non-negative `Content-Length` header value, returning `None` on `ValueError` or `< 0`.
fn parse_content_length(rt: &mut Rt, raw: Value) -> PyResult<Value> {
    if let Some(s) = Gc::<Str>::exact(raw)
        && let Some(bytes) = string::narrow_units(&s)
    {
        let mut start = 0;
        let mut end = bytes.len();
        while start < end && is_ascii_ws(bytes[start]) {
            start += 1;
        }
        while end > start && is_ascii_ws(bytes[end - 1]) {
            end -= 1;
        }
        let trimmed = &bytes[start..end];
        if !trimmed.is_empty() && trimmed.len() <= 13 && trimmed.iter().all(u8::is_ascii_digit) {
            let mut n = 0i64;
            for &b in trimmed {
                n = n * 10 + i64::from(b - b'0');
            }
            return Ok(Value::int(n).expect("<= 13 digits fits small int"));
        }
        if trimmed.len() >= 2
            && trimmed[0] == b'-'
            && trimmed[1..].iter().all(u8::is_ascii_digit)
        {
            return Ok(Value::NONE);
        }
    }
    let int_class = rt.ty(BuiltinType::Int).value(rt);
    match objects::call::call(rt, int_class, &[raw], Value::NONE) {
        Ok(value) => {
            let zero = Value::int(0).expect("zero");
            if objects::compare::compare_bool(rt, value, zero, RichOp::Lt)? {
                Ok(Value::NONE)
            } else {
                Ok(value)
            }
        }
        Err(_) if rt.pending_matches(objects::Exc::ValueError) => {
            rt.clear_exception();
            Ok(Value::NONE)
        }
        Err(raised) => Err(raised),
    }
}

/// The natives of `HTTPConnection` (ADR 0228).
struct Connection;

#[native(py, open, module = "http.client", name = "HTTPConnection")]
impl Connection {
    /// Sends the buffered request and an optional body.
    #[native(
        signature = "(self, message_body=None, encode_chunked=False)",
        doc = "Send the currently buffered request and clear the buffer.\n\nAppends an extra \\r\\n to the buffer.\nA message_body may be specified, to be appended to the request.\n"
    )]
    fn _send_output(
        this: This,
        rt: &mut Rt,
        message_body: Option<Value>,
        encode_chunked: Option<Value>,
    ) -> PyResult<()> {
        let connection = this.value();
        let body = message_body.unwrap_or(Value::NONE);
        let chunked = encode_chunked.unwrap_or(Value::FALSE);
        let buffer = get(rt, connection, &BUFFER)?;
        let plain_body = body.is_none() || ops::exact_bytes(rt, body).is_some();
        let Some(lines) = Gc::<List>::exact(buffer).filter(|_| plain_body) else {
            return call_original(rt, &CONNECTION, SEND_OUTPUT, connection, &[body, chunked])
                .map(drop);
        };
        // self._buffer.extend((b"", b"")); msg = b"\r\n".join(self._buffer); del self._buffer[:]
        let empty = objects::bytes::from_bytes(rt, b"")?;
        list::extend_from_slice(rt, lines, &[empty, empty])?;
        let buffer = get(rt, connection, &BUFFER)?;
        let message = join_bytes(rt, b"\r\n", buffer)?;
        let buffer = get(rt, connection, &BUFFER)?;
        match Gc::<List>::exact(buffer) {
            Some(lines) => list::truncate(lines, 0),
            None => {
                let all = objects::slice::new(rt, Value::NONE, Value::NONE, Value::NONE)?;
                container::delitem(rt, buffer, all)?;
            }
        }
        send_via(rt, connection, message)?;
        if body.is_none() {
            return Ok(());
        }
        let data = ops::exact_bytes(rt, body).expect("checked above");
        let size = objects::bytes::as_bytes(&data).len();
        let chunking = truthy(rt, chunked)? && {
            let version = get(rt, connection, &HTTP_VSN)?;
            objects::compare::compare_bool(rt, version, Value::int(11).expect("small"), RichOp::Eq)?
        };
        if size == 0 {
            if debugging(rt, connection)? {
                let note = text(rt, &S_ZERO_CHUNK)?;
                print(rt, connection, &[note])?;
            }
        } else {
            let chunk = if chunking {
                let head = format!("{size:X}\r\n");
                objects::bytes::from_parts(
                    rt,
                    &[head.as_bytes(), objects::bytes::as_bytes(&data), b"\r\n"],
                )?
            } else {
                body
            };
            send_via(rt, connection, chunk)?;
        }
        let chunking = truthy(rt, chunked)? && {
            let version = get(rt, connection, &HTTP_VSN)?;
            objects::compare::compare_bool(rt, version, Value::int(11).expect("small"), RichOp::Eq)?
        };
        if chunking {
            let end = objects::bytes::from_bytes(rt, b"0\r\n\r\n")?;
            send_via(rt, connection, end)?;
        }
        Ok(())
    }

    /// Sends `data` on the socket, connecting first when allowed.
    #[native(
        signature = "(self, data)",
        doc = "Send 'data' to the server.\n``data`` can be a string object, a bytes object, an array object, a\nfile-like object that supports a .read() method, or an iterable object.\n"
    )]
    fn send(this: This, rt: &mut Rt, data: Value) -> PyResult<()> {
        let connection = this.value();
        if ops::exact_bytes(rt, data).is_none() {
            return call_original(rt, &CONNECTION, SEND_INDEX, connection, &[data]).map(drop);
        }
        if get(rt, connection, &SOCK)?.is_none() {
            let auto = get(rt, connection, &AUTO_OPEN)?;
            if !truthy(rt, auto)? {
                return Err(raise_global(rt, connection, &G_NOT_CONNECTED, &[]));
            }
            call(rt, connection, &CONNECT, &[])?;
        }
        if debugging(rt, connection)? {
            let label = text(rt, &S_SEND_LABEL)?;
            let shown = objects::repr::repr(rt, data)?;
            print(rt, connection, &[label, shown])?;
        }
        // An exact `bytes` has no `read`: the source audits and sends it whole.
        let sys = ops::global(rt, connection, &G_SYS)?;
        let event = text(rt, &S_HTTP_CLIENT_SEND)?;
        call(rt, sys, &AUDIT, &[event, connection, data])?;
        let sock = get(rt, connection, &SOCK)?;
        if call(rt, sock, &SENDALL, &[data]).is_ok() {
            return Ok(());
        }
        if !rt.pending_matches(objects::Exc::TypeError) {
            return Err(rt.raised());
        }
        let error = rt.take_exception();
        ops::with_handled(rt, error, |rt| {
            let collections = ops::global(rt, connection, &G_COLLECTIONS)?;
            let abc = get(rt, collections, &ABC)?;
            let iterable = get(rt, abc, &ITERABLE)?;
            if ops::isinstance(rt, data, iterable)? {
                let items = container::iter(rt, data)?;
                while let Some(item) = container::next(rt, items)? {
                    let sock = get(rt, connection, &SOCK)?;
                    call(rt, sock, &SENDALL, &[item])?;
                }
                return Ok(());
            }
            let kind = rt.type_of(data).value(rt);
            let message = ops::percent(rt, &S_DATA_TYPE, &[kind])?;
            let class = rt.ty(BuiltinType::TypeError).value(rt);
            Err(ops::raise_in_handler(rt, error, class, &[message]))
        })
    }

    /// Starts a request: the request line and the standard headers.
    #[native(
        signature = "(self, method, url, skip_host=False, skip_accept_encoding=False)",
        doc = "Send a request to the server.\n\n'method' specifies an HTTP request method, e.g. 'GET'.\n'url' specifies the object being requested, e.g. '/index.html'.\n'skip_host' if True does not add automatically a 'Host:' header\n'skip_accept_encoding' if True does not add automatically an\n   'Accept-Encoding:' header\n"
    )]
    fn putrequest(
        this: This,
        rt: &mut Rt,
        method: Value,
        url: Value,
        skip_host: Option<Value>,
        skip_accept_encoding: Option<Value>,
    ) -> PyResult<()> {
        let connection = this.value();
        let previous = get(rt, connection, &RESPONSE_NAME)?;
        if truthy(rt, previous)? {
            let previous = get(rt, connection, &RESPONSE_NAME)?;
            let closed = call(rt, previous, &ISCLOSED, &[])?;
            if truthy(rt, closed)? {
                set(rt, connection, &RESPONSE_NAME, Value::NONE)?;
            }
        }
        let state = get(rt, connection, &STATE)?;
        let idle = ops::global(rt, connection, &G_CS_IDLE)?;
        if objects::compare::compare_bool(rt, state, idle, RichOp::Eq)? {
            let started = ops::global(rt, connection, &G_CS_REQ_STARTED)?;
            set(rt, connection, &STATE, started)?;
        } else {
            let state = get(rt, connection, &STATE)?;
            return Err(raise_global(
                rt,
                connection,
                &G_CANNOT_SEND_REQUEST,
                &[state],
            ));
        }
        ops::invoke(
            rt,
            connection,
            &VALIDATE_METHOD,
            Self::PY__VALIDATE_METHOD,
            &[method],
            |rt| Self::_validate_method(this, rt, method).map(|()| Value::NONE),
        )?;
        set(rt, connection, &METHOD, method)?;
        let url = if truthy(rt, url)? {
            url
        } else {
            text(rt, &S_SLASH)?
        };
        ops::invoke(
            rt,
            connection,
            &VALIDATE_PATH,
            Self::PY__VALIDATE_PATH,
            &[url],
            |rt| Self::_validate_path(this, rt, url).map(|()| Value::NONE),
        )?;
        let version = get(rt, connection, &HTTP_VSN_STR)?;
        let request = ops::percent(rt, &S_REQUEST, &[method, url, version])?;
        let output = protocol::method(rt, connection, &OUTPUT)?;
        let encoded = ops::invoke(
            rt,
            connection,
            &ENCODE_REQUEST,
            Self::PY__ENCODE_REQUEST,
            &[request],
            |rt| Self::_encode_request(this, rt, request),
        )?;
        if output.is(Self::PY__OUTPUT) {
            Self::_output(this, rt, encoded)?;
        } else {
            output.call(rt, &[encoded], Value::NONE)?;
        }

        let version = get(rt, connection, &HTTP_VSN)?;
        if !objects::compare::compare_bool(rt, version, Value::int(11).expect("small"), RichOp::Eq)?
        {
            return Ok(());
        }
        let skip_host = match skip_host {
            Some(flag) => truthy(rt, flag)?,
            None => false,
        };
        if !skip_host {
            put_host(rt, connection, url)?;
        }
        let skip_accept_encoding = match skip_accept_encoding {
            Some(flag) => truthy(rt, flag)?,
            None => false,
        };
        if !skip_accept_encoding {
            let name = text(rt, &S_ACCEPT_ENCODING)?;
            let value = text(rt, &S_IDENTITY)?;
            ops::invoke(
                rt,
                connection,
                &PUTHEADER,
                Self::PY_PUTHEADER,
                &[name, value],
                |rt| Self::putheader(this, rt, name, &[value]).map(|()| Value::NONE),
            )?;
        }
        Ok(())
    }

    /// Buffers one header line.
    #[native(
        signature = "(self, header, *values)",
        doc = "Send a request header line to the server.\n\nFor example: h.putheader('Accept', 'text/html')\n"
    )]
    fn putheader(this: This, rt: &mut Rt, header: Value, values: &[Value]) -> PyResult<()> {
        let connection = this.value();
        let state = get(rt, connection, &STATE)?;
        let started = ops::global(rt, connection, &G_CS_REQ_STARTED)?;
        if objects::compare::compare_bool(rt, state, started, RichOp::Ne)? {
            return Err(raise_global(rt, connection, &G_CANNOT_SEND_HEADER, &[]));
        }
        let header = if has_encode(rt, header)? {
            encode(rt, connection, header, &S_ASCII, None)?
        } else {
            header
        };
        if !legal_header_name(rt, connection, header)? {
            let message = ops::percent(rt, &S_INVALID_NAME, &[header])?;
            let class = rt.ty(BuiltinType::ValueError).value(rt);
            return Err(ops::raise_new(rt, class, &[message]));
        }
        let int = rt.ty(BuiltinType::Int).value(rt);
        // The encoded values stay rooted while the next one encodes and while they are joined,
        // either of which can collect (docs/contracts/gc.md, rule G1).
        let line = objects::runtime::try_rooted(rt, values.len(), |rt, encoded| {
            for (index, &one) in values.iter().enumerate() {
                let one = if has_encode(rt, one)? {
                    encode(rt, connection, one, &S_LATIN_1, None)?
                } else if ops::isinstance(rt, one, int)? {
                    let digits = ops::to_str(rt, one)?;
                    encode(rt, connection, digits, &S_ASCII, None)?
                } else {
                    one
                };
                if illegal_header_value(rt, connection, one)? {
                    let message = ops::percent(rt, &S_INVALID_VALUE, &[one])?;
                    let class = rt.ty(BuiltinType::ValueError).value(rt);
                    return Err(ops::raise_new(rt, class, &[message]));
                }
                encoded.set(index, one);
            }
            // header + b': ' + b'\r\n\t'.join(values), in one copy when every part is an exact
            // `bytes` (the join of one exact `bytes` is that `bytes`).
            let exact = ops::exact_bytes(rt, header).zip(match encoded[..] {
                [one] => ops::exact_bytes(rt, one),
                _ => None,
            });
            if let Some((name, value)) = exact {
                objects::bytes::from_parts(
                    rt,
                    &[
                        objects::bytes::as_bytes(&name),
                        b": ",
                        objects::bytes::as_bytes(&value),
                    ],
                )
            } else {
                let joined = list::from_slice(rt, encoded)?;
                let value = join_bytes(rt, b"\r\n\t", joined)?;
                let separator = objects::bytes::from_bytes(rt, b": ")?;
                let head = concat_bytes(rt, header, separator)?;
                concat_bytes(rt, head, value)
            }
        })?;
        ops::invoke(rt, connection, &OUTPUT, Self::PY__OUTPUT, &[line], |rt| {
            Self::_output(this, rt, line).map(|()| Value::NONE)
        })
        .map(drop)
    }

    /// Appends one line to the request buffer.
    #[native(
        signature = "(self, s)",
        doc = "Add a line of output to the current request buffer.\n\nAssumes that the line does *not* end with \\r\\n.\n"
    )]
    fn _output(this: This, rt: &mut Rt, s: Value) -> PyResult<()> {
        let buffer = get(rt, this.value(), &BUFFER)?;
        if let Some(lines) = Gc::<List>::exact(buffer) {
            return list::append(rt, lines, s);
        }
        static APPEND: Name = Name::new("append");
        call(rt, buffer, &APPEND, &[s]).map(drop)
    }

    /// `request.encode('ascii')`.
    #[native(signature = "(self, request)", doc = "")]
    fn _encode_request(this: This, rt: &mut Rt, request: Value) -> PyResult<Value> {
        let _ = this;
        encode(rt, this.value(), request, &S_ASCII, None)
    }

    /// Refuses a method holding a control character.
    #[native(
        signature = "(self, method)",
        doc = "Validate a method name for putrequest."
    )]
    fn _validate_method(this: This, rt: &mut Rt, method: Value) -> PyResult<()> {
        let _ = this;
        validate(
            rt,
            this.value(),
            method,
            Original::MethodPattern,
            &G_METHOD_PATTERN,
            |unit| unit < 0x20,
            &S_BAD_METHOD,
            &G_VALUE_ERROR,
        )
    }

    /// Refuses a URL holding a control character or a space.
    #[native(signature = "(self, url)", doc = "Validate a url for putrequest.")]
    fn _validate_path(this: This, rt: &mut Rt, url: Value) -> PyResult<()> {
        let _ = this;
        validate(
            rt,
            this.value(),
            url,
            Original::UrlPattern,
            &G_URL_PATTERN,
            url_control,
            &S_BAD_URL,
            &G_INVALID_URL,
        )
    }

    /// Refuses a host holding a control character or a space.
    #[native(
        signature = "(self, host)",
        doc = "Validate a host so it doesn't contain control characters."
    )]
    fn _validate_host(this: This, rt: &mut Rt, host: Value) -> PyResult<()> {
        let _ = this;
        validate(
            rt,
            this.value(),
            host,
            Original::UrlPattern,
            &G_URL_PATTERN,
            url_control,
            &S_BAD_URL,
            &G_INVALID_URL,
        )
    }

    /// Ends the headers and sends the request.
    #[native(
        signature = "(self, message_body=None, *, encode_chunked=False)",
        doc = "Indicate that the last header line has been sent to the server.\n\nThis method sends the request to the server.  The optional message_body\nargument can be used to pass a message body associated with the\nrequest.\n"
    )]
    fn endheaders(
        this: This,
        rt: &mut Rt,
        message_body: Option<Value>,
        encode_chunked: Option<Value>,
    ) -> PyResult<()> {
        let connection = this.value();
        let state = get(rt, connection, &STATE)?;
        let started = ops::global(rt, connection, &G_CS_REQ_STARTED)?;
        if objects::compare::compare_bool(rt, state, started, RichOp::Eq)? {
            let sent = ops::global(rt, connection, &G_CS_REQ_SENT)?;
            set(rt, connection, &STATE, sent)?;
        } else {
            return Err(raise_global(rt, connection, &G_CANNOT_SEND_HEADER, &[]));
        }
        let send_output = protocol::method(rt, connection, &SEND_OUTPUT_NAME)?;
        let body = message_body.unwrap_or(Value::NONE);
        let chunked = encode_chunked.unwrap_or(Value::FALSE);
        if send_output.is(Self::PY__SEND_OUTPUT) {
            return Self::_send_output(this, rt, Some(body), Some(chunked));
        }
        let keyword = ENCODE_CHUNKED.get(rt)?;
        let names = tuple::from_slice(rt, &[keyword])?;
        send_output.call(rt, &[body, chunked], names).map(drop)
    }
}

/// `putrequest`'s `Host` header for `url`.
fn put_host(rt: &mut Rt, connection: Value, url: Value) -> PyResult<()> {
    let mut netloc = text(rt, &S_EMPTY)?;
    if starts_with(rt, url, &S_HTTP)? {
        let urlsplit = ops::global(rt, connection, &G_URLSPLIT)?;
        let parts = objects::call::call(rt, urlsplit, &[url], Value::NONE)?;
        let [_, location, _, _, _] = ops::unpack::<5>(rt, parts)?;
        netloc = location;
    }
    let host_header = |rt: &mut Rt| text(rt, &S_HOST);
    if truthy(rt, netloc)? {
        let encoded = encode(rt, connection, netloc, &S_ASCII, Some(&S_IDNA))?;
        let strip = ops::global(rt, connection, &G_STRIP_IPV6_IFACE)?;
        let putheader = protocol::method(rt, connection, &PUTHEADER)?;
        let name = host_header(rt)?;
        let value = objects::call::call(rt, strip, &[encoded], Value::NONE)?;
        return put(rt, connection, putheader, name, value);
    }
    let tunnel = get(rt, connection, &TUNNEL_HOST)?;
    let (host, port) = if truthy(rt, tunnel)? {
        (
            get(rt, connection, &TUNNEL_HOST)?,
            get(rt, connection, &TUNNEL_PORT)?,
        )
    } else {
        (
            get(rt, connection, &HOST)?,
            get(rt, connection, &PORT_NAME)?,
        )
    };
    let mut encoded = encode(rt, connection, host, &S_ASCII, Some(&S_IDNA))?;
    static WRAP_IPV6: Name = Name::new("_wrap_ipv6");
    encoded = call(rt, connection, &WRAP_IPV6, &[encoded])?;
    let colon = text(rt, &S_COLON)?;
    if container::contains(rt, host, colon)? {
        let strip = ops::global(rt, connection, &G_STRIP_IPV6_IFACE)?;
        encoded = objects::call::call(rt, strip, &[encoded], Value::NONE)?;
    }
    let default_port = get(rt, connection, &DEFAULT_PORT)?;
    if objects::compare::compare_bool(rt, port, default_port, RichOp::Eq)? {
        let putheader = protocol::method(rt, connection, &PUTHEADER)?;
        let name = host_header(rt)?;
        return put(rt, connection, putheader, name, encoded);
    }
    let ascii = text(rt, &S_ASCII)?;
    let decoded = call(rt, encoded, &DECODE, &[ascii])?;
    let putheader = protocol::method(rt, connection, &PUTHEADER)?;
    let name = host_header(rt)?;
    let value = ops::percent(rt, &S_HOST_PORT, &[decoded, port])?;
    put(rt, connection, putheader, name, value)
}

/// `self.send(data)`: the native's body when the lookup finds the port's own.
fn send_via(rt: &mut Rt, connection: Value, data: Value) -> PyResult<()> {
    ops::invoke(rt, connection, &SEND, Connection::PY_SEND, &[data], |rt| {
        Connection::send(This::new(connection), rt, data).map(|()| Value::NONE)
    })
    .map(drop)
}

/// Calls the `putheader` a lookup found: the native's body when it is the port's own.
fn put(
    rt: &mut Rt,
    connection: Value,
    putheader: protocol::Found,
    name: Value,
    value: Value,
) -> PyResult<()> {
    if putheader.is(Connection::PY_PUTHEADER) {
        return Connection::putheader(This::new(connection), rt, name, &[value]);
    }
    putheader.call(rt, &[name, value], Value::NONE).map(drop)
}

/// A URL character the source's `[\x00-\x20\x7f]` matches.
const fn url_control(unit: u8) -> bool {
    unit <= 0x20 || unit == 0x7f
}

/// The source's validators: `match = <pattern>.search(value)`, then the error `class` with
/// the `message` format (`{value!r}` and `{match.group()!r}`) when it matched. A narrow exact
/// `str` is scanned in place while the global still holds the module's pattern; anything else
/// asks the pattern.
fn validate(
    rt: &mut Rt,
    owner: Value,
    value: Value,
    which: Original,
    global: &'static ops::ModuleGlobal,
    matches: impl Fn(u8) -> bool,
    message: &'static Name,
    class: &'static ops::ModuleGlobal,
) -> PyResult<()> {
    let pattern = ops::global(rt, owner, global)?;
    if pattern == original(rt, which)?
        && let Some(found) = Gc::<Str>::exact(value)
        && let Some(units) = string::narrow_units(&found)
        && !units.iter().any(|&unit| matches(unit))
    {
        return Ok(());
    }
    static SEARCH: Name = Name::new("search");
    static GROUP: Name = Name::new("group");
    let found = call(rt, pattern, &SEARCH, &[value])?;
    if !truthy(rt, found)? {
        return Ok(());
    }
    let shown = objects::repr::repr(rt, value)?;
    let group = call(rt, found, &GROUP, &[])?;
    let group = objects::repr::repr(rt, group)?;
    let head = text(rt, message)?;
    let middle = text(rt, &S_FOUND_AT_LEAST)?;
    let close = text(rt, &S_CLOSE_PAREN)?;
    let text = ops::fstring(rt, &[head, shown, middle, group, close])?;
    let class = ops::global(rt, owner, class)?;
    Err(ops::raise_new(rt, class, &[text]))
}
