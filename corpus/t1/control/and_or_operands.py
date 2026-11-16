# tier: 1
# features: control, short_circuit
# expect: stdout
for x in [None, 0, '', [], [1], 'ok']:
    print(x and 'right', x or 'fallback')
