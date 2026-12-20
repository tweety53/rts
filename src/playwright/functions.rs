//! A key per function of a wasm build that stays the same from one build to the next while the
//! function's code does, so a test can be judged by the functions it ran.
//!
//! A function is named by the name section, and its key is a hash of its body read operator by
//! operator, with every reference to something by index replaced by what it is:
//!
//! | Reference | Replaced by |
//! |-----------|-------------|
//! | function (`call`, `return_call`, `ref.func`) | its name, or an import's `module.field` |
//! | global (`global.get`, `global.set`) | its name, or an import's `module.field` |
//! | type (struct, array, function, block and reference types) | its name in the name section when no other type has it, else a hash of its structure with the types it refers to replaced the same way (three levels deep) |
//! | string literal id (`i32.const` before `global.get <literal>; call _stringLiteral…`) | nothing: the global names the literal |
//! | data segment (`array.new_data`, `memory.init`, …) | a hash of the segment's bytes |
//! | class id (`i64.const` of the id a class's `<class>_rtti` global carries) | the class's name |
//! | interface id (`i64.const` of an id in the interfaces a `_rtti` global lists) | `interface`: no name says which |
//! | tag (`throw`, `catch`) | its name, or an import's `module.field` |
//!
//! The compiler numbers classes and interfaces with ids that change for most of them when any
//! class is added or renamed, so an id cannot stand for itself. An interface has no global of its
//! own to name it, so a change from one interface to another in an `is` check goes unseen unless
//! something else in the body changes with it.
//!
//! Two things that cannot change what a test sees are left out of a key:
//!
//! - The text of a string literal passed straight to Compose's source information calls
//!   (`sourceInformation`, `sourceInformationMarkerStart`, `traceEventStart`): it holds source
//!   lines and offsets for tooling and tracing, so an edit above a function shifts it without
//!   changing what the function does.
//! - A constant stored in a global nothing reads: it is not imported or exported, and no
//!   initializer, element segment or function that can run (one something calls, refers to,
//!   exports or starts with) reads it, so the store has no effect (an unused private property,
//!   whose getter nothing calls). Only a constant operand (or a string literal) is dropped with the
//!   store; a store of anything computed stays.
//!
//! The function's own type is part of its key. Locals, labels, struct fields, alignments,
//! offsets, tables, element segments and other constants stay as they are: they say what the
//! code does, not where something else landed. A reference with nothing stable to say what it
//! is (no name, an element segment) keeps its index, so a shift makes the function count as
//! changed: what cannot be told is taken to have changed. A body the reader cannot decode is
//! keyed by its bytes, for the same reason.
//!
//! A function is found again in another build by its name; when several functions share it
//! (lambdas, overloads), by its name and the start of its key, so a change to one of them
//! makes it missing, which counts as changed.
//!
//! The key of a function also takes in the keys of the functions it calls that have no slot
//! of their own but belong to the project (`follow`): code the compiler generates runs without
//! being seen, so its change has to show in its callers. Callees with a slot are left out: if
//! one ran, it is a hit of its own; if it did not, it does not matter. Library code is left out
//! too; the build files that pin it are watched as files.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::ops::Range;

use anyhow::Result;
use wasmparser::{
    BinaryReader, CodeSectionReader, DataSectionReader, ElementItems, ElementSectionReader,
    ExportSectionReader, ExternalKind, FunctionBody, FunctionSectionReader, GlobalSectionReader,
    ImportSectionReader, Name, NameSectionReader, Operator, OperatorsReader, TypeRef,
    TypeSectionReader,
};

use crate::hash::{Digest, of_bytes};
use regex::Regex;
use std::sync::LazyLock;

/// A wasm build's functions, with keys computed on demand.
pub struct Functions {
    wasm: Vec<u8>,
    /// Per function index: its name (from the name section, or an import's `module.field`).
    names: Vec<Option<String>>,
    /// Per function index: the type it has.
    types: Vec<u32>,
    /// Per defined function, from the first after the imports: where its body is.
    bodies: Vec<Range<usize>>,
    imported: u32,
    type_names: HashMap<u32, String>,
    global_names: HashMap<u32, String>,
    tag_names: HashMap<u32, String>,
    data: Vec<String>,
    /// Globals something can read: imported, exported, or read by a `global.get` anywhere.
    read_globals: HashSet<u32>,
    /// Class and interface ids, and what stands for them in a key.
    type_ids: HashMap<i64, String>,
    /// The stable name of every function that has one, and the function it names.
    by_key: HashMap<String, u32>,
    keys: Vec<Option<String>>,
    /// Functions whose callers take their key in.
    followed: Vec<bool>,
    cache: RefCell<HashMap<u32, String>>,
}

