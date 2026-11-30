"""URLs, e-mail and HTTP headers, IP addresses.

Library kernels of docs/roadmap/stdlib-in-rust.md (P0, "Library rows in the micro table"):
one loop per library operation, each run once at the size in KERNELS (about 8 ms under
CPython 3.13, at most about 20 ms under x2 when the plan measured it). Each returns a value
of the operation it times; the row prints a checksum of those values.
"""

import email.message
import email.parser
import http.client
import io
import ipaddress
import urllib.parse

_hdr = 'Host: localhost\r\nContent-Type: application/json\r\nContent-Length: 12\r\nAccept: */*\r\n\r\n'


def urlparse_urlsplit(n):
    f = urllib.parse.urlsplit
    for i in range(n // 10): f('http://localhost:%d/a/b?x=1&y=2#f' % (i & 1023))
    return f('http://localhost:80/a/b?x=1&y=2#f')


def url_quote_unquote(n):
    q = urllib.parse.quote; u = urllib.parse.unquote
    for i in range(n // 10): u(q('a b/c?d=é'))
    return u(q('a b/c?d=é'))


def url_urlencode_parse_qs(n):
    e = urllib.parse.urlencode; p = urllib.parse.parse_qs
    for i in range(n // 20): p(e({'a': 1, 'b': 'x y'}))
    return p(e({'a': 1, 'b': 'x y'}))


def email_parse_headers(n):
    p = email.parser.Parser().parsestr
    for i in range(n // 100): p(_hdr)
    return p(_hdr).items()


def http_parse_headers(n):
    f = http.client.parse_headers; b = _hdr.encode()
    for i in range(n // 100): f(io.BytesIO(b))
    return f(io.BytesIO(b)).items()


def email_message_build(n):
    from email.message import EmailMessage
    for i in range(n // 200):
        m = EmailMessage(); m['Subject'] = 'x'; m['To'] = 'a@b.c'; m.set_content('hi'); m.as_string()
    return m.as_string()


def ipaddress_parse(n):
    for i in range(n // 50): ipaddress.ip_address('192.168.1.%d' % (i & 255))
    return ipaddress.ip_address('192.168.1.7')


KERNELS = (
    (urlparse_urlsplit, 57_000),
    (url_quote_unquote, 47_000),
    (url_urlencode_parse_qs, 69_000),
    (email_parse_headers, 110_000),
    (http_parse_headers, 97_000),
    (email_message_build, 8_200),
    (ipaddress_parse, 430_000),
)


def main():
    results = [kernel(n) for kernel, n in KERNELS]
    checksum = 0
    for char in repr(results):
        checksum = (checksum * 31 + ord(char)) % 1_000_000_007
    print(len(results), checksum)


main()
