# tier: 6
# features: json
# expect: stdout
import json
from json.scanner import py_make_scanner
from json.decoder import py_scanstring
decoder = json.JSONDecoder()
decoder.parse_string = py_scanstring
decoder.scan_once = py_make_scanner(decoder)
print(decoder.decode('{"a": [1, true, null, "\\u00e9\\ud83d\\ude00"]}'))
print(repr(decoder.decode('"a\\nb\\tc"')))
for text in ['[1,]', '"\\q"', '{"x" 1}']:
    try:
        decoder.decode(text)
    except json.JSONDecodeError as e:
        print(type(e).__name__, e.pos)
