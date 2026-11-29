value = 3
__all__ = ['value']
def update():
    global value
    value = 7
    __all__.clear()
