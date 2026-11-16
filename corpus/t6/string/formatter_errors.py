# tier: 6
# features: string
# expect: stdout
from string import Formatter
f = Formatter()
for text in ['{', '{} {0}', '{missing}', '{0!z}']:
    try: print(f.format(text, 1))
    except Exception as e: print(type(e).__name__)
