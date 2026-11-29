# 0210 — Parse and print bundled CSS with Lightning CSS

`Bun.build` needs stylesheet import conditions, token-aware URL rewriting, CSS Modules and minification. Resolving dependencies is the JavaScript linker's job: CSS inputs can come from virtual files and plugins, and a stylesheet referenced by HTML must share the same graph as one imported by JavaScript.

Use `lightningcss` in `vm` for stylesheet syntax, class scoping and printing. Enable its visitor feature for inspecting and replacing URLs. Do not enable its filesystem bundler, Node bindings or source map dependencies. A private `internal:transpiler` operation transfers the serializable CSS metadata using `serde_json`; neither the CSS AST nor Rust pointers cross into guest JavaScript.

This adds a parser dependency and may parse a stylesheet twice when its linked URLs change. In exchange we avoid maintaining a second CSS grammar, treating quoted CSS text as a dependency, or requiring a host Bun executable. File resolution, conditional import order, asset naming and emission remain under the same linker as the other loaders.
