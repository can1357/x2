# tier: 6
# features: textwrap
# expect: stdout
from textwrap import dedent
for s in ['  a\n    b\n  c\n', '\ta\n  b\n', '  \n  a\n    \n']:
    print(repr(dedent(s)))