impl Functions {
    /// Reads a build. `follow` says by name which functions without a slot a caller's key takes
    /// in; `slotted` which functions have a slot.
    pub fn read(
        wasm: Vec<u8>,
        slotted: &dyn Fn(u32) -> bool,
        follow: &dyn Fn(&str) -> bool,
    ) -> Result<Functions> {
        let mut names: Vec<Option<String>> = Vec::new();
        let mut types = Vec::new();
        let mut bodies = Vec::new();
        let mut type_names = HashMap::new();
        let mut global_names = HashMap::new();
        let mut tag_names = HashMap::new();
        let mut data = Vec::new();
        let mut type_texts = Vec::new();
        let mut imported = 0;
        let (mut globals, mut tags) = (0u32, 0u32);
        let mut function_names: HashMap<u32, String> = HashMap::new();
        // Per defined global: the ids its initializer lists, and the class id it carries.
        let mut global_ids: Vec<(u32, Vec<i64>, Option<i64>)> = Vec::new();
        // What is read or called from outside any function body, and per body what it reads and calls.
        let mut roots = Refs::default();
        let mut body_refs: Vec<Refs> = Vec::new();
        let mut start = None;
        for section in super::wasm::sections(&wasm)? {
            let contents = &wasm[section.contents.clone()];
            let reader = || BinaryReader::new(contents, section.contents.start as u64);
            match section.id {
                2 => {
                    for import in ImportSectionReader::new(reader())?.into_imports() {
                        let import = import?;
                        let name = format!("{}.{}", import.module, import.name);
                        match import.ty {
                            TypeRef::Func(t) | TypeRef::FuncExact(t) => {
                                names.push(Some(name));
                                types.push(t);
                                imported += 1;
                            }
                            TypeRef::Global(_) => {
                                roots.globals.insert(globals);
                                global_names.insert(globals, without_checkout_paths(&name));
                                globals += 1;
                            }
                            TypeRef::Tag(_) => {
                                tag_names.insert(tags, name);
                                tags += 1;
                            }
                            _ => {}
                        }
                    }
                }
                1 => {
                    for group in TypeSectionReader::new(reader())? {
                        for ty in group?.into_types() {
                            type_texts.push(format!("{ty}"));
                        }
                    }
                }
                3 => {
                    for t in FunctionSectionReader::new(reader())? {
                        types.push(t?);
                        names.push(None);
                    }
                }
                6 => {
                    for global in GlobalSectionReader::new(reader())? {
                        let init = global?.init_expr;
                        roots.add(init.get_operators_reader())?;
                        let (listed, own) = ids_of(init.get_operators_reader())?;
                        if !listed.is_empty() || own.is_some() {
                            global_ids.push((globals, listed, own));
                        }
                        globals += 1;
                    }
                }
                7 => {
                    for export in ExportSectionReader::new(reader())? {
                        let export = export?;
                        match export.kind {
                            ExternalKind::Global => roots.globals.insert(export.index),
                            ExternalKind::Func | ExternalKind::FuncExact => {
                                roots.functions.insert(export.index)
                            }
                            _ => false,
                        };
                    }
                }
                9 => {
                    for element in ElementSectionReader::new(reader())? {
                        match element?.items {
                            ElementItems::Functions(functions) => {
                                for function in functions {
                                    roots.functions.insert(function?);
                                }
                            }
                            ElementItems::Expressions(_, exprs) => {
                                for expr in exprs {
                                    roots.add(expr?.get_operators_reader())?;
                                }
                            }
                        }
                    }
                }
                10 => {
                    for body in CodeSectionReader::new(reader())? {
                        let body = body?;
                        let mut refs = Refs::default();
                        refs.add(body.get_operators_reader()?)?;
                        body_refs.push(refs);
                        let range = body.range();
                        bodies.push(range.start as usize..range.end as usize);
                    }
                }
                8 => start = Some(reader().read_var_u32()?),
                11 => {
                    for segment in DataSectionReader::new(reader())? {
                        data.push(of_bytes(segment?.data));
                    }
                }
                0 => {
                    let mut custom = reader();
                    if custom.read_string()? != "name" {
                        continue;
                    }
                    let start = custom.original_position() as usize;
                    let names_reader =
                        BinaryReader::new(&wasm[start..section.contents.end], start as u64);
                    for part in NameSectionReader::new(names_reader) {
                        let (map, target) = match part {
                            Ok(Name::Function(map)) => (map, &mut function_names),
                            Ok(Name::Type(map)) => (map, &mut type_names),
                            Ok(Name::Global(map)) => (map, &mut global_names),
                            Ok(Name::Tag(map)) => (map, &mut tag_names),
                            _ => continue,
                        };
                        for naming in map.into_iter().flatten() {
                            target.insert(naming.index, naming.name.to_string());
                        }
                    }
                }
                _ => {}
            }
        }
        for name in global_names.values_mut() {
            *name = without_adapter_packages(&without_checkout_paths(name));
        }
        for name in type_names.values_mut() {
            *name = without_adapter_packages(name);
        }
        for (index, name) in function_names {
            if let Some(slot) = names.get_mut(index as usize) {
                *slot = Some(without_adapter_packages(&name));
            }
        }
        // A function nothing calls or refers to never runs, so what it reads does not count.
        let mut called = roots.functions.clone();
        called.extend(start);
        for refs in &body_refs {
            called.extend(&refs.functions);
        }
        let mut read_globals = roots.globals;
        for (i, refs) in body_refs.iter().enumerate() {
            if called.contains(&(imported + i as u32)) {
                read_globals.extend(&refs.globals);
            }
        }
        let type_names = type_labels(&type_texts, &type_names);
        let mut type_ids = HashMap::new();
        for (global, listed, own) in global_ids {
            let Some(class) = global_names
                .get(&global)
                .and_then(|n| n.strip_suffix("_rtti"))
            else {
                continue;
            };
            for id in listed {
                type_ids
                    .entry(id)
                    .or_insert_with(|| "interface".to_string());
            }
            if let Some(id) = own {
                type_ids.insert(id, format!("class {class}"));
            }
        }

        let mut functions = Functions {
            wasm,
            names,
            types,
            bodies,
            imported,
            type_names,
            global_names,
            tag_names,
            data,
            read_globals,
            type_ids,
            by_key: HashMap::new(),
            keys: Vec::new(),
            followed: Vec::new(),
            cache: RefCell::new(HashMap::new()),
        };
        functions.followed = (0..functions.names.len() as u32)
            .map(|i| {
                i >= functions.imported
                    && !slotted(i)
                    && functions.names[i as usize].as_deref().is_some_and(follow)
            })
            .collect();
        functions.keys = stable_keys(&functions.names, &|i| {
            functions.hash(i as u32, &mut Vec::new()).0
        });
        for (index, key) in functions.keys.iter().enumerate() {
            if let Some(key) = key {
                functions.by_key.insert(key.clone(), index as u32);
            }
        }
        Ok(functions)
    }

