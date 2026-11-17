# tier: 5
# features: py315, tstrings, comprehensions, unpacking
# expect: stdout
# Starred comprehensions inside t-string and f-string replacement fields.
from string.templatelib import Template, Interpolation
groups = [["a", "b"], ["c"]]
t = t"items={[*g for g in groups]} uniq={len({*g for g in groups})} merged={ {**d for d in [{'x': 1}, {'y': 2}]} }"
print(type(t).__name__, t.strings)
for part in t.interpolations:
    print(part.value, part.expression, part.conversion, part.format_spec)
print(f"{[*g for g in groups]!r:>20}|")
print(f"{', '.join(*g for g in groups) if False else ', '.join([*g for g in groups])}")
def render(template):
    return "".join(str(p.value) if isinstance(p, Interpolation) else p for p in template)
print(render(t))
