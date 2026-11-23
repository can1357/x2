"""Coroutine, async generator and cleanup interplay: exception tables, RESUME depth bits,
SEND/END_SEND loops and cold-block layout."""


async def await_in_try(f, g):
    try:
        x = await f()
    except ValueError:
        x = await g()
    finally:
        await g()
    return x


async def async_with_return(cm, f):
    async with cm as a:
        if a:
            return await f(a)
        async with cm:
            await f()
    return None


async def async_for_handlers(it, f):
    total = 0
    async for x in it:
        try:
            total += await f(x)
        except StopAsyncIteration:
            break
        finally:
            total += 1
    else:
        total = -1
    return total


async def async_gen(it):
    try:
        async for x in it:
            yield x
            try:
                yield await x
            finally:
                await x
    finally:
        yield None


def with_return_finally(cm, f):
    for x in f:
        with cm:
            try:
                if x:
                    return x
                continue
            finally:
                with cm:
                    f()
    return None


def comprehension_in_try(seq, f):
    try:
        a = [f(x) for x in seq if x]
        b = {x: [y for y in x] for x in seq}
    except TypeError as e:
        a = [e for _ in seq]
        b = None
    finally:
        c = {x for x in seq}
    return a, b, c


def yield_in_handlers(seq):
    for x in seq:
        try:
            yield x
        except GeneratorExit:
            raise
        except Exception as e:
            yield e
        else:
            try:
                yield from seq
            finally:
                yield None
