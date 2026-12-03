# RUN: --gc-verify %s
# STDOUT: 42 53
import asyncio
import gc
import sys
import image


async def test(observe):
    frame = None

    def capture():
        nonlocal frame
        frame = sys._getframe(1)

    original = image.worker.__code__
    pending = image.start(capture if observe else None)
    if observe:
        assert frame.f_generator.cr_frame is frame
        frame.f_locals['keep'] = {'value': 42}
    # The replacement has the same first await, but needs a much larger
    # temporary window at its next one. Both bodies have the same endpoints.
    image.worker.__code__ = image.replacement.__code__
    try:
        gc.collect()
        image.resume()
        values = await pending
        return values[0]['value'] + values[-1]
    finally:
        image.worker.__code__ = original


async def main():
    print(await test(False), await test(True))


asyncio.run(main())
