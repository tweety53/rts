//! The members of a class, each with a fingerprint of its own.
//!
//! A class file as a whole changes with every edit to the class. To say which tests an edit can
//! reach, the parts are told apart: the body of each method, the declaration of each method (its
//! "shape": flags, signature, annotations), and what remains of the class around them.
//!
//! A fingerprint depends on what a part says, not on how the compiler laid the file out. Bytecode
//! names its constants by their position in the constant pool, and an edit to one method moves
//! the constants of the methods after it; so every position is replaced by the constant itself
//! before hashing. Debug tables (line numbers, local variable names) and stack maps, which
//! follow from the code, are left out.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Result, bail};

use super::classfile::Reader;
use crate::hash::Digest;

const ACC_PRIVATE: u16 = 0x0002;
const ACC_SYNTHETIC: u16 = 0x1000;

/// Attributes that say nothing a test can observe: debug information, and tables that follow
/// from the rest of the class.
const NOISE: [&str; 10] = [
    "SourceFile",
    "SourceDebugExtension",
    "LineNumberTable",
    "LocalVariableTable",
    "LocalVariableTypeTable",
    "StackMapTable",
    "InnerClasses",
    "NestHost",
    "NestMembers",
    "EnclosingMethod",
];

pub struct Members {
    /// Access flags, supertypes and class-level attributes: what makes other code, or a
    /// framework, treat the class as it does without calling into it.
    pub frame: String,
    /// The frame, every field, and the shape of every method that something other than this
    /// class's own code can find: all but the private and compiler-made ones without
    /// annotations.
    pub outline: String,
    /// The constructors and the static initializer, declarations and code: what an object or
    /// the class itself is set up by, whoever happens to trigger it first.
    pub initializers: String,
    /// Method name and descriptor joined (`get(I)Ljava/lang/String;`) -> the method.
    pub methods: BTreeMap<String, Method>,
    /// Every text an annotation holds, on the class or on any of its members and their
    /// parameters, with the type of the annotation.
    pub annotation_strings: Vec<(String, String)>,
    /// The texts the code works with.
    pub string_constants: Vec<String>,
    /// The descriptor of every field, and its generic signature when it has one: the types of
    /// what an object of the class holds.
    pub field_types: Vec<String>,
    /// The generic signature of the class, when it has one: the types above it with their
    /// arguments.
    pub signature: String,
}

pub struct Method {
    /// Fingerprint of the code; the same for every method without code.
    pub body: String,
    /// Not abstract and not native: the method can be seen running.
    pub has_code: bool,
    /// Fingerprint of the declaration.
    pub shape: String,
    /// The fields and methods the code names, as (owner, name and descriptor joined), with
    /// those it only hands on as a reference (`::run`, a lambda's own method).
    pub refs: BTreeSet<(String, String)>,
    /// The classes the code names: owners of the members above, and the types it creates, casts
    /// to or tests for.
    pub classes: BTreeSet<String>,
    /// Types of the annotations on the method and its parameters.
    pub annotation_types: BTreeSet<String>,
    /// The class literals those annotations hold, as (annotation type, descriptor).
    pub annotation_classes: Vec<(String, String)>,
    /// The generic signature, when the method has one; its descriptor is part of its key.
    pub signature: String,
    /// A constructor or a static initializer.
    pub initializer: bool,
}

enum Entry {
    Utf8(String),
    Number(u8, Vec<u8>),
    /// Class, string, method type, module, package: a tag and a name.
    Named(u8, u16),
    /// Field, method or interface method.
    Member(u8, u16, u16),
    NameAndType(u16, u16),
    Handle(u8, u16),
    /// Dynamic constant or call site: bootstrap method index, name and type.
    Dynamic(u8, u16, u16),
    Unused,
}

struct Raw<'a> {
    flags: u16,
    name: u16,
    descriptor: u16,
    attributes: Vec<(String, &'a [u8])>,
}

struct Pool {
    entries: Vec<Entry>,
    /// The `BootstrapMethods` attribute, once found.
    bootstrap: Vec<(u16, Vec<u16>)>,
}

impl Pool {
    fn utf8(&self, index: u16) -> Result<&str> {
        match self.entries.get(index as usize) {
            Some(Entry::Utf8(s)) => Ok(s),
            _ => bail!("constant {index} is not a string"),
        }
    }

    fn class(&self, index: u16) -> Result<&str> {
        match self.entries.get(index as usize) {
            Some(Entry::Named(7, name)) => self.utf8(*name),
            _ => bail!("constant {index} is not a class"),
        }
    }

    /// The texts the class holds as string constants.
    fn strings(&self) -> Vec<String> {
        self.entries
            .iter()
            .filter_map(|entry| match entry {
                Entry::Named(8, text) => self.utf8(*text).ok().map(str::to_string),
                _ => None,
            })
            .collect()
    }

    /// The constant as text that does not mention any position in the pool.
    fn text(&self, index: u16, depth: u8) -> Result<String> {
        if depth > 8 {
            bail!("constants nest too deep at {index}");
        }
        Ok(match self.entries.get(index as usize) {
            Some(Entry::Utf8(s)) => s.clone(),
            Some(Entry::Number(tag, bytes)) => format!("{tag}#{bytes:02x?}"),
            Some(Entry::Named(tag, name)) => format!("{tag} {}", self.utf8(*name)?),
            Some(Entry::Member(tag, class, name_and_type)) => format!(
                "{tag} {}.{}",
                self.class(*class)?,
                self.text(*name_and_type, depth + 1)?
            ),
            Some(Entry::NameAndType(name, descriptor)) => {
                format!("{}{}", self.utf8(*name)?, self.utf8(*descriptor)?)
            }
            Some(Entry::Handle(kind, target)) => {
                format!("handle {kind} {}", self.text(*target, depth + 1)?)
            }
            Some(Entry::Dynamic(tag, bootstrap, name_and_type)) => {
                let Some((handle, arguments)) = self.bootstrap.get(*bootstrap as usize) else {
                    bail!("no bootstrap method {bootstrap}");
                };
                let mut text = format!(
                    "dynamic {tag} {} by {}",
                    self.text(*name_and_type, depth + 1)?,
                    self.text(*handle, depth + 1)?
                );
                for argument in arguments {
                    text.push_str(" , ");
                    text.push_str(&self.text(*argument, depth + 1)?);
                }
                text
            }
            Some(Entry::Unused) | None => bail!("constant {index} is not usable"),
        })
    }

