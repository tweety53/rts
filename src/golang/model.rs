//! The dependency model of one Go module.
//!
//! What a package's test binary is built from is exact: the Go toolchain lists every package's
//! files and imports. What its tests read while running cannot be derived, so it is observed:
//! each run reports the files, directories, environment variables and programs the package
//! touched (`testlog`), and the package is up to date while those still have the same values.

use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::Deserialize;
use serde_json::{Value, json};

use super::testlog::{ENV, FILE, INDEX, RUN, STAT, UNWATCHED};
use crate::hash::{Digest, Hashes};
use crate::stack::{Analysis, Components};

/// Part of every key. Bump the number when the rules below change, so results recorded under
/// the old rules stop matching.
const ID: &str = "go-3";

/// One package as `go list -json` describes it. File names are relative to `dir`.
#[derive(Deserialize, Default, Clone)]
#[serde(rename_all = "PascalCase", default)]
pub struct Package {
    pub import_path: String,
    pub dir: PathBuf,
    pub go_files: Vec<String>,
    pub cgo_files: Vec<String>,
    #[serde(rename = "CFiles")]
    pub c_files: Vec<String>,
    #[serde(rename = "CXXFiles")]
    pub cxx_files: Vec<String>,
    #[serde(rename = "MFiles")]
    pub m_files: Vec<String>,
    #[serde(rename = "HFiles")]
    pub h_files: Vec<String>,
    #[serde(rename = "FFiles")]
    pub f_files: Vec<String>,
    #[serde(rename = "SFiles")]
    pub s_files: Vec<String>,
    pub swig_files: Vec<String>,
    #[serde(rename = "SwigCXXFiles")]
    pub swig_cxx_files: Vec<String>,
    pub syso_files: Vec<String>,
    pub embed_files: Vec<String>,
    pub test_go_files: Vec<String>,
    #[serde(rename = "XTestGoFiles")]
    pub x_test_go_files: Vec<String>,
    pub test_embed_files: Vec<String>,
    #[serde(rename = "XTestEmbedFiles")]
    pub x_test_embed_files: Vec<String>,
    pub imports: Vec<String>,
    pub test_imports: Vec<String>,
    #[serde(rename = "XTestImports")]
    pub x_test_imports: Vec<String>,
}

/// The fields of `Package`, for `go list -json=<fields>`.
pub const LIST_FIELDS: &str = "ImportPath,Dir,GoFiles,CgoFiles,CFiles,CXXFiles,MFiles,HFiles,FFiles,SFiles,SwigFiles,\
SwigCXXFiles,SysoFiles,EmbedFiles,TestGoFiles,XTestGoFiles,TestEmbedFiles,XTestEmbedFiles,Imports,TestImports,XTestImports";

/// Parses the concatenated JSON objects `go list -json` prints.
pub fn parse_list(output: &[u8]) -> Result<Vec<Package>> {
    serde_json::Deserializer::from_slice(output)
        .into_iter::<Package>()
        .collect::<Result<_, _>>()
        .context("parsing go list output")
}

impl Package {
    /// Everything compiled into the package itself.
    fn code_files(&self) -> impl Iterator<Item = &String> {
        [
            &self.go_files,
            &self.cgo_files,
            &self.c_files,
            &self.cxx_files,
            &self.m_files,
            &self.h_files,
            &self.f_files,
            &self.s_files,
            &self.swig_files,
            &self.swig_cxx_files,
            &self.syso_files,
            &self.embed_files,
        ]
        .into_iter()
        .flatten()
    }

    /// Everything only its tests compile.
    fn test_files(&self) -> impl Iterator<Item = &String> {
        [
            &self.test_go_files,
            &self.x_test_go_files,
            &self.test_embed_files,
            &self.x_test_embed_files,
        ]
        .into_iter()
        .flatten()
    }

    fn has_tests(&self) -> bool {
        !self.test_go_files.is_empty() || !self.x_test_go_files.is_empty()
    }
}

/// What a package looks like to the tests that depend on it.
struct Facts {
    /// Hash of the files compiled into the package.
    code: String,
    /// Hash of the files only its tests compile.
    tests: String,
    /// In-module packages its non-test code imports.
    imports: Vec<usize>,
    /// In-module packages only its tests import.
    test_imports: Vec<usize>,
    has_tests: bool,
}

pub struct Model {
    names: Vec<String>,
    facts: Vec<Facts>,
    index: HashMap<String, usize>,
    /// Packages with tests, sorted.
    units: Vec<String>,
    /// Module files, toolchain and build settings.
    module: String,
    root: PathBuf,
    hashes: Hashes,
    /// Hash of every file in the repository.
    repository: String,
    /// Hash of which files the repository has, whatever is in them.
    tree: String,
}

