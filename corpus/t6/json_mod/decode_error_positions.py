# tier: 6
# features: json, errors
# expect: stdout
import json
for doc in ['{"a": 1,}', "[1, 2", '{"a" 1}', "nul", '"unterminated', "[1] x", "", '{"a":1, "a":2}',
            "1e400", "-0", '"\\ud800"', '"\\x"', "[,]", "{1: 2}", "\t[\n1,\n2,]"]:
    try:
        print(repr(doc), ascii(json.loads(doc)))
    except json.JSONDecodeError as error:
        print(repr(doc), "JSONDecodeError:", error, (error.pos, error.lineno, error.colno))
