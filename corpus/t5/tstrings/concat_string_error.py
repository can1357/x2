# tier: 5
# features: tstrings, pep750
# expect: stdout
template = t"x"
for side in [0, 1]:
 try:
  result = template + 'y' if side else 'y' + template
 except Exception as e: print(type(e).__name__)
