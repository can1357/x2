//! The `http.client`, `http.server`, `socketserver` and `urllib.request` ports against their
//! sources.
//!
//! One program records the four modules' surfaces (names in namespace order, each value's
//! kind or value, the classes' namespaces, docstrings and qualified names), then behavior
//! through fake sockets and files: `parse_headers` on plain, folded, oversized, too many and
//! MIME header blocks from a `BufferedReader` and a `BytesIO`, with patched limits; status
//! lines (good, HTTP/0.9, interim 100s, malformed, out of range, empty) through `begin`;
//! requests built by `HTTPConnection.request`/`putrequest`/`putheader` with str, bytes, int
//! and invalid values, a non-default port, an IPv6 host and a chunked body; the handler's
//! `parse_request` on ordinary and unusual request lines, its response headers, its log
//! line (with a patched clock and a colorless theme) and `handle_one_request` dispatch;
//! one real request through `socketserver` and `urllib.request` on the loopback. It runs once
//! with the ports and once with `-X native_stdlib=off`; the records must be equal.
//!
//! Budget: two Match interpreters, normal GC; one loopback server thread per run.

#[path = "support/port_report.rs"]
mod port_report;
mod support;

const REPORT: &str = r#"
import builtins, io, sys, types
import http.client, http.server, socketserver, urllib.request

out = []
def note(*parts):
    out.append(' | '.join(str(p) for p in parts))

def attempt(label, function):
    try:
        note(label, 'ok', repr(function()))
    except BaseException as error:
        note(label, 'raised', type(error).__name__, str(error), type(error.__context__).__name__)

def describe(value):
    if isinstance(value, (int, str, bytes, float, type(None), bool)):
        return type(value).__name__ + ' ' + repr(value)
    if isinstance(value, type):
        return 'class %s %s' % (value.__module__, value.__qualname__)
    if isinstance(value, types.ModuleType):
        return 'module ' + value.__name__
    if callable(value):
        return 'callable %s %r' % (getattr(value, '__qualname__', None), getattr(value, '__doc__', None))
    return type(value).__name__

def surface(module):
    note('doc', module.__name__, repr(module.__doc__), module.__all__)
    for name in list(vars(module)):
        if name.startswith('__') and name not in ('__all__', '__version__'):
            continue
        # The port's one addition (docs/contracts/builtins.md): the lock urlopen builds the
        # shared default opener under.
        if (module.__name__, name) == ('urllib.request', '_opener_lock'):
            continue
        value = getattr(module, name)
        note('name', module.__name__, name, describe(value))
        if isinstance(value, type) and value.__module__ == module.__name__:
            note('class', name, [base.__qualname__ for base in value.__mro__], repr(value.__doc__),
                 getattr(value, '__firstlineno__', None), getattr(value, '__static_attributes__', None))
            for key, member in vars(value).items():
                note('member', name, key, describe(member))

for module in (http.client, http.server, socketserver, urllib.request):
    surface(module)

# parse_headers
blocks = [
    b'Host: a\r\nContent-Length: 2\r\nX:  y z \r\n\r\nbody',
    b'Host: a\nX: y\n\n',
    b'Folded: a\r\n b\r\nNext: c\r\n\r\n',
    b'Content-Type: multipart/mixed; boundary=x\r\n\r\n',
    b'Bad Name: a\r\n\r\n',
    b':empty\r\n\r\n',
    b'NoColon\r\n\r\n',
    b'Latin: caf\xe9\r\n\r\n',
    b'X: ' + b'y' * 70000 + b'\r\n\r\n',
    b''.join(b'H%d: v\r\n' % i for i in range(101)) + b'\r\n',
    b'Unterminated: a',
]
for block in blocks:
    for reader in (io.BufferedReader(io.BytesIO(block)), io.BytesIO(block)):
        def parse():
            message = http.client.parse_headers(reader)
            return (type(message).__name__, message.items(), message.get_payload(), message.defects,
                    reader.read())
        attempt('parse_headers %r' % block[:20], parse)
