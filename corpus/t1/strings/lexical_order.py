# tier: 1
# features: strings, str
# expect: stdout
print("Z" < "a", "é" > "z", "😀" > "中")
print("ab" < "aba", "é" == "é", "" < "a")
