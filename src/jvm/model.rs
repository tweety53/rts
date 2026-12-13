//! The dependency model of one Gradle module: its compiled classes, what each test class can
//! reach, and the named parts ("components") that make up a test class's cache key.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::rc::Rc;

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};

use super::classfile::{self, is_word};
use super::classload::CLASS;
use crate::hash::{self, Digest, Hashes, walk};
use crate::stack::{Analysis, Components};

/// Part of every key. Bump the number when the rules below change, so results recorded under
/// the old rules stop matching.
const ID: &str = "jvm-3";

/// Database migrations, relative to a resources directory (the Flyway default).
const MIGRATIONS: &str = "db/migration";

/// Libraries that read resource files on behalf of the class calling them, so that the class's
/// own bytecode never opens one: Compose Multiplatform's resource accessors.
const RESOURCE_LIBRARIES: [&str; 1] = ["org/jetbrains/compose/resources/"];

const FILE_CLASSES: [&str; 17] = [
    "java/io/File",
    "java/io/FileInputStream",
    "java/io/FileReader",
    "java/io/FileOutputStream",
    "java/io/FileWriter",
    "java/io/RandomAccessFile",
    "java/nio/file/Files",
    "java/nio/file/Paths",
    "java/nio/file/Path",
    "java/nio/channels/FileChannel",
    "java/net/URL",
    "kotlin/io/FilesKt",
    "org/springframework/core/io/ClassPathResource",
    "org/springframework/core/io/Resource",
    "org/springframework/core/io/ResourceLoader",
    "org/springframework/core/io/support/PathMatchingResourcePatternResolver",
    "org/springframework/util/ResourceUtils",
];

/// A class using one of these can read anything, so its tests depend on the whole module.
const UNBOUNDED_CLASSES: [&str; 5] = [
    "java/lang/ProcessBuilder",
    "java/lang/Process",
    "java/net/Socket",
    "java/net/http/HttpClient",
    "java/net/HttpURLConnection",
];

const BOOT_CONFIGURATION: [&str; 2] = [
    "org/springframework/boot/SpringBootConfiguration",
    "org/springframework/boot/autoconfigure/SpringBootApplication",
];

/// Packages of the language runtimes. Their annotations are the compiler's own, and extending
/// their types does not get a class picked up by a framework.
const LANGUAGE: [&str; 2] = ["java/", "kotlin/"];

/// Where files that a framework finds by convention live in a resources directory, besides its
/// top level.
const CONVENTION_DIR: &str = "META-INF/";

const BUILD_FILES: [&str; 7] = [
    "build.gradle.kts",
    "build.gradle",
    "settings.gradle.kts",
    "settings.gradle",
    "gradle.properties",
    "gradle/libs.versions.toml",
    "gradle/wrapper/gradle-wrapper.properties",
];

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SourceSet {
    Main,
    Test,
    Fixtures,
}

/// How much of the application a test class starts, from least to most.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub enum Kind {
    /// Plain unit test: depends only on what its bytecode reaches.
    Pure,
    /// Uses Testcontainers without a Spring context.
    Container,
    /// Starts a partial Spring context (`@WebMvcTest` and similar).
    Slice,
    /// Starts the full Spring context (`@SpringBootTest`).
    Boot,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Pure => "pure",
            Kind::Container => "container",
            Kind::Slice => "slice",
            Kind::Boot => "boot",
        }
    }
}

/// Where a Gradle module keeps things, following the conventions of the Java plugins or, with a
/// target, of Kotlin Multiplatform.
#[derive(Clone)]
pub struct Layout {
    /// Repository root.
    pub root: PathBuf,
    /// Module directory, inside the root.
    pub module: PathBuf,
    /// The Kotlin Multiplatform target whose tests run on a JVM, e.g. `desktop`.
    pub target: Option<String>,
}

impl Layout {
    pub fn new(root: &Path, module: &Path, target: Option<&str>) -> Result<Layout> {
        let root = fs::canonicalize(root).with_context(|| format!("root {}", root.display()))?;
        let joined = root.join(module);
        let module =
            fs::canonicalize(&joined).with_context(|| format!("module {}", joined.display()))?;
        if !module.starts_with(&root) {
            bail!(
                "module {} is outside root {}",
                module.display(),
                root.display()
            );
        }
        Ok(Layout {
            root,
            module,
            target: target.map(str::to_string),
        })
    }

    fn class_dirs(&self) -> Vec<(SourceSet, PathBuf)> {
        if let Some(target) = &self.target {
            let dir = self.module.join("build/classes/kotlin").join(target);
            return vec![
                (SourceSet::Main, dir.join("main")),
                (SourceSet::Test, dir.join("test")),
            ];
        }
        let sets = [
            (SourceSet::Main, "main"),
            (SourceSet::Test, "test"),
            (SourceSet::Fixtures, "testFixtures"),
        ];
        let mut out = Vec::new();
        for language in ["kotlin", "java"] {
            for (set, dir) in sets {
                out.push((
                    set,
                    self.module.join("build/classes").join(language).join(dir),
                ));
            }
        }
        out
    }

    /// Resource directories as `(label, belongs to the main side, path)`.
    ///
    /// A multiplatform module has one source set per target and more that several targets
    /// share, and only its build files say which feed the target. So all of them count: a
    /// change in another target's resources can re-run a test without need, never the reverse.
    fn resource_roots(&self) -> Result<Vec<(String, bool, PathBuf)>> {
        let src = self.module.join("src");
        if self.target.is_none() {
            return Ok([
                ("main/resources", true),
                ("test/resources", false),
                ("testFixtures/resources", false),
            ]
            .into_iter()
            .map(|(label, main)| (label.to_string(), main, src.join(label)))
            .collect());
        }
        let mut roots = Vec::new();
        for set in self.source_sets()? {
            let main = set.ends_with("Main");
            for dir in ["resources", "composeResources"] {
                roots.push((format!("{set}/{dir}"), main, src.join(&set).join(dir)));
            }
        }
        Ok(roots)
    }