    /// The fields and methods a constant names, as (owner, name and descriptor): the member
    /// itself, or for a method reference or a dynamic call site the methods it is bound to.
    fn targets(&self, index: u16, depth: u8, out: &mut Vec<(String, String)>) -> Result<()> {
        if depth > 8 {
            bail!("constants nest too deep at {index}");
        }
        match self.entries.get(index as usize) {
            Some(Entry::Member(_, class, name_and_type)) => out.push((
                self.class(*class)?.to_string(),
                self.text(*name_and_type, 0)?,
            )),
            Some(Entry::Handle(_, target)) => self.targets(*target, depth + 1, out)?,
            Some(Entry::Dynamic(_, bootstrap, _)) => {
                let Some((handle, arguments)) = self.bootstrap.get(*bootstrap as usize) else {
                    bail!("no bootstrap method {bootstrap}");
                };
                self.targets(*handle, depth + 1, out)?;
                for argument in arguments {
                    self.targets(*argument, depth + 1, out)?;
                }
            }
            _ => {}
        }
        Ok(())
    }
}

pub fn parse(bytes: &[u8]) -> Result<Members> {
    let mut r = Reader::new(bytes);
    if r.u32()? != 0xCAFE_BABE {
        bail!("not a class file");
    }
    r.take(4)?; // minor, major
    let mut pool = Pool {
        entries: read_pool(&mut r)?,
        bootstrap: Vec::new(),
    };

    let flags = r.u16()?;
    let this = r.u16()?;
    let superclass = r.u16()?;
    let mut interfaces = Vec::new();
    for _ in 0..r.u16()? {
        interfaces.push(r.u16()?);
    }
    let fields = read_members(&mut r, &pool)?;
    let methods = read_members(&mut r, &pool)?;
    let class_attributes = read_attributes(&mut r, &pool)?;
    for (name, body) in &class_attributes {
        if name == "BootstrapMethods" {
            pool.bootstrap = read_bootstrap(body)?;
        }
    }

    // The annotations of the class and of its fields.
    let mut notes = Notes::default();

    let mut frame = Digest::new();
    frame.field(&flags.to_string()).field(pool.class(this)?);
    frame.field(if superclass == 0 {
        ""
    } else {
        pool.class(superclass)?
    });
    for interface in &interfaces {
        frame.field(pool.class(*interface)?);
    }
    let mut class_signature = String::new();
    for (attribute, body) in &class_attributes {
        if attribute != "BootstrapMethods" {
            declared(&mut frame, attribute, body, &pool, &mut notes)?;
        }
        if attribute == "Signature" {
            class_signature = signature(body, &pool)?;
        }
    }
    let frame = frame.finish();

    let mut outline = Digest::new();
    outline.field(&frame);
    let mut field_types = Vec::new();
    for field in &fields {
        outline
            .field("field")
            .field(&field.flags.to_string())
            .field(pool.utf8(field.name)?)
            .field(pool.utf8(field.descriptor)?);
        field_types.push(pool.utf8(field.descriptor)?.to_string());
        for (attribute, body) in &field.attributes {
            declared(&mut outline, attribute, body, &pool, &mut notes)?;
            if attribute == "Signature" {
                field_types.push(signature(body, &pool)?);
            }
        }
    }

    let mut out = BTreeMap::new();
    let mut initializers = Digest::new();
    let mut shapes: BTreeMap<String, String> = BTreeMap::new();
    for method in &methods {
        let method_name = pool.utf8(method.name)?;
        let key = format!("{method_name}{}", pool.utf8(method.descriptor)?);
        let mut shape = Digest::new();
        shape.field(&method.flags.to_string()).field(&key);
        let mut body = Digest::new();
        let mut on_method = Notes::default();
        let (mut refs, mut classes) = (BTreeSet::new(), BTreeSet::new());
        let mut has_code = false;
        let mut generic = String::new();
        for (attribute, bytes) in &method.attributes {
            if attribute == "Code" {
                has_code = true;
                code(&mut body, bytes, &pool, &mut refs, &mut classes)?;
            } else {
                declared(&mut shape, attribute, bytes, &pool, &mut on_method)?;
                if attribute == "Signature" {
                    generic = signature(bytes, &pool)?;
                }
            }
        }
        let (shape, body) = (shape.finish(), body.finish());
        // Private or compiler-made: only code of the same class, or of one nested with it, can
        // call it.
        let hidden = method.flags & (ACC_PRIVATE | ACC_SYNTHETIC) != 0;
        let initializer = method_name == "<init>" || method_name == "<clinit>";
        if initializer {
            initializers.field(&key).field(&shape).field(&body);
        }
        let types = on_method.types;
        notes.strings.append(&mut on_method.strings);
        if !hidden || types.iter().any(|t| !of_the_language(t)) {
            shapes.insert(key.clone(), shape.clone());
        }
        out.insert(
            key,
            Method {
                body,
                has_code,
                shape,
                refs,
                classes,
                annotation_types: types,
                annotation_classes: on_method.classes,
                signature: generic,
                initializer,
            },
        );
    }
    for (key, shape) in &shapes {
        outline.field("method").field(key).field(shape);
    }

    Ok(Members {
        frame,
        outline: outline.finish(),
        initializers: initializers.finish(),
        methods: out,
        annotation_strings: notes.strings,
        string_constants: pool.strings(),
        field_types,
        signature: class_signature,
    })
}

