# tier: 6
# features: string
# expect: stdout
from string import Template
for text in ['$9', '${open', '$ok $$ $ok ${other}']:
    t = Template(text)
    print(t.is_valid(), t.get_identifiers())
    try: print(t.substitute(ok='x', other='y'))
    except Exception as e: print(type(e).__name__)
