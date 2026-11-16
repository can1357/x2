# tier: 5
# features: match, patterns
# expect: stdout
for x in [0, 1, False, True, None]:
 match x:
  case None: print('none')
  case True: print('true')
  case False: print('false')
  case _: print('number', x)
