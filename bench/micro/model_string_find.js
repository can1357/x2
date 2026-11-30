// pi restores a model from its "provider/id" selector by formatting each available model's
// selector and comparing it: a two-part template literal per model, nearly always unequal.
const N = 40;

const PROVIDERS = ["anthropic", "openai", "google", "openrouter", "vercel-ai-gateway", "groq", "together", "fireworks", "bedrock", "azure"];
const FAMILIES = ["claude-fable", "gpt", "gemini", "llama", "qwen", "deepseek-r", "mistral-large", "grok", "glm", "kimi-k"];

function models(count) {
    const out = [];
    for (let i = 0; i < count; i++) {
        const provider = PROVIDERS[i % PROVIDERS.length];
        const compat = i % 9 === 0 ? { openRouterRouting: { only: [PROVIDERS[i % 4]] } } : undefined;
        out.push({ provider, id: `${FAMILIES[(i >> 1) % FAMILIES.length]}-${1 + (i % 5)}.${i % 10}-${i}`, compat });
    }
    return out;
}

function formatModelString(model) {
    return `${model.provider}/${model.id}`;
}

function getUpstreamPin(model) {
    const compat = model.compat;
    if (!compat || typeof compat !== "object") return undefined;
    if (model.provider === "openrouter" && "openRouterRouting" in compat) {
        const only = compat.openRouterRouting.only;
        return only && only.length === 1 ? only[0] : undefined;
    }
    return undefined;
}

function formatModelStringWithRouting(model) {
    const selector = formatModelString(model);
    const upstream = getUpstreamPin(model);
    return upstream ? `${selector}@${upstream}` : selector;
}

function resolveExactModelIdentity(identity, available) {
    return available.find(model => formatModelStringWithRouting(model) === identity);
}

function main() {
    const available = models(6300);
    const wanted = [];
    for (let i = 0; i < 24; i++) {
        wanted.push(i % 6 === 5 ? `missing/model-${i}` : formatModelStringWithRouting(available[(i * 997) % available.length]));
    }
    let found = 0;
    let checksum = 0;
    for (let round = 0; round < N; round++) {
        for (const identity of wanted) {
            const model = resolveExactModelIdentity(identity, available);
            if (model) {
                found++;
                checksum += model.id.length;
            }
        }
    }
    console.log(found, checksum);
}

main();
