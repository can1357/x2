# tier: 6
# features: sys_misc, sys, maxsize, version_info, argv, print, isinstance
# expect: stdout
import sys
print(sys.maxsize, sys.version_info >= (3, 14), isinstance(sys.argv, list))
