//! The ahead-of-time compiler driver: picks the arm64 or x86-64 backend for a validated
//! [`Module`] and renders the resulting [`CompiledArtifact`] as an assembly listing
//! (`x2 --wasm-dump=asm`).
//!
//! Both backends build on every host (like `isa`), so x86-64 code can
//! be generated and disassembled on Apple Silicon and vice versa; only the host's artifact is
//! ever executed.

pub mod arm64;
pub mod asm_arm64;
pub mod asm_x64;
pub mod vstack;
pub mod x64;

use core::fmt::Write as _;

use isa::Decoded;

use crate::types::{
    ArchFeatures, CompileError, CompiledArtifact, ExportKind, Module, TargetArch, ValidatedModule,
};

/// Whether the validated table index denotes a defined, unexported table. Its descriptor
/// can be read inline at each access: no embedder borrow or other instance can mutate it.
fn is_private_table(module: &Module, table_idx: u32) -> bool {
    table_idx as usize >= module.num_imported_tables()
        && !module
            .exports
            .iter()
            .any(|export| export.kind == ExportKind::Table && export.index == table_idx)
}

/// Multiplier, post-shift, and add correction for non-power-of-two unsigned division.
fn unsigned_magic(divisor: u64, bits: u32) -> (u64, u8, bool) {
    let shift = divisor.ilog2();
    let scale = 1u128 << (bits + shift);
    let d = u128::from(divisor);
    let (mut magic, rem) = (scale / d, scale % d);
    let add = d - rem >= 1u128 << shift;
    if add {
        magic = 2 * magic + u128::from(2 * rem >= d);
    }
    ((magic + 1) as u64, shift as u8, add)
}

/// Compiles `module` for `arch` using the extensions in `features`.
///
/// # Errors
/// [`CompileError::Unsupported`] when `features` belong to another architecture than `arch`,
/// otherwise whatever the backend reports.
pub fn compile_for_target(
    module: &Module,
    validated: &ValidatedModule,
    arch: TargetArch,
    features: ArchFeatures,
) -> Result<CompiledArtifact, CompileError> {
    if features.arch() != arch {
        return Err(CompileError::Unsupported {
            func: None,
            message: format!("{} features requested for a {arch} target", features.arch()).into(),
        });
    }
    let artifact = match arch {
        TargetArch::Arm64 => arm64::compile_module(module, validated, features)?,
        TargetArch::X64 => x64::compile_module(module, validated, features)?,
    };
    check_layout(module, &artifact)?;
    Ok(artifact)
}

/// Compiles `module` for the running CPU (its architecture and detected extensions).
///
/// # Errors
/// Whatever the host backend reports.
pub fn compile_host(module: &Module, validated: &ValidatedModule) -> Result<CompiledArtifact, CompileError> {
    compile_for_target(module, validated, TargetArch::host(), ArchFeatures::host())
}

/// Rejects an artifact whose tables do not describe `module` (a backend bug), so the runtime
/// never indexes past them or jumps outside the code.
fn check_layout(module: &Module, artifact: &CompiledArtifact) -> Result<(), CompileError> {
    let len = artifact.code.len();
    let funcs_ok = artifact.func_offsets.len() == module.funcs.len()
        && artifact.func_sizes.len() == module.funcs.len()
        && artifact
            .func_offsets
            .iter()
            .zip(&artifact.func_sizes)
            .all(|(&offset, &size)| offset.checked_add(size).is_some_and(|end| end <= len));
    let trampolines_ok = artifact.trampoline_offsets.len() == module.types.len()
        && artifact.trampoline_offsets.iter().all(|&offset| offset < len);
    if funcs_ok && trampolines_ok {
        Ok(())
    } else {
        Err(CompileError::Unsupported {
            func: None,
            message: "backend produced an inconsistent code layout".into(),
        })
    }
}

/// The assembly listing of `artifact` (compiled from `module`), with offsets relative to the
/// start of its code.
pub fn disassemble_artifact(module: &Module, artifact: &CompiledArtifact) -> String {
    disassemble_code(
        module,
        &artifact.code,
        &artifact.func_offsets,
        &artifact.func_sizes,
        &artifact.trampoline_offsets,
        artifact.arch,
        0,
    )
}

