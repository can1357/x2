use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::process::Command;

use super::{MAGIC, invalid};

pub(super) struct Layout {
    segment: u64,
    fileoff: u64,
    filesize: u64,
    symtab: u64,
    stroff: u32,
    strsize: u32,
    portable: bool,
    signed: bool,
}

fn word(bytes: &[u8], at: usize) -> u32 { u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap()) }
fn wide(bytes: &[u8], at: usize) -> u64 { u64::from_le_bytes(bytes[at..at + 8].try_into().unwrap()) }

pub(super) fn layout(file: &mut File) -> io::Result<Option<Layout>> {
    file.rewind()?;
    let mut header = [0; 32];
    file.read_exact(&mut header)?;
    if word(&header, 0) != 0xfeed_facf { return Ok(None); }
    let mut commands = vec![0; word(&header, 20) as usize];
    file.read_exact(&mut commands)?;
    let mut segment = None;
    let mut symtab = None;
    let mut portable = true;
    let mut signed = false;
    let mut at = 0;
    for _ in 0..word(&header, 16) {
        let tail = &commands[at..];
        if tail.len() < 8 { return Err(invalid("invalid Mach-O load command")); }
        let size = word(tail, 4) as usize;
        if size < 8 || size > tail.len() { return Err(invalid("invalid Mach-O load command size")); }
        let cmd = &tail[..size];
        match word(cmd, 0) & 0x7fff_ffff {
            0x19 if size >= 72 && cmd[8..24] == *b"__LINKEDIT\0\0\0\0\0\0" => {
                segment = Some((at as u64 + 32, wide(cmd, 40), wide(cmd, 48)));
            }
            2 if size == 24 => symtab = Some((at as u64 + 32, word(cmd, 16), word(cmd, 20))),
            0x1d => signed = true,
            // LC_LOAD_DYLIB, LC_LOAD_WEAK_DYLIB, LC_REEXPORT_DYLIB, LC_LOAD_UPWARD_DYLIB.
            0x0c | 0x18 | 0x1f | 0x23 if size >= 24 => {
                let path = cmd.get(word(cmd, 8) as usize..).unwrap_or_default();
                portable &= path.starts_with(b"/usr/lib/") || path.starts_with(b"/System/Library/");
            }
            _ => (),
        }
        at += size;
    }
    let Some(((segment, fileoff, filesize), (symtab, stroff, strsize))) = segment.zip(symtab) else { return Ok(None); };
    Ok(Some(Layout { segment, fileoff, filesize, symtab, stroff, strsize, portable, signed }))
}

/// Whether the running executable carries a standalone payload, read from memory: dyld maps
/// all of `__LINKEDIT`, whose string table the payload and its trailer extend. `None` when
/// the mapped image does not show a string table ending inside `__LINKEDIT`; its file then
/// decides.
pub(super) fn mapped_payload() -> Option<bool> {
    unsafe extern "C" {
        fn _dyld_get_image_header(image_index: u32) -> *const u8;
        fn _dyld_get_image_vmaddr_slide(image_index: u32) -> libc::intptr_t;
    }
    // SAFETY: image 0 is the main executable, whose header and load commands dyld keeps mapped
    // for the life of the process.
    let (header, slide) = unsafe { (_dyld_get_image_header(0), _dyld_get_image_vmaddr_slide(0)) };
    if header.is_null() { return None; }
    // SAFETY: a mapped image starts with its 32-byte `mach_header_64` when the magic says so;
    // the magic and file type words are read first.
    let head = unsafe { std::slice::from_raw_parts(header, 32) };
    // MH_MAGIC_64 and MH_EXECUTE.
    if word(head, 0) != 0xfeed_facf || word(head, 12) != 2 { return None; }
    // SAFETY: `sizeofcmds` bytes of load commands follow the header in the mapping.
    let commands = unsafe { std::slice::from_raw_parts(header.add(32), word(head, 20) as usize) };
    let mut linkedit = None;
    let mut strings = None;
    let mut at = 0;
    for _ in 0..word(head, 16) {
        let tail = commands.get(at..).filter(|tail| tail.len() >= 8)?;
        let size = word(tail, 4) as usize;
        let cmd = tail.get(..size).filter(|_| size >= 8)?;
        match word(cmd, 0) & 0x7fff_ffff {
            0x19 if size >= 72 && cmd[8..24] == *b"__LINKEDIT\0\0\0\0\0\0" => {
                linkedit = Some((wide(cmd, 24), wide(cmd, 40), wide(cmd, 48)));
            }
            2 if size == 24 => strings = Some(u64::from(word(cmd, 16)) + u64::from(word(cmd, 20))),
            _ => (),
        }
        at += size;
    }
    let ((vmaddr, fileoff, filesize), end) = linkedit.zip(strings)?;
    let magic_at = end.checked_sub(MAGIC.len() as u64).filter(|&at| at >= fileoff && end <= fileoff + filesize)?;
    let address = vmaddr.wrapping_add_signed(i64::try_from(slide).ok()?).wrapping_add(magic_at - fileoff);
    let address = std::ptr::with_exposed_provenance::<u8>(usize::try_from(address).ok()?);
    // SAFETY: the bytes lie inside `__LINKEDIT`'s file range, which dyld maps whole and
    // read-only at its slid address.
    let magic = unsafe { std::slice::from_raw_parts(address, MAGIC.len()) };
    Some(magic == MAGIC)
}

impl Layout {
    pub(super) fn str_end(&self) -> u64 { u64::from(self.stroff) + u64::from(self.strsize) }
    pub(super) fn extend(&self, file: &mut File, end: u64) -> io::Result<()> {
        if !self.portable { return Err(invalid("standalone runtime has a non-system dynamic library dependency")); }
        // The removed signature may leave alignment padding, but never overwrite other link data.
        if !(self.str_end()..=self.str_end() + 15).contains(&(self.fileoff + self.filesize)) {
            return Err(invalid("unsupported Mach-O layout: string table is not the final link-edit data"));
        }
        let strsize = u32::try_from(end - u64::from(self.stroff)).map_err(|_| invalid("standalone exceeds Mach-O string table limit"))?;
        let size = end - self.fileoff;
        let page = if cfg!(target_arch = "aarch64") { 16384 } else { 4096 };
        for (offset, value) in [(self.segment + 32, size.next_multiple_of(page)), (self.segment + 48, size)] {
            file.seek(SeekFrom::Start(offset))?;
            file.write_all(&value.to_le_bytes())?;
        }
        file.seek(SeekFrom::Start(self.symtab + 20))?;
        file.write_all(&strsize.to_le_bytes())
    }
}

fn codesign(path: &Path, args: &[&str]) -> io::Result<()> {
    let result = Command::new("/usr/bin/codesign").args(args).arg(path).output()?;
    if result.status.success() { return Ok(()); }
    Err(io::Error::other(format!("cannot sign standalone: {}", String::from_utf8_lossy(&result.stderr).trim())))
}
pub(super) fn remove_signature(path: &Path) -> io::Result<()> {
    if layout(&mut File::open(path)?)?.is_some_and(|image| image.signed) { codesign(path, &["--remove-signature"])?; }
    Ok(())
}
pub(super) fn sign(path: &Path) -> io::Result<()> { codesign(path, &["--force", "--sign", "-", "--timestamp=none"]) }
