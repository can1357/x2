# tier: 5
# features: match, patterns
# expect: stdout
for x in ['ab', b'ab', bytearray(b'ab'), range(2)]:
 match x:
  case [a, b]: print('sequence', a, b)
  case _: print('not', type(x).__name__)
