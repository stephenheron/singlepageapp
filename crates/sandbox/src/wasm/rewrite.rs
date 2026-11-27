//! What the JS API needs from a module's bytes, and the module wasmi runs.
//!
//! Two changes are made to every module before wasmi sees it, so that wasmi
//! never does something the JS binding has to work around:
//!
//! - **Defined memories become imports** (from [`INTERNAL_MODULE`]), which
//!   the binding satisfies with memories over its own allocations (see
//!   `shared_memory.rs`: their bytes never move, so JS can alias them). The
//!   imports are appended after the module's own, so every memory keeps its
//!   index.
//! - **The start function becomes an export** ([`START_EXPORT`]) and the start
//!   section goes. wasmi runs a start function inside instantiation with an
//!   ordinary, non-resumable call, where an imported JS function couldn't run
//!   and fuel couldn't be checked against the deadline. The binding calls it
//!   after instantiating, like any export.
//!
//! The imports, exports and custom sections the JS API reports are read from
//! the original bytes, so neither change is visible. The input must already
//! be valid (`Module::validate`).

use wasmparser::{
    BinaryReader, CustomSectionReader, ExportSectionReader, ExternalKind, ImportSectionReader,
    MemorySectionReader, TypeRef,
};

/// The import module of the memories the binding provides.
pub(crate) const INTERNAL_MODULE: &str = "\0singlepage";
/// The export name of the module's start function.
pub(crate) const START_EXPORT: &str = "\0singlepage:start";

/// One import, as `WebAssembly.Module.imports` reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ImportDesc {
    pub module: String,
    pub name: String,
    pub kind: &'static str,
}

/// A module's shape and the bytes wasmi compiles.
#[derive(Debug)]
pub(crate) struct Shape {
    /// The rewritten module.
    pub bytes: Vec<u8>,
    pub imports: Vec<ImportDesc>,
    /// `(name, kind)`, as `WebAssembly.Module.exports` reports them.
    pub exports: Vec<(String, &'static str)>,
    /// `(name, contents)`.
    pub custom: Vec<(String, Vec<u8>)>,
    /// The defined memories, `(minimum, maximum)` in pages, now the trailing
    /// imports from [`INTERNAL_MODULE`].
    pub memories: Vec<(u32, Option<u32>)>,
    /// Whether the module had a start function ([`START_EXPORT`]).
    pub start: bool,
}

const IMPORT: u8 = 2;
const MEMORY: u8 = 5;
const EXPORT: u8 = 7;
const START: u8 = 8;
const CUSTOM: u8 = 0;
const TYPE: u8 = 1;

fn kind_name(kind: ExternalKind) -> &'static str {
    match kind {
        ExternalKind::Func => "function",
        ExternalKind::Table => "table",
        ExternalKind::Memory => "memory",
        ExternalKind::Global => "global",
        ExternalKind::Tag => "tag",
    }
}

fn read_u32(bytes: &[u8], pos: &mut usize) -> Result<u32, String> {
    let mut out: u32 = 0;
    for shift in (0..35).step_by(7) {
        let b = *bytes.get(*pos).ok_or("unexpected end of the module")?;
        *pos += 1;
        out |= u32::from(b & 0x7f) << shift;
        if b & 0x80 == 0 {
            return Ok(out);
        }
    }
    Err("malformed LEB128 number".to_owned())
}

fn write_u32(out: &mut Vec<u8>, mut v: u32) {
    loop {
        let b = (v & 0x7f) as u8;
        v >>= 7;
        if v == 0 {
            out.push(b);
            return;
        }
        out.push(b | 0x80);
    }
}

fn write_name(out: &mut Vec<u8>, s: &str) {
    write_u32(out, s.len() as u32);
    out.extend_from_slice(s.as_bytes());
}

fn write_section(out: &mut Vec<u8>, id: u8, content: &[u8]) {
    out.push(id);
    write_u32(out, content.len() as u32);
    out.extend_from_slice(content);
}

/// A vector section's contents: its count and the bytes of its entries.
fn split_vec(content: &[u8]) -> Result<(u32, &[u8]), String> {
    let mut pos = 0;
    let n = read_u32(content, &mut pos)?;
    Ok((n, &content[pos..]))
}

