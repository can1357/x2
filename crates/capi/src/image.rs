//! Discovery and pristine snapshotting of a dynamically loaded extension image's writable
//! static data and executable code ranges (ADR 0205).
//!
//! Snapshots are taken right after `dlopen` and before `PyInit_*` / `PyModExport_*` runs so
//! dynamic relocations and static constructors are already applied.
//! - macOS (Mach-O 64-bit): reads the in-memory `mach_header_64` from `dladdr` for
//!   `__DATA,__data`, `__DATA,__bss` and `__DATA,__common`, plus executable segments.
//! - Linux (ELF 64-bit): locates the image via `dladdr` and `dl_iterate_phdr`, then reads the
//!   ELF64 section headers from the shared object file on disk for `.data` and `.bss`,
//!   excluding `PT_GNU_RELRO`, GOT/PLT, init/fini arrays and TLS templates (`SHF_TLS`).

use core::ffi::c_void;

/// One writable static data section of a loaded extension image, with its pristine bytes.
pub struct ImageSection {
    /// Runtime start address of the section.
    pub addr: usize,
    /// Contents captured right after `dlopen`, before `PyInit_*` / `PyModExport_*` ran.
    pub pristine: Box<[u8]>,
}

/// Snapshot of a loaded extension image's writable static data and executable code ranges.
pub struct ImageSnapshot {
    /// Image identity key (`dli_fbase` from `dladdr`).
    pub base: usize,
    /// Writable static data sections (disjoint, non-empty, sorted by address).
    pub sections: Vec<ImageSection>,
    /// Executable code ranges `(start, end)` (disjoint, non-empty, sorted by start).
    pub code_ranges: Vec<(usize, usize)>,
}

/// Returns the image base address (`dli_fbase`) of the image defining `symbol`, if known.
pub fn base_of(symbol: *const c_void) -> Option<usize> {
    os::base_of(symbol)
}

/// Captures the writable static data sections and executable code ranges of the image
/// defining `symbol`.
///
/// # Safety
/// `symbol` is a valid code address inside a loaded shared library whose sections stay mapped
/// for the lifetime of the process (extension handles are never closed, as in CPython).
pub unsafe fn snapshot(symbol: *const c_void) -> Option<ImageSnapshot> {
    // SAFETY: forwarded caller contract.
    unsafe { os::snapshot(symbol) }
}

#[cfg(target_os = "macos")]
mod os {
    use core::ffi::c_void;
    use core::ptr;

    use super::{ImageSection, ImageSnapshot};

    const MH_MAGIC_64: u32 = 0xfeed_facf;
    const LC_SEGMENT_64: u32 = 0x19;
    const VM_PROT_EXECUTE: i32 = 4;

    #[repr(C)]
    struct MachHeader64 {
        magic: u32,
        cputype: i32,
        cpusubtype: i32,
        filetype: u32,
        ncmds: u32,
        sizeofcmds: u32,
        flags: u32,
        reserved: u32,
    }

    #[repr(C)]
    struct LoadCommand {
        cmd: u32,
        cmdsize: u32,
    }

    #[repr(C)]
    struct SegmentCommand64 {
        cmd: u32,
        cmdsize: u32,
        segname: [u8; 16],
        vmaddr: u64,
        vmsize: u64,
        fileoff: u64,
        filesize: u64,
        maxprot: i32,
        initprot: i32,
        nsects: u32,
        flags: u32,
    }

    #[repr(C)]
    struct Section64 {
        sectname: [u8; 16],
        segname: [u8; 16],
        addr: u64,
        size: u64,
        offset: u32,
        align: u32,
        reloff: u32,
        nreloc: u32,
        flags: u32,
        reserved1: u32,
        reserved2: u32,
        reserved3: u32,
    }

    fn name16(raw: &[u8; 16]) -> &[u8] {
        let len = raw.iter().position(|&byte| byte == 0).unwrap_or(16);
        &raw[..len]
    }

