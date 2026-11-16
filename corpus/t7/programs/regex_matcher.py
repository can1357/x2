# tier: 7
# features: program, recursion, str, backtracking, exceptions
# expect: stdout
def compile_pattern(pattern):
    tokens = []
    i = 0
    while i < len(pattern):
        char = pattern[i]
        i += 1
        literal = False
        if char == '\\':
            if i == len(pattern):
                raise ValueError('dangling escape')
            char = pattern[i]
            i += 1
            literal = True
        elif char == '*':
            raise ValueError('unattached star')
        star = i < len(pattern) and pattern[i] == '*'
        if star:
            i += 1
        tokens.append((char, literal, star))
    return tokens

def fullmatch(pattern, text):
    tokens = compile_pattern(pattern)
    memo = {}
    def match(i, j):
        if (i, j) in memo:
            return memo[i, j]
        if i == len(tokens):
            result = j == len(text)
        else:
            char, literal, star = tokens[i]
            first = j < len(text) and (char == text[j] or (char == '.' and not literal))
            if star:
                result = match(i + 1, j) or (first and match(i, j + 1))
            else:
                result = first and match(i + 1, j + 1)
        memo[i, j] = result
        return result
    return match(0, 0)

for pattern, text in [('', ''), ('', 'x'), ('a*', ''), ('a*', 'aaa'),
                      ('a*ab', 'aaab'), ('a*b', 'aaa'), ('.*', 'é😀'),
                      ('c*a*b', 'aab'), ('mis*is*p*.', 'mississippi'),
                      ('a.*z', 'abcz'), ('a.*z', 'abc'), (r'a\*b', 'a*b'),
                      (r'\.*', '...'), ('a*a*a*b', 'aaaaac')]:
    print(repr(pattern), repr(text), fullmatch(pattern, text))
for pattern in ('*a', 'a**', '\\'):
    try:
        fullmatch(pattern, '')
    except ValueError as error:
        print('invalid', repr(pattern), type(error).__name__)
