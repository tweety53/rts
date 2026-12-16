//! The dependency model of one Gradle module: its compiled classes, what each test class can
//! reach, and the named parts ("components") that make up a test class's cache key.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::rc::Rc;

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};

use super::classfile::{self, ClassFile, is_word};
use super::members::{self, Members, Method};
use super::settings;
use super::sql;
use super::windows::{self, Used};
use crate::hash::{self, Digest, Hashes, walk};
use crate::stack::{Analysis, Components};

/// Part of every key. Bump the number when the rules below change, so results recorded under
/// the old rules stop matching.
const ID: &str = "jvm-5";

/// The kind of test that is watched for the SQL it sends and for nothing else.
pub const SQL_WATCHED: &str = "container";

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

/// Annotations that describe the data of the class they sit on, to whoever handles an object of
/// it. They do not make a framework pick the class up.
const DATA_ANNOTATIONS: [&str; 7] = [
    "com/fasterxml/jackson/",
    "tools/jackson/",
    "jakarta/validation/",
    "io/swagger/",
    "kotlinx/serialization/",
    "org/jetbrains/annotations/",
    "org/jspecify/",
];

/// Annotations that say what else belongs to the application of the class they are on, as a
/// test class says which configuration it needs. They do not get that class picked up.
const BRINGS_OTHERS: [&str; 1] = ["org/springframework/context/annotation/Import"];

/// Annotations on a method, or on its parameters, that act where the method is called or the
/// member is used: how a request reaches it, what is checked or opened around it, what is
/// injected into it. A test that never runs the method is not touched by them.
const LOCAL_ANNOTATIONS: [&str; 17] = [
    "org/springframework/web/bind/annotation/",
    "org/springframework/scheduling/annotation/Async",
    "org/springframework/transaction/annotation/",
    "org/springframework/security/access/",
    "org/springframework/security/core/annotation/",
    "org/springframework/data/",
    "org/springframework/cache/annotation/",
    "org/springframework/beans/factory/annotation/",
    "org/springframework/validation/annotation/",
    "org/springframework/format/annotation/",
    "org/springframework/lang/",
    "jakarta/persistence/",
    "jakarta/inject/",
    "jakarta/annotation/",
    "org/hibernate/annotations/",
    "io/micrometer/",
    "jakarta/transaction/",
];

/// Among the local ones by their package, those that act on every request of the application.
const HANDLES_FOR_ALL: [&str; 5] = [
    "org/springframework/web/bind/annotation/ExceptionHandler",
    "org/springframework/web/bind/annotation/InitBinder",
    "org/springframework/web/bind/annotation/ModelAttribute",
    "org/springframework/web/bind/annotation/ControllerAdvice",
    "org/springframework/web/bind/annotation/RestControllerAdvice",
];

/// Annotations on a method that a framework calls when an object of some type turns up: a
/// failure to answer for, an event. The type is named by the annotation or by what the method
/// takes.
const CALLED_FOR_AN_OBJECT: [&str; 3] = [
    "org/springframework/web/bind/annotation/ExceptionHandler",
    "org/springframework/context/event/EventListener",
    "org/springframework/transaction/event/TransactionalEventListener",
];

/// Annotations on a method that a framework calls once, for the bean the method returns.
const MAKES_A_BEAN: [&str; 2] = [
    "org/springframework/context/annotation/Bean",
    "org/springframework/context/annotation/Primary",
];

/// Annotations that make a class a bean and nothing more: it is there for whoever asks for it.
const PLAIN_BEAN: &str = "org/springframework/stereotype/";

/// Where files that a framework finds by convention live in a resources directory, besides its
/// top level.
const CONVENTION_DIR: &str = "META-INF/";

/// The annotation that hands one setting to the class it is on: `@Value("${app.mail.from}")`.
const ASKS_FOR_SETTING: &str = "org/springframework/beans/factory/annotation/Value";
/// The annotation that hands a class every setting under a prefix.
const BINDS_SETTINGS: &str = "org/springframework/boot/context/properties/ConfigurationProperties";
/// First words of the settings the framework reads itself, whoever else asks for them.
const FRAMEWORK_SETTINGS: [&str; 7] = [
    "spring",
    "server",
    "management",
    "logging",
    "debug",
    "trace",
    "info",
];
/// A file a framework finds by convention is searched for the names of settings up to this
/// size.
const SEARCHED_BYTES: u64 = 256 * 1024;

