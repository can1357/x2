// URLs: new URL(...).searchParams.get.
// The JavaScript counterparts of the library kernels in docs/roadmap/stdlib-in-rust.md (P0,
// "Library rows in the micro table"): one loop per operation, sized at about 8 ms under bun.

function urlSearchParams(n) {
    let value = "";
    for (let i = 0; i < n; i++) value = new URL("http://localhost:8000/a/b?x=1&y=2#f").searchParams.get("x");
    return value;
}

function main() {
    console.log(urlSearchParams(45000));
}

main();
