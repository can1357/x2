# tier: 7
# features: kernel, classes, inheritance, scheduler
# expect: stdout
class Packet:
    def __init__(self, identity, kind):
        self.identity = identity
        self.kind = kind
        self.datum = 0
        self.data = [0] * 4


class Task:
    def __init__(self, scheduler, identity, priority, packets):
        self.scheduler = scheduler
        self.identity = identity
        self.priority = priority
        self.packets = packets
        self.held = False
        self.waiting = bool(packets)
        scheduler.tasks[identity] = self

    def wait(self):
        self.waiting = True
        return self

    def hold(self):
        self.scheduler.holds += 1
        self.held = True
        return None

    def release(self, identity):
        task = self.scheduler.tasks[identity]
        task.held = False
        return task if task.priority > self.priority else self

    def queue(self, packet):
        target = self.scheduler.tasks[packet.identity]
        self.scheduler.queued += 1
        packet.identity = self.identity
        empty = not target.packets
        target.packets.append(packet)
        if empty and target.priority > self.priority:
            return target
        return self


class Idle(Task):
    def __init__(self, scheduler, count):
        super().__init__(scheduler, 0, 0, [])
        self.count = count
        self.control = 1

    def run(self, packet):
        self.count -= 1
        if self.count == 0:
            return self.hold()
        if self.control & 1:
            self.control = (self.control >> 1) ^ 0xD008
            return self.release(5)
        self.control >>= 1
        return self.release(4)


class Worker(Task):
    def __init__(self, scheduler):
        super().__init__(scheduler, 1, 1000, [Packet(1, 1), Packet(1, 1)])
        self.destination = 2
        self.count = 0

    def run(self, packet):
        if packet is None:
            return self.wait()
        self.destination = 5 - self.destination
        packet.identity = self.destination
        packet.datum = 0
        for i in range(4):
            self.count = self.count % 26 + 1
            packet.data[i] = self.count
        return self.queue(packet)


class Handler(Task):
    def __init__(self, scheduler, identity, device):
        super().__init__(scheduler, identity, identity * 1000,
                         [Packet(device, 0) for _ in range(3)])
        self.work = []
        self.devices = []

    def run(self, packet):
        if packet is not None:
            (self.work if packet.kind else self.devices).append(packet)
        if self.work:
            work = self.work[0]
            if work.datum >= 4:
                return self.queue(self.work.pop(0))
            if self.devices:
                device = self.devices.pop(0)
                device.datum = work.data[work.datum]
                work.datum += 1
                return self.queue(device)
        return self.wait()


class Device(Task):
    def __init__(self, scheduler, identity):
        super().__init__(scheduler, identity, identity * 1000, [])
        self.waiting = True
        self.pending = None

    def run(self, packet):
        if packet is not None:
            self.pending = packet
            return self.hold()
        if self.pending is None:
            return self.wait()
        packet = self.pending
        self.pending = None
        return self.queue(packet)


class Scheduler:
    def __init__(self):
        self.tasks = {}
        self.queued = self.holds = 0

    def run(self):
        current = self.tasks[5]
        while current is not None:
            if current.held or (current.waiting and not current.packets):
                current = self.tasks.get(current.identity - 1)
                continue
            packet = None
            if current.waiting:
                packet = current.packets.pop(0)
                current.waiting = False
            next_task = current.run(packet)
            current = next_task if next_task is not None else self.tasks.get(current.identity - 1)


def main():
    queued = holds = 0
    for _ in range(1):
        scheduler = Scheduler()
        Idle(scheduler, 61)
        Worker(scheduler)
        Handler(scheduler, 2, 4)
        Handler(scheduler, 3, 5)
        Device(scheduler, 4)
        Device(scheduler, 5)
        scheduler.run()
        queued += scheduler.queued
        holds += scheduler.holds
    print(queued)
    print(holds)


main()
