# tier: 6
# features: tokenize, inspect
# expect: stdout
# Extra-tokens mode (tokenize.generate_tokens) skips CPython's bracket-matching and
# number-end checks; the exact mode reports them with CPython's messages and positions.
import io
import tokenize

SOURCES = [
    ")\n", "a)\n", "]\n", "}\n", "(]\n", "[)\n", "{)\n", "(a]\n", "f(x))\n", "x = (1,\n2]\n",
    "lambda x: x)\n", "a = 1)\n# c\n", ")))\n", "\n)\n", "(lambda x: x)\n",
    "1e\n", "09\n", "1a\n", "0x1fg\n", "1.5jk\n", "1e5x\n", "0e\n", "1_\n", "0x\n", "0b2\n",
    "0o8\n", "1__0\n", "1.2.3\n", "x = 0_9\n",
    "(\n", "'abc\n", "\\\n", "a\\\n", "ab \\\n", "  \\\n", "x\n\\\n", "x=\\\n  \\\n", "(\\\n",
    "a \\b\n", "if x:\n  a\n b\n", "if x:\n\ta\n        b\n", "def f():\n  pass\n    x\n",
]


def tokens(source, extra):
    readline = io.StringIO(source).readline
    if extra:
        found = tokenize.generate_tokens(readline)
    else:
        found = tokenize._generate_tokens_from_c_tokenizer(readline, extra_tokens=False)
    try:
        return [(tokenize.tok_name[t.type], t.string, t.start, t.end) for t in found]
    except tokenize.TokenError as exc:
        return ("TokenError", exc.args)
    except SyntaxError as exc:
        return (type(exc).__name__, exc.msg, exc.lineno, exc.offset)


for source in SOURCES:
    print(repr(source), tokens(source, True))
    print(repr(source), tokens(source, False))
