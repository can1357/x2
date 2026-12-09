"""Shared wire format and CPython oracle dispatcher for object-runtime vectors."""

import json
import operator
import struct
import sys


MASK64 = (1 << 64) - 1


def float_bits(value):
    """Return binary64 bits, canonicalizing NaN payloads to the quiet NaN 0x7ff8000000000000 with the sign kept."""
    bits = struct.unpack(">Q", struct.pack(">d", value))[0]
    if bits & 0x7FF0000000000000 == 0x7FF0000000000000 and bits & 0x000FFFFFFFFFFFFF:
        bits = (bits & (1 << 63)) | 0x7FF8000000000000
    return bits


def from_bits(bits):
    """Construct a float through the same sign-preserving NaN ingress rule."""
    value = struct.unpack(">d", struct.pack(">Q", bits & MASK64))[0]
    return struct.unpack(">d", struct.pack(">Q", float_bits(value)))[0]


def encode(value):
    """Encode exact builtin types without JSON numbers or a Python parser."""
    kind = type(value)
    if value is None:
        return {"t": "none"}
    if kind is bool:
        return {"t": "bool", "v": value}
    if kind is int:
        return {"t": "int", "v": str(value)}
    if kind is float:
        return {"t": "float", "v": f"{float_bits(value):016x}"}
    if kind is complex:
        return {"t": "complex", "real": encode(value.real), "imag": encode(value.imag)}
    if kind is str:
        if any(0xD800 <= ord(char) <= 0xDFFF for char in value):
            raise ValueError("vector strings must not contain surrogate code points")
        return {"t": "str", "v": value}
    if kind is bytes:
        return {"t": "bytes", "v": value.hex()}
    if kind in (tuple, list):
        return {"t": kind.__name__, "v": [encode(item) for item in value]}
    raise TypeError(f"unsupported vector value type: {kind.__name__}")


BINARY = {
    "add": operator.add,
    "sub": operator.sub,
    "mul": operator.mul,
    "truediv": operator.truediv,
    "floordiv": operator.floordiv,
    "mod": operator.mod,
    "divmod": divmod,
    "pow": operator.pow,
    "lshift": operator.lshift,
    "rshift": operator.rshift,
    "and": operator.and_,
    "or": operator.or_,
    "xor": operator.xor,
    "eq": operator.eq,
    "ne": operator.ne,
    "lt": operator.lt,
    "le": operator.le,
    "gt": operator.gt,
    "ge": operator.ge,
    "contains": lambda container, item: item in container,
    "getitem": operator.getitem,
    "format": format,
    "percent_format": operator.mod,
    "int_parse": int,
}

UNARY = {
    "invert": operator.invert,
    "neg": operator.neg,
    "abs": abs,
    "bool": bool,
    "bit_length": int.bit_length,
    "hash": hash,
    "repr": repr,
    "ascii": ascii,
    "str": str,
    "len": len,
    "int": int,
    "float": float,
    "round": round,
}

STR_METHODS = (
    "upper lower casefold title capitalize swapcase strip lstrip rstrip split rsplit "
    "splitlines join partition rpartition find rfind index rindex count replace "
    "startswith endswith center ljust rjust zfill expandtabs isalpha isdigit "
    "isdecimal isnumeric isalnum isspace isupper islower istitle isidentifier "
    "isprintable isascii encode"
).split()
BYTES_METHODS = (
    "upper lower title capitalize swapcase strip lstrip rstrip split rsplit "
    "splitlines join partition rpartition find rfind index rindex count replace "
    "startswith endswith center ljust rjust zfill expandtabs isalpha isdigit "
    "isalnum isspace isupper islower istitle isascii decode"
).split()
METHODS = {
    **{f"str.{name}": getattr(str, name) for name in STR_METHODS},
    **{f"bytes.{name}": getattr(bytes, name) for name in BYTES_METHODS},
}


def dispatch(op, args):
    """Execute only documented operations, never eval generated source text."""
    if op in BINARY:
        return BINARY[op](*args)
    if op in UNARY:
        return UNARY[op](*args)
    if op in METHODS:
        return METHODS[op](*args)
    if op == "pow_mod":
        return pow(*args)
    if op == "round_ndigits":
        return round(*args)
    if op == "slice":
        value, start, stop, step = args
        return value[slice(start, stop, step)]
    if op == "slice_indices":
        start, stop, step, length = args
        return slice(start, stop, step).indices(length)
    if op == "list_assign":
        value, start, stop, step, replacement = args
        result = value.copy()
        result[slice(start, stop, step)] = replacement
        return result
    if op == "list_delete":
        value, start, stop, step = args
        result = value.copy()
        del result[slice(start, stop, step)]
        return result
    if op == "sorted_pairs":
        pairs, reverse = args
        return sorted(pairs, key=lambda pair: pair[0], reverse=reverse)
    if op == "str.format":
        template, positional, keywords = args
        return template.format(*positional, **dict(keywords))
    if op == "numeric_hash_equal":
        return hash(args[0]) == hash(args[1]) == hash(args[2])
    raise ValueError(f"unknown vector operation: {op}")


def emit(op, *args):
    """Write one result or Python exception class, retaining exact repr text."""
    encoded_args = [encode(arg) for arg in args]
    try:
        result = dispatch(op, args)
    except Exception as error:
        outcome = {"exception": type(error).__name__}
    else:
        outcome = {"value": encode(result), "repr": repr(result)}
    record = {"op": op, "args": encoded_args, "out": outcome}
    sys.stdout.write(json.dumps(record, ensure_ascii=True, separators=(",", ":")) + "\n")


def int_boundaries():
    """Emphasize immediate demotion and machine-word promotion boundaries."""
    values = {0, -1, 1}
    for exponent in (46, 47, 53, 62, 63, 64):
        for delta in (-1, 0, 1):
            value = (1 << exponent) + delta
            values.update((value, -value))
    return sorted(values)


def random_int(rng, max_bits=320):
    """Draw small integers often, alongside signed multi-limb integers."""
    bits = rng.choice((0, 1, 8, 31, 45, 46, 47, 53, 62, 63, 64, 127, max_bits))
    value = rng.getrandbits(bits)
    return -value if rng.getrandbits(1) else value