    /// Directories of main source code.
    fn source_dirs(&self) -> Result<Vec<PathBuf>> {
        let src = self.module.join("src");
        if self.target.is_none() {
            return Ok(vec![src.join("main/kotlin"), src.join("main/java")]);
        }
        Ok(self
            .source_sets()?
            .iter()
            .filter(|set| set.ends_with("Main"))
            .map(|set| src.join(set).join("kotlin"))
            .collect())
    }

    /// The names of a multiplatform module's source sets (`commonMain`, `desktopTest`), sorted.
    fn source_sets(&self) -> Result<Vec<String>> {
        let src = self.module.join("src");
        let mut sets = Vec::new();
        if src.is_dir() {
            for entry in fs::read_dir(&src).with_context(|| format!("listing {}", src.display()))? {
                let entry = entry?;
                let name = entry.file_name().to_string_lossy().into_owned();
                if entry.path().is_dir() && (name.ends_with("Main") || name.ends_with("Test")) {
                    sets.push(name);
                }
            }
        }
        sets.sort();
        Ok(sets)
    }

    /// `path` relative to the root, with `/` separators.
    fn rel(&self, path: &Path) -> String {
        let rel = path.strip_prefix(&self.root).unwrap_or(path);
        rel.components()
            .map(|c| c.as_os_str().to_string_lossy())
            .collect::<Vec<_>>()
            .join("/")
    }
}

struct Class {
    name: String,
    set: SourceSet,
    hash: String,
    /// Project classes this class mentions.
    edges: Vec<u32>,
    annotations: Vec<String>,
    /// The superclass and declared interfaces.
    supers: Vec<String>,
    reads_files: bool,
    unbounded: bool,
    testcontainers: bool,
    /// Resource file names that appear in the class's strings.
    resource_words: BTreeSet<String>,
    /// Existing files and directories the class names in a string.
    literal_paths: BTreeSet<PathBuf>,
}

struct Resource {
    /// `main/resources/a/b.json`.
    label: String,
    name: String,
    /// The entry directly under the resources directory that holds this file.
    top: PathBuf,
    migration: bool,
    /// A started application can read it without any class naming it.
    application: bool,
    hash: String,
}

pub struct Model {
    layout: Layout,
    hashes: Hashes,
    /// Sorted by name, so iterating a reach set visits names in order.
    classes: Vec<Class>,
    /// Top-level class name -> itself and its nested classes.
    members: HashMap<String, Vec<u32>>,
    /// Package -> top-level classes there that are a Spring Boot configuration.
    boot_configurations: HashMap<String, Vec<String>>,
    /// Resource file name -> the resources with that name, for names some class mentions.
    named_resources: BTreeMap<String, Vec<(String, String)>>,
    /// Top-level classes of the test source set as dotted names (`com.acme.FooTest`), sorted.
    units: Vec<String>,
    build: String,
    all_main: String,
    spring_structure: String,
    wiring: String,
    migrations: String,
    ambient_resources: String,
    application_resources: String,
    all_resources: String,
    sources: String,
    reach: RefCell<HashMap<String, Rc<BitSet>>>,
}

