# tier: 1
# features: strings, str
# expect: stdout
print("  a\t b\n c  ".split())
print(" a b c ".split(None, 1))
print("   ".split(), " a b ".split(None, 0))
