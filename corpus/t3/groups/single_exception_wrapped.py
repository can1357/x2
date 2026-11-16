# tier: 3
# features: groups, except_star
# expect: stdout
try: raise ValueError('solo')
except* ValueError as e:
    print(type(e).__name__, repr(e.message), len(e.exceptions))
    print(e.exceptions[0].args)
