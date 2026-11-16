# tier: 6
# features: sys_misc, sys, stdout, print
# expect: stdout
import sys
print(sys.stdout.write("猫😀\n"))
print(sys.stdout.write(""))
