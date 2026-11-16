# tier: 6
# features: textwrap
# expect: stdout
from textwrap import shorten
for width in [0, 2, 5]:
    try: print(shorten('hello world', width=width))
    except Exception as e: print(type(e).__name__)
