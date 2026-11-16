# tier: 3
# features: groups, except_star
# expect: stdout
try:
    try: raise ExceptionGroup('g', [ValueError('a'), TypeError('b')])
    except* ValueError as e:
        print('matched', e.exceptions[0].args)
        raise
    except* TypeError: print('handled type')
except ExceptionGroup as e:
    print(e.message, [type(x).__name__ for x in e.exceptions])
