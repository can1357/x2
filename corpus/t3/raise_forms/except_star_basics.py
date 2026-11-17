# tier: 3
# features: exceptions, exception_groups
# expect: stdout
try:
    raise ExceptionGroup("eg", [ValueError(1), TypeError(2), ValueError(3)])
except* ValueError as group:
    print("ValueError group", [repr(e) for e in group.exceptions])
except* TypeError as group:
    print("TypeError group", [repr(e) for e in group.exceptions])
try:
    try:
        raise ExceptionGroup("eg", [KeyError("k"), OSError("o")])
    except* KeyError:
        print("handled KeyError")
except ExceptionGroup as rest:
    print("rest:", rest.message, [type(e).__name__ for e in rest.exceptions])
try:
    raise ValueError("naked")
except* ValueError as group:
    print("wrapped:", type(group).__name__, group.message, repr(group.exceptions))