impl Model {
    pub fn load(layout: Layout) -> Result<Model> {
        let hashes = Hashes::default();
        let resource_roots = layout.resource_roots()?;

        let mut resources = Vec::new();
        for (label, main, dir) in &resource_roots {
            for (rel, path) in walk(dir, false)? {
                resources.push(Resource {
                    label: format!("{label}/{rel}"),
                    name: rel.rsplit('/').next().unwrap_or(&rel).to_string(),
                    top: dir.join(rel.split('/').next().unwrap_or(&rel)),
                    migration: rel == MIGRATIONS || rel.starts_with(&format!("{MIGRATIONS}/")),
                    application: *main || !rel.contains('/') || rel.starts_with(CONVENTION_DIR),
                    hash: hashes.file(&path)?,
                });
            }
        }
        let resource_names: HashSet<&str> = resources
            .iter()
            .filter(|r| !r.migration)
            .map(|r| r.name.as_str())
            .collect();

        let mut parsed = BTreeMap::new();
        for (set, dir) in layout.class_dirs() {
            for (rel, path) in walk(&dir, false)? {
                if !rel.ends_with(".class") {
                    continue;
                }
                let bytes =
                    fs::read(&path).with_context(|| format!("reading {}", path.display()))?;
                let file = classfile::parse(&bytes)
                    .with_context(|| format!("parsing {}", path.display()))?;
                parsed.insert(file.name.clone(), (file, set, hash::of_bytes(&bytes)));
            }
        }
        if parsed.is_empty() {
            bail!(
                "no compiled classes under {}; compile the tests first",
                layout.module.join("build/classes").display()
            );
        }

        let index: HashMap<String, u32> = parsed
            .keys()
            .enumerate()
            .map(|(i, n)| (n.clone(), i as u32))
            .collect();
        // Reflective lookups hold the dotted name as a string constant.
        let dotted: HashMap<String, u32> = index
            .iter()
            .map(|(n, i)| (n.replace('/', "."), *i))
            .collect();
        let mut resolver = PathResolver::new(&layout, &resource_roots);
        let mut classes = Vec::with_capacity(parsed.len());
        for (i, (name, (file, set, hash))) in parsed.into_iter().enumerate() {
            let mut edges: BTreeSet<u32> = file
                .class_refs
                .iter()
                .filter_map(|r| index.get(r).copied())
                .collect();
            edges.extend(file.strings.iter().filter_map(|s| dotted.get(s).copied()));
            edges.remove(&(i as u32));
            let mut resource_words = BTreeSet::new();
            let mut literal_paths = BTreeSet::new();
            for s in &file.strings {
                if s.chars().count() < 400 {
                    for word in s.split(|c: char| !(is_word(c) || c == '.' || c == '-')) {
                        if resource_names.contains(word) {
                            resource_words.insert(word.to_string());
                        }
                    }
                }
                literal_paths.extend(resolver.resolve(s));
            }
            classes.push(Class {
                name,
                set,
                hash,
                edges: edges.into_iter().collect(),
                reads_files: file.loads_resources
                    || FILE_CLASSES.iter().any(|c| file.class_refs.contains(*c))
                    || file
                        .class_refs
                        .iter()
                        .any(|r| RESOURCE_LIBRARIES.iter().any(|p| r.starts_with(p))),
                unbounded: UNBOUNDED_CLASSES
                    .iter()
                    .any(|c| file.class_refs.contains(*c)),
                testcontainers: file
                    .class_refs
                    .iter()
                    .any(|r| r.starts_with("org/testcontainers/")),
                annotations: file.annotations,
                supers: file.supers,
                resource_words,
                literal_paths,
            });
        }

        // A resource belongs to the classes naming its file name, or to those naming a path under
        // its top-level entry; anything else is ambient and every file-reading test depends on it.
        let named: HashSet<&str> = classes
            .iter()
            .flat_map(|c| &c.resource_words)
            .map(String::as_str)
            .collect();
        let claimed: HashSet<&Path> = classes
            .iter()
            .flat_map(|c| &c.literal_paths)
            .filter(|p| {
                resource_roots
                    .iter()
                    .any(|(_, _, root)| p.parent() == Some(root.as_path()))
            })
            .map(PathBuf::as_path)
            .collect();
        let mut named_resources: BTreeMap<String, Vec<(String, String)>> = BTreeMap::new();
        let (mut ambient, mut migrations, mut all_resources, mut application_resources) =
            (Digest::new(), Digest::new(), Digest::new(), Digest::new());
        for r in &resources {
            if r.migration {
                migrations.field(&r.label).field(&r.hash);
                continue;
            }
            all_resources.field(&r.label).field(&r.hash);
            if r.application {
                application_resources.field(&r.label).field(&r.hash);
            }
            if named.contains(r.name.as_str()) {
                named_resources
                    .entry(r.name.clone())
                    .or_default()
                    .push((r.label.clone(), r.hash.clone()));
            } else if !claimed.contains(r.top.as_path()) {
                ambient.field(&r.label).field(&r.hash);
            }
        }

        let mut build = Digest::new();
        let mut build_files: Vec<PathBuf> =
            BUILD_FILES.iter().map(|f| layout.root.join(f)).collect();
        if layout.module != layout.root {
            build_files.extend(["build.gradle.kts", "build.gradle"].map(|f| layout.module.join(f)));
        }
        build_files.push(layout.root.join("buildSrc"));
        for path in &build_files {
            let hash = if path.exists() {
                hashes.path(path)?
            } else {
                "-".to_string()
            };
            build.field(&layout.rel(path)).field(&hash);
        }

        let mut sources = Digest::new();
        for dir in layout.source_dirs()? {
            let hash = if dir.exists() {
                hashes.path(&dir)?
            } else {
                "-".to_string()
            };
            sources.field(&hash);
        }

        let mut wiring = Digest::new();
        let mut outside = OutsideSupertypes::new(&classes);
        for (i, c) in classes.iter().enumerate() {
            if c.annotations.iter().any(|a| marks(c.set, a)) || outside.has(i) {
                wiring.field(&c.name).field(&c.hash);
            }
        }

        let (mut all_main, mut spring_structure) = (Digest::new(), Digest::new());
        let mut members: HashMap<String, Vec<u32>> = HashMap::new();
        let mut boot_configurations: HashMap<String, Vec<String>> = HashMap::new();
        let mut tests = BTreeSet::new();
        for (i, c) in classes.iter().enumerate() {
            let top = top_level(&c.name);
            members.entry(top.to_string()).or_default().push(i as u32);
            if c.set == SourceSet::Test {
                tests.insert(top.to_string());
            }
            if c.set == SourceSet::Main {
                all_main.field(&c.name).field(&c.hash);
                let mut marks: Vec<&str> = c
                    .annotations
                    .iter()
                    .filter(|a| !a.starts_with("kotlin/"))
                    .map(String::as_str)
                    .collect();
                if !marks.is_empty() {
                    marks.sort_unstable();
                    spring_structure.field(&c.name).field(&marks.join(","));
                }
            }
            if c.annotations
                .iter()
                .any(|a| BOOT_CONFIGURATION.contains(&a.as_str()))
            {
                boot_configurations
                    .entry(package(&c.name).to_string())
                    .or_default()
                    .push(top.to_string());
            }
        }

        Ok(Model {
            build: build.finish(),
            all_main: all_main.finish(),
            spring_structure: spring_structure.finish(),
            wiring: wiring.finish(),
            migrations: migrations.finish(),
            ambient_resources: ambient.finish(),
            application_resources: application_resources.finish(),
            all_resources: all_resources.finish(),
            sources: sources.finish(),
            units: tests.iter().map(|t| t.replace('/', ".")).collect(),
            layout,
            hashes,
            classes,
            members,
            boot_configurations,
            named_resources,
            reach: RefCell::new(HashMap::new()),
        })
    }

    /// The class and its nested classes, plus every project class reachable from them.
    fn reach(&self, top: &str) -> Rc<BitSet> {
        if let Some(hit) = self.reach.borrow().get(top) {
            return hit.clone();
        }
        let mut seen = BitSet::new(self.classes.len());
        let mut stack: Vec<u32> = Vec::new();
        for &member in self.members.get(top).into_iter().flatten() {
            if seen.insert(member) {
                stack.push(member);
            }
        }
        while let Some(i) = stack.pop() {
            for &next in &self.classes[i as usize].edges {
                if seen.insert(next) {
                    stack.push(next);
                }
            }
        }
        let reach = Rc::new(seen);
        self.reach
            .borrow_mut()
            .insert(top.to_string(), reach.clone());
        reach
    }

