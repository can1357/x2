# tier: 6
# features: py315, argparse
# expect: stdout
# argparse in 3.15: suggest_on_error defaults on; dest picks the first long option.
import argparse, io, contextlib
p = argparse.ArgumentParser(prog="tool", exit_on_error=False)
print(p.suggest_on_error, p.color)
p.add_argument("--verbose", "-v", action="store_true")
p.add_argument("-q", "--quiet-mode", action="store_true")
p.add_argument("-x", "-long", type=int, default=0)
p.add_argument("--mode", choices=["fast", "slow"], default="fast")
print(sorted(vars(p.parse_args([])).items()))
print(sorted(vars(p.parse_args(["-v", "-q", "-long", "3"])).items()))
err = io.StringIO()
with contextlib.redirect_stderr(err):
    try:
        p.parse_args(["--mode", "fsat"])
    except (SystemExit, argparse.ArgumentError) as exc:
        print(type(exc).__name__, exc)
try:
    p.add_argument("pos", dest="other")
except (TypeError, ValueError) as exc:
    print(type(exc).__name__, exc)
try:
    argparse.ArgumentParser().add_argument("-a", "-b", nargs=0)
except ValueError as exc:
    print("ValueError", exc)
q = argparse.ArgumentParser(prog="q")
q.add_argument("--req", required=True)
q.add_argument("file")
print(q.format_usage().strip())
