# Cold import: The imports of PLB's coro-prime-sieve program.
# A cold-start row (corpus/tools/micro.py): each run is a fresh process.
import asyncio

print(asyncio.Queue.__name__, asyncio.FIRST_COMPLETED)
