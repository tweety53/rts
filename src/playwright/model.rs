//! The units of a Playwright suite and what each depends on.
//!
//! A unit is one test in one project. Its key is made of:
//!
//! - `spec`: the spec file, the TypeScript files it imports from the Playwright checkout (helpers,
//!   fixtures), the config and what it imports, and the package files that pin Playwright;
//! - `baselines`: the spec's screenshot baselines and mockups;
//! - `frontend-unwatched`: the frontend files no instrumented function comes from (declarations,
//!   resources, files the build leaves out of the source map) and the frontend's build files.
//!   They are never watched, so any change to them runs every test;
//! - `fn <name>` (observed), one per function of the app the test ran after the app landed: the
//!   function's key in the current build (`functions`), `missing` when the build has no
//!   function of that name.
//!
//! What tests ran only while the app started is a shared input with a check (`start-up`): when
//! one of those functions changes, one test that shares it runs, not all of them.
//!
//! Paths in a key are named per repository (`pw:`, `fe:`) and relative to its root, so every
//! worktree of the two repositories shares results when the contents match.

use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::path::Path;

use anyhow::{Result, bail};
use serde_json::{Value, json};

use crate::hash::{Digest, Hashes, walk};
use crate::stack::{Analysis, Components};

use super::functions::Functions;
use super::report::Test;

/// What names a frontend file in a key.
const FRONTEND: &str = "fe:";
/// What names a function of the app among a unit's observed inputs.
pub const FUNCTION: &str = "fn:";
const PLAYWRIGHT: &str = "pw:";

/// Files of the Playwright checkout every test depends on besides its spec.
const SETUP: [&str; 3] = ["playwright.config.ts", "package.json", "package-lock.json"];

pub struct Model {
    units: Vec<String>,
    kinds: HashMap<String, &'static str>,
    specs: HashMap<String, String>,
    /// Per spec file: its `spec` and `baselines` components.
    spec_parts: HashMap<String, (String, String)>,
    unwatched: String,
    unwatched_count: usize,
    functions: Functions,
    /// Component names, one per function, kept for the life of the program as components
    /// are named by `&'static str`.
    names: RefCell<HashMap<String, &'static str>>,
}

impl Model {
    /// `listed` comes from `playwright test --list`; `unwatched` are the frontend files no
    /// instrumented function comes from, relative to `frontend`.
    pub fn build(
        root: &Path,
        frontend: &Path,
        listed: Vec<Test>,
        unwatched: &[String],
        functions: Functions,
    ) -> Result<Model> {
        let hashes = Hashes::default();
        let mut setup = BTreeSet::new();
        for file in SETUP {
            if root.join(file).is_file() {
                setup.insert(file.to_string());
            }
        }
        setup.extend(closure(root, &["playwright.config.ts".to_string()])?);

        let mut units = Vec::new();
        let mut kinds = HashMap::new();
        let mut specs = HashMap::new();
        let mut spec_parts = HashMap::new();
        for test in listed {
            if !spec_parts.contains_key(&test.file) {
                let mut inputs = closure(root, std::slice::from_ref(&test.file))?;
                inputs.extend(setup.iter().cloned());
                let spec = digest(root, PLAYWRIGHT, inputs.iter(), &hashes)?;
                let mut baselines = Vec::new();
                for dir in [
                    format!("{}-snapshots", test.file),
                    format!("{}.mockups", test.file),
                ] {
                    for (rel, _) in walk(&root.join(&dir), false)? {
                        baselines.push(format!("{dir}/{rel}"));
                    }
                }
                let baselines = digest(root, PLAYWRIGHT, baselines.iter(), &hashes)?;
                spec_parts.insert(test.file.clone(), (spec, baselines));
            }
            let kind = if test.tags.iter().any(|t| t == "smoke") {
                "smoke"
            } else {
                "test"
            };
            kinds.insert(test.unit.clone(), kind);
            specs.insert(test.unit.clone(), test.file);
            units.push(test.unit);
        }
        units.sort();
        units.dedup();
        Ok(Model {
            units,
            kinds,
            specs,
            spec_parts,
            unwatched: digest(frontend, FRONTEND, unwatched.iter(), &hashes)?,
            unwatched_count: unwatched.len(),
            functions,
            names: RefCell::new(HashMap::new()),
        })
    }
}