    /// The build as read.
    pub fn wasm(&self) -> &[u8] {
        &self.wasm
    }

    /// The stable name of a function: its name, and when another function has the same name,
    /// the start of its key too. Such a name is found again only while the code is the same:
    /// a change makes it missing. Functions whose names and code are both the same are one to
    /// whoever asks.
    pub fn key_of(&self, index: u32) -> Option<&str> {
        self.keys.get(index as usize)?.as_deref()
    }

    /// The key of the function with this stable name in this build; `None` when it has none.
    pub fn hash_of(&self, key: &str) -> Option<String> {
        let index = *self.by_key.get(key)?;
        Some(self.hash(index, &mut Vec::new()).0)
    }

    fn type_name(&self, index: u32) -> String {
        self.type_names
            .get(&index)
            .cloned()
            .unwrap_or_else(|| format!("type?{index}"))
    }

    /// The key of a function, and whether it met a cycle on the way (then it depends on where
    /// the walk entered the cycle, and is not kept).
    fn hash(&self, index: u32, path: &mut Vec<u32>) -> (String, bool) {
        if let Some(hit) = self.cache.borrow().get(&index) {
            return (hit.clone(), false);
        }
        if index < self.imported {
            let name = self.names[index as usize].as_deref().unwrap_or("?");
            return (of_bytes(name.as_bytes()), false);
        }
        let Some(range) = self.bodies.get((index - self.imported) as usize) else {
            return (format!("missing?{index}"), false);
        };
        let bytes = &self.wasm[range.clone()];
        let mut digest = Digest::new();
        digest.field(&self.type_name(self.types[index as usize]));
        let mut callees = Vec::new();
        match self.canonical(bytes, range.start, &mut callees) {
            Ok(text) => digest.field(&text),
            Err(_) => digest.field("raw").field(&of_bytes(bytes)),
        };
        // What it calls without a slot, depth first; a cycle names the function instead. The
        // parts go in sorted, not in index order: indices move between builds.
        path.push(index);
        callees.sort();
        callees.dedup();
        let mut cyclic = false;
        let mut parts = Vec::new();
        for callee in callees {
            if !self.followed.get(callee as usize).copied().unwrap_or(false) {
                continue;
            }
            parts.push(if path.contains(&callee) {
                cyclic = true;
                format!("cycle {}", self.function_name(callee))
            } else {
                let (part, met) = self.hash(callee, path);
                cyclic |= met;
                part
            });
        }
        parts.sort();
        for part in &parts {
            digest.field(part);
        }
        path.pop();
        let hash = digest.finish();
        if !cyclic {
            self.cache.borrow_mut().insert(index, hash.clone());
        }
        (hash, cyclic)
    }

    fn function_name(&self, index: u32) -> String {
        match self.names.get(index as usize) {
            Some(Some(name)) => name.clone(),
            _ => format!("fn?{index}"),
        }
    }

