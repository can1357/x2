# tier: 6
# features: json
# expect: stdout
import json
from decimal import Decimal
doc = '{"price": 1.10, "n": 7, "items": [{"x": 1}], "nan": NaN}'
print(json.loads(doc, parse_float=Decimal, parse_int=float))
print(json.loads(doc, object_hook=lambda d: sorted(d)))
print(json.loads(doc, object_pairs_hook=lambda pairs: pairs))
print(json.loads(doc, parse_constant=lambda name: f"<{name}>")["nan"])
class Enc(json.JSONEncoder):
    def default(self, o):
        if isinstance(o, set):
            return sorted(o)
        return super().default(o)
print(json.dumps({"s": {3, 1, 2}}, cls=Enc))
print(json.loads(b'{"bytes": "ok"}'), json.loads('\ufeff[1]'.encode("utf-16")) if False else "skip")
dec = json.JSONDecoder()
print(dec.raw_decode('{"a": 1} trailing'), dec.raw_decode("  [2]", 2))
