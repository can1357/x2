# tier: 7
# features: program, recursion, str, dict, exceptions
# expect: stdout
def quote(text):
    escapes = {'"': '\\"', '\\': '\\\\', '\n': '\\n', '\t': '\\t'}
    return '"' + ''.join(escapes.get(c, c) for c in text) + '"'

def encode(value):
    if value is None:
        return 'null'
    if isinstance(value, bool):
        return 'true' if value else 'false'
    if isinstance(value, str):
        return quote(value)
    if isinstance(value, int):
        return str(value)
    if isinstance(value, list):
        return '[' + ','.join(encode(v) for v in value) + ']'
    if isinstance(value, dict):
        return '{' + ','.join(quote(k) + ':' + encode(v) for k, v in value.items()) + '}'
    raise TypeError('unsupported')

class Reader:
    def __init__(self, text):
        self.text = text
        self.i = 0

    def skip(self):
        while self.i < len(self.text) and self.text[self.i].isspace():
            self.i += 1

    def expect(self, char):
        self.skip()
        if self.text[self.i:self.i + 1] != char:
            raise ValueError('expected delimiter')
        self.i += 1

    def string(self):
        self.expect('"')
        out = []
        while self.i < len(self.text):
            c = self.text[self.i]
            self.i += 1
            if c == '"':
                return ''.join(out)
            if c == '\\':
                if self.i == len(self.text):
                    break
                c = {'n': '\n', 't': '\t', '"': '"', '\\': '\\'}[self.text[self.i]]
                self.i += 1
            out.append(c)
        raise ValueError('unterminated string')

    def value(self):
        self.skip()
        c = self.text[self.i:self.i + 1]
        if c == '"':
            return self.string()
        if c in ('[', '{'):
            self.i += 1
            result = [] if c == '[' else {}
            end = ']' if c == '[' else '}'
            self.skip()
            if self.text[self.i:self.i + 1] == end:
                self.i += 1
                return result
            while True:
                if c == '[':
                    result.append(self.value())
                else:
                    key = self.string()
                    self.expect(':')
                    result[key] = self.value()
                self.skip()
                if self.text[self.i:self.i + 1] == end:
                    self.i += 1
                    return result
                self.expect(',')
        for literal, value in (('null', None), ('true', True), ('false', False)):
            if self.text.startswith(literal, self.i):
                self.i += len(literal)
                return value
        start = self.i
        if c == '-':
            self.i += 1
        while self.i < len(self.text) and self.text[self.i].isdigit():
            self.i += 1
        if self.i == start:
            raise ValueError('expected value')
        return int(self.text[start:self.i])

    def parse(self):
        result = self.value()
        self.skip()
        if self.i != len(self.text):
            raise ValueError('trailing data')
        return result

values = [None, True, False, -2**80, [], {},
          {'é😀': ['line\nend', 'tab\t"\\', 0, False, {'x': []}]}]
for value in values:
    text = encode(value)
    restored = Reader(text).parse()
    print(text, restored == value, type(restored).__name__)
print(Reader(' { "x": 1, "x": -2 } ').parse())
for text in ('[1,]', '{"a" 2}', 'true false', '"unfinished', ''):
    try:
        Reader(text).parse()
    except (ValueError, KeyError) as error:
        print(repr(text), type(error).__name__)
try:
    encode((1, 2))
except TypeError as error:
    print(type(error).__name__)
