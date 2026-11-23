"""Exception tables: nested handlers, lasti, cleanup blocks and cold code."""


def nested_try(f, g):
    try:
        try:
            f()
        except ValueError:
            g()
        finally:
            f()
    except Exception as e:
        try:
            g(e)
        except TypeError:
            raise e
    return f


def with_in_try(cm, f):
    try:
        with cm as a:
            with cm as b:
                f(a, b)
    except OSError:
        return None
    finally:
        f()
    return cm


def loop_handlers(seq, f):
    total = 0
    for x in seq:
        try:
            total += f(x)
        except ValueError:
            continue
        except KeyError:
            break
        finally:
            total += 1
    else:
        total = -1
    while total:
        try:
            return f(total)
        except Exception:
            total -= 1
    return total


def handler_falls_through(f):
    try:
        x = f()
    except Exception:
        x = None
    if x is None:
        return 0
    return x


def return_in_finally_loop(seq):
    for x in seq:
        try:
            if x:
                return x
        finally:
            print(x)
    return None


def reraise_in_handler(f):
    try:
        f()
    except ValueError as e:
        f(e)
        raise
    except:
        return 1


def documented(x):
    """The docstring stays co_consts[0]."""
    y = 1 + 2
    if x:
        return "unused" * 0 if False else y
    return (1, 2, 3)


def documented_only():
    """Only a docstring."""


def first_const_unused(x):
    if 0:
        return "dead"
    return x
