//! Reads the parts of a JVM class file that say what the class depends on.
//!
//! Only the constant pool and the class-level annotations are needed: every class, descriptor,
//! signature and string a class mentions lives in the constant pool, including the class literals
//! used as annotation values (`@WebMvcTest(controllers = [X::class])`), which `jdeps` skips.

use std::collections::BTreeSet;

use anyhow::{Result, bail};

pub struct ClassFile {
    /// Internal name, e.g. `com/acme/Foo$Bar`.
    pub name: String,
    /// Internal names of every class mentioned by a class constant or inside any descriptor.
    pub class_refs: BTreeSet<String>,
    /// Every UTF-8 constant: descriptors, signatures, member names and string literals.
    pub strings: Vec<String>,
    /// Internal names of the runtime-visible annotations on the class itself.
    pub annotations: Vec<String>,
    /// Internal names of the superclass and the interfaces the class declares.
    pub supers: Vec<String>,
    /// The class calls `Class.getResource*` or `ClassLoader.getResource*`.
    pub loads_resources: bool,
    /// An anonymous or local class: declared inside a method.
    pub inside_a_method: bool,
    /// An abstract class or an interface: JUnit never instantiates it itself.
    pub is_abstract: bool,
    /// One of its methods or fields carries a test annotation a JUnit Platform engine runs.
    pub declares_tests: bool,
}

/// The annotations that make a method, or a field, one a JUnit Platform engine runs: Jupiter's,
/// JUnit 4's, jqwik's and ArchUnit's (`@ArchTest` marks fields as well as methods).
const TEST_ANNOTATIONS: [&str; 9] = [
    "org/junit/jupiter/api/Test",
    "org/junit/jupiter/params/ParameterizedTest",
    "org/junit/jupiter/api/RepeatedTest",
    "org/junit/jupiter/api/TestFactory",
    "org/junit/jupiter/api/TestTemplate",
    "org/junit/Test",
    "net/jqwik/api/Property",
    "net/jqwik/api/Example",
    "com/tngtech/archunit/junit/ArchTest",
];

/// Class annotations that make the class itself one an engine runs, with no test member of its own:
/// a nested Jupiter class, a platform suite, a JUnit 4 runner.
pub const CLASS_TEST_ANNOTATIONS: [&str; 3] = [
    "org/junit/jupiter/api/Nested",
    "org/junit/platform/suite/api/Suite",
    "org/junit/runner/RunWith",
];

/// Library supertypes whose subclasses are tests with no annotated member: Kotest specs and
/// JUnit 3 test cases.
pub const TEST_BASES: [&str; 2] = ["io/kotest/core/spec/", "junit/framework/TestCase"];

const RESOURCE_METHODS: [&str; 5] = [
    "getResource",
    "getResourceAsStream",
    "getResources",
    "getSystemResource",
    "getSystemResourceAsStream",
];

enum Const {
    Utf8(String),
    Class(u16),
    Member { class: u16, name_and_type: u16 },
    NameAndType { name: u16 },
    Other,
}

pub(super) struct Reader<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    pub(super) fn new(bytes: &'a [u8]) -> Self {
        Reader { bytes, pos: 0 }
    }

    pub(super) fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        let end = self.pos.checked_add(n).filter(|&e| e <= self.bytes.len());
        let Some(end) = end else {
            bail!("truncated class file at byte {}", self.pos)
        };
        let slice = &self.bytes[self.pos..end];
        self.pos = end;
        Ok(slice)
    }

    pub(super) fn u8(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }

    pub(super) fn u16(&mut self) -> Result<u16> {
        let b = self.take(2)?;
        Ok(u16::from_be_bytes([b[0], b[1]]))
    }

    pub(super) fn u32(&mut self) -> Result<u32> {
        let b = self.take(4)?;
        Ok(u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
    }
}

