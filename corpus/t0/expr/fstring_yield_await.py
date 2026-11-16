def generator():
    yield f'{(yield value)}'
async def function():
    return f'{await compute()}'
result = generator
