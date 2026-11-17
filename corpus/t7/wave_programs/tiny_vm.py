# tier: 7
# features: programs, interpreter, classes, exceptions
# expect: stdout
"""A stack-based virtual machine with an assembler, calls and error reporting."""


class VMError(Exception):
    def __init__(self, message, pc):
        super().__init__(f"{message} (pc={pc})")
        self.pc = pc


def assemble(text):
    program, labels, pending = [], {}, []
    for raw in text.strip().splitlines():
        line = raw.split(";")[0].strip()
        if not line:
            continue
        if line.endswith(":"):
            labels[line[:-1]] = len(program)
            continue
        op, *args = line.split()
        program.append([op.upper(), *args])
    for instr in program:
        if instr[0] in ("JMP", "JZ", "CALL") and len(instr) > 1:
            if instr[1] not in labels:
                raise ValueError(f"undefined label {instr[1]!r}")
            instr[1] = labels[instr[1]]
        elif len(instr) > 1:
            instr[1] = int(instr[1])
    return [tuple(i) for i in program]


class VM:
    def __init__(self, program, limit=10_000):
        self.program = program
        self.stack = []
        self.frames = []
        self.output = []
        self.limit = limit

    def pop(self, pc):
        if not self.stack:
            raise VMError("stack underflow", pc)
        return self.stack.pop()

    def run(self):
        pc = steps = 0
        binary = {"ADD": lambda a, b: a + b, "SUB": lambda a, b: a - b, "MUL": lambda a, b: a * b,
                  "DIV": lambda a, b: a // b, "MOD": lambda a, b: a % b, "LT": lambda a, b: int(a < b),
                  "EQ": lambda a, b: int(a == b)}
        while pc < len(self.program):
            steps += 1
            if steps > self.limit:
                raise VMError("step limit exceeded", pc)
            op, *args = self.program[pc]
            pc += 1
            if op == "PUSH":
                self.stack.append(args[0])
            elif op in binary:
                b, a = self.pop(pc - 1), self.pop(pc - 1)
                try:
                    self.stack.append(binary[op](a, b))
                except ZeroDivisionError:
                    raise VMError("division by zero", pc - 1) from None
            elif op == "DUP":
                value = self.pop(pc - 1)
                self.stack += [value, value]
            elif op == "SWAP":
                b, a = self.pop(pc - 1), self.pop(pc - 1)
                self.stack += [b, a]
            elif op == "DROP":
                self.pop(pc - 1)
            elif op == "JMP":
                pc = args[0]
            elif op == "JZ":
                if self.pop(pc - 1) == 0:
                    pc = args[0]
            elif op == "CALL":
                self.frames.append(pc)
                pc = args[0]
            elif op == "RET":
                if not self.frames:
                    raise VMError("return outside call", pc - 1)
                pc = self.frames.pop()
            elif op == "PRINT":
                self.output.append(self.pop(pc - 1))
            elif op == "HALT":
                break
            else:
                raise VMError(f"unknown opcode {op}", pc - 1)
        return self.output, steps


FACTORIAL = """
    push 10
    call fact
    print
    push 7
    call fact
    print
    halt
fact:            ; n -> n!
    dup
    push 2
    lt
    jz recurse
    drop
    push 1
    ret
recurse:
    dup
    push 1
    sub
    call fact
    mul
    ret
"""

COUNTDOWN = """
    push 5
loop:
    dup
    print
    push 1
    sub
    dup
    jz done
    jmp loop
done:
    halt
"""

for name, source in [("factorial", FACTORIAL), ("countdown", COUNTDOWN)]:
    output, steps = VM(assemble(source)).run()
    print(name, output, steps)

errors = ["push 1\npush 0\ndiv", "add", "ret", "loop:\njmp loop", "frob", "jmp nowhere", "push x"]
for source in errors:
    try:
        VM(assemble(source), limit=100).run()
    except VMError as error:
        print("VMError:", error, error.pc)
    except ValueError as error:
        print("ValueError:", error)