    pub(super) fn base_of(symbol: *const c_void) -> Option<usize> {
        // SAFETY: `Dl_info` is plain C storage filled by `dladdr`.
        let mut info: libc::Dl_info = unsafe { core::mem::zeroed() };
        // SAFETY: `dladdr` only inspects the loader's image table.
        if unsafe { libc::dladdr(symbol, &raw mut info) } == 0 || info.dli_fbase.is_null() {
            return None;
        }
        Some(info.dli_fbase.addr())
    }

    pub(super) unsafe fn snapshot(symbol: *const c_void) -> Option<ImageSnapshot> {
        let base = base_of(symbol)?;
        let header_ptr = ptr::with_exposed_provenance::<MachHeader64>(base);
        // SAFETY: `dli_fbase` points to the loaded image's mapped `mach_header_64`.
        let header = unsafe { &*header_ptr };
        if header.magic != MH_MAGIC_64 {
            return None;
        }
        let cmds_start = base.checked_add(size_of::<MachHeader64>())?;
        let cmds_end = cmds_start.checked_add(usize::try_from(header.sizeofcmds).ok()?)?;

        // Pass 1: locate `__TEXT` to compute the image's ASLR slide.
        let mut text_vmaddr = None;
        let mut cursor = cmds_start;
        for _ in 0..header.ncmds {
            if cursor.checked_add(size_of::<LoadCommand>())? > cmds_end {
                break;
            }
            // SAFETY: within the mapped load-command table.
            let lc = unsafe { &*ptr::with_exposed_provenance::<LoadCommand>(cursor) };
            let cmdsize = usize::try_from(lc.cmdsize).ok()?;
            if cmdsize < size_of::<LoadCommand>() || cursor.checked_add(cmdsize)? > cmds_end {
                break;
            }
            if lc.cmd == LC_SEGMENT_64 && cmdsize >= size_of::<SegmentCommand64>() {
                // SAFETY: verified `cmd == LC_SEGMENT_64` and `cmdsize` fits `SegmentCommand64`.
                let seg = unsafe { &*ptr::with_exposed_provenance::<SegmentCommand64>(cursor) };
                if name16(&seg.segname) == b"__TEXT" {
                    text_vmaddr = Some(seg.vmaddr);
                    break;
                }
            }
            cursor += cmdsize;
        }
        let slide = (base as u64).wrapping_sub(text_vmaddr?);

        // Pass 2: collect executable segments and `__DATA`'s `__data`, `__bss`, `__common`.
        let mut sections = Vec::new();
        let mut code_ranges = Vec::new();
        let mut cursor = cmds_start;
        for _ in 0..header.ncmds {
            if cursor.checked_add(size_of::<LoadCommand>())? > cmds_end {
                break;
            }
            // SAFETY: within the mapped load-command table.
            let lc = unsafe { &*ptr::with_exposed_provenance::<LoadCommand>(cursor) };
            let cmdsize = usize::try_from(lc.cmdsize).ok()?;
            if cmdsize < size_of::<LoadCommand>() || cursor.checked_add(cmdsize)? > cmds_end {
                break;
            }
            if lc.cmd == LC_SEGMENT_64 && cmdsize >= size_of::<SegmentCommand64>() {
                // SAFETY: verified `cmd == LC_SEGMENT_64` and `cmdsize` fits `SegmentCommand64`.
                let seg = unsafe { &*ptr::with_exposed_provenance::<SegmentCommand64>(cursor) };
                if seg.initprot & VM_PROT_EXECUTE != 0 && seg.vmsize > 0 {
                    let start = usize::try_from(seg.vmaddr.wrapping_add(slide)).ok()?;
                    let len = usize::try_from(seg.vmsize).ok()?;
                    code_ranges.push((start, start.saturating_add(len)));
                }
                if name16(&seg.segname) == b"__DATA" {
                    let nsects = usize::try_from(seg.nsects).ok()?;
                    let sects_bytes = nsects.checked_mul(size_of::<Section64>())?;
                    if size_of::<SegmentCommand64>().checked_add(sects_bytes)? <= cmdsize {
                        let first = ptr::with_exposed_provenance::<Section64>(
                            cursor + size_of::<SegmentCommand64>(),
                        );
                        for idx in 0..nsects {
                            // SAFETY: within the `LC_SEGMENT_64` command's section array.
                            let sect = unsafe { &*first.add(idx) };
                            if sect.size == 0 {
                                continue;
                            }
                            if !matches!(
                                name16(&sect.sectname),
                                b"__data" | b"__bss" | b"__common"
                            ) {
                                continue;
                            }
                            let addr = usize::try_from(sect.addr.wrapping_add(slide)).ok()?;
                            let len = usize::try_from(sect.size).ok()?;
                            // SAFETY: live readable writable-data section of this mapped image.
                            let pristine = unsafe {
                                core::slice::from_raw_parts(
                                    ptr::with_exposed_provenance::<u8>(addr),
                                    len,
                                )
                            }
                            .into();
                            sections.push(ImageSection { addr, pristine });
                        }
                    }
                }
            }
            cursor += cmdsize;
        }
        sections.sort_by_key(|section| section.addr);
        code_ranges.sort_by_key(|&(start, _)| start);
        Some(ImageSnapshot {
            base,
            sections,
            code_ranges,
        })
    }
}

