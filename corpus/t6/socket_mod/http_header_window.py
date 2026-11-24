# tier: 6
# features: http, email, io
# expect: stdout
from http import client
from io import BufferedReader, BytesIO


def reader(data, size):
    fp = BufferedReader(BytesIO(b'begin\n' + data), size)
    assert fp.readline() == b'begin\n'
    return fp


payload = b'X-A:\t \xff \t\r\nX-A: two\nEmpty:\r\n\r\nbody'
for size in (4, 32, 1024):
    fp = reader(payload, size)
    msg = client.parse_headers(fp)
    assert list(msg.raw_items()) == [('X-A', '\xff \t'), ('X-A', 'two'), ('Empty', '')]
    assert msg.get_payload() == '' and not msg.defects and fp.read() == b'body'

for data in (b'X: one\r\n two\r\n\r\n', b'Bad name: v\n\n',
             b'Content-Type: MESSAGE/rfc822\n\n', b'Content-Type: \xa0multipart/mixed\n\n',
             b'X: a\rb\r\n\n', b'X: no final newline'):
    for size in (5, 1024):
        msg = client.parse_headers(reader(data, size))
        reference = client.parse_headers(BytesIO(data))
        assert list(msg.raw_items()) == list(reference.raw_items())
        assert msg.as_string() == reference.as_string()
        assert [type(d) for d in msg.defects] == [type(d) for d in reference.defects]

fp = reader(b'X-A: 1\nX-B: 2\nX-C: 3\n\nbody', 1024)
try:
    client.parse_headers(fp, _max_headers=1)
except client.HTTPException:
    assert fp.readline() == b'X-C: 3\n'
else:
    raise AssertionError('header count limit')

fp = reader(payload, 1024)
lines = iter([b'Shadow: yes\n', b'\n'])
fp.readline = lambda limit: next(lines)
assert client.parse_headers(fp)['Shadow'] == 'yes'
del fp.readline
assert fp.read() == payload
print('ok')