attempt('parse_headers limit', lambda: http.client.parse_headers(io.BytesIO(b'A: 1\r\nB: 2\r\n\r\n'), _max_headers=1))
class Message(http.client.HTTPMessage):
    pass
attempt('parse_headers class', lambda: type(http.client.parse_headers(io.BytesIO(b'A: 1\r\n\r\n'), Message)).__name__)
saved = http.client._MAXLINE
http.client._MAXLINE = 10
attempt('parse_headers patched _MAXLINE', lambda: http.client.parse_headers(io.BytesIO(b'Abc: 12345678\r\n\r\n')))
http.client._MAXLINE = saved
attempt('parse_headers args', lambda: http.client.parse_headers())

# responses
class FakeSocket:
    def __init__(self, data=b''):
        self.data = data
        self.sent = []
    def makefile(self, mode, buffering=None):
        return io.BufferedReader(io.BytesIO(self.data))
    def sendall(self, data):
        self.sent.append(bytes(data))
    def close(self):
        pass
    def setsockopt(self, *args):
        pass

responses = [
    b'HTTP/1.0 200 OK\r\nContent-Length: 5\r\n\r\nhello',
    b'HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n0\r\n\r\n',
    b'HTTP/1.1 100 Continue\r\nX: 1\r\n\r\nHTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n',
    b'HTTP/1.1 304 Not Modified\r\n\r\n',
    b'HTTP/0.9 200 OK\r\n\r\nabc',
    b'HTTP/1.1  404   Not  Found  \r\nContent-Length: -3\r\n\r\n',
    b'HTTP/1.1 200\r\nContent-Length: x\r\n\r\nzz',
    b'HTTP/2.0 200 OK\r\n\r\n',
    b'ICY 200 OK\r\n\r\n',
    b'HTTP/1.1 99 Low\r\n\r\n',
    b'HTTP/1.1 1000 High\r\n\r\n',
    b'HTTP/1.1 2x0 Bad\r\n\r\n',
    b'HTTP/1.1 \xb2\xb2\xb2 Odd\r\n\r\n',
    b'HTTP/1.1 0200 Lead\r\n\r\n',
    b'HTTP/1.1\r\n\r\n',
    b'',
    b'HTTP/1.1 200 ' + b'x' * 70000 + b'\r\n\r\n',
]
for data in responses:
    def run(method='GET'):
        response = http.client.HTTPResponse(FakeSocket(data), method=method)
        response.begin()
        return (response.version, response.status, response.reason, response.chunked, response.length,
                response.will_close, response.code, response.msg.items(), response.read())
    attempt('response %r' % data[:24], run)
attempt('response HEAD', lambda: (lambda r: (r.begin(), r.length))(http.client.HTTPResponse(FakeSocket(responses[0]), method='HEAD')))

# requests
class Connection(http.client.HTTPConnection):
    def connect(self):
        self.sock = FakeSocket()
for host, body, headers in [
    ('example.com', b'{"value": 1}', {'Content-Type': 'application/json', 'X-Int': 7}),
    ('example.com:8080', 'text body', {}),
    ('[::1]:81', None, {'Host': 'given'}),
    ('h', iter([b'ab', b'', b'cd']), {'Transfer-Encoding': 'chunked'}),
    ('h', b'', {}),
]:
    def send():
        connection = Connection(host)
        connection.request('POST', '/path?q=1', body, headers)
        return connection.sock.sent
    attempt('request %s %s' % (host, body if isinstance(body, (bytes, str, type(None))) else type(body).__name__), send)
def bad(header, *values):
    connection = Connection('h')
    connection.putrequest('GET', '/')
    connection.putheader(header, *values)
    return connection._buffer