#[cfg(target_os = "linux")]
mod os {
    use core::ffi::{CStr, c_int, c_void};
    use core::ptr;
    use std::ffi::OsStr;
    use std::fs::File;
    use std::io::{Read, Seek, SeekFrom};
    use std::os::unix::ffi::OsStrExt;

    use super::{ImageSection, ImageSnapshot};

    const ELFMAG: [u8; 4] = *b"\x7fELF";
    const ELFCLASS64: u8 = 2;
    const SHN_XINDEX: u16 = 0xffff;
    const SHT_PROGBITS: u32 = 1;
    const SHT_NOBITS: u32 = 8;
    const SHF_WRITE: u64 = 0x1;
    const SHF_ALLOC: u64 = 0x2;
    const SHF_EXECINSTR: u64 = 0x4;
    const SHF_TLS: u64 = 0x400;
    const PT_GNU_RELRO: u32 = 0x6474_e552;
    const PF_X: u32 = 1;
    const EHDR_SIZE: usize = 64;
    const SHDR_SIZE: usize = 64;

    struct PhdrLookup {
        target: u64,
        found: bool,
        bias: u64,
        relro: Option<(u64, u64)>,
        code_ranges: Vec<(usize, usize)>,
    }

    unsafe extern "C" fn find_phdr(
        info: *mut libc::dl_phdr_info,
        _size: usize,
        data: *mut c_void,
    ) -> c_int {
        // SAFETY: `info` and `data` come from `dl_iterate_phdr` for the duration of this call.
        let (info, lookup) = unsafe { (&*info, &mut *data.cast::<PhdrLookup>()) };
        if info.dlpi_phdr.is_null() {
            return 0;
        }
        // SAFETY: `dlpi_phnum` program headers are live for this object.
        let phdrs = unsafe {
            core::slice::from_raw_parts(info.dlpi_phdr, usize::from(info.dlpi_phnum))
        };
        let bias = info.dlpi_addr;
        let contains = phdrs.iter().any(|ph| {
            ph.p_type == libc::PT_LOAD
                && lookup
                    .target
                    .wrapping_sub(bias.wrapping_add(ph.p_vaddr))
                    < ph.p_memsz
        });
        if !contains {
            return 0;
        }
        lookup.found = true;
        lookup.bias = bias;
        for ph in phdrs {
            if ph.p_type == libc::PT_LOAD && ph.p_flags & PF_X != 0 && ph.p_memsz > 0 {
                let start = bias.wrapping_add(ph.p_vaddr) as usize;
                let len = ph.p_memsz as usize;
                lookup.code_ranges.push((start, start.saturating_add(len)));
            } else if ph.p_type == PT_GNU_RELRO && ph.p_memsz > 0 {
                lookup.relro = Some((ph.p_vaddr, ph.p_vaddr.saturating_add(ph.p_memsz)));
            }
        }
        1
    }