fn read_pool(r: &mut Reader) -> Result<Vec<Entry>> {
    let count = r.u16()? as usize;
    let mut pool = Vec::with_capacity(count);
    pool.push(Entry::Unused); // index 0 is unused
    while pool.len() < count {
        let tag = r.u8()?;
        let entry = match tag {
            1 => {
                let len = r.u16()? as usize;
                Entry::Utf8(String::from_utf8_lossy(r.take(len)?).into_owned())
            }
            3 | 4 => Entry::Number(tag, r.take(4)?.to_vec()),
            5 | 6 => {
                pool.push(Entry::Number(tag, r.take(8)?.to_vec()));
                Entry::Unused // long and double take two slots
            }
            7 | 8 | 16 | 19 | 20 => Entry::Named(tag, r.u16()?),
            9..=11 => Entry::Member(tag, r.u16()?, r.u16()?),
            12 => Entry::NameAndType(r.u16()?, r.u16()?),
            15 => Entry::Handle(r.u8()?, r.u16()?),
            17 | 18 => Entry::Dynamic(tag, r.u16()?, r.u16()?),
            tag => bail!("unknown constant tag {tag}"),
        };
        pool.push(entry);
    }
    Ok(pool)
}

fn read_members<'a>(r: &mut Reader<'a>, pool: &Pool) -> Result<Vec<Raw<'a>>> {
    let mut out = Vec::new();
    for _ in 0..r.u16()? {
        out.push(Raw {
            flags: r.u16()?,
            name: r.u16()?,
            descriptor: r.u16()?,
            attributes: read_attributes(r, pool)?,
        });
    }
    Ok(out)
}

/// Attributes by name, sorted, so their order in the file does not matter.
fn read_attributes<'a>(r: &mut Reader<'a>, pool: &Pool) -> Result<Vec<(String, &'a [u8])>> {
    let mut out = Vec::new();
    for _ in 0..r.u16()? {
        let name = pool.utf8(r.u16()?)?;
        let len = r.u32()? as usize;
        let body = r.take(len)?;
        if !NOISE.contains(&name) {
            out.push((name.to_string(), body));
        }
    }
    out.sort();
    Ok(out)
}

/// Annotations in which the Kotlin compiler keeps its own record of the whole class. They change
/// with any declaration in the file, private ones included, and what they record that a test
/// can observe is in the class file a second time, as the members themselves.
const BOOKKEEPING: [&str; 2] = [
    "@kotlin/Metadata(",
    "@kotlin/jvm/internal/SourceDebugExtension(",
];

/// Annotations the compilers add on their own (nullability, Kotlin's metadata). No framework
/// finds a member by them.
fn of_the_language(annotation: &str) -> bool {
    ["kotlin/", "java/", "org/jetbrains/annotations/"]
        .iter()
        .any(|prefix| annotation.starts_with(prefix))
}

fn read_bootstrap(body: &[u8]) -> Result<Vec<(u16, Vec<u16>)>> {
    let mut r = Reader::new(body);
    let mut out = Vec::new();
    for _ in 0..r.u16()? {
        let handle = r.u16()?;
        let mut arguments = Vec::new();
        for _ in 0..r.u16()? {
            arguments.push(r.u16()?);
        }
        out.push((handle, arguments));
    }
    Ok(out)
}

/// What the annotations of a declaration say besides their text.
#[derive(Default)]
struct Notes {
    /// The types of the annotations, nested ones too.
    types: BTreeSet<String>,
    /// Every text they hold, with the type of the annotation holding it.
    strings: Vec<(String, String)>,
    /// Every class literal they hold, likewise.
    classes: Vec<(String, String)>,
}

/// The text of a `Signature` attribute.
fn signature(body: &[u8], pool: &Pool) -> Result<String> {
    Ok(pool.utf8(Reader::new(body).u16()?)?.to_string())
}

/// Adds one attribute of a declaration to `digest`, with every constant written out.
fn declared(
    digest: &mut Digest,
    attribute: &str,
    body: &[u8],
    pool: &Pool,
    notes: &mut Notes,
) -> Result<()> {
    digest.field(attribute);
    let mut r = Reader::new(body);
    let mut text = String::new();
    match attribute {
        "ConstantValue" | "Signature" => text = pool.text(r.u16()?, 0)?,
        "Exceptions" => {
            for _ in 0..r.u16()? {
                text.push_str(pool.class(r.u16()?)?);
                text.push(',');
            }
        }
        "MethodParameters" => {
            for _ in 0..r.u8()? {
                let name = r.u16()?;
                text.push_str(if name == 0 { "" } else { pool.utf8(name)? });
                text.push_str(&format!(":{},", r.u16()?));
            }
        }
        "AnnotationDefault" => value(&mut r, pool, &mut text, notes, "")?,
        "RuntimeVisibleAnnotations" | "RuntimeInvisibleAnnotations" => {
            annotations(&mut r, pool, &mut text, notes)?;
        }
        "RuntimeVisibleParameterAnnotations" | "RuntimeInvisibleParameterAnnotations" => {
            for _ in 0..r.u8()? {
                annotations(&mut r, pool, &mut text, notes)?;
                text.push('|');
            }
        }
        // Unknown content may name constants by position; hashing it as it is can only make the
        // declaration look changed when it is not.
        _ => text = format!("{body:02x?}"),
    }
    digest.field(&text);
    Ok(())
}

