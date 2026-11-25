//! One step of the native stack walk: from a frame's registers to its caller's.
//!
//! - **JIT code**: the jit crate's rule for its frame layouts (`jit::crash::Place::caller`):
//!   x86-64 trace code may use `rbp` as a register and baseline code keeps the driver's.
//! - **Image code on Linux**: the image's DWARF call-frame information (`.eh_frame`, found
//!   through `.eh_frame_hdr`), since x86-64 release builds keep no frame pointers. Only the
//!   canonical frame address and the return-address and frame-pointer rules are evaluated; an
//!   expression rule (PLT stubs, signal trampolines) ends that step.
//! - **Otherwise** (macOS, where both Apple ABIs keep frame records; Linux code without CFI):
//!   the frame record, `[fp]` the caller's record and `[fp + 8]` the return address.
//!
//! The innermost frame gets two more chances before its frame record: a pc that cannot be
//! read (a call through a bad pointer) returns to `lr` on arm64 and to `[sp]` on x86-64, and an
//! arm64 function interrupted before it saved its link register (a leaf, a prologue) returns to
//! `lr` with the frame record still its caller's.
//!
//! Every step must move up the stack (`sp` grows, the innermost frame's may stay) and stay
//! below the stack's base; memory is read through [`memory`], so a corrupt chain ends the walk.

use jit::crash::Snapshot;

use super::images;
use super::memory;

/// The address bits of a return address: arm64 pointer authentication signs the rest.
const ADDRESS_MASK: u64 = 0x0000_ffff_ffff_ffff;

/// The registers a step reads and produces.
#[derive(Clone, Copy, Debug)]
pub struct Regs {
    /// The program counter (a return address above the innermost frame).
    pub pc: u64,
    /// The stack pointer.
    pub sp: u64,
    /// The frame pointer (x29 / rbp).
    pub fp: u64,
    /// arm64's link register, known in the innermost frame only.
    pub lr: Option<u64>,
}

/// Steps from frame to frame of one stack.
pub struct Unwinder<'a> {
    /// The JIT's code, whose frames its own rule unwinds.
    jit: Option<&'a Snapshot>,
    /// The stack's base: no frame lies at or above it.
    limit: u64,
    /// The CFI evaluator's state, kept across steps.
    #[cfg(target_os = "linux")]
    cfi: cfi::Cfi,
}

impl<'a> Unwinder<'a> {
    /// An unwinder for a stack below `limit`, with the JIT's code in `jit`.
    #[cfg_attr(
        not(target_os = "linux"),
        expect(clippy::missing_const_for_fn, reason = "Linux sets up its CFI state")
    )]
    pub fn new(jit: Option<&'a Snapshot>, limit: u64) -> Self {
        Self {
            jit,
            limit,
            #[cfg(target_os = "linux")]
            cfi: cfi::Cfi::new(),
        }
    }

    /// The caller of the frame running at `regs` (the interrupted frame when `innermost`), or
    /// `None` when the walk ends there.
    pub fn step(&self, regs: &Regs, innermost: bool) -> Option<Regs> {
        let lookup = if innermost {
            regs.pc
        } else {
            regs.pc.wrapping_sub(1)
        };
        let next = if let Some(place) = self.jit.and_then(|jit| jit.find(lookup)) {
            place
                .caller(
                    regs.sp,
                    regs.fp,
                    regs.lr.unwrap_or_default(),
                    innermost,
                    &memory::word,
                )
                .map(|caller| Regs {
                    pc: caller.pc,
                    sp: caller.sp,
                    fp: caller.fp,
                    lr: None,
                })
        } else {
            #[cfg(target_os = "linux")]
            let cfi = self.cfi.step(regs, lookup);
            #[cfg(not(target_os = "linux"))]
            let cfi = None;
            cfi.or_else(|| self.image_step(regs, innermost))
        }?;
        let moved_up = next.sp > regs.sp || (innermost && next.sp == regs.sp);
        (next.pc != 0 && moved_up && next.sp <= self.limit).then_some(Regs {
            pc: next.pc & ADDRESS_MASK,
            ..next
        })
    }

    /// The caller of code without CFI (or of a pc in nothing known).
    fn image_step(&self, regs: &Regs, innermost: bool) -> Option<Regs> {
        if innermost {
            if !memory::readable(regs.pc, 1) {
                return bad_pc_caller(regs);
            }
            if let Some(next) = leaf_caller(regs, self.jit) {
                return Some(next);
            }
        }
        self.frame_record(regs)
    }

    /// The caller by the frame record at `fp`.
    fn frame_record(&self, regs: &Regs) -> Option<Regs> {
        let fp = regs.fp;
        if fp < regs.sp || fp >= self.limit || !fp.is_multiple_of(8) {
            return None;
        }
        Some(Regs {
            pc: memory::word(fp.wrapping_add(8))?,
            sp: fp.wrapping_add(16),
            fp: memory::word(fp)?,
            lr: None,
        })
    }
}

