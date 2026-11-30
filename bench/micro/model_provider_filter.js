// pi's model registry filters its catalog by provider through a closure that memoizes each
// provider's verdict in a Map: a Map probe, a field read and a call per model.
const N = 150;

const PROVIDERS = ["anthropic", "openai", "google", "openrouter", "vercel-ai-gateway", "groq", "together", "fireworks", "bedrock", "azure"];
const KINDS = [undefined, undefined, undefined, "embedding", undefined, "image"];

function modelKind(model) {
    return model.kind ?? "chat";
}

class ModelRegistry {
    #models;
    #authenticated;
    #hasFullSnapshot = true;

    constructor(models, authenticated) {
        this.#models = models;
        this.#authenticated = authenticated;
    }

    #createProviderAvailabilityCheck() {
        const authenticated = this.#authenticated;
        return provider => authenticated.has(provider);
    }

    getAvailableForProviders(providers, kind = "chat") {
        const requested = new Set([...providers].map(provider => provider.trim().toLowerCase()).filter(Boolean));
        const isProviderAvailable = this.#createProviderAvailabilityCheck();
        if (!this.#hasFullSnapshot) return [];
        const listed = new Map();
        return this.#models.filter(model => {
            let keep = listed.get(model.provider);
            if (keep === undefined) {
                keep = requested.has(model.provider.toLowerCase()) && isProviderAvailable(model.provider);
                listed.set(model.provider, keep);
            }
            return keep && (kind === "all" || modelKind(model) === kind);
        });
    }
}

function main() {
    const models = [];
    for (let i = 0; i < 6300; i++) {
        models.push({ provider: PROVIDERS[(i * 7) % PROVIDERS.length], id: `model-${i}`, kind: KINDS[i % KINDS.length] });
    }
    const registry = new ModelRegistry(models, new Set(PROVIDERS.slice(0, 8)));
    const scopes = [new Set(PROVIDERS), new Set(["anthropic"]), new Set(["openai", "groq", "azure"]), new Set(PROVIDERS.slice(3))];
    let kept = 0;
    for (let round = 0; round < N; round++) {
        for (const scope of scopes) {
            kept += registry.getAvailableForProviders(scope).length;
        }
        kept += registry.getAvailableForProviders(scopes[0], "all").length;
    }
    console.log(kept);
}

main();
