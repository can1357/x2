# RUN: %s
import asyncio, loader

async def main():
    return await loader.load()

# STDOUT: True
print(asyncio.run(main()))