    fn kind_of(&self, test: &str) -> Kind {
        let mut kind = Kind::Pure;
        for i in self.reach(test).iter() {
            let c = &self.classes[i as usize];
            if c.set == SourceSet::Main {
                continue;
            }
            if c.annotations.iter().any(|a| a.ends_with("/SpringBootTest")) {
                return Kind::Boot;
            }
            if c.annotations
                .iter()
                .any(|a| a.starts_with("org/springframework/"))
            {
                kind = Kind::Slice;
            } else if c.testcontainers {
                kind = kind.max(Kind::Container);
            }
        }
        kind
    }

    /// Reach of the Spring Boot configuration that Spring finds by walking up from the test's
    /// package. Nothing references it, so the bytecode alone does not lead there.
    fn spring_configuration(&self, test: &str) -> BitSet {
        let mut out = BitSet::new(self.classes.len());
        let mut pkg = package(test);
        loop {
            if let Some(tops) = self.boot_configurations.get(pkg) {
                for top in tops {
                    out.union_with(&self.reach(top));
                }
                return out;
            }
            match pkg.rsplit_once('/') {
                Some((parent, _)) => pkg = parent,
                None => return out,
            }
        }
    }

    fn parts(&self, test: &str) -> Result<Components> {
        let kind = self.kind_of(test);
        let own = self.reach(test);
        let mut parts = Components::new();
        parts.insert("build", self.build.clone());
        parts.insert("reach", self.classes_hash(own.iter()));

        let mut reach = (*own).clone();
        if matches!(kind, Kind::Slice | Kind::Boot) {
            let configuration = self.spring_configuration(test);
            parts.insert(
                "spring-config",
                self.classes_hash(configuration.iter().filter(|i| !own.contains(*i))),
            );
            reach.union_with(&configuration);
        }

        if kind != Kind::Pure || self.reads_files(test) {
            let mut words: BTreeSet<&str> = BTreeSet::new();
            let mut paths: BTreeSet<&Path> = BTreeSet::new();
            for i in reach.iter() {
                let c = &self.classes[i as usize];
                words.extend(c.resource_words.iter().map(String::as_str));
                paths.extend(c.literal_paths.iter().map(PathBuf::as_path));
            }
            parts.insert("ambient-resources", self.ambient_resources.clone());
            let mut named = Digest::new();
            for (label, hash) in words
                .iter()
                .filter_map(|w| self.named_resources.get(*w))
                .flatten()
            {
                named.field(label).field(hash);
            }
            parts.insert("named-resources", named.finish());
            let mut literal = Digest::new();
            for path in paths {
                literal
                    .field(&self.layout.rel(path))
                    .field(&self.hashes.path(path)?);
            }
            parts.insert("literal-paths", literal.finish());
        }

        if reach.iter().any(|i| self.classes[i as usize].unbounded) {
            let mut everything = Digest::new();
            everything
                .field(&self.all_main)
                .field(&self.all_resources)
                .field(&self.migrations)
                .field(&self.sources);
            parts.insert("unbounded", everything.finish());
        }
        if matches!(kind, Kind::Boot | Kind::Container) {
            parts.insert("migrations", self.migrations.clone());
        }
        match kind {
            // The whole application starts. Which classes it loads is seen when it runs (see
            // `observed`); what is derived here is what can change the outcome without being
            // loaded, or before anything was seen.
            Kind::Boot => {
                parts.insert("wiring", self.wiring.clone());
                parts.insert("app-resources", self.application_resources.clone());
            }
            // Component scanning can pick up a class that appears or changes its annotations.
            Kind::Slice => {
                parts.insert("spring-structure", self.spring_structure.clone());
            }
            Kind::Pure | Kind::Container => {}
        }
        Ok(parts)
    }

    fn classes_hash(&self, indexes: impl Iterator<Item = u32>) -> String {
        let mut digest = Digest::new();
        for i in indexes {
            let c = &self.classes[i as usize];
            digest.field(&c.name).field(&c.hash);
        }
        digest.finish()
    }

    fn reads_files(&self, test: &str) -> bool {
        self.reach(test)
            .iter()
            .any(|i| self.classes[i as usize].reads_files)
    }

    fn unbounded(&self, test: &str) -> bool {
        self.reach(test)
            .iter()
            .any(|i| self.classes[i as usize].unbounded)
    }

    /// How many main classes the test class reaches.
    fn main_reach(&self, test: &str) -> usize {
        self.reach(test)
            .iter()
            .filter(|i| self.classes[*i as usize].set == SourceSet::Main)
            .count()
    }
}

/// Units are dotted class names; the model works on internal names.
fn internal(unit: &str) -> String {
    unit.replace('.', "/")
}

impl Analysis for Model {
    fn id(&self) -> &'static str {
        ID
    }

    fn units(&self) -> &[String] {
        &self.units
    }

    fn kind(&self, unit: &str) -> &'static str {
        self.kind_of(&internal(unit)).as_str()
    }

    fn components(&self, unit: &str) -> Result<Components> {
        self.parts(&internal(unit))
    }

    /// A full-context test is watched: no bytecode says which classes a started application
    /// ends up loading.
    fn observes(&self, unit: &str) -> bool {
        self.kind_of(&internal(unit)) == Kind::Boot
    }

    /// The classes the unit's JVM loaded, as they are now.
    fn observed(&self, _unit: &str, inputs: &[String]) -> Result<Components> {
        let mut loaded = Digest::new();
        for name in inputs
            .iter()
            .filter_map(|input| input.strip_prefix(CLASS)?.strip_prefix(' '))
        {
            let hash = self
                .classes
                .binary_search_by(|c| c.name.as_str().cmp(name))
                .map_or("-", |i| self.classes[i].hash.as_str());
            loaded.field(name).field(hash);
        }
        Ok(Components::from([("loaded", loaded.finish())]))
    }

    fn facts(&self, unit: &str) -> Value {
        let test = internal(unit);
        json!({
            "main_classes_reached": self.main_reach(&test),
            "reads_files": self.reads_files(&test),
            "process_or_network": self.unbounded(&test),
        })
    }
}