/// The caller of a frame that jumped to an unreadable address: the call left its return
/// address in `lr` (arm64) or at `[sp]` (x86-64).
fn bad_pc_caller(regs: &Regs) -> Option<Regs> {
    cfg_select! {
        target_arch = "aarch64" => Some(Regs { pc: regs.lr?, lr: None, ..*regs }),
        _ => Some(Regs {
            pc: memory::word(regs.sp)?,
            sp: regs.sp.wrapping_add(8),
            fp: regs.fp,
            lr: None,
        }),
    }
}

/// The caller of an arm64 leaf (or a function in its prologue): `lr`, when the frame record at
/// `fp` does not hold it and it lies in another function than the pc.
fn leaf_caller(regs: &Regs, jit: Option<&Snapshot>) -> Option<Regs> {
    let lr = regs.lr.filter(|&lr| lr != 0)?;
    if memory::word(regs.fp.wrapping_add(8)) == Some(lr) {
        return None;
    }
    let caller = function_start(lr.wrapping_sub(1), jit)?;
    (function_start(regs.pc, jit) != Some(caller)).then_some(Regs {
        pc: lr,
        lr: None,
        ..*regs
    })
}

/// The start of the named function (JIT region) `pc` lies in.
fn function_start(pc: u64, jit: Option<&Snapshot>) -> Option<u64> {
    if let Some(place) = jit.and_then(|jit| jit.find(pc)) {
        return Some(place.region.start);
    }
    images::symbolize(pc)
        .filter(|symbol| symbol.name.is_some())
        .map(|symbol| pc - symbol.offset)
}

/// DWARF call-frame information of the loaded images (Linux).
#[cfg(target_os = "linux")]
mod cfi {
    use core::cell::RefCell;
    use core::ffi::{c_int, c_void};

    use gimli::{
        BaseAddresses, CfaRule, EhFrame, EhFrameHdr, NativeEndian, Pointer, Register,
        RegisterRule, UnwindContext, UnwindSection as _,
    };

    use super::super::memory;
    use super::Regs;

    /// The DWARF numbers of the stack pointer, frame pointer and return address.
    #[cfg(target_arch = "x86_64")]
    const SP: Register = gimli::X86_64::RSP;
    #[cfg(target_arch = "x86_64")]
    const FP: Register = gimli::X86_64::RBP;
    #[cfg(target_arch = "x86_64")]
    const RA: Register = gimli::X86_64::RA;
    #[cfg(target_arch = "aarch64")]
    const SP: Register = gimli::AArch64::SP;
    #[cfg(target_arch = "aarch64")]
    const FP: Register = gimli::AArch64::X29;
    #[cfg(target_arch = "aarch64")]
    const RA: Register = gimli::AArch64::X30;

    /// Loadable segments of one image kept for finding `.eh_frame`'s end.
    const MAX_SEGMENTS: usize = 16;

    /// The evaluator's state.
    pub struct Cfi {
        context: RefCell<UnwindContext<usize>>,
    }

    /// Where an image's unwind sections lie.
    struct Sections {
        /// `.eh_frame_hdr`: its address and bytes.
        hdr: (u64, u64),
        /// The image's loaded segments: start and end.
        segments: [(u64, u64); MAX_SEGMENTS],
        /// How many of `segments` are filled.
        count: usize,
    }

    /// [`sections`]' search state, passed through `dl_iterate_phdr`.
    struct Search {
        pc: u64,
        found: Option<Sections>,
    }

    impl Cfi {
        pub fn new() -> Self {
            Self {
                context: RefCell::new(UnwindContext::new()),
            }
        }