fn err(e: wasmparser::BinaryReaderError) -> String {
    e.to_string()
}

/// Read and rewrite `wasm` (valid module bytes).
pub(crate) fn rewrite(wasm: &[u8]) -> Result<Shape, String> {
    if wasm.len() < 8 || &wasm[..4] != b"\0asm" {
        return Err("not a WebAssembly module".to_owned());
    }
    let mut sections: Vec<(u8, std::ops::Range<usize>)> = Vec::new();
    let mut pos = 8;
    while pos < wasm.len() {
        let id = wasm[pos];
        pos += 1;
        let len = read_u32(wasm, &mut pos)? as usize;
        let end = pos
            .checked_add(len)
            .filter(|&e| e <= wasm.len())
            .ok_or("section out of bounds")?;
        sections.push((id, pos..end));
        pos = end;
    }

    let mut shape = Shape {
        bytes: Vec::with_capacity(wasm.len() + 64),
        imports: Vec::new(),
        exports: Vec::new(),
        custom: Vec::new(),
        memories: Vec::new(),
        start: false,
    };
    let mut start_func = None;
    for (id, range) in &sections {
        let reader = BinaryReader::new(&wasm[range.clone()], range.start);
        match *id {
            IMPORT => {
                for import in ImportSectionReader::new(reader).map_err(err)? {
                    let import = import.map_err(err)?;
                    let kind = match import.ty {
                        TypeRef::Func(_) => "function",
                        TypeRef::Table(_) => "table",
                        TypeRef::Memory(_) => "memory",
                        TypeRef::Global(_) => "global",
                        TypeRef::Tag(_) => "tag",
                    };
                    shape.imports.push(ImportDesc {
                        module: import.module.to_owned(),
                        name: import.name.to_owned(),
                        kind,
                    });
                }
            }
            MEMORY => {
                for memory in MemorySectionReader::new(reader).map_err(err)? {
                    let m = memory.map_err(err)?;
                    if m.memory64 || m.shared || m.page_size_log2.is_some() {
                        return Err("unsupported memory type".to_owned());
                    }
                    let min = u32::try_from(m.initial).map_err(|_| "memory too large")?;
                    let max = m
                        .maximum
                        .map(u32::try_from)
                        .transpose()
                        .map_err(|_| "memory too large")?;
                    shape.memories.push((min, max));
                }
            }
            EXPORT => {
                for export in ExportSectionReader::new(reader).map_err(err)? {
                    let export = export.map_err(err)?;
                    shape
                        .exports
                        .push((export.name.to_owned(), kind_name(export.kind)));
                }
            }
            START => {
                let mut p = range.start;
                start_func = Some(read_u32(wasm, &mut p)?);
            }
            CUSTOM => {
                let c = CustomSectionReader::new(reader).map_err(err)?;
                shape.custom.push((c.name().to_owned(), c.data().to_vec()));
            }
            _ => {}
        }
    }
    shape.start = start_func.is_some();

    // The trailing internal memory imports.
    let mut internal = Vec::new();
    for &(min, max) in &shape.memories {
        write_name(&mut internal, INTERNAL_MODULE);
        write_name(&mut internal, "memory");
        internal.push(0x02);
        match max {
            None => {
                internal.push(0x00);
                write_u32(&mut internal, min);
            }
            Some(max) => {
                internal.push(0x01);
                write_u32(&mut internal, min);
                write_u32(&mut internal, max);
            }
        }
    }
    let n_internal = shape.memories.len() as u32;
    let mut hidden = Vec::new();
    if let Some(f) = start_func {
        write_name(&mut hidden, START_EXPORT);
        hidden.push(0x00);
        write_u32(&mut hidden, f);
    }

    let out = &mut shape.bytes;
    out.extend_from_slice(&wasm[..8]);
    let mut imports_done = n_internal == 0;
    let mut exports_done = start_func.is_none();
    let emit_imports = |out: &mut Vec<u8>, prefix: Option<&[u8]>| -> Result<(), String> {
        let (n, entries) = match prefix {
            Some(c) => split_vec(c)?,
            None => (0, &[][..]),
        };
        let mut content = Vec::with_capacity(entries.len() + internal.len() + 5);
        write_u32(&mut content, n + n_internal);
        content.extend_from_slice(entries);
        content.extend_from_slice(&internal);
        write_section(out, IMPORT, &content);
        Ok(())
    };
    let emit_exports = |out: &mut Vec<u8>, prefix: Option<&[u8]>| -> Result<(), String> {
        let (n, entries) = match prefix {
            Some(c) => split_vec(c)?,
            None => (0, &[][..]),
        };
        let mut content = Vec::with_capacity(entries.len() + hidden.len() + 5);
        write_u32(&mut content, n + 1);
        content.extend_from_slice(entries);
        content.extend_from_slice(&hidden);
        write_section(out, EXPORT, &content);
        Ok(())
    };
    for (id, range) in &sections {
        let content = &wasm[range.clone()];
        // The import section comes before every non-custom section but the
        // type section; add one where the module has none.
        if !imports_done && *id != CUSTOM && *id != TYPE && *id != IMPORT {
            emit_imports(out, None)?;
            imports_done = true;
        }
        match *id {
            IMPORT if !imports_done => {
                emit_imports(out, Some(content))?;
                imports_done = true;
            }
            MEMORY => {}
            EXPORT if !exports_done => {
                emit_exports(out, Some(content))?;
                exports_done = true;
            }
            START => {
                // The export section comes right before the start section.
                if !exports_done {
                    emit_exports(out, None)?;
                    exports_done = true;
                }
            }
            _ => write_section(out, *id, content),
        }
    }
    if !imports_done {
        emit_imports(out, None)?;
    }
    Ok(shape)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    fn check(wat: &str) -> Shape {
        let wasm = wat::parse_str(wat).unwrap();
        let shape = rewrite(&wasm).unwrap();
        wasmparser::Validator::new()
            .validate_all(&shape.bytes)
            .unwrap();
        shape
    }

    #[test]
    fn moves_defined_memories_to_trailing_imports() {
        let s = check(
            r#"(module
                (import "env" "f" (func))
                (import "env" "m" (memory 1))
                (memory (export "mem") 2 10)
                (memory 0)
                (data (memory 1) (i32.const 0) "hi"))"#,
        );
        assert_eq!(s.memories, vec![(2, Some(10)), (0, None)]);
        assert_eq!(s.imports.len(), 2);
        let wm = wasmparser::Parser::new(0);
        let mut imports = Vec::new();
        for p in wm.parse_all(&s.bytes) {
            if let wasmparser::Payload::ImportSection(r) = p.unwrap() {
                for i in r {
                    let i = i.unwrap();
                    imports.push((i.module.to_owned(), i.name.to_owned()));
                }
            }
        }
        assert_eq!(imports.len(), 4);
        assert_eq!(imports[2].0, INTERNAL_MODULE);
    }

    #[test]
    fn adds_an_import_section_where_there_was_none() {
        let s = check(r#"(module (type (func)) (memory 1) (func (type 0)) (export "f" (func 0)))"#);
        assert_eq!(s.memories, vec![(1, None)]);
        assert!(s.imports.is_empty());
    }

    #[test]
    fn turns_the_start_function_into_an_export() {
        let s = check(r#"(module (func $s) (start $s))"#);
        assert!(s.start);
        assert!(s.exports.is_empty());
        let s = check(r#"(module (func $s) (func (export "g")) (start $s))"#);
        assert_eq!(s.exports, vec![("g".to_owned(), "function")]);
        let mut names = Vec::new();
        for p in wasmparser::Parser::new(0).parse_all(&s.bytes) {
            match p.unwrap() {
                wasmparser::Payload::ExportSection(r) => {
                    names.extend(r.into_iter().map(|e| e.unwrap().name.to_owned()))
                }
                wasmparser::Payload::StartSection { .. } => panic!("start section kept"),
                _ => {}
            }
        }
        assert_eq!(names, vec!["g".to_owned(), START_EXPORT.to_owned()]);
    }

    #[test]
    fn reads_custom_sections() {
        let mut wasm = wat::parse_str("(module)").unwrap();
        wasm.extend_from_slice(&[0, 6, 4, b'n', b'a', b'm', b'x', 7]);
        let s = rewrite(&wasm).unwrap();
        assert_eq!(s.custom, vec![("namx".to_owned(), vec![7])]);
    }
}
