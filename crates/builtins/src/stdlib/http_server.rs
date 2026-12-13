//! `http.server`, ported (docs/roadmap/stdlib-in-rust.md, P3 item 3.10; ADR 0217, ADR 0228).
//!
//! The source's imports, classes and functions are the members file `http_server/members.py`
//! (its `datetime`, `html`, `mimetypes` and `shutil` imports are `lazy import`s, resolved by
//! the first code that reads them); `__all__`, `DEFAULT_ERROR_MESSAGE`,
//! `DEFAULT_ERROR_CONTENT_TYPE` and `nobody` are bound in Rust. `BaseHTTPRequestHandler` is
//! the members' class; the methods every request runs are natives installed in it
//! ([`super::port::methods`]): `parse_request`, `handle_one_request`, `handle`, the
//! response-header methods, the logging methods and the strings they log. Each follows its
//! source line by line through the attribute and call protocols, so overrides, instance
//! attributes and patched module globals behave as with the source. `parse_request` handles
//! request lines of the form `METHOD SP PATH SP HTTP/1.x` in Rust and runs the source's
//! function for every other line.

use std::time::{SystemTime, UNIX_EPOCH};

use objects::compare::RichOp;
use objects::list::{self, List};
use objects::string::{self, Str};
use objects::{Gc, PyResult, Rt, container, tuple};
use vm::binding::{Name, This, Value, native, protocol};
use vm::import::{LibraryPort, PortModule};
use vm::{StateKey, VmThread};

use super::port::methods::{self, call_original};
use super::port::ops::{self, add, call, get, set, text, truthy};
use super::port::{attr, bind, lookup, members, reserve, str_list};

/// The `http.server` port.
pub static PORT: LibraryPort = LibraryPort {
    name: "http.server",
    doc: Some(DOC),
    imports: &[],
    natives: &[],
    exec,
};

/// The module docstring.
const DOC: &str = "HTTP server classes.\n\nNote: BaseHTTPRequestHandler doesn't implement any HTTP request; see\nSimpleHTTPRequestHandler for simple implementations of GET, HEAD and POST.\n\nIt does, however, optionally implement HTTP/1.1 persistent connections.\n\nXXX To do:\n\n- log requests even later (to capture byte count)\n- log user-agent header and other interesting goodies\n- send error log to separate file\n";

/// `DEFAULT_ERROR_MESSAGE`.
const DEFAULT_ERROR_MESSAGE: &str = "<!DOCTYPE HTML>\n<html lang=\"en\">\n    <head>\n        <meta charset=\"utf-8\">\n        <style type=\"text/css\">\n            :root {\n                color-scheme: light dark;\n            }\n        </style>\n        <title>Error response</title>\n    </head>\n    <body>\n        <h1>Error response</h1>\n        <p>Error code: %(code)d</p>\n        <p>Message: %(message)s.</p>\n        <p>Error code explanation: %(code)s - %(explain)s.</p>\n    </body>\n</html>\n";

/// `__all__`.
const ALL: [&str; 6] = [
    "HTTPServer",
    "ThreadingHTTPServer",
    "HTTPSServer",
    "ThreadingHTTPSServer",
    "BaseHTTPRequestHandler",
    "SimpleHTTPRequestHandler",
];

/// The module's names in the order the source binds them.
const ORDER: [&str; 34] = [
    "__all__",
    "datetime",
    "email",
    "html",
    "http",
    "io",
    "itertools",
    "mimetypes",
    "os",
    "posixpath",
    "shutil",
    "socket",
    "socketserver",
    "sys",
    "time",
    "urllib",
    "HTTPStatus",
    "_colorize",
    "DEFAULT_ERROR_MESSAGE",
    "DEFAULT_ERROR_CONTENT_TYPE",
    "HTTPServer",
    "ThreadingHTTPServer",
    "HTTPSServer",
    "ThreadingHTTPSServer",
    "BaseHTTPRequestHandler",
    "SimpleHTTPRequestHandler",
    "nobody",
    "nobody_uid",
    "executable",
    "_get_best_family",
    "_make_server",
    "test",
    "_main",
    "__getattr__",
];

// The module globals the natives read at call time.
static G_COLORIZE: ops::ModuleGlobal = ops::ModuleGlobal::new("http.server", "_colorize");
static G_EMAIL: ops::ModuleGlobal = ops::ModuleGlobal::new("http.server", "email");
static G_HTTP: ops::ModuleGlobal = ops::ModuleGlobal::new("http.server", "http");
static G_HTTP_STATUS: ops::ModuleGlobal = ops::ModuleGlobal::new("http.server", "HTTPStatus");
static G_INT: ops::ModuleGlobal = ops::ModuleGlobal::new("http.server", "int");
static G_SYS: ops::ModuleGlobal = ops::ModuleGlobal::new("http.server", "sys");
static G_TIME: ops::ModuleGlobal = ops::ModuleGlobal::new("http.server", "time");
static G_TIMEOUT_ERROR: ops::ModuleGlobal = ops::ModuleGlobal::new("http.server", "TimeoutError");

/// The functions of the members' `BaseHTTPRequestHandler` the natives replaced.
static ORIGINALS: StateKey = StateKey::new("http.server.BaseHTTPRequestHandler");
/// `(time, time.time, email.utils.formatdate)` captured at module exec for `date_time_string`.
static DATE_ORIGINALS: StateKey = StateKey::new("http.server.dateOriginals");
/// Cached second and formatted RFC 2822 GMT date string for `date_time_string`.
static DATE_SECOND: StateKey = StateKey::new("http.server.dateSecond");
static DATE_VALUE: StateKey = StateKey::new("http.server.dateValue");

/// `parse_request`'s index in [`METHODS`] (its source runs for unusual request lines).
const PARSE_REQUEST: usize = 0;

/// The natives installed in `BaseHTTPRequestHandler`.
const METHODS: [(&str, &vm::binding::MethodDef); 15] = [
    ("parse_request", Handler::PY_PARSE_REQUEST),
    ("handle_one_request", Handler::PY_HANDLE_ONE_REQUEST),
    ("handle", Handler::PY_HANDLE),
    ("send_response", Handler::PY_SEND_RESPONSE),
    ("send_response_only", Handler::PY_SEND_RESPONSE_ONLY),
    ("send_header", Handler::PY_SEND_HEADER),
    ("end_headers", Handler::PY_END_HEADERS),
    ("flush_headers", Handler::PY_FLUSH_HEADERS),
    ("_colorize_request", Handler::PY__COLORIZE_REQUEST),
    ("log_request", Handler::PY_LOG_REQUEST),
    ("log_message", Handler::PY_LOG_MESSAGE),
    ("version_string", Handler::PY_VERSION_STRING),
    ("date_time_string", Handler::PY_DATE_TIME_STRING),
    ("log_date_time_string", Handler::PY_LOG_DATE_TIME_STRING),
    ("address_string", Handler::PY_ADDRESS_STRING),
];