        /// The caller of the image code at `lookup` (the pc, or a return address minus one)
        /// running with `regs`, by its CFI; `None` without CFI or for a rule this does not
        /// evaluate.
        pub fn step(&self, regs: &Regs, lookup: u64) -> Option<Regs> {
            let sections = sections(lookup)?;
            // SAFETY: the header lies in a loaded segment of an image that stays loaded while
            // the crash is reported (an image unloaded meanwhile is a race the report loses).
            let hdr = unsafe { section(sections.hdr) };
            let bases = BaseAddresses::default().set_eh_frame_hdr(sections.hdr.0);
            let parsed = EhFrameHdr::new(hdr, NativeEndian).parse(&bases, 8).ok()?;
            let Pointer::Direct(frame) = parsed.eh_frame_ptr() else {
                return None;
            };
            let end = sections.segments[..sections.count]
                .iter()
                .find(|&&(start, end)| (start..end).contains(&frame))?
                .1;
            // SAFETY: as above: `.eh_frame` runs at most to the end of its loaded segment.
            let frame_bytes = unsafe { section((frame, end - frame)) };
            let eh_frame = EhFrame::new(frame_bytes, NativeEndian);
            let bases = bases.set_eh_frame(frame);
            let mut context = self.context.borrow_mut();
            let row = parsed
                .table()?
                .unwind_info_for_address(
                    &eh_frame,
                    &bases,
                    &mut context,
                    lookup,
                    EhFrame::cie_from_offset,
                )
                .ok()?;
            let register = |register: Register| match register {
                SP => Some(regs.sp),
                FP => Some(regs.fp),
                #[cfg(target_arch = "aarch64")]
                RA => regs.lr,
                _ => None,
            };
            let cfa = match *row.cfa() {
                CfaRule::RegisterAndOffset { register: base, offset } => {
                    register(base)?.checked_add_signed(offset)?
                }
                CfaRule::Expression(_) => return None,
            };
            let restore = |rule: Option<RegisterRule<usize>>, current: Option<u64>| match rule {
                Some(RegisterRule::Offset(offset)) => memory::word(cfa.checked_add_signed(offset)?),
                Some(RegisterRule::ValOffset(offset)) => cfa.checked_add_signed(offset),
                Some(RegisterRule::SameValue) | None => current,
                Some(RegisterRule::Register(other)) => register(other),
                _ => None,
            };
            let pc = restore(row.register(RA), register(RA))?;
            let fp = restore(row.register(FP), Some(regs.fp)).unwrap_or_default();
            Some(Regs {
                pc,
                sp: cfa,
                fp,
                lr: None,
            })
        }
    }

    /// `[address, address + len)` of a loaded image as a slice.
    ///
    /// # Safety
    /// The range lies in loaded segments of an image that stays loaded.
    const unsafe fn section((address, len): (u64, u64)) -> &'static [u8] {
        // SAFETY: caller contract.
        unsafe {
            core::slice::from_raw_parts(
                core::ptr::with_exposed_provenance(address as usize),
                len as usize,
            )
        }
    }

    /// The unwind sections of the image `pc` lies in.
    fn sections(pc: u64) -> Option<Sections> {
        let mut search = Search { pc, found: None };
        // SAFETY: the callback receives the search only for the duration of the call.
        unsafe { libc::dl_iterate_phdr(Some(visit), (&raw mut search).cast()) };
        search.found
    }

    /// `dl_iterate_phdr`'s callback: records the image holding the searched pc.
    unsafe extern "C" fn visit(
        info: *mut libc::dl_phdr_info,
        _size: usize,
        data: *mut c_void,
    ) -> c_int {
        // SAFETY: the loader's image description and the search `sections` passed.
        let (info, search) = unsafe { (&*info, &mut *data.cast::<Search>()) };
        if info.dlpi_phdr.is_null() {
            return 0;
        }
        // SAFETY: the loader provides `dlpi_phnum` program headers.
        let headers =
            unsafe { core::slice::from_raw_parts(info.dlpi_phdr, usize::from(info.dlpi_phnum)) };
        let bias = info.dlpi_addr;
        let segment = |header: &libc::Elf64_Phdr| {
            let start = bias.wrapping_add(header.p_vaddr);
            (start, start.wrapping_add(header.p_memsz))
        };
        let holds = headers.iter().any(|header| {
            let (start, end) = segment(header);
            header.p_type == libc::PT_LOAD && (start..end).contains(&search.pc)
        });
        if !holds {
            return 0;
        }
        let mut found = Sections {
            hdr: (0, 0),
            segments: [(0, 0); MAX_SEGMENTS],
            count: 0,
        };
        for header in headers {
            let (start, end) = segment(header);
            if header.p_type == libc::PT_GNU_EH_FRAME {
                found.hdr = (start, header.p_memsz);
            } else if header.p_type == libc::PT_LOAD && found.count < MAX_SEGMENTS {
                found.segments[found.count] = (start, end);
                found.count += 1;
            }
        }
        if found.hdr.1 != 0 {
            search.found = Some(found);
        }
        1
    }
}
