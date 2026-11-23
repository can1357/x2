def try_except(f):
    try:
        f()
    except ValueError:
        return 1
    except (TypeError, KeyError) as e:
        return e
    except Exception:
        raise
    else:
        return 2
    finally:
        f()


def try_finally(f, g):
    try:
        return f()
    finally:
        g()


def raise_forms(x):
    if x == 1:
        raise ValueError
    if x == 2:
        raise ValueError("x") from None
    raise


def with_statement(cm, f):
    with cm as v:
        f(v)
    with cm, cm as w:
        return w


def loop_with_try(seq):
    for x in seq:
        try:
            if x:
                continue
            break
        except Exception:
            pass
    return seq


def generator(n):
    for i in range(n):
        yield i
    x = yield
    yield from range(x)
    return 5
