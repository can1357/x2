# tier: 6
# features: except_star, compile
# expect: stdout
# break, continue and return may not leave an except* clause
# (test_except_star.TestBreakContinueReturnInExceptStarBlock).
SOURCES = [
    "try:\n    raise ValueError\nexcept* Exception as e:\n    break\n",
    "for i in range(5):\n    try:\n        pass\n    except* Exception:\n        if i == 2:\n            continue\n",
    "def f():\n    try:\n        pass\n    except* Exception:\n        return 42\n    finally:\n        done = True\n",
    "for i in range(5):\n    try:\n        pass\n    except* Exception:\n        break\n    finally:\n        pass\n",
    # Valid: the loop or function is inside the clause.
    "try:\n    pass\nexcept* Exception:\n    for i in range(3):\n        if i:\n            break\n        continue\n",
    "try:\n    pass\nexcept* Exception:\n    def g():\n        return 1\n",
    "for i in range(3):\n    try:\n        pass\n    except ValueError:\n        break\n",
    "break\n",
]
for source in SOURCES:
    try:
        compile(source, "<s>", "exec")
        print("ok")
    except SyntaxError as error:
        print(error.msg, error.lineno)

try:
    raise ValueError(42)
except* Exception as e:
    count = 0
    for i in range(5):
        if i == 0:
            continue
        if i == 4:
            break
        count += 1
print(count, i)
