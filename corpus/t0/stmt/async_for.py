async def consume(items):
    async for first, *rest in items:
        if first:
            continue
        break
    else:
        return rest
