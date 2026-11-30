// Bytes and encodings: Buffer base64, TextEncoder/TextDecoder, crypto MD5.
// The JavaScript counterparts of the library kernels in docs/roadmap/stdlib-in-rust.md (P0,
// "Library rows in the micro table"): one loop per operation, sized at about 8 ms under bun.
const crypto = require("crypto");

const S60 = "ACGT".repeat(15);

function bufferBase64(n) {
    let text = "";
    for (let i = 0; i < n; i++) text = Buffer.from(S60).toString("base64");
    return text.length;
}

function textEncoderDecoder(n) {
    const encoder = new TextEncoder();
    const decoder = new TextDecoder();
    let text = "";
    for (let i = 0; i < n; i++) text = decoder.decode(encoder.encode(S60));
    return text.length;
}

function cryptoMd5(n) {
    let digest = "";
    for (let i = 0; i < n; i++) digest = crypto.createHash("md5").update(S60).digest("hex");
    return digest;
}

function main() {
    console.log(bufferBase64(80000), textEncoderDecoder(130000), cryptoMd5(16000));
}

main();
