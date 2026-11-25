# tier: 6
# features: http, email
# expect: stdout
from http import client, server
from io import BytesIO

conn = client.HTTPConnection('localhost')
conn.putrequest('GET', '/', skip_host=True, skip_accept_encoding=True)
lines = []
conn._output = lines.append
conn.putheader('X-Test', '\xff\tvalue')
conn.putheader(b'X-Bytes', b'')
conn.putheader('Multi', 'a', 'b')
conn.putheader('Folded', b'a\r\n b')
assert lines == [b'X-Test: \xff\tvalue', b'X-Bytes: ', b'Multi: a\r\n\tb', b'Folded: a\r\n b']

class Convert(str):
    def encode(self, codec):
        return codec.encode('ascii')
conn.putheader(Convert('unused'), Convert('unused'))
assert lines[-1] == b'ascii: latin-1'
for name, value, error in [('A:B', 'v', ValueError), ('X', 'v\nnext', ValueError),
                           ('\xff', b'v', UnicodeEncodeError), ('X', '\u0100', UnicodeEncodeError)]:
    try:
        conn.putheader(name, value)
    except error:
        pass
    else:
        raise AssertionError((name, value))
assert len(lines) == 5

handler = server.BaseHTTPRequestHandler.__new__(server.BaseHTTPRequestHandler)
handler.rfile = BytesIO(b'Name: value\r\n\r\n')
handler.raw_requestline = b'GET / HTTP/1.1\r\n'
assert handler.parse_request()
assert vars(handler)['headers'] is handler.headers and handler.headers['Name'] == 'value'
print('ok')
