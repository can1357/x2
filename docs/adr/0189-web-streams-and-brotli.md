# 0189 — Web streams, Blob and Response in the TypeScript library; Brotli over libbrotli

## Context

- Bun's globals `ReadableStream` (with its readers, controllers and `type: "direct"`
  sources), `WritableStream`, `TransformStream`, the queuing strategies, `TextEncoderStream`,
  `TextDecoderStream`, `CompressionStream`, `DecompressionStream`, `Blob`, `File`, `Headers`,
  `FormData` and `Response` were missing (`docs/roadmap/bun-compat.md`, P4: "web streams
  globals"). `node:stream/web` and the future `Request`/`fetch` need the same classes and
  body machinery.
- The algorithms are promise-heavy specifications (WHATWG Streams, File API, Fetch) whose
  natural home is the self-hosted library: they call user code at every step and gain
  nothing from Rust apart from byte copying and searching, which `internal:buffer` already
  does natively.
- Bun's compression streams accept `brotli` and `zstd` besides the zlib formats. x2 had
  libz (`zlib`) and libzstd (`_zstd`, ADR 0086) but no Brotli.

## Decision

- **Library.** The classes live in `lib/ts/internal`: `webstreams/{readable,writable,
  transform,strategies,encoding,compression,util}.ts`, `blob.ts`, `mime-types.ts` (Bun's MIME
  tables) and `fetch/{headers,form-data,body,response}.ts`. `internal:web` re-exports them so
  the modules' cross-registrations (the blob factory of `ReadableStream.prototype.blob`, the
  FormData parser of `Blob.prototype.formData`, the body owners of `syncBytesOf`) exist before
  any class is used; the lazy globals take the classes from `internal:web`, and the compression
  streams from `internal:webstreams/compression`, which loads zlib only when used.
- **Internal records.** Each public object keeps one private field pointing at a plain record;
  the spec's abstract operations work on the records. `Request`, `node:stream/web` and
  `Bun.readableStreamTo*` use the exported operations (`readAllBytes`, `extractBody`,
  `cloneBody`, …) unchanged.
- **Network response bodies.** Until read, a fetch response stays in the paused HTTP
  `IncomingMessage`. Exposing `.body` or cloning installs its demand-driven web stream.
  Otherwise the first whole-body consumer collects the wire chunks and runs the same native
  content decoders on the joined bytes, without a stream or per-chunk transfer copies.
  The exchange delivers end and abort to either representation, including a late reader.
- **Blob storage.** A blob is a list of `(store, offset, length)` parts. Stores are immutable;
  `BytesStore` holds memory, and the `BlobStore` interface (`size`, `readSync`, `read`, and the
  optional BunFile operations `exists`/`stat`/`write`/`writer`/`unlink`) is what a file-backed
  store (`Bun.file`, roadmap P5 a) implements. Slicing, `new Blob([blob])`, FormData entries,
  multipart bodies and `structuredClone` share stores and never copy.
- **structuredClone.** `internal:clone`'s `registerHostCloner(fn)` lets a library class clone
  its instances at serialization: before a class instance is cloned as an ordinary object,
  the registered functions are asked for a clone. `Blob`/`File` use it.
- **Brotli.** `internal:brotli` (`crates/vm/src/js_runtime/brotli.rs`) declares libbrotli's
  encoder and decoder entry points by hand, as ADR 0049/0086 do for the other compression
  libraries, and exposes handle-based streaming (`createEncoder`, `setEncoderParameter`,
  `encode(enc, src, op)`, `createDecoder`, `setDecoderParameter`, `decode`, `decoderStatus`,
  `decoderError`, the versions), so `node:zlib`'s Brotli classes can use it unchanged with any
  `BROTLI_PARAM_*`. Each function carries a `NativeSig`. `crates/vm/build.rs` finds the
  library like libzstd: `X2_BROTLI_LIB_DIR`, then `pkg-config --variable=libdir
  libbrotlienc`, then Homebrew's prefixes on macOS (static archives preferred, checked with
  `lipo -archs`). It links `brotlienc`, `brotlidec`, `brotlicommon` and sets `cfg(x2_brotli)`;
  without the library the functions raise on use.

## Consequences

- Compressed bytes match Bun's for every format: Bun links the same libz, libzstd and
  libbrotli and uses their default parameters, as these streams do.
- The descriptor shapes Bun gives these classes (enumerable members, `Symbol.toStringTag`,
  aliased iterators) are installed with `Object.defineProperty` after each class; they take
  effect once class prototypes support `[[DefineOwnProperty]]` for accessors and symbol keys.
- `x2` gains a build-time dependency on libbrotli where it is available.