    /// A function body as text with every index into the module replaced by what it names.
    fn canonical(&self, bytes: &[u8], offset: usize, callees: &mut Vec<u32>) -> Result<String> {
        let body = FunctionBody::new(BinaryReader::new(bytes, offset as u64));
        let mut text = String::new();
        for local in body.get_locals_reader()? {
            let (count, ty) = local?;
            text.push_str(&self.replace(&format!("local {count} {ty:?}\n"), callees));
        }
        let mut lines: Vec<String> = Vec::new();
        let mut operators = body.get_operators_reader()?;
        while !operators.eof() {
            let op = operators.read()?;
            let line = self.replace(&format!("{op:?}"), callees);
            // A string literal is made by `i32.const <id>; global.get <literal>; call
            // _stringLiteral…`: the id is the literal's place in the module's pool, which moves
            // when any literal is added before it, while the global names the literal itself.
            if line.starts_with("Call { function_index: fn _stringLiteral")
                && let [.., id, literal] = lines.as_mut_slice()
                && id.starts_with("I32Const ")
                && literal.starts_with("GlobalGet ")
            {
                *id = "I32Const { string literal id }".to_string();
            }
            // Source lines and offsets for tooling, passed straight to Compose.
            if SOURCE_INFORMATION
                .iter()
                .any(|f| line == format!("Call {{ function_index: fn {f} }}"))
                && let [.., literal, made] = lines.as_mut_slice()
                && made.starts_with("Call { function_index: fn _stringLiteral")
                && literal.starts_with("GlobalGet ")
            {
                *literal = "GlobalGet { source information }".to_string();
            }
            // A constant stored where nothing reads it.
            if let Operator::GlobalSet { global_index } = op
                && !self.read_globals.contains(&global_index)
            {
                let constant = |l: &String| {
                    [
                        "I32Const ",
                        "I64Const ",
                        "F32Const ",
                        "F64Const ",
                        "RefNull ",
                    ]
                    .iter()
                    .any(|p| l.starts_with(p))
                };
                match lines.as_slice() {
                    [.., id, literal, made]
                        if made.starts_with("Call { function_index: fn _stringLiteral")
                            && literal.starts_with("GlobalGet ")
                            && id == "I32Const { string literal id }" =>
                    {
                        lines.truncate(lines.len() - 3);
                        continue;
                    }
                    [.., value] if constant(value) => {
                        lines.pop();
                        continue;
                    }
                    _ => {}
                }
            }
            let line = match op {
                Operator::I64Const { value } => match self.type_ids.get(&value) {
                    Some(id) => format!("I64Const {{ {id} id }}"),
                    None => line,
                },
                _ => line,
            };
            lines.push(line);
        }
        for line in lines {
            text.push_str(&line);
            text.push('\n');
        }
        Ok(text)
    }

    /// `text` with each index the `Debug` form of an operator shows replaced by a stable name.
    fn replace(&self, text: &str, callees: &mut Vec<u32>) -> String {
        let mut out = String::with_capacity(text.len());
        let mut rest = text;
        while let Some(at) = rest.find(|c: char| c.is_ascii_digit()) {
            let end = at
                + rest[at..]
                    .find(|c: char| !c.is_ascii_digit())
                    .unwrap_or(rest.len() - at);
            let before = &rest[..at];
            let number: u32 = rest[at..end].parse().unwrap_or(u32::MAX);
            out.push_str(before);
            let preceded = |prefix: &str| before.ends_with(prefix);
            // The field the number is the value of, as in `struct_type_index: 3`.
            let field = before
                .strip_suffix(": ")
                .and_then(|b| {
                    b.rsplit(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                        .next()
                })
                .unwrap_or("");
            let named = if field == "function_index" {
                callees.push(number);
                Some(format!("fn {}", self.function_name(number)))
            } else if field == "global_index" {
                Some(
                    self.global_names
                        .get(&number)
                        .map_or_else(|| format!("global?{number}"), |n| format!("global {n}")),
                )
            } else if field.contains("type_index")
                || preceded("(module ")
                || preceded("Module(")
                || preceded("FuncType(")
            {
                Some(self.type_name(number))
            } else if field.ends_with("data_index") {
                Some(
                    self.data
                        .get(number as usize)
                        .map_or_else(|| format!("data?{number}"), |h| format!("data {h}")),
                )
            } else if field == "tag_index" || field == "tag" {
                Some(
                    self.tag_names
                        .get(&number)
                        .map_or_else(|| format!("tag?{number}"), |n| format!("tag {n}")),
                )
            } else {
                None
            };
            match named {
                Some(name) => out.push_str(&name),
                None => out.push_str(&rest[at..end]),
            }
            rest = &rest[end..];
        }
        out.push_str(rest);
        out
    }
}

/// Compose runtime calls whose last argument is source information: positions for tooling.
const SOURCE_INFORMATION: [&str; 3] = [
    "androidx.compose.runtime.sourceInformation",
    "androidx.compose.runtime.sourceInformationMarkerStart",
    "androidx.compose.runtime.traceEventStart",
];

/// The globals and functions some code reads or refers to.
#[derive(Default)]
struct Refs {
    globals: HashSet<u32>,
    functions: HashSet<u32>,
}

impl Refs {
    fn add(&mut self, mut operators: OperatorsReader) -> Result<()> {
        while !operators.eof() {
            match operators.read()? {
                Operator::GlobalGet { global_index } => {
                    self.globals.insert(global_index);
                }
                Operator::Call { function_index }
                | Operator::ReturnCall { function_index }
                | Operator::RefFunc { function_index } => {
                    self.functions.insert(function_index);
                }
                _ => {}
            }
        }
        Ok(())
    }
}

/// The ids a `_rtti` global's initializer holds: the interfaces it lists (`i64.const`s before
/// the rest), and the class id (the `i64.const` after `global.get; i32.const; i32.const`).
fn ids_of(mut operators: wasmparser::OperatorsReader) -> Result<(Vec<i64>, Option<i64>)> {
    let mut ops = Vec::new();
    while !operators.eof() {
        ops.push(operators.read()?);
    }
    let own = ops.windows(4).find_map(|w| match w {
        [
            Operator::GlobalGet { .. },
            Operator::I32Const { .. },
            Operator::I32Const { .. },
            Operator::I64Const { value },
        ] => Some(*value),
        _ => None,
    });
    let listed = ops
        .iter()
        .take_while(|op| !matches!(op, Operator::GlobalGet { .. }))
        .filter_map(|op| match op {
            Operator::I64Const { value } => Some(*value),
            _ => None,
        })
        .collect();
    Ok((listed, own))
}

/// `name` without what the build order decides in it: the package of every function-reference
/// adapter class it names (`kotlin.sequences.Function1.<init>` and
/// `kotlin.text.Function0_bound1_A.<init>` read `Function1.<init>` and `Function0_bound1_A.<init>`),
/// and the number of a property-reference global (`pkg.$KPROPERTY3` reads `pkg.$KPROPERTY`). The
/// compiler makes one adapter class per shape (`Function<arity>`, `…_bound<n>_<kinds>`,
/// `SuspendFunction…`, `KSuspendFunction…R…`, `ComposableLambda$invoke`) in the package of whichever file it compiles first,
/// and numbers a package's property references in the order it meets them, so both move with the
/// build order and say nothing about the code.
fn without_adapter_packages(name: &str) -> String {
    static ADAPTER: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?:[A-Za-z_][\w$]*\.)+(K?(?:Suspend)?Function\d+R?(?:_bound\d+_[A-Z]*)?|ComposableLambda\$invoke)([^A-Za-z0-9]|$)")
            .expect("valid regex")
    });
    static KPROPERTY: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"\$KPROPERTY\d+\b").expect("valid regex"));
    let name = ADAPTER.replace_all(name, "$1$2");
    KPROPERTY.replace_all(&name, "$$KPROPERTY").into_owned()
}