/// Whether a class-level annotation can make a framework pick the class up when it scans the
/// class files, loaded or not. Unknown annotations count: any of them may carry `@Component`.
/// On test classes, a test framework's own annotations configure that test and nothing else.
fn marks(set: SourceSet, annotation: &str) -> bool {
    const TEST_FRAMEWORKS: [&str; 4] = [
        "org/junit/",
        "org/testcontainers/",
        "org/mockito/",
        "io/mockk/",
    ];
    if LANGUAGE.iter().any(|p| annotation.starts_with(p)) {
        return false;
    }
    set == SourceSet::Main
        || !(TEST_FRAMEWORKS.iter().any(|p| annotation.starts_with(p))
            || annotation.starts_with("org/springframework/") && annotation.contains("/test/"))
}

/// Finds the classes that extend or implement a library type, directly or through project
/// classes. A framework can pick those up by type, without any annotation: a Spring Data
/// repository, a Flyway migration.
struct OutsideSupertypes<'a> {
    classes: &'a [Class],
    known: Vec<Option<bool>>,
}

impl<'a> OutsideSupertypes<'a> {
    fn new(classes: &'a [Class]) -> Self {
        OutsideSupertypes {
            classes,
            known: vec![None; classes.len()],
        }
    }

    fn has(&mut self, i: usize) -> bool {
        if let Some(known) = self.known[i] {
            return known;
        }
        // A cycle cannot compile; this only keeps a broken class file from recursing forever.
        self.known[i] = Some(false);
        let classes = self.classes;
        let found = classes[i].supers.iter().any(|name| {
            match classes.binary_search_by(|c| c.name.as_str().cmp(name)) {
                Ok(project_class) => self.has(project_class),
                Err(_) => !LANGUAGE.iter().any(|p| name.starts_with(p)),
            }
        });
        self.known[i] = Some(found);
        found
    }
}

fn top_level(name: &str) -> &str {
    name.split('$').next().unwrap_or(name)
}

fn package(name: &str) -> &str {
    name.rsplit_once('/').map_or(name, |(pkg, _)| pkg)
}

/// Turns string constants into the existing files or directories they name.
struct PathResolver {
    root: PathBuf,
    module: PathBuf,
    /// Directories a relative path is tried against, in order.
    bases: Vec<PathBuf>,
    resource_roots: Vec<PathBuf>,
    cache: HashMap<String, Vec<PathBuf>>,
}

impl PathResolver {
    fn new(layout: &Layout, resource_roots: &[(String, bool, PathBuf)]) -> PathResolver {
        let resource_roots: Vec<PathBuf> = resource_roots
            .iter()
            .map(|(_, _, dir)| dir.clone())
            .collect();
        let mut bases = vec![layout.root.clone(), layout.module.clone()];
        bases.extend(resource_roots.iter().cloned());
        PathResolver {
            root: layout.root.clone(),
            module: layout.module.clone(),
            bases,
            resource_roots,
            cache: HashMap::new(),
        }
    }

    /// The path a string names, plus the top-level resource entry holding it: a test that reads
    /// one file of a resource directory usually reads its siblings too.
    fn resolve(&mut self, s: &str) -> Vec<PathBuf> {
        if !path_shaped(s) {
            return Vec::new();
        }
        if let Some(hit) = self.cache.get(s) {
            return hit.clone();
        }
        let mut out = Vec::new();
        if let Some(path) = self.find(s) {
            for root in &self.resource_roots {
                if let Some(first) = path
                    .strip_prefix(root)
                    .ok()
                    .and_then(|rel| rel.components().next())
                {
                    out.push(root.join(first));
                }
            }
            out.push(path);
        }
        self.cache.insert(s.to_string(), out.clone());
        out
    }

    fn find(&self, s: &str) -> Option<PathBuf> {
        let rest = match s.split_once(':') {
            Some(("filesystem" | "classpath" | "file", rest)) => rest,
            _ => s,
        };
        let rest = rest.trim_matches('/');
        if rest.is_empty() {
            return None;
        }
        self.bases
            .iter()
            .map(|base| normalize(&base.join(rest)))
            .find(|path| {
                // The module, its parents and the resource roots are too broad to mean anything.
                path.starts_with(&self.root)
                    && !self.module.starts_with(path)
                    && !self.resource_roots.contains(path)
                    && path.exists()
            })
    }
}

/// Whether a string constant could be a file path: no spaces or code punctuation, and either a
/// `/` or a file extension.
fn path_shaped(s: &str) -> bool {
    let len = s.chars().count();
    if !(3..=200).contains(&len) || s.contains(|c: char| " \n\t();<>*{}$".contains(c)) {
        return false;
    }
    if s.contains('/') {
        return true;
    }
    match s.rsplit_once('.') {
        Some((_, ext)) => {
            (1..=6).contains(&ext.len()) && ext.chars().all(|c| c.is_ascii_alphanumeric())
        }
        None => false,
    }
}

/// Resolves `.` and `..` without touching the file system.
fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out
}

/// A set of class indexes.
#[derive(Clone)]
struct BitSet(Vec<u64>);

impl BitSet {
    fn new(len: usize) -> BitSet {
        BitSet(vec![0; len.div_ceil(64)])
    }

    /// Returns whether the index was newly added.
    fn insert(&mut self, i: u32) -> bool {
        let (word, bit) = (i as usize / 64, 1u64 << (i % 64));
        let added = self.0[word] & bit == 0;
        self.0[word] |= bit;
        added
    }

    fn contains(&self, i: u32) -> bool {
        self.0[i as usize / 64] & (1u64 << (i % 64)) != 0
    }

    fn union_with(&mut self, other: &BitSet) {
        for (a, b) in self.0.iter_mut().zip(&other.0) {
            *a |= b;
        }
    }