/// A hash over these files' names (with the repository's prefix) and contents. A file that is
/// gone counts as such, so it differs from any content.
fn digest<'a>(
    root: &Path,
    prefix: &str,
    files: impl Iterator<Item = &'a String>,
    hashes: &Hashes,
) -> Result<String> {
    let mut digest = Digest::new();
    for file in files {
        let path = root.join(file);
        let content = if path.is_file() {
            hashes.file(&path)?
        } else {
            "missing".to_string()
        };
        digest.field(&format!("{prefix}{file}")).field(&content);
    }
    Ok(digest.finish())
}

impl Analysis for Model {
    fn id(&self) -> &'static str {
        "playwright-2"
    }

    fn units(&self) -> &[String] {
        &self.units
    }

    fn kind(&self, unit: &str) -> &'static str {
        self.kinds.get(unit).copied().unwrap_or("test")
    }

    fn components(&self, unit: &str) -> Result<Components> {
        let Some((spec, baselines)) = self.specs.get(unit).and_then(|s| self.spec_parts.get(s))
        else {
            bail!("no test {unit}");
        };
        Ok(Components::from([
            ("spec", spec.clone()),
            ("baselines", baselines.clone()),
            ("frontend-unwatched", self.unwatched.clone()),
        ]))
    }

    /// Every test is watched: what it runs of the frontend is only known by running it.
    fn observes(&self, _unit: &str) -> bool {
        true
    }

    fn observed(
        &self,
        _unit: &str,
        inputs: &[String],
        _shared: &[&[String]],
    ) -> Result<Components> {
        let mut parts = Components::new();
        let mut names = self.names.borrow_mut();
        for input in inputs {
            let Some(function) = input.strip_prefix(FUNCTION) else {
                bail!("an observed input of another stack: {input}");
            };
            let name: &'static str = names
                .entry(function.to_string())
                .or_insert_with(|| Box::leak(format!("fn {function}").into_boxed_str()));
            let key = self
                .functions
                .hash_of(function)
                .unwrap_or_else(|| "missing".to_string());
            parts.insert(name, key);
        }
        Ok(parts)
    }

    /// What the tests ran only while the app started is checked once for all of them: when one
    /// of those functions changed, or is gone, one test that shares them runs.
    fn shared_check(&self, inputs: &[String]) -> Result<Option<(&'static str, String)>> {
        let mut digest = Digest::new();
        for input in inputs {
            let Some(function) = input.strip_prefix(FUNCTION) else {
                bail!("a shared input of another stack: {input}");
            };
            let key = self.functions.hash_of(function);
            digest
                .field(function)
                .field(key.as_deref().unwrap_or("missing"));
        }
        Ok(Some(("start-up", digest.finish())))
    }

    fn facts(&self, unit: &str) -> Value {
        json!({ "spec": self.specs.get(unit), "frontend_unwatched_files": self.unwatched_count })
    }
}

/// The files of the Playwright checkout these files import, directly or not, themselves
/// included: relative imports only, resolved like TypeScript does (`./x` is `x.ts`, `x.tsx`,
/// `x.js`, `x.mjs` or `x/index.ts`). Imports of packages are pinned by the package files.
pub fn closure(root: &Path, files: &[String]) -> Result<BTreeSet<String>> {
    let mut seen = BTreeSet::new();
    let mut todo: Vec<String> = files.to_vec();
    while let Some(file) = todo.pop() {
        if !seen.insert(file.clone()) {
            continue;
        }
        let Ok(text) = fs::read_to_string(root.join(&file)) else {
            continue;
        };
        let dir = Path::new(&file).parent().unwrap_or(Path::new(""));
        for specifier in imports(&text) {
            if let Some(found) = resolve(root, dir, &specifier) {
                todo.push(found);
            }
        }
    }
    Ok(seen)
}

