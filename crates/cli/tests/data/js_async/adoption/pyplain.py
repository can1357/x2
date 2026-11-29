calls = 0
async def plain(v):
    global calls
    calls += 1
    return v
def get_calls():
    return calls