impl Model {
    /// `packages` are the module's packages, `repo_files` every file of the repository relative
    /// to `root`, and `settings` whatever else decides how the code is built and run (toolchain
    /// version, target platform, flags).
    pub fn build(
        root: &Path,
        module_dir: &Path,
        packages: Vec<Package>,
        repo_files: Vec<String>,
        settings: &str,
    ) -> Result<Model> {
        let hashes = Hashes::default();
        let names: Vec<String> = packages.iter().map(|p| p.import_path.clone()).collect();
        let index: HashMap<String, usize> = names
            .iter()
            .enumerate()
            .map(|(i, n)| (n.clone(), i))
            .collect();

        let mut facts = Vec::with_capacity(packages.len());
        for (i, p) in packages.iter().enumerate() {
            let in_module = |imports: &mut dyn Iterator<Item = &String>| -> Vec<usize> {
                imports
                    .filter_map(|name| index.get(name).copied())
                    .filter(|&j| j != i)
                    .collect()
            };
            facts.push(Facts {
                code: sources(&hashes, &p.dir, p.code_files())?,
                tests: sources(&hashes, &p.dir, p.test_files())?,
                imports: in_module(&mut p.imports.iter()),
                test_imports: in_module(&mut p.test_imports.iter().chain(&p.x_test_imports)),
                has_tests: p.has_tests(),
            });
        }

        let mut module = Digest::new();
        module.field(settings);
        for file in [
            "go.mod",
            "go.sum",
            "go.work",
            "go.work.sum",
            "vendor/modules.txt",
        ] {
            let path = module_dir.join(file);
            let hash = if path.exists() {
                hashes.file(&path)?
            } else {
                "-".to_string()
            };
            module.field(file).field(&hash);
        }

        let mut repository = Digest::new();
        let mut tree = Digest::new();
        for rel in &repo_files {
            let path = root.join(rel);
            if path.is_file() {
                repository.field(rel).field(&hashes.file(&path)?);
                tree.field(rel);
            }
        }

        let mut units: Vec<String> = names
            .iter()
            .zip(&facts)
            .filter(|(_, f)| f.has_tests)
            .map(|(n, _)| n.clone())
            .collect();
        units.sort();
        Ok(Model {
            names,
            facts,
            index,
            units,
            module: module.finish(),
            root: root.to_path_buf(),
            hashes,
            repository: repository.finish(),
            tree: tree.finish(),
        })
    }

    /// The in-module packages a unit's test binary links, besides the unit itself, sorted.
    fn dependencies(&self, unit: usize) -> Vec<usize> {
        let own = &self.facts[unit];
        let mut seen = BTreeSet::new();
        let mut stack: Vec<usize> = own
            .imports
            .iter()
            .chain(&own.test_imports)
            .copied()
            .collect();
        while let Some(i) = stack.pop() {
            if i != unit && seen.insert(i) {
                stack.extend(&self.facts[i].imports);
            }
        }
        seen.into_iter().collect()
    }

    fn unit_index(&self, unit: &str) -> Result<usize> {
        self.index
            .get(unit)
            .copied()
            .with_context(|| format!("unknown package {unit}"))
    }

    /// The current value of something a test opened: a file's content, a directory's entries.
    fn opened(&self, path: &Path) -> Result<String> {
        if path.is_file() {
            return self.hashes.file(path);
        }
        let Ok(entries) = fs::read_dir(path) else {
            return Ok("-".to_string());
        };
        let mut names: Vec<String> = entries
            .filter_map(|e| Some(e.ok()?.file_name().to_string_lossy().into_owned()))
            .collect();
        names.sort();
        let mut listing = Digest::new();
        for name in names {
            listing.field(&name);
        }
        Ok(listing.finish())
    }
}

/// What a test learns from asking about a path without opening it: whether it is there, what
/// it is, and a file's size.
fn looked_at(path: &Path) -> String {
    match fs::metadata(path) {
        Ok(found) if found.is_dir() => "dir".to_string(),
        Ok(found) => format!("file {}", found.len()),
        // A link to nowhere exists; a missing path does not.
        Err(_) if fs::symlink_metadata(path).is_ok() => "link".to_string(),
        Err(_) => "-".to_string(),
    }
}

