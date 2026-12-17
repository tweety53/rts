//! Instruments a wasm module so a page can tell which of the project's functions ran.
//!
//! Every function whose code the source map traces to a file of the project gets a slot: one
//! byte of a memory the module gains and exports as `rts_hits`. On entry the function sets its
//! byte. The instructions are added in front of each body as raw bytes and nothing else is
//! re-encoded, so every proposal the module uses (GC, exceptions, strings) passes through
//! unchanged. The memory is an extra one, so a module that has a memory of its own needs the
//! multi-memory proposal, which every current browser has.
//!
//! What the compiler generates (data class members, serializers, coroutine set-up) has no place in
//! the source map. Such a function gets a slot when its name alone says which file it belongs to
//! (`named`).

use std::collections::HashMap;
use std::ops::Range;

use anyhow::{Context, Result, bail};
use wasmparser::{
    BinaryReader, CodeSectionReader, ImportSectionReader, MemorySectionReader, Name,
    NameSectionReader, TypeRef,
};

use super::sourcemap::SourceMap;

/// The export a page reads the hits from.
pub const HITS_EXPORT: &str = "rts_hits";

const HEADER: [u8; 8] = [0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00];
const CUSTOM: u8 = 0;
const IMPORT: u8 = 2;
const MEMORY: u8 = 5;
const EXPORT: u8 = 7;
const CODE: u8 = 10;
const PAGE: usize = 65536;

pub struct Instrumented {
    pub wasm: Vec<u8>,
    /// Per slot, the project files its function's code came from (indices into `files`).
    pub slots: Vec<Vec<u32>>,
    /// The project files that some slot came from.
    pub files: Vec<String>,
    /// Per slot, the index of its function.
    pub slot_functions: Vec<u32>,
    /// Functions in the module, imported ones included.
    pub functions: usize,
}

impl Instrumented {
    /// The functions of these slots. Slots out of range are an error: the hits came from
    /// another build.
    pub fn functions_of(&self, slots: &[u32]) -> Result<Vec<u32>> {
        slots
            .iter()
            .map(|&slot| {
                self.slot_functions
                    .get(slot as usize)
                    .copied()
                    .with_context(|| format!("hit slot {slot} is not one this build has"))
            })
            .collect()
    }
}

/// One section: its id and where its contents are.
pub struct Section {
    pub id: u8,
    pub contents: Range<usize>,
}

