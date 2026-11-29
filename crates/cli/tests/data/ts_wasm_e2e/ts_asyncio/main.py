# RUN: %s

import asyncio
from js_tasks import fetch_value

async def main():
    results = await asyncio.gather(fetch_value(20), fetch_value(20))
    assert sum(results) == 42, results
    assert not hasattr(asyncio.Future, "then")
    return sum(results)

# STDOUT: 42
print(asyncio.run(main()))
