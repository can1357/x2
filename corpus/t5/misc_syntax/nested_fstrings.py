# tier: 5
# features: misc_syntax, syntax
# expect: stdout
x = 'é😀'
print(f"outer {f"inner {x}"}")
print(f"{ {'a': 3}["a"] }")