/// A list of annotations as text, sorted: their order carries no meaning.
fn annotations(r: &mut Reader, pool: &Pool, out: &mut String, notes: &mut Notes) -> Result<()> {
    let mut all = Vec::new();
    for _ in 0..r.u16()? {
        let mut text = String::new();
        let mut seen = Notes::default();
        annotation(r, pool, &mut text, &mut seen)?;
        if BOOKKEEPING.iter().any(|b| text.starts_with(b)) {
            continue;
        }
        notes.types.extend(seen.types);
        notes.strings.append(&mut seen.strings);
        notes.classes.append(&mut seen.classes);
        all.push(text);
    }
    all.sort();
    out.push_str(&all.join(";"));
    Ok(())
}

fn annotation(r: &mut Reader, pool: &Pool, out: &mut String, notes: &mut Notes) -> Result<()> {
    let descriptor = pool.utf8(r.u16()?)?;
    let name = descriptor
        .strip_prefix('L')
        .and_then(|d| d.strip_suffix(';'))
        .unwrap_or(descriptor);
    notes.types.insert(name.to_string());
    out.push('@');
    out.push_str(name);
    out.push('(');
    for _ in 0..r.u16()? {
        out.push_str(pool.utf8(r.u16()?)?);
        out.push('=');
        value(r, pool, out, notes, name)?;
        out.push(',');
    }
    out.push(')');
    Ok(())
}

/// One value of the annotation of type `within`.
fn value(
    r: &mut Reader,
    pool: &Pool,
    out: &mut String,
    notes: &mut Notes,
    within: &str,
) -> Result<()> {
    let tag = r.u8()?;
    out.push(tag as char);
    match tag {
        b's' => {
            let text = pool.utf8(r.u16()?)?;
            notes.strings.push((within.to_string(), text.to_string()));
            out.push_str(text);
        }
        b'c' => {
            let class = pool.text(r.u16()?, 0)?;
            out.push_str(&class);
            notes.classes.push((within.to_string(), class));
        }
        b'B' | b'C' | b'D' | b'F' | b'I' | b'J' | b'S' | b'Z' => {
            out.push_str(&pool.text(r.u16()?, 0)?);
        }
        b'e' => {
            out.push_str(pool.utf8(r.u16()?)?);
            out.push('.');
            out.push_str(pool.utf8(r.u16()?)?);
        }
        b'@' => annotation(r, pool, out, notes)?,
        b'[' => {
            out.push('[');
            for _ in 0..r.u16()? {
                value(r, pool, out, notes, within)?;
                out.push(',');
            }
            out.push(']');
        }
        tag => bail!("unknown annotation value tag {tag}"),
    }
    Ok(())
}

/// Adds a `Code` attribute to `digest` and collects what the code names.
fn code(
    digest: &mut Digest,
    body: &[u8],
    pool: &Pool,
    refs: &mut BTreeSet<(String, String)>,
    classes: &mut BTreeSet<String>,
) -> Result<()> {
    let mut r = Reader::new(body);
    let limits = r.take(4)?; // max stack, max locals
    let len = r.u32()? as usize;
    let instructions = r.take(len)?;
    digest.field(&format!("{limits:02x?}"));
    match written_out(instructions, pool, refs, classes) {
        Ok(text) => digest.field(&text),
        // Code this reader cannot follow is hashed as it is: it then looks changed whenever
        // the pool moves, which costs a run and never hides a change.
        Err(_) => digest.field(&format!("{instructions:02x?}")),
    };
    for _ in 0..r.u16()? {
        let ranges = r.take(6)?; // start, end, handler
        let caught = r.u16()?;
        digest
            .field(&format!("{ranges:02x?}"))
            .field(if caught == 0 { "" } else { pool.class(caught)? });
    }
    let mut ignored = Notes::default();
    for (attribute, bytes) in read_attributes(&mut r, pool)? {
        declared(digest, &attribute, bytes, pool, &mut ignored)?;
    }
    Ok(())
}