    fn u16_ne(bytes: &[u8], off: usize) -> Option<u16> {
        Some(u16::from_ne_bytes(bytes.get(off..off + 2)?.try_into().ok()?))
    }

    fn u32_ne(bytes: &[u8], off: usize) -> Option<u32> {
        Some(u32::from_ne_bytes(bytes.get(off..off + 4)?.try_into().ok()?))
    }

    fn u64_ne(bytes: &[u8], off: usize) -> Option<u64> {
        Some(u64::from_ne_bytes(bytes.get(off..off + 8)?.try_into().ok()?))
    }

    pub(super) fn base_of(symbol: *const c_void) -> Option<usize> {
        // SAFETY: `Dl_info` is plain C storage filled by `dladdr`.
        let mut info: libc::Dl_info = unsafe { core::mem::zeroed() };
        // SAFETY: `dladdr` only inspects the loader's image table.
        if unsafe { libc::dladdr(symbol, &raw mut info) } == 0 || info.dli_fbase.is_null() {
            return None;
        }
        Some(info.dli_fbase.addr())
    }

    pub(super) unsafe fn snapshot(symbol: *const c_void) -> Option<ImageSnapshot> {
        // SAFETY: `Dl_info` is plain C storage filled by `dladdr`.
        let mut info: libc::Dl_info = unsafe { core::mem::zeroed() };
        // SAFETY: `dladdr` only inspects the loader's image table.
        if unsafe { libc::dladdr(symbol, &raw mut info) } == 0
            || info.dli_fbase.is_null()
            || info.dli_fname.is_null()
        {
            return None;
        }
        let base = info.dli_fbase.addr();
        // SAFETY: `dli_fname` is a NUL-terminated path string owned by the loader.
        let path_bytes = unsafe { CStr::from_ptr(info.dli_fname) }.to_bytes();
        if path_bytes.is_empty() {
            return None;
        }

        let mut lookup = PhdrLookup {
            target: symbol.addr() as u64,
            found: false,
            bias: 0,
            relro: None,
            code_ranges: Vec::new(),
        };
        // SAFETY: `find_phdr` matches the callback signature and `lookup` outlives the call.
        unsafe { libc::dl_iterate_phdr(Some(find_phdr), (&raw mut lookup).cast()) };
        if !lookup.found {
            return None;
        }

        let mut file = File::open(OsStr::from_bytes(path_bytes)).ok()?;
        let mut ehdr = [0u8; EHDR_SIZE];
        file.read_exact(&mut ehdr).ok()?;
        if ehdr[0..4] != ELFMAG || ehdr[4] != ELFCLASS64 {
            return None;
        }
        let expected_data = if cfg!(target_endian = "little") { 1 } else { 2 };
        if ehdr[5] != expected_data {
            return None;
        }

        let e_shoff = u64_ne(&ehdr, 40)?;
        let e_shentsize = usize::from(u16_ne(&ehdr, 58)?);
        let e_shnum = u16_ne(&ehdr, 60)?;
        let e_shstrndx = u16_ne(&ehdr, 62)?;
        if e_shoff == 0 || e_shentsize < SHDR_SIZE {
            return None;
        }

        let (shnum, shstrndx) = if e_shnum == 0 || e_shstrndx == SHN_XINDEX {
            file.seek(SeekFrom::Start(e_shoff)).ok()?;
            let mut sh0 = vec![0u8; e_shentsize];
            file.read_exact(&mut sh0).ok()?;
            let count = if e_shnum == 0 {
                usize::try_from(u64_ne(&sh0, 32)?).ok()?
            } else {
                usize::from(e_shnum)
            };
            let strndx = if e_shstrndx == SHN_XINDEX {
                usize::try_from(u32_ne(&sh0, 40)?).ok()?
            } else {
                usize::from(e_shstrndx)
            };
            (count, strndx)
        } else {
            (usize::from(e_shnum), usize::from(e_shstrndx))
        };
        if shnum == 0 || shstrndx >= shnum {
            return None;
        }

        let table_len = shnum.checked_mul(e_shentsize)?;
        let mut shdrs = vec![0u8; table_len];
        file.seek(SeekFrom::Start(e_shoff)).ok()?;
        file.read_exact(&mut shdrs).ok()?;

        let strtab_hdr = shdrs.get(shstrndx * e_shentsize..(shstrndx + 1) * e_shentsize)?;
        let strtab_off = u64_ne(strtab_hdr, 24)?;
        let strtab_size = usize::try_from(u64_ne(strtab_hdr, 32)?).ok()?;
        let mut shstrtab = vec![0u8; strtab_size];
        file.seek(SeekFrom::Start(strtab_off)).ok()?;
        file.read_exact(&mut shstrtab).ok()?;

        let mut sections = Vec::new();
        for idx in 0..shnum {
            let sh = &shdrs[idx * e_shentsize..(idx + 1) * e_shentsize];
            let sh_name = usize::try_from(u32_ne(sh, 0)?).ok()?;
            let sh_type = u32_ne(sh, 4)?;
            let sh_flags = u64_ne(sh, 8)?;
            let sh_addr = u64_ne(sh, 16)?;
            let sh_size = u64_ne(sh, 32)?;
            if sh_size == 0 || sh_addr == 0 {
                continue;
            }
            if sh_type != SHT_PROGBITS && sh_type != SHT_NOBITS {
                continue;
            }
            if sh_flags & SHF_ALLOC == 0 || sh_flags & SHF_WRITE == 0 {
                continue;
            }
            if sh_flags & (SHF_EXECINSTR | SHF_TLS) != 0 {
                continue;
            }
            let tail = shstrtab.get(sh_name..)?;
            let name_len = tail.iter().position(|&byte| byte == 0)?;
            let name = &tail[..name_len];
            if name != b".data" && name != b".bss" {
                continue;
            }

            // Clip any overlap with `PT_GNU_RELRO` so read-only pages are never written.
            let mut vstart = sh_addr;
            let vend = sh_addr.saturating_add(sh_size);
            if let Some((r_start, r_end)) = lookup.relro
                && vstart < r_end
                && vend > r_start
            {
                if r_end >= vend {
                    continue;
                }
                vstart = r_end;
            }
            let len = usize::try_from(vend - vstart).ok()?;
            if len == 0 {
                continue;
            }
            let addr = usize::try_from(lookup.bias.wrapping_add(vstart)).ok()?;
            // SAFETY: live writable `.data`/`.bss` section of this mapped shared object.
            let pristine = unsafe {
                core::slice::from_raw_parts(ptr::with_exposed_provenance::<u8>(addr), len)
            }
            .into();
            sections.push(ImageSection { addr, pristine });
        }

        sections.sort_by_key(|section| section.addr);
        lookup.code_ranges.sort_by_key(|&(start, _)| start);
        Some(ImageSnapshot {
            base,
            sections,
            code_ranges: lookup.code_ranges,
        })
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
mod os {
    use core::ffi::c_void;

    use super::ImageSnapshot;

    pub(super) const fn base_of(_symbol: *const c_void) -> Option<usize> {
        None
    }

    pub(super) const unsafe fn snapshot(_symbol: *const c_void) -> Option<ImageSnapshot> {
        None
    }
}
