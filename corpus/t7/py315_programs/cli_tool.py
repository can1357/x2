# tier: 7
# features: py315, argparse, lazy_import, json, frozendict
# expect: stdout
# A small command-line tool: argparse with 3.15 BooleanOptionalAction forms
# and suggestions, lazily imported helpers, frozendict-based option sets.
import argparse
import io
import contextlib
import sys
lazy import json
lazy import textwrap
lazy from statistics import mean, median

print("helpers loaded at start:", [m for m in ("textwrap",) if type(globals()[m]).__name__ == "module"])


def build_parser():
    parser = argparse.ArgumentParser(prog="stats", exit_on_error=False,
                                     description="Summarise numbers.")
    parser.add_argument("numbers", nargs="*", type=float)
    parser.add_argument("--format", choices=["text", "json", "wrapped"], default="text")
    parser.add_argument("--sorted", action=argparse.BooleanOptionalAction, default=False)
    parser.add_argument("-strict", action=argparse.BooleanOptionalAction, default=True)
    parser.add_argument("-w", "--width", type=int, default=30)
    parser.add_argument("--label", "-l", default="data")
    return parser


DEFAULT_OPTIONS = frozendict(format="text", sorted=False, strict=True, width=30, label="data")


def run(argv):
    parser = build_parser()
    out = io.StringIO()
    err = io.StringIO()
    with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
        try:
            args = parser.parse_args(argv)
        except argparse.ArgumentError as exc:
            return f"error: {exc}"
        except SystemExit as exc:
            return f"exit {exc.code}: {err.getvalue().strip().splitlines()[-1]}"
    options = frozendict({k: v for k, v in vars(args).items() if k != "numbers"})
    changed = frozendict({k: v for k, v in options.items() if DEFAULT_OPTIONS[k] != v})
    numbers = sorted(args.numbers) if args.sorted else list(args.numbers)
    if args.strict and not numbers:
        return f"changed={dict(changed)} no numbers"
    summary = frozendict(label=args.label, n=len(numbers),
                         mean=mean(numbers) if numbers else None,
                         median=median(numbers) if numbers else None,
                         values=tuple(numbers))
    if args.format == "json":
        text = json.dumps(summary, sort_keys=True)
    elif args.format == "wrapped":
        text = "\n".join(textwrap.wrap(" ".join(f"{k}={v}" for k, v in summary.items()), args.width))
    else:
        text = " ".join(f"{k}={v}" for k, v in summary.items())
    return f"changed={dict(changed)}\n{text}"


cases = [
    ["3", "1", "2"],
    ["--sorted", "3", "1", "2"],
    ["--no-sorted", "-nostrict"],
    ["-strict", "--format", "json", "5", "7"],
    ["--format", "wrapped", "-w", "20", "--label", "temperatures", "10", "12.5", "11"],
    ["--format", "jsno", "1"],
    ["--widht", "5"],
    ["-l", "x", "--sorted", "--no-sorted", "9", "8"],
]
for argv in cases:
    print("$ stats", " ".join(argv))
    print(run(argv))

print("modules now:", sorted(m for m in ("json", "textwrap") if type(globals()[m]).__name__ == "module"))
parser = build_parser()
print(parser.format_usage().strip())
print([a.option_strings for a in parser._actions if isinstance(a, argparse.BooleanOptionalAction)])
print(parser.suggest_on_error, "statistics" in sys.modules)
help_text = parser.format_help()
print([line for line in help_text.splitlines() if "strict" in line or "sorted" in line])
