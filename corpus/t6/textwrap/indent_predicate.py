# tier: 6
# features: textwrap
# expect: stdout
from textwrap import indent
s = 'a\n\nb\n'
print(repr(indent(s, '> ')))
print(repr(indent(s, '> ', lambda line: True)))
print(repr(indent(s, '+', lambda line: line.startswith('b'))))
