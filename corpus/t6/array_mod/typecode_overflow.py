# tier: 6
# features: array, overflow
# expect: stdout
import array
for code in "bBhHiIlLqQ":
    results = []
    for value in [-2**63 - 1, -2**31 - 1, -129, -1, 0, 255, 256, 2**31, 2**64]:
        try:
            array.array(code, [value])
            results.append("ok")
        except OverflowError as error:
            results.append(str(error))
    print(code, results)
for value in [1.5, "1", None]:
    try:
        array.array("i", [value])
    except TypeError as error:
        print("TypeError:", error)
