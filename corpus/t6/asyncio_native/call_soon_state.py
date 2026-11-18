# tier: 6
# features: asyncio
# expect: stdout
# The loop state `call_soon` reads, changed while tasks run: debug mode on and off, a new
# attribute in the loop's dict, `_ready` replaced by an exact deque and by a deque subclass
# whose `append` counts, a `call_soon` attribute put on the loop instance.
import asyncio, collections
counted = []
class Counting(collections.deque):
    def append(self, item):
        counted.append(type(item).__name__)
        super().append(item)
async def tick(i):
    await asyncio.sleep(0)
    return i
async def main():
    loop = asyncio.get_running_loop()
    total = 0
    for k in range(70):
        if k == 10:
            loop.set_debug(True)
        if k == 15:
            loop.set_debug(False)
        if k == 20:
            loop._extra = k
        if k == 30:
            loop._ready = collections.deque(loop._ready)
        if k == 40:
            loop._ready = Counting(loop._ready)
        if k == 50:
            loop._ready = collections.deque(loop._ready)
            original = loop.call_soon
            loop.call_soon = lambda *a, **k: counted.append('own') or original(*a, **k)
        if k == 60:
            del loop.call_soon
        total += sum(await asyncio.gather(*[tick(i) for i in range(10)]))
    return total
loop = asyncio.new_event_loop()
print(loop.run_until_complete(main()))
loop.close()
print(len(counted), sorted(set(counted)))