pub fn parse(bytes: &[u8]) -> Result<ClassFile> {
    let mut r = Reader { bytes, pos: 0 };
    if r.u32()? != 0xCAFE_BABE {
        bail!("not a class file");
    }
    r.take(4)?; // minor, major
    let pool = read_pool(&mut r)?;

    let mut class_refs = BTreeSet::new();
    let mut strings = Vec::new();
    let mut loads_resources = false;
    for entry in &pool {
        match entry {
            Const::Utf8(s) => {
                descriptor_classes(s, &mut class_refs);
                strings.push(s.clone());
            }
            Const::Class(name) => {
                let name = utf8(&pool, *name)?;
                if name.starts_with('[') {
                    descriptor_classes(name, &mut class_refs);
                } else {
                    class_refs.insert(name.to_string());
                }
            }
            Const::Member {
                class,
                name_and_type,
            } => {
                let owner = class_name(&pool, *class)?;
                let Some(Const::NameAndType { name }) = pool.get(*name_and_type as usize) else {
                    bail!("constant {name_and_type} is not a name-and-type");
                };
                let method = utf8(&pool, *name)?;
                if matches!(owner, "java/lang/Class" | "java/lang/ClassLoader")
                    && RESOURCE_METHODS.contains(&method)
                {
                    loads_resources = true;
                }
            }
            Const::NameAndType { .. } | Const::Other => {}
        }
    }

    let access = r.u16()?;
    let is_abstract = access & 0x0600 != 0; // ACC_INTERFACE | ACC_ABSTRACT
    let name = class_name(&pool, r.u16()?)?.to_string();
    let mut supers = Vec::new();
    // `java/lang/Object` itself has no superclass: index 0.
    let superclass = r.u16()?;
    if superclass != 0 {
        supers.push(class_name(&pool, superclass)?.to_string());
    }
    for _ in 0..r.u16()? {
        supers.push(class_name(&pool, r.u16()?)?.to_string());
    }
    // Fields, then methods: their names and descriptors are already in the pool; only their
    // annotations are read, for the ones a test engine runs.
    let mut declares_tests = false;
    for _ in 0..2 {
        for _ in 0..r.u16()? {
            r.take(6)?;
            for _ in 0..r.u16()? {
                let attribute = utf8(&pool, r.u16()?)?;
                let len = r.u32()? as usize;
                let body = r.take(len)?;
                if attribute == "RuntimeVisibleAnnotations" {
                    declares_tests |= class_annotations(body, &pool)?
                        .iter()
                        .any(|a| TEST_ANNOTATIONS.contains(&a.as_str()));
                }
            }
        }
    }
    let mut annotations = Vec::new();
    let mut inside_a_method = false;
    for _ in 0..r.u16()? {
        let attribute = utf8(&pool, r.u16()?)?;
        let len = r.u32()? as usize;
        let body = r.take(len)?;
        match attribute {
            "RuntimeVisibleAnnotations" => annotations = class_annotations(body, &pool)?,
            "EnclosingMethod" => inside_a_method = true,
            _ => {}
        }
    }
    Ok(ClassFile {
        name,
        class_refs,
        strings,
        annotations,
        supers,
        loads_resources,
        inside_a_method,
        is_abstract,
        declares_tests,
    })
}

fn read_pool(r: &mut Reader) -> Result<Vec<Const>> {
    let count = r.u16()? as usize;
    let mut pool = Vec::with_capacity(count);
    pool.push(Const::Other); // index 0 is unused
    while pool.len() < count {
        let entry = match r.u8()? {
            1 => {
                let len = r.u16()? as usize;
                Const::Utf8(String::from_utf8_lossy(r.take(len)?).into_owned())
            }
            7 => Const::Class(r.u16()?),
            9..=11 => Const::Member {
                class: r.u16()?,
                name_and_type: r.u16()?,
            },
            12 => {
                let name = r.u16()?;
                r.take(2)?;
                Const::NameAndType { name }
            }
            8 | 16 | 19 | 20 => {
                r.take(2)?;
                Const::Other
            }
            15 => {
                r.take(3)?;
                Const::Other
            }
            3 | 4 | 17 | 18 => {
                r.take(4)?;
                Const::Other
            }
            5 | 6 => {
                r.take(8)?;
                pool.push(Const::Other); // long and double take two slots
                Const::Other
            }
            tag => bail!("unknown constant tag {tag}"),
        };
        pool.push(entry);
    }
    Ok(pool)
}

fn utf8(pool: &[Const], index: u16) -> Result<&str> {
    match pool.get(index as usize) {
        Some(Const::Utf8(s)) => Ok(s),
        _ => bail!("constant {index} is not a string"),
    }
}

fn class_name(pool: &[Const], index: u16) -> Result<&str> {
    match pool.get(index as usize) {
        Some(Const::Class(name)) => utf8(pool, *name),
        _ => bail!("constant {index} is not a class"),
    }
}

