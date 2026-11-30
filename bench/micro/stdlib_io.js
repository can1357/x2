// Output and files: console.log, process.stdout.write, fs.readFileSync/writeFileSync/existsSync/statSync.
// The JavaScript counterparts of the library kernels in docs/roadmap/stdlib-in-rust.md (P0,
// "Library rows in the micro table"): one loop per operation, sized at about 8 ms under bun.
// The console kernels print their lines: the row's output is those lines and a summary.
const fs = require("fs");
const os = require("os");
const path = require("path");

const S60 = "ACGT".repeat(15);

function consoleLog(n) {
    for (let i = 0; i < n; i++) console.log(S60);
    return n;
}

function consoleLogTwoArgs(n) {
    for (let i = 0; i < n; i++) console.log(i, S60);
    return n;
}

function consoleLogFormat(n) {
    for (let i = 0; i < n; i++) console.log("%d: %s", i, S60);
    return n;
}

function stdoutWrite(n) {
    for (let i = 0; i < n; i++) process.stdout.write(S60 + "\n");
    return n;
}

function readFileSync61k(file, n) {
    let text = "";
    for (let i = 0; i < n; i++) text = fs.readFileSync(file, "utf8");
    return text.length;
}

function writeFileSync60(file, n) {
    for (let i = 0; i < n; i++) fs.writeFileSync(file, S60);
    return fs.statSync(file).size;
}

function existsSyncStatSync(file, n) {
    let size = 0;
    for (let i = 0; i < n; i++) {
        fs.existsSync(file);
        size = fs.statSync(file).size;
    }
    return size;
}

function main() {
    const file = path.join(os.tmpdir(), `x2_micro_stdlib_io_${process.pid}.txt`);
    fs.writeFileSync(file, (S60 + "\n").repeat(1000));
    const results = [
        consoleLog(4000),
        consoleLogTwoArgs(3200),
        consoleLogFormat(4000),
        stdoutWrite(4800),
        readFileSync61k(file, 500),
        writeFileSync60(file, 400),
        existsSyncStatSync(file, 4000),
    ];
    fs.unlinkSync(file);
    console.log(results.join(" "));
}

main();
