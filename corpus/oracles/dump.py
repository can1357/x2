"""Canonical front-end dumps from the CPython 3.14 oracle.

Usage: python3.14 corpus/oracles/dump.py --kind tokens|ast|ast-pos|sym FILE

Prints one dump on stdout and exits 0. A source the oracle rejects prints
exactly one line, ``SyntaxError line=<n>``. The format is defined in
docs/contracts/frontend.md; ``x2 --dump=<kind> FILE`` must print the same
bytes for every file.
"""

import argparse
import ast
import io
import struct
import symtable
import sys
import tokenize
import warnings

# Python-to-Python recursion does not use the C stack in 3.14, so a deep
# tree only needs a higher interpreter limit.
sys.setrecursionlimit(100_000)
# SyntaxWarning (invalid escapes, `is` with a literal) must not reach stderr.
warnings.simplefilter("ignore")

# Fields whose value is a Python constant object rather than an identifier.
CONSTANT_FIELDS = {(ast.Constant, "value"), (ast.MatchSingleton, "value")}

SYMBOL_FLAGS = [
    (1, "DEF_GLOBAL"),
    (2, "DEF_LOCAL"),
    (4, "DEF_PARAM"),
    (8, "DEF_NONLOCAL"),
    (16, "USE"),
    (64, "DEF_FREE_CLASS"),
    (128, "DEF_IMPORT"),
    (256, "DEF_ANNOT"),
    (512, "DEF_COMP_ITER"),
    (1024, "DEF_TYPE_PARAM"),
    (2048, "DEF_COMP_CELL"),
]
SYMBOL_SCOPES = {
    0: "NONE",
    1: "LOCAL",
    2: "GLOBAL_EXPLICIT",
    3: "GLOBAL_IMPLICIT",
    4: "FREE",
    5: "CELL",
}
SCOPE_KINDS = {
    0: "function",
    1: "class",
    2: "module",
    3: "annotation",
    4: "type_alias",
    5: "type_parameters",
    6: "type_variable",
}
SCOPE_OFF = 12
FLAG_MASK = (1 << SCOPE_OFF) - 1


class OracleSyntaxError(Exception):
    """A source the oracle rejects; carries the line the contract prints."""

    def __init__(self, line):
        super().__init__(line)
        self.line = line


def quote(units):
    """Quote a sequence of code points (str) or byte values (bytes).

    Printable ASCII stays literal except `"` and `\\`; everything else is
    `\\u{hex}`, so a reader needs no Unicode tables.
    """
    out = ['"']
    for unit in units:
        cp = unit if isinstance(unit, int) else ord(unit)
        if cp == 0x22:
            out.append('\\"')
        elif cp == 0x5C:
            out.append("\\\\")
        elif 0x20 <= cp <= 0x7E:
            out.append(chr(cp))
        else:
            out.append(f"\\u{{{cp:x}}}")
    out.append('"')
    return "".join(out)


def float_bits(x):
    return f"0x{struct.unpack('<Q', struct.pack('<d', x))[0]:016x}"


def decimal(value):
    """All digits of an int, however long.

    Parsing runs under CPython's default int max-str-digits limit, so a decimal
    literal over 4300 digits is a SyntaxError as in default CPython; hex, octal
    and binary literals have no limit and must still print exactly, so the
    limit is lifted only around this conversion.
    """
    limit = sys.get_int_max_str_digits()
    sys.set_int_max_str_digits(0)
    try:
        return str(value)
    finally:
        sys.set_int_max_str_digits(limit)


def constant(value):
    if value is None:
        return "None"
    if value is True:
        return "True"
    if value is False:
        return "False"
    if value is Ellipsis:
        return "Ellipsis"
    if isinstance(value, int):
        return f"int {decimal(value)}"
    if isinstance(value, float):
        return f"float {float_bits(value)}"
    if isinstance(value, complex):
        if float_bits(value.real) != float_bits(0.0):
            raise AssertionError(f"complex literal with real part: {value!r}")
        return f"complex {float_bits(value.imag)}"
    if isinstance(value, str):
        return f"str {quote(value)}"
    if isinstance(value, bytes):
        return f"bytes {quote(value)}"
    raise AssertionError(f"unexpected constant {value!r}")


def position(node):
    if "lineno" not in node._attributes:
        return ""
    return f" @{node.lineno}:{node.col_offset}-{node.end_lineno}:{node.end_col_offset}"


class AstWriter:
    def __init__(self, with_positions):
        self.with_positions = with_positions
        self.lines = []

    def node(self, label, node, indent):
        head = type(node).__name__
        if self.with_positions:
            head += position(node)
        self.lines.append(f"{indent}{label}{head}")
        inner = indent + "  "
        for field in node._fields:
            value = getattr(node, field, None)
            if (type(node), field) in CONSTANT_FIELDS:
                self.lines.append(f"{inner}{field}: {constant(value)}")
            else:
                self.value(field, value, inner)

    def value(self, field, value, indent):
        if isinstance(value, list):
            if not value:
                self.lines.append(f"{indent}{field}: []")
            for i, item in enumerate(value):
                self.value(f"{field}[{i}]", item, indent)
        elif isinstance(value, ast.AST):
            self.node(f"{field}: ", value, indent)
        elif value is None:
            self.lines.append(f"{indent}{field}: None")
        elif isinstance(value, str):
            self.lines.append(f"{indent}{field}: {quote(value)}")
        elif isinstance(value, int) and not isinstance(value, bool):
            self.lines.append(f"{indent}{field}: {value}")
        else:
            raise AssertionError(f"unexpected field value {field}={value!r}")