/// Builds `http.server` in `target`.
fn exec(vm: &mut VmThread, target: &PortModule<'_>) -> PyResult<()> {
    let namespace = target.namespace;
    reserve(vm, namespace, &ORDER)?;
    let all = str_list(vm, &ALL)?;
    bind(vm, namespace, "__all__", all.value(&vm.rt))?;
    let message = string::from_str(&mut vm.rt, DEFAULT_ERROR_MESSAGE)?;
    bind(vm, namespace, "DEFAULT_ERROR_MESSAGE", message)?;
    let content_type = string::from_str(&mut vm.rt, "text/html;charset=utf-8")?;
    bind(vm, namespace, "DEFAULT_ERROR_CONTENT_TYPE", content_type)?;
    bind(vm, namespace, "nobody", Value::NONE)?;
    members::instantiate(vm, target, &members::HTTP_SERVER)?;
    let time_mod = lookup(vm, namespace, "time")?.expect("imported");
    let time_fn = attr(vm, time_mod, "time")?;
    let email_mod = lookup(vm, namespace, "email")?.expect("imported");
    let utils_mod = attr(vm, email_mod, "utils")?;
    let formatdate = attr(vm, utils_mod, "formatdate")?;
    let date_kept = tuple::from_slice(&mut vm.rt, &[time_mod, time_fn, formatdate])?;
    vm.set_state(&DATE_ORIGINALS, date_kept);
    let class = lookup(vm, namespace, "BaseHTTPRequestHandler")?.expect("a member");
    methods::install(vm, target, class, &METHODS, &ORIGINALS)
}

// Attribute and global names.
static ADDRESS_STRING: Name = Name::new("address_string");
static APPEND: Name = Name::new("append");
static CLIENT: Name = Name::new("client");
static CLIENT_ADDRESS: Name = Name::new("client_address");
static CLOSE_CONNECTION: Name = Name::new("close_connection");
static COLORIZE_REQUEST: Name = Name::new("_colorize_request");
static COMMAND: Name = Name::new("command");
static CONTROL_CHAR_TABLE: Name = Name::new("_control_char_table");
static DATE_TIME_STRING: Name = Name::new("date_time_string");
static DEFAULT_REQUEST_VERSION: Name = Name::new("default_request_version");
static DEFAULT_RESPONSE_HEADERS: Name = Name::new("_default_response_headers");
static ENCODE: Name = Name::new("encode");
static ERROR: Name = Name::new("error");
static FLUSH: Name = Name::new("flush");
static FLUSH_HEADERS: Name = Name::new("flush_headers");
static FORMATDATE: Name = Name::new("formatdate");
static GET: Name = Name::new("get");
static GET_THEME: Name = Name::new("get_theme");
static HANDLE_EXPECT_100: Name = Name::new("handle_expect_100");
static HANDLE_ONE_REQUEST: Name = Name::new("handle_one_request");
static HEADERS: Name = Name::new("headers");
static HEADERS_BUFFER: Name = Name::new("_headers_buffer");
static HTTP_EXCEPTION: Name = Name::new("HTTPException");
static HTTP_SERVER: Name = Name::new("http_server");
static JOIN: Name = Name::new("join");
static LINE_TOO_LONG: Name = Name::new("LineTooLong");
static LOCALTIME: Name = Name::new("localtime");
static LOG_DATE_TIME_STRING: Name = Name::new("log_date_time_string");
static LOG_ERROR: Name = Name::new("log_error");
static LOG_IS_ERROR: Name = Name::new("_log_is_error");
static LOG_MESSAGE: Name = Name::new("log_message");
static LOG_REQUEST: Name = Name::new("log_request");
static LOG_REQUEST_INFO: Name = Name::new("_log_request_info");
static LSTRIP: Name = Name::new("lstrip");
static MESSAGE_CLASS: Name = Name::new("MessageClass");
static MONTHNAME: Name = Name::new("monthname");
static NOT_IMPLEMENTED: Name = Name::new("NOT_IMPLEMENTED");
static PARSE_HEADERS: Name = Name::new("parse_headers");
static PARSE_REQUEST_NAME: Name = Name::new("parse_request");
static PATH: Name = Name::new("path");
static PATH_STYLE: Name = Name::new("path");
static PROTOCOL_VERSION: Name = Name::new("protocol_version");
static RAW_REQUESTLINE: Name = Name::new("raw_requestline");
static READLINE: Name = Name::new("readline");
static REQUEST_HEADER_FIELDS_TOO_LARGE: Name = Name::new("REQUEST_HEADER_FIELDS_TOO_LARGE");
static REQUEST_URI_TOO_LONG: Name = Name::new("REQUEST_URI_TOO_LONG");
static REQUEST_VERSION: Name = Name::new("request_version");
static REQUESTLINE: Name = Name::new("requestline");
static RESET: Name = Name::new("reset");
static RESPONSES: Name = Name::new("responses");
static RFILE: Name = Name::new("rfile");
static SEND_ERROR: Name = Name::new("send_error");
static SEND_HEADER: Name = Name::new("send_header");
static SEND_RESPONSE_ONLY: Name = Name::new("send_response_only");
static SERVER_VERSION: Name = Name::new("server_version");
static SIZE: Name = Name::new("size");
static SPLIT: Name = Name::new("split");
static STARTSWITH: Name = Name::new("startswith");
static STATUS_CLIENT_ERROR: Name = Name::new("status_client_error");
static STATUS_INFORMATIONAL: Name = Name::new("status_informational");
static STATUS_OK: Name = Name::new("status_ok");
static STATUS_REDIRECT: Name = Name::new("status_redirect");
static STATUS_SERVER_ERROR: Name = Name::new("status_server_error");
static STDERR: Name = Name::new("stderr");
static SYS_VERSION: Name = Name::new("sys_version");
static TIME: Name = Name::new("time");
static TIMESTAMP: Name = Name::new("timestamp");
static TRANSLATE: Name = Name::new("translate");
static TTY_FILE: Name = Name::new("tty_file");
static UTILS: Name = Name::new("utils");
static USEGMT: Name = Name::new("usegmt");
static VALUE: Name = Name::new("value");
static VERSION_STRING: Name = Name::new("version_string");
static WFILE: Name = Name::new("wfile");
static WRITE: Name = Name::new("write");

