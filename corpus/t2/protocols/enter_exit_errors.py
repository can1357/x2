# tier: 2
# features: dunders, with, errors
# expect: stdout
class EnterFails:
    def __enter__(self):
        raise RuntimeError("enter failed")
    def __exit__(self, *args):
        print("exit should not run")

class ExitFails:
    def __enter__(self):
        return self
    def __exit__(self, kind, value, tb):
        print("exit sees", kind.__name__ if kind else None)
        raise LookupError("exit failed")

class NoExit:
    def __enter__(self):
        return 1

for factory in [EnterFails, ExitFails, NoExit, object]:
    try:
        with factory():
            print("body")
            raise ValueError("body failed")
    except Exception as error:
        context = error.__context__
        print(type(error).__name__, error, "context:", type(context).__name__ if context else None)
