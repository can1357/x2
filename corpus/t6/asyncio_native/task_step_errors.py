# tier: 6
# features: asyncio
# expect: stdout
# Task steps ending in the step's own error handling (ADR 0121): a bad yield, a task awaiting
# itself, an exception leaving the coroutine after it caught and re-raised another, and
# SystemExit/KeyboardInterrupt leaving a task's step through the event loop.
import asyncio, types
@types.coroutine
def bad_yield():
    yield 'not a future'
async def bad():
    await bad_yield()
async def selfish():
    await asyncio.current_task()
async def chained():
    try:
        await asyncio.sleep(0)
        {}['missing']
    except KeyError as e:
        raise RuntimeError('wrapped') from e
async def quits(kind):
    await asyncio.sleep(0)
    raise kind('stop')
async def main():
    for coro in (bad(), selfish(), chained()):
        t = asyncio.create_task(coro)
        try:
            await t
        except Exception as e:
            print(type(e).__name__, str(e)[:40], type(e.__cause__).__name__)
for kind in (SystemExit, KeyboardInterrupt):
    asyncio.run(main())
    try:
        asyncio.run(quits(kind))
    except BaseException as e:
        print('escaped', type(e).__name__, e)
