// The runtime export paths of modules, enumerated the way target/bun-api/runtime.ts enumerates
// Bun's (the `runtime` paths of surface.json), so `cargo x bun-compat` compares like with like:
// each module is loaded with `import()`, its namespace walked to depth 4 (own keys; a class's
// prototype chain up to Object/Function.prototype, recorded under `<path>.prototype`;
// accessors recorded but not invoked). For `node:` modules the CommonJS object (`default`) is
// merged into the namespace, as runtime.ts does; `bun` is the `Bun` global.
//
// Usage: x2 bun_enum.mjs MODULE... — prints one JSON object per module:
// {"module", "loaded", "paths"} or {"module", "loaded": false, "error"}.

const STOP = new Set([Object.prototype, Function.prototype]);
const MAXD = 4;

function kindOf(v) {
    if (typeof v === "function") {
        const own = Object.getOwnPropertyNames(v.prototype ?? {}).filter(k => k !== "constructor");
        if (/^class\b/.test(Function.prototype.toString.call(v)) || (v.prototype && own.length) || /^[A-Z]/.test(v.name || "")) {
            return "class";
        }
        return "function";
    }
    return "other";
}

function enumerate(ns) {
    const paths = [];
    const walk = (path, v, depth, seen) => {
        if (v === null || (typeof v !== "object" && typeof v !== "function")) return;
        if (seen.has(v) || depth >= MAXD) return;
        seen = new Set(seen).add(v);
        for (const k of Reflect.ownKeys(v)) {
            if (typeof k === "symbol") continue;
            if (typeof v === "function" && ["length", "name", "prototype", "arguments", "caller"].includes(k)) continue;
            emit(path, v, k, depth, seen);
        }
        if (typeof v === "function" && kindOf(v) === "class" && v.prototype) {
            let p = v.prototype;
            const owner = path;
            while (p && !STOP.has(p)) {
                const ctor = Object.getOwnPropertyDescriptor(p, "constructor")?.value;
                const name = p === v.prototype ? path : ctor?.name || `${owner}.<base>`;
                for (const k of Reflect.ownKeys(p)) {
                    if (typeof k === "symbol" || k === "constructor") continue;
                    emit(`${name}.prototype`, p, k, MAXD, seen);
                }
                p = Object.getPrototypeOf(p);
            }
        }
    };
    const emit = (base, obj, k, depth, seen) => {
        const path = base ? `${base}.${k}` : k;
        const d = Object.getOwnPropertyDescriptor(obj, k);
        paths.push(path);
        if (d === undefined || d.get || d.set) return;
        walk(path, d.value, depth + 1, seen);
    };
    for (const k of Reflect.ownKeys(ns)) {
        if (typeof k === "symbol") continue;
        paths.push(k);
        let v;
        try {
            v = ns[k];
        } catch {
            continue;
        }
        walk(k, v, 1, new Set([ns]));
    }
    return paths;
}

for (const spec of process.argv.slice(2)) {
    let result;
    try {
        let ns;
        if (spec === "bun") {
            ns = globalThis.Bun;
            if (ns === undefined) throw new Error("Bun is not defined");
        } else {
            const loaded = await import(spec);
            ns =
                spec.startsWith("node:") && loaded.default
                    ? Object.assign(
                          Object.create(null),
                          loaded,
                          Object.fromEntries(
                              Reflect.ownKeys(loaded.default)
                                  .filter(k => typeof k === "string")
                                  .map(k => {
                                      try {
                                          return [k, loaded.default[k]];
                                      } catch {
                                          return [k, undefined];
                                      }
                                  }),
                          ),
                      )
                    : loaded;
        }
        result = { module: spec, loaded: true, paths: enumerate(ns) };
    } catch (error) {
        result = { module: spec, loaded: false, error: String(error?.message ?? error).slice(0, 200) };
    }
    console.log(JSON.stringify(result));
}
