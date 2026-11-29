# RUN: %s
# STDOUT: main.py.out
import asyncio, loader

async def main():
    return await loader.load()

print(asyncio.run(main()))
