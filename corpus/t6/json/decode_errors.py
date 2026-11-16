# tier: 6
# features: json
# expect: stdout
import json
for s in ['', '[1,]', '{"x":}', '01', 'true false', '"unterminated', '{1:2}']:
    try: json.loads(s)
    except json.JSONDecodeError as e:
        print(type(e).__name__, e.pos, e.lineno, e.colno)
