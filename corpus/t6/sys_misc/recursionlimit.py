# tier: 6
# features: sys_misc, sys, getrecursionlimit, setrecursionlimit, print, type
# expect: stdout
import sys
old = sys.getrecursionlimit()
sys.setrecursionlimit(100)
print(sys.getrecursionlimit())
def recurse(n):
    if n == 0:
        return 0
    return 1 + recurse(n-1)
print(recurse(5))
try:
    recurse(200)
except RecursionError as e:
    print(type(e).__name__)
sys.setrecursionlimit(old)
print(sys.getrecursionlimit() == old)