// String literals of the source.
static S_EMPTY: Name = Name::new("");
static S_SPACE: Name = Name::new(" ");
static S_SLASH: Name = Name::new("/");
static S_DOUBLE_SLASH: Name = Name::new("//");
static S_DASH: Name = Name::new("-");
static S_DO: Name = Name::new("do_");
static S_HTTP_09: Name = Name::new("HTTP/0.9");
static S_HTTP_10: Name = Name::new("HTTP/1.0");
static S_HTTP_11: Name = Name::new("HTTP/1.1");
static S_CONNECTION_HEADER: Name = Name::new("Connection");
static S_EXPECT_HEADER: Name = Name::new("Expect");
static S_CLOSE: Name = Name::new("close");
static S_KEEP_ALIVE: Name = Name::new("keep-alive");
static S_CONTINUE: Name = Name::new("100-continue");
static S_CONNECTION: Name = Name::new("connection");
static S_SERVER: Name = Name::new("Server");
static S_DATE: Name = Name::new("Date");
static S_LATIN_1: Name = Name::new("latin-1");
static S_STRICT: Name = Name::new("strict");
static S_LINE_TOO_LONG: Name = Name::new("Line too long");
static S_TOO_MANY_HEADERS: Name = Name::new("Too many headers");
static S_TIMED_OUT: Name = Name::new("Request timed out: %r");
static S_UNSUPPORTED: Name = Name::new("Unsupported method (%r)");
static S_STATUS_LINE: Name = Name::new("%s %d %s\r\n");
static S_HEADER_LINE: Name = Name::new("%s: %s\r\n");
static S_REQUEST_LOG: Name = Name::new("\"%s\" %s %s");
static S_LOG_DATE: Name = Name::new("%02d/%3s/%04d %02d:%02d:%02d");
static S_QUOTE: Name = Name::new("\"");
static S_LOG_SEPARATOR: Name = Name::new(" - - [");
static S_LOG_CLOSE: Name = Name::new("]");
static S_NEWLINE: Name = Name::new("\n");

/// `self.<name>` of the module global `http.client`, as `http.client.<name>` reads it.
fn client_attr(rt: &mut Rt, owner: Value, name: &'static Name) -> PyResult<Value> {
    let http = ops::global(rt, owner, &G_HTTP)?;
    let client = get(rt, http, &CLIENT)?;
    get(rt, client, name)
}

/// `HTTPStatus.<name>`, through the module global.
fn status(rt: &mut Rt, owner: Value, name: &'static Name) -> PyResult<Value> {
    let class = ops::global(rt, owner, &G_HTTP_STATUS)?;
    get(rt, class, name)
}

/// `value.startswith(prefix)`, in place for an exact `str`.
fn starts_with(rt: &mut Rt, value: Value, prefix: &'static Name) -> PyResult<bool> {
    if let Some(found) = Gc::<Str>::exact(value)
        && let Some(units) = string::narrow_units(&found)
    {
        return Ok(units.starts_with(prefix.text().as_bytes()));
    }
    let prefix = text(rt, prefix)?;
    let result = call(rt, value, &STARTSWITH, &[prefix])?;
    truthy(rt, result)
}

/// `text.encode('latin-1', 'strict')`: the code units of a narrow exact `str`, else the
/// method.
fn encode_latin1(rt: &mut Rt, value: Value) -> PyResult<Value> {
    if let Some(found) = Gc::<Str>::exact(value)
        && let Some(units) = string::narrow_units(&found)
    {
        return objects::bytes::from_bytes(rt, units);
    }
    let encoding = text(rt, &S_LATIN_1)?;
    let errors = text(rt, &S_STRICT)?;
    call(rt, value, &ENCODE, &[encoding, errors])
}

/// `holder.append(item)`, in place for an exact list.
fn append(rt: &mut Rt, holder: Value, item: Value) -> PyResult<()> {
    if let Some(found) = Gc::<List>::exact(holder) {
        return list::append(rt, found, item);
    }
    call(rt, holder, &APPEND, &[item]).map(drop)
}

/// `[]`.
fn new_list(rt: &mut Rt) -> PyResult<Value> {
    list::from_slice(rt, &[])
}

/// A request line the natives parse: `METHOD SP PATH SP HTTP/1.x`, each word printable
/// ASCII, then any run of CR and LF (which `rstrip('\r\n')` removes).
struct RequestLine {
    /// The line without its trailing CR and LF.
    end: usize,
    /// The method's end; the path starts one byte later.
    command: usize,
    /// The path's end; the version starts one byte later.
    path: usize,
    /// `x` of `HTTP/1.x` (0 or 1).
    minor: u8,
}

impl RequestLine {
    /// The parts of `line`, or `None` when the source's parser must decide.
    fn parse(line: &[u8]) -> Option<Self> {
        let end = line
            .iter()
            .rposition(|&byte| byte != b'\r' && byte != b'\n')
            .map_or(0, |last| last + 1);
        let body = &line[..end];
        let command = body.iter().position(|&byte| byte == b' ')?;
        let path = command + 1 + body[command + 1..].iter().position(|&byte| byte == b' ')?;
        let version = &body[path + 1..];
        let minor = match version {
            b"HTTP/1.0" => 0,
            b"HTTP/1.1" => 1,
            _ => return None,
        };
        let word = |range: &[u8]| {
            !range.is_empty() && range.iter().all(|&byte| (0x21..0x7f).contains(&byte))
        };
        (word(&body[..command]) && word(&body[command + 1..path])).then_some(Self {
            end,
            command,
            path,
            minor,
        })
    }
}

/// The natives of `BaseHTTPRequestHandler`, installed in the members' class (ADR 0228).
struct Handler;

