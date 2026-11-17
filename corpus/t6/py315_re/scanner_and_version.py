# tier: 6
# features: py315, re, warnings
# expect: stdout
# re.Scanner rejects capturing groups; module __version__ is deprecated.
import re, warnings
scanner = re.Scanner([
    (r"\d+", lambda s, tok: ("NUM", int(tok))),
    (r"[a-z]+", lambda s, tok: ("WORD", tok)),
    (r"(?:\s)+", None),
])
print(scanner.scan("abc 12 de 3 !"))
for pattern in (r"(\d)+", r"(?P<n>x)"):
    try:
        re.Scanner([(pattern, None)])
    except ValueError as exc:
        print("ValueError", exc)
print(re.Scanner([(r"(?:a)", None)]).scan("aab"))
import json, argparse, decimal
for module in (re, json, argparse, decimal):
    with warnings.catch_warnings(record=True) as caught:
        warnings.simplefilter("always")
        version = module.__version__
    print(module.__name__, version, [w.category.__name__ for w in caught])
    print(" ", str(caught[0].message) if caught else "-")
print(decimal.SPEC_VERSION)
try:
    re.no_such_attribute
except AttributeError as exc:
    print("AttributeError", exc)
