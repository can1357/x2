# tier: 6
# features: textwrap
# expect: stdout
from textwrap import wrap
for width in [1, 4, 8]: print(wrap('one two three', width))
print(wrap('', 3), wrap('   ', 3))
try: wrap('a', 0)
except Exception as e: print(type(e).__name__)
