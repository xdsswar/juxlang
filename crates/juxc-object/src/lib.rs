//! `juxc-object` — the object model of the Jux native backend.
//!
//! An [`Object`] is what the code generator produces and the linker consumes:
//! machine code in `text`, read-only bytes in `rdata`, writable bytes in
//! `data` (their initial values), the symbols they define,
//! and the relocations that still need addresses. It plays the role of Rux's
//! RCU object (`ref-only/Rux-main/Compiler/Object/Rcu`, MIT) and is
//! format-neutral: the PE, ELF and Mach-O writers all read it.
//!
//! Phase 1 needs one relocation kind, [`RelocKind::Rel32`]: a 32-bit
//! displacement from the end of the field, which is what `call rel32`,
//! `call [rip+disp32]` and `lea r, [rip+disp32]` use on x86-64. All code is
//! position-independent, so an image needs no base relocations.
//!
//! See `Architecture/JUX-NATIVE-PHASE1.md` §5.

/// Where a symbol or relocation lives.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Section {
    Text,
    RData,
    /// Writable data, such as the static fields of classes.
    Data,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Symbol {
    pub name: String,
    pub section: Section,
    pub offset: u32,
}

/// What a relocation points at.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Target {
    /// A symbol defined by some object of the link.
    Symbol(String),
    /// The import-address-table slot of `name` exported by `dll`.
    Import { dll: String, name: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RelocKind {
    /// `*(i32*)field = target + addend - (field + 4)`.
    Rel32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reloc {
    /// Section holding the field.
    pub section: Section,
    /// Offset of the 4-byte field in that section.
    pub offset: u32,
    pub target: Target,
    pub kind: RelocKind,
    pub addend: i32,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Object {
    pub text: Vec<u8>,
    pub rdata: Vec<u8>,
    pub data: Vec<u8>,
    pub symbols: Vec<Symbol>,
    pub relocs: Vec<Reloc>,
}

impl Object {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn define(&mut self, name: impl Into<String>, section: Section, offset: u32) {
        self.symbols.push(Symbol { name: name.into(), section, offset });
    }

    pub fn symbol(&self, name: &str) -> Option<&Symbol> {
        self.symbols.iter().find(|s| s.name == name)
    }

    /// Append `bytes` to `rdata` at an 8-byte boundary and return their offset.
    pub fn add_rdata(&mut self, bytes: &[u8]) -> u32 {
        while self.rdata.len() % 8 != 0 {
            self.rdata.push(0);
        }
        let at = self.rdata.len() as u32;
        self.rdata.extend_from_slice(bytes);
        at
    }

    /// Append `bytes` to `data` at an 8-byte boundary and return their offset.
    pub fn add_data(&mut self, bytes: &[u8]) -> u32 {
        while self.data.len() % 8 != 0 {
            self.data.push(0);
        }
        let at = self.data.len() as u32;
        self.data.extend_from_slice(bytes);
        at
    }

    /// Record a rel32 field at `offset` of `text`.
    pub fn reloc_text(&mut self, offset: u32, target: Target) {
        self.relocs.push(Reloc { section: Section::Text, offset, target, kind: RelocKind::Rel32, addend: 0 });
    }

    /// The imports referenced by relocations, deduplicated, in first-use order.
    pub fn imports(&self) -> Vec<(String, String)> {
        let mut out: Vec<(String, String)> = Vec::new();
        for r in &self.relocs {
            if let Target::Import { dll, name } = &r.target {
                if !out.iter().any(|(d, n)| d == dll && n == name) {
                    out.push((dll.clone(), name.clone()));
                }
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rdata_is_aligned_and_imports_dedup() {
        let mut o = Object::new();
        assert_eq!(o.add_rdata(b"abc"), 0);
        assert_eq!(o.add_rdata(b"d"), 8);
        let imp = Target::Import { dll: "kernel32.dll".into(), name: "ExitProcess".into() };
        o.reloc_text(0, imp.clone());
        o.reloc_text(8, imp);
        assert_eq!(o.imports().len(), 1);
    }
}