impl Analysis for Model {
    fn id(&self) -> &'static str {
        ID
    }

    fn units(&self) -> &[String] {
        &self.units
    }

    fn kind(&self, _unit: &str) -> &'static str {
        "package"
    }

    /// What the test binary is built from.
    fn components(&self, unit: &str) -> Result<Components> {
        let i = self.unit_index(unit)?;
        let own = &self.facts[i];
        let mut deps = Digest::new();
        for j in self.dependencies(i) {
            deps.field(&self.names[j]).field(&self.facts[j].code);
        }
        Ok(Components::from([
            ("module", self.module.clone()),
            ("package", own.code.clone()),
            ("tests", own.tests.clone()),
            ("deps", deps.finish()),
        ]))
    }

    fn observes(&self, _unit: &str) -> bool {
        true
    }

    /// What the tests touched while running, as it is now.
    fn observed(
        &self,
        _unit: &str,
        inputs: &[String],
        _shared: &[&[String]],
    ) -> Result<Components> {
        let mut files = Digest::new();
        let mut environment = Digest::new();
        let mut programs = Digest::new();
        let mut started_a_program = false;
        let read_the_index = inputs.iter().any(|i| i == INDEX);
        let unwatched = inputs.iter().any(|i| i == UNWATCHED);
        for input in inputs {
            let Some((kind, name)) = input.split_once(' ') else {
                continue;
            };
            let path = self.root.join(name);
            match kind {
                ENV => {
                    let value = std::env::var_os(name);
                    let value = value.as_ref().map(|v| v.to_string_lossy());
                    environment
                        .field(name)
                        .field(value.as_deref().unwrap_or("-"));
                }
                FILE => {
                    files.field(input).field(&self.opened(&path)?);
                }
                STAT => {
                    files.field(input).field(&looked_at(&path));
                }
                RUN => {
                    started_a_program = true;
                    programs.field(name).field(&self.opened(&path)?);
                }
                _ => {}
            }
        }
        let mut parts = Components::from([
            ("inputs", files.finish()),
            ("environment", environment.finish()),
        ]);
        if started_a_program {
            parts.insert("programs", programs.finish());
        }
        if read_the_index || (started_a_program && unwatched) {
            // Git's index stands for every tracked file, and a program nobody could watch may
            // have read anything.
            parts.insert("repository", self.repository.clone());
        } else if started_a_program {
            // What a watched program read is among the inputs. A file it only asked about, or
            // looked for and did not find, is not, so the set of files counts as a whole.
            parts.insert("tree", self.tree.clone());
        }
        Ok(parts)
    }

    fn facts(&self, unit: &str) -> Value {
        match self.unit_index(unit) {
            Ok(i) => json!({ "module_packages_linked": self.dependencies(i).len() }),
            Err(_) => Value::Null,
        }
    }
}

