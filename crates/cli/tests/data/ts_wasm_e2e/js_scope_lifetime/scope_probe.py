import sys
def has(name):
    return name in sys._getframe(1).f_locals
