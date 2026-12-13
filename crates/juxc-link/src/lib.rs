//! `juxc-link` — the linker of the Jux native backend.
//!
//! Phase 1 writes Windows x86-64 PE32+ executables from [`Object`]s, with no
//! external linker, the way Rux's `PeWriter` does
//! (`ref-only/Rux-main/Compiler/Linker/Pe`, MIT). The image is as small as a
//! valid PE allows:
//!
//! ```text
//! file 0x000  headers (DOS header, PE signature, COFF header, optional header,
//!             section table), padded to FileAlignment 0x200
//! RVA 0x1000  .text   code of every object, back to back
//! RVA next    .rdata  read-only data of every object, then the import
//!             address table, import descriptors, lookup tables, hint/name
//!             entries and DLL names
//! RVA next    .data   writable data of every object (only when there is
//!             some); the file holds it up to its last nonzero byte, and
//!             the loader zero-fills the rest
//! ```
//!
//! All code is RIP-relative, so the image has no base relocations and is still
//! ASLR-compatible. See `Architecture/JUX-NATIVE-PHASE1.md` §6.

use std::collections::HashMap;
use std::fmt;

use juxc_object::{Object, RelocKind, Section, Target};

const FILE_ALIGN: u32 = 0x200;
const SECT_ALIGN: u32 = 0x1000;
const IMAGE_BASE: u64 = 0x1_4000_0000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LinkError {
    Undefined(String),
    Duplicate(String),
    MissingEntry(String),
}

impl fmt::Display for LinkError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LinkError::Undefined(s) => write!(f, "undefined symbol `{s}`"),
            LinkError::Duplicate(s) => write!(f, "symbol `{s}` is defined more than once"),
            LinkError::MissingEntry(s) => write!(f, "entry point `{s}` is not defined"),
        }
    }
}

impl std::error::Error for LinkError {}

/// Options of one image.
#[derive(Debug, Clone)]
pub struct PeOptions {
    /// Symbol the program starts at.
    pub entry: String,
    /// Bytes of stack reserved and committed up front. Small commits keep the
    /// working set low; the OS grows the committed stack on demand.
    pub stack_reserve: u64,
    pub stack_commit: u64,
}

impl Default for PeOptions {
    fn default() -> Self {
        PeOptions { entry: String::new(), stack_reserve: 0x10_0000, stack_commit: 0x1000 }
    }
}

fn align(n: u32, a: u32) -> u32 {
    n.div_ceil(a) * a
}