/// `text` with the checkout part of every absolute source path cut off, so that
/// `/home/me/app-worktrees/x/shared/src/A.kt` reads `shared/src/A.kt`. The compiler writes the
/// path of the source file into some string literals (the signatures of function references),
/// and a build cache hands one checkout's output to another, so the path says nothing about
/// the code.
fn without_checkout_paths(text: &str) -> String {
    const SOURCES: &str = "/src/";
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find(SOURCES) {
        // The module directory just before `/src/`, and the absolute path before that.
        let module = rest[..at].rfind('/').map_or(0, |slash| slash + 1);
        let path = rest[..module]
            .rfind(|c: char| c.is_whitespace() || "'\"<>()[]|,;".contains(c))
            .map_or(0, |stop| stop + 1);
        if module > path && rest[path..].starts_with('/') {
            out.push_str(&rest[..path]);
        } else {
            out.push_str(&rest[..module]);
        }
        out.push_str(&rest[module..at + SOURCES.len()]);
        rest = &rest[at + SOURCES.len()..];
    }
    out.push_str(rest);
    out
}

/// A stable label per type: its name in the name section when no other type has it, else a
/// hash of its structure (`texts`, the types as text) in which the types it refers to stand
/// by their own labels. Types that share a name and, so resolved, a structure are one type to a
/// key and keep the plain name: an incremental build can emit such copies, and a copy appearing
/// must not rename the type in every function that uses it. A structure can refer to itself
/// through others, so the labels are refined a few times from a start that knows only the
/// unique names; references the rounds do not settle still differ only where the structures do.
fn type_labels(texts: &[String], names: &HashMap<u32, String>) -> HashMap<u32, String> {
    let mut count: HashMap<&str, usize> = HashMap::new();
    for name in names.values() {
        *count.entry(name).or_default() += 1;
    }
    let unique = |i: u32| names.get(&i).filter(|n| count[n.as_str()] == 1).cloned();
    let mut labels: Vec<String> = (0..texts.len() as u32)
        .map(|i| unique(i).unwrap_or_else(|| "?".to_string()))
        .collect();
    for _ in 0..3 {
        let hashes: Vec<String> = texts
            .iter()
            .map(|text| {
                let resolved = replace_types(text, &|t| {
                    labels
                        .get(t as usize)
                        .cloned()
                        .unwrap_or_else(|| format!("type?{t}"))
                });
                of_bytes(resolved.as_bytes())[..12].to_string()
            })
            .collect();
        // Per shared name, the structures its types have.
        let mut shapes: HashMap<&str, HashSet<&str>> = HashMap::new();
        for (i, name) in names {
            if count[name.as_str()] > 1
                && let Some(hash) = hashes.get(*i as usize)
            {
                shapes.entry(name).or_default().insert(hash);
            }
        }
        labels = (0..texts.len() as u32)
            .map(|i| {
                unique(i).unwrap_or_else(|| {
                    let name = names.get(&i).map_or("", String::as_str);
                    if !name.is_empty() && shapes.get(name).is_some_and(|s| s.len() == 1) {
                        name.to_string()
                    } else {
                        format!("{name}~{}", hashes[i as usize])
                    }
                })
            })
            .collect();
    }
    labels
        .into_iter()
        .enumerate()
        .map(|(i, l)| (i as u32, l))
        .collect()
}

