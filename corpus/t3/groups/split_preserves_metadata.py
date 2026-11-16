# tier: 3
# features: groups
# expect: stdout
g = ExceptionGroup('g', [ValueError(), TypeError()])
g.add_note('note')
try: raise g
except ExceptionGroup as e:
    yes, no = e.split(ValueError)
    print(yes.__traceback__ is e.__traceback__, no.__traceback__ is e.__traceback__)
    print(yes.__notes__, no.__notes__)
    print(yes.__notes__ is no.__notes__)