/// The instructions with every constant written out in place of its position in the pool.
fn written_out(
    code: &[u8],
    pool: &Pool,
    refs: &mut BTreeSet<(String, String)>,
    classes: &mut BTreeSet<String>,
) -> Result<String> {
    let mut out = String::new();
    let mut pc = 0;
    let at = |i: usize| -> Result<u8> {
        match code.get(i) {
            Some(b) => Ok(*b),
            None => bail!("instruction runs past the end of the code"),
        }
    };
    let wide = |i: usize| -> Result<u32> {
        Ok(u32::from_be_bytes([
            at(i)?,
            at(i + 1)?,
            at(i + 2)?,
            at(i + 3)?,
        ]))
    };
    while pc < code.len() {
        let op = code[pc];
        // How many operand bytes follow, and whether the first one or two are a pool position.
        let (operands, constant) = match op {
            0x12 => (1, 1),
            0x13 | 0x14 => (2, 2),
            0xb2..=0xb8 | 0xbb | 0xbd | 0xc0 | 0xc1 => (2, 2),
            0xb9 | 0xba => (4, 2),
            0xc5 => (3, 2),
            0x10 | 0x15..=0x19 | 0x36..=0x3a | 0xa9 | 0xbc => (1, 0),
            0x11 | 0x84 | 0x99..=0xa8 | 0xc6 | 0xc7 => (2, 0),
            0xc8 | 0xc9 => (4, 0),
            // tableswitch and lookupswitch: padding to a multiple of four, then a table.
            0xaa | 0xab => {
                let table = (pc + 4) & !3;
                let entries = if op == 0xaa {
                    let (low, high) = (wide(table + 4)? as i32, wide(table + 8)? as i32);
                    if high < low {
                        bail!("tableswitch with an empty range");
                    }
                    3 + (high as i64 - low as i64 + 1) as usize
                } else {
                    2 + 2 * wide(table + 4)? as usize
                };
                (table - pc - 1 + 4 * entries, 0)
            }
            // wide: the next instruction with two-byte operands.
            0xc4 => (if at(pc + 1)? == 0x84 { 5 } else { 3 }, 0),
            0x00..=0x0f
            | 0x1a..=0x35
            | 0x3b..=0x83
            | 0x85..=0x98
            | 0xac..=0xb1
            | 0xbe
            | 0xbf
            | 0xc2
            | 0xc3 => (0, 0),
            _ => bail!("unknown instruction {op:#x}"),
        };
        if pc + 1 + operands > code.len() {
            bail!("instruction runs past the end of the code");
        }
        out.push_str(&format!("{op:02x}"));
        let mut rest = &code[pc + 1..pc + 1 + operands];
        if constant > 0 {
            let index = if constant == 1 {
                rest[0] as u16
            } else {
                u16::from_be_bytes([rest[0], rest[1]])
            };
            rest = &rest[constant..];
            out.push('<');
            out.push_str(&pool.text(index, 0)?);
            out.push('>');
            if let Some(Entry::Named(7, name)) = pool.entries.get(index as usize) {
                classes.insert(pool.utf8(*name)?.trim_start_matches('[').to_string());
            }
            let mut named = Vec::new();
            pool.targets(index, 0, &mut named)?;
            for (owner, member) in named {
                classes.insert(owner.clone());
                refs.insert((owner, member));
            }
        }
        for byte in rest {
            out.push_str(&format!("{byte:02x}"));
        }
        out.push(' ');
        pc += 1 + operands;
    }
    Ok(out)
}

#[cfg(test)]
pub mod testkit {
    //! Builds class files with real methods, so tests need no compiler.

    #[derive(Clone, Default)]
    pub struct MethodSpec {
        pub name: String,
        pub descriptor: String,
        pub flags: u16,
        /// Type and `value` of each annotation: a text, or `class a/B` for a class literal.
        pub annotations: Vec<(String, String)>,
        pub steps: Vec<Step>,
        /// Line numbers, to check that they do not count.
        pub line: u16,
        /// Declared only, as in an interface.
        pub no_code: bool,
    }

    #[derive(Clone)]
    pub enum Step {
        /// `ldc` of a string.
        Push(String),
        /// `invokestatic` of a method without arguments or result.
        Call(String, String),
        /// `getstatic` of an int field.
        Read(String, String),
        /// `new`, without the constructor call.
        Create(String),
    }

    pub fn method(name: &str) -> MethodSpec {
        MethodSpec {
            name: name.to_string(),
            descriptor: "()V".to_string(),
            flags: 0x0001,
            ..MethodSpec::default()
        }
    }

    impl MethodSpec {
        pub fn flags(mut self, flags: u16) -> Self {
            self.flags = flags;
            self
        }

        /// Sets what the method takes and returns, as a descriptor.
        pub fn typed(mut self, descriptor: &str) -> Self {
            self.descriptor = descriptor.to_string();
            self
        }

        pub fn annotated(mut self, kind: &str, value: &str) -> Self {
            self.annotations.push((kind.to_string(), value.to_string()));
            self
        }

        pub fn push(mut self, text: &str) -> Self {
            self.steps.push(Step::Push(text.to_string()));
            self
        }

        pub fn call(mut self, owner: &str, name: &str) -> Self {
            self.steps
                .push(Step::Call(owner.to_string(), name.to_string()));
            self
        }

        pub fn read(mut self, owner: &str, name: &str) -> Self {
            self.steps
                .push(Step::Read(owner.to_string(), name.to_string()));
            self
        }

        pub fn create(mut self, class: &str) -> Self {
            self.steps.push(Step::Create(class.to_string()));
            self
        }

        pub fn line(mut self, line: u16) -> Self {
            self.line = line;
            self
        }

        pub fn without_code(mut self) -> Self {
            self.no_code = true;
            self.flags |= 0x0400;
            self
        }
    }

    #[derive(Clone, Default)]
    pub struct ClassSpec {
        pub name: String,
        pub superclass: Option<String>,
        pub interfaces: Vec<String>,
        pub annotations: Vec<(String, String)>,
        /// Name and annotation type of each field.
        pub fields: Vec<(String, Option<String>)>,
        /// Name and descriptor of each field that holds an object.
        pub held: Vec<(String, String)>,
        /// The generic signature, for a class with type arguments above it.
        pub signature: Option<String>,
        pub methods: Vec<MethodSpec>,
        /// Constants put in the pool before anything else, to move every other position.
        pub padding: Vec<String>,
    }

    pub fn class(name: &str) -> ClassSpec {
        ClassSpec {
            name: name.to_string(),
            ..ClassSpec::default()
        }
    }

    impl ClassSpec {
        pub fn extends(mut self, name: &str) -> Self {
            self.superclass = Some(name.to_string());
            self
        }

        pub fn implements(mut self, name: &str) -> Self {
            self.interfaces.push(name.to_string());
            self
        }

        pub fn annotated(mut self, kind: &str, value: &str) -> Self {
            self.annotations.push((kind.to_string(), value.to_string()));
            self
        }

        pub fn field(mut self, name: &str, annotation: Option<&str>) -> Self {
            self.fields
                .push((name.to_string(), annotation.map(str::to_string)));
            self
        }