#[native(py, open, module = "http.server", name = "BaseHTTPRequestHandler")]
impl Handler {
    /// Parses `self.raw_requestline` and the headers that follow.
    #[native(
        signature = "(self)",
        doc = "Parse a request (internal).\n\nThe request should be stored in self.raw_requestline; the results\nare in self.command, self.path, self.request_version and\nself.headers.\n\nReturn True for success, False for failure; on failure, any relevant\nerror response has already been sent back.\n\n"
    )]
    fn parse_request(this: This, rt: &mut Rt) -> PyResult<Value> {
        let handler = this.value();
        let raw = get(rt, handler, &RAW_REQUESTLINE)?;
        let parsed = ops::exact_bytes(rt, raw).and_then(|line| {
            RequestLine::parse(objects::bytes::as_bytes(&line)).map(|parts| (line, parts))
        });
        let Some((line, parts)) = parsed else {
            return call_original(rt, &ORIGINALS, PARSE_REQUEST, handler, &[]);
        };
        set(rt, handler, &COMMAND, Value::NONE)?;
        let default = get(rt, handler, &DEFAULT_REQUEST_VERSION)?;
        set(rt, handler, &REQUEST_VERSION, default)?;
        set(rt, handler, &CLOSE_CONNECTION, Value::TRUE)?;
        let bytes = objects::bytes::as_bytes(&line);
        let requestline = string::from_latin1(rt, &bytes[..parts.end])?;
        set(rt, handler, &REQUESTLINE, requestline)?;
        let version = text(
            rt,
            if parts.minor == 1 {
                &S_HTTP_11
            } else {
                &S_HTTP_10
            },
        )?;
        set(rt, handler, &REQUEST_VERSION, version)?;
        if parts.minor == 1 {
            let protocol_version = get(rt, handler, &PROTOCOL_VERSION)?;
            if ops::compare_text(rt, protocol_version, RichOp::Ge, &S_HTTP_11)? {
                set(rt, handler, &CLOSE_CONNECTION, Value::FALSE)?;
            }
        }
        let bytes = objects::bytes::as_bytes(&line);
        let command = string::from_latin1(rt, &bytes[..parts.command])?;
        let bytes = objects::bytes::as_bytes(&line);
        let path = string::from_latin1(rt, &bytes[parts.command + 1..parts.path])?;
        set(rt, handler, &COMMAND, command)?;
        set(rt, handler, &PATH, path)?;
        let path = get(rt, handler, &PATH)?;
        if starts_with(rt, path, &S_DOUBLE_SLASH)? {
            let path = get(rt, handler, &PATH)?;
            let slash = text(rt, &S_SLASH)?;
            let rest = call(rt, path, &LSTRIP, &[slash])?;
            let reduced = add(rt, slash, rest)?;
            set(rt, handler, &PATH, reduced)?;
        }

        let parse_headers = client_attr(rt, handler, &PARSE_HEADERS)?;
        let rfile = get(rt, handler, &RFILE)?;
        let class = get(rt, handler, &MESSAGE_CLASS)?;
        static CLASS_KEYWORD: Name = Name::new("_class");
        match ops::call_keywords(rt, parse_headers, &[rfile, class], &[&CLASS_KEYWORD]) {
            Ok(headers) => set(rt, handler, &HEADERS, headers)?,
            Err(_) => {
                let exception = rt.take_exception();
                let handled = ops::with_handled(rt, exception, |rt| {
                    let too_long = client_attr(rt, handler, &LINE_TOO_LONG)?;
                    let message = if ops::isinstance(rt, exception, too_long)? {
                        &S_LINE_TOO_LONG
                    } else {
                        let failed = client_attr(rt, handler, &HTTP_EXCEPTION)?;
                        if !ops::isinstance(rt, exception, failed)? {
                            return Ok(false);
                        }
                        &S_TOO_MANY_HEADERS
                    };
                    let code = status(rt, handler, &REQUEST_HEADER_FIELDS_TOO_LARGE)?;
                    let message = text(rt, message)?;
                    let explain = ops::to_str(rt, exception)?;
                    call(rt, handler, &SEND_ERROR, &[code, message, explain])?;
                    Ok(true)
                })?;
                if handled {
                    return Ok(Value::FALSE);
                }
                return Err(rt.raise_value(exception));
            }
        }

        let headers = get(rt, handler, &HEADERS)?;
        let name = text(rt, &S_CONNECTION_HEADER)?;
        let empty = text(rt, &S_EMPTY)?;
        let conntype = call(rt, headers, &GET, &[name, empty])?;
        if ops::lower_equals(rt, conntype, &S_CLOSE)? {
            set(rt, handler, &CLOSE_CONNECTION, Value::TRUE)?;
        } else if ops::lower_equals(rt, conntype, &S_KEEP_ALIVE)? {
            let protocol_version = get(rt, handler, &PROTOCOL_VERSION)?;
            if ops::compare_text(rt, protocol_version, RichOp::Ge, &S_HTTP_11)? {
                set(rt, handler, &CLOSE_CONNECTION, Value::FALSE)?;
            }
        }
        let headers = get(rt, handler, &HEADERS)?;
        let name = text(rt, &S_EXPECT_HEADER)?;
        let expect = call(rt, headers, &GET, &[name, empty])?;
        if ops::lower_equals(rt, expect, &S_CONTINUE)? {
            let protocol_version = get(rt, handler, &PROTOCOL_VERSION)?;
            if ops::compare_text(rt, protocol_version, RichOp::Ge, &S_HTTP_11)? {
                let request_version = get(rt, handler, &REQUEST_VERSION)?;
                if ops::compare_text(rt, request_version, RichOp::Ge, &S_HTTP_11)? {
                    let accepted = call(rt, handler, &HANDLE_EXPECT_100, &[])?;
                    if !truthy(rt, accepted)? {
                        return Ok(Value::FALSE);
                    }
                }
            }
        }
        Ok(Value::TRUE)
    }

    /// Reads, parses and dispatches one request.
    #[native(
        signature = "(self)",
        doc = "Handle a single HTTP request.\n\nYou normally don't need to override this method; see the class\n__doc__ string for information on how to handle specific HTTP\ncommands such as GET and POST.\n\n"
    )]
    fn handle_one_request(this: This, rt: &mut Rt) -> PyResult<()> {
        let handler = this.value();
        if one_request(rt, handler).is_ok() {
            return Ok(());
        }
        let exception = rt.take_exception();
        ops::with_handled(rt, exception, |rt| {
            let timeout = ops::global(rt, handler, &G_TIMEOUT_ERROR)?;
            if !ops::isinstance(rt, exception, timeout)? {
                return Err(rt.raise_value(exception));
            }
            let format = text(rt, &S_TIMED_OUT)?;
            call(rt, handler, &LOG_ERROR, &[format, exception])?;
            set(rt, handler, &CLOSE_CONNECTION, Value::TRUE)
        })
    }

    /// `handle_one_request` until the connection is to close.
    #[native(signature = "(self)", doc = "Handle multiple requests if necessary.")]
    fn handle(this: This, rt: &mut Rt) -> PyResult<()> {
        let handler = this.value();
        set(rt, handler, &CLOSE_CONNECTION, Value::TRUE)?;
        loop {
            ops::invoke(
                rt,
                handler,
                &HANDLE_ONE_REQUEST,
                Self::PY_HANDLE_ONE_REQUEST,
                &[],
                |rt| Self::handle_one_request(this, rt).map(|()| Value::NONE),
            )?;
            let close = get(rt, handler, &CLOSE_CONNECTION)?;
            if truthy(rt, close)? {
                return Ok(());
            }
        }
    }

    /// Logs the request and buffers the status line, `Server` and `Date`.
    #[native(
        signature = "(self, code, message=None)",
        doc = "Add the response header to the headers buffer and log the\nresponse code.\n\nAlso send two standard headers with the server software\nversion and the current date.\n\n"
    )]
    fn send_response(this: This, rt: &mut Rt, code: Value, message: Option<Value>) -> PyResult<()> {
        let handler = this.value();
        let message = message.unwrap_or(Value::NONE);
        ops::invoke(
            rt,
            handler,
            &LOG_REQUEST,
            Self::PY_LOG_REQUEST,
            &[code],
            |rt| Self::log_request(this, rt, Some(code), None).map(|()| Value::NONE),
        )?;
        ops::invoke(
            rt,
            handler,
            &SEND_RESPONSE_ONLY,
            Self::PY_SEND_RESPONSE_ONLY,
            &[code, message],
            |rt| Self::send_response_only(this, rt, code, Some(message)).map(|()| Value::NONE),
        )?;
        let send = protocol::method(rt, handler, &SEND_HEADER)?;
        let version = ops::invoke(
            rt,
            handler,
            &VERSION_STRING,
            Self::PY_VERSION_STRING,
            &[],
            |rt| Self::version_string(this, rt),
        )?;
        let name = text(rt, &S_SERVER)?;
        send_header(rt, handler, send, name, version)?;
        let send = protocol::method(rt, handler, &SEND_HEADER)?;
        let date = ops::invoke(
            rt,
            handler,
            &DATE_TIME_STRING,
            Self::PY_DATE_TIME_STRING,
            &[],
            |rt| Self::date_time_string(this, rt, None),
        )?;
        let name = text(rt, &S_DATE)?;
        send_header(rt, handler, send, name, date)
    }

    /// Buffers the status line.
    #[native(
        signature = "(self, code, message=None)",
        doc = "Send the response header only."
    )]
    fn send_response_only(
        this: This,
        rt: &mut Rt,
        code: Value,
        message: Option<Value>,
    ) -> PyResult<()> {
        let handler = this.value();
        let request_version = get(rt, handler, &REQUEST_VERSION)?;
        if !ops::compare_text(rt, request_version, RichOp::Ne, &S_HTTP_09)? {
            return Ok(());
        }
        let mut message = message.unwrap_or(Value::NONE);
        if message.is_none() {
            let responses = get(rt, handler, &RESPONSES)?;
            message = if container::contains(rt, responses, code)? {
                let responses = get(rt, handler, &RESPONSES)?;
                let entry = container::getitem(rt, responses, code)?;
                container::getitem(rt, entry, Value::int(0).expect("zero"))?
            } else {
                text(rt, &S_EMPTY)?
            };
        }
        if !ops::has(rt, handler, &HEADERS_BUFFER)? {
            let buffer = new_list(rt)?;
            set(rt, handler, &HEADERS_BUFFER, buffer)?;
        }
        let buffer = get(rt, handler, &HEADERS_BUFFER)?;
        let protocol_version = get(rt, handler, &PROTOCOL_VERSION)?;
        let line = ops::percent(rt, &S_STATUS_LINE, &[protocol_version, code, message])?;
        let line = encode_latin1(rt, line)?;
        append(rt, buffer, line)
    }

    /// Buffers one header line.
    #[native(
        signature = "(self, keyword, value, *, _is_extra=False)",
        doc = "Send a MIME header to the headers buffer."
    )]
    fn send_header(
        this: This,
        rt: &mut Rt,
        keyword: Value,
        value: Value,
        is_extra: Option<Value>,
    ) -> PyResult<()> {
        let handler = this.value();
        let request_version = get(rt, handler, &REQUEST_VERSION)?;
        if ops::compare_text(rt, request_version, RichOp::Ne, &S_HTTP_09)? {
            if !ops::has(rt, handler, &HEADERS_BUFFER)? {
                let buffer = new_list(rt)?;
                set(rt, handler, &HEADERS_BUFFER, buffer)?;
            }
            let buffer = get(rt, handler, &HEADERS_BUFFER)?;
            let line = ops::percent(rt, &S_HEADER_LINE, &[keyword, value])?;
            let line = encode_latin1(rt, line)?;
            append(rt, buffer, line)?;
            if !ops::has(rt, handler, &DEFAULT_RESPONSE_HEADERS)? {
                let defaults = new_list(rt)?;
                set(rt, handler, &DEFAULT_RESPONSE_HEADERS, defaults)?;
            }
            let extra = match is_extra {
                Some(flag) => truthy(rt, flag)?,
                None => false,
            };
            if !extra {
                let defaults = get(rt, handler, &DEFAULT_RESPONSE_HEADERS)?;
                let pair = tuple::from_slice(rt, &[keyword, value])?;
                append(rt, defaults, pair)?;
            }
        }
        if ops::lower_equals(rt, keyword, &S_CONNECTION)? {
            if ops::lower_equals(rt, value, &S_CLOSE)? {
                set(rt, handler, &CLOSE_CONNECTION, Value::TRUE)?;
            } else if ops::lower_equals(rt, value, &S_KEEP_ALIVE)? {
                set(rt, handler, &CLOSE_CONNECTION, Value::FALSE)?;
            }
        }
        Ok(())
    }

    /// Ends the headers and flushes them.
    #[native(
        signature = "(self)",
        doc = "Send the blank line ending the MIME headers."
    )]
    fn end_headers(this: This, rt: &mut Rt) -> PyResult<()> {
        let handler = this.value();
        let request_version = get(rt, handler, &REQUEST_VERSION)?;
        if ops::compare_text(rt, request_version, RichOp::Ne, &S_HTTP_09)? {
            let buffer = get(rt, handler, &HEADERS_BUFFER)?;
            let blank = objects::bytes::from_bytes(rt, b"\r\n")?;
            append(rt, buffer, blank)?;
            ops::invoke(
                rt,
                handler,
                &FLUSH_HEADERS,
                Self::PY_FLUSH_HEADERS,
                &[],
                |rt| Self::flush_headers(this, rt).map(|()| Value::NONE),
            )?;
        }
        Ok(())
    }

    /// Writes the buffered headers to `wfile`.
    #[native(signature = "(self)", doc = "")]
    fn flush_headers(this: This, rt: &mut Rt) -> PyResult<()> {
        let handler = this.value();
        if ops::has(rt, handler, &HEADERS_BUFFER)? {
            let wfile = get(rt, handler, &WFILE)?;
            let write = protocol::method(rt, wfile, &WRITE)?;
            let buffer = get(rt, handler, &HEADERS_BUFFER)?;
            let joined = join_bytes(rt, buffer)?;
            write.call(rt, &[joined], Value::NONE)?;
            let fresh = new_list(rt)?;
            set(rt, handler, &HEADERS_BUFFER, fresh)?;
        }
        if ops::has(rt, handler, &DEFAULT_RESPONSE_HEADERS)? {
            let fresh = new_list(rt)?;
            set(rt, handler, &DEFAULT_RESPONSE_HEADERS, fresh)?;
        }
        Ok(())
    }

    /// The request line of a log entry, its status colored by class.
    #[native(signature = "(self, code, size, t)", doc = "")]
    fn _colorize_request(
        this: This,
        rt: &mut Rt,
        code: Value,
        size: Value,
        t: Value,
    ) -> PyResult<Value> {
        let handler = this.value();
        let int = ops::global(rt, handler, &G_INT)?;
        let code_color = match objects::call::call(rt, int, &[code], Value::NONE) {
            Ok(number) => {
                let class = [
                    (500, &STATUS_SERVER_ERROR),
                    (400, &STATUS_CLIENT_ERROR),
                    (300, &STATUS_REDIRECT),
                    (200, &STATUS_OK),
                ]
                .into_iter()
                .find_map(|(floor, name)| {
                    let floor = Value::int(floor).expect("a small int");
                    match objects::compare::compare_bool(rt, number, floor, RichOp::Ge) {
                        Ok(true) => Some(Ok(name)),
                        Ok(false) => None,
                        Err(raised) => Some(Err(raised)),
                    }
                })
                .transpose()?
                .unwrap_or(&STATUS_INFORMATIONAL);
                get(rt, t, class)?
            }
            Err(_) if rt.catch(objects::Exc::TypeError) || rt.catch(objects::Exc::ValueError) => {
                text(rt, &S_EMPTY)?
            }
            Err(raised) => return Err(raised),
        };
        let requestline = get(rt, handler, &REQUESTLINE)?;
        let table = get(rt, handler, &CONTROL_CHAR_TABLE)?;
        let mut request_line = call(rt, requestline, &TRANSLATE, &[table])?;
        let two = Value::int(2).expect("two");
        let parts = call(rt, request_line, &SPLIT, &[Value::NONE, two])?;
        if container::len(rt, parts)? == 3 {
            let [method, path, version] = ops::unpack::<3>(rt, parts)?;
            let space = text(rt, &S_SPACE)?;
            let path_style = get(rt, t, &PATH_STYLE)?;
            let reset = get(rt, t, &RESET)?;
            request_line = ops::fstring(
                rt,
                &[method, space, path_style, path, reset, space, version],
            )?;
        }
        let quote = text(rt, &S_QUOTE)?;
        let space = text(rt, &S_SPACE)?;
        let size_style = get(rt, t, &SIZE)?;
        let reset = get(rt, t, &RESET)?;
        ops::fstring(
            rt,
            &[
                quote,
                request_line,
                quote,
                space,
                code_color,
                code,
                space,
                size_style,
                size,
                reset,
            ],
        )
    }

    /// Logs an accepted request through `log_message`.
    #[native(
        signature = "(self, code='-', size='-')",
        doc = "Log an accepted request.\n\nThis is called by send_response().\n\n"
    )]
    fn log_request(
        this: This,
        rt: &mut Rt,
        code: Option<Value>,
        size: Option<Value>,
    ) -> PyResult<()> {
        let handler = this.value();
        let mut code = match code {
            Some(code) => code,
            None => text(rt, &S_DASH)?,
        };
        let size = match size {
            Some(size) => size,
            None => text(rt, &S_DASH)?,
        };
        let status_class = ops::global(rt, handler, &G_HTTP_STATUS)?;
        if ops::isinstance(rt, code, status_class)? {
            code = get(rt, code, &VALUE)?;
        }
        let info = tuple::from_slice(rt, &[code, size])?;
        set(rt, handler, &LOG_REQUEST_INFO, info)?;
        let log = protocol::method(rt, handler, &LOG_MESSAGE)?;
        let format = text(rt, &S_REQUEST_LOG)?;
        let requestline = get(rt, handler, &REQUESTLINE)?;
        let code = ops::to_str(rt, code)?;
        let size = ops::to_str(rt, size)?;
        if log.is(Self::PY_LOG_MESSAGE) {
            return Self::log_message(this, rt, format, &[requestline, code, size]);
        }
        log.call(rt, &[format, requestline, code, size], Value::NONE)
            .map(drop)
    }

    /// Writes one log line to `sys.stderr`.
    #[native(
        signature = "(self, format, *args)",
        doc = "Log an arbitrary message.\n\nThis is used by all other logging functions.  Override\nit if you have specific logging wishes.\n\nThe first argument, FORMAT, is a format string for the\nmessage to be logged.  If the format string contains\nany % escapes requiring parameters, they should be\nspecified as subsequent arguments (it's just like\nprintf!).\n\nThe client ip and current date/time are prefixed to\nevery message.\n\nUnicode control characters are replaced with escaped hex\nbefore writing the output to stderr.\n\n"
    )]
    fn log_message(this: This, rt: &mut Rt, format: Value, args: &[Value]) -> PyResult<()> {
        let handler = this.value();
        let args = tuple::from_slice(rt, args)?;
        let formatted = objects::number::binary_op(rt, objects::number::BinOp::Mod, format, args)?;
        let table = get(rt, handler, &CONTROL_CHAR_TABLE)?;
        let mut message = call(rt, formatted, &TRANSLATE, &[table])?;
        let colorize = ops::global(rt, handler, &G_COLORIZE)?;
        let get_theme = get(rt, colorize, &GET_THEME)?;
        let sys = ops::global(rt, handler, &G_SYS)?;
        let stderr = get(rt, sys, &STDERR)?;
        let theme = ops::call_keywords(rt, get_theme, &[stderr], &[&TTY_FILE])?;
        let t = get(rt, theme, &HTTP_SERVER)?;

        let info = ops::get_or(rt, handler, &LOG_REQUEST_INFO, Value::NONE)?;
        if !info.is_none() {
            set(rt, handler, &LOG_REQUEST_INFO, Value::NONE)?;
            let colorize_request = protocol::method(rt, handler, &COLORIZE_REQUEST)?;
            let mut arguments = Vec::new();
            let items = container::iter(rt, info)?;
            while let Some(item) = container::next(rt, items)? {
                arguments.push(item);
            }
            arguments.push(t);
            message = match arguments[..] {
                [code, size, t] if colorize_request.is(Self::PY__COLORIZE_REQUEST) => {
                    Self::_colorize_request(this, rt, code, size, t)?
                }
                _ => colorize_request.call(rt, &arguments, Value::NONE)?,
            };
        } else {
            let is_error = ops::get_or(rt, handler, &LOG_IS_ERROR, Value::FALSE)?;
            if truthy(rt, is_error)? {
                set(rt, handler, &LOG_IS_ERROR, Value::FALSE)?;
                let error = get(rt, t, &ERROR)?;
                let reset = get(rt, t, &RESET)?;
                message = ops::fstring(rt, &[error, message, reset])?;
            }
        }

        let sys = ops::global(rt, handler, &G_SYS)?;
        let stderr = get(rt, sys, &STDERR)?;
        let write = protocol::method(rt, stderr, &WRITE)?;
        let timestamp = get(rt, t, &TIMESTAMP)?;
        let address = ops::invoke(
            rt,
            handler,
            &ADDRESS_STRING,
            Self::PY_ADDRESS_STRING,
            &[],
            |rt| Self::address_string(this, rt),
        )?;
        let separator = text(rt, &S_LOG_SEPARATOR)?;
        let date = ops::invoke(
            rt,
            handler,
            &LOG_DATE_TIME_STRING,
            Self::PY_LOG_DATE_TIME_STRING,
            &[],
            |rt| Self::log_date_time_string(this, rt),
        )?;
        let close = text(rt, &S_LOG_CLOSE)?;
        let reset = get(rt, t, &RESET)?;
        let space = text(rt, &S_SPACE)?;
        let newline = text(rt, &S_NEWLINE)?;
        let line = ops::fstring(
            rt,
            &[
                timestamp, address, separator, date, close, reset, space, message, newline,
            ],
        )?;
        write.call(rt, &[line], Value::NONE).map(drop)
    }

    /// `server_version + ' ' + sys_version`.
    #[native(
        signature = "(self)",
        doc = "Return the server software version string."
    )]
    fn version_string(this: This, rt: &mut Rt) -> PyResult<Value> {
        let handler = this.value();
        let server = get(rt, handler, &SERVER_VERSION)?;
        let space = text(rt, &S_SPACE)?;
        let head = add(rt, server, space)?;
        let system = get(rt, handler, &SYS_VERSION)?;
        add(rt, head, system)
    }

    /// `email.utils.formatdate(timestamp, usegmt=True)`, now by default.
    #[native(
        signature = "(self, timestamp=None)",
        doc = "Return the current date and time formatted for a message header."
    )]
    fn date_time_string(this: This, rt: &mut Rt, timestamp: Option<Value>) -> PyResult<Value> {
        const MAX_GMT_SECONDS: u64 = 253_402_300_799; // 9999-12-31 23:59:59 UTC
        let handler = this.value();
        let orig = date_originals(rt);
        let mut timestamp = timestamp.unwrap_or(Value::NONE);
        if timestamp.is_none() {
            let time_mod = ops::global(rt, handler, &G_TIME)?;
            if let Some(kept) = orig
                && time_mod == tuple::item(kept, 0)
                && get(rt, time_mod, &TIME)? == tuple::item(kept, 1)
            {
                let email = ops::global(rt, handler, &G_EMAIL)?;
                let utils = get(rt, email, &UTILS)?;
                let formatdate = get(rt, utils, &FORMATDATE)?;
                if formatdate == tuple::item(kept, 2)
                    && let Ok(dur) = SystemTime::now().duration_since(UNIX_EPOCH)
                    && dur.as_secs() <= MAX_GMT_SECONDS
                {
                    return format_http_date(rt, dur.as_secs());
                }
                let now = call(rt, time_mod, &TIME, &[])?;
                return ops::call_keywords(rt, formatdate, &[now, Value::TRUE], &[&USEGMT]);
            }
            timestamp = call(rt, time_mod, &TIME, &[])?;
        }
        let email = ops::global(rt, handler, &G_EMAIL)?;
        let utils = get(rt, email, &UTILS)?;
        let formatdate = get(rt, utils, &FORMATDATE)?;
        if let Some(kept) = orig
            && formatdate == tuple::item(kept, 2)
        {
            let secs = if timestamp.is_int() && !timestamp.is_bool() {
                u64::try_from(timestamp.as_int()).ok()
            } else if timestamp.is_float() {
                let f = timestamp.as_f64();
                if f.is_finite() && f >= 0.0 && f <= MAX_GMT_SECONDS as f64 {
                    Some(f as u64)
                } else {
                    None
                }
            } else {
                None
            };
            if let Some(secs) = secs.filter(|&s| s <= MAX_GMT_SECONDS) {
                return format_http_date(rt, secs);
            }
        }
        ops::call_keywords(rt, formatdate, &[timestamp, Value::TRUE], &[&USEGMT])
    }

    /// The local time as a log line shows it.
    #[native(
        signature = "(self)",
        doc = "Return the current time formatted for logging."
    )]
    fn log_date_time_string(this: This, rt: &mut Rt) -> PyResult<Value> {
        let handler = this.value();
        let time = ops::global(rt, handler, &G_TIME)?;
        let now = call(rt, time, &TIME, &[])?;
        let time = ops::global(rt, handler, &G_TIME)?;
        let local = call(rt, time, &LOCALTIME, &[now])?;
        let [year, month, day, hh, mm, ss, _, _, _] = ops::unpack::<9>(rt, local)?;
        let names = get(rt, handler, &MONTHNAME)?;
        let month = container::getitem(rt, names, month)?;
        ops::percent(rt, &S_LOG_DATE, &[day, month, year, hh, mm, ss])
    }

    /// `self.client_address[0]`.
    #[native(signature = "(self)", doc = "Return the client address.")]
    fn address_string(this: This, rt: &mut Rt) -> PyResult<Value> {
        let address = get(rt, this.value(), &CLIENT_ADDRESS)?;
        container::getitem(rt, address, Value::int(0).expect("zero"))
    }
}

