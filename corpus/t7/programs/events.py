# tier: 7
# features: program, closures, classes, callbacks, exceptions
# expect: stdout
class Events:
    def __init__(self):
        self.handlers = {}

    def on(self, event, handler):
        self.handlers.setdefault(event, []).append(handler)
        def cancel():
            handlers = self.handlers[event]
            if handler in handlers:
                handlers.remove(handler)
        return cancel

    def emit(self, event, value):
        results = []
        for handler in tuple(self.handlers.get(event, ())):
            try:
                results.append(handler(value))
            except ValueError as error:
                results.append(type(error).__name__)
        return results

def accumulator(label):
    total = 0
    def receive(value):
        nonlocal total
        total += value
        return label, total
    return receive

bus = Events()
first = accumulator('first')
second = accumulator('second')
remove_first = bus.on('tick', first)
added = False

def mutate(value):
    global added
    remove_first()
    if not added:
        bus.on('tick', second)
        added = True
    return 'mutated', value

def reject(value):
    raise ValueError('rejected')

bus.on('tick', mutate)
remove_bad = bus.on('tick', reject)
print('empty', bus.emit('other', 1))
print('one', bus.emit('tick', 2))
remove_bad()
print('two', bus.emit('tick', 3))
remove_first()
print('three', bus.emit('tick', -1))
print('closure survives', first(4), second(0))
