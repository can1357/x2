# tier: 3
# features: groups, except_star
# expect: stdout
g = ExceptionGroup('outer', [TypeError('a'), ExceptionGroup('inner', [ValueError('b'), TypeError('c')])])
try: raise g
except* ValueError as e:
    print(e.message, len(e.exceptions), e.exceptions[0].message)
    print(e.exceptions[0].exceptions[0].args)
except* TypeError as e:
    print(e.message, len(e.exceptions), e.exceptions[1].message)
