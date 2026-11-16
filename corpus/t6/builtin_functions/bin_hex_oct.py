# tier: 6
# features: builtin_functions, builtins, bin_hex_oct, print, bin, oct, hex
# expect: stdout
for x in [0, -1, 2**100+1]:
    print(bin(x), oct(x), hex(x))
class Index:
    def __index__(self):
        return 17
print(bin(Index()), oct(Index()), hex(Index()))
