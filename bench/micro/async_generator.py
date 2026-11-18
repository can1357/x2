import asyncio
import sys

N = 1000

async def numbers():
    i = 2
    while True:
        yield i
        i += 1

async def sieve(source, prime):
    async for i in source:
        if i % prime:
            yield i

async def primes(n):
    source = numbers()
    total = 0
    for _ in range(n):
        prime = await source.__anext__()
        total += prime
        source = sieve(source, prime)
    return total

def main():
    sys.setrecursionlimit(5000)
    print(asyncio.run(primes(N)))

main()
