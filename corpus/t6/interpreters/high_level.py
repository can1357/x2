# tier: 6
# features: py315, interpreters
# expect: stdout
from concurrent import interpreters


def square(value):
    return value * value


if __name__ == '__main__':
    main = interpreters.get_main()
    print(main, main.id, main.whence, main == interpreters.get_current(), main.is_running())
    interp = interpreters.create()
    print(repr(interp).startswith('Interpreter('), interp.whence, interp.is_running())
    print(interp in interpreters.list_all(), len(interpreters.list_all()))
    print(interpreters.Interpreter(interp.id) is interp)
    queue = interpreters.create_queue()
    interp.prepare_main(q=queue, base=10, label='sub')
    interp.exec('q.put(base * 2)\nq.put((label, base))')
    print(queue.get(), queue.get(), queue.empty(), queue.qsize())
    print(interp.call(square, 12))
    print(interp.call(divmod, 17, 5))
    print(interp.call(sorted, [3, 1, 2]))
    try:
        interp.exec('raise RuntimeError("inside")')
    except interpreters.ExecutionFailed as exc:
        print(type(exc).__name__, exc.excinfo.type.__name__, exc.excinfo.msg)
        print(str(exc).splitlines()[0])
        print(str(exc).splitlines()[-1])
    try:
        interp.call(square, 'x')
    except interpreters.ExecutionFailed as exc:
        print(exc.excinfo.formatted)
    try:
        interp.prepare_main(bad=[1])
    except interpreters.NotShareableError as exc:
        print('NotShareableError', exc)
    print(interpreters.is_shareable(1), interpreters.is_shareable([1]), interpreters.is_shareable(queue))
    back = interpreters.create_queue()
    interp.prepare_main(back=back)
    interp.exec('import _interpreters\nback.put(_interpreters.get_current()[0] != 0)\nback.put(q.qsize())')
    print(back.get(), back.get())
    try:
        queue.get_nowait()
    except interpreters.QueueEmpty as exc:
        print('QueueEmpty', type(exc).__mro__[1].__name__)
    interp.close()
    print(interp in interpreters.list_all())
    try:
        interp.exec('pass')
    except interpreters.InterpreterNotFoundError as exc:
        print('InterpreterNotFoundError', type(exc).__mro__[1].__name__)
