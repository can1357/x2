# tier: 7
# features: programs, tokenizer, strings, classes
# expect: stdout
"""A small tokenizer for an arithmetic/assignment language, with error positions."""

KEYWORDS = {"let", "if", "else", "while", "print", "fn", "return"}
OPERATORS = ["==", "!=", "<=", ">=", "->", "&&", "||", "+", "-", "*", "/", "%", "<", ">", "=", "!",
             "(", ")", "{", "}", ",", ";"]


class Token:
    __slots__ = ("kind", "text", "line", "column")

    def __init__(self, kind, text, line, column):
        self.kind = kind
        self.text = text
        self.line = line
        self.column = column

    def __repr__(self):
        return f"{self.kind}({self.text!r})@{self.line}:{self.column}"

    def __eq__(self, other):
        return isinstance(other, Token) and (self.kind, self.text) == (other.kind, other.text)

    __hash__ = None


class LexError(Exception):
    def __init__(self, message, line, column):
        super().__init__(f"{message} at {line}:{column}")
        self.line = line
        self.column = column


class Lexer:
    def __init__(self, source):
        self.source = source
        self.pos = 0
        self.line = 1
        self.column = 1

    def peek(self, offset=0):
        index = self.pos + offset
        return self.source[index] if index < len(self.source) else ""

    def advance(self, count=1):
        for _ in range(count):
            if self.peek() == "\n":
                self.line += 1
                self.column = 1
            else:
                self.column += 1
            self.pos += 1

    def tokens(self):
        while self.pos < len(self.source):
            ch = self.peek()
            if ch in " \t\r\n":
                self.advance()
                continue
            if ch == "#":
                while self.peek() not in ("", "\n"):
                    self.advance()
                continue
            line, column = self.line, self.column
            if ch.isdigit():
                yield self.number(line, column)
            elif ch.isalpha() or ch == "_":
                start = self.pos
                while self.peek().isalnum() or self.peek() == "_":
                    self.advance()
                word = self.source[start:self.pos]
                yield Token("KEYWORD" if word in KEYWORDS else "NAME", word, line, column)
            elif ch == '"':
                yield self.string(line, column)
            else:
                for op in OPERATORS:
                    if self.source.startswith(op, self.pos):
                        self.advance(len(op))
                        yield Token("OP", op, line, column)
                        break
                else:
                    raise LexError(f"unexpected character {ch!r}", line, column)
        yield Token("EOF", "", self.line, self.column)

    def number(self, line, column):
        start = self.pos
        seen_dot = False
        while self.peek().isdigit() or (self.peek() == "." and not seen_dot):
            if self.peek() == ".":
                if not self.peek(1).isdigit():
                    break
                seen_dot = True
            self.advance()
        if self.peek().isalpha():
            raise LexError("letter after number", self.line, self.column)
        text = self.source[start:self.pos]
        return Token("FLOAT" if seen_dot else "INT", text, line, column)

    def string(self, line, column):
        self.advance()
        chars = []
        escapes = {"n": "\n", "t": "\t", '"': '"', "\\": "\\"}
        while True:
            ch = self.peek()
            if ch == "":
                raise LexError("unterminated string", line, column)
            if ch == '"':
                self.advance()
                return Token("STRING", "".join(chars), line, column)
            if ch == "\\":
                self.advance()
                escaped = self.peek()
                if escaped not in escapes:
                    raise LexError(f"bad escape \\{escaped}", self.line, self.column)
                chars.append(escapes[escaped])
            else:
                chars.append(ch)
            self.advance()


PROGRAM = '''
let x = 10;  # comment
let ratio = 3.25 * x;
fn add(a, b) -> { return a + b; }
if x >= 10 && ratio != 0 { print("big\\n\\"x\\""); } else { print("small"); }
while x > 0 { x = x - 1; }
'''

tokens = list(Lexer(PROGRAM).tokens())
for token in tokens[:12]:
    print(token)
print("total", len(tokens))
counts = {}
for token in tokens:
    counts[token.kind] = counts.get(token.kind, 0) + 1
print(sorted(counts.items()))
print([t.text for t in tokens if t.kind == "STRING"])
print(tokens[0] == Token("KEYWORD", "let", 0, 0), tokens[1] == tokens[2])

for bad in ['let y = 1 @ 2;', 'print("open', '12abc', '"bad \\q escape"', 'x = 1.5.2']:
    try:
        print(list(Lexer(bad).tokens())[-2:])
    except LexError as error:
        print("LexError:", error, (error.line, error.column))