/// The relative module specifiers a TypeScript file names in `from '…'`, `import '…'`,
/// `import('…')` and `require('…')`.
pub fn imports(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for keyword in ["from", "import", "require"] {
        let mut rest = text;
        while let Some(at) = rest.find(keyword) {
            let before = rest[..at].chars().next_back();
            rest = &rest[at + keyword.len()..];
            if before.is_some_and(|c| c.is_alphanumeric() || c == '_' || c == '.') {
                continue;
            }
            let after = rest.trim_start();
            let after = after.strip_prefix('(').map_or(after, str::trim_start);
            let Some(quote) = after.chars().next().filter(|c| *c == '\'' || *c == '"') else {
                continue;
            };
            let Some(end) = after[1..].find(quote) else {
                continue;
            };
            let specifier = &after[1..1 + end];
            if specifier.starts_with("./") || specifier.starts_with("../") {
                out.push(specifier.to_string());
            }
        }
    }
    out
}

fn resolve(root: &Path, dir: &Path, specifier: &str) -> Option<String> {
    let base = normalize(&dir.join(specifier))?;
    let candidates = [
        base.clone(),
        format!("{base}.ts"),
        format!("{base}.tsx"),
        format!("{base}.js"),
        format!("{base}.mjs"),
        format!("{base}/index.ts"),
    ];
    candidates.into_iter().find(|c| root.join(c).is_file())
}

/// A relative path without `.` and `..`, or `None` when it leaves the root.
pub fn normalize(path: &Path) -> Option<String> {
    let mut parts: Vec<String> = Vec::new();
    for part in path.components() {
        match part {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                parts.pop()?;
            }
            std::path::Component::Normal(name) => parts.push(name.to_string_lossy().into_owned()),
            _ => return None,
        }
    }
    Some(parts.join("/"))
}

#[cfg(test)]
mod tests {
    use super::super::wasm::tests::{body, module_with};
    use super::*;
    use std::path::PathBuf;

    fn test(unit: &str, file: &str, tags: &[&str]) -> Test {
        Test {
            unit: unit.to_string(),
            file: file.to_string(),
            tags: tags.iter().map(|t| t.to_string()).collect(),
            status: None,
            seconds: 0.0,
        }
    }