/// The assembly listing of a module's code laid out as a [`CompiledArtifact`] describes it:
/// every defined function (named by the `name` section, else `func_<index>`) and every export
/// trampoline. `origin` is the address `code[0]` executes at (`0` for an uncommitted
/// artifact); PC-relative targets are computed from it, offsets in the listing are relative
/// to `code`. Words or bytes the disassembler cannot decode print as `.word` / `.byte`.
pub fn disassemble_code(
    module: &Module,
    code: &[u8],
    func_offsets: &[usize],
    func_sizes: &[usize],
    trampoline_offsets: &[usize],
    arch: TargetArch,
    origin: u64,
) -> String {
    let num_imported = module.num_imported_funcs();
    let func_label = |defined: usize| {
        let func_idx = (num_imported + defined) as u32;
        module
            .func_name(func_idx)
            .map_or_else(|| format!("func_{func_idx}"), |name| format!("{name} (func {func_idx})"))
    };
    // Every region start, to bound trampolines (whose sizes the artifact does not record) and
    // to name call and branch targets.
    let mut starts: Vec<(usize, String)> = func_offsets
        .iter()
        .enumerate()
        .map(|(defined, &offset)| (offset, func_label(defined)))
        .chain(
            trampoline_offsets
                .iter()
                .enumerate()
                .map(|(type_idx, &offset)| (offset, format!("trampoline type {type_idx}"))),
        )
        .collect();
    starts.sort_by_key(|&(offset, _)| offset);
    let region_end = |offset: usize| {
        starts
            .iter()
            .map(|&(start, _)| start)
            .find(|&start| start > offset)
            .unwrap_or(code.len())
    };

    let mut out = String::new();
    let module_name = module.names.module_name.as_deref().unwrap_or("<unnamed>");
    let _ = writeln!(
        out,
        ";; wasm module {module_name}: {arch}, {} bytes, {} functions, {} trampolines",
        code.len(),
        func_offsets.len(),
        trampoline_offsets.len()
    );
    for (defined, (&offset, &size)) in func_offsets.iter().zip(func_sizes).enumerate() {
        let type_idx = module.funcs.get(defined).copied().unwrap_or(0);
        let signature = module
            .types
            .get(type_idx as usize)
            .map_or_else(String::new, ToString::to_string);
        let _ = writeln!(
            out,
            "\n;; {}: type {type_idx} {signature}, offset {offset:#x}, {size} bytes",
            func_label(defined)
        );
        let end = offset.saturating_add(size).min(code.len());
        render_region(&mut out, code, offset, end, arch, origin, &starts);
    }
    for (type_idx, &offset) in trampoline_offsets.iter().enumerate() {
        let signature = module
            .types
            .get(type_idx)
            .map_or_else(String::new, ToString::to_string);
        let end = region_end(offset);
        let _ = writeln!(
            out,
            "\n;; trampoline type {type_idx} {signature}, offset {offset:#x}, {} bytes",
            end.saturating_sub(offset)
        );
        render_region(&mut out, code, offset, end, arch, origin, &starts);
    }
    out
}

/// Appends one line per instruction of `code[start..end]`, naming targets that hit a region
/// start.
fn render_region(
    out: &mut String,
    code: &[u8],
    start: usize,
    end: usize,
    arch: TargetArch,
    origin: u64,
    starts: &[(usize, String)],
) {
    let mut at = start;
    while at < end {
        let pc = origin.wrapping_add(at as u64);
        let insn = decode(arch, &code[at..end], pc);
        let line = out.len();
        let _ = write!(out, "  {at:08x}  {}", insn.text);
        let target_name = insn.target.and_then(|target| {
            let offset = usize::try_from(target.wrapping_sub(origin)).ok()?;
            starts
                .iter()
                .find(|&&(start, _)| start == offset)
                .map(|(_, name)| name.as_str())
        });
        if let Some(name) = target_name {
            let pad = 50_usize.saturating_sub(out.len() - line).max(1);
            let _ = write!(out, "{:pad$}; {name}", "");
        }
        out.push('\n');
        at += insn.len.max(1);
    }
}

/// Decodes the `arch` instruction at the start of `code` (non-empty), executing at `pc`.
fn decode(arch: TargetArch, code: &[u8], pc: u64) -> Decoded {
    match arch {
        TargetArch::Arm64 => match code.first_chunk::<4>() {
            Some(word) => isa::arm64::decode(u32::from_le_bytes(*word), pc),
            None => Decoded::byte(code[0]),
        },
        TargetArch::X64 => isa::x64::decode(code, pc),
    }
}
