# RUN: %s
# STDOUT: ../42.out

import asyncio
from js_tasks import fetch_value

async def main():
    results = await asyncio.gather(fetch_value(20), fetch_value(20))
    assert sum(results) == 42, results
    assert not hasattr(asyncio.Future, "then")
    return sum(results)

print(asyncio.run(main()))