/// Instruments every function whose code the source map traces to a source for which `own`
/// says yes, and every other one for which `named` finds files of the project by its name.
pub fn instrument(
    wasm: &[u8],
    map: &SourceMap,
    own: &dyn Fn(&str) -> bool,
    named: &dyn Fn(&str) -> Vec<String>,
) -> Result<Instrumented> {
    if wasm.get(..8) != Some(&HEADER[..]) {
        bail!("not a wasm module (version 1)");
    }
    let sections = sections(wasm)?;
    let reader =
        |s: &Section| BinaryReader::new(&wasm[s.contents.clone()], s.contents.start as u64);

    let (mut imported_functions, mut memories) = (0u32, 0u32);
    let mut names: HashMap<u32, &str> = HashMap::new();
    for section in &sections {
        match section.id {
            IMPORT => {
                for import in ImportSectionReader::new(reader(section))?.into_imports() {
                    match import?.ty {
                        TypeRef::Func(_) | TypeRef::FuncExact(_) => imported_functions += 1,
                        TypeRef::Memory(_) => memories += 1,
                        _ => {}
                    }
                }
            }
            MEMORY => memories += MemorySectionReader::new(reader(section))?.count(),
            CUSTOM if custom_name(wasm, section)?.0 == "name" => {
                let (_, contents) = custom_name(wasm, section)?;
                for part in NameSectionReader::new(BinaryReader::new(
                    &wasm[contents.clone()],
                    contents.start as u64,
                )) {
                    // A malformed name section only costs the names.
                    let Ok(Name::Function(functions)) = part else {
                        continue;
                    };
                    for naming in functions.into_iter().flatten() {
                        names.insert(naming.index, naming.name);
                    }
                }
            }
            _ => {}
        }
    }

    // The map's sources that are the project's, numbered in the order they come.
    let mut files = Vec::new();
    let mut index_of: HashMap<String, u32> = HashMap::new();
    let mut number = |file: &str, files: &mut Vec<String>| -> u32 {
        *index_of.entry(file.to_string()).or_insert_with(|| {
            files.push(file.to_string());
            files.len() as u32 - 1
        })
    };
    let file_of: Vec<Option<u32>> = map
        .sources
        .iter()
        .map(|source| own(source).then(|| number(source, &mut files)))
        .collect();

    let memory = memories;
    let mut slots = Vec::new();
    let mut slot_functions = Vec::new();
    let mut out = HEADER.to_vec();
    let mut memory_added = false;
    let mut functions = imported_functions as usize;
    for section in &sections {
        // The new memory goes in the memory section, or in a new one where it would stand.
        if !memory_added && section.id != CUSTOM && rank(section.id) > rank(MEMORY) {
            write_section(&mut out, MEMORY, &with_one_more(&[], 0, &memory_type(0))?);
            memory_added = true;
        }
        let contents = &wasm[section.contents.clone()];
        match section.id {
            MEMORY => {
                let count = MemorySectionReader::new(reader(section))?.count();
                write_section(
                    &mut out,
                    MEMORY,
                    &with_one_more(contents, count, &memory_type(0))?,
                );
                memory_added = true;
            }
            EXPORT => {
                let count = wasmparser::ExportSectionReader::new(reader(section))?.count();
                let mut export = name_bytes(HITS_EXPORT);
                export.push(0x02);
                leb(&mut export, memory as u64);
                write_section(&mut out, EXPORT, &with_one_more(contents, count, &export)?);
            }
            CODE => {
                let bodies = CodeSectionReader::new(reader(section))?;
                functions += bodies.count() as usize;
                let mut code = Vec::with_capacity(contents.len() + bodies.count() as usize * 8);
                leb(&mut code, bodies.count() as u64);
                for (i, body) in bodies.into_iter().enumerate() {
                    let body = body?;
                    let range = body.range();
                    let ops = body.get_binary_reader_for_operators()?.original_position();
                    let index = imported_functions + i as u32;
                    let name = names.get(&index).copied();
                    let mut own_files: Vec<u32> = map
                        .sources_in(range.clone())
                        .filter_map(|s| file_of.get(s as usize).copied().flatten())
                        .collect();
                    if own_files.is_empty() {
                        for file in name.map(named).unwrap_or_default() {
                            own_files.push(number(&file, &mut files));
                        }
                    }
                    let (start, ops, end) =
                        (range.start as usize, ops as usize, range.end as usize);
                    if own_files.is_empty() {
                        leb(&mut code, (end - start) as u64);
                        code.extend_from_slice(&wasm[start..end]);
                        continue;
                    }
                    own_files.sort();
                    own_files.dedup();
                    let prologue = mark(slots.len() as u32, memory);
                    slots.push(own_files);
                    slot_functions.push(index);
                    leb(&mut code, (end - start + prologue.len()) as u64);
                    code.extend_from_slice(&wasm[start..ops]);
                    code.extend_from_slice(&prologue);
                    code.extend_from_slice(&wasm[ops..end]);
                }
                write_section(&mut out, CODE, &code);
            }
            id => write_section(&mut out, id, contents),
        }
    }
    if !sections.iter().any(|s| s.id == EXPORT) {
        bail!("the module has no export section to export the hits from");
    }
    if slots.is_empty() {
        bail!("no function of the module comes from a file of the project");
    }
    // The memory was written with room for nothing; now that the slots are known, size it.
    let pages = slots.len().div_ceil(PAGE).max(1);
    let out = resize_memory(out, pages)?;
    Ok(Instrumented {
        wasm: out,
        slots,
        files,
        slot_functions,
        functions,
    })
}