        pub fn signed(mut self, signature: &str) -> Self {
            self.signature = Some(signature.to_string());
            self
        }

        /// Adds a field of a type other than `int`.
        pub fn holding(mut self, name: &str, descriptor: &str) -> Self {
            self.held.push((name.to_string(), descriptor.to_string()));
            self
        }

        pub fn with(mut self, method: MethodSpec) -> Self {
            self.methods.push(method);
            self
        }

        pub fn padded(mut self, constants: &[&str]) -> Self {
            self.padding.extend(constants.iter().map(|s| s.to_string()));
            self
        }

        pub fn bytes(&self) -> Vec<u8> {
            let mut pool = Pool::default();
            for constant in &self.padding {
                pool.utf8(constant);
            }
            let this = pool.class(&self.name);
            let superclass = pool.class(self.superclass.as_deref().unwrap_or("java/lang/Object"));
            let interfaces: Vec<u16> = self.interfaces.iter().map(|i| pool.class(i)).collect();

            let mut fields = Vec::new();
            push16(&mut fields, (self.fields.len() + self.held.len()) as u16);
            for (name, descriptor) in &self.held {
                push16(&mut fields, 0x0002);
                push16(&mut fields, pool.utf8(name));
                push16(&mut fields, pool.utf8(descriptor));
                push16(&mut fields, 0);
            }
            for (name, annotation) in &self.fields {
                push16(&mut fields, 0x0002);
                push16(&mut fields, pool.utf8(name));
                push16(&mut fields, pool.utf8("I"));
                let attributes: Vec<(String, String)> = annotation
                    .iter()
                    .map(|a| (a.clone(), String::new()))
                    .collect();
                annotations_attribute(&mut fields, &mut pool, &attributes);
            }

            let mut methods = Vec::new();
            push16(&mut methods, self.methods.len() as u16);
            for method in &self.methods {
                let mut code = Vec::new();
                for step in &method.steps {
                    match step {
                        Step::Push(text) => {
                            let utf8 = pool.utf8(text);
                            code.push(0x13);
                            push16(&mut code, pool.entry(8, &[utf8]));
                            code.push(0x57); // pop
                        }
                        Step::Call(owner, name) => {
                            // `name`, or `name(Lsome/Type;)V` for other than `()V`.
                            let (name, descriptor) = match name.split_once('(') {
                                Some((name, rest)) => (name, format!("({rest}")),
                                None => (name.as_str(), "()V".to_string()),
                            };
                            code.push(0xb8);
                            push16(&mut code, pool.member(10, owner, name, &descriptor));
                        }
                        Step::Read(owner, name) => {
                            code.push(0xb2);
                            push16(&mut code, pool.member(9, owner, name, "I"));
                            code.push(0x57);
                        }
                        Step::Create(class) => {
                            code.push(0xbb);
                            push16(&mut code, pool.class(class));
                            code.push(0x57);
                        }
                    }
                }
                code.push(0xb1); // return

                let mut body = Vec::new();
                push16(&mut body, 2);
                push16(&mut body, 1);
                body.extend((code.len() as u32).to_be_bytes());
                body.extend(&code);
                push16(&mut body, 0); // exception table
                push16(&mut body, 1);
                push16(&mut body, pool.utf8("LineNumberTable"));
                body.extend(6u32.to_be_bytes());
                push16(&mut body, 1);
                push16(&mut body, 0);
                push16(&mut body, method.line);

                push16(&mut methods, method.flags);
                push16(&mut methods, pool.utf8(&method.name));
                push16(&mut methods, pool.utf8(&method.descriptor));
                let code_name = pool.utf8("Code");
                let mut attributes = Vec::new();
                annotations_attribute(&mut attributes, &mut pool, &method.annotations);
                let count = u16::from_be_bytes([attributes[0], attributes[1]]);
                push16(&mut methods, count + !method.no_code as u16);
                methods.extend(&attributes[2..]);
                if !method.no_code {
                    push16(&mut methods, code_name);
                    methods.extend((body.len() as u32).to_be_bytes());
                    methods.extend(body);
                }
            }

            let mut class_attributes = Vec::new();
            annotations_attribute(&mut class_attributes, &mut pool, &self.annotations);
            if let Some(signature) = &self.signature {
                let count = u16::from_be_bytes([class_attributes[0], class_attributes[1]]) + 1;
                class_attributes[..2].copy_from_slice(&count.to_be_bytes());
                push16(&mut class_attributes, pool.utf8("Signature"));
                class_attributes.extend(2u32.to_be_bytes());
                push16(&mut class_attributes, pool.utf8(signature));
            }

            let mut out = vec![0xCA, 0xFE, 0xBA, 0xBE, 0, 0, 0, 52];
            push16(&mut out, pool.next);
            out.extend(&pool.bytes);
            push16(&mut out, 0x0021);
            push16(&mut out, this);
            push16(&mut out, superclass);
            push16(&mut out, interfaces.len() as u16);
            for interface in interfaces {
                push16(&mut out, interface);
            }
            out.extend(fields);
            out.extend(methods);
            out.extend(class_attributes);
            out
        }
    }

    /// An attribute count followed by one `RuntimeVisibleAnnotations` attribute, or by nothing.
    fn annotations_attribute(out: &mut Vec<u8>, pool: &mut Pool, annotations: &[(String, String)]) {
        if annotations.is_empty() {
            push16(out, 0);
            return;
        }
        let mut body = Vec::new();
        push16(&mut body, annotations.len() as u16);
        for (kind, value) in annotations {
            push16(&mut body, pool.utf8(&format!("L{kind};")));
            push16(&mut body, 1);
            push16(&mut body, pool.utf8("value"));
            match value.strip_prefix("class ") {
                Some(class) => {
                    body.push(b'c');
                    push16(&mut body, pool.utf8(&format!("L{class};")));
                }
                None => {
                    body.push(b's');
                    push16(&mut body, pool.utf8(value));
                }
            }
        }
        push16(out, 1);
        push16(out, pool.utf8("RuntimeVisibleAnnotations"));
        out.extend((body.len() as u32).to_be_bytes());
        out.extend(body);
    }