/// The `(time, time.time, email.utils.formatdate)` tuple saved during module exec.
fn date_originals(rt: &mut Rt) -> Option<Gc<tuple::Tuple>> {
    // SAFETY: natives run in the VmThread whose runtime they receive.
    let kept = unsafe { VmThread::from_rt(rt) }.state(&DATE_ORIGINALS);
    Gc::<tuple::Tuple>::exact(kept)
}

/// Formats `seconds` since the Unix epoch as RFC 2822 GMT (`"Thu, 01 Jan 1970 00:00:00 GMT"`),
/// caching the most recent second per interpreter.
fn format_http_date(rt: &mut Rt, seconds: u64) -> PyResult<Value> {
    let key = Value::int(seconds as i64);
    if let Some(key) = key {
        // SAFETY: natives run in the VmThread whose runtime they receive.
        let vm = unsafe { VmThread::from_rt(rt) };
        if vm.state(&DATE_SECOND) == key {
            let cached = vm.state(&DATE_VALUE);
            if !cached.is_unbound() {
                return Ok(cached);
            }
        }
    }
    const DAYS: [&[u8; 3]; 7] = [b"Thu", b"Fri", b"Sat", b"Sun", b"Mon", b"Tue", b"Wed"];
    const MONTHS: [&[u8; 3]; 12] = [
        b"Jan", b"Feb", b"Mar", b"Apr", b"May", b"Jun",
        b"Jul", b"Aug", b"Sep", b"Oct", b"Nov", b"Dec",
    ];
    let days = seconds / 86_400;
    let rest = (seconds % 86_400) as u32;
    // Howard Hinnant's civil_from_days.
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = (if mp < 10 { mp + 3 } else { mp - 9 }) as usize;
    let year = (yoe as i64 + era * 400 + i64::from(month <= 2)) as u32;
    let hh = rest / 3600;
    let mm = (rest % 3600) / 60;
    let ss = rest % 60;
    let wd = DAYS[(days % 7) as usize];
    let mon = MONTHS[month - 1];
    let d = |n: u32| b'0' + (n % 10) as u8;
    let buf: [u8; 29] = [
        wd[0], wd[1], wd[2], b',', b' ',
        d(day / 10), d(day), b' ',
        mon[0], mon[1], mon[2], b' ',
        d(year / 1000), d(year / 100), d(year / 10), d(year), b' ',
        d(hh / 10), d(hh), b':',
        d(mm / 10), d(mm), b':',
        d(ss / 10), d(ss), b' ',
        b'G', b'M', b'T',
    ];
    // SAFETY: every byte of `buf` is printable ASCII.
    let formatted = unsafe { string::from_ascii_unchecked(rt, &buf)? };
    if let Some(key) = key {
        // SAFETY: natives run in the VmThread whose runtime they receive.
        let vm = unsafe { VmThread::from_rt(rt) };
        vm.set_state(&DATE_SECOND, key);
        vm.set_state(&DATE_VALUE, formatted);
    }
    Ok(formatted)
}

