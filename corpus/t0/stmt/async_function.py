async def fetch(value):
    result = await request(value)
    return result
async def other():
    return await fetch(1)