/// Hashes a package's files by name and content.
fn sources<'a>(
    hashes: &Hashes,
    dir: &Path,
    files: impl Iterator<Item = &'a String>,
) -> Result<String> {
    let mut names: Vec<&String> = files.collect();
    names.sort();
    let mut digest = Digest::new();
    for name in names {
        digest.field(name).field(&hashes.path(&dir.join(name))?);
    }
    Ok(digest.finish())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::hash;

    const MODULE: &str = "example.com/m";

    /// A module on disk, described by hand the way `go list` would.
    struct Module {
        dir: tempfile::TempDir,
        packages: BTreeMap<String, Package>,
    }

    impl Module {
        fn new() -> Module {
            let m = Module {
                dir: tempfile::tempdir().unwrap(),
                packages: BTreeMap::new(),
            };
            m.write("go.mod", "module example.com/m\n");
            m
        }

        fn root(&self) -> PathBuf {
            self.dir.path().canonicalize().unwrap()
        }

        fn write(&self, rel: &str, content: &str) {
            let path = self.dir.path().join(rel);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, content).unwrap();
        }

        /// Adds a package with one source file and, when `test_imports` is given, one test file.
        fn package(&mut self, name: &str, imports: &[&str], test_imports: Option<&[&str]>) {
            let path = |import: &&str| format!("{MODULE}/{import}");
            self.write(&format!("{name}/code.go"), "package p\n");
            let mut package = Package {
                import_path: format!("{MODULE}/{name}"),
                dir: self.root().join(name),
                go_files: vec!["code.go".to_string()],
                imports: imports.iter().map(path).collect(),
                ..Package::default()
            };
            if let Some(test_imports) = test_imports {
                self.write(&format!("{name}/code_test.go"), "package p\n");
                package.test_go_files = vec!["code_test.go".to_string()];
                package.test_imports = test_imports.iter().map(path).collect();
            }
            self.packages.insert(name.to_string(), package);
        }

        fn model(&self) -> Model {
            let root = self.root();
            let files: Vec<String> = hash::walk(&root, true)
                .unwrap()
                .into_iter()
                .map(|(rel, _)| rel)
                .collect();
            Model::build(
                &root,
                &root,
                self.packages.values().cloned().collect(),
                files,
                "go1.26 darwin/arm64",
            )
            .unwrap()
        }

        /// The observed parts of package `d` for these inputs, as they are now.
        fn observed(&self, inputs: &[&str]) -> Components {
            let inputs: Vec<String> = inputs.iter().map(|i| i.to_string()).collect();
            self.model().observed(&unit("d"), &inputs, &[]).unwrap()
        }
    }

    fn unit(name: &str) -> String {
        format!("{MODULE}/{name}")
    }

    fn differing(a: &Components, b: &Components) -> Vec<&'static str> {
        b.iter()
            .filter(|(part, value)| a.get(*part) != Some(*value))
            .map(|(part, _)| *part)
            .collect()
    }

    fn parts(m: &Module, name: &str) -> Components {
        m.model().components(&unit(name)).unwrap()
    }

    /// The derived parts of a package that differ from an earlier snapshot.
    fn changed(before: &Components, m: &Module, name: &str) -> Vec<&'static str> {
        differing(before, &parts(m, name))
    }

    /// `a` imports `b`, which imports `c`; `d` stands alone; `helper` is imported by a's tests.
    fn module() -> Module {
        let mut m = Module::new();
        m.package("a", &["b"], Some(&["helper"]));
        m.package("b", &["c"], Some(&[]));
        m.package("c", &[], None);
        m.package("d", &[], Some(&[]));
        m.package("helper", &[], None);
        m
    }

    #[test]
    fn units_are_the_packages_with_tests() {
        assert_eq!(module().model().units(), [unit("a"), unit("b"), unit("d")]);
    }

    #[test]
    fn a_change_reaches_the_packages_that_import_it_however_indirectly() {
        let m = module();
        let (a, b, d) = (parts(&m, "a"), parts(&m, "b"), parts(&m, "d"));
        m.write("c/code.go", "package p // edited\n");

        assert_eq!(changed(&a, &m, "a"), ["deps"]);
        assert_eq!(changed(&b, &m, "b"), ["deps"]);
        assert!(changed(&d, &m, "d").is_empty());
    }

    #[test]
    fn a_package_imported_only_by_tests_counts_for_that_package_alone() {
        let m = module();
        let (a, b) = (parts(&m, "a"), parts(&m, "b"));
        m.write("helper/code.go", "package p // edited\n");

        assert_eq!(changed(&a, &m, "a"), ["deps"]);
        assert!(changed(&b, &m, "b").is_empty());
    }

    #[test]
    fn own_code_and_tests_are_told_apart_and_other_files_are_not_derived() {
        let m = module();
        m.write("b/testdata/golden.txt", "1");
        let before = parts(&m, "b");

        m.write("b/testdata/golden.txt", "2");
        assert!(changed(&before, &m, "b").is_empty());
        m.write("b/code.go", "package p // edited\n");
        assert_eq!(changed(&before, &m, "b"), ["package"]);
        m.write("b/code_test.go", "package p // edited\n");
        assert_eq!(changed(&before, &m, "b"), ["package", "tests"]);
    }

    #[test]
    fn module_files_and_build_settings_reach_every_unit() {
        let m = module();
        let before = parts(&m, "d");
        m.write("go.mod", "module example.com/m\n\ngo 1.26\n");
        assert_eq!(changed(&before, &m, "d"), ["module"]);

        let root = m.root();
        let packages = m.packages.values().cloned().collect();
        let other = Model::build(&root, &root, packages, Vec::new(), "go1.27").unwrap();
        assert_eq!(
            differing(&parts(&m, "d"), &other.components(&unit("d")).unwrap()),
            ["module"]
        );
    }

    #[test]
    fn an_opened_file_counts_by_content_and_a_directory_by_its_entries() {
        let m = module();
        m.write("docs/guide.md", "1");
        m.write("docs/other.md", "1");
        let inputs = ["file docs/guide.md", "file docs", "file docs/missing.md"];
        let before = m.observed(&inputs);

        m.write("docs/other.md", "2");
        assert!(differing(&before, &m.observed(&inputs)).is_empty());
        m.write("docs/guide.md", "2");
        assert_eq!(differing(&before, &m.observed(&inputs)), ["inputs"]);
        m.write("docs/guide.md", "1");
        assert!(differing(&before, &m.observed(&inputs)).is_empty());
        m.write("docs/new.md", "1");
        assert_eq!(differing(&before, &m.observed(&inputs)), ["inputs"]);
        fs::remove_file(m.root().join("docs/new.md")).unwrap();
        assert!(differing(&before, &m.observed(&inputs)).is_empty());
        m.write("docs/missing.md", "now here");
        assert_eq!(differing(&before, &m.observed(&inputs)), ["inputs"]);
    }

    #[test]
    fn a_path_only_looked_at_counts_by_presence_kind_and_size() {
        let m = module();
        m.write("docs/guide.md", "1");
        let inputs = ["stat docs/guide.md", "stat docs", "stat docs/missing.md"];
        let before = m.observed(&inputs);

        m.write("docs/guide.md", "2");
        assert!(differing(&before, &m.observed(&inputs)).is_empty());
        m.write("docs/guide.md", "22");
        assert_eq!(differing(&before, &m.observed(&inputs)), ["inputs"]);
        m.write("docs/guide.md", "1");
        m.write("docs/missing.md", "");
        assert_eq!(differing(&before, &m.observed(&inputs)), ["inputs"]);
    }

    #[test]
    fn a_watched_program_ties_the_package_to_which_files_exist_not_to_what_is_in_them() {
        let m = module();
        m.write("tools/run.sh", "#!/bin/sh\n");
        m.write("docs/guide.md", "1");
        let quiet_inputs = ["file docs/guide.md"];
        let started_inputs = ["file docs/guide.md", "run tools/run.sh"];
        let quiet = m.observed(&quiet_inputs);
        let started = m.observed(&started_inputs);
        assert!(!quiet.contains_key("tree") && !started.contains_key("repository"));

        m.write("b/code.go", "package p // edited\n");
        assert!(differing(&started, &m.observed(&started_inputs)).is_empty());

        m.write("docs/new.md", "1");
        assert!(differing(&quiet, &m.observed(&quiet_inputs)).is_empty());
        assert_eq!(differing(&started, &m.observed(&started_inputs)), ["tree"]);

        m.write("tools/run.sh", "#!/bin/sh\necho\n");
        assert_eq!(
            differing(&started, &m.observed(&started_inputs)),
            ["programs", "tree"]
        );
    }

    #[test]
    fn an_unwatched_program_or_a_read_of_gits_index_ties_the_package_to_every_file() {
        let m = module();
        m.write("tools/run.sh", "#!/bin/sh\n");
        let unwatched_inputs = ["run tools/run.sh", "unwatched"];
        let index_inputs = ["index"];
        let quiet_inputs = ["unwatched"];
        let unwatched = m.observed(&unwatched_inputs);
        let index = m.observed(&index_inputs);
        let quiet = m.observed(&quiet_inputs);

        m.write("b/code.go", "package p // edited\n");

        assert_eq!(
            differing(&unwatched, &m.observed(&unwatched_inputs)),
            ["repository"]
        );
        assert_eq!(
            differing(&index, &m.observed(&index_inputs)),
            ["repository"]
        );
        // Nothing was started, so the binary's own log is the whole story.
        assert!(differing(&quiet, &m.observed(&quiet_inputs)).is_empty());
    }

    #[test]
    fn an_environment_variable_counts_by_its_value() {
        let m = module();
        // PATH is set wherever tests run; the other name is not.
        let set = m.observed(&["env PATH"]);
        let unset = m.observed(&["env ATH_SURELY_UNSET_VARIABLE"]);

        assert_eq!(differing(&set, &unset), ["environment"]);
        assert!(differing(&set, &m.observed(&["env PATH"])).is_empty());
    }

    #[test]
    fn go_list_output_is_a_stream_of_objects() {
        let output = br#"{"ImportPath":"example.com/m/a","Dir":"/m/a","GoFiles":["a.go"],"XTestGoFiles":["a_test.go"],"CXXFiles":["a.cc"],"Imports":["os/exec"]}
{"ImportPath":"example.com/m/b","Dir":"/m/b"}"#;
        let packages = parse_list(output).unwrap();

        assert_eq!(packages.len(), 2);
        assert_eq!(packages[0].import_path, "example.com/m/a");
        assert_eq!(packages[0].x_test_go_files, ["a_test.go"]);
        assert_eq!(packages[0].cxx_files, ["a.cc"]);
        assert!(packages[0].has_tests());
        assert!(!packages[1].has_tests());
    }
}
