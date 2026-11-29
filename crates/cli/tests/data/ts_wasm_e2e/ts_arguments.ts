// RUN: %s

function collect(first = 100, ...rest: number[]) {
    const original = () => arguments;
    first = 20;
    const args = original();
    if (Array.isArray(args) || args.length !== 2 || !(1 in args)) throw new Error("arguments shape");
    return args["0"] + args[1] + rest[0];
}
const owner = { capture() { return () => arguments[0]; } };
if (collect(2, 10) !== 22 || owner.capture(42)() !== 42) throw new Error("arguments inputs");