/// A type's text with each `(module N)` reference replaced by `label(N)`.
fn replace_types(text: &str, label: &dyn Fn(u32) -> String) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find("(module ") {
        let start = at + "(module ".len();
        let Some(len) = rest[start..].find(')') else {
            break;
        };
        out.push_str(&rest[..at]);
        match rest[start..start + len].parse::<u32>() {
            Ok(n) => out.push_str(&label(n)),
            Err(_) => out.push_str(&rest[at..start + len + 1]),
        }
        rest = &rest[start + len + 1..];
    }
    out.push_str(rest);
    out
}

/// Every function's stable name: its name; with its type when another function has the same
/// name; and with its place among those when that is still not enough.
fn stable_keys(names: &[Option<String>], hash: &dyn Fn(usize) -> String) -> Vec<Option<String>> {
    let mut count: HashMap<&str, usize> = HashMap::new();
    for name in names.iter().flatten() {
        *count.entry(name).or_default() += 1;
    }
    names
        .iter()
        .enumerate()
        .map(|(i, name)| {
            let name = name.as_deref()?;
            Some(if count[name] > 1 {
                format!("{name} ~{}", &hash(i)[..12])
            } else {
                name.to_string()
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::super::wasm::tests::{body, module_with, module_with_inits};
    use super::*;

    fn read(wasm: Vec<u8>) -> Functions {
        Functions::read(wasm, &|_| false, &|name| name.starts_with("app.")).unwrap()
    }

    /// `main` calls `helper` and reads a global; `extra` functions shift every index after the
    /// imports when `shift` is set.
    fn build(shift: bool, helper: &[u8], main_calls: &str) -> Vec<u8> {
        let mut functions: Vec<(&str, Vec<u8>)> = Vec::new();
        if shift {
            functions.push(("lib.extra", body(&[0x01])));
        }
        functions.push(("app.helper", body(helper)));
        functions.push(("lib.other", body(&[0x01])));
        let called = functions
            .iter()
            .position(|(n, _)| *n == main_calls)
            .unwrap() as u8;
        // global.get 0; drop; call <called>
        functions.push(("app.main", body(&[0x23, 0x00, 0x1a, 0x10, called])));
        module_with(&functions, &["app.counter"])
    }

    fn main_hash(wasm: Vec<u8>) -> String {
        read(wasm).hash_of("app.main").unwrap()
    }

    #[test]
    fn a_body_keeps_its_key_when_only_indices_shift() {
        let before = main_hash(build(false, &[0x01], "app.helper"));
        assert_eq!(main_hash(build(true, &[0x01], "app.helper")), before);
    }

    #[test]
    fn followed_callees_count_by_what_they_are_not_by_their_order_in_the_build() {
        // `main` calls `a` then `b`; in the second build `b` comes before `a`.
        let key = |swap: bool| {
            let (first, second) = if swap {
                ("app.b", "app.a")
            } else {
                ("app.a", "app.b")
            };
            let bodies = |n: &str| {
                if n == "app.a" {
                    body(&[0x01])
                } else {
                    body(&[0x01, 0x01])
                }
            };
            let (ia, ib) = if swap { (1u8, 0u8) } else { (0, 1) };
            let functions = [
                (first, bodies(first)),
                (second, bodies(second)),
                ("app.main", body(&[0x10, ia, 0x10, ib])),
            ];
            read(module_with(&functions, &[]))
                .hash_of("app.main")
                .unwrap()
        };
        assert_eq!(key(false), key(true));
    }

    #[test]
    fn a_body_changes_its_key_when_its_code_or_a_called_name_changes() {
        let before = main_hash(build(false, &[0x01], "app.helper"));
        assert_ne!(main_hash(build(false, &[0x01], "lib.other")), before);
        // `helper` has no slot and belongs to the app: its change shows in its caller.
        assert_ne!(main_hash(build(false, &[0x01, 0x01], "app.helper")), before);
    }

    #[test]
    fn a_callee_with_a_slot_or_from_a_library_is_left_to_itself() {
        let key = |helper: &[u8], slotted: bool| {
            let wasm = build(false, helper, "app.helper");
            let slotted_index = |i: u32| slotted && i == 0;
            Functions::read(wasm, &slotted_index, &|n| n.starts_with("app."))
                .unwrap()
                .hash_of("app.main")
                .unwrap()
        };
        assert_eq!(key(&[0x01], true), key(&[0x01, 0x01], true));
        let library = |helper: &[u8]| {
            Functions::read(build(false, helper, "app.helper"), &|_| false, &|_| false)
                .unwrap()
                .hash_of("app.main")
                .unwrap()
        };
        assert_eq!(library(&[0x01]), library(&[0x01, 0x01]));
    }

    #[test]
    fn an_unnamed_reference_keeps_its_index_so_a_shift_counts_as_a_change() {
        // No global has a name: `global.get 0` and `global.get 1` must not look the same.
        let main = |global: u8| {
            let wasm = module_with(&[("app.main", body(&[0x23, global, 0x1a]))], &[]);
            read(wasm).hash_of("app.main").unwrap()
        };
        assert_ne!(main(0), main(1));
        let f = read(module_with(&[("app.main", body(&[0x01]))], &[]));
        assert_eq!(
            f.replace("GlobalGet { global_index: 9 }", &mut Vec::new()),
            "GlobalGet { global_index: global?9 }"
        );
        // A function without a name has no stable key at all: nothing can be vouched for.
        assert!(f.hash_of("app.other").is_none());
    }

    #[test]
    fn indices_are_replaced_by_what_they_name() {
        let f = read(build(false, &[0x01], "app.helper"));
        let mut callees = Vec::new();
        let text = f.replace(
            "Call { function_index: 0 }\nGlobalGet { global_index: 0 }\nStructNew { struct_type_index: 3 }\nLocalGet { local_index: 4 }\nI32Const { value: 7 }",
            &mut callees,
        );
        assert_eq!(
            text,
            "Call { function_index: fn app.helper }\nGlobalGet { global_index: global app.counter }\nStructNew { struct_type_index: type?3 }\nLocalGet { local_index: 4 }\nI32Const { value: 7 }"
        );
        assert_eq!(callees, [0]);
    }

    #[test]
    fn a_string_literal_is_keyed_by_its_global_not_its_place_in_the_pool() {
        let key = |id: u8, global: u8| {
            // i32.const <id>; global.get <global>; call _stringLiteralJsString; drop
            let main = body(&[0x41, id, 0x23, global, 0x10, 0x00, 0x1a]);
            let functions = [
                ("_stringLiteralJsString", body(&[0x01])),
                ("app.main", main),
            ];
            read(module_with(&functions, &["'hello", "'world"]))
                .hash_of("app.main")
                .unwrap()
        };
        assert_eq!(key(3, 0), key(9, 0));
        assert_ne!(key(3, 0), key(3, 1));
    }

    #[test]
    fn source_information_passed_to_compose_is_left_out() {
        let key = |global: u8, callee: u8| {
            // i32.const 0; global.get <global>; call _stringLiteralJsString; call <callee>
            let main = body(&[0x41, 0x00, 0x23, global, 0x10, 0x00, 0x10, callee]);
            let functions = [
                ("_stringLiteralJsString", body(&[0x01])),
                ("androidx.compose.runtime.sourceInformation", body(&[0x01])),
                ("app.show", body(&[0x01])),
                ("app.main", main),
            ];
            read(module_with(
                &functions,
                &["'C(main)1@20L5", "'C(main)3@42L5"],
            ))
            .hash_of("app.main")
            .unwrap()
        };
        assert_eq!(key(0, 1), key(1, 1));
        // The same literal passed to anything else is what the code does.
        assert_ne!(key(0, 2), key(1, 2));
    }

    #[test]
    fn a_constant_stored_where_nothing_reads_it_is_left_out() {
        // `app.init` runs `<store>`; `app.getter` reads global 0; `app.main` calls the getter
        // when `called`.
        let key = |store: &[u8], called: bool| {
            let mut init = store.to_vec();
            init.push(0x01);
            let main: &[u8] = if called { &[0x10, 0x01] } else { &[0x01] };
            let functions = [
                ("app.init", body(&init)),
                ("app.getter", body(&[0x23, 0x00, 0x1a])),
                ("app.main", body(main)),
                ("_stringLiteralJsString", body(&[0x01])),
            ];
            read(module_with(&functions, &["app.unused", "'text"]))
                .hash_of("app.init")
                .unwrap()
        };
        let none = key(&[], false);
        // i32.const 7; global.set 0
        assert_eq!(key(&[0x41, 0x07, 0x24, 0x00], false), none);
        // A string literal: i32.const 0; global.get 1; call _stringLiteralJsString; global.set 0
        assert_eq!(
            key(&[0x41, 0x00, 0x23, 0x01, 0x10, 0x03, 0x24, 0x00], false),
            none
        );
        // A computed value stays: i32.const 1; i32.const 2; i32.add; global.set 0
        assert_ne!(
            key(&[0x41, 0x01, 0x41, 0x02, 0x6a, 0x24, 0x00], false),
            none
        );
        // Once something that can run reads the global, the store counts.
        assert_ne!(key(&[0x41, 0x07, 0x24, 0x00], true), key(&[], true));
    }

    #[test]
    fn class_and_interface_ids_are_keyed_by_what_they_stand_for() {
        // `app.Box_rtti` lists the interface `iface` and carries the class id `class`; `main`
        // tests for the interface and pushes the class id.
        let key = |iface: i8, class: i8, used: i8| {
            let rtti = [
                0x42,
                iface as u8 & 0x7f, // i64.const <iface>
                0x23,
                0x00, // global.get 0
                0x41,
                0x01,
                0x41,
                0x02, // i32.const 1; i32.const 2
                0x42,
                class as u8 & 0x7f, // i64.const <class>
                0x0b,
            ];
            let main = body(&[
                0x42,
                used as u8 & 0x7f,
                0x1a,
                0x42,
                class as u8 & 0x7f,
                0x1a,
            ]);
            let wasm = module_with_inits(
                &[("app.main", main)],
                &[
                    ("app.Other", vec![0x41, 0x00, 0x0b]),
                    ("app.Box_rtti", rtti.to_vec()),
                ],
            );
            read(wasm).hash_of("app.main").unwrap()
        };
        // Both ids renumbered: the same key.
        assert_eq!(key(5, 9, 5), key(6, 10, 6));
        // An `i64.const` that is no id stays a constant.
        assert_ne!(key(5, 9, 5), key(5, 9, 7));
        assert_eq!(key(5, 9, 7), key(6, 10, 7));
    }

    #[test]
    fn checkout_paths_are_cut_from_names() {
        assert_eq!(
            without_checkout_paths(
                "'.[ File '<m:shared>/Users/me/fe-worktrees/x/shared/src/A.kt' <- a]"
            ),
            "'.[ File '<m:shared>shared/src/A.kt' <- a]"
        );
        assert_eq!(
            without_checkout_paths("'.[ File '<m:shared>/tmp/export/shared/src/A.kt' <- a]"),
            without_checkout_paths("'.[ File '<m:shared>/Users/me/fe/shared/src/A.kt' <- a]"),
        );
        assert_eq!(without_checkout_paths("app/src/main"), "app/src/main");
        assert_eq!(without_checkout_paths("'plain text"), "'plain text");
    }

    #[test]
    fn names_drop_what_the_build_order_decides() {
        assert_eq!(
            without_adapter_packages("kotlin.sequences.Function0_bound1_A.<init>"),
            without_adapter_packages("kotlin.collections.Function0_bound1_A.<init>"),
        );
        assert_eq!(
            without_adapter_packages("com.app.api.SuspendFunction1_bound3_AAA.invoke"),
            "SuspendFunction1_bound3_AAA.invoke"
        );
        assert_eq!(
            without_adapter_packages("com.app.ui.KSuspendFunction0R_bound1_A"),
            "KSuspendFunction0R_bound1_A"
        );
        assert_eq!(
            without_adapter_packages("com.app.ui.Function2Kt.f"),
            "com.app.ui.Function2Kt.f"
        );
    }

    #[test]
    fn copies_of_a_type_keep_its_plain_name_and_differing_types_of_one_name_are_told_apart() {
        let texts = |n: usize| -> Vec<String> {
            let mut t = vec![
                "(struct (ref (module 1)))".to_string(),
                "(struct i32)".to_string(),
            ];
            t.extend((0..n).map(|_| "(struct (ref (module 1)))".to_string()));
            t
        };
        let names = |n: u32| -> HashMap<u32, String> {
            let mut m = HashMap::from([(0, "A".to_string()), (1, "B".to_string())]);
            m.extend((0..n).map(|i| (2 + i, "A".to_string())));
            m
        };
        assert_eq!(type_labels(&texts(0), &names(0))[&0], "A");
        assert_eq!(type_labels(&texts(2), &names(2))[&0], "A");
        let other = vec![
            "(struct (ref (module 1)))".to_string(),
            "(struct i32)".to_string(),
            "(struct i64)".to_string(),
        ];
        let labels = type_labels(&other, &names(1));
        assert!(labels[&0].starts_with("A~"));
        assert_ne!(labels[&0], labels[&2]);
    }

    #[test]
    fn duplicate_names_are_told_apart_by_their_code() {
        let names = [
            Some("a".to_string()),
            Some("a".to_string()),
            Some("a".to_string()),
            Some("b".to_string()),
            None,
        ];
        let hashes = ["111111111111x", "222222222222x", "111111111111y", "3", "4"];
        let keys = stable_keys(&names, &|i| hashes[i].to_string());
        assert_eq!(
            keys,
            [
                Some("a ~111111111111".into()),
                Some("a ~222222222222".into()),
                Some("a ~111111111111".into()),
                Some("b".into()),
                None
            ]
        );
    }

    #[test]
    fn a_duplicated_name_whose_code_changes_is_missing() {
        let module = |a: &[u8]| {
            let functions = [("app.a", body(a)), ("app.a", body(&[0x01]))];
            read(module_with(&functions, &[]))
        };
        let before = module(&[0x01, 0x01]);
        let key = before.key_of(0).unwrap().to_string();
        assert!(key.starts_with("app.a ~"));
        assert_eq!(module(&[0x01, 0x01]).hash_of(&key), before.hash_of(&key));
        assert_eq!(module(&[0x01, 0x01, 0x01]).hash_of(&key), None);
    }
}
