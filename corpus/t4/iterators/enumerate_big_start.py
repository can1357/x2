# tier: 4
# features: iterators
# expect: stdout
print(list(enumerate('é𝄞', 2**80)))
print(list(enumerate([], -3)))
