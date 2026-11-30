//! The standalone mark of a Linux image. The payload is an ELF overlay, which the loader does not
//! map, so [`super::write`] also sets a byte of the runtime's read-only data ([`MARK`]) in the
//! image: a plain runtime then tells itself apart from an image from memory, without opening its
//! own file.

use std::io;

/// [`PLAIN`] in the runtime; [`super::write`] writes [`IMAGE`] there in every image. Not zero,
/// so it lies in file-backed read-only data rather than `.bss`.
#[used]
static MARK: u8 = PLAIN;
/// [`MARK`] of the plain runtime.
const PLAIN: u8 = b'p';
/// [`MARK`] of a standalone image.
pub(super) const IMAGE: u8 = b'i';

/// Whether the running executable is a standalone image ([`MARK`] is set).
pub(super) fn marked() -> bool {
    // SAFETY: `MARK` is a live static; the volatile read keeps the compiler from folding the
    // value it was compiled with, which the image's copy overrides.
    unsafe { core::ptr::read_volatile(&raw const MARK) == IMAGE }
}

/// The file offset of [`MARK`] in the running executable: its address less the load bias, in
/// the `PT_LOAD` segment that maps it.
pub(super) fn mark_offset() -> io::Result<u64> {
    let invalid = || io::Error::new(io::ErrorKind::InvalidData, "cannot locate the standalone mark");
    // SAFETY: `getauxval` takes a scalar argument.
    let (phdr, count) = unsafe { (libc::getauxval(libc::AT_PHDR), libc::getauxval(libc::AT_PHNUM)) };
    if phdr == 0 {
        return Err(invalid());
    }
    let address = u64::try_from((&raw const MARK).addr()).map_err(|_| invalid())?;
    let headers = core::ptr::with_exposed_provenance::<libc::Elf64_Phdr>(usize::try_from(phdr).map_err(|_| invalid())?);
    // SAFETY: the kernel's auxiliary vector gives the main executable's mapped program headers,
    // `AT_PHNUM` of them, which stay mapped for the life of the process.
    let headers = unsafe { core::slice::from_raw_parts(headers, usize::try_from(count).map_err(|_| invalid())?) };
    let bias = headers
        .iter()
        .find(|header| header.p_type == libc::PT_PHDR)
        .map_or(Some(0), |header| phdr.checked_sub(header.p_vaddr))
        .ok_or_else(invalid)?;
    headers
        .iter()
        .filter(|header| header.p_type == libc::PT_LOAD)
        .find_map(|header| {
            let start = bias.checked_add(header.p_vaddr)?;
            let within = address.checked_sub(start).filter(|&within| within < header.p_filesz)?;
            header.p_offset.checked_add(within)
        })
        .ok_or_else(invalid)
}
