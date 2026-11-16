"""Byte-oriented methods and codec errors, independent of Unicode casing."""

from _pools import BINARY
from _text_methods import emit_methods


emit_methods("bytes", BINARY)