/// The instructions that set a slot's byte in memory `memory`: `i32.const slot; i32.const 1;
/// i32.store8`.
fn mark(slot: u32, memory: u32) -> Vec<u8> {
    let mut code = vec![0x41];
    sleb(&mut code, slot as i64);
    code.extend([0x41, 0x01, 0x3a]);
    if memory == 0 {
        code.extend([0x00, 0x00]);
    } else {
        // Alignment with bit 6 set says a memory index follows.
        code.push(0x40);
        leb(&mut code, memory as u64);
        code.push(0x00);
    }
    code
}

/// A memory type with no maximum, `pages` big. Written with a fixed-width size so it can be
/// changed in place once the number of slots is known.
fn memory_type(pages: usize) -> Vec<u8> {
    let mut bytes = vec![0x00];
    fixed_leb(&mut bytes, pages as u32);
    bytes
}

/// The memory added is the last entry of the memory section; its size is the last 5 bytes.
fn resize_memory(mut wasm: Vec<u8>, pages: usize) -> Result<Vec<u8>> {
    let sections = sections(&wasm)?;
    let memory = sections
        .iter()
        .find(|s| s.id == MEMORY)
        .context("the memory section went missing")?;
    let at = memory.contents.end - 5;
    let mut size = Vec::new();
    fixed_leb(&mut size, pages as u32);
    wasm[at..memory.contents.end].copy_from_slice(&size);
    Ok(wasm)
}

/// A vector section's contents with one more entry at the end.
fn with_one_more(contents: &[u8], count: u32, entry: &[u8]) -> Result<Vec<u8>> {
    let mut reader = BinaryReader::new(contents, 0);
    if !contents.is_empty() {
        reader.read_var_u32()?;
    }
    let rest = &contents[reader.original_position() as usize..];
    let mut out = Vec::with_capacity(contents.len() + entry.len() + 5);
    leb(&mut out, count as u64 + 1);
    out.extend_from_slice(rest);
    out.extend_from_slice(entry);
    Ok(out)
}

/// The sections of a module, in order.
pub fn sections(wasm: &[u8]) -> Result<Vec<Section>> {
    let mut out = Vec::new();
    let mut reader = BinaryReader::new(&wasm[8..], 8);
    while !reader.eof() {
        let id = reader.read_u8()?;
        let size = reader.read_var_u32()? as usize;
        let start = reader.original_position() as usize;
        if start + size > wasm.len() {
            bail!("section {id} runs past the end of the module");
        }
        reader.read_bytes(size)?;
        out.push(Section {
            id,
            contents: start..start + size,
        });
    }
    Ok(out)
}

/// A custom section's name and where its data starts.
fn custom_name<'a>(wasm: &'a [u8], section: &Section) -> Result<(&'a str, Range<usize>)> {
    let mut reader = BinaryReader::new(
        &wasm[section.contents.clone()],
        section.contents.start as u64,
    );
    let name = reader.read_string()?;
    Ok((
        name,
        reader.original_position() as usize..section.contents.end,
    ))
}

/// Where a section of this id stands among the others; custom sections stand anywhere.
fn rank(id: u8) -> u8 {
    match id {
        13 => 6, // tags come between memories and globals
        6..=9 => id + 1,
        12 => 11, // data count comes before code
        10 => 12,
        11 => 13,
        _ => id,
    }
}

fn write_section(out: &mut Vec<u8>, id: u8, contents: &[u8]) {
    out.push(id);
    leb(out, contents.len() as u64);
    out.extend_from_slice(contents);
}

fn name_bytes(name: &str) -> Vec<u8> {
    let mut out = Vec::new();
    leb(&mut out, name.len() as u64);
    out.extend_from_slice(name.as_bytes());
    out
}

fn leb(out: &mut Vec<u8>, mut value: u64) {
    loop {
        let byte = (value & 0x7f) as u8;
        value >>= 7;
        if value == 0 {
            out.push(byte);
            return;
        }
        out.push(byte | 0x80);
    }
}

