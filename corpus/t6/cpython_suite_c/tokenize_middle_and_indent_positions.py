# tier: 6
# features: tokenize, cpython_suite
# expect: stdout
# An f/t-string middle that ends with a newline ends at column 0 of the next line, whose
# text joins the token's line; after whitespace-only `\` continuation lines the
# indentation is the first nonzero continuation-line width (test_tokenize).
import io
import tokenize

sources = [
    "f'''__{\n    x:a\n}__'''",
    "f'''__{\n    x:a\n    b\n     c\n      d\n}__'''",
    'f"""abc\ndef{x:\nfoo}"""\n',
    '"""\nabc\\\n"""+f"""a{x}b\n{y:abc}"""\n',
    "x = f'''\n{1:\\\n}'''\n",
    "f'''x\n\\\n{y}'''\n",
    "t'''a\n{b}\n'''\n",
    "\ndef fib(n):\n    \\\n'''Print a Fibonacci series up to n.'''\n    \\\na, b = 0, 1\n",
    "\npass\n    \\\n\npass\n",
    "\nif x:\n    y = 1\n    \\\n            \\\n        \\\n    \\\n    foo = 1\n",
    "if x:\n  \\\n    y = 1\n  z = 2\n",
]

for source in sources:
    print(repr(source))
    for tok in tokenize.generate_tokens(io.StringIO(source).readline):
        print("  ", tokenize.tok_name[tok.type], repr(tok.string), tok.start, tok.end, repr(tok.line))
    for tok in tokenize._generate_tokens_from_c_tokenizer(io.StringIO(source).readline):
        print("  c", tokenize.tok_name[tok.type], repr(tok.string), tok.start, tok.end)
    readline = iter(source.encode().splitlines(keepends=True)).__next__
    print("   roundtrip", tokenize.untokenize(tokenize.tokenize(readline)).decode() == source)
