# tier: 6
# features: py315, string
# expect: stdout
# string.Template subclasses may supply a precompiled pattern (3.15).
import re
from string import Template, Formatter
class Braces(Template):
    pattern = re.compile(r"""
        \{\{(?:
          (?P<escaped>\{\{) |
          (?P<named>[_a-z][_a-z0-9]*)\}\} |
          (?P<braced>[_a-z][_a-z0-9]*)\}\} |
          (?P<invalid>)
        )""", re.VERBOSE | re.IGNORECASE)
t = Braces("Hello {{name}}, {{{{ literal")
print(t.substitute(name="x2"), Braces.pattern.flags & re.VERBOSE != 0)
print(t.get_identifiers(), t.is_valid())
class Pct(Template):
    delimiter = "%"
print(Pct("%who likes %%").substitute(who="x"), Pct.pattern.pattern.count("%") > 0)
print(list(Formatter().parse("a{0.name}b{x[1]!r:>4}")))
print(Formatter().get_field("0.real", (3,), {}), Formatter().format("{0:{1}}", 7, ">3"))
