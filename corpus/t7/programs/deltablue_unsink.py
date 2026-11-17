# tier: 7
# features: kernel, classes, inheritance, constraints, jit, gc
# expect: stdout
# DeltaBlue at a size whose side traces start from exits with sunk iterators: under
# --gc-stress --jit on, a side-trace head that materialises them must publish its frame before
# allocating (x2-w10 crashed in the collector's frame walk).
REQUIRED = 0
PREFERRED = 2
NORMAL = 3
WEAK = 5


class Variable:
    def __init__(self, value=0):
        self.value = value
        self.constraints = []
        self.determined_by = None
        self.mark = 0
        self.walk_strength = WEAK + 1
        self.stay = True


class Constraint:
    def __init__(self, planner, strength, variables):
        self.planner = planner
        self.strength = strength
        self.variables = variables
        self.output = None
        for variable in variables:
            variable.constraints.append(self)
        planner.add(self)

    def inputs(self):
        return [v for v in self.variables if v is not self.output]

    def choose(self, mark):
        self.output = None
        for variable in self.variables[:self.arity]:
            if variable.mark != mark and variable.walk_strength > self.strength:
                if self.output is None or variable.walk_strength > self.output.walk_strength:
                    self.output = variable

    def recalculate(self):
        inputs = self.inputs()
        self.output.walk_strength = max([self.strength] + [v.walk_strength for v in inputs])
        self.output.stay = not isinstance(self, Edit) and all(v.stay for v in inputs)
        if self.output.stay:
            self.execute()

    def satisfy(self, mark):
        self.choose(mark)
        if self.output is None:
            if self.strength == REQUIRED:
                raise RuntimeError('required constraint unsatisfied')
            return None
        for variable in self.inputs():
            variable.mark = mark
        overridden = self.output.determined_by
        if overridden is not None:
            overridden.output = None
        self.output.determined_by = self
        pending = [self]
        while pending:
            constraint = pending.pop()
            if constraint.output.mark == mark:
                raise RuntimeError('constraint cycle')
            constraint.recalculate()
            pending.extend(self.planner.consumers(constraint.output))
        self.output.mark = mark
        return overridden


class Stay(Constraint):
    arity = 1

    def __init__(self, planner, variable, strength=NORMAL):
        super().__init__(planner, strength, [variable])

    def execute(self):
        return None


class Edit(Stay):
    def __init__(self, planner, variable):
        super().__init__(planner, variable, PREFERRED)


class Equality(Constraint):
    arity = 2

    def __init__(self, planner, a, b):
        super().__init__(planner, REQUIRED, [a, b])

    def execute(self):
        a, b = self.variables
        self.output.value = b.value if self.output is a else a.value


class Scale(Constraint):
    arity = 2

    def __init__(self, planner, source, destination, scale, offset):
        super().__init__(planner, REQUIRED, [source, destination, scale, offset])

    def execute(self):
        source, destination, scale, offset = self.variables
        if self.output is destination:
            destination.value = source.value * scale.value + offset.value
        else:
            source.value = (destination.value - offset.value) / scale.value


class Planner:
    def __init__(self):
        self.mark = 0

    def consumers(self, variable):
        return [c for c in variable.constraints if c is not variable.determined_by and c.output is not None]

    def add(self, constraint):
        self.mark += 1
        overridden = constraint.satisfy(self.mark)
        while overridden is not None:
            overridden = overridden.satisfy(self.mark)

    def plan(self, sources):
        self.mark += 1
        mark = self.mark
        pending = sources[:]
        plan = []
        while pending:
            constraint = pending.pop(0)
            output = constraint.output
            if output.mark != mark and all(v.mark == mark or v.stay or v.determined_by is None for v in constraint.inputs()):
                plan.append(constraint)
                output.mark = mark
                pending.extend(self.consumers(output))
        return plan


def chain(length):
    planner = Planner()
    variables = [Variable() for _ in range(length + 1)]
    for a, b in zip(variables, variables[1:]):
        Equality(planner, a, b)
    Stay(planner, variables[-1], WEAK)
    edit = Edit(planner, variables[0])
    plan = planner.plan([edit])
    total = 0
    for value in range(40):
        variables[0].value = value
        for constraint in plan:
            constraint.execute()
        total += variables[-1].value
    return total


def projection(length):
    planner = Planner()
    scale, offset = Variable(10), Variable(1000)
    Stay(planner, scale)
    Stay(planner, offset)
    sources = [Variable(i) for i in range(length)]
    destinations = [Variable() for _ in sources]
    for source, destination in zip(sources, destinations):
        Stay(planner, source)
        Scale(planner, source, destination, scale, offset)
    edit = Edit(planner, scale)
    plan = planner.plan([edit])
    for value in range(2, 12):
        scale.value = value
        for constraint in plan:
            constraint.execute()
    return sum(v.value for v in destinations)


def main():
    checksum = 0
    for _ in range(60):
        checksum += chain(40) + projection(40)
    print(checksum)


main()
