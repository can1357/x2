# tier: 6
# features: textwrap
# expect: stdout
from textwrap import fill
print(repr(fill('one two three four', width=9, initial_indent='> ', subsequent_indent='.. ')))
print(repr(fill('', width=5)))
