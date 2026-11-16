# tier: 7
# features: program, tokenizer, recursion, exceptions
# expect: stdout
def tokenize(text):
    result = []
    i = 0
    while i < len(text):
        char = text[i]
        if char.isspace():
            i += 1
        elif char.isdigit():
            j = i + 1
            while j < len(text) and text[j].isdigit():
                j += 1
            result.append(int(text[i:j]))
            i = j
        elif char in '+-*/()':
            result.append(char)
            i += 1
        else:
            raise ValueError('bad character')
    return result

class Parser:
    def __init__(self, tokens):
        self.tokens = tokens + ['END']
        self.pos = 0

    def take(self):
        value = self.tokens[self.pos]
        self.pos += 1
        return value

    def atom(self):
        value = self.take()
        if value == '-':
            return -self.atom()
        if value == '+':
            return self.atom()
        if value == '(':
            value = self.expression()
            if self.take() != ')':
                raise ValueError('missing close')
            return value
        if not isinstance(value, int):
            raise ValueError('expected number')
        return value

    def term(self):
        value = self.atom()
        while self.tokens[self.pos] in ('*', '/'):
            op = self.take()
            rhs = self.atom()
            value = value * rhs if op == '*' else value / rhs
        return value

    def expression(self):
        value = self.term()
        while self.tokens[self.pos] in ('+', '-'):
            op = self.take()
            rhs = self.term()
            value = value + rhs if op == '+' else value - rhs
        return value

    def parse(self):
        value = self.expression()
        if self.tokens[self.pos] != 'END':
            raise ValueError('trailing input')
        return value

for text in ('2 + 3 * 4', '-(2 + -3)*7', '20 / 2 / 5', '10-3-2',
             '70368744177664+1', '1 +', '(2*3', '4 5', '3/0', '@'):
    try:
        tokens = tokenize(text)
        print(text, tokens, Parser(tokens).parse())
    except (ValueError, IndexError, ZeroDivisionError) as error:
        print(text, type(error).__name__)