    /// Indexes in ascending order.
    fn iter(&self) -> impl Iterator<Item = u32> + '_ {
        self.0.iter().enumerate().flat_map(|(w, &bits)| {
            (0..64u32)
                .filter(move |b| bits & (1u64 << b) != 0)
                .map(move |b| w as u32 * 64 + b)
        })
    }
}

#[cfg(test)]
pub mod testkit {
    //! A throwaway Gradle-shaped module on disk.

    use std::fs;
    use std::path::Path;

    use tempfile::TempDir;

    use super::{Layout, Model};
    use crate::jvm::classfile::testkit::ClassSpec;

    pub struct Project {
        pub dir: TempDir,
    }

    impl Project {
        pub fn new() -> Project {
            Project {
                dir: tempfile::tempdir().unwrap(),
            }
        }

        pub fn root(&self) -> &Path {
            self.dir.path()
        }

        pub fn main(&self, spec: ClassSpec) -> &Self {
            self.class("main", spec)
        }

        pub fn test(&self, spec: ClassSpec) -> &Self {
            self.class("test", spec)
        }

        fn class(&self, set: &str, spec: ClassSpec) -> &Self {
            self.file(
                &format!("build/classes/kotlin/{set}/{}.class", spec.name()),
                &spec.bytes(),
            )
        }

        pub fn file(&self, rel: &str, content: &[u8]) -> &Self {
            let path = self.root().join(rel);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, content).unwrap();
            self
        }

        pub fn model(&self) -> Model {
            Model::load(Layout::new(self.root(), Path::new("."), None).unwrap()).unwrap()
        }

        /// The model of the same directory read as a multiplatform module.
        pub fn multiplatform_model(&self, target: &str) -> Model {
            Model::load(Layout::new(self.root(), Path::new("."), Some(target)).unwrap()).unwrap()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::testkit::Project;
    use super::*;
    use crate::jvm::classfile::testkit::class;

    const SPRING_BOOT_TEST: &str = "org/springframework/boot/test/context/SpringBootTest";
    const WEB_MVC_TEST: &str = "org/springframework/boot/webmvc/test/autoconfigure/WebMvcTest";
    const BOOT_APPLICATION: &str = "org/springframework/boot/autoconfigure/SpringBootApplication";

    /// The names of the components that differ between two models for one test class.
    fn changed(before: &Model, after: &Model, test: &str) -> Vec<&'static str> {
        let (a, b) = (before.parts(test).unwrap(), after.parts(test).unwrap());
        b.iter()
            .filter(|(name, value)| a.get(*name) != Some(*value))
            .map(|(name, _)| *name)
            .collect()
    }

    #[test]
    fn a_change_reaches_only_the_tests_that_can_load_the_class() {
        let p = Project::new();
        p.main(class("app/A").refs(&["app/B"]))
            .main(class("app/B"))
            .main(class("app/C"));
        p.test(class("app/ATest").refs(&["app/A"]))
            .test(class("app/CTest").refs(&["app/C"]));
        let before = p.model();

        p.main(class("app/B").strings(&["edited"]));
        let after = p.model();

        assert_eq!(before.units(), ["app.ATest", "app.CTest"]);
        assert_eq!(changed(&before, &after, "app/ATest"), ["reach"]);
        assert!(changed(&before, &after, "app/CTest").is_empty());
    }

    #[test]
    fn nested_classes_descriptors_and_reflective_names_are_edges() {
        let p = Project::new();
        p.main(class("app/ByNested"))
            .main(class("app/ByDescriptor"))
            .main(class("app/ByName"));
        p.test(class("app/T"));
        p.test(
            class("app/T$Inner")
                .refs(&["app/ByNested"])
                .strings(&["(Lapp/ByDescriptor;)V", "app.ByName"]),
        );
        let m = p.model();

        assert_eq!(m.units(), ["app.T"]);
        assert_eq!(m.main_reach("app/T"), 3);
    }

    #[test]
    fn kinds_follow_annotations_through_test_side_meta_annotations() {
        let p = Project::new();
        p.main(class("app/A"));
        p.test(class("app/IntegrationTest").annotated(&[SPRING_BOOT_TEST]));
        p.test(class("app/BootTest").annotated(&["app/IntegrationTest"]));
        p.test(class("app/SliceTest").annotated(&[WEB_MVC_TEST]));
        p.test(class("app/DbTest").refs(&["org/testcontainers/containers/PostgreSQLContainer"]));
        p.test(class("app/UnitTest").refs(&["app/A"]));
        let m = p.model();

        assert_eq!(m.kind_of("app/BootTest"), Kind::Boot);
        assert_eq!(m.kind_of("app/SliceTest"), Kind::Slice);
        assert_eq!(m.kind_of("app/DbTest"), Kind::Container);
        assert_eq!(m.kind_of("app/UnitTest"), Kind::Pure);
    }

