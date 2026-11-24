# Derived from CPython 3.15.2's http.server (PSF-2.0).
from functools import wraps as _wraps
from http import __path__ as _package_path
from importlib.util import spec_from_file_location as _source_spec
from os.path import join as _join

# Keep the importer's own spec (and its initialization flag), but use the
# pinned module's loader and source metadata.
_source = _source_spec(__spec__.name, _join(_package_path[0], 'server.py'))
__spec__.loader = __loader__ = _source.loader
__spec__.origin = __file__ = _source.origin
__spec__.cached = __cached__ = _source.cached
del _source, _package_path, _source_spec, _join
exec(__loader__.get_code(__spec__.name), globals())

_standard_parse_request = BaseHTTPRequestHandler.parse_request
_standard_parse_headers = http.client.parse_headers
_http_message = http.client.HTTPMessage


def _get_headers(self):
    state = self.__dict__
    if 'headers' not in state:
        try:
            fields = state['_x2_header_fields']
        except KeyError:
            raise AttributeError(
                f"'{type(self).__name__}' object has no attribute 'headers'",
                name='headers', obj=self,
            ) from None
        headers = _http_message()
        headers._headers = fields
        headers._payload = ''
        state['headers'] = headers
        state.pop('_x2_header_fields', None)
    return state['headers']


def _set_headers(self, headers):
    state = self.__dict__
    state.pop('_x2_header_fields', None)
    state['headers'] = headers


def _del_headers(self):
    _get_headers(self)
    del self.__dict__['headers']


_headers = BaseHTTPRequestHandler.headers = property(
    _get_headers, _set_headers, _del_headers,
)


@_wraps(_standard_parse_request)
def _parse_request(self):
    # Leave unusual request lines and customized handlers to the upstream
    # parser. Do not consume any header bytes until choosing a parser.
    cls = type(self)
    if (self.MessageClass is not _http_message
            or http.client.parse_headers is not _standard_parse_headers
            or cls.headers is not _headers
            or cls.__getattribute__ is not object.__getattribute__
            or cls.__setattr__ is not object.__setattr__):
        return _standard_parse_request(self)

    raw = self.raw_requestline
    if type(raw) is not bytes:
        return _standard_parse_request(self)
    requestline = raw.decode('latin-1').rstrip('\r\n')
    words = requestline.split()
    if len(words) != 3 or words[2] not in ('HTTP/1.0', 'HTTP/1.1'):
        return _standard_parse_request(self)

    command, path, version = words
    self.requestline = requestline
    self.request_version = version
    self.command = command
    self.path = '/' + path.lstrip('/') if path.startswith('//') else path
    self.close_connection = not (
        version == 'HTTP/1.1' and self.protocol_version >= 'HTTP/1.1'
    )

    try:
        rfile = self.rfile
        fields = None
        if email.parser._parse_simple_header_lines is http.client._standard_header_fields:
            fields = http.client._try_buffered_fields(rfile, None)
        if fields is None:
            lines = http.client._read_headers(rfile, None)
            fields = email.parser._parse_simple_header_lines(lines)
            if fields is None:
                self.headers = http.client._parse_header_lines(lines, self.MessageClass)
    except http.client.LineTooLong as err:
        self.send_error(HTTPStatus.REQUEST_HEADER_FIELDS_TOO_LARGE,
                        'Line too long', str(err))
        return False
    except http.client.HTTPException as err:
        self.send_error(HTTPStatus.REQUEST_HEADER_FIELDS_TOO_LARGE,
                        'Too many headers', str(err))
        return False

    if fields is None:
        connection = self.headers.get('Connection', '').lower()
        expect = self.headers.get('Expect', '').lower()
    else:
        state = self.__dict__
        state.pop('headers', None)
        state['_x2_header_fields'] = fields
        connection = expect = None
        for name, value in fields:
            name = name.lower()
            if name == 'connection' and connection is None:
                connection = value.lower()
            elif name == 'expect' and expect is None:
                expect = value.lower()
            if connection is not None and expect is not None:
                break

    if connection == 'close':
        self.close_connection = True
    elif connection == 'keep-alive' and self.protocol_version >= 'HTTP/1.1':
        self.close_connection = False
    if (expect == '100-continue'
            and self.protocol_version >= 'HTTP/1.1' and version == 'HTTP/1.1'
            and not self.handle_expect_100()):
        return False
    return True


BaseHTTPRequestHandler.parse_request = _parse_request