pub fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// Collects `X` from every `LX;` in a descriptor, a generic signature or any other string.
fn descriptor_classes(s: &str, out: &mut BTreeSet<String>) {
    let mut rest = s;
    while let Some(at) = rest.find('L') {
        let body = &rest[at + 1..];
        let len = body
            .find(|c: char| !(is_word(c) || c == '/' || c == '$'))
            .unwrap_or(body.len());
        if len > 0 && body[len..].starts_with(';') {
            out.insert(body[..len].to_string());
            rest = &body[len + 1..];
        } else {
            rest = body;
        }
    }
}

/// Type names of the annotations in a `RuntimeVisibleAnnotations` attribute; values are skipped.
fn class_annotations(body: &[u8], pool: &[Const]) -> Result<Vec<String>> {
    let mut r = Reader {
        bytes: body,
        pos: 0,
    };
    let mut out = Vec::new();
    for _ in 0..r.u16()? {
        let descriptor = skip_annotation(&mut r, pool)?;
        let name = descriptor
            .strip_prefix('L')
            .and_then(|d| d.strip_suffix(';'))
            .unwrap_or(descriptor);
        out.push(name.to_string());
    }
    Ok(out)
}

fn skip_annotation<'p>(r: &mut Reader, pool: &'p [Const]) -> Result<&'p str> {
    let descriptor = utf8(pool, r.u16()?)?;
    for _ in 0..r.u16()? {
        r.take(2)?; // element name
        skip_value(r, pool)?;
    }
    Ok(descriptor)
}

fn skip_value(r: &mut Reader, pool: &[Const]) -> Result<()> {
    match r.u8()? {
        b'B' | b'C' | b'D' | b'F' | b'I' | b'J' | b'S' | b'Z' | b's' | b'c' => {
            r.take(2)?;
        }
        b'e' => {
            r.take(4)?;
        }
        b'@' => {
            skip_annotation(r, pool)?;
        }
        b'[' => {
            for _ in 0..r.u16()? {
                skip_value(r, pool)?;
            }
        }
        tag => bail!("unknown annotation value tag {tag}"),
    }
    Ok(())
}

#[cfg(test)]
pub mod testkit {
    //! Builds small but valid class files, so tests need no compiler.

    #[derive(Clone, Default)]
    pub struct ClassSpec {
        name: String,
        refs: Vec<String>,
        strings: Vec<String>,
        annotations: Vec<String>,
        interfaces: Vec<String>,
        calls: Vec<(String, String)>,
        inside_a_method: bool,
        superclass: Option<String>,
        method_annotations: Vec<String>,
        field_annotations: Vec<String>,
        is_abstract: bool,
    }

    pub fn class(name: &str) -> ClassSpec {
        ClassSpec {
            name: name.to_string(),
            ..ClassSpec::default()
        }
    }

    impl ClassSpec {
        /// Adds class constants, as a field type, call target or `new` would.
        pub fn refs(mut self, names: &[&str]) -> Self {
            self.refs.extend(names.iter().map(|s| s.to_string()));
            self
        }

        /// Adds UTF-8 constants: string literals, descriptors, signatures.
        pub fn strings(mut self, values: &[&str]) -> Self {
            self.strings.extend(values.iter().map(|s| s.to_string()));
            self
        }

        pub fn annotated(mut self, types: &[&str]) -> Self {
            self.annotations.extend(types.iter().map(|s| s.to_string()));
            self
        }

        pub fn implements(mut self, names: &[&str]) -> Self {
            self.interfaces.extend(names.iter().map(|s| s.to_string()));
            self
        }

        pub fn calls(mut self, owner: &str, method: &str) -> Self {
            self.calls.push((owner.to_string(), method.to_string()));
            self
        }

        /// An anonymous or local class: declared inside a method of another class.
        pub fn inside_a_method(mut self) -> Self {
            self.inside_a_method = true;
            self
        }

        /// Extends `name` instead of `java/lang/Object`.
        pub fn extends(mut self, name: &str) -> Self {
            self.superclass = Some(name.to_string());
            self
        }

        /// Annotates its one method with JUnit's `@Test`.
        pub fn with_a_test(self) -> Self {
            self.method_annotated("org/junit/jupiter/api/Test")
        }

        /// Annotates its one method with `annotation`.
        pub fn method_annotated(mut self, annotation: &str) -> Self {
            self.method_annotations.push(annotation.to_string());
            self
        }

        /// Adds one field, annotated with `annotation`.
        pub fn field_annotated(mut self, annotation: &str) -> Self {
            self.field_annotations.push(annotation.to_string());
            self
        }

        pub fn abstract_class(mut self) -> Self {
            self.is_abstract = true;
            self
        }

