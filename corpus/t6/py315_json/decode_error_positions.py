# tier: 6
# features: py315, json, exceptions
# expect: stdout
# JSONDecodeError positions for common malformed documents.
import json
docs = ['[1, 2', '{"a": 1', '{"a" 1}', '"abc', '[1,]', '{"a": 1,}', '', 'nul', '[1 2]',
        '"\\x"', '"\\u12"', '{1: 2}', '[1, 2] x', '"tab\there"', '{"a": [1, {"b": }]}']
for doc in docs:
    try:
        json.loads(doc)
        print("ok", repr(doc))
    except json.JSONDecodeError as exc:
        print(repr(doc), "|", exc.msg, exc.pos, exc.lineno, exc.colno)
