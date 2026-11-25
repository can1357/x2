# 0182 — One instruction codec crate for the JIT and WebAssembly

## Context

The backwards JIT emitters and forward Wasm assemblers need the same instruction encodings. Their listings also need to decode instructions that neither backend currently selects. Adding individual emitter/decoder cases made the set of printable instructions depend on the lowering code.

## Decision

`isa` owns the machine instruction forms, operands, CPU capability tokens, backwards buffers, single-instruction decoding and inline assembly text. Both architectures build on either host. The JIT retains register allocation, ABI assignments and executable memory; Wasm retains section layout and fixups. Neither codec depends on a VM or an executable memory allocator.

- `isa::x64::forms` provides Intel long-mode forms for the integer baseline, MMX, SSE through SSE4.1, AVX, FMA3, BMI1/2, POPCNT and LZCNT. The generator documents its exact CPUID filter. Regenerate the checked-in forms and encoder fixtures with `uv run crates/isa/src/x64/generate.py` (iced-x86 1.21.0, MIT). No Python is run during a build. x87, SSE4.2, AVX2 and AVX-512 are not assembler targets.
- `isa::arm64::a64` provides const constructors from Arm's 2026-09 AARCHMRS tables (`aarchmrs-instructions` and `aarchmrs-types`, BSD-3-Clause). The typed JIT helpers validate and select forms for base A64, FP, Advanced SIMD and CSSC. `arm64::encode!` checks diagram field widths; the typed `Emitter` branch methods check absolute labels for alignment and reach. Emitting bytes does not grant permission to execute optional extensions on the host.
- The in-tree x86-64 decoder covers the emitter profile, including forms the JIT does not currently select. Its opcode tables are checked in and regenerated alongside the encoder forms. Rust decodes operands into fixed storage and formats Intel listings without a native library, CMake, or a target C compiler. This is not a general-purpose disassembler: an unsupported instruction (for example, x87 or AVX-512), invalid encoding, or truncated prefix prints as one `.byte`; decoding resumes at the next byte.
- The in-tree A64 decoder covers the typed emitter and tested scalar FP, Advanced SIMD, CSSC and system forms, not every instruction available through the raw AARCHMRS constructors. It decodes fixed-width words to inline operands, resolves branches and literal addresses without formatting, and prints reserved or unsupported words as `.word`. On both architectures, listing metadata marks embedded constants even when their bits form a valid instruction.

## Verification

`cargo test -p isa` runs the system-assembler goldens, generated x86 form fixtures and cold-start allocation check. `cargo bench -p isa --bench isa` measures backwards encoding and full golden-corpus decoding, with and without text formatting. Heap-free here means encoding into a supplied slice and decoding/formatting one instruction, not allocating executable areas, constructing a complete listing string, or compiling a trace.
