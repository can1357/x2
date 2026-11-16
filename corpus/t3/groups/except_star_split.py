# tier: 3
# features: groups, except_star
# expect: stdout
try:
    raise ExceptionGroup('g', [ValueError('a'), TypeError('b'), ValueError('c')])
except* ValueError as e:
    print('value', [x.args for x in e.exceptions])
except* TypeError as e:
    print('type', [x.args for x in e.exceptions])
