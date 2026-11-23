const N = 40000;

function main() {
    const words = [];
    for (let i = 0; i < 25; i++) {
        words.push("alpha", "Beta", "gamma", "DELTA");
    }
    let t = 0;
    for (let k = 0; k < N; k++) {
        const line = words.join(" ");
        t += line.toUpperCase().split(" ").length + line.split("a").length - 1;
    }
    console.log(t);
}

main();
