function Thing(s) {
    this.input = s;
    this.input = { value: s };
}

let total = 0;
for (let i = 0; i < 512; i++) {
    total += new Thing('abc').input.value.length;
}
console.log(total);
