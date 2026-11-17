# tier: 5
# features: py315, lazy_import, builtins
# expect: stdout
# builtins.__lazy_import__ returns a lazy proxy when called at module level.
import sys
print(__lazy_import__.__name__, __lazy_import__.__module__)
box = [__lazy_import__("colorsys")]
print(type(box[0]).__name__, repr(box[0]))
print(box[0].resolve().rgb_to_hsv(1, 0, 0), box[0].resolve() is sys.modules["colorsys"])
box.append(__lazy_import__("html", globals(), None, ("escape",), 0))
print(repr(box[1]), box[1].resolve().__name__)
box.append(__lazy_import__("li_absent_mod_q"))
try:
    box[2].resolve()
except ModuleNotFoundError as exc:
    print(type(exc).__name__, exc, "|", exc.__cause__)
try:
    box[0].rgb_to_hsv
except AttributeError as exc:
    print("AttributeError", exc)
for kwargs in ({"fromlist": 5}, {"level": -1}, {"level": 1}, {"globals": 5}):
    try:
        [__lazy_import__("x", **kwargs)]
    except (TypeError, ValueError, ImportError) as exc:
        print(type(exc).__name__, exc)
try:
    [__lazy_import__(5)]
except TypeError as exc:
    print("TypeError", exc)
def in_function():
    return __lazy_import__("colorsys")
try:
    in_function()
except SyntaxError as exc:
    print("SyntaxError", exc.msg)
pair = [__lazy_import__("pprint"), __lazy_import__("pprint")]
print(pair[0] is pair[1], pair[0] == pair[1], pair[0] == pair[0], bool(pair[0]))