    /// The names of the observed components that differ between two models for these inputs.
    fn seen_changed(before: &Model, after: &Model, inputs: &[&str]) -> Vec<&'static str> {
        let inputs: Vec<String> = inputs.iter().map(|i| i.to_string()).collect();
        let a = before.observed("app.BootTest", &inputs).unwrap();
        let b = after.observed("app.BootTest", &inputs).unwrap();
        b.iter()
            .filter(|(name, value)| a.get(*name) != Some(*value))
            .map(|(name, _)| *name)
            .collect()
    }

    #[test]
    fn only_full_context_tests_are_watched() {
        let p = Project::new();
        p.main(class("app/A"));
        p.test(class("app/BootTest").annotated(&[SPRING_BOOT_TEST]));
        p.test(class("app/SliceTest").annotated(&[WEB_MVC_TEST]));
        p.test(class("app/UnitTest").refs(&["app/A"]));
        let m = p.model();

        assert!(m.observes("app.BootTest"));
        assert!(!m.observes("app.SliceTest") && !m.observes("app.UnitTest"));
    }

    #[test]
    fn a_full_context_test_depends_on_the_classes_its_jvm_loaded() {
        let p = Project::new();
        p.main(class("app/Loaded")).main(class("app/NeverLoaded"));
        p.test(class("app/BootTest").annotated(&[SPRING_BOOT_TEST]));
        let inputs = [
            "class app/Loaded",
            "class app/BootTest",
            "class app/Gone$$Proxy",
        ];
        let before = p.model();

        p.main(class("app/NeverLoaded").strings(&["edited"]));
        let other_edited = p.model();
        p.main(class("app/Loaded").strings(&["edited"]));
        let loaded_edited = p.model();

        assert!(changed(&before, &other_edited, "app/BootTest").is_empty());
        assert!(seen_changed(&before, &other_edited, &inputs).is_empty());
        assert!(changed(&other_edited, &loaded_edited, "app/BootTest").is_empty());
        assert_eq!(
            seen_changed(&other_edited, &loaded_edited, &inputs),
            ["loaded"]
        );
    }

    #[test]
    fn a_full_context_test_depends_on_classes_a_scan_can_pick_up_unloaded() {
        let p = Project::new();
        p.main(class("app/Plain"));
        p.main(class("app/OffByProfile").annotated(&["org/springframework/stereotype/Component"]));
        p.main(class("app/BaseRepository").implements(&["org/springframework/data/Repository"]));
        p.main(
            class("app/Compiled")
                .annotated(&["kotlin/Metadata"])
                .implements(&["java/lang/Runnable"]),
        );
        p.test(class("app/BootTest").annotated(&[SPRING_BOOT_TEST]));
        p.test(class("app/OtherTest").annotated(&[WEB_MVC_TEST, "org/junit/jupiter/api/Tag"]));
        let before = p.model();
        let step = |edit: &dyn Fn()| {
            let from = p.model();
            edit();
            changed(&from, &p.model(), "app/BootTest")
        };

        // Not picked up by anything: a plain class, compiler marks and language types, and
        // another test with nothing but test annotations.
        assert!(
            step(&|| {
                p.main(class("app/Plain").strings(&["edited"]));
                p.main(class("app/New"));
                p.main(
                    class("app/Compiled")
                        .annotated(&["kotlin/Metadata"])
                        .implements(&["java/lang/Runnable"])
                        .strings(&["edited"]),
                );
                p.test(
                    class("app/OtherTest")
                        .annotated(&[WEB_MVC_TEST, "org/junit/jupiter/api/Tag"])
                        .strings(&["edited"]),
                );
            })
            .is_empty()
        );
        assert_eq!(
            changed(&before, &p.model(), "app/BootTest"),
            [] as [&str; 0]
        );

        // An annotated class changes, a new one appears.
        assert_eq!(
            step(&|| {
                p.main(
                    class("app/OffByProfile")
                        .annotated(&["org/springframework/stereotype/Component"])
                        .strings(&["now on"]),
                );
            }),
            ["wiring"]
        );
        assert_eq!(
            step(&|| {
                p.main(class("app/NewBean").annotated(&["app/OwnStereotype"]));
            }),
            ["wiring"]
        );
        // A class with a library type above it, also through a project class.
        assert_eq!(
            step(&|| {
                p.main(class("app/UserRepository").implements(&["app/BaseRepository"]));
            }),
            ["wiring"]
        );
        // A test-side class with an annotation that is not a test framework's.
        assert_eq!(
            step(&|| {
                p.test(
                    class("app/TestBeans")
                        .annotated(&["org/springframework/context/annotation/Configuration"]),
                );
            }),
            ["wiring"]
        );
    }

    #[test]
    fn a_full_context_test_depends_on_migrations_and_on_files_an_application_finds_itself() {
        let p = Project::new();
        p.test(class("app/BootTest").annotated(&[SPRING_BOOT_TEST]));
        // Another test names the two settings files, which keeps them out of the resources
        // nobody names; the other two are among those as well.
        p.test(class("app/UnitTest").strings(&["application.yml", "application-test.yml"]));
        p.file("src/main/resources/application.yml", b"a: 1");
        p.file("src/main/resources/templates/mail.html", b"<p>");
        p.file("src/test/resources/application-test.yml", b"a: 2");
        p.file("src/test/resources/META-INF/spring.factories", b"x=y");
        p.file(
            "src/main/resources/db/migration/V1__init.sql",
            b"create table a();",
        );
        let step = |rel: &str| {
            let from = p.model();
            p.file(rel, b"edited");
            changed(&from, &p.model(), "app/BootTest")
        };

        assert_eq!(
            step("src/main/resources/application.yml"),
            ["app-resources"]
        );
        assert_eq!(
            step("src/main/resources/templates/mail.html"),
            ["ambient-resources", "app-resources"]
        );
        assert_eq!(
            step("src/test/resources/application-test.yml"),
            ["app-resources"]
        );
        assert_eq!(
            step("src/test/resources/META-INF/spring.factories"),
            ["ambient-resources", "app-resources"]
        );
        assert_eq!(
            step("src/main/resources/db/migration/V2__more.sql"),
            ["migrations"]
        );
    }

    #[test]
    fn slices_rerun_when_an_annotated_class_appears_but_not_for_a_plain_one() {
        let p = Project::new();
        p.main(class("app/Controller").annotated(&["org/springframework/stereotype/Controller"]));
        p.test(
            class("app/SliceTest")
                .annotated(&[WEB_MVC_TEST])
                .refs(&["app/Controller"]),
        );
        let before = p.model();

        p.main(class("app/Plain"));
        let plain_added = p.model();
        p.main(
            class("app/Advice")
                .annotated(&["org/springframework/web/bind/annotation/ControllerAdvice"]),
        );
        let advice_added = p.model();

        assert!(changed(&before, &plain_added, "app/SliceTest").is_empty());
        assert_eq!(
            changed(&plain_added, &advice_added, "app/SliceTest"),
            ["spring-structure"]
        );
    }

    #[test]
    fn slices_depend_on_the_configuration_spring_finds_up_the_package_tree() {
        let p = Project::new();
        p.main(class("app/Wired"));
        p.test(
            class("app/web/WebTestApplication")
                .annotated(&[BOOT_APPLICATION])
                .refs(&["app/Wired"]),
        );
        p.test(class("app/web/api/SliceTest").annotated(&[WEB_MVC_TEST]));
        p.test(class("app/other/OtherSliceTest").annotated(&[WEB_MVC_TEST]));
        let before = p.model();

        p.main(class("app/Wired").strings(&["edited"]));
        let after = p.model();

        assert_eq!(
            changed(&before, &after, "app/web/api/SliceTest"),
            ["spring-config"]
        );
        assert!(changed(&before, &after, "app/other/OtherSliceTest").is_empty());
    }

    #[test]
    fn resources_belong_to_the_tests_that_name_them() {
        let p = Project::new();
        p.test(
            class("app/ByName")
                .refs(&["java/io/File"])
                .strings(&["loads named.json at startup"]),
        );
        p.test(
            class("app/ByPath")
                .calls("java/lang/Class", "getResource")
                .strings(&["/corpus/one.txt"]),
        );
        p.test(class("app/Reader").refs(&["java/nio/file/Files"]));
        p.test(class("app/NoFiles"));
        p.file("src/test/resources/named.json", b"1");
        p.file("src/test/resources/corpus/one.txt", b"1");
        p.file("src/test/resources/corpus/two.txt", b"1");
        p.file("src/main/resources/application.yml", b"1");
        let before = p.model();

        p.file("src/test/resources/named.json", b"2");
        let named = p.model();
        p.file("src/test/resources/corpus/two.txt", b"2");
        let sibling = p.model();
        p.file("src/main/resources/application.yml", b"2");
        let ambient = p.model();

        assert_eq!(changed(&before, &named, "app/ByName"), ["named-resources"]);
        assert!(changed(&before, &named, "app/ByPath").is_empty());
        assert!(changed(&before, &named, "app/Reader").is_empty());

        assert_eq!(changed(&named, &sibling, "app/ByPath"), ["literal-paths"]);
        assert!(changed(&named, &sibling, "app/Reader").is_empty());

        for test in ["app/ByName", "app/ByPath", "app/Reader"] {
            assert_eq!(
                changed(&sibling, &ambient, test),
                ["ambient-resources"],
                "{test}"
            );
        }
        assert!(changed(&before, &ambient, "app/NoFiles").is_empty());
    }

    #[test]
    fn a_test_that_can_start_a_process_depends_on_the_whole_module() {
        let p = Project::new();
        p.main(class("app/A"));
        p.test(class("app/ShellTest").refs(&["java/lang/ProcessBuilder"]));
        p.file("src/main/kotlin/app/A.kt", b"class A");
        let before = p.model();

        p.file("src/main/kotlin/app/A.kt", b"class A // comment");
        let after = p.model();

        assert!(before.unbounded("app/ShellTest"));
        assert_eq!(changed(&before, &after, "app/ShellTest"), ["unbounded"]);
    }

    #[test]
    fn a_multiplatform_module_is_read_from_its_targets_classes_and_all_its_source_sets() {
        let p = Project::new();
        let accessor =
            class("app/Strings").refs(&["org/jetbrains/compose/resources/StringResource"]);
        p.file(
            "build/classes/kotlin/desktop/main/app/Screen.class",
            &class("app/Screen").refs(&["app/Strings"]).bytes(),
        );
        p.file(
            "build/classes/kotlin/desktop/main/app/Strings.class",
            &accessor.bytes(),
        );
        p.file(
            "build/classes/kotlin/desktop/main/app/Plain.class",
            &class("app/Plain").bytes(),
        );
        p.file(
            "build/classes/kotlin/desktop/test/app/ScreenTest.class",
            &class("app/ScreenTest").refs(&["app/Screen"]).bytes(),
        );
        p.file(
            "build/classes/kotlin/desktop/test/app/PlainTest.class",
            &class("app/PlainTest").refs(&["app/Plain"]).bytes(),
        );
        // Another target's classes are not this target's.
        p.file(
            "build/classes/kotlin/wasmJs/main/app/Web.class",
            &class("app/Web").bytes(),
        );
        p.file(
            "src/commonMain/composeResources/values/strings.xml",
            b"<a/>",
        );
        p.file("src/desktopTest/resources/fixture.json", b"{}");
        let before = p.multiplatform_model("desktop");
        assert_eq!(before.units(), ["app.PlainTest", "app.ScreenTest"]);

        // The screen's test draws text through the resource library, which reads the files.
        p.file(
            "src/commonMain/composeResources/values/strings.xml",
            b"<b/>",
        );
        let after = p.multiplatform_model("desktop");

        assert_eq!(
            changed(&before, &after, "app/ScreenTest"),
            ["ambient-resources"]
        );
        assert!(changed(&before, &after, "app/PlainTest").is_empty());
    }

    #[test]
    fn build_files_reach_every_test() {
        let p = Project::new();
        p.test(class("app/UnitTest"));
        p.file("build.gradle.kts", b"plugins {}");
        let before = p.model();

        p.file("build.gradle.kts", b"plugins { java }");
        let after = p.model();

        assert_eq!(changed(&before, &after, "app/UnitTest"), ["build"]);
    }

    #[test]
    fn a_module_without_compiled_classes_is_an_error() {
        let p = Project::new();
        assert!(Model::load(Layout::new(p.root(), Path::new("."), None).unwrap()).is_err());
    }

    #[test]
    fn only_strings_that_look_like_paths_are_resolved() {
        assert!(path_shaped("src/main/kotlin"));
        assert!(path_shaped("application.yml"));
        assert!(!path_shaped("hello world.txt"));
        assert!(!path_shaped("(Ljava/lang/String;)V"));
        assert!(!path_shaped("word"));
        assert!(!path_shaped("a.toolongextension"));
    }
}