        pub fn name(&self) -> &str {
            &self.name
        }

        pub fn bytes(&self) -> Vec<u8> {
            let mut pool = Pool::default();
            let this = pool.class(&self.name);
            let object = pool.class("java/lang/Object");
            let superclass = self.superclass.as_deref().map_or(object, |s| pool.class(s));
            pool.long(42);
            let interfaces: Vec<u16> = self.interfaces.iter().map(|i| pool.class(i)).collect();
            for r in &self.refs {
                pool.class(r);
            }
            for s in &self.strings {
                pool.utf8(s);
            }
            for (owner, method) in &self.calls {
                let class = pool.class(owner);
                let name = pool.utf8(method);
                let descriptor = pool.utf8("()V");
                let name_and_type = pool.entry(12, &[name, descriptor]);
                pool.entry(10, &[class, name_and_type]);
            }
            let method_name = pool.utf8("m");
            let method_descriptor = pool.utf8("()V");
            let deprecated = pool.utf8("Deprecated");
            let annotations_name = pool.utf8("RuntimeVisibleAnnotations");
            let mut method_annotations = Vec::new();
            push16(
                &mut method_annotations,
                self.method_annotations.len() as u16,
            );
            for a in &self.method_annotations {
                push16(&mut method_annotations, pool.utf8(&format!("L{a};")));
                push16(&mut method_annotations, 0);
            }

            let mut field_annotations = Vec::new();
            push16(&mut field_annotations, self.field_annotations.len() as u16);
            for a in &self.field_annotations {
                push16(&mut field_annotations, pool.utf8(&format!("L{a};")));
                push16(&mut field_annotations, 0);
            }

            let mut annotations = Vec::new();
            push16(&mut annotations, self.annotations.len() as u16);
            for a in &self.annotations {
                // @A(value = [Literal::class, "text", @Nested])
                push16(&mut annotations, pool.utf8(&format!("L{a};")));
                push16(&mut annotations, 1);
                push16(&mut annotations, pool.utf8("value"));
                annotations.push(b'[');
                push16(&mut annotations, 3);
                annotations.push(b'c');
                push16(&mut annotations, pool.utf8("Lkit/Literal;"));
                annotations.push(b's');
                push16(&mut annotations, pool.utf8("text"));
                annotations.push(b'@');
                push16(&mut annotations, pool.utf8("Lkit/Nested;"));
                push16(&mut annotations, 0);
            }
            let enclosing_name = pool.utf8("EnclosingMethod");

            let mut out = vec![0xCA, 0xFE, 0xBA, 0xBE, 0, 0, 0, 52];
            push16(&mut out, pool.next);
            out.extend(&pool.bytes);
            push16(&mut out, if self.is_abstract { 0x0421 } else { 0x0021 });
            push16(&mut out, this);
            push16(&mut out, superclass);
            push16(&mut out, interfaces.len() as u16);
            for interface in interfaces {
                push16(&mut out, interface);
            }
            if self.field_annotations.is_empty() {
                push16(&mut out, 0); // fields
            } else {
                push16(&mut out, 1); // fields
                push16(&mut out, 1);
                push16(&mut out, method_name);
                push16(&mut out, method_descriptor);
                push16(&mut out, 1);
                push16(&mut out, annotations_name);
                out.extend((field_annotations.len() as u32).to_be_bytes());
                out.extend(field_annotations);
            }
            push16(&mut out, 1); // methods
            push16(&mut out, 1);
            push16(&mut out, method_name);
            push16(&mut out, method_descriptor);
            let method_attributes = 1 + u16::from(!self.method_annotations.is_empty());
            push16(&mut out, method_attributes);
            push16(&mut out, deprecated);
            out.extend(0u32.to_be_bytes());
            if !self.method_annotations.is_empty() {
                push16(&mut out, annotations_name);
                out.extend((method_annotations.len() as u32).to_be_bytes());
                out.extend(method_annotations);
            }
            let has_annotations = !self.annotations.is_empty();
            push16(
                &mut out,
                u16::from(has_annotations) + u16::from(self.inside_a_method),
            );
            if has_annotations {
                push16(&mut out, annotations_name);
                out.extend((annotations.len() as u32).to_be_bytes());
                out.extend(annotations);
            }
            if self.inside_a_method {
                push16(&mut out, enclosing_name);
                out.extend(4u32.to_be_bytes());
                push16(&mut out, object);
                push16(&mut out, 0);
            }
            out
        }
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
            self.bump(1)
        }