attempt('putheader multi', lambda: bad('X', 'a', b'b', 3))
attempt('putheader bad name', lambda: bad('Bad:Name', 'v'))
attempt('putheader bad value', lambda: bad('X', 'a\r\nInjected: 1'))
attempt('putheader folded', lambda: bad('X', 'a\r\n b'))
attempt('putheader non-latin', lambda: bad('X', '\u20ac'))
attempt('putheader non-ascii name', lambda: bad('\xe9', 'v'))
attempt('putheader state', lambda: Connection('h').putheader('X', 'v'))
attempt('putrequest absolute', lambda: (lambda c: (c.putrequest('GET', 'http://other:9/x'), c._buffer))(Connection('h')))
attempt('putrequest skip', lambda: (lambda c: (c.putrequest('GET', '', skip_host=True, skip_accept_encoding=1), c._buffer))(Connection('h')))
attempt('putrequest twice', lambda: (lambda c: (c.putrequest('GET', '/'), c.putrequest('GET', '/')))(Connection('h')))
attempt('putrequest control', lambda: Connection('h').putrequest('GET', '/a b'))
attempt('endheaders twice', lambda: (lambda c: (c.putrequest('GET', '/'), c.endheaders(), c.endheaders()))(Connection('h')))

# the request handler
class Clock:
    @staticmethod
    def time():
        return 1700000000.0
    @staticmethod
    def localtime(now):
        return (2023, 11, 14, 22, 13, 20, 1, 318, 0)
real_time = http.server.time
http.server.time = Clock
stderr = io.StringIO()
real_stderr = sys.stderr
class Handler(http.server.BaseHTTPRequestHandler):
    def __init__(self, raw, protocol='HTTP/1.0'):
        self.rfile = io.BufferedReader(io.BytesIO(raw))
        self.wfile = io.BytesIO()
        self.client_address = ('127.0.0.1', 5555)
        self.protocol_version = protocol
    def do_GET(self):
        self.send_response(200)
        self.send_header('Connection', 'keep-alive')
        self.send_header('X', 7, _is_extra=True)
        self.end_headers()
        self.wfile.write(b'ok')
for raw, protocol in [
    (b'GET /x HTTP/1.1\r\nHost: a\r\n\r\n', 'HTTP/1.1'),
    (b'GET //evil/x HTTP/1.0\r\nConnection: keep-alive\r\n\r\n', 'HTTP/1.1'),
    (b'GET / HTTP/1.1\r\nExpect: 100-continue\r\n\r\n', 'HTTP/1.1'),
    (b'GET /\r\n', 'HTTP/1.0'),
    (b'GET  /x   HTTP/1.1\r\n\r\n', 'HTTP/1.0'),
    (b'GET /x HTTP/2.0\r\n\r\n', 'HTTP/1.0'),
    (b'GET /x HTTP/1.x\r\n\r\n', 'HTTP/1.0'),
    (b'GET /x HTTP/01.1\r\n\r\n', 'HTTP/1.0'),
    (b'POST /x HTTP/1.0\r\n\r\n', 'HTTP/1.0'),
    (b'GET /x y z HTTP/1.0\r\n\r\n', 'HTTP/1.0'),
    (b'GET /\x85x HTTP/1.0\r\n\r\n', 'HTTP/1.0'),
    (b'GET /x HTTP/1.0\r\nBad Header\r\n\r\n', 'HTTP/1.0'),
    (b'GET /x HTTP/1.0\r\n' + b''.join(b'H%d: v\r\n' % i for i in range(101)) + b'\r\n', 'HTTP/1.0'),
    (b'', 'HTTP/1.0'),
    (b'G' * 70000 + b'\r\n', 'HTTP/1.0'),
]:
    sys.stderr = stderr
    try:
        handler = Handler(raw, protocol)
        handler.handle()
    finally:
        sys.stderr = real_stderr
    note('handle %r' % raw[:24], getattr(handler, 'command', None), getattr(handler, 'path', None),
         getattr(handler, 'request_version', None), getattr(handler, 'close_connection', None),
         getattr(handler, 'requestline', None), handler.wfile.getvalue()[:300])
note('log', stderr.getvalue())
handler = Handler(b'')
handler.requestline = 'GET / HTTP/1.0'
handler.request_version = 'HTTP/1.0'
handler.command = 'GET'
sys.stderr = stderr = io.StringIO()
try:
    handler.log_request(http.HTTPStatus.NOT_FOUND)
    handler.log_request()
    handler.log_error('bad %s', 'thing\x07')
    handler.log_message('%d items', 3)
