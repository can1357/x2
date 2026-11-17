# tier: 7
# features: programs, json, recursion, formatting
# expect: stdout
"""A hand-written JSON parser and pretty-printer, checked against the json module."""
import json


class ParseError(ValueError):
    pass


class Parser:
    def __init__(self, text):
        self.text = text
        self.i = 0

    def error(self, message):
        raise ParseError(f"{message} at offset {self.i}")

    def skip(self):
        while self.i < len(self.text) and self.text[self.i] in " \t\n\r":
            self.i += 1

    def parse(self):
        value = self.value()
        self.skip()
        if self.i != len(self.text):
            self.error("trailing data")
        return value

    def value(self):
        self.skip()
        if self.i >= len(self.text):
            self.error("unexpected end")
        ch = self.text[self.i]
        if ch == "{":
            return self.obj()
        if ch == "[":
            return self.arr()
        if ch == '"':
            return self.string()
        for word, result in (("true", True), ("false", False), ("null", None)):
            if self.text.startswith(word, self.i):
                self.i += len(word)
                return result
        return self.number()

    def obj(self):
        self.i += 1
        result = {}
        self.skip()
        if self.text[self.i:self.i + 1] == "}":
            self.i += 1
            return result
        while True:
            self.skip()
            if self.text[self.i:self.i + 1] != '"':
                self.error("expected key")
            key = self.string()
            self.skip()
            if self.text[self.i:self.i + 1] != ":":
                self.error("expected colon")
            self.i += 1
            result[key] = self.value()
            self.skip()
            ch = self.text[self.i:self.i + 1]
            self.i += 1
            if ch == "}":
                return result
            if ch != ",":
                self.error("expected , or }")

    def arr(self):
        self.i += 1
        result = []
        self.skip()
        if self.text[self.i:self.i + 1] == "]":
            self.i += 1
            return result
        while True:
            result.append(self.value())
            self.skip()
            ch = self.text[self.i:self.i + 1]
            self.i += 1
            if ch == "]":
                return result
            if ch != ",":
                self.error("expected , or ]")

    def string(self):
        self.i += 1
        out = []
        escapes = {'"': '"', "\\": "\\", "/": "/", "b": "\b", "f": "\f", "n": "\n", "r": "\r", "t": "\t"}
        while True:
            if self.i >= len(self.text):
                self.error("unterminated string")
            ch = self.text[self.i]
            self.i += 1
            if ch == '"':
                return "".join(out)
            if ch == "\\":
                esc = self.text[self.i]
                self.i += 1
                if esc == "u":
                    out.append(chr(int(self.text[self.i:self.i + 4], 16)))
                    self.i += 4
                elif esc in escapes:
                    out.append(escapes[esc])
                else:
                    self.error("bad escape")
            else:
                out.append(ch)

    def number(self):
        start = self.i
        while self.i < len(self.text) and self.text[self.i] in "+-0123456789.eE":
            self.i += 1
        text = self.text[start:self.i]
        if not text:
            self.error("unexpected character")
        try:
            return float(text) if any(c in text for c in ".eE") else int(text)
        except ValueError:
            self.error(f"bad number {text!r}")


def pretty(value, indent=0):
    pad = "  " * indent
    if isinstance(value, dict):
        if not value:
            return "{}"
        items = [f'{pad}  {json.dumps(k)}: {pretty(v, indent + 1)}' for k, v in value.items()]
        return "{\n" + ",\n".join(items) + "\n" + pad + "}"
    if isinstance(value, list):
        if not value:
            return "[]"
        if all(not isinstance(v, (dict, list)) for v in value):
            return "[" + ", ".join(pretty(v) for v in value) + "]"
        items = [pad + "  " + pretty(v, indent + 1) for v in value]
        return "[\n" + ",\n".join(items) + "\n" + pad + "]"
    return json.dumps(value)


DOC = '''{"name": "demo", "version": 2, "ratio": 0.5, "tags": ["a", "b\\n", "\\u00e9"],
 "nested": {"empty": {}, "list": [], "deep": [{"x": 1}, [true, false, null]]},
 "neg": -12, "exp": 1.5e3}'''

parsed = Parser(DOC).parse()
print(parsed == json.loads(DOC))
print(pretty(parsed))
print(pretty(parsed) == json.dumps(parsed, indent=2) or "custom layout differs for flat lists")
for bad in ['{"a" 1}', "[1, 2", '{"a": tru}', "[1] 2", '"\\x"', "1.2.3", ""]:
    try:
        Parser(bad).parse()
        print("parsed", repr(bad))
    except ParseError as error:
        print("ParseError:", error)
