# tier: 2
# features: exceptions, mro
# expect: stdout
for cls in [KeyboardInterrupt, SystemExit, GeneratorExit, StopAsyncIteration,
            ModuleNotFoundError, RecursionError, UnicodeTranslateError, BrokenPipeError,
            ExceptionGroup, BaseExceptionGroup, EncodingWarning]:
    print(cls.__name__, [k.__name__ for k in cls.__mro__[1:-1]])
try:
    try:
        raise SystemExit(0)
    except Exception:
        print("not caught by Exception")
except BaseException as error:
    print("BaseException caught", type(error).__name__)
