async def build(source, other):
    a = [x async for x in source if x]
    b = {x async for x in source for y in other if y}
    c = {x: await compute(x) async for x in source}
    d = (await compute(x) async for x in source)
    return [[y async for y in row] async for row in source]