finally:
    sys.stderr = real_stderr
note('log calls', stderr.getvalue())
note('strings', handler.version_string() == handler.server_version + ' ' + handler.sys_version,
     handler.date_time_string(), handler.date_time_string(0), handler.log_date_time_string(), handler.address_string())
attempt('send_header args', lambda: handler.send_header('X'))
attempt('log_request args', lambda: handler.log_request(1, 2, 3))
http.server.time = real_time

# socketserver and urllib.request on the loopback
import threading, json
class Echo(http.server.BaseHTTPRequestHandler):
    def do_POST(self):
        body = self.rfile.read(int(self.headers['Content-Length']))
        self.send_response(200)
        self.end_headers()
        self.wfile.write(str(json.loads(body)['value'] * 2).encode())
    def log_message(self, *args):
        pass
server = http.server.HTTPServer(('127.0.0.1', 0), Echo)
thread = threading.Thread(target=server.serve_forever, daemon=True)
thread.start()
url = 'http://127.0.0.1:%d/' % server.server_address[1]
for value in (1, 21):
    with urllib.request.urlopen(url, json.dumps({'value': value}).encode()) as response:
        note('urlopen', response.status, response.reason, response.read(), sorted(response.headers.keys()))
server.shutdown()
server.server_close()
note('_have_ssl', urllib.request._have_ssl, hasattr(http.client, 'HTTPSConnection'), 'HTTPSHandler' in urllib.request.__all__)

builtins.PORT_REPORT = out
"#;

#[test]
fn http_ports_match_their_sources() {
    port_report::assert_ports_match_sources(REPORT);
}

/// Runs `program` with the ports in an interpreter whose heap verifies around every collection
/// and fills what it frees with poison, so a value read after a collection freed it fails.
fn run_poisoning(program: &str) {
    let mut config = support::config(vm::Driver::Match, false, false);
    config.gc_verify = true;
    let mut interp = support::start(config);
    let vm = interp.main_context_mut();
    builtins::install(vm).unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    let unit = support::compile(vm, program, "<http gc>");
    let code = vm
        .load_code(&unit)
        .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    let globals = objects::dict::new(&mut vm.rt).expect("globals");
    let builtins = vm.builtins();
    let function = vm::function::new(vm, code, globals, builtins).expect("function");
    vm::call::run_with_locals(vm, function, globals)
        .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
}

/// `parse_headers` keeps the lines it read rooted while it reads the next: `readline`
/// collecting may not free the lines before it.
#[test]
fn parse_headers_keeps_the_lines_it_read() {
    run_poisoning(
        r"
import gc, http.client
class Lines:
    def __init__(self, lines):
        self.lines = list(lines)
    def readline(self, size=-1):
        gc.collect()
        return bytes(bytearray(self.lines.pop(0)))
lines = [b'Name%d: value%d\r\n' % (i, i) for i in range(6)] + [b'\r\n']
message = http.client.parse_headers(Lines(lines))
assert message.items() == [('Name%d' % i, 'value%d' % i) for i in range(6)], message.items()
",
    );
}

/// `putheader` keeps the values it encoded rooted while it encodes the next and joins them:
/// an `encode` collecting may not free the values before it.
#[test]
fn putheader_keeps_the_values_it_encoded() {
    run_poisoning(
        r"
import gc, http.client
class Encoded(str):
    def encode(self, encoding='utf-8', errors='strict'):
        gc.collect()
        return bytes(bytearray(str.encode(self, encoding, errors)))
connection = http.client.HTTPConnection('example.invalid')
connection.putrequest('GET', '/')
values = [Encoded('v%d-%s' % (i, 'x' * i)) for i in range(5)]
connection.putheader('X-Many', *values)
expected = b'X-Many: ' + b'\r\n\t'.join(str.encode(value) for value in values)
assert connection._buffer[-1] == expected, connection._buffer[-1]
",
    );
}
