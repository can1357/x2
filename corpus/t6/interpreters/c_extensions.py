# tier: 6
# features: py315, interpreters
# expect: stdout
# C extension modules (CPython's _zoneinfo, _decimal, _elementtree, _ssl on x2) in
# subinterpreters: each interpreter has its own module objects, types and state (ADR 0113).
from concurrent import interpreters

CODE = '''
import datetime, decimal, zoneinfo, ssl
import xml.etree.ElementTree as ET
tz = zoneinfo.ZoneInfo("UTC")
print(WHO, type(tz).__module__, tz, datetime.datetime(2024, 5, 1, 12, tzinfo=tz).isoformat())
print(WHO, zoneinfo.ZoneInfo("UTC") is tz, decimal.Decimal(1) / decimal.Decimal(7))
decimal.getcontext().prec = PREC
print(WHO, decimal.Decimal(2).sqrt(), type(decimal.Decimal(1)).__module__)
root = ET.fromstring("<a><b x='1'/>text</a>")
print(WHO, type(root).__name__, root[0].get("x"), ET.tostring(root).decode())
print(WHO, ssl.PROTOCOL_TLS_CLIENT, ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT).verify_mode)
'''

WHO, PREC = "main", 5
exec(CODE)
subs = [interpreters.create() for _ in range(2)]
for index, interp in enumerate(subs):
    interp.prepare_main(WHO=f"sub{index}", PREC=10 + index)
    interp.exec(CODE)
exec("print(WHO, decimal.getcontext().prec, decimal.Decimal(2).sqrt())")
for interp in subs:
    interp.exec("print(WHO, decimal.getcontext().prec)")
for name in ("readline", "_curses"):
    try:
        subs[0].exec(f"import {name}")
    except interpreters.ExecutionFailed as error:
        print(name, error.excinfo.type.__name__, error.excinfo.msg)
for interp in subs:
    interp.close()
print("main", zoneinfo.ZoneInfo("UTC"), decimal.Decimal(3).sqrt())