/// Calls the `send_header` a lookup found: the native's body when it is the port's own.
fn send_header(
    rt: &mut Rt,
    handler: Value,
    send: protocol::Found,
    name: Value,
    value: Value,
) -> PyResult<()> {
    if send.is(Handler::PY_SEND_HEADER) {
        return Handler::send_header(This::new(handler), rt, name, value, None);
    }
    send.call(rt, &[name, value], Value::NONE).map(drop)
}

/// `handle_one_request`'s `try` body.
fn one_request(rt: &mut Rt, handler: Value) -> PyResult<()> {
    let rfile = get(rt, handler, &RFILE)?;
    let limit = Value::int(65537).expect("a small int");
    let raw = call(rt, rfile, &READLINE, &[limit])?;
    set(rt, handler, &RAW_REQUESTLINE, raw)?;
    let raw = get(rt, handler, &RAW_REQUESTLINE)?;
    if container::len(rt, raw)? > 65536 {
        let empty = text(rt, &S_EMPTY)?;
        set(rt, handler, &REQUESTLINE, empty)?;
        set(rt, handler, &REQUEST_VERSION, empty)?;
        set(rt, handler, &COMMAND, empty)?;
        let code = status(rt, handler, &REQUEST_URI_TOO_LONG)?;
        return call(rt, handler, &SEND_ERROR, &[code]).map(drop);
    }
    let raw = get(rt, handler, &RAW_REQUESTLINE)?;
    if !truthy(rt, raw)? {
        return set(rt, handler, &CLOSE_CONNECTION, Value::TRUE);
    }
    let parsed = ops::invoke(
        rt,
        handler,
        &PARSE_REQUEST_NAME,
        Handler::PY_PARSE_REQUEST,
        &[],
        |rt| Handler::parse_request(This::new(handler), rt),
    )?;
    if !truthy(rt, parsed)? {
        return Ok(());
    }
    let prefix = text(rt, &S_DO)?;
    let command = get(rt, handler, &COMMAND)?;
    let mname = add(rt, prefix, command)?;
    if objects::attribute::getattr_opt(rt, handler, mname)?.is_none() {
        let code = status(rt, handler, &NOT_IMPLEMENTED)?;
        let command = get(rt, handler, &COMMAND)?;
        let explain = ops::percent(rt, &S_UNSUPPORTED, &[command])?;
        return call(rt, handler, &SEND_ERROR, &[code, explain]).map(drop);
    }
    let method = objects::attribute::getattr(rt, handler, mname)?;
    objects::call::call(rt, method, &[], Value::NONE)?;
    let wfile = get(rt, handler, &WFILE)?;
    call(rt, wfile, &FLUSH, &[]).map(drop)
}

/// `b"".join(buffer)`: the parts copied once for an exact list of exact `bytes`, else
/// `bytes.join`.
fn join_bytes(rt: &mut Rt, buffer: Value) -> PyResult<Value> {
    if let Some(parts) = Gc::<List>::exact(buffer) {
        let items: Vec<Value> = (0..list::len(parts))
            .filter_map(|index| list::item_at(parts, index))
            .collect();
        let exact: Option<Vec<Gc<objects::bytes::Bytes>>> = items
            .iter()
            .map(|&item| ops::exact_bytes(rt, item))
            .collect();
        if let Some(exact) = exact {
            let spans: Vec<&[u8]> = exact.iter().map(objects::bytes::as_bytes).collect();
            return objects::bytes::from_parts(rt, &spans);
        }
    }
    let empty = objects::bytes::from_bytes(rt, b"")?;
    call(rt, empty, &JOIN, &[buffer])
}
