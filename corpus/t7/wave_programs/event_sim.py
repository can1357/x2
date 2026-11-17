# tier: 7
# features: programs, generators, simulation, heapq
# expect: stdout
"""A discrete-event simulation driven by generators and a priority queue."""
import heapq


class Sleep:
    def __init__(self, delay):
        self.delay = delay


class Acquire:
    def __init__(self, resource):
        self.resource = resource


class Release:
    def __init__(self, resource):
        self.resource = resource


class Resource:
    def __init__(self, name, capacity):
        self.name = name
        self.capacity = capacity
        self.users = 0
        self.waiting = []


class Simulator:
    def __init__(self):
        self.now = 0
        self.queue = []
        self.counter = 0
        self.log = []

    def schedule(self, delay, process, value=None):
        self.counter += 1
        heapq.heappush(self.queue, (self.now + delay, self.counter, process, value))

    def spawn(self, name, generator):
        self.schedule(0, (name, generator))

    def record(self, name, message):
        self.log.append(f"t={self.now:>3} {name:<8} {message}")

    def step(self, process, value):
        name, generator = process
        try:
            command = generator.send(value)
        except StopIteration as stop:
            self.record(name, f"finished -> {stop.value}")
            return
        if isinstance(command, Sleep):
            self.schedule(command.delay, process)
        elif isinstance(command, Acquire):
            resource = command.resource
            if resource.users < resource.capacity:
                resource.users += 1
                self.schedule(0, process, "granted")
            else:
                self.record(name, f"waits for {resource.name}")
                resource.waiting.append(process)
        elif isinstance(command, Release):
            resource = command.resource
            if resource.waiting:
                self.schedule(0, resource.waiting.pop(0), "granted after wait")
            else:
                resource.users -= 1
            self.schedule(0, process)
        else:
            raise TypeError(f"bad command {command!r}")

    def run(self, until=1000):
        while self.queue and self.queue[0][0] <= until:
            self.now, _, process, value = heapq.heappop(self.queue)
            self.step(process, value)


def customer(sim, name, counter, arrive, service):
    yield Sleep(arrive)
    sim.record(name, "arrives")
    status = yield Acquire(counter)
    sim.record(name, f"served ({status})")
    yield Sleep(service)
    yield Release(counter)
    sim.record(name, "leaves")
    return service


def ticker(sim, period, count):
    for i in range(count):
        yield Sleep(period)
        sim.record("ticker", f"tick {i}")
    return count


sim = Simulator()
counter = Resource("counter", 2)
for i, (arrive, service) in enumerate([(0, 5), (1, 3), (2, 4), (2, 1), (10, 2)]):
    sim.spawn(f"cust{i}", customer(sim, f"cust{i}", counter, arrive, service))
sim.spawn("ticker", ticker(sim, 4, 3))
sim.run()
print("\n".join(sim.log))
print("final time", sim.now, "users", counter.users, "queue", len(sim.queue))

bad = Simulator()
def broken():
    yield "not a command"
bad.spawn("broken", broken())
try:
    bad.run()
except TypeError as error:
    print("TypeError:", error)
