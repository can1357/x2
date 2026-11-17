# tier: 6
# features: annotations, cpython_suite
# expect: stdout
# Rebinding __conditional_annotations__ to a non-set makes the next conditional
# annotation raise TypeError instead of crashing (test_type_annotations).
for value in ("0", "{}", "[]", "''", "object()", "frozenset()"):
    for left in ("__conditional_annotations__", 'globals()["__conditional_annotations__"]'):
        code = f"{left} = {value}\nx: int\n"
        try:
            exec(code, {})
        except TypeError as error:
            print(value, left[:7], error)
        else:
            print(value, left[:7], "no error")
