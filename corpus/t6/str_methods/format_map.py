# tier: 6
# features: str_methods, str, format_map
# expect: stdout
class Missing(dict):
    def __missing__(self, key):
        return "<" + key + ">"
print("{x!r:>6}:{y}".format_map(Missing(x="a")))
try:
    "{}".format_map({})
except ValueError as e:
    print(type(e).__name__)
