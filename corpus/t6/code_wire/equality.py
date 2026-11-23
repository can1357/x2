# tier: 6
# features: code
# expect: stdout


def compare(label, first, second):
    left, right = first.__code__, second.__code__
    print(label, left.co_code == right.co_code, left == right)


compare('parameters', lambda x: x, lambda y: y)
compare('attributes', lambda x: x.a + x.b, lambda x: x.a + x.a)

# Match name, first line and function name too: only the keyword differs.
source = 'def part(value):\n    match value:\n        case int({keyword}=r):\n            return r\n'
functions = []
for keyword in ('real', 'imag'):
    namespace = {}
    exec(compile(source.format(keyword=keyword), '<match>', 'exec'), namespace)
    functions.append(namespace['part'])
compare('class patterns', *functions)