/// Where a build is written down, from the root: the usual files, and every script and version
/// catalog kept under `gradle`.
const BUILD_FILES: [&str; 6] = [
    "build.gradle.kts",
    "build.gradle",
    "settings.gradle.kts",
    "settings.gradle",
    "gradle.properties",
    "gradle",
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
    /// The name of the test task, when one is known: what the build gives it is then read
    /// from what `Gradle::compile` had written down.
    pub task: Option<String>,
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
            task: None,
        })
    }

    /// The same module, seen as the test task `name` sees it.
    pub fn for_task(mut self, name: &str) -> Layout {
        self.task = Some(name.to_string());
        self
    }

    /// The file Gradle writes what it gives the task into, and the file that says which build
    /// files it was written from.
    pub fn told(&self) -> Option<(PathBuf, PathBuf)> {
        let task = self.task.as_ref()?;
        let told = self
            .module
            .join("build")
            .join(super::gradle::TOLD.replace("NAME", task));
        let from = told.with_extension("from");
        Some((told, from))
    }

    /// A hash of the files the build is written in.
    pub fn build_files(&self, hashes: &Hashes) -> Result<String> {
        let mut build = Digest::new();
        let mut files: Vec<PathBuf> = BUILD_FILES.iter().map(|f| self.root.join(f)).collect();
        if self.module != self.root {
            files.extend(["build.gradle.kts", "build.gradle"].map(|f| self.module.join(f)));
        }
        files.push(self.root.join("buildSrc"));
        for path in &files {
            let hash = if path.exists() {
                hashes.path(path)?
            } else {
                "-".to_string()
            };
            build.field(&self.rel(path)).field(&hash);
        }
        Ok(build.finish())
    }

    /// What the build gives the task, as Gradle wrote it down from the build files as they are
    /// now. `None` when it did not: no task is known, the build was not prepared since a build
    /// file changed, or the task is not one Gradle could describe.
    fn told_by_the_build(&self, build_files: &str) -> Option<Told> {
        let (told, from) = self.told()?;
        if fs::read_to_string(from).ok()?.trim() != build_files {
            return None;
        }
        let text = fs::read_to_string(told).ok()?;
        if !text.starts_with("gradle ") {
            return None;
        }
        // The test names a task picks are told apart per test class: a task that lists its
        // classes one by one gets a new line with every new class.
        let mut rest = Digest::new();
        let (mut picked, mut dropped) = (Vec::new(), Vec::new());
        for line in text.lines() {
            if let Some(pattern) = line.strip_prefix("filter+ ") {
                picked.push(pattern.to_string());
            } else if let Some(pattern) = line.strip_prefix("filter- ") {
                dropped.push(pattern.to_string());
            } else {
                rest.field(line);
            }
        }
        Some(Told {
            rest: rest.finish(),
            picked,
            dropped,
        })
    }

    pub fn class_dirs(&self) -> Vec<(SourceSet, PathBuf)> {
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

/// What Gradle wrote down of what the build gives the test task.
struct Told {
    /// A hash of everything but the names below.
    rest: String,
    /// The test-name patterns the task picks its tests by, and those it leaves out.
    picked: Vec<String>,
    dropped: Vec<String>,
}

impl Told {
    /// What of the task's patterns decides about one test class (a dotted name): whether it
    /// picks by name at all, and every pattern that can match the class or a test in it.
    fn selection(&self, unit: &str) -> String {
        let simple = unit.rsplit('.').next().unwrap_or(unit);
        let matches = |pattern: &String| {
            let of = |name: &str| {
                pattern
                    .strip_prefix(name)
                    .is_some_and(|more| more.is_empty() || more.starts_with(['.', '$']))
            };
            // A pattern that starts with a capital names a class whatever its package.
            pattern.contains('*')
                || of(unit)
                || pattern.starts_with(char::is_uppercase) && of(simple)
        };
        let mut selection = Digest::new();
        selection.field(if self.picked.is_empty() {
            "all"
        } else {
            "picked"
        });
        for (sign, patterns) in [("+", &self.picked), ("-", &self.dropped)] {
            for pattern in patterns.iter().filter(|p| matches(p)) {
                selection.field(sign).field(pattern);
            }
        }
        selection.finish()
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
    /// An anonymous or local class.
    inside_a_method: bool,
    /// An abstract class or an interface.
    is_abstract: bool,
    /// Declares a JUnit test method, or is a `@Nested` test class.
    declares_tests: bool,
    reads_files: bool,
    unbounded: bool,
    testcontainers: bool,
    /// Resource file names that appear in the class's strings.
    resource_words: BTreeSet<String>,
    /// Existing files and directories the class names in a string.
    literal_paths: BTreeSet<PathBuf>,
    /// Directories of migrations it names the way a migration tool is told where to look
    /// (`filesystem:src/main/resources/db/migration`).
    migration_locations: BTreeSet<PathBuf>,
    /// The members of a main class one by one, unless its file could not be read that far.
    members: Option<Members>,
}

impl Class {
    /// What other code and frameworks see of the class without running it. A class that could
    /// not be taken apart counts as a whole.
    fn outline(&self) -> &str {
        self.members.as_ref().map_or(&self.hash, |m| &m.outline)
    }

    fn frame(&self) -> &str {
        self.members.as_ref().map_or(&self.hash, |m| &m.frame)
    }

    fn initializers(&self) -> &str {
        self.members
            .as_ref()
            .map_or(&self.hash, |m| &m.initializers)
    }

    fn method(&self, member: &str) -> Option<&Method> {
        self.members.as_ref()?.methods.get(member)
    }
}

struct Resource {
    /// `main/resources/a/b.json`.
    label: String,
    name: String,
    path: PathBuf,
    /// At the top of its resources directory or under `META-INF`, where frameworks look for
    /// files without being told.
    by_convention: bool,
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
    told: Option<Told>,
    all_main: String,
    spring_structure: String,
    wiring: String,
    /// The beans that only wait to be used: how each is declared and constructed.
    beans: String,
    /// Class -> what comes with using it besides its own code: the classes below it that a
    /// framework picks up, the methods that make a bean of it, the methods called for an object
    /// of it.
    around: HashMap<u32, String>,
    /// The methods that only make a bean, as `class#method`: with the descriptor, and by name.
    makers: HashSet<String>,
    maker_names: HashSet<String>,
    migrations: String,
    /// The migrations, read for what each changes.
    migration_files: sql::Migrations,
    ambient_resources: String,
    application_resources: String,
    /// The two above for a test that starts the whole application: without the settings that
    /// are told apart by key.
    ambient_started: String,
    application_rest: String,
    /// The settings that count for every test of a started application, file by file: the
    /// profile the file is for (if it is for one), its label, and those settings.
    settings_for_all: Vec<(Option<String>, String, String)>,
    /// Class -> the settings it, or a class below it, asks for by key, as they are set.
    settings: HashMap<u32, String>,
    all_resources: String,
    sources: String,
    reach: RefCell<HashMap<String, Rc<BitSet>>>,
    set_up: RefCell<HashMap<u32, String>>,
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
                    by_convention: !rel.contains('/') || rel.starts_with(CONVENTION_DIR),
                    hash: hashes.file(&path)?,
                    path,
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
                let members = match set {
                    SourceSet::Main => members::parse(&bytes).ok(),
                    SourceSet::Test | SourceSet::Fixtures => None,
                };
                parsed.insert(
                    file.name.clone(),
                    (file, set, hash::of_bytes(&bytes), members),
                );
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
        let settings_files = SettingsFiles::read(&resources);
        let mut asks = Vec::with_capacity(parsed.len());

        let mut resolver = PathResolver::new(&layout, &resource_roots);
        let mut classes = Vec::with_capacity(parsed.len());
        for (i, (name, (file, set, hash, members))) in parsed.into_iter().enumerate() {
            asks.push(settings_files.asked_by(&file, members.as_ref()));
            let declares_tests = file.declares_tests
                || file
                    .annotations
                    .iter()
                    .any(|a| classfile::CLASS_TEST_ANNOTATIONS.contains(&a.as_str()));
            let mut edges: BTreeSet<u32> = file
                .class_refs
                .iter()
                .filter_map(|r| index.get(r).copied())
                .collect();
            edges.extend(file.strings.iter().filter_map(|s| dotted.get(s).copied()));
            edges.remove(&(i as u32));
            let mut resource_words = BTreeSet::new();
            let mut literal_paths = BTreeSet::new();
            let mut migration_locations = BTreeSet::new();
            for s in &file.strings {
                if s.chars().count() < 400 {
                    for word in s.split(|c: char| !(is_word(c) || c == '.' || c == '-')) {
                        if resource_names.contains(word) {
                            resource_words.insert(word.to_string());
                        }
                    }
                }
                match resolver.migration_location(s) {
                    Some(location) => {
                        migration_locations.insert(location);
                    }
                    None => literal_paths.extend(resolver.resolve(s)),
                }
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
                inside_a_method: file.inside_a_method,
                is_abstract: file.is_abstract,
                declares_tests,
                resource_words,
                literal_paths,
                migration_locations,
                members,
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
        let mut migration_files = Vec::new();
        for r in resources.iter().filter(|r| r.migration) {
            let text = if r.name.to_ascii_lowercase().ends_with(".sql") {
                let text =
                    fs::read(&r.path).with_context(|| format!("reading {}", r.path.display()))?;
                Some(String::from_utf8_lossy(&text).into_owned())
            } else {
                None
            };
            migration_files.push((r.label.clone(), r.hash.clone(), text));
        }
        let migration_files = sql::Migrations::read(migration_files);
        let mut named_resources: BTreeMap<String, Vec<(String, String)>> = BTreeMap::new();
        let (mut ambient, mut all_resources, mut application_resources) =
            (Digest::new(), Digest::new(), Digest::new());
        // The same two for a test that starts the whole application, where the settings files
        // that can be taken apart count key by key.
        let (mut ambient_started, mut application_rest) = (Digest::new(), Digest::new());
        for (i, r) in resources.iter().enumerate() {
            if r.migration {
                continue;
            }
            let apart = settings_files.entries.contains_key(&i);
            all_resources.field(&r.label).field(&r.hash);
            if r.application {
                application_resources.field(&r.label).field(&r.hash);
                if !apart {
                    application_rest.field(&r.label).field(&r.hash);
                }
            }
            if named.contains(r.name.as_str()) {
                named_resources
                    .entry(r.name.clone())
                    .or_default()
                    .push((r.label.clone(), r.hash.clone()));
            } else if !claimed.contains(r.top.as_path()) {
                ambient.field(&r.label).field(&r.hash);
                if !apart {
                    ambient_started.field(&r.label).field(&r.hash);
                }
            }
        }
        let mut settings_rest = Vec::new();
        let settings = settings_files.by_class(&resources, &classes, &asks, &mut settings_rest);
        // A file for one profile is read where that profile is on, unless something reads it
        // by its name.
        let read_by_name = |name: &str| {
            named.contains(name)
                || settings_files
                    .entries
                    .values()
                    .flatten()
                    .any(|entry| entry.value.contains(name))
        };
        let settings_for_all = settings_rest
            .into_iter()
            .map(|(resource, hash)| {
                let r = &resources[resource];
                let profile = settings::profile(&r.name)
                    .filter(|_| !read_by_name(&r.name))
                    .map(str::to_string);
                (profile, r.label.clone(), hash)
            })
            .collect();

        // A build file matters to a test through what the build gives the test task. Where
        // Gradle wrote that down from these very build files, it stands for them.
        let build_files = layout.build_files(&hashes)?;
        let told = layout.told_by_the_build(&build_files);
        let build = told.as_ref().map_or(build_files, |told| told.rest.clone());

        let mut sources = Digest::new();
        for dir in layout.source_dirs()? {
            let hash = if dir.exists() {
                hashes.path(&dir)?
            } else {
                "-".to_string()
            };
            sources.field(&hash);
        }

        // What can act on every test of a started application without any of them calling it:
        // a class a framework picks up, as it is declared, and a method a framework calls on
        // its own. Code and members that act only where they are used are told apart per test
        // (see `observed`).
        //
        // A bean that only waits to be used is told apart from those: it counts for the tests
        // that run its code, for those that run code under a project type it stands under
        // (`around`), and for one test to see that the application still starts (`beans`).
        // The same goes for a method that only makes a bean, and for one called for an object
        // of a project type.
        let mut wiring = Digest::new();
        let mut beans = Digest::new();
        let mut around: BTreeMap<u32, Digest> = BTreeMap::new();
        let (mut makers, mut maker_names) = (HashSet::new(), HashSet::new());
        let mut outside = OutsideSupertypes::new(&classes);
        for (i, c) in classes.iter().enumerate() {
            let marking: Vec<&str> = acting(&classes, &c.annotations)
                .into_iter()
                .filter(|a| marks(c.set, a))
                .collect();
            // A class declared inside a method is made by the code around it, which whoever
            // depends on that code runs; nothing finds it by its type.
            if !marking.is_empty() || outside.has(i) && !c.inside_a_method {
                let waits = c.set == SourceSet::Main
                    && !outside.has(i)
                    && marking
                        .iter()
                        .all(|a| a.starts_with(PLAIN_BEAN) || local(a))
                    && set_up_keeps_to_itself(&classes, c);
                if waits {
                    beans
                        .field(&c.name)
                        .field(c.frame())
                        .field(c.initializers());
                } else {
                    wiring.field(&c.name).field(match c.set {
                        SourceSet::Main => c.frame(),
                        SourceSet::Test | SourceSet::Fixtures => &c.hash,
                    });
                }
                if c.set == SourceSet::Main {
                    for above in above(&classes, i) {
                        around
                            .entry(above as u32)
                            .or_insert_with(Digest::new)
                            .field(&c.name)
                            .field(c.frame());
                    }
                }
            }
            for (key, method) in c.members.iter().flat_map(|m| &m.methods) {
                let hooks: Vec<&str> = acting(&classes, &method.annotation_types)
                    .into_iter()
                    .filter(|a| !local(a))
                    .collect();
                if hooks.is_empty() {
                    continue;
                }
                // Two kinds of method a framework calls by itself act for some tests only.
                let all = |known: &[&str]| hooks.iter().all(|a| known.contains(a));
                let makes = all(&MAKES_A_BEAN) && keeps_to_itself(&classes, &c.name, method);
                let users = if all(&CALLED_FOR_AN_OBJECT) {
                    called_for(&classes, key, method)
                } else if makes {
                    made_by(&classes, key, method)
                } else {
                    None
                };
                let Some(users) = users else {
                    wiring.field(&c.name).field(key).field(&method.shape);
                    continue;
                };
                for class in users {
                    around
                        .entry(class as u32)
                        .or_insert_with(Digest::new)
                        .field(&c.name)
                        .field(key)
                        .field(&method.shape)
                        .field(&method.body);
                }
                // Either can keep the application from starting.
                beans
                    .field(&c.name)
                    .field(key)
                    .field(&method.shape)
                    .field(&method.body);
                if makes {
                    let name = key.split_once('(').map_or(key.as_str(), |(name, _)| name);
                    makers.insert(format!("{}#{key}", c.name));
                    maker_names.insert(format!("{}#{name}", c.name));
                }
            }
        }

        let (mut all_main, mut spring_structure) = (Digest::new(), Digest::new());
        let mut members: HashMap<String, Vec<u32>> = HashMap::new();
        let mut boot_configurations: HashMap<String, Vec<String>> = HashMap::new();
        let mut tests = BTreeSet::new();
        for (i, c) in classes.iter().enumerate() {
            let top = top_level(&c.name);
            members.entry(top.to_string()).or_default().push(i as u32);
            if c.set == SourceSet::Test && runs_tests(&classes, &index, i) {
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
            build,
            told,
            all_main: all_main.finish(),
            spring_structure: spring_structure.finish(),
            wiring: wiring.finish(),
            beans: beans.finish(),
            makers,
            maker_names,
            around: around
                .into_iter()
                .map(|(class, digest)| (class, digest.finish()))
                .collect(),
            migrations: migration_files.whole(),
            migration_files,
            ambient_resources: ambient.finish(),
            application_resources: application_resources.finish(),
            ambient_started: ambient_started.finish(),
            application_rest: application_rest.finish(),
            settings_for_all,
            settings,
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
            set_up: RefCell::new(HashMap::new()),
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
        if kind == Kind::Boot {
            return self.started_parts(test);
        }
        let own = self.reach(test);
        let mut parts = Components::new();
        parts.insert("build", self.build.clone());
        self.selection_part(test, &mut parts);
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
            // A place a migration tool is told to look counts through the migrations, where
            // the test's SQL is watched (see `observed`).
            self.resource_parts(&reach, kind != Kind::Container, &mut parts)?;
        }

        if reach.iter().any(|i| self.classes[i as usize].unbounded) {
            parts.insert("unbounded", self.everything());
        }
        // Component scanning can pick up a class that appears or changes its annotations, and
        // the framework reads its settings files whoever else names them.
        if kind == Kind::Slice {
            parts.insert("spring-structure", self.spring_structure.clone());
            parts.insert("app-resources", self.application_resources.clone());
        }
        Ok(parts)
    }

    /// The parts of a test that starts the whole application, as far as they can be derived.
    ///
    /// Which of the application's code such a test runs is seen when it runs (see `observed`),
    /// so nothing is derived from the main classes its bytecode could reach. Derived are its
    /// own side, and what acts on every test of a started application.
    fn started_parts(&self, test: &str) -> Result<Components> {
        let mut side = BitSet::new(self.classes.len());
        let mut named: BTreeSet<u32> = BTreeSet::new();
        for i in self.reach(test).iter() {
            let c = &self.classes[i as usize];
            if c.set == SourceSet::Main {
                continue;
            }
            side.insert(i);
            named.extend(
                c.edges
                    .iter()
                    .filter(|e| self.classes[**e as usize].set == SourceSet::Main),
            );
        }
        let mut parts = Components::new();
        parts.insert("build", self.build.clone());
        self.selection_part(test, &mut parts);
        parts.insert("reach", self.classes_hash(side.iter()));
        // Test code can rely on how a class is declared without running any of it: a class
        // literal in an annotation, a type it mocks.
        let mut declared = Digest::new();
        for i in named {
            let c = &self.classes[i as usize];
            declared.field(&c.name).field(c.outline());
        }
        parts.insert("declared", declared.finish());
        self.resource_parts(&side, false, &mut parts)?;
        // A setting counts where the class asking for it is used (see `observed`); the rest of
        // the settings files, and every other file the application finds itself, count here.
        parts.insert("ambient-resources", self.ambient_started.clone());
        parts.insert("app-resources", self.application_rest.clone());
        if side.iter().any(|i| self.classes[i as usize].unbounded) {
            parts.insert("unbounded", self.everything());
        }
        parts.insert("wiring", self.wiring.clone());
        Ok(parts)
    }

    /// The migrations that can matter to a test, from the names in the SQL it and the starts
    /// it used sent. Where the test names a place for a migration tool to look and no tool was
    /// seen at work for it, nothing says how the place is used: every migration counts.
    fn migrations_for(&self, test: &str, inputs: &[String], shared: &[&[String]]) -> String {
        let applied = shared
            .iter()
            .any(|inputs| matches!(inputs, [only] if only == windows::MIGRATED_INPUT));
        let names_a_place = || {
            self.reach(test)
                .iter()
                .any(|i| !self.classes[i as usize].migration_locations.is_empty())
        };
        if !applied && names_a_place() {
            return self.migrations.clone();
        }
        let sent = inputs
            .iter()
            .chain(shared.iter().flat_map(|inputs| inputs.iter()));
        self.migration_files
            .touching(sent.flat_map(|input| sql::named(input)))
    }

    /// The settings that count for every test of a started application, from the files its
    /// starts read: a file for one profile counts where that profile is on.
    fn settings_for(&self, shared: &[&[String]]) -> String {
        let on: HashSet<&str> = shared
            .iter()
            .flat_map(|inputs| inputs.iter())
            .filter_map(|input| input.strip_prefix(windows::PROFILE))
            .collect();
        let mut all = Digest::new();
        for (profile, label, settings) in &self.settings_for_all {
            // Every start tells of a profile; where none did, which are on is not known.
            let read = profile
                .as_deref()
                .is_none_or(|profile| on.is_empty() || on.contains(profile));
            if read {
                all.field(label).field(settings);
            }
        }
        all.finish()
    }

    /// Which of the task's test-name patterns can pick the class, or leave it or one of its
    /// tests out.
    fn selection_part(&self, test: &str, parts: &mut Components) {
        if let Some(told) = &self.told {
            parts.insert("selection", told.selection(&test.replace('/', ".")));
        }
    }

    /// The resource files the classes of `reach` can read.
    ///
    /// `with_locations` takes the directories of migrations named as a place for a migration
    /// tool as files like any other, for a test whose SQL nobody watches.
    fn resource_parts(
        &self,
        reach: &BitSet,
        with_locations: bool,
        parts: &mut Components,
    ) -> Result<()> {
        let mut words: BTreeSet<&str> = BTreeSet::new();
        let mut paths: BTreeSet<&Path> = BTreeSet::new();
        for i in reach.iter() {
            let c = &self.classes[i as usize];
            words.extend(c.resource_words.iter().map(String::as_str));
            paths.extend(c.literal_paths.iter().map(PathBuf::as_path));
            if with_locations {
                paths.extend(c.migration_locations.iter().map(PathBuf::as_path));
            }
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
        Ok(())
    }

    /// Everything a test that can start a process or open a socket may read.
    fn everything(&self) -> String {
        let mut everything = Digest::new();
        everything
            .field(&self.all_main)
            .field(&self.all_resources)
            .field(&self.migrations)
            .field(&self.sources);
        everything.finish()
    }

    fn find(&self, name: &str) -> Option<u32> {
        self.classes
            .binary_search_by(|c| c.name.as_str().cmp(name))
            .ok()
            .map(|i| i as u32)
    }

    fn find_main(&self, name: &str) -> Option<u32> {
        self.find(name)
            .filter(|i| self.classes[*i as usize].set == SourceSet::Main)
    }

    fn set_up_keeps_to_itself(&self, class: &Class) -> bool {
        set_up_keeps_to_itself(&self.classes, class)
    }

    /// Adds the classes to `inside`, with the main classes their fields are declared as, and
    /// so on: what an object of them holds.
    fn with_what_they_hold(&self, inside: &mut BTreeSet<u32>, mut queue: Vec<u32>) {
        while let Some(class) = queue.pop() {
            if inside.insert(class)
                && let Some(members) = &self.classes[class as usize].members
            {
                queue.extend(self.named_in(members.field_types.iter().map(String::as_str)));
            }
        }
    }

    /// The main classes that descriptors and generic signatures name.
    fn named_in<'a>(&self, texts: impl IntoIterator<Item = &'a str>) -> Vec<u32> {
        let mut found = Vec::new();
        for text in texts {
            // A class is written `Lcom/acme/Foo;`, or `Lcom/acme/Foo<` before its arguments.
            for (at, _) in text.match_indices('L') {
                let name = text[at + 1..].split([';', '<']).next().unwrap_or("");
                found.extend(self.find_main(name));
            }
        }
        found
    }

    /// The method `member` of the class or, when it only inherits it, of the nearest project
    /// class or interface above that declares it; with the class it was found in.
    fn declaring(&self, class: u32, member: &str) -> Option<(u32, &Method)> {
        let mut seen = HashSet::from([class]);
        let mut queue = vec![class];
        while let Some(i) = queue.pop() {
            let c = &self.classes[i as usize];
            if let Some(method) = c.method(member) {
                return Some((i, method));
            }
            for above in c.supers.iter().filter_map(|name| self.find_main(name)) {
                if seen.insert(above) {
                    queue.push(above);
                }
            }
        }
        None
    }

    /// The settings the class, or a class below it, asks for by key, as they are set now.
    fn settings_of(&self, class: u32) -> &str {
        self.settings.get(&class).map_or("", String::as_str)
    }

    /// A hash of everything that sets a class up: its constructors and static initializer, and
    /// the project code those lead to.
    ///
    /// A JVM sets a class up once, in whichever test first touches it, and every later test
    /// works with the result without running that code. So the code counts for each test that
    /// uses the class, whether or not it was seen running there.
    fn set_up(&self, class: u32) -> String {
        if let Some(hit) = self.set_up.borrow().get(&class) {
            return hit.clone();
        }
        let mut seen: BTreeSet<(u32, &str)> = BTreeSet::new();
        let mut queue: Vec<(u32, &str)> = match &self.classes[class as usize].members {
            Some(members) => members
                .methods
                .iter()
                .filter(|(_, method)| method.initializer)
                .map(|(key, _)| (class, key.as_str()))
                .collect(),
            None => vec![(class, "")],
        };
        while let Some((i, key)) = queue.pop() {
            if !seen.insert((i, key)) {
                continue;
            }
            let Some(method) = self.classes[i as usize].method(key) else {
                continue;
            };
            for (owner, name) in &method.refs {
                let Some(owner) = self.find_main(owner) else {
                    continue;
                };
                if name.contains('(') && self.classes[owner as usize].method(name).is_some() {
                    queue.push((owner, name.as_str()));
                }
            }
            // Naming a class is what sets it up the first time: its static initializer runs.
            for named in method.classes.iter().filter_map(|n| self.find_main(n)) {
                if let Some((key, _)) = self.classes[named as usize]
                    .members
                    .as_ref()
                    .and_then(|m| m.methods.get_key_value("<clinit>()V"))
                {
                    queue.push((named, key.as_str()));
                }
            }
        }
        let mut out = Digest::new();
        for (i, key) in seen {
            let c = &self.classes[i as usize];
            out.field(&c.name)
                .field(key)
                .field(c.method(key).map_or(&c.hash, |m| &m.body));
        }
        let out = out.finish();
        self.set_up.borrow_mut().insert(class, out.clone());
        out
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

    /// A full-context test is watched: no bytecode says which of the application's code a
    /// request sent into it ends up running. A test with a container of its own is watched for
    /// the SQL it sends, which says which migrations can matter to it.
    fn observes(&self, unit: &str) -> bool {
        matches!(self.kind_of(&internal(unit)), Kind::Boot | Kind::Container)
    }

    /// What the unit was seen running, as it is now. `inputs` are the methods it ran itself;
    /// each of `shared` holds the methods the start of an application it used ran.
    ///
    /// - `executed`: the code and the declaration of every method it ran.
    /// - `classes`: for every class it ran a method of or read a field of, and the project
    ///   classes above those, how the class is declared, what sets it up, and the settings it
    ///   asks for by key.
    /// - `named`: the declarations of methods without code that the code it ran calls, such as
    ///   those of a repository interface.
    /// - `start-code`: the code the application's start ran besides constructing objects, the
    ///   constructors that act on another object of the project, and the settings of the classes
    ///   that code is in.
    /// - `migrations`: the database migrations that change something the SQL it or the start
    ///   sent names, or something hanging together with that (see `sql`).
    fn observed(&self, unit: &str, inputs: &[String], shared: &[&[String]]) -> Result<Components> {
        let test = internal(unit);
        let mut parts = Components::new();
        parts.insert("migrations", self.migrations_for(&test, inputs, shared));
        if self.kind_of(&test) != Kind::Boot {
            return Ok(parts);
        }
        parts.insert("settings", self.settings_for(shared));
        let mut executed = Digest::new();
        let mut inside: BTreeSet<u32> = BTreeSet::new();
        let mut named: BTreeSet<(u32, &str)> = BTreeSet::new();
        for input in inputs {
            if sql::about_sql(input) {
                continue;
            }
            executed.field(input);
            let (class, member, handed) = match windows::used(input) {
                Some(Used::Method { class, member }) => (class, Some(member), false),
                Some(Used::Handed { class, member }) => (class, Some(member), true),
                Some(Used::Class(class)) => (class, None, false),
                None => continue,
            };
            let Some(i) = self.find_main(class) else {
                executed.field("-");
                continue;
            };
            inside.insert(i);
            let c = &self.classes[i as usize];
            // The method may never have been entered, so nothing made what it takes: the
            // framework would have, from how those classes and the ones they hold are declared.
            if handed && let Some(member) = member {
                let signature = c.method(member).map_or("", |m| m.signature.as_str());
                self.with_what_they_hold(&mut inside, self.named_in([member, signature]));
            }
            match member.and_then(|member| c.method(member)) {
                Some(method) => {
                    executed.field(&method.body).field(&method.shape);
                    for (owner, name) in &method.refs {
                        let Some(owner) = self.find_main(owner) else {
                            continue;
                        };
                        if name.contains('(') {
                            named.insert((owner, name));
                        } else {
                            inside.insert(owner);
                        }
                    }
                }
                // The whole class was used, or the class cannot be taken apart; or the method
                // is gone.
                None if member.is_none() || c.members.is_none() => {
                    executed.field(&c.hash);
                }
                None => {
                    executed.field("-");
                }
            }
        }
        // Whatever stands behind a method without code works from how the types its declaration
        // names are declared: a row is read into a class that nobody may have made.
        for (owner, name) in &named {
            let signature = |class: u32| {
                let members = self.classes[class as usize].members.as_ref();
                members.map_or("", |m| m.signature.as_str())
            };
            let texts = match self.declaring(*owner, name) {
                Some((_, method)) if method.has_code => continue,
                Some((found, method)) => [name, method.signature.as_str(), signature(found)],
                None => [name, "", signature(*owner)],
            };
            self.with_what_they_hold(&mut inside, self.named_in(texts));
        }

        if inside.iter().any(|i| self.classes[*i as usize].unbounded) {
            parts.insert("unbounded", self.everything());
        }

        let mut queue: Vec<u32> = inside.iter().copied().collect();
        while let Some(i) = queue.pop() {
            for above in &self.classes[i as usize].supers {
                if let Some(above) = self.find_main(above)
                    && inside.insert(above)
                {
                    queue.push(above);
                }
            }
        }
        let mut classes = Digest::new();
        for i in inside {
            let c = &self.classes[i as usize];
            classes
                .field(&c.name)
                .field(c.outline())
                .field(&self.set_up(i))
                .field(self.settings_of(i))
                .field(self.around.get(&i).map_or("", String::as_str));
        }

        let mut declarations = Digest::new();
        for (owner, name) in named {
            let c = &self.classes[owner as usize];
            match self.declaring(owner, name) {
                Some((_, method)) if method.has_code => {}
                Some((found, method)) => {
                    declarations
                        .field(&c.name)
                        .field(name)
                        .field(&method.shape)
                        .field(self.classes[found as usize].frame());
                }
                // Declared by a library type the class extends.
                None => {
                    declarations.field(&c.name).field(name).field(c.frame());
                }
            }
        }

        let mut start = Digest::new();
        for input in shared.iter().flat_map(|inputs| inputs.iter()) {
            let Some(Used::Method { class, member } | Used::Handed { class, member }) =
                windows::used(input)
            else {
                continue;
            };
            let Some(i) = self.find_main(class) else {
                start.field(input).field("-");
                continue;
            };
            let c = &self.classes[i as usize];
            // A constructor that only makes its object matters to the tests that go on to use
            // the object, and they depend on it themselves. One that does something with
            // another object of the project has left that done for every test. Which of the
            // class's constructors ran does not matter: one that takes something new has
            // another descriptor, and the one seen running is gone.
            if is_initializer(member) {
                if !self.set_up_keeps_to_itself(c) {
                    start
                        .field(class)
                        .field(c.initializers())
                        .field(self.settings_of(i));
                }
                continue;
            }
            // The same for a method that only makes a bean, found again by its name.
            let name = member.split_once('(').map_or(member, |(name, _)| name);
            if self.makers.contains(&input[2..])
                || c.method(member).is_none()
                    && self.maker_names.contains(&format!("{class}#{name}"))
            {
                continue;
            }
            start.field(input);
            match c.method(member) {
                Some(method) => start.field(&method.body).field(&method.shape),
                None if c.members.is_none() => start.field(&c.hash),
                None => start.field("-"),
            };
            // Whatever the start read of the class's settings went into what it was building.
            start.field(self.settings_of(i));
        }

        parts.insert("executed", executed.finish());
        parts.insert("classes", classes.finish());
        parts.insert("named", declarations.finish());
        parts.insert("start-code", start.finish());
        Ok(parts)
    }

    /// What one test starting the application again is enough to check: how every class the
    /// start ran code of is declared and constructed, and the same for every bean that only
    /// waits to be used, which covers one that is new. A change there can keep the application
    /// from starting, which any one test shows; what else it changes shows in the tests that
    /// run code of that class, and those depend on it themselves.
    ///
    ///
    /// The same goes for the database migrations: whether they still apply shows wherever one
    /// test has them applied, and what a migration changes shows in the tests whose SQL names
    /// it.
    fn shared_check(&self, inputs: &[String]) -> Result<Option<(&'static str, String)>> {
        if matches!(inputs, [only] if only == windows::MIGRATED_INPUT) {
            return Ok(Some(("migrations-apply", self.migrations.clone())));
        }
        let mut started: BTreeSet<&str> = BTreeSet::new();
        for input in inputs {
            match windows::used(input) {
                Some(
                    Used::Method { class, .. } | Used::Handed { class, .. } | Used::Class(class),
                ) => {
                    started.insert(class);
                }
                None => {}
            }
        }
        let mut check = Digest::new();
        check.field(&self.beans);
        for name in started {
            check.field(name);
            match self.find_main(name) {
                Some(i) => {
                    let c = &self.classes[i as usize];
                    check
                        .field(c.outline())
                        .field(c.initializers())
                        .field(self.settings_of(i))
                }
                None => check.field("-"),
            };
        }
        Ok(Some(("start-check", check.finish())))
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

/// The settings files that can be taken apart by key.
struct SettingsFiles {
    /// Index of the resource -> its entries.
    entries: BTreeMap<usize, Vec<settings::Entry>>,
    /// Every key, and both sides of every key cut at one of its dots, as `settings::normalized`
    /// writes them: all a text has to be to take part in naming a key.
    parts: HashSet<String>,
}

/// How one class names settings.
#[derive(Default)]
struct Asked {
    /// Keys and prefixes handed to the class: the values reach its code and nothing else.
    handed: Vec<String>,
    /// Texts that could name a key some other way, where what the setting decides cannot be
    /// followed: a condition on a bean, a schedule, a lookup by name.
    loose: HashSet<String>,
    /// Keys named as `${key}` in such a text.
    loose_keys: Vec<String>,
}

impl SettingsFiles {
    fn read(resources: &[Resource]) -> SettingsFiles {
        let mut entries = BTreeMap::new();
        let mut parts = HashSet::new();
        for (i, r) in resources.iter().enumerate() {
            let top = r.by_convention && !r.label.contains(CONVENTION_DIR);
            if !(r.application && top && settings::is_settings_file(&r.name)) {
                continue;
            }
            let Some(found) = fs::read_to_string(&r.path)
                .ok()
                .and_then(|text| settings::entries(&r.name, &text))
            else {
                continue;
            };
            for entry in &found {
                let key = settings::normalized(&entry.key);
                for (at, _) in key.match_indices('.') {
                    parts.insert(key[..at].to_string());
                    parts.insert(key[at + 1..].to_string());
                }
                parts.insert(key);
            }
            entries.insert(i, found);
        }
        SettingsFiles { entries, parts }
    }

    fn asked_by(&self, file: &ClassFile, members: Option<&Members>) -> Asked {
        let mut asked = Asked::default();
        if self.entries.is_empty() {
            return asked;
        }
        let mut loose = |text: &str| {
            let name = settings::normalized(text);
            if self.parts.contains(&name) {
                asked.loose.insert(name);
            }
            asked.loose_keys.extend(
                settings::placeholders(text)
                    .into_iter()
                    .map(settings::normalized),
            );
        };
        match members {
            Some(members) => {
                for (annotation, text) in &members.annotation_strings {
                    match annotation.as_str() {
                        ASKS_FOR_SETTING => asked.handed.extend(
                            settings::placeholders(text)
                                .into_iter()
                                .map(settings::normalized),
                        ),
                        BINDS_SETTINGS => asked.handed.push(settings::normalized(text)),
                        _ => loose(text),
                    }
                }
                members.string_constants.iter().for_each(|text| loose(text));
            }
            // A class that is not taken apart: any text in it may name a key any way.
            None => file.strings.iter().for_each(|text| loose(text)),
        }
        asked
    }

    /// The settings of each class as they are set, for the keys handed to it or to a class
    /// below it. Every other setting goes into `rest`, under the file it is in: it counts for
    /// all that read the file.
    fn by_class(
        &self,
        resources: &[Resource],
        classes: &[Class],
        asks: &[Asked],
        rest: &mut Vec<(usize, String)>,
    ) -> HashMap<u32, String> {
        let mut by_class = HashMap::new();
        if self.entries.is_empty() {
            return by_class;
        }
        let loose: Vec<&HashSet<String>> = asks
            .iter()
            .map(|asked| &asked.loose)
            .filter(|loose| !loose.is_empty())
            .collect();
        let mut loose_keys: HashSet<&str> = asks
            .iter()
            .flat_map(|asked| &asked.loose_keys)
            .map(String::as_str)
            .collect();
        let in_values: Vec<String> = self
            .entries
            .values()
            .flatten()
            .flat_map(|entry| settings::placeholders(&entry.value))
            .map(settings::normalized)
            .collect();
        loose_keys.extend(in_values.iter().map(String::as_str));
        // Other files a framework finds by itself can name a setting as well.
        let searched: Vec<String> = resources
            .iter()
            .enumerate()
            .filter(|(i, r)| r.by_convention && !r.migration && !self.entries.contains_key(i))
            .filter(|(_, r)| fs::metadata(&r.path).is_ok_and(|m| m.len() <= SEARCHED_BYTES))
            .filter_map(|(_, r)| fs::read_to_string(&r.path).ok())
            .collect();

        let mut handed: BTreeMap<u32, Vec<(&str, usize, &str, &str)>> = BTreeMap::new();
        let digest = |rows: &mut Vec<(&str, usize, &str, &str)>, into: &mut Digest| {
            rows.sort_unstable();
            for (label, document, key, value) in rows {
                into.field(label)
                    .field(&document.to_string())
                    .field(key)
                    .field(value);
            }
        };
        for (resource, entries) in &self.entries {
            let mut for_all = Vec::new();
            let label = resources[*resource].label.as_str();
            for entry in entries {
                let key = settings::normalized(&entry.key);
                let first = entry.key.split(['.', '[']).next().unwrap_or_default();
                let under = |claim: &str| {
                    key.strip_prefix(claim)
                        .is_some_and(|more| more.is_empty() || more.starts_with(['.', '[']))
                };
                let owners: Vec<u32> = asks
                    .iter()
                    .enumerate()
                    .filter(|(_, asked)| asked.handed.iter().any(|claim| under(claim)))
                    .map(|(i, _)| i as u32)
                    .collect();
                let named_loosely = loose_keys.iter().any(|named| under(named))
                    || loose.iter().any(|texts| {
                        texts.contains(&key)
                            || key.match_indices('.').any(|(at, _)| {
                                texts.contains(&key[..at]) && texts.contains(&key[at + 1..])
                            })
                    })
                    || searched.iter().any(|text| text.contains(&entry.key));
                let row = (
                    label,
                    entry.document,
                    entry.key.as_str(),
                    entry.value.as_str(),
                );
                if owners.is_empty() || named_loosely || FRAMEWORK_SETTINGS.contains(&first) {
                    for_all.push(row);
                } else {
                    for owner in owners {
                        handed.entry(owner).or_default().push(row);
                    }
                }
            }
            if !for_all.is_empty() {
                let mut of_the_file = Digest::new();
                digest(&mut for_all, &mut of_the_file);
                rest.push((*resource, of_the_file.finish()));
            }
        }

        // A class below can hand what it is given to the class above, which then runs with it.
        let find = |name: &str| {
            classes
                .binary_search_by(|c| c.name.as_str().cmp(name))
                .ok()
                .filter(|i| classes[*i].set == SourceSet::Main)
        };
        let mut reaching: BTreeMap<u32, BTreeMap<&str, String>> = BTreeMap::new();
        for (owner, mut rows) in handed {
            let mut own = Digest::new();
            digest(&mut rows, &mut own);
            let own = own.finish();
            let mut seen = HashSet::from([owner as usize]);
            let mut queue = vec![owner as usize];
            while let Some(i) = queue.pop() {
                reaching
                    .entry(i as u32)
                    .or_default()
                    .insert(&classes[owner as usize].name, own.clone());
                for above in classes[i].supers.iter().filter_map(|name| find(name)) {
                    if seen.insert(above) {
                        queue.push(above);
                    }
                }
            }
        }
        for (class, owners) in reaching {
            let mut all = Digest::new();
            for (owner, settings) in owners {
                all.field(owner).field(&settings);
            }
            by_class.insert(class, all.finish());
        }
        by_class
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
    let within = |prefixes: &[&str]| prefixes.iter().any(|p| annotation.starts_with(p));
    if within(&LANGUAGE) || BRINGS_OTHERS.contains(&annotation) {
        return false;
    }
    match set {
        SourceSet::Main => !within(&DATA_ANNOTATIONS),
        SourceSet::Test | SourceSet::Fixtures => {
            !(within(&TEST_FRAMEWORKS)
                || annotation.starts_with("org/springframework/") && annotation.contains("/test/"))
        }
    }
}

/// What annotations act as. One the project declares is known to a framework only through the
/// annotations it carries itself, so it stands for those; with none, the project's own code
/// reads it, where the class or the method it is on is used.
fn acting<'a>(
    classes: &'a [Class],
    annotations: impl IntoIterator<Item = &'a String>,
) -> Vec<&'a str> {
    fn add<'a>(classes: &'a [Class], annotation: &'a str, depth: u8, out: &mut Vec<&'a str>) {
        let declared = classes
            .binary_search_by(|c| c.name.as_str().cmp(annotation))
            .ok()
            .map(|i| &classes[i])
            .filter(|c| {
                c.supers
                    .iter()
                    .any(|s| s == "java/lang/annotation/Annotation")
            });
        match declared {
            // Annotations cannot carry each other in a circle that means anything.
            Some(class) if depth < 8 => {
                for carried in &class.annotations {
                    add(classes, carried, depth + 1, out);
                }
            }
            _ => out.push(annotation),
        }
    }
    let mut out = Vec::new();
    for annotation in annotations {
        add(classes, annotation, 0, &mut out);
    }
    out
}

/// Whether an annotation on a method or its parameters acts only where the method is used.
fn local(annotation: &str) -> bool {
    let within = |prefixes: &[&str]| prefixes.iter().any(|p| annotation.starts_with(p));
    within(&LANGUAGE)
        || within(&DATA_ANNOTATIONS)
        || within(&LOCAL_ANNOTATIONS) && !HANDLES_FOR_ALL.contains(&annotation)
}

/// Whether the code of a constructor or static initializer leaves the other objects of the
/// project alone: it calls no method of another project class, making objects aside.
fn keeps_to_itself(classes: &[Class], class: &str, method: &Method) -> bool {
    !method.refs.iter().any(|(owner, name)| {
        owner != class
            && name.contains('(')
            && !is_initializer(name)
            && classes
                .binary_search_by(|c| c.name.as_str().cmp(owner))
                .is_ok_and(|i| classes[i].set == SourceSet::Main)
    })
}

/// Whether every constructor and the static initializer of the class leave the other objects of
/// the project alone. Not known for a class that cannot be taken apart.
fn set_up_keeps_to_itself(classes: &[Class], class: &Class) -> bool {
    class.members.as_ref().is_some_and(|members| {
        members
            .methods
            .values()
            .filter(|method| method.initializer)
            .all(|method| keeps_to_itself(classes, &class.name, method))
    })
}

/// The class names in a descriptor.
fn class_names(descriptor: &str) -> Vec<&str> {
    let mut names = Vec::new();
    let mut rest = descriptor;
    while let Some((_, from)) = rest.split_once('L')
        && let Some((name, after)) = from.split_once(';')
    {
        names.push(name);
        rest = after;
    }
    names
}

fn main_class(classes: &[Class], name: &str) -> Option<usize> {
    classes
        .binary_search_by(|c| c.name.as_str().cmp(name))
        .ok()
        .filter(|i| classes[*i].set == SourceSet::Main)
}

/// The classes whose objects a method is called for: those its annotation names or, when it
/// names none, those the method takes. `None` unless every one of them is the project's: who
/// makes an object of a library's type cannot be seen.
fn called_for(classes: &[Class], key: &str, method: &Method) -> Option<Vec<usize>> {
    let mut names: Vec<&str> = method
        .annotation_classes
        .iter()
        .filter(|(annotation, _)| CALLED_FOR_AN_OBJECT.contains(&annotation.as_str()))
        .flat_map(|(_, class)| class_names(class))
        .collect();
    if names.is_empty() {
        let taken = key.split_once('(').map_or("", |(_, rest)| rest);
        names = class_names(taken.split_once(')').map_or("", |(taken, _)| taken));
    }
    let found: Option<Vec<usize>> = names.iter().map(|n| main_class(classes, n)).collect();
    found.filter(|found| !found.is_empty())
}

/// The classes that a method making a bean counts for: the project type it returns, the
/// project classes it constructs, and the project types above those, under which the bean
/// can be asked for. `None` when it returns something that is not the project's: what the
/// method then sets up cannot be followed.
fn made_by(classes: &[Class], key: &str, method: &Method) -> Option<Vec<usize>> {
    let returned = key.rsplit_once(')').map_or("", |(_, returned)| returned);
    let mut made: Vec<usize> = class_names(returned)
        .into_iter()
        .map(|name| main_class(classes, name))
        .collect::<Option<_>>()?;
    if made.is_empty() {
        return None;
    }
    let constructed = method
        .refs
        .iter()
        .filter(|(_, name)| name.starts_with("<init>"))
        .filter_map(|(owner, _)| main_class(classes, owner));
    made.extend(constructed);
    for class in made.clone() {
        made.extend(above(classes, class));
    }
    made.sort_unstable();
    made.dedup();
    Some(made)
}

/// The main classes of the project above a class, through any number of steps.
fn above(classes: &[Class], class: usize) -> Vec<usize> {
    let mut found = Vec::new();
    let mut queue = vec![class];
    while let Some(i) = queue.pop() {
        for name in &classes[i].supers {
            if let Ok(up) = classes.binary_search_by(|c| c.name.as_str().cmp(name))
                && classes[up].set == SourceSet::Main
                && up != class
                && !found.contains(&up)
            {
                found.push(up);
                queue.push(up);
            }
        }
    }
    found
}

/// A constructor or a static initializer, from a member's name and descriptor.
fn is_initializer(member: &str) -> bool {
    member.starts_with("<init>(") || member.starts_with("<clinit>(")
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

/// Whether a test engine runs the class `i` stands for: a concrete class that declares a test
/// member or carries a class-level test annotation, or inherits one from a project class, or
/// extends a library test base (a Kotest spec), or holds a nested class that does. An abstract
/// class's tests run through its concrete subclasses; helpers run none.
fn runs_tests(classes: &[Class], index: &HashMap<String, u32>, i: usize) -> bool {
    if classes[i].is_abstract {
        return false;
    }
    let mut seen = HashSet::new();
    let mut next = vec![i];
    while let Some(at) = next.pop() {
        if !seen.insert(at) {
            continue;
        }
        if classes[at].declares_tests {
            return true;
        }
        for s in &classes[at].supers {
            match index.get(s) {
                Some(&j) => next.push(j as usize),
                None if classfile::TEST_BASES.iter().any(|b| s.starts_with(b)) => return true,
                None => {}
            }
        }
    }
    false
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

    /// The directory of migrations a string names as a place for a migration tool to look.
    fn migration_location(&self, s: &str) -> Option<PathBuf> {
        if !path_shaped(s) || !matches!(s.split_once(':'), Some(("filesystem" | "classpath", _))) {
            return None;
        }
        let path = self.find(s)?;
        self.resource_roots
            .iter()
            .any(|root| root.join(MIGRATIONS) == path)
            .then_some(path)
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

        /// The model as the test task `name` sees it.
        pub fn model_for(&self, name: &str) -> Model {
            let layout = Layout::new(self.root(), Path::new("."), None).unwrap();
            Model::load(layout.for_task(name)).unwrap()
        }

        /// Writes what Gradle would have written down for the task `name`, from the build
        /// files as they are now.
        pub fn told(&self, name: &str, lines: &str) -> &Self {
            let layout = Layout::new(self.root(), Path::new("."), None)
                .unwrap()
                .for_task(name);
            let (told, from) = layout.told().unwrap();
            let build_files = layout.build_files(&Default::default()).unwrap();
            fs::create_dir_all(told.parent().unwrap()).unwrap();
            fs::write(told, lines).unwrap();
            fs::write(from, build_files).unwrap();
            self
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
    use crate::jvm::members::testkit::{self as kit, method};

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
        p.test(class("app/ATest").refs(&["app/A"]).with_a_test())
            .test(class("app/CTest").refs(&["app/C"]).with_a_test());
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
                .strings(&["(Lapp/ByDescriptor;)V", "app.ByName"])
                .with_a_test(),
        );
        let m = p.model();

        assert_eq!(m.units(), ["app.T"]);
        assert_eq!(m.main_reach("app/T"), 3);
    }

    #[test]
    fn only_classes_that_run_tests_are_units() {
        let p = Project::new();
        p.main(class("app/A"));
        p.test(class("app/Helper").refs(&["app/A"]))
            .test(class("app/HelperTest").refs(&["app/Helper"]).with_a_test())
            .test(class("app/Base").abstract_class().with_a_test())
            .test(class("app/Inherits").extends("app/Base"))
            .test(class("app/Outer"))
            .test(class("app/Outer$Inner").method_annotated("org/junit/Test"))
            .test(class("app/Holder"))
            .test(class("app/Holder$Group").annotated(&["org/junit/jupiter/api/Nested"]))
            .test(class("app/Rules").field_annotated("com/tngtech/archunit/junit/ArchTest"))
            .test(class("app/Properties").method_annotated("net/jqwik/api/Property"))
            .test(class("app/All").annotated(&["org/junit/platform/suite/api/Suite"]))
            .test(class("app/Spec").extends("io/kotest/core/spec/style/StringSpec"))
            .test(class("app/Fixture").extends("app/Lib"));
        let before = p.model();

        assert_eq!(
            before.units(),
            [
                "app.All",
                "app.HelperTest",
                "app.Holder",
                "app.Inherits",
                "app.Outer",
                "app.Properties",
                "app.Rules",
                "app.Spec"
            ]
        );

        p.test(class("app/Helper").refs(&["app/A"]).strings(&["edited"]));
        let after = p.model();
        assert_eq!(changed(&before, &after, "app/HelperTest"), ["reach"]);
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

    const STEREOTYPE: &str = "org/springframework/stereotype/Component";
    const IMPORT: &str = "org/springframework/context/annotation/Import";
    const BEAN: &str = "org/springframework/context/annotation/Bean";
    const GET: &str = "org/springframework/web/bind/annotation/GetMapping";

    /// Writes a main class that has real methods.
    fn main(p: &Project, spec: kit::ClassSpec) {
        p.file(
            &format!("build/classes/kotlin/main/{}.class", spec.name),
            &spec.bytes(),
        );
    }

    fn lines(inputs: &[&str]) -> Vec<String> {
        inputs.iter().map(|i| i.to_string()).collect()
    }

    /// The names of the observed components that differ between two models, for a test that
    /// ran `inputs` itself in an application whose start ran `start`.
    fn seen_changed(
        before: &Model,
        after: &Model,
        inputs: &[&str],
        start: &[&str],
    ) -> Vec<&'static str> {
        let (inputs, start) = (lines(inputs), lines(start));
        let a = before.observed("app.BootTest", &inputs, &[&start]).unwrap();
        let b = after.observed("app.BootTest", &inputs, &[&start]).unwrap();
        b.iter()
            .filter(|(name, value)| a.get(*name) != Some(*value))
            .map(|(name, _)| *name)
            .collect()
    }

    /// What changes for a full-context test that ran `inputs` when `edit` is applied: the
    /// derived components, then the observed ones.
    fn step(
        p: &Project,
        inputs: &[&str],
        start: &[&str],
        edit: &dyn Fn(),
    ) -> (Vec<&'static str>, Vec<&'static str>) {
        let from = p.model();
        edit();
        let to = p.model();
        (
            changed(&from, &to, "app/BootTest"),
            seen_changed(&from, &to, inputs, start),
        )
    }

    fn nothing() -> (Vec<&'static str>, Vec<&'static str>) {
        (Vec::new(), Vec::new())
    }

    fn seen(parts: &[&'static str]) -> (Vec<&'static str>, Vec<&'static str>) {
        (Vec::new(), parts.to_vec())
    }

    fn derived(parts: &[&'static str]) -> (Vec<&'static str>, Vec<&'static str>) {
        (parts.to_vec(), Vec::new())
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
    fn a_full_context_test_depends_on_the_code_of_the_methods_it_ran() {
        let p = Project::new();
        let a = || kit::class("app/A").annotated(STEREOTYPE, "");
        main(&p, a().with(method("run").push("x")).with(method("other")));
        main(&p, kit::class("app/B").with(method("run")));
        p.test(class("app/BootTest").annotated(&[SPRING_BOOT_TEST]));
        let ran = ["m app/A#run()V", "m app/Proxy$$Generated#run()V"];

        // A method it did not run, in a class it used and in one it never touched; and line
        // numbers moving.
        assert_eq!(
            step(&p, &ran, &[], &|| {
                main(
                    &p,
                    a().with(method("run").push("x").line(30))
                        .with(method("other").push("edited")),
                );
                main(&p, kit::class("app/B").with(method("run").push("edited")));
            }),
            nothing()
        );
        // The code of a method it ran, and then the method going away.
        assert_eq!(
            step(&p, &ran, &[], &|| {
                main(
                    &p,
                    a().with(method("run").push("edited")).with(method("other")),
                );
            }),
            seen(&["executed"])
        );
        assert_eq!(
            step(&p, &ran, &[], &|| main(&p, a().with(method("other")))),
            seen(&["classes", "executed"])
        );
    }

    #[test]
    fn a_full_context_test_depends_on_how_the_classes_it_ran_code_of_are_declared() {
        let p = Project::new();
        let a = || {
            kit::class("app/A")
                .extends("app/Base")
                .with(method("run"))
                .with(method("<init>"))
        };
        main(&p, a());
        main(&p, kit::class("app/Base").with(method("<init>")));
        main(&p, kit::class("app/Elsewhere").with(method("<init>")));
        p.test(class("app/BootTest").annotated(&[SPRING_BOOT_TEST]));
        let ran = ["m app/A#run()V"];

        // A helper only the class itself can call, and another class changing altogether.
        assert_eq!(
            step(&p, &ran, &[], &|| {
                main(&p, a().with(method("help").flags(0x0002)));
                main(
                    &p,
                    kit::class("app/Elsewhere")
                        .field("f", None)
                        .with(method("<init>").push("edited")),
                );
            }),
            nothing()
        );
        // A field, a new method a request could be mapped to, a constructor, and the same in
        // a class above it.
        assert_eq!(
            step(&p, &ran, &[], &|| main(&p, a().field("count", None))),
            seen(&["classes"])
        );
        assert_eq!(
            step(&p, &ran, &[], &|| {
                main(&p, a().with(method("list").annotated(GET, "/list")))
            }),
            seen(&["classes"])
        );
        assert_eq!(
            step(&p, &ran, &[], &|| {
                main(
                    &p,
                    kit::class("app/A")
                        .extends("app/Base")
                        .with(method("run"))
                        .with(method("<init>").push("edited")),
                )
            }),
            seen(&["classes"])
        );
        assert_eq!(
            step(&p, &ran, &[], &|| {
                main(
                    &p,
                    kit::class("app/Base").with(method("<init>").push("edited")),
                )
            }),
            seen(&["classes"])
        );
    }

    /// A JVM sets a class up once. The test that happens to be first runs that code; every
    /// later one works with the result.
    #[test]
    fn what_sets_a_class_up_counts_for_every_test_that_uses_the_class() {
        let p = Project::new();
        main(
            &p,
            kit::class("app/Catalog")
                .with(method("<clinit>").flags(0x0008).call("app/Loader", "load"))
                .with(method("find")),
        );
        main(&p, kit::class("app/Loader").with(method("load").push("v1")));
        main(
            &p,
            kit::class("app/Limits").with(method("<clinit>").flags(0x0008).push("5")),
        );
        main(
            &p,
            kit::class("app/Service").with(method("run").read("app/Limits", "MAX")),
        );
        p.test(class("app/BootTest").annotated(&[SPRING_BOOT_TEST]));

        // The loader ran in some earlier test's window, not in this one's.
        assert_eq!(
            step(&p, &["m app/Catalog#find()V"], &[], &|| {
                main(&p, kit::class("app/Loader").with(method("load").push("v2")))
            }),
            seen(&["classes"])
        );
        // A field is read without running any method of its class.
        assert_eq!(
            step(&p, &["m app/Service#run()V"], &[], &|| {
                main(
                    &p,
                    kit::class("app/Limits").with(method("<clinit>").flags(0x0008).push("9")),
                )
            }),
            seen(&["classes"])
        );
    }

    /// A repository interface has no code to run: what it does is in its declarations.
    #[test]
    fn a_full_context_test_depends_on_the_declarations_of_codeless_methods_it_called() {
        let p = Project::new();
        let repository = |query: &str| {
            kit::class("app/Repository").with(
                method("find")
                    .annotated("org/springframework/data/jpa/repository/Query", query)
                    .without_code(),
            )
        };
        main(&p, repository("select a"));
        main(
            &p,
            kit::class("app/Service")
                .with(method("run").call("app/Repository", "find"))
                .with(method("idle").call("app/Other", "find")),
        );
        main(
            &p,
            kit::class("app/Other").with(method("find").annotated(GET, "/a").without_code()),
        );
        p.test(class("app/BootTest").annotated(&[SPRING_BOOT_TEST]));
        let ran = ["m app/Service#run()V"];

        assert_eq!(
            step(&p, &ran, &[], &|| main(&p, repository("select b"))),
            seen(&["named"])
        );
        // Called only by a method the test did not run.
        assert_eq!(
            step(&p, &ran, &[], &|| {
                main(
                    &p,
                    kit::class("app/Other")
                        .with(method("find").annotated(GET, "/b").without_code()),
                )
            }),
            nothing()
        );
    }

    /// Whatever stands behind a method without code works from how the types that the method
    /// and its class name are declared: a row is read into a class nobody may have made.
    #[test]
    fn a_codeless_method_counts_with_the_types_its_declaration_names() {
        let p = Project::new();
        let row = |name: &str, fields: &[&str]| {
            fields
                .iter()
                .fold(kit::class(name), |c, field| c.field(field, None))
        };
        main(
            &p,
            kit::class("app/Rows")
                .implements("lib/Repository")
                .signed("Ljava/lang/Object;Llib/Repository<Lapp/Row;Ljava/lang/Long;>;")
                .with(method("count").typed("()Lapp/Tally;").without_code()),
        );
        main(&p, row("app/Row", &["id"]).holding("part", "Lapp/Part;"));
        main(&p, row("app/Part", &["id"]));
        main(&p, row("app/Tally", &["n"]));
        main(&p, row("app/Unrelated", &["id"]));
        main(
            &p,
            kit::class("app/Service")
                .with(method("count").call("app/Rows", "count()Lapp/Tally;"))
                .with(method("load").call("app/Rows", "findById")),
        );
        p.test(class("app/BootTest").annotated(&[SPRING_BOOT_TEST]));
        let counted = ["m app/Service#count()V"];
        let loaded = ["m app/Service#load()V"];
        let edit =
            |ran: &[&str], name: &str| step(&p, ran, &[], &|| main(&p, row(name, &["id", "more"])));

        // What the method returns, and what its class is declared over, with what that holds.
        assert_eq!(edit(&counted, "app/Tally"), seen(&["classes"]));
        assert_eq!(edit(&loaded, "app/Part"), seen(&["classes"]));
        assert_eq!(edit(&loaded, "app/Unrelated"), nothing());
    }

    #[test]
    fn code_the_start_of_the_application_ran_counts_for_every_test_using_it() {
        let p = Project::new();
        let config = |value: &str| {
            kit::class("app/Config")
                .annotated(STEREOTYPE, "")
                .with(method("<init>"))
                .with(method("mapper").annotated(BEAN, "").push(value))
        };
        let service = |value: &str| {
            kit::class("app/Service")
                .annotated(STEREOTYPE, "")
                .with(method("<init>").push(value))
                .with(method("run"))
        };
        main(&p, config("v1"));
        main(&p, service("v1"));
        p.test(class("app/BootTest").annotated(&[SPRING_BOOT_TEST]));
        let start = [
            "m app/Config#<init>()V",
            "m app/Config#mapper()V",
            "m app/Service#<init>()V",
        ];

        assert_eq!(
            step(&p, &[], &start, &|| main(&p, config("v2"))),
            seen(&["start-code"])
        );
        // A constructor only makes the object; the tests that go on to use it depend on it
        // themselves.
        let before = p.model();
        assert_eq!(
            step(&p, &[], &start, &|| main(&p, service("v2"))),
            nothing()
        );
        assert_eq!(
            step(&p, &["m app/Service#run()V"], &start, &|| {
                main(&p, service("v3"))
            }),
            seen(&["classes"])
        );
        // A constructor that does something with another object of the project is more than
        // that: what it did there stays, whoever uses the application afterwards.
        let constructed_by = |constructor: kit::MethodSpec| {
            kit::class("app/Service")
                .annotated(STEREOTYPE, "")
                .with(constructor)
                .with(method("run"))
        };
        let keeping_to_itself = constructed_by(
            method("<init>")
                .push("v3")
                .call("app/Service", "own")
                .create("app/Helper"),
        );
        let registering = |value: &str| {
            constructed_by(
                method("<init>")
                    .push(value)
                    .call("app/Registry", "register"),
            )
        };
        main(&p, kit::class("app/Registry").with(method("register")));
        assert_eq!(
            step(&p, &[], &start, &|| main(&p, keeping_to_itself.clone())),
            nothing()
        );
        assert_eq!(
            step(&p, &[], &start, &|| main(&p, registering("v3"))),
            (vec!["wiring"], vec!["start-code"])
        );
        assert_eq!(
            step(&p, &[], &start, &|| main(&p, registering("v4"))),
            seen(&["start-code"])
        );
        main(&p, service("v3"));
        // That the application still starts is for one of them to check.
        let check = |m: &Model| m.shared_check(&lines(&start)).unwrap().unwrap();
        assert_eq!(check(&before).0, "start-check");
        assert_ne!(check(&before), check(&p.model()));
        let again = p.model();
        main(&p, config("v3"));
        assert_eq!(check(&again), check(&p.model()));
    }

    #[test]
    fn what_a_framework_picks_up_on_its_own_counts_for_every_full_context_test() {
        let p = Project::new();
        let bean = || {
            kit::class("app/Bean")
                .annotated(STEREOTYPE, "")
                .with(method("run"))
        };
        main(&p, bean());
        main(&p, kit::class("app/Plain").with(method("run")));
        p.main(class("app/BaseRepository").implements(&["org/springframework/data/Repository"]));
        p.test(class("app/BootTest").annotated(&[SPRING_BOOT_TEST]));
        p.test(class("app/OtherTest").annotated(&[
            WEB_MVC_TEST,
            "org/junit/jupiter/api/Tag",
            IMPORT,
        ]));
        let step = |edit: &dyn Fn()| step(&p, &[], &[], edit);

        // Acts only where it is used: code, a member that a request is mapped to, a class
        // that only carries data, a plain class; and another test with test annotations only.
        assert_eq!(
            step(&|| {
                main(
                    &p,
                    bean()
                        .field("count", None)
                        .with(method("more").push("x"))
                        .with(method("list").annotated(GET, "/list")),
                );
                main(
                    &p,
                    kit::class("app/Plain").with(method("run").push("edited")),
                );
                main(&p, kit::class("app/New"));
                main(
                    &p,
                    kit::class("app/Dto")
                        .annotated("com/fasterxml/jackson/annotation/JsonInclude", ""),
                );
                p.test(
                    class("app/OtherTest")
                        .annotated(&[WEB_MVC_TEST, "org/junit/jupiter/api/Tag", IMPORT])
                        .strings(&["edited"]),
                );
            }),
            nothing()
        );
        // A class a framework picks up changes how it is declared, or appears.
        assert_eq!(
            step(&|| main(&p, bean().annotated("app/Primary", ""))),
            derived(&["wiring"])
        );
        assert_eq!(
            step(&|| main(
                &p,
                kit::class("app/NewBean").annotated("app/OwnStereotype", "")
            )),
            derived(&["wiring"])
        );
        // A method a framework calls on its own appears, or changes what it is declared as.
        assert_eq!(
            step(&|| {
                main(
                    &p,
                    kit::class("app/Plain").with(method("run")).with(
                        method("on")
                            .annotated("org/springframework/context/event/EventListener", ""),
                    ),
                )
            }),
            derived(&["wiring"])
        );
        // A class with a library type above it, also through a project class.
        assert_eq!(
            step(&|| {
                p.main(class("app/UserRepository").implements(&["app/BaseRepository"]));
            }),
            derived(&["wiring"])
        );
        // An annotation of the project's own that no framework knows: it is read by the
        // project's code, where the class or the method is used.
        let own = |name: &str| class(name).implements(&["java/lang/annotation/Annotation"]);
        p.main(own("app/Access"));
        main(&p, kit::class("app/Used").with(method("run")));
        assert_eq!(
            step(&|| {
                main(
                    &p,
                    kit::class("app/Used")
                        .annotated("app/Access", "")
                        .with(method("run").annotated("app/Access", "admin")),
                );
            }),
            nothing()
        );
        // One that carries a framework's annotation acts as that one does.
        p.main(
            own("app/Wiring").annotated(&["org/springframework/context/annotation/Configuration"]),
        );
        assert_eq!(
            step(&|| main(
                &p,
                kit::class("app/Used")
                    .annotated("app/Wiring", "")
                    .with(method("run"))
            )),
            derived(&["wiring"])
        );
        // Not a class declared inside a method: only the code around it makes one.
        assert_eq!(
            step(&|| {
                p.test(
                    class("app/OtherTest$check$1")
                        .implements(&["org/junit/jupiter/api/function/Executable"])
                        .inside_a_method(),
                );
                p.main(
                    class("app/Plain$run$1")
                        .implements(&["org/springframework/data/Repository"])
                        .inside_a_method(),
                );
            }),
            nothing()
        );
        // A test-side class with an annotation that is not a test framework's.
        assert_eq!(
            step(&|| {
                p.test(
                    class("app/TestBeans")
                        .annotated(&["org/springframework/context/annotation/Configuration"]),
                );
            }),
            derived(&["wiring"])
        );
    }

    /// A request can be turned down after its method was found and before the method is
    /// entered: by a check on who asks, or because what was sent does not fit what the method
    /// takes. The test still depends on how the method is declared, and on the types it takes.
    #[test]
    fn a_method_a_framework_was_about_to_call_counts_though_it_was_never_entered() {
        let p = Project::new();
        let api = |path: &str| {
            kit::class("app/Api").with(
                method("create")
                    .typed("(Lapp/Request;)V")
                    .annotated(GET, path),
            )
        };
        let item = |fields: &[&str]| {
            fields
                .iter()
                .fold(kit::class("app/Item"), |c, name| c.field(name, None))
        };
        main(&p, api("/items"));
        main(
            &p,
            kit::class("app/Request").holding("items", "Ljava/util/List<Lapp/Item;>;"),
        );
        main(&p, item(&["count"]));
        main(&p, kit::class("app/Other").with(method("run")));
        p.test(class("app/BootTest").annotated(&[SPRING_BOOT_TEST]));
        const HANDED: [&str; 1] = ["r app/Api#create(Lapp/Request;)V"];
        const ENTERED: [&str; 1] = ["m app/Api#create(Lapp/Request;)V"];

        assert_eq!(
            step(&p, &HANDED, &[], &|| main(&p, api("/things"))),
            seen(&["classes", "executed"])
        );
        // What it would have been handed, and what that holds.
        assert_eq!(
            step(&p, &HANDED, &[], &|| main(&p, item(&["count", "unit"]))),
            seen(&["classes"])
        );
        assert_eq!(
            step(&p, &HANDED, &[], &|| main(
                &p,
                kit::class("app/Other").with(method("run").push("edited"))
            )),
            nothing()
        );
        // A method that was entered made what it was handed, or the test did.
        assert_eq!(
            step(&p, &ENTERED, &[], &|| main(&p, item(&["count"]))),
            nothing()
        );
    }

    /// A method that a framework calls when an object of some type turns up (a failure to
    /// answer for, an event) acts in the tests in which such an object was made.
    #[test]
    fn a_method_called_for_an_object_counts_for_the_tests_that_made_one() {
        const HANDLER: &str = "org/springframework/web/bind/annotation/ExceptionHandler";
        const LISTENER: &str = "org/springframework/context/event/EventListener";
        let p = Project::new();
        let advice = |methods: Vec<kit::MethodSpec>| {
            methods.into_iter().fold(
                kit::class("app/Advice").annotated(
                    "org/springframework/web/bind/annotation/RestControllerAdvice",
                    "",
                ),
                kit::ClassSpec::with,
            )
        };
        main(&p, advice(Vec::new()));
        main(&p, kit::class("app/Failure").with(method("<init>")));
        main(
            &p,
            kit::class("app/Worse")
                .extends("app/Failure")
                .with(method("<init>")),
        );
        main(&p, kit::class("app/Other").with(method("run")));
        p.test(class("app/BootTest").annotated(&[SPRING_BOOT_TEST]));
        const FAILED: [&str; 1] = ["m app/Worse#<init>()V"];
        let on_failure = || {
            method("on")
                .typed("(Ljava/lang/Object;)V")
                .annotated(HANDLER, "class app/Failure")
        };

        // Named by the annotation, or by what the method takes.
        assert_eq!(
            step(&p, &FAILED, &[], &|| main(&p, advice(vec![on_failure()]))),
            seen(&["classes"])
        );
        assert_eq!(
            step(&p, &OTHER, &[], &|| main(&p, advice(Vec::new()))),
            nothing()
        );
        assert_eq!(
            step(&p, &FAILED, &[], &|| main(
                &p,
                advice(vec![
                    method("heard")
                        .typed("(Lapp/Failure;)V")
                        .annotated(LISTENER, "")
                ])
            )),
            seen(&["classes"])
        );
        // For an object that is not the project's, nobody can be seen making one.
        assert_eq!(
            step(&p, &OTHER, &[], &|| main(
                &p,
                advice(vec![
                    method("on")
                        .typed("(Lorg/springframework/web/HttpMediaTypeException;)V")
                        .annotated(HANDLER, "")
                ])
            )),
            derived(&["wiring"])
        );
    }

    /// A method that makes a bean out of what it is handed is that bean's constructor in
    /// another place.
    #[test]
    fn a_method_that_only_makes_a_bean_counts_where_the_bean_is_used() {
        const BEAN: &str = "org/springframework/context/annotation/Bean";
        let p = Project::new();
        let config = |methods: Vec<kit::MethodSpec>| {
            methods.into_iter().fold(
                kit::class("app/Config")
                    .annotated("org/springframework/context/annotation/Configuration", ""),
                kit::ClassSpec::with,
            )
        };
        let planner = |value: &str| {
            method("planner")
                .typed("()Lapp/Plans;")
                .annotated(BEAN, "")
                .push(value)
                .create("app/Planner")
                .call("app/Planner", "<init>")
        };
        main(&p, config(vec![planner("a")]));
        main(&p, kit::class("app/Plans"));
        main(
            &p,
            kit::class("app/Planner")
                .implements("app/Plans")
                .with(method("<init>"))
                .with(method("plan")),
        );
        main(&p, kit::class("app/Ledger").with(method("write")));
        main(&p, kit::class("app/Other").with(method("run")));
        p.test(class("app/BootTest").annotated(&[SPRING_BOOT_TEST]));
        const PLANNED: [&str; 1] = ["m app/Planner#plan()V"];
        let start = ["m app/Config#planner()Lapp/Plans;"];
        let check = |m: &Model| m.shared_check(&lines(&start)).unwrap().unwrap();

        let before = p.model();
        assert_eq!(
            step(&p, &OTHER, &start, &|| main(&p, config(vec![planner("b")]))),
            nothing()
        );
        assert_ne!(check(&before), check(&p.model()));
        assert_eq!(
            step(&p, &PLANNED, &start, &|| main(
                &p,
                config(vec![planner("c")])
            )),
            seen(&["classes"])
        );
        // One that makes something of a library's, or does more than make its bean, counts
        // for every test of the application it ran in.
        let clock = method("clock")
            .typed("()Ljava/time/Clock;")
            .annotated(BEAN, "");
        assert_eq!(
            step(&p, &OTHER, &start, &|| main(
                &p,
                config(vec![planner("c"), clock.clone()])
            )),
            derived(&["wiring"])
        );
        assert_eq!(
            step(&p, &OTHER, &start, &|| main(
                &p,
                config(vec![
                    planner("c").call("app/Ledger", "write"),
                    clock.clone()
                ])
            )),
            (vec!["wiring"], vec!["start-code"])
        );
    }

    /// A constructor or a bean-making method that takes something new has another descriptor:
    /// the one the start was seen running is gone. That is still a change to how the object is
    /// made, for the tests that use the object, and not to what the start did for all.
    #[test]
    fn a_constructor_or_bean_method_that_takes_something_new_counts_where_its_object_is_used() {
        const BEAN: &str = "org/springframework/context/annotation/Bean";
        let p = Project::new();
        let service = |constructor: &str| {
            kit::class("app/Service")
                .annotated(STEREOTYPE, "")
                .with(method("<init>").typed(constructor))
                .with(method("run"))
        };
        let config = |planner: &str| {
            kit::class("app/Config")
                .annotated("org/springframework/context/annotation/Configuration", "")
                .with(
                    method("planner")
                        .typed(planner)
                        .annotated(BEAN, "")
                        .call("app/Planner", "<init>"),
                )
        };
        main(&p, service("()V"));
        main(&p, config("()Lapp/Planner;"));
        main(&p, kit::class("app/Planner").with(method("plan")));
        main(&p, kit::class("app/Ledger").with(method("write")));
        main(&p, kit::class("app/Other").with(method("run")));
        p.test(class("app/BootTest").annotated(&[SPRING_BOOT_TEST]));
        let start = [
            "m app/Service#<init>()V",
            "m app/Config#planner()Lapp/Planner;",
        ];
        let check = |m: &Model| m.shared_check(&lines(&start)).unwrap().unwrap();

        let before = p.model();
        assert_eq!(
            step(&p, &OTHER, &start, &|| {
                main(&p, service("(Lapp/Ledger;)V"));
                main(&p, config("(Lapp/Ledger;)Lapp/Planner;"));
            }),
            nothing()
        );
        assert_ne!(check(&before), check(&p.model()));
        assert_eq!(
            step(&p, &["m app/Service#run()V"], &start, &|| main(
                &p,
                service("(Lapp/Ledger;Lapp/Planner;)V")
            )),
            seen(&["classes"])
        );
        // The new one does something to another object: that is done for every test.
        assert_eq!(
            step(&p, &OTHER, &start, &|| main(
                &p,
                kit::class("app/Service")
                    .annotated(STEREOTYPE, "")
                    .with(
                        method("<init>")
                            .typed("(Lapp/Ledger;)V")
                            .call("app/Ledger", "write")
                    )
                    .with(method("run"))
            )),
            (vec!["wiring"], vec!["start-code"])
        );
    }

    /// A plain bean does nothing until something uses it: a class asking for it, or for a type
    /// above it. So it counts where it is used, and whether the application still starts with
    /// it is for one test to check.
    #[test]
    fn a_bean_that_waits_to_be_used_does_not_count_for_every_full_context_test() {
        const SERVICE: &str = "org/springframework/stereotype/Service";
        const ADVICE: &str = "org/springframework/web/bind/annotation/RestControllerAdvice";
        let p = Project::new();
        main(
            &p,
            kit::class("app/CardPayments")
                .annotated(SERVICE, "")
                .implements("app/Payments")
                .with(method("<init>"))
                .with(method("pay")),
        );
        main(&p, kit::class("app/Payments"));
        main(&p, kit::class("app/Ledger").with(method("write")));
        main(&p, kit::class("app/Other").with(method("run")));
        p.main(
            class("app/Listener").implements(&["org/springframework/context/ApplicationListener"]),
        );
        p.test(class("app/BootTest").annotated(&[SPRING_BOOT_TEST]));
        let start = ["m app/CardPayments#<init>()V"];
        let check = |m: &Model| m.shared_check(&lines(&start)).unwrap().unwrap();
        let service = |name: &str| {
            kit::class(name)
                .annotated(SERVICE, "")
                .with(method("<init>"))
        };

        // A new one, and its constructor asking for something else.
        let before = p.model();
        assert_eq!(
            step(&p, &OTHER, &start, &|| main(&p, service("app/Reports"))),
            nothing()
        );
        let added = p.model();
        assert_ne!(check(&before), check(&added));
        main(
            &p,
            service("app/Reports").with(method("<init>").annotated("x/Lazy", "")),
        );
        assert_ne!(check(&added), check(&p.model()));
        // Under a type of the project: a test that ran code under that type may now be handed
        // the new one.
        assert_eq!(
            step(&p, &["m app/CardPayments#pay()V"], &start, &|| {
                main(&p, service("app/CashPayments").implements("app/Payments"))
            }),
            seen(&["classes"])
        );

        // More than waiting to be used: it applies to every request, a library finds it by its
        // type, or constructing it does something to another object.
        let for_all = |spec: kit::ClassSpec| step(&p, &OTHER, &start, &|| main(&p, spec.clone()));
        assert_eq!(
            for_all(kit::class("app/Errors").annotated(ADVICE, "")),
            derived(&["wiring"])
        );
        assert_eq!(
            for_all(service("app/Audit").implements("app/Listener")),
            derived(&["wiring"])
        );
        assert_eq!(
            for_all(
                kit::class("app/Booking")
                    .annotated(SERVICE, "")
                    .with(method("<init>").call("app/Ledger", "write"))
            ),
            derived(&["wiring"])
        );
    }

    #[test]
    fn a_full_context_test_derives_nothing_from_the_main_code_its_own_code_names() {
        let p = Project::new();
        main(&p, kit::class("app/Service").with(method("run")));
        main(&p, kit::class("app/Behind").with(method("run")));
        p.test(
            class("app/BootTest")
                .annotated(&[SPRING_BOOT_TEST])
                .refs(&["app/Service", "app/Fixture"]),
        );
        p.test(class("app/Fixture"));
        let step = |edit: &dyn Fn()| step(&p, &[], &[], edit);

        assert_eq!(
            step(&|| {
                main(
                    &p,
                    kit::class("app/Service").with(method("run").call("app/Behind", "run")),
                );
                main(
                    &p,
                    kit::class("app/Behind").with(method("run").push("edited")),
                );
            }),
            nothing()
        );
        // How a class the test names is declared, and the test's own side.
        assert_eq!(
            step(&|| {
                main(
                    &p,
                    kit::class("app/Service")
                        .with(method("run").call("app/Behind", "run"))
                        .with(method("more")),
                )
            }),
            derived(&["declared"])
        );
        assert_eq!(
            step(&|| {
                p.test(class("app/Fixture").strings(&["edited"]));
            }),
            derived(&["reach"])
        );
    }

    const VALUE: &str = "org/springframework/beans/factory/annotation/Value";
    const BOUND: &str = "org/springframework/boot/context/properties/ConfigurationProperties";
    const SETTINGS: &str = "src/main/resources/application.yml";

    /// A project whose `Mailer` asks for `app.mail.from` and `app.mail.ttl`, and whose
    /// `Storage` binds everything under `app.storage`.
    fn with_settings() -> Project {
        let p = Project::new();
        main(
            &p,
            kit::class("app/Mailer")
                .with(method("<init>").annotated(VALUE, "${app.mail.from}"))
                .with(method("send").annotated(VALUE, "#{${app.mail.ttl:24} * 2}")),
        );
        main(
            &p,
            kit::class("app/Storage")
                .annotated(BOUND, "app.storage")
                .with(method("<init>"))
                .with(method("getBucket")),
        );
        main(&p, kit::class("app/Other").with(method("run")));
        p.test(class("app/BootTest").annotated(&[SPRING_BOOT_TEST]));
        p.file(SETTINGS, settings("a", "b", "").as_bytes());
        p
    }

    fn settings(from: &str, bucket: &str, more: &str) -> String {
        format!(
            "app:\n  mail:\n    from: {from}\n  storage:\n    bucket-name: {bucket}\n  unused: 1\nspring:\n  main:\n    banner-mode: off\n{more}"
        )
    }

    const MAILER: [&str; 1] = ["m app/Mailer#send()V"];
    const OTHER: [&str; 1] = ["m app/Other#run()V"];

    #[test]
    fn a_setting_counts_for_the_tests_that_run_code_of_the_class_asking_for_it() {
        let p = with_settings();
        let edit = |ran: &[&str], text: String| {
            step(&p, ran, &[], &|| {
                p.file(SETTINGS, text.as_bytes());
            })
        };

        assert_eq!(
            edit(&MAILER, settings("changed", "b", "")),
            seen(&["classes"])
        );
        assert_eq!(edit(&OTHER, settings("again", "b", "")), nothing());
        // A key that was left to its default appears; in a file for one profile, too.
        assert_eq!(
            edit(&MAILER, settings("again", "b", "app.mail.ttl: 1\n")),
            seen(&["classes"])
        );
        assert_eq!(
            step(&p, &MAILER, &[], &|| {
                p.file(
                    "src/test/resources/application-test.properties",
                    b"app.mail.from=test\n",
                );
            }),
            seen(&["classes"])
        );
        // Comments and the order of keys say nothing.
        assert_eq!(
            step(&p, &MAILER, &[], &|| {
                p.file(
                    SETTINGS,
                    b"# moved\nspring.main.banner-mode: off\napp:\n  unused: 1\n  mail: {ttl: 1, from: again}\n  storage:\n    bucket-name: b\n",
                );
            }),
            nothing()
        );
    }

    #[test]
    fn settings_bound_by_prefix_count_where_the_bound_class_is_read() {
        let p = with_settings();
        let edit = || {
            p.file(SETTINGS, settings("a", "changed", "").as_bytes());
        };
        let from = p.model();
        edit();
        let to = p.model();
        let changes = |ran: &[&str], start: &[&str]| seen_changed(&from, &to, ran, start);

        assert!(changed(&from, &to, "app/BootTest").is_empty());
        assert_eq!(changes(&["m app/Storage#getBucket()V"], &[]), ["classes"]);
        assert!(changes(&OTHER, &[]).is_empty());
        // Constructed at the start: that it still can be is for one test to check. Read at the
        // start: the value went into whatever was being built.
        let constructed = ["m app/Storage#<init>()V"];
        assert!(changes(&OTHER, &constructed).is_empty());
        let check = |m: &Model| m.shared_check(&lines(&constructed)).unwrap().unwrap();
        assert_ne!(check(&from), check(&to));
        assert_eq!(
            changes(&OTHER, &["m app/Storage#getBucket()V"]),
            ["start-code"]
        );
    }

    #[test]
    fn a_setting_asked_for_below_counts_for_tests_running_code_of_the_class_above() {
        let p = with_settings();
        main(
            &p,
            kit::class("app/Mailer")
                .extends("app/Sender")
                .with(method("<init>").annotated(VALUE, "${app.mail.from}")),
        );
        main(&p, kit::class("app/Sender").with(method("send")));

        assert_eq!(
            step(&p, &["m app/Sender#send()V"], &[], &|| {
                p.file(SETTINGS, settings("changed", "b", "").as_bytes());
            }),
            seen(&["classes"])
        );
    }

    #[test]
    fn a_setting_nobody_can_be_seen_using_counts_for_every_full_context_test() {
        let for_all = |arrange: &dyn Fn(&Project), edit: &dyn Fn(&Project)| {
            let p = with_settings();
            arrange(&p);
            step(&p, &OTHER, &[], &|| edit(&p))
        };
        let mail = |p: &Project| {
            p.file(SETTINGS, settings("changed", "b", "").as_bytes());
        };
        let all = seen(&["settings"]);

        // Nobody asks for it; the framework's own.
        assert_eq!(
            for_all(&|_| {}, &|p| {
                p.file(
                    SETTINGS,
                    settings("a", "b", "")
                        .replace("unused: 1", "unused: 2")
                        .as_bytes(),
                );
            }),
            all
        );
        assert_eq!(
            for_all(&|_| {}, &|p| {
                p.file(
                    SETTINGS,
                    settings("a", "b", "").replace("off", "console").as_bytes(),
                );
            }),
            all
        );
        assert_eq!(
            for_all(
                &|p| main(
                    p,
                    kit::class("app/Asks")
                        .with(method("run").annotated(VALUE, "${spring.main.banner-mode}"))
                ),
                &|p| {
                    p.file(
                        SETTINGS,
                        settings("a", "b", "").replace("off", "console").as_bytes(),
                    );
                }
            ),
            all
        );
        // Named where it decides something other than a value handed to the class: by another
        // annotation, whole or as a prefix and a name; by code; on the test side.
        assert_eq!(
            for_all(
                &|p| main(
                    p,
                    kit::class("app/On").annotated("x/ConditionalOnProperty", "app.mail.from")
                ),
                &mail
            ),
            all
        );
        assert_eq!(
            for_all(
                &|p| main(
                    p,
                    kit::class("app/On")
                        .annotated("x/ConditionalOnProperty", "app.mail")
                        .with(method("run").annotated("x/Named", "from"))
                ),
                &mail
            ),
            all
        );
        assert_eq!(
            for_all(
                &|p| main(
                    p,
                    kit::class("app/On")
                        .with(method("run").annotated("x/Scheduled", "${app.mail.from}"))
                ),
                &mail
            ),
            all
        );
        assert_eq!(
            for_all(
                &|p| main(
                    p,
                    kit::class("app/Reads").with(method("run").push("app.mail.from"))
                ),
                &mail
            ),
            all
        );
        assert_eq!(
            for_all(
                &|p| {
                    p.test(class("app/TestBeans").strings(&["${app.mail.from}"]));
                },
                &mail
            ),
            all
        );
        // Named by another setting, or by another file the application reads.
        assert_eq!(
            for_all(
                &|p| {
                    p.file(
                        SETTINGS,
                        settings("a", "b", "app.link: ${app.mail.from}/x\n").as_bytes(),
                    );
                },
                &|p| {
                    p.file(
                        SETTINGS,
                        settings("changed", "b", "app.link: ${app.mail.from}/x\n").as_bytes(),
                    );
                }
            ),
            all
        );
        assert_eq!(
            for_all(
                &|p| {
                    p.file(
                        "src/main/resources/logback-spring.xml",
                        b"<springProperty source=\"app.mail.from\"/>",
                    );
                },
                &mail
            ),
            all
        );
    }

    #[test]
    fn a_settings_file_that_cannot_be_taken_apart_counts_as_a_whole() {
        let p = with_settings();
        let anchored = |from: &str| settings(from, "b", "x: &x 1\ny: *x\n");
        p.file(SETTINGS, anchored("a").as_bytes());

        assert_eq!(
            step(&p, &OTHER, &[], &|| {
                p.file(SETTINGS, anchored("changed").as_bytes());
            }),
            derived(&["ambient-resources", "app-resources"])
        );
    }

    /// A slice starts the framework too, and the framework reads the settings files whoever
    /// else names them.
    #[test]
    fn a_slice_depends_on_the_settings_files_as_a_whole() {
        let p = with_settings();
        p.test(class("app/SliceTest").annotated(&[WEB_MVC_TEST]));
        p.test(class("app/ReadsIt").strings(&["application.yml"]));
        let from = p.model();

        p.file(SETTINGS, settings("changed", "b", "").as_bytes());

        assert_eq!(
            changed(&from, &p.model(), "app/SliceTest"),
            ["app-resources"]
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
            let to = p.model();
            (
                changed(&from, &to, "app/BootTest"),
                seen_changed(&from, &to, &[], &[]),
            )
        };

        // The settings files count through what they set (see the tests on settings).
        assert_eq!(
            step("src/main/resources/application.yml"),
            seen(&["settings"])
        );
        assert_eq!(
            step("src/main/resources/templates/mail.html"),
            derived(&["ambient-resources", "app-resources"])
        );
        assert_eq!(
            step("src/test/resources/application-test.yml"),
            seen(&["settings"])
        );
        assert_eq!(
            step("src/test/resources/META-INF/spring.factories"),
            derived(&["ambient-resources", "app-resources"])
        );
    }

    /// A settings file for one profile is read by the applications that profile is on in.
    #[test]
    fn a_settings_file_for_a_profile_counts_where_the_profile_is_on() {
        let p = Project::new();
        p.test(class("app/BootTest").annotated(&[SPRING_BOOT_TEST]));
        p.file("src/main/resources/application.yml", b"spring.a: 1");
        p.file("src/main/resources/application-local.yml", b"spring.a: 2");
        p.file("src/test/resources/application-test.yml", b"spring.a: 3");
        let edit = |rel: &str, text: &str, start: &[&str]| {
            step(&p, &[], start, &|| {
                p.file(rel, text.as_bytes());
            })
        };
        let (local, test) = (
            "src/main/resources/application-local.yml",
            "src/test/resources/application-test.yml",
        );

        assert_eq!(edit(local, "spring.a: 4", &["p test"]), nothing());
        assert_eq!(edit(test, "spring.a: 5", &["p test"]), seen(&["settings"]));
        assert_eq!(
            edit(local, "spring.a: 6", &["p test", "p local"]),
            seen(&["settings"])
        );
        // The file for no profile is read by all.
        assert_eq!(
            edit(
                "src/main/resources/application.yml",
                "spring.a: 7",
                &["p test"]
            ),
            seen(&["settings"])
        );
        // A start that told of no profile: which are on is not known.
        assert_eq!(edit(local, "spring.a: 8", &[]), seen(&["settings"]));
        // Something reads the file by its name, whatever is on.
        p.file(
            "src/main/resources/application.yml",
            b"spring.config.import: classpath:application-local.yml",
        );
        assert_eq!(edit(local, "spring.a: 9", &["p test"]), seen(&["settings"]));
    }

    /// A migration counts for a full-context test whose SQL, or the SQL of the start it used,
    /// names something the migration changes or something hanging together with that.
    #[test]
    fn a_migration_counts_for_the_full_context_tests_whose_sql_it_can_touch() {
        let p = Project::new();
        p.test(class("app/BootTest").annotated(&[SPRING_BOOT_TEST]));
        let migration = |name: &str, sql: &str| {
            p.file(
                &format!("src/main/resources/db/migration/{name}"),
                sql.as_bytes(),
            );
        };
        migration("V1__users.sql", "create table users (id bigint);");
        migration(
            "V2__notes.sql",
            "create table notes (id bigint, user_id bigint references users (id));",
        );
        migration(
            "V3__jobs.sql",
            "create table jobs (id bigint); insert into notes values (1, null);",
        );
        let adding = |name: &'static str, sql: &'static str| move || migration(name, sql);

        let reads_notes: &[&str] = &["m app/A#run()V", "t notes", "t select"];
        let removes_users: &[&str] = &["T users", "T delete"];
        assert_eq!(
            step(
                &p,
                reads_notes,
                &[],
                &adding("V4.sql", "alter table jobs add x int;")
            ),
            nothing()
        );
        assert_eq!(
            step(
                &p,
                reads_notes,
                &[],
                &adding("V5.sql", "insert into users values (1);")
            ),
            seen(&["migrations"])
        );
        assert_eq!(
            step(
                &p,
                &["t users"],
                &[],
                &adding("V6.sql", "alter table notes add y int;")
            ),
            nothing()
        );
        assert_eq!(
            step(
                &p,
                removes_users,
                &[],
                &adding("V7.sql", "alter table notes add z int;")
            ),
            nothing()
        );
        assert_eq!(
            step(
                &p,
                removes_users,
                &[],
                &adding("V7b.sql", "alter table notes drop column id;")
            ),
            seen(&["migrations"])
        );
        // The start's SQL is every test's that used the start.
        assert_eq!(
            step(
                &p,
                &[],
                &["t jobs"],
                &adding("V8.sql", "alter table jobs add w int;")
            ),
            seen(&["migrations"])
        );
        // SQL that could not be watched takes every file, and so does a file that cannot be
        // followed.
        assert_eq!(
            step(
                &p,
                &["t *"],
                &[],
                &adding("V9.sql", "alter table jobs add u int;")
            ),
            seen(&["migrations"])
        );
        assert_eq!(
            step(
                &p,
                reads_notes,
                &[],
                &adding("V10.sql", "select setval('jobs_id_seq', 9);")
            ),
            seen(&["migrations"])
        );
    }

    /// Whether the migrations still apply shows wherever one test has them applied: the tests
    /// that did share that, and one of them running again is enough.
    #[test]
    fn one_test_checks_that_the_migrations_still_apply() {
        let p = Project::new();
        p.test(class("app/BootTest").annotated(&[SPRING_BOOT_TEST]));
        p.file(
            "src/main/resources/db/migration/V1__a.sql",
            b"create table a ();",
        );
        let applied = lines(&[windows::MIGRATED_INPUT]);
        let started = lines(&["m app/A#<init>()V"]);
        let before = p.model();

        p.file(
            "src/main/resources/db/migration/V2__b.sql",
            b"create table b ();",
        );
        let after = p.model();

        let (was, is) = (
            before.shared_check(&applied).unwrap().unwrap(),
            after.shared_check(&applied).unwrap().unwrap(),
        );
        assert_eq!((was.0, is.0), ("migrations-apply", "migrations-apply"));
        assert_ne!(was.1, is.1);
        assert_eq!(
            before.shared_check(&started).unwrap(),
            after.shared_check(&started).unwrap()
        );
    }

    /// A test with a container of its own is watched for its SQL alone: its code is followed
    /// through the bytecode as before.
    #[test]
    fn a_container_test_depends_on_the_migrations_its_sql_can_be_touched_by() {
        let p = Project::new();
        p.main(class("app/Repo"));
        p.test(
            class("app/DbTest")
                .refs(&[
                    "org/testcontainers/containers/PostgreSQLContainer",
                    "app/Repo",
                ])
                .strings(&["filesystem:src/main/resources/db/migration"]),
        );
        let migration = |name: &str, sql: &str| {
            p.file(
                &format!("src/main/resources/db/migration/{name}"),
                sql.as_bytes(),
            );
        };
        migration("V1.sql", "create table users (id bigint);");
        migration("V2.sql", "create table jobs (id bigint);");
        let before = p.model();
        migration("V3.sql", "alter table jobs add x int;");
        let after = p.model();
        let seen = |model: &Model, inputs: &[&str], shared: &[&[String]]| {
            model
                .observed("app.DbTest", &lines(inputs), shared)
                .unwrap()
        };
        let applied = lines(&[windows::MIGRATED_INPUT]);

        assert!(before.observes("app.DbTest"));
        assert!(changed(&before, &after, "app/DbTest").is_empty());
        // Its own code is not what it was watched for.
        assert_eq!(
            seen(&before, &["t users", "m app/Repo#find()V"], &[&applied])
                .into_keys()
                .collect::<Vec<_>>(),
            ["migrations"]
        );
        assert_eq!(
            seen(&before, &["t users"], &[&applied]),
            seen(&after, &["t users"], &[&applied])
        );
        assert_ne!(
            seen(&before, &["t jobs"], &[&applied]),
            seen(&after, &["t jobs"], &[&applied])
        );
        // It names where the migrations are, and no tool was seen reading them for it: how
        // it uses the place is not known.
        assert_ne!(
            seen(&before, &["t users"], &[]),
            seen(&after, &["t users"], &[])
        );
    }

    /// A test nobody watches that names where the migrations are depends on all of them.
    #[test]
    fn a_place_for_a_migration_tool_is_a_directory_like_any_other_for_an_unwatched_test() {
        let p = Project::new();
        p.test(
            class("app/PlainTest")
                .refs(&["java/nio/file/Files"])
                .strings(&["classpath:db/migration"]),
        );
        p.file(
            "src/main/resources/db/migration/V1.sql",
            b"create table users ();",
        );
        // A directory is hashed when it is first asked for.
        let before = p.model().parts("app/PlainTest").unwrap();

        p.file(
            "src/main/resources/db/migration/V2.sql",
            b"create table jobs ();",
        );

        let after = p.model().parts("app/PlainTest").unwrap();
        assert_ne!(before["literal-paths"], after["literal-paths"]);
        assert_eq!(before["reach"], after["reach"]);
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
            &class("app/ScreenTest")
                .refs(&["app/Screen"])
                .with_a_test()
                .bytes(),
        );
        p.file(
            "build/classes/kotlin/desktop/test/app/PlainTest.class",
            &class("app/PlainTest")
                .refs(&["app/Plain"])
                .with_a_test()
                .bytes(),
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

    /// A build file matters through what the build gives the test task: where Gradle wrote
    /// that down from the build files as they are, an edit that leaves it alone re-runs nothing.
    #[test]
    fn a_build_file_counts_through_what_the_build_gives_the_task() {
        let p = Project::new();
        p.main(class("app/A"));
        p.test(class("app/ATest").refs(&["app/A"]));
        p.file("build.gradle.kts", b"plugins {}");
        p.told(
            "test",
            "gradle 9.0\nfar <gradle>/caches/modules-2/a/lib-1.0.jar 10\n",
        );
        let before = p.model_for("test");

        p.file("build.gradle.kts", b"plugins {}\ntasks.register(\"lint\")");
        p.told(
            "test",
            "gradle 9.0\nfar <gradle>/caches/modules-2/a/lib-1.0.jar 10\n",
        );
        let lint_added = p.model_for("test");
        p.file("gradle/libs.versions.toml", b"lib = \"1.1\"");
        p.told(
            "test",
            "gradle 9.0\nfar <gradle>/caches/modules-2/b/lib-1.1.jar 12\n",
        );
        let library_moved = p.model_for("test");

        assert!(changed(&before, &lint_added, "app/ATest").is_empty());
        assert_eq!(changed(&lint_added, &library_moved, "app/ATest"), ["build"]);
    }

    /// A task that lists its tests by name changes that list with every new class. Only the
    /// names that can pick a class, or a test in it, count for that class.
    #[test]
    fn a_name_the_task_picks_counts_for_the_class_it_can_match() {
        let p = Project::new();
        p.test(class("app/ATest")).test(class("app/BTest"));
        let lines = |patterns: &[&str]| {
            let picked: String = patterns.iter().map(|p| format!("filter+ {p}\n")).collect();
            format!("gradle 9.0\n{picked}")
        };
        p.told("smoke", &lines(&["app.ATest"]));
        let before = p.model_for("smoke");

        p.told("smoke", &lines(&["app.ATest", "app.BTest"]));
        let b_added = p.model_for("smoke");
        p.told(
            "smoke",
            &lines(&["app.ATest", "app.BTest", "BTest.slow", "app.ATestKit"]),
        );
        let one_of_b = p.model_for("smoke");
        p.told("smoke", &lines(&["app.ATest", "app.BTest", "app.*"]));
        let wildcard = p.model_for("smoke");
        p.told("smoke", "gradle 9.0\n");
        let all = p.model_for("smoke");

        assert!(changed(&before, &b_added, "app/ATest").is_empty());
        assert_eq!(changed(&before, &b_added, "app/BTest"), ["selection"]);
        assert!(changed(&b_added, &one_of_b, "app/ATest").is_empty());
        assert_eq!(changed(&b_added, &one_of_b, "app/BTest"), ["selection"]);
        assert_eq!(changed(&b_added, &wildcard, "app/ATest"), ["selection"]);
        assert_eq!(changed(&b_added, &all, "app/ATest"), ["selection"]);
    }

    /// What Gradle wrote down stands for the build files it was written from, and for no
    /// others: after an edit, until Gradle has written again, the build files count as before.
    #[test]
    fn what_was_written_down_from_other_build_files_is_not_used() {
        let p = Project::new();
        p.main(class("app/A"));
        p.test(class("app/ATest").refs(&["app/A"]));
        p.file("build.gradle.kts", b"plugins {}");
        p.told("test", "gradle 9.0\n");
        let before = p.model_for("test");

        p.file("gradle/quality.gradle.kts", b"tasks.register(\"lint\")");
        let edited = p.model_for("test");
        let another_task = p.model_for("smokeTest");
        p.told("test", "not what Gradle writes\n");
        let unreadable = p.model_for("test");

        assert_eq!(changed(&before, &edited, "app/ATest"), ["build"]);
        assert_eq!(changed(&before, &another_task, "app/ATest"), ["build"]);
        assert_eq!(
            edited.parts("app/ATest").unwrap()["build"],
            another_task.parts("app/ATest").unwrap()["build"]
        );
        assert_eq!(
            edited.parts("app/ATest").unwrap()["build"],
            unreadable.parts("app/ATest").unwrap()["build"]
        );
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