        fn class(&mut self, name: &str) -> u16 {
            let name = self.utf8(name);
            self.entry(7, &[name])
        }

        fn long(&mut self, v: i64) -> u16 {
            self.bytes.push(5);
            self.bytes.extend(v.to_be_bytes());
            self.bump(2)
        }

        fn entry(&mut self, tag: u8, indexes: &[u16]) -> u16 {
            self.bytes.push(tag);
            for i in indexes {
                push16(&mut self.bytes, *i);
            }
            self.bump(1)
        }

        fn bump(&mut self, slots: u16) -> u16 {
            let index = self.next;
            self.next += slots;
            index
        }
    }
}

#[cfg(test)]
mod tests {
    use super::testkit::class;
    use super::*;

    #[test]
    fn reads_name_references_and_annotations() {
        let bytes = class("com/acme/FooTest")
            .refs(&["com/acme/Foo", "[Lcom/acme/Arr;", "[I"])
            .strings(&[
                "(Lcom/acme/Arg;I)Lcom/acme/Ret;",
                "Ljava/util/List<Lcom/acme/Elem;>;",
                "plain text",
            ])
            .annotated(&["org/junit/jupiter/api/Tag"])
            .implements(&["com/acme/Marker"])
            .bytes();
        let c = parse(&bytes).unwrap();

        assert_eq!(c.name, "com/acme/FooTest");
        for expected in [
            "com/acme/Foo",
            "com/acme/Arr",
            "com/acme/Arg",
            "com/acme/Ret",
            "com/acme/Elem",
        ] {
            assert!(c.class_refs.contains(expected), "missing {expected}");
        }
        assert!(!c.class_refs.contains("[I"));
        assert!(c.strings.iter().any(|s| s == "plain text"));
        assert_eq!(c.annotations, ["org/junit/jupiter/api/Tag"]);
        assert_eq!(c.supers, ["java/lang/Object", "com/acme/Marker"]);
        assert!(!c.loads_resources);
    }

    #[test]
    fn follows_class_literals_inside_annotation_values() {
        let c = parse(&class("a/T").annotated(&["a/Anno"]).bytes()).unwrap();
        assert!(c.class_refs.contains("kit/Literal"));
        assert!(c.class_refs.contains("kit/Nested"));
    }

    #[test]
    fn notices_classpath_resource_loading() {
        let c = parse(
            &class("a/T")
                .calls("java/lang/Class", "getResourceAsStream")
                .bytes(),
        )
        .unwrap();
        assert!(c.loads_resources);
        let c = parse(&class("a/T").calls("java/lang/Class", "getName").bytes()).unwrap();
        assert!(!c.loads_resources);
    }

    #[test]
    fn tells_a_class_declared_inside_a_method() {
        let spec = class("a/T$run$1").annotated(&["a/Anno"]);
        assert!(!parse(&spec.bytes()).unwrap().inside_a_method);
        let c = parse(&spec.inside_a_method().bytes()).unwrap();
        assert!(c.inside_a_method);
        assert_eq!(c.annotations, ["a/Anno"]);
    }

    #[test]
    fn tells_test_methods_and_abstract_classes() {
        let plain = parse(&class("a/T").bytes()).unwrap();
        assert!(!plain.declares_tests && !plain.is_abstract);
        for annotation in TEST_ANNOTATIONS {
            let c = parse(&class("a/T").method_annotated(annotation).bytes()).unwrap();
            assert!(c.declares_tests, "{annotation}");
        }
        let other = parse(&class("a/T").method_annotated("a/Anno").bytes()).unwrap();
        assert!(!other.declares_tests);
        let rule = parse(
            &class("a/T")
                .field_annotated("com/tngtech/archunit/junit/ArchTest")
                .bytes(),
        )
        .unwrap();
        assert!(rule.declares_tests);
        let field = parse(&class("a/T").field_annotated("a/Anno").bytes()).unwrap();
        assert!(!field.declares_tests);
        let base = parse(
            &class("a/T")
                .abstract_class()
                .extends("a/Base")
                .with_a_test()
                .bytes(),
        )
        .unwrap();
        assert!(base.is_abstract && base.declares_tests);
        assert_eq!(base.supers, ["a/Base"]);
    }

    #[test]
    fn rejects_truncated_and_foreign_files() {
        let bytes = class("a/T").bytes();
        assert!(parse(&bytes[..bytes.len() - 3]).is_err());
        assert!(parse(b"not a class").is_err());
    }
}