def parse_tree(raw, path):
    try:
        return ast.parse(raw, filename=path)
    except SyntaxError as err:
        raise OracleSyntaxError(err.lineno or 0) from None


def dump_ast(raw, path, with_positions):
    tree = parse_tree(raw, path)
    writer = AstWriter(with_positions)
    writer.node("", tree, "")
    return writer.lines


def decoded_source(raw):
    """The text the lexer sees: decoded per PEP 263, BOM dropped, newlines as `\\n`.

    Only called on sources `ast.parse` accepted, so decoding cannot fail.
    """
    encoding, _ = tokenize.detect_encoding(io.BytesIO(raw).readline)
    text = raw.decode(encoding)
    if text.startswith("\ufeff"):
        text = text[1:]
    return text.replace("\r\n", "\n").replace("\r", "\n")


MIDDLES = {tokenize.FSTRING_MIDDLE, tokenize.TSTRING_MIDDLE}
DROPPED = {tokenize.COMMENT, tokenize.NL, tokenize.ENCODING}


def raw_tokens(text):
    for tok in tokenize.generate_tokens(io.StringIO(text).readline):
        if tok.exact_type in (tokenize.OP, tokenize.ERRORTOKEN):
            raise AssertionError(f"tokenize produced {tok!r} for a source ast.parse accepted")
        if tok.type not in DROPPED:
            yield tok


def dump_tokens(raw, path):
    """Kind and span per token, with tokenize's f-string quirks normalized.

    Token streams are compared only for sources that parse: `tokenize` is more
    lenient than the tokenizer behind `ast.parse` (`01`, `123abc`, `1e`, `a²`,
    unmatched brackets), and x2's lexer is strict. A rejected source prints
    the `ast.parse` error line, as the `ast` kind does.

    Empty tokens are zero width; empty *_MIDDLE tokens vanish; runs of *_MIDDLE
    tokens (tokenize splits at `{{`/`}}`) merge into one whose end is the next
    token's start, i.e. the true source span.
    """
    parse_tree(raw, path)
    toks = [t for t in raw_tokens(decoded_source(raw)) if not (t.type in MIDDLES and t.string == "")]
    lines = []
    i = 0
    while i < len(toks):
        tok = toks[i]
        start, end = tok.start, tok.end
        if tok.type in MIDDLES:
            j = i + 1
            while j < len(toks) and toks[j].type == tok.type:
                j += 1
            end = toks[j].start
            i = j
        else:
            if tok.string == "":
                end = start
            i += 1
        lines.append(f"{tokenize.tok_name[tok.exact_type]} {start[0]}:{start[1]}-{end[0]}:{end[1]}")
    return lines


def symbol_flags(raw_flags):
    names = [name for bit, name in SYMBOL_FLAGS if raw_flags & bit]
    unknown = raw_flags & FLAG_MASK & ~sum(bit for bit, _ in SYMBOL_FLAGS)
    if unknown:
        names.append(f"0x{unknown:x}")
    return "|".join(names) or "-"


def dump_scope(table, indent, lines):
    raw = table._table
    lines.append(
        f"{indent}scope {SCOPE_KINDS[raw.type]} {quote(raw.name)} line={raw.lineno} nested={int(raw.nested)}"
    )
    inner = indent + "  "
    lines.append(f"{inner}varnames" + "".join(f" {quote(name)}" for name in raw.varnames))
    for name in sorted(raw.symbols):
        flags = raw.symbols[name]
        lines.append(
            f"{inner}sym {quote(name)} {SYMBOL_SCOPES[(flags >> SCOPE_OFF) & 15]} {symbol_flags(flags)}"
        )
    for child in table.get_children():
        dump_scope(child, inner, lines)


def dump_sym(raw, path):
    try:
        top = symtable.symtable(raw, path, "exec")
    except SyntaxError as err:
        raise OracleSyntaxError(err.lineno or 0) from None
    lines = []
    dump_scope(top, "", lines)
    return lines


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--kind", required=True, choices=["tokens", "ast", "ast-pos", "sym"])
    parser.add_argument("file")
    args = parser.parse_args()
    with open(args.file, "rb") as f:
        raw = f.read()
    try:
        if args.kind == "tokens":
            lines = dump_tokens(raw, args.file)
        elif args.kind == "sym":
            lines = dump_sym(raw, args.file)
        else:
            lines = dump_ast(raw, args.file, args.kind == "ast-pos")
    except OracleSyntaxError as err:
        lines = [f"SyntaxError line={err.line}"]
    out = sys.stdout.buffer
    out.write("".join(line + "\n" for line in lines).encode("ascii"))


if __name__ == "__main__":
    main()
