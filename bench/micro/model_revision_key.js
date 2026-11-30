// pi's model resolver keys every model id by its revision spelling (`gpt-4.1` and `gpt-4-1`
// match): a lowercase and a global lookbehind/lookahead replace per id.
const N = 120;

const FAMILIES = ["claude-fable", "gpt", "Gemini", "llama", "Qwen", "deepseek-r", "mistral-large", "grok", "glm", "kimi-k"];
const TAILS = ["", "-mini", "-pro", "-preview-05-06", "-instruct", ":free", "-turbo", "-70b-instruct", "-v1.0", "-latest"];

function modelIds(count) {
    const ids = [];
    for (let i = 0; i < count; i++) {
        const major = 1 + (i % 5);
        const version = i % 4 === 3 ? `${major}` : `${major}.${(i >> 2) % 10}`;
        const org = i % 6 === 0 ? "openrouter/" : "";
        ids.push(`${org}${FAMILIES[i % FAMILIES.length]}-${version}${TAILS[(i >> 3) % TAILS.length]}`);
    }
    return ids;
}

function revisionSpellingKey(id) {
    return id.toLowerCase().replace(/(?<=\d)\.(?=\d)/g, "-");
}

function main() {
    const ids = modelIds(6300);
    let changed = 0;
    let length = 0;
    for (let round = 0; round < N; round++) {
        for (const id of ids) {
            const key = revisionSpellingKey(id);
            length += key.length;
            if (key !== id) changed++;
        }
    }
    console.log(changed, length);
}

main();
