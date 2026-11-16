async def gather(groups):
    result = [[item async for item in group] for group in groups]
    mapping = {key: [await transform(x) for x in values] async for key, values in source}
    sequence = [entry for group in [item async for item in source] for entry in group]
    return result, mapping, sequence
