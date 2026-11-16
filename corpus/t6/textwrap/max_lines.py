# tier: 6
# features: textwrap
# expect: stdout
from textwrap import TextWrapper
w = TextWrapper(width=10, max_lines=2, placeholder='...')
print(w.wrap('one two three four five six'))
w.initial_indent = '>'
w.subsequent_indent = '..'
print(w.wrap('one two three four five six'))
