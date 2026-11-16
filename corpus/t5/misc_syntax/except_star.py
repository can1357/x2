# tier: 5
# features: misc_syntax, syntax
# expect: stdout
try:
 raise ExceptionGroup('group', [ValueError('v'), TypeError('t')])
except* ValueError as e:
 print('value', [type(x).__name__ for x in e.exceptions])
except* TypeError as e:
 print('type', [type(x).__name__ for x in e.exceptions])
