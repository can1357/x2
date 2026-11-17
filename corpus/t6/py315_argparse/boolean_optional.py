# tier: 6
# features: py315, argparse
# expect: stdout
# BooleanOptionalAction supports single-dash options in 3.15.
import argparse
p = argparse.ArgumentParser(prog="b", exit_on_error=False)
p.add_argument("--color", action=argparse.BooleanOptionalAction, default=None)
p.add_argument("-debug", action=argparse.BooleanOptionalAction, default=False)
print([a.option_strings for a in p._actions[1:3]])
print(vars(p.parse_args([])))
print(vars(p.parse_args(["--no-color", "-debug"])))
print(vars(p.parse_args(["--color", "-nodebug"])))
print(p.format_usage().strip())
try:
    argparse.ArgumentParser().add_argument("-nothing", action=argparse.BooleanOptionalAction)
except ValueError as exc:
    print("ValueError", exc)
try:
    argparse.ArgumentParser().add_argument("--no-x", action=argparse.BooleanOptionalAction)
except ValueError as exc:
    print("ValueError", exc)
plus = argparse.ArgumentParser(prog="p", prefix_chars="+")
plus.add_argument("++fast", action=argparse.BooleanOptionalAction, default=True)
print(vars(plus.parse_args(["++no-fast"])), plus.format_usage().strip())
a = argparse.BooleanOptionalAction(["-f", "--flag"], dest="flag")
print(a.option_strings, a.neg_option_strings)