    /// A Playwright checkout with two specs sharing a fixtures file, and a frontend.
    fn repos() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let (pw, fe) = (dir.path().join("pw"), dir.path().join("fe"));
        let files = [
            (
                pw.join("playwright.config.ts"),
                "import { x } from './env';",
            ),
            (pw.join("env.ts"), "export const x = 1;"),
            (pw.join("package-lock.json"), "{}"),
            (
                pw.join("fixtures.ts"),
                "import { test } from '@playwright/test';",
            ),
            (pw.join("helpers/index.ts"), "export {};"),
            (
                pw.join("tests/a.spec.ts"),
                "import { test } from '../fixtures';\nimport '../helpers';",
            ),
            (
                pw.join("tests/b.spec.ts"),
                "import { test } from \"../fixtures\";",
            ),
            (pw.join("tests/a.spec.ts-snapshots/home-darwin.png"), "png"),
            (fe.join("src/A.kt"), "fun a() {}"),
            (fe.join("src/B.kt"), "fun b() {}"),
            (fe.join("res/strings.xml"), "<x/>"),
        ];
        for (path, text) in files {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        }
        (dir, pw, fe)
    }

    fn model(pw: &Path, fe: &Path) -> Model {
        let functions = [("app.a", body(&[0x01]))];
        model_with(
            pw,
            fe,
            Functions::read(module_with(&functions, &[]), &|_| true, &|_| false).unwrap(),
        )
    }

    fn model_with(pw: &Path, fe: &Path, functions: Functions) -> Model {
        let listed = vec![
            test("[p] › tests/a.spec.ts › one", "tests/a.spec.ts", &["smoke"]),
            test("[p] › tests/a.spec.ts › two", "tests/a.spec.ts", &[]),
            test("[p] › tests/b.spec.ts › three", "tests/b.spec.ts", &[]),
        ];
        Model::build(pw, fe, listed, &["res/strings.xml".to_string()], functions).unwrap()
    }

    #[test]
    fn finds_relative_imports_only() {
        let text = "import { a } from './a';\nimport type { B } from \"../b\";\nimport './c';\n\
                    const d = await import('./d');\nconst e = require( './e' );\n\
                    import { test } from '@playwright/test';\nconst s = 'from ./x';\nreimport('./no');";
        assert_eq!(imports(text), ["./a", "../b", "./c", "./d", "./e"]);
    }

    #[test]
    fn the_spec_closure_follows_helpers_and_stays_inside_the_checkout() {
        let (_dir, pw, _fe) = repos();
        let found = closure(&pw, &["tests/a.spec.ts".to_string()]).unwrap();
        let found: Vec<&str> = found.iter().map(String::as_str).collect();
        assert_eq!(
            found,
            ["fixtures.ts", "helpers/index.ts", "tests/a.spec.ts"]
        );
        assert_eq!(normalize(Path::new("tests/../../x")), None);
    }

    #[test]
    fn keys_follow_the_spec_its_helpers_the_config_and_its_baselines() {
        let (_dir, pw, fe) = repos();
        let before = model(&pw, &fe);
        let parts = |m: &Model, unit: &str| m.components(unit).unwrap();
        let (one, three) = (
            "[p] › tests/a.spec.ts › one",
            "[p] › tests/b.spec.ts › three",
        );
        assert_eq!(before.kind(one), "smoke");
        assert_eq!(before.kind(three), "test");
        assert_ne!(parts(&before, one)["spec"], parts(&before, three)["spec"]);

        fs::write(
            pw.join("tests/a.spec.ts-snapshots/home-darwin.png"),
            "new png",
        )
        .unwrap();
        let after = model(&pw, &fe);
        assert_ne!(
            parts(&before, one)["baselines"],
            parts(&after, one)["baselines"]
        );
        assert_eq!(parts(&before, one)["spec"], parts(&after, one)["spec"]);
        assert_eq!(
            parts(&before, three)["baselines"],
            parts(&after, three)["baselines"]
        );

        // A helper only `a` imports, then a file every test depends on through the config.
        fs::write(pw.join("helpers/index.ts"), "export const y = 2;").unwrap();
        let after = model(&pw, &fe);
        assert_ne!(parts(&before, one)["spec"], parts(&after, one)["spec"]);
        assert_eq!(parts(&before, three)["spec"], parts(&after, three)["spec"]);
        fs::write(pw.join("env.ts"), "export const x = 2;").unwrap();
        let after = model(&pw, &fe);
        assert_ne!(parts(&before, three)["spec"], parts(&after, three)["spec"]);
    }

    #[test]
    fn unwatched_frontend_files_concern_every_test() {
        let (_dir, pw, fe) = repos();
        let before = model(&pw, &fe);
        fs::write(fe.join("res/strings.xml"), "<y/>").unwrap();
        let after = model(&pw, &fe);
        for unit in before.units() {
            assert_ne!(
                before.components(unit).unwrap()["frontend-unwatched"],
                after.components(unit).unwrap()["frontend-unwatched"]
            );
        }
    }

    #[test]
    fn observed_functions_are_named_in_the_reasons_and_keyed_by_their_code() {
        let (_dir, pw, fe) = repos();
        let unit = "[p] › tests/a.spec.ts › one";
        let ran = ["fn:app.a".to_string()];
        let build = |a: &[u8], b: &[u8]| {
            let functions = [("app.a", body(a)), ("app.b", body(b))];
            Functions::read(module_with(&functions, &[]), &|_| true, &|_| false).unwrap()
        };
        let seen = |functions: Functions| {
            let model = model_with(&pw, &fe, functions);
            model.observed(unit, &ran, &[]).unwrap()
        };
        let before = seen(build(&[0x01], &[0x01]));
        assert_eq!(before.keys().copied().collect::<Vec<_>>(), ["fn app.a"]);
        // A function the test did not run changes nothing; one it ran does.
        assert_eq!(seen(build(&[0x01], &[0x01, 0x01])), before);
        assert_ne!(seen(build(&[0x01, 0x01], &[0x01])), before);
        // A function gone from the build is missing, never the same as before.
        let gone = Functions::read(
            module_with(&[("app.b", body(&[0x01]))], &[]),
            &|_| true,
            &|_| false,
        )
        .unwrap();
        assert_eq!(seen(gone)["fn app.a"], "missing");

        let model = model_with(&pw, &fe, build(&[0x01], &[0x01]));
        assert!(
            model
                .observed(unit, &["fe:src/A.kt".to_string()], &[])
                .is_err()
        );
    }
}