fn fixed_leb(out: &mut Vec<u8>, value: u32) {
    for i in 0..5 {
        let byte = ((value >> (7 * i)) & 0x7f) as u8;
        out.push(if i < 4 { byte | 0x80 } else { byte });
    }
}

fn sleb(out: &mut Vec<u8>, mut value: i64) {
    loop {
        let byte = (value & 0x7f) as u8;
        value >>= 7;
        let done = (value == 0 && byte & 0x40 == 0) || (value == -1 && byte & 0x40 != 0);
        if done {
            out.push(byte);
            return;
        }
        out.push(byte | 0x80);
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// A function body without locals: `ops`, then `end`.
    pub fn body(ops: &[u8]) -> Vec<u8> {
        let mut out = vec![0x00];
        out.extend_from_slice(ops);
        out.push(0x0b);
        out
    }

    /// A module of functions of type `() -> ()` and mutable `i32` globals, all named.
    pub fn module_with(functions: &[(&str, Vec<u8>)], globals: &[&str]) -> Vec<u8> {
        let inits: Vec<(&str, Vec<u8>)> = globals
            .iter()
            .map(|name| (*name, vec![0x41, 0x00, 0x0b]))
            .collect();
        module_with_inits(functions, &inits)
    }

    /// Like `module_with`, with each global's initializer given (ending in `end`).
    pub fn module_with_inits(functions: &[(&str, Vec<u8>)], inits: &[(&str, Vec<u8>)]) -> Vec<u8> {
        let globals: Vec<&str> = inits.iter().map(|(name, _)| *name).collect();
        let mut m = HEADER.to_vec();
        write_section(&mut m, 1, &[0x01, 0x60, 0x00, 0x00]);
        let mut types = vec![functions.len() as u8];
        types.extend(functions.iter().map(|_| 0x00));
        write_section(&mut m, 3, &types);
        let mut global = vec![globals.len() as u8];
        for (_, init) in inits {
            global.extend([0x7f, 0x01]);
            global.extend(init);
        }
        write_section(&mut m, 6, &global);
        let mut code = Vec::new();
        leb(&mut code, functions.len() as u64);
        for (_, body) in functions {
            leb(&mut code, body.len() as u64);
            code.extend_from_slice(body);
        }
        write_section(&mut m, CODE, &code);
        let mut names = name_bytes("name");
        for (id, list) in [
            (1u8, functions.iter().map(|f| f.0).collect::<Vec<_>>()),
            (7, globals.to_vec()),
        ] {
            if list.is_empty() {
                continue;
            }
            let mut map = Vec::new();
            leb(&mut map, list.len() as u64);
            for (i, name) in list.iter().enumerate() {
                leb(&mut map, i as u64);
                map.extend(name_bytes(name));
            }
            names.push(id);
            leb(&mut names, map.len() as u64);
            names.extend(map);
        }
        write_section(&mut m, CUSTOM, &names);
        m
    }

    /// A module importing a memory, with two functions of type `() -> ()` and a name section.
    /// The first body sits at file offset `FIRST_BODY`, the second right after it.
    fn module() -> Vec<u8> {
        let mut m = HEADER.to_vec();
        write_section(&mut m, 1, &[0x01, 0x60, 0x00, 0x00]);
        let mut import = vec![0x01];
        import.extend(name_bytes("env"));
        import.extend(name_bytes("memory"));
        import.extend([0x02, 0x00, 0x01]);
        write_section(&mut m, IMPORT, &import);
        write_section(&mut m, 3, &[0x02, 0x00, 0x00]);
        let mut export = vec![0x01];
        export.extend(name_bytes("f"));
        export.extend([0x00, 0x00]);
        write_section(&mut m, EXPORT, &export);
        // Two bodies: no locals, `nop`, `end`.
        write_section(
            &mut m,
            CODE,
            &[0x02, 0x03, 0x00, 0x01, 0x0b, 0x03, 0x00, 0x01, 0x0b],
        );
        let mut names = name_bytes("name");
        let mut functions = vec![0x02, 0x00];
        functions.extend(name_bytes("com.acme.f"));
        functions.push(0x01);
        functions.extend(name_bytes("lib.g"));
        names.push(0x01);
        leb(&mut names, functions.len() as u64);
        names.extend(functions);
        write_section(&mut m, CUSTOM, &names);
        m
    }

    fn first_body(m: &[u8]) -> u64 {
        let code = sections(m)
            .unwrap()
            .into_iter()
            .find(|s| s.id == CODE)
            .unwrap();
        code.contents.start as u64 + 2 // count, body size
    }

    #[test]
    fn marks_only_the_functions_traced_to_the_project() {
        let m = module();
        let at = first_body(&m);
        let map = SourceMap {
            sources: vec!["shared/src/A.kt".into(), "stdlib/B.kt".into()],
            // The first body's `nop` from A, the second's from B.
            segments: vec![(at + 1, 0), (at + 4, 1)],
        };
        let own = |s: &str| s.starts_with("shared/");
        let nothing = |_: &str| Vec::new();
        let out = instrument(&m, &map, &own, &nothing).unwrap();
        assert_eq!(out.files, ["shared/src/A.kt"]);
        assert_eq!(out.slots.len(), 1);

        // Placed by its name, the second function gets a slot too.
        let named = |n: &str| match n {
            "lib.g" => vec!["shared/src/G.kt".to_string(), "shared/src/A.kt".to_string()],
            _ => Vec::new(),
        };
        let by_name = instrument(&m, &map, &own, &named).unwrap();
        assert_eq!(by_name.files, ["shared/src/A.kt", "shared/src/G.kt"]);
        assert_eq!(by_name.slots, [vec![0], vec![0, 1]]);
        assert_eq!(out.functions, 2);
        assert_eq!(out.functions_of(&[0]).unwrap(), [0]);
        assert!(out.functions_of(&[1]).is_err());

        let sections = sections(&out.wasm).unwrap();
        let ids: Vec<u8> = sections.iter().map(|s| s.id).collect();
        assert_eq!(ids, [1, IMPORT, 3, MEMORY, EXPORT, CODE, CUSTOM]);
        let memory = &out.wasm[sections[3].contents.clone()];
        assert_eq!(memory, [0x01, 0x00, 0x81, 0x80, 0x80, 0x80, 0x00]);
        let export = &out.wasm[sections[4].contents.clone()];
        assert_eq!(export[0], 2);
        assert!(export.ends_with(&[
            0x08, b'r', b't', b's', b'_', b'h', b'i', b't', b's', 0x02, 0x01
        ]));
        // The imported memory is memory 0, so the store names memory 1.
        let code = &out.wasm[sections[5].contents.clone()];
        assert_eq!(
            code,
            [
                0x02, 0x0b, 0x00, 0x41, 0x00, 0x41, 0x01, 0x3a, 0x40, 0x01, 0x00, 0x01, 0x0b, 0x03,
                0x00, 0x01, 0x0b
            ]
        );
    }

    #[test]
    fn a_module_with_nothing_of_the_project_is_refused() {
        let m = module();
        let map = SourceMap {
            sources: vec!["stdlib/B.kt".into()],
            segments: vec![(first_body(&m) + 1, 0)],
        };
        let own = |s: &str| s.starts_with("shared/");
        assert!(instrument(&m, &map, &own, &|_| Vec::new()).is_err());
    }

    #[test]
    fn encodes_signed_and_unsigned_numbers() {
        let mut out = Vec::new();
        sleb(&mut out, 63);
        sleb(&mut out, 64);
        sleb(&mut out, 200_000);
        assert_eq!(out, [0x3f, 0xc0, 0x00, 0xc0, 0x9a, 0x0c]);
        let mut out = Vec::new();
        leb(&mut out, 624_485);
        assert_eq!(out, [0xe5, 0x8e, 0x26]);
    }
}
