# RUN: %s
import asyncio, loader

async def main():
    return await loader.load()

# STDOUT: 2
print(asyncio.run(main()))