    fn push16(out: &mut Vec<u8>, v: u16) {
        out.extend(v.to_be_bytes());
    }

    struct Pool {
        bytes: Vec<u8>,
        next: u16,
    }

    impl Default for Pool {
        fn default() -> Self {
            Pool {
                bytes: Vec::new(),
                next: 1,
            }
        }
    }

    impl Pool {
        fn utf8(&mut self, s: &str) -> u16 {
            self.bytes.push(1);
            push16(&mut self.bytes, s.len() as u16);
            self.bytes.extend(s.as_bytes());
            self.next += 1;
            self.next - 1
        }

        fn entry(&mut self, tag: u8, indexes: &[u16]) -> u16 {
            self.bytes.push(tag);
            for index in indexes {
                push16(&mut self.bytes, *index);
            }
            self.next += 1;
            self.next - 1
        }

        fn class(&mut self, name: &str) -> u16 {
            let utf8 = self.utf8(name);
            self.entry(7, &[utf8])
        }

        fn member(&mut self, tag: u8, owner: &str, name: &str, descriptor: &str) -> u16 {
            let class = self.class(owner);
            let name = self.utf8(name);
            let descriptor = self.utf8(descriptor);
            let name_and_type = self.entry(12, &[name, descriptor]);
            self.entry(tag, &[class, name_and_type])
        }
    }
}

#[cfg(test)]
mod tests {
    use super::testkit::{class, method};
    use super::*;

    fn members(spec: &testkit::ClassSpec) -> Members {
        parse(&spec.bytes()).unwrap()
    }

    #[test]
    fn a_fingerprint_does_not_depend_on_where_the_constants_sit() {
        let plain = class("a/A").with(method("run").push("x").call("a/B", "go"));
        let moved = plain.clone().padded(&["one", "two", "three"]);

        let (plain, moved) = (members(&plain), members(&moved));

        assert_eq!(plain.methods["run()V"].body, moved.methods["run()V"].body);
        assert_eq!(plain.methods["run()V"].shape, moved.methods["run()V"].shape);
        assert_eq!(plain.outline, moved.outline);
    }

    #[test]
    fn a_body_changes_with_its_code_and_nothing_else() {
        let base = class("a/A")
            .with(method("run").push("x"))
            .with(method("other").push("y"));
        let edited = class("a/A")
            .with(method("run").push("changed"))
            .with(method("other").push("y"));
        let moved = class("a/A")
            .with(method("run").push("x").line(40))
            .with(method("other").push("y").line(90));

        let (base, edited, moved) = (members(&base), members(&edited), members(&moved));

        assert_ne!(base.methods["run()V"].body, edited.methods["run()V"].body);
        assert_eq!(
            base.methods["other()V"].body,
            edited.methods["other()V"].body
        );
        assert_eq!(base.outline, edited.outline);
        assert_eq!(base.methods["run()V"].body, moved.methods["run()V"].body);
    }

    #[test]
    fn an_annotation_changes_the_shape_and_the_outline_not_the_body() {
        let base = class("a/A").with(method("run").annotated("x/Get", "/a"));
        let edited = class("a/A").with(method("run").annotated("x/Get", "/b"));

        let (base, edited) = (members(&base), members(&edited));

        assert_eq!(base.methods["run()V"].body, edited.methods["run()V"].body);
        assert_ne!(base.methods["run()V"].shape, edited.methods["run()V"].shape);
        assert_ne!(base.outline, edited.outline);
        assert_eq!(base.frame, edited.frame);
        assert!(base.methods["run()V"].annotation_types.contains("x/Get"));
    }

    #[test]
    fn the_frame_follows_the_class_itself() {
        let base = class("a/A").annotated("x/Service", "");
        let named = class("a/A").annotated("x/Service", "other");
        let typed = class("a/A").annotated("x/Service", "").implements("a/I");
        let field = class("a/A").annotated("x/Service", "").field("f", None);

        let base = members(&base);

        assert_ne!(base.frame, members(&named).frame);
        assert_ne!(base.frame, members(&typed).frame);
        assert_eq!(base.frame, members(&field).frame);
        assert_ne!(base.outline, members(&field).outline);
    }

    /// A lambda or a private helper is added with every other edit; it can only be reached
    /// through code of the class, which changes with it.
    #[test]
    fn a_hidden_method_is_outside_the_outline_unless_it_is_annotated() {
        let base = class("a/A").with(method("run"));
        let helper = base.clone().with(method("help").flags(ACC_PRIVATE));
        let lambda = base.clone().with(method("run$lambda$0").flags(0x1008));
        let listener = base.clone().with(
            method("on")
                .flags(ACC_PRIVATE)
                .annotated("x/EventListener", ""),
        );
        let visible = base.clone().with(method("getName"));

        let base = members(&base);

        assert_eq!(base.outline, members(&helper).outline);
        assert_eq!(base.outline, members(&lambda).outline);
        assert_ne!(base.outline, members(&listener).outline);
        assert_ne!(base.outline, members(&visible).outline);
    }

