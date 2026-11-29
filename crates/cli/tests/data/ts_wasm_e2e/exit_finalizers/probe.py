import atexit
class Live:
    def __del__(self): print('del')
live = Live()
atexit.register(lambda: print('atexit', end=''))