/// Merge objects, resolve every relocation, and return the bytes of a PE32+
/// console executable.
pub fn link_pe(objects: &[Object], opts: &PeOptions) -> Result<Vec<u8>, LinkError> {
    // 1. Concatenate sections, rebasing symbols and relocations.
    let mut text: Vec<u8> = Vec::new();
    let mut rdata: Vec<u8> = Vec::new();
    let mut data: Vec<u8> = Vec::new();
    let mut symbols: HashMap<String, (Section, u32)> = HashMap::new();
    let mut relocs = Vec::new();
    for obj in objects {
        let text_base = text.len() as u32;
        while rdata.len() % 8 != 0 {
            rdata.push(0);
        }
        let rdata_base = rdata.len() as u32;
        while data.len() % 8 != 0 {
            data.push(0);
        }
        let data_base = data.len() as u32;
        text.extend_from_slice(&obj.text);
        rdata.extend_from_slice(&obj.rdata);
        data.extend_from_slice(&obj.data);
        let base = |s: Section| match s {
            Section::Text => text_base,
            Section::RData => rdata_base,
            Section::Data => data_base,
        };
        for s in &obj.symbols {
            if symbols.insert(s.name.clone(), (s.section, base(s.section) + s.offset)).is_some() {
                return Err(LinkError::Duplicate(s.name.clone()));
            }
        }
        for r in &obj.relocs {
            let mut r = r.clone();
            r.offset += base(r.section);
            relocs.push(r);
        }
    }

    // 2. Imports, grouped by DLL in first-use order.
    let mut dlls: Vec<(String, Vec<String>)> = Vec::new();
    for r in &relocs {
        if let Target::Import { dll, name } = &r.target {
            let key = dll.to_ascii_lowercase();
            let idx = match dlls.iter().position(|(d, _)| *d == key) {
                Some(i) => i,
                None => {
                    dlls.push((key, Vec::new()));
                    dlls.len() - 1
                }
            };
            if !dlls[idx].1.contains(name) {
                dlls[idx].1.push(name.clone());
            }
        }
    }

    // 3. Layout.
    let text_rva = SECT_ALIGN;
    let rdata_rva = align(text_rva + text.len().max(1) as u32, SECT_ALIGN);
    while rdata.len() % 8 != 0 {
        rdata.push(0);
    }
    let iat_off = rdata.len() as u32;
    let iat_entries: usize = dlls.iter().map(|(_, n)| n.len() + 1).sum();
    let iat_size = 8 * iat_entries as u32;
    let desc_off = iat_off + iat_size;
    let desc_size = if dlls.is_empty() { 0 } else { 20 * (dlls.len() as u32 + 1) };
    let ilt_off = desc_off + desc_size;
    let mut names_off = ilt_off + iat_size;
    rdata.resize(names_off as usize, 0);

    // Hint/name entries and DLL names.
    let mut import_slot: HashMap<(String, String), u32> = HashMap::new();
    let mut slot = 0u32;
    for (di, (dll, names)) in dlls.iter().enumerate() {
        let first_slot = slot;
        for name in names {
            names_off = rdata.len() as u32;
            rdata.extend_from_slice(&0u16.to_le_bytes());
            rdata.extend_from_slice(name.as_bytes());
            rdata.push(0);
            if rdata.len() % 2 != 0 {
                rdata.push(0);
            }
            let hint_rva = (rdata_rva + names_off) as u64;
            let iat_pos = (iat_off + 8 * slot) as usize;
            let ilt_pos = (ilt_off + 8 * slot) as usize;
            rdata[iat_pos..iat_pos + 8].copy_from_slice(&hint_rva.to_le_bytes());
            rdata[ilt_pos..ilt_pos + 8].copy_from_slice(&hint_rva.to_le_bytes());
            import_slot.insert((dll.clone(), name.clone()), rdata_rva + iat_off + 8 * slot);
            slot += 1;
        }
        slot += 1; // null terminator of this DLL's tables
        let dll_name_rva = rdata_rva + rdata.len() as u32;
        rdata.extend_from_slice(dll.as_bytes());
        rdata.push(0);
        let d = (desc_off + 20 * di as u32) as usize;
        let put = |rdata: &mut Vec<u8>, at: usize, v: u32| rdata[at..at + 4].copy_from_slice(&v.to_le_bytes());
        put(&mut rdata, d, rdata_rva + ilt_off + 8 * first_slot); // OriginalFirstThunk
        put(&mut rdata, d + 12, dll_name_rva); // Name
        put(&mut rdata, d + 16, rdata_rva + iat_off + 8 * first_slot); // FirstThunk
    }

    let data_rva = align(rdata_rva + rdata.len().max(1) as u32, SECT_ALIGN);

    // 4. Resolve relocations.
    let sym_rva = |name: &str| -> Result<u32, LinkError> {
        let (sec, off) = symbols.get(name).ok_or_else(|| LinkError::Undefined(name.to_string()))?;
        Ok(off + match sec {
            Section::Text => text_rva,
            Section::RData => rdata_rva,
            Section::Data => data_rva,
        })
    };
    for r in &relocs {
        let target = match &r.target {
            Target::Symbol(s) => sym_rva(s)?,
            Target::Import { dll, name } => import_slot[&(dll.to_ascii_lowercase(), name.clone())],
        };
        let (buf, base) = match r.section {
            Section::Text => (&mut text, text_rva),
            Section::RData => (&mut rdata, rdata_rva),
            Section::Data => (&mut data, data_rva),
        };
        match r.kind {
            RelocKind::Rel32 => {
                let field = base + r.offset;
                let v = target as i64 + r.addend as i64 - (field as i64 + 4);
                let at = r.offset as usize;
                buf[at..at + 4].copy_from_slice(&(v as i32).to_le_bytes());
            }
        }
    }
    let entry_rva = match symbols.get(&opts.entry) {
        Some((Section::Text, off)) => text_rva + off,
        _ => return Err(LinkError::MissingEntry(opts.entry.clone())),
    };

    // 5. Write the image.
    let headers_size = FILE_ALIGN;
    let text_raw = align(text.len() as u32, FILE_ALIGN);
    let rdata_raw = align(rdata.len() as u32, FILE_ALIGN);
    let has_data = !data.is_empty();
    // Trailing zeros stay out of the file: the loader zero-fills a section
    // past its raw data, so all-zero statics cost no file bytes.
    let data_used = data.iter().rposition(|&b| b != 0).map_or(0, |i| i + 1);
    let data_raw = align(data_used as u32, FILE_ALIGN);
    let image_size = if has_data {
        align(data_rva + data.len() as u32, SECT_ALIGN)
    } else {
        align(rdata_rva + rdata.len().max(1) as u32, SECT_ALIGN)
    };
    let mut out: Vec<u8> = Vec::with_capacity((headers_size + text_raw + rdata_raw + data_raw) as usize);

    // DOS header: only `MZ` and `e_lfanew` matter to the loader.
    out.extend_from_slice(b"MZ");
    out.resize(0x3C, 0);
    out.extend_from_slice(&0x40u32.to_le_bytes());
    // PE signature + COFF header.
    out.extend_from_slice(b"PE\0\0");
    let w16 = |o: &mut Vec<u8>, v: u16| o.extend_from_slice(&v.to_le_bytes());
    let w32 = |o: &mut Vec<u8>, v: u32| o.extend_from_slice(&v.to_le_bytes());
    let w64 = |o: &mut Vec<u8>, v: u64| o.extend_from_slice(&v.to_le_bytes());
    w16(&mut out, 0x8664); // Machine: AMD64
    w16(&mut out, 2 + has_data as u16); // NumberOfSections
    w32(&mut out, 0); // TimeDateStamp: 0 keeps builds reproducible
    w32(&mut out, 0); // PointerToSymbolTable
    w32(&mut out, 0); // NumberOfSymbols
    w16(&mut out, 240); // SizeOfOptionalHeader
    w16(&mut out, 0x0022); // EXECUTABLE_IMAGE | LARGE_ADDRESS_AWARE
    // Optional header (PE32+).
    w16(&mut out, 0x20B);
    out.push(1); // MajorLinkerVersion
    out.push(0);
    w32(&mut out, text_raw); // SizeOfCode
    w32(&mut out, rdata_raw + data_raw); // SizeOfInitializedData
    w32(&mut out, 0); // SizeOfUninitializedData
    w32(&mut out, entry_rva);
    w32(&mut out, text_rva); // BaseOfCode
    w64(&mut out, IMAGE_BASE);
    w32(&mut out, SECT_ALIGN);
    w32(&mut out, FILE_ALIGN);
    w16(&mut out, 6); // MajorOperatingSystemVersion
    w16(&mut out, 0);
    w16(&mut out, 0); // MajorImageVersion
    w16(&mut out, 0);
    w16(&mut out, 6); // MajorSubsystemVersion
    w16(&mut out, 0);
    w32(&mut out, 0); // Win32VersionValue
    w32(&mut out, image_size);
    w32(&mut out, headers_size);
    w32(&mut out, 0); // CheckSum
    w16(&mut out, 3); // Subsystem: WINDOWS_CUI
    // HIGH_ENTROPY_VA | DYNAMIC_BASE | NX_COMPAT | TERMINAL_SERVER_AWARE
    w16(&mut out, 0x0020 | 0x0040 | 0x0100 | 0x8000);
    w64(&mut out, opts.stack_reserve);
    w64(&mut out, opts.stack_commit);
    w64(&mut out, 0x10_0000); // SizeOfHeapReserve
    w64(&mut out, 0x1000); // SizeOfHeapCommit
    w32(&mut out, 0); // LoaderFlags
    w32(&mut out, 16); // NumberOfRvaAndSizes
    for i in 0..16 {
        let (rva, size) = match i {
            1 if !dlls.is_empty() => (rdata_rva + desc_off, desc_size),
            12 if !dlls.is_empty() => (rdata_rva + iat_off, iat_size),
            _ => (0, 0),
        };
        w32(&mut out, rva);
        w32(&mut out, size);
    }
    // Section table.
    let section = |o: &mut Vec<u8>, name: &[u8], vsize: u32, rva: u32, raw: u32, ptr: u32, flags: u32| {
        let mut n = [0u8; 8];
        n[..name.len()].copy_from_slice(name);
        o.extend_from_slice(&n);
        w32(o, vsize);
        w32(o, rva);
        w32(o, raw);
        w32(o, ptr);
        w32(o, 0);
        w32(o, 0);
        w16(o, 0);
        w16(o, 0);
        w32(o, flags);
    };
    section(&mut out, b".text", text.len() as u32, text_rva, text_raw, headers_size, 0x6000_0020);
    section(&mut out, b".rdata", rdata.len() as u32, rdata_rva, rdata_raw, headers_size + text_raw, 0x4000_0040);
    if has_data {
        // INITIALIZED_DATA | READ | WRITE
        let ptr = if data_raw == 0 { 0 } else { headers_size + text_raw + rdata_raw };
        section(&mut out, b".data", data.len() as u32, data_rva, data_raw, ptr, 0xC000_0040);
    }
    out.resize(headers_size as usize, 0);
    out.extend_from_slice(&text);
    out.resize((headers_size + text_raw) as usize, 0);
    out.extend_from_slice(&rdata);
    out.resize((headers_size + text_raw + rdata_raw) as usize, 0);
    out.extend_from_slice(&data[..data_used]);
    out.resize((headers_size + text_raw + rdata_raw + data_raw) as usize, 0);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn u32_at(b: &[u8], at: usize) -> u32 {
        u32::from_le_bytes(b[at..at + 4].try_into().unwrap())
    }

    /// `start: sub rsp,40; xor ecx,ecx; call [ExitProcess]`.
    fn exit_object() -> Object {
        let mut o = Object::new();
        o.text = vec![0x48, 0x83, 0xEC, 0x28, 0x31, 0xC9, 0xFF, 0x15, 0, 0, 0, 0];
        o.define("start", Section::Text, 0);
        o.reloc_text(8, Target::Import { dll: "kernel32.dll".into(), name: "ExitProcess".into() });
        o
    }

    #[test]
    fn writes_a_minimal_image() {
        let opts = PeOptions { entry: "start".into(), ..Default::default() };
        let img = link_pe(&[exit_object()], &opts).unwrap();
        assert_eq!(&img[..2], b"MZ");
        assert_eq!(&img[0x40..0x44], b"PE\0\0");
        assert_eq!(img.len(), 0x600, "headers + one page of code + one of data");
        // Entry point is the start of .text.
        assert_eq!(u32_at(&img, 0x40 + 4 + 20 + 16), 0x1000);
        // The call's displacement lands on the IAT, which starts .rdata (RVA 0x2000).
        let disp = u32_at(&img, 0x200 + 8) as i32;
        assert_eq!(0x1000 + 12 + disp, 0x2000);
        // Import directory points inside .rdata, and the DLL name is there.
        let rdata = &img[0x400..];
        assert!(rdata.windows(12).any(|w| w == b"kernel32.dll"));
        assert!(rdata.windows(11).any(|w| w == b"ExitProcess"));
    }

    #[test]
    fn undefined_symbol_is_an_error() {
        let mut o = exit_object();
        o.reloc_text(0, Target::Symbol("nowhere".into()));
        let opts = PeOptions { entry: "start".into(), ..Default::default() };
        assert_eq!(link_pe(&[o], &opts), Err(LinkError::Undefined("nowhere".into())));
    }

    /// `start: inc qword [rip+counter]; mov ecx,[rip+counter]; sub rsp,40;
    /// call [ExitProcess]`: exits with the counter's initial value plus one.
    fn data_object(initial: u64) -> Object {
        let mut o = Object::new();
        o.text = vec![
            0x48, 0xFF, 0x05, 0, 0, 0, 0, // inc qword [rip+counter]
            0x8B, 0x0D, 0, 0, 0, 0, // mov ecx, [rip+counter]
            0x48, 0x83, 0xEC, 0x28, // sub rsp, 40
            0xFF, 0x15, 0, 0, 0, 0, // call [ExitProcess]
        ];
        o.define("start", Section::Text, 0);
        let at = o.add_data(&initial.to_le_bytes());
        o.define("counter", Section::Data, at);
        o.reloc_text(3, Target::Symbol("counter".into()));
        o.reloc_text(9, Target::Symbol("counter".into()));
        o.reloc_text(19, Target::Import { dll: "kernel32.dll".into(), name: "ExitProcess".into() });
        o
    }

    #[test]
    fn zero_data_costs_no_file_bytes() {
        let opts = PeOptions { entry: "start".into(), ..Default::default() };
        let zero = link_pe(&[data_object(0)], &opts).unwrap();
        assert_eq!(zero.len(), 0x600, "the .data section has no raw bytes");
        assert_eq!(u16::from_le_bytes([zero[0x46], zero[0x47]]), 3, "three sections");
        let seven = link_pe(&[data_object(7)], &opts).unwrap();
        assert_eq!(seven.len(), 0x800, "a nonzero initial value takes one file block");
    }

    #[cfg(windows)]
    #[test]
    fn data_is_writable_and_initialized() {
        let opts = PeOptions { entry: "start".into(), ..Default::default() };
        for (initial, code) in [(0u64, 1), (41, 42)] {
            let img = link_pe(&[data_object(initial)], &opts).unwrap();
            let path = std::env::temp_dir().join(format!("juxc-link-data-{}-{initial}.exe", std::process::id()));
            std::fs::write(&path, &img).unwrap();
            let status = std::process::Command::new(&path).status().unwrap();
            let _ = std::fs::remove_file(&path);
            assert_eq!(status.code(), Some(code));
        }
    }

    #[cfg(windows)]
    #[test]
    fn the_image_runs() {
        let opts = PeOptions { entry: "start".into(), ..Default::default() };
        let img = link_pe(&[exit_object()], &opts).unwrap();
        let path = std::env::temp_dir().join(format!("juxc-link-test-{}.exe", std::process::id()));
        std::fs::write(&path, &img).unwrap();
        let status = std::process::Command::new(&path).status().unwrap();
        let _ = std::fs::remove_file(&path);
        assert_eq!(status.code(), Some(0));
    }
}
