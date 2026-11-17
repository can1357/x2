# tier: 6
# features: tokenize, inspect
# expect: stdout
# The tokenizer reports stray `$`, `?` and backticks as one-character OP tokens (both modes),
# accepts non-identifier characters in names only in extra-tokens mode, and names invalid
# characters in its errors; inspect parses `$self` text signatures through it.
import array
import inspect
import io
import tokenize
import zlib


def show(source):
    try:
        tokens = tokenize.generate_tokens(io.StringIO(source).readline)
        print(repr(source), [(tokenize.tok_name[t.type], t.string, t.start, t.end) for t in tokens])
    except tokenize.TokenError as exc:
        print(repr(source), "TokenError", exc.args)


def show_exact(source):
    try:
        tokens = tokenize._generate_tokens_from_c_tokenizer(io.StringIO(source).readline, extra_tokens=False)
        print(repr(source), [(tokenize.tok_name[t.type], t.string, t.start, t.end) for t in tokens])
    except tokenize.TokenError as exc:
        print(repr(source), "TokenError", exc.args)


for source in [
    "def f($self, /): pass\n",
    "($module, /)\n",
    "a ? b\n",
    "a = `b`\n",
    "1$2\n",
    "x=$$\n",
    "x!y\n",
    "'$?' # $?\n",
    "if x:\n  $\n",
    "a€b = 1\n",
    "a\x01b\n",
]:
    show(source)

for source in ["$\n", "a ? b\n", "€\n", "a€b\n", "a\x01b\n", "µ$\n"]:
    show_exact(source)

print(inspect._signature_fromstr(inspect.Signature, len, "($self, /)"))
print(inspect._signature_fromstr(inspect.Signature, len, "($module, x, /, *, y=None)"))
print(inspect.signature(zlib.crc32))
print(inspect.signature(array.array.insert))
print(inspect.signature(zlib.compress))