    #[test]
    fn the_code_says_what_it_names() {
        let spec = class("a/A").with(
            method("run")
                .call("a/B", "go")
                .read("a/C", "LIMIT")
                .create("a/D"),
        );

        let run = &members(&spec).methods["run()V"];

        assert!(run.refs.contains(&("a/B".to_string(), "go()V".to_string())));
        assert!(
            run.refs
                .contains(&("a/C".to_string(), "LIMITI".to_string()))
        );
        assert_eq!(
            run.classes.iter().map(String::as_str).collect::<Vec<_>>(),
            ["a/B", "a/C", "a/D"]
        );
        assert!(!run.initializer);
        assert!(members(&class("a/A").with(method("<init>"))).methods["<init>()V"].initializer);
    }

    #[test]
    fn the_constructors_and_the_static_initializer_have_a_fingerprint_together() {
        let base = class("a/A")
            .with(method("<init>").push("x"))
            .with(method("run"));
        let edited = class("a/A")
            .with(method("<init>").push("y"))
            .with(method("run"));
        let elsewhere = class("a/A")
            .with(method("<init>").push("x"))
            .with(method("run").push("z"));
        let more = base.clone().with(method("<clinit>").flags(0x0008));

        let base = members(&base);

        assert_ne!(base.initializers, members(&edited).initializers);
        assert_eq!(base.initializers, members(&elsewhere).initializers);
        assert_ne!(base.initializers, members(&more).initializers);
        assert!(base.methods["run()V"].has_code);
    }

    #[test]
    fn the_texts_of_annotations_and_of_the_code_are_listed() {
        let spec = class("a/A").annotated("x/Properties", "app.storage").with(
            method("run")
                .annotated("x/Value", "${app.url}")
                .push("app.flag"),
        );

        let members = members(&spec);

        assert_eq!(
            members.annotation_strings,
            [
                ("x/Properties".to_string(), "app.storage".to_string()),
                ("x/Value".to_string(), "${app.url}".to_string()),
            ]
        );
        assert_eq!(members.string_constants, ["app.flag"]);
    }

    #[test]
    fn the_types_a_declaration_names_are_listed() {
        let spec = class("a/A")
            .field("count", None)
            .holding("items", "Ljava/util/List;")
            .with(
                method("handle")
                    .typed("(La/Request;I)La/Reply;")
                    .annotated("x/Handles", "class a/Failure")
                    .annotated("x/Named", "text"),
            );

        let members = members(&spec);

        assert_eq!(members.field_types, ["Ljava/util/List;", "I"]);
        assert_eq!(members.signature, "");
        assert_eq!(
            super::parse(&spec.signed("Lx/Base<La/Row;>;").bytes())
                .unwrap()
                .signature,
            "Lx/Base<La/Row;>;"
        );
        assert_eq!(
            members.methods["handle(La/Request;I)La/Reply;"].annotation_classes,
            [("x/Handles".to_string(), "La/Failure;".to_string())]
        );
    }

    #[test]
    fn the_compilers_own_record_of_the_class_does_not_count() {
        let base = class("a/A").annotated("x/Service", "");
        let recorded = class("a/A")
            .annotated("x/Service", "")
            .annotated("kotlin/Metadata", "every declaration of the file");

        let (base, recorded) = (members(&base), members(&recorded));

        assert_eq!(base.frame, recorded.frame);
        assert_eq!(base.outline, recorded.outline);
    }

    /// `list.forEach(this::run)` and a lambda call no method by an instruction of their own:
    /// the method is an argument of the call site's bootstrap method.
    #[test]
    fn a_method_handed_on_as_a_reference_is_named() {
        let utf8 = |s: &str| Entry::Utf8(s.to_string());
        let pool = Pool {
            entries: vec![
                Entry::Unused,
                utf8("a/A"),
                Entry::Named(7, 1),
                utf8("run$lambda$0"),
                utf8("()V"),
                Entry::NameAndType(3, 4),
                Entry::Member(10, 2, 5),
                Entry::Handle(6, 6),
                utf8("java/lang/invoke/LambdaMetafactory"),
                Entry::Named(7, 8),
                utf8("metafactory"),
                Entry::NameAndType(10, 4),
                Entry::Member(10, 9, 11),
                Entry::Handle(6, 12),
                Entry::Dynamic(18, 0, 11),
            ],
            bootstrap: vec![(13, vec![7])],
        };
        let (mut refs, mut classes) = (BTreeSet::new(), BTreeSet::new());

        // invokedynamic #14, 0, 0; return
        written_out(&[0xba, 0, 14, 0, 0, 0xb1], &pool, &mut refs, &mut classes).unwrap();

        assert!(refs.contains(&("a/A".to_string(), "run$lambda$0()V".to_string())));
    }

    #[test]
    fn instructions_of_every_length_are_followed() {
        let pool = Pool {
            entries: vec![Entry::Unused],
            bootstrap: Vec::new(),
        };
        let (mut refs, mut classes) = (BTreeSet::new(), BTreeSet::new());
        // iconst_0, tableswitch (2 padding bytes, default, low 0, high 1, two targets),
        // wide iinc, wide iload, bipush, sipush, goto_w, return
        let mut code = vec![0x03, 0xaa, 0, 0];
        for word in [20u32, 0, 1, 24, 28] {
            code.extend(word.to_be_bytes());
        }
        code.extend([0xc4, 0x84, 0, 1, 0, 2, 0xc4, 0x15, 0, 1]);
        code.extend([0x10, 7, 0x11, 1, 2, 0xc8, 0, 0, 0, 5, 0xb1]);

        let text = written_out(&code, &pool, &mut refs, &mut classes).unwrap();

        assert_eq!(text.split(' ').filter(|s| !s.is_empty()).count(), 8);
        assert!(written_out(&[0xaa, 0], &pool, &mut refs, &mut classes).is_err());
        assert!(written_out(&[0xff], &pool, &mut refs, &mut classes).is_err());
    }
}
