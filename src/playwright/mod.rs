//! The Playwright stack: end-to-end tests of a Kotlin/Wasm web app.
//!
//! A unit is one test in one project. What a test depends on in the Playwright checkout is read
//! from its imports (see `model`). What it runs of the app is observed: the run serves the
//! page an instrumented copy of the app's wasm build (see `wasm`), and the project's fixture
//! writes down which of its functions each test ran. The source map names their files.

mod declarations;
mod functions;
mod model;
mod report;
mod sourcemap;
mod wasm;

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::SystemTime;

use anyhow::{Context, Result, bail};
use clap::Args;

use crate::scratch::Scratch;
use crate::stack::{Analysis, Execution, Stack, UnitResult};
use declarations::Declarations;
use functions::Functions;
use model::{FUNCTION, Model};
use sourcemap::SourceMap;
use wasm::Instrumented;

/// The environment variable that turns the fixture on and says where its files are.
const HITS_DIR: &str = "RTS_HITS_DIR";
/// Where Kotlin puts a wasmJs development build, below a module of the frontend.
const KOTLIN_DEV_BUILD: &str = "build/compileSync/wasmJs/main/developmentExecutable/kotlin";
/// Build files of the frontend that decide what the app is made of, besides the build files of
/// the modules its source sets are in and the root's `*.gradle.kts`.
const FRONTEND_BUILD_FILES: [&str; 2] = ["gradle/libs.versions.toml", "gradle.properties"];

#[derive(Args)]
pub struct Target {
    /// The Playwright checkout (where playwright.config.ts is).
    #[arg(long, default_value = ".", global = true)]
    root: PathBuf,
    /// The spec files to keep, one per line relative to the root (`#` starts a comment).
    /// Required.
    #[arg(long, global = true)]
    test_list_from: Option<PathBuf>,
    /// The checkout the running app is built from. Default: the worktree of the root's name in
    /// `<frontend-repo>-worktrees` beside the root's repository, else `<frontend-repo>` there.
    #[arg(long, global = true)]
    frontend_root: Option<PathBuf>,
    /// Name of the frontend repository, to find its checkout when `--frontend-root` is not given.
    #[arg(long, default_value = "gymie-frontend", global = true)]
    frontend_repo: String,
    /// The app's development wasm, relative to the frontend root; its source map lies beside it.
    /// Default: the one Kotlin builds under `<module>/build/compileSync/wasmJs/.../kotlin/`.
    #[arg(long, global = true)]
    wasm: Option<PathBuf>,
    /// A Playwright project to run; repeat for more. Default: every project of the specs.
    #[arg(long = "project", global = true)]
    projects: Vec<String>,
}

pub struct Playwright {
    root: PathBuf,
    frontend: PathBuf,
    specs: Vec<String>,
    wasm: Option<PathBuf>,
    projects: Vec<String>,
}

impl Playwright {
    pub fn new(target: Target) -> Result<Playwright> {
        let root = fs::canonicalize(&target.root)
            .with_context(|| format!("root {}", target.root.display()))?;
        let frontend = match target.frontend_root {
            Some(dir) => dir,
            None => sibling(&root, &target.frontend_repo, &|p| p.is_dir()),
        };
        let frontend = fs::canonicalize(&frontend)
            .with_context(|| format!("frontend root {}", frontend.display()))?;
        let list_file = target
            .test_list_from
            .context("--test-list-from is required: the spec files to keep")?;
        let list = fs::read_to_string(&list_file)
            .with_context(|| format!("reading {}", list_file.display()))?;
        let specs = list
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty() && !l.starts_with('#'))
            .map(String::from)
            .collect();
        Ok(Playwright {
            root,
            frontend,
            specs,
            wasm: target.wasm,
            projects: target.projects,
        })
    }

    /// `npx playwright test` in the root with these arguments, plus the projects.
    fn playwright(&self, args: &[&str]) -> Command {
        let mut command = Command::new("npx");
        command
            .current_dir(&self.root)
            .args(["playwright", "test"])
            .args(args);
        for project in &self.projects {
            command.arg(format!("--project={project}"));
        }
        command
    }

    /// The app's wasm build and its source map.
    fn build_files(&self) -> Result<(PathBuf, PathBuf)> {
        let wasm = match &self.wasm {
            Some(wasm) => self.frontend.join(wasm),
            None => dev_build(&self.frontend)?,
        };
        let mut map = wasm.clone().into_os_string();
        map.push(".map");
        let map = PathBuf::from(map);
        if !wasm.is_file() || !map.is_file() {
            bail!("no wasm build with a source map at {}", wasm.display());
        }
        Ok((wasm, map))
    }

    /// Instruments the app's build: what comes from the frontend's own files gets a slot.
    fn instrument(&self) -> Result<App> {
        let (wasm, map_file) = self.build_files()?;
        let original = fs::read(&wasm).with_context(|| format!("reading {}", wasm.display()))?;
        let map = fs::read_to_string(&map_file)
            .with_context(|| format!("reading {}", map_file.display()))?;
        let mut map = SourceMap::parse(&map)?;
        let map_dir = map_file
            .parent()
            .and_then(|d| d.strip_prefix(&self.frontend).ok())
            .unwrap_or(Path::new(""))
            .to_path_buf();
        for source in &mut map.sources {
            *source = rebase(&map_dir, source, &|f| self.frontend.join(f).is_file());
        }
        let own = |source: &str| own_source(source) && self.frontend.join(source).is_file();
        // The Kotlin files of the source sets the map names, for what it does not place.
        let mapped: Vec<String> = map.sources.iter().filter(|s| own(s)).cloned().collect();
        let dirs = source_sets(&mapped);
        let mut declarations = Declarations::default();
        for file in self.frontend_files()? {
            if file.ends_with(".kt") && dirs.iter().any(|d| file.starts_with(d.as_str())) {
                let text = fs::read_to_string(self.frontend.join(&file))
                    .with_context(|| format!("reading {file}"))?;
                declarations.add(&file, &text);
            }
        }
        let named = |function: &str| declarations.files_of(function);
        let instrumented = wasm::instrument(&original, &map, &own, &named)
            .with_context(|| format!("instrumenting {}", wasm.display()))?;
        let slotted: HashSet<u32> = instrumented.slot_functions.iter().copied().collect();
        let functions = Functions::read(original, &|i| slotted.contains(&i), &|name| {
            declarations.in_project(name)
        })?;
        Ok(App {
            instrumented,
            functions,
        })
    }

    /// The frontend's files as git sees them (tracked, or new and not ignored), or every file
    /// outside build and tool directories when the frontend is not a git checkout (an export).
    fn frontend_files(&self) -> Result<Vec<String>> {
        let out = Command::new("git")
            .current_dir(&self.frontend)
            .args([
                "ls-files",
                "-z",
                "--cached",
                "--others",
                "--exclude-standard",
            ])
            .stderr(Stdio::null())
            .output()
            .context("starting git")?;
        if !out.status.success() {
            return Ok(crate::hash::walk(&self.frontend, true)?
                .into_iter()
                .map(|(rel, _)| rel)
                .collect());
        }
        Ok(String::from_utf8_lossy(&out.stdout)
            .split('\0')
            .filter(|f| !f.is_empty() && self.frontend.join(f).is_file())
            .map(String::from)
            .collect())
    }

    /// Checks before anything runs: every spec exists and uses the rts fixture, and the app's
    /// build is there and not older than the frontend's sources.
    fn lint(&self) -> Result<()> {
        if self.specs.is_empty() {
            bail!("the test list names no spec");
        }
        let missing: Vec<&String> = self
            .specs
            .iter()
            .filter(|s| !self.root.join(s).is_file())
            .collect();
        if !missing.is_empty() {
            bail!("specs not found under {}: {missing:?}", self.root.display());
        }
        for spec in &self.specs {
            let uses_fixture = model::closure(&self.root, std::slice::from_ref(spec))?
                .iter()
                .any(|f| fs::read_to_string(self.root.join(f)).is_ok_and(|t| t.contains(HITS_DIR)));
            if !uses_fixture {
                bail!(
                    "{spec} imports no fixture that reads {HITS_DIR}: its tests could not be watched"
                );
            }
        }
        let (wasm, _) = self.build_files()?;
        let built = fs::metadata(&wasm)?.modified()?;
        let app = self.instrument()?;
        let dirs = source_sets(&app.instrumented.files);
        for file in self.frontend_files()? {
            if !dirs.iter().any(|d| file.starts_with(d.as_str())) {
                continue;
            }
            if fs::metadata(self.frontend.join(&file))?.modified()? > built {
                bail!(
                    "{file} is newer than the app's build {}: rebuild the app (restart the dev stack) first",
                    wasm.display()
                );
            }
        }
        Ok(())
    }
}

/// A checkout of `repo` that belongs with `root`, as the Playwright checkout's own `env.ts`
/// finds the backend: in a worktree directory `<x>-worktrees/<name>`, the worktree `<name>` of
/// `repo` (`<repo>-worktrees/<name>` beside it) when there is one, else the main checkout
/// `<repo>` beside; a main checkout's sibling is `<repo>` beside it.
fn sibling(root: &Path, repo: &str, exists: &dyn Fn(&Path) -> bool) -> PathBuf {
    let (Some(parent), Some(name)) = (root.parent(), root.file_name()) else {
        return root.join("..").join(repo);
    };
    let in_worktrees = parent
        .file_name()
        .is_some_and(|p| p.to_string_lossy().ends_with("-worktrees"));
    match (in_worktrees, parent.parent()) {
        (true, Some(base)) => {
            let worktree = base.join(format!("{repo}-worktrees")).join(name);
            if exists(&worktree) {
                worktree
            } else {
                base.join(repo)
            }
        }
        _ => parent.join(repo),
    }
}

/// The development wasm Kotlin built in some module of the frontend: the one with a source map.
fn dev_build(frontend: &Path) -> Result<PathBuf> {
    let mut found = Vec::new();
    for module in
        fs::read_dir(frontend).with_context(|| format!("listing {}", frontend.display()))?
    {
        let dir = module?.path().join(KOTLIN_DEV_BUILD);
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries {
            let path = entry?.path();
            let name = path.to_string_lossy();
            if name.ends_with(".wasm") && Path::new(&format!("{name}.map")).is_file() {
                found.push(path);
            }
        }
    }
    match found.len() {
        1 => Ok(found.remove(0)),
        0 => bail!(
            "no Kotlin wasm development build under {} (*/{KOTLIN_DEV_BUILD}): start the dev stack, or pass --wasm",
            frontend.display()
        ),
        _ => bail!("several wasm development builds, pass --wasm: {found:?}"),
    }
}

/// A source-map source as a path from the frontend root. Sources are relative to the map's own
/// directory (`map_dir`, from the root) by the format, and from the root as some Kotlin versions
/// write them; whichever names a file is taken, else the source as it is.
fn rebase(map_dir: &Path, source: &str, exists: &dyn Fn(&str) -> bool) -> String {
    match model::normalize(&map_dir.join(source)) {
        Some(from_map) if exists(&from_map) => from_map,
        _ => source.to_string(),
    }
}

/// Whether a source-map source can be a file of the frontend: relative, and not generated
/// into a build directory.
fn own_source(source: &str) -> bool {
    !source.starts_with('/')
        && !source
            .split('/')
            .any(|part| part == ".." || part == "build")
}

/// The source-set directories (`shared/src/commonMain/`) of these files.
fn source_sets(files: &[String]) -> BTreeSet<String> {
    files
        .iter()
        .filter_map(|f| {
            let (module, rest) = f.split_once("/src/")?;
            let (set, _) = rest.split_once('/')?;
            Some(format!("{module}/src/{set}/"))
        })
        .collect()
}

/// The frontend files no slot stands for: what is in the build's source sets and never runs as
/// a function of its own (declarations, resources), and the build files of the app: the root's,
/// and those of the modules the source sets are in.
fn unwatched(files: &[String], attributed: &HashSet<&str>, dirs: &BTreeSet<String>) -> Vec<String> {
    let modules: BTreeSet<&str> = dirs
        .iter()
        .filter_map(|d| d.split_once("/src/"))
        .map(|(m, _)| m)
        .collect();
    files
        .iter()
        .filter(|f| {
            let in_sources = dirs.iter().any(|d| f.starts_with(d.as_str()));
            let (module, name) = f.rsplit_once('/').unwrap_or(("", f.as_str()));
            let build = FRONTEND_BUILD_FILES.contains(&f.as_str())
                || (name.ends_with(".gradle.kts")
                    && (module.is_empty() || modules.contains(module)))
                || modules
                    .iter()
                    .any(|m| f.starts_with(&format!("{m}/webpack.config.d/")));
            (in_sources && !attributed.contains(f.as_str())) || build
        })
        .cloned()
        .collect()
}

/// The app's build, instrumented, and the keys of its functions.
struct App {
    instrumented: Instrumented,
    functions: Functions,
}

impl App {
    /// What a test that ran these slots used: the stable names of their functions. `None` when
    /// one has no stable name: then nothing can tell when the test has to run again.
    fn inputs(&self, slots: &[u32]) -> Result<Option<Vec<String>>> {
        let mut inputs = Vec::new();
        for index in self.instrumented.functions_of(slots)? {
            let Some(key) = self.functions.key_of(index) else {
                return Ok(None);
            };
            inputs.push(format!("{FUNCTION}{key}"));
        }
        inputs.sort();
        inputs.dedup();
        Ok(Some(inputs))
    }
}

/// A unit's result from the report and the slots its pages ran.
fn result(
    test: &report::Test,
    ran: Option<&BTreeSet<u32>>,
    app: Option<&App>,
) -> Result<Option<UnitResult>> {
    let passed = match test.status.as_deref() {
        Some("expected") => true,
        Some("unexpected" | "flaky") => false,
        _ => return Ok(None),
    };
    let inputs = match (ran, app) {
        // A test that ran nothing of the app (an API test) is not remembered: there is
        // nothing to tell when it has to run again.
        (Some(slots), Some(app)) if !slots.is_empty() => {
            let slots: Vec<u32> = slots.iter().copied().collect();
            app.inputs(&slots)?
        }
        _ => None,
    };
    Ok(Some(UnitResult {
        passed,
        seconds: test.seconds,
        inputs,
        shared: Vec::new(),
    }))
}

impl Stack for Playwright {
    fn name(&self) -> &'static str {
        "playwright"
    }

    fn default_scope(&self) -> String {
        let mut scope = "playwright test".to_string();
        for project in &self.projects {
            scope.push_str(&format!(" --project={project}"));
        }
        scope
    }

    /// The app is built and served by the dev stack; this only checks that it can be watched.
    fn prepare(&self) -> Result<i32> {
        self.lint()?;
        Ok(0)
    }

    fn analyze(&self) -> Result<Box<dyn Analysis>> {
        let mut args = vec!["--list", "--reporter=json"];
        args.extend(self.specs.iter().map(String::as_str));
        let out = self
            .playwright(&args)
            .stderr(Stdio::inherit())
            .output()
            .context("starting npx playwright")?;
        let (listed, errors) = report::tests(&String::from_utf8_lossy(&out.stdout))?;
        if errors || !out.status.success() {
            bail!("playwright test --list failed in {}", self.root.display());
        }
        let app = self.instrument()?;
        let files = &app.instrumented.files;
        let attributed: HashSet<&str> = files.iter().map(String::as_str).collect();
        let unwatched = unwatched(&self.frontend_files()?, &attributed, &source_sets(files));
        Ok(Box::new(Model::build(
            &self.root,
            &self.frontend,
            listed,
            &unwatched,
            app.functions,
        )?))
    }

    fn execute(&self, units: &[String], watch: &HashSet<String>) -> Result<Execution> {
        let scratch = Scratch::new()?;
        let list = scratch.write("tests.txt", &format!("{}\n", units.join("\n")))?;
        let report_file = scratch.path().join("report.json");
        let hits_dir = scratch.path().join("hits");
        let mut command = self.playwright(&[
            "--test-list",
            &list.to_string_lossy(),
            "--reporter=list,json",
        ]);
        command.env("PLAYWRIGHT_JSON_OUTPUT_FILE", &report_file);
        let app = if watch.is_empty() {
            None
        } else {
            let app = self.instrument()?;
            fs::write(scratch.path().join("original.wasm"), app.functions.wasm())?;
            fs::write(scratch.path().join("app.wasm"), &app.instrumented.wasm)?;
            eprintln!(
                "rts: watching {} of the app's {} functions, from {} files",
                app.instrumented.slots.len(),
                app.instrumented.functions,
                app.instrumented.files.len()
            );
            command.env(HITS_DIR, scratch.path());
            Some(app)
        };
        let exit = command
            .status()
            .context("starting npx playwright")?
            .code()
            .unwrap_or(1);
        let Ok(text) = fs::read_to_string(&report_file) else {
            return Ok(Execution {
                exit: if exit == 0 { 1 } else { exit },
                complete: false,
                results: HashMap::new(),
                shared: HashMap::new(),
            });
        };
        let (tests, errors) = report::tests(&text)?;
        let hits = report::hits(&hits_dir)?;
        let mut results = HashMap::new();
        let mut unobserved = 0;
        for test in &tests {
            let ran = hits.get(&test.unit).filter(|_| watch.contains(&test.unit));
            if let Some(outcome) = result(test, ran, app.as_ref())? {
                unobserved += usize::from(outcome.passed && outcome.inputs.is_none());
                results.insert(test.unit.clone(), outcome);
            }
        }
        if unobserved > 0 {
            eprintln!(
                "rts: {unobserved} green test(s) ran nothing of the instrumented app (API-only, or the served app is another build); they are not remembered"
            );
        }
        Ok(Execution {
            exit,
            complete: !errors && (exit == 0 || exit == 1),
            results,
            shared: HashMap::new(),
        })
    }

    /// A test's result is only worth remembering with what it ran of the app, and only `run`
    /// watches that.
    fn read_results(
        &self,
        _path: &Path,
        _since: Option<SystemTime>,
    ) -> Result<HashMap<String, UnitResult>> {
        bail!("the playwright stack records through `run` only: it has to watch the tests run")
    }

    /// The test as Playwright's `--test-list` takes it.
    fn filter_lines(&self, unit: &str) -> Vec<String> {
        vec![unit.to_string()]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_frontend_is_found_like_env_ts_finds_the_backend() {
        let base = Path::new("/p");
        let worktree = base.join("pw-worktrees/feature");
        let has = |p: &Path| p == Path::new("/p/fe-worktrees/feature");
        assert_eq!(
            sibling(&worktree, "fe", &has),
            Path::new("/p/fe-worktrees/feature")
        );
        assert_eq!(sibling(&worktree, "fe", &|_| false), Path::new("/p/fe"));
        assert_eq!(sibling(&base.join("pw"), "fe", &has), Path::new("/p/fe"));
    }

    #[test]
    fn sources_are_read_from_the_map_directory_or_the_root() {
        let dir = Path::new("webApp/build/compileSync/wasmJs/main/developmentExecutable/kotlin");
        let exists =
            |f: &str| f == "webApp/src/wasmJsMain/kotlin/Main.kt" || f == "shared/src/A.kt";
        assert_eq!(
            rebase(
                dir,
                "../../../../../../src/wasmJsMain/kotlin/Main.kt",
                &exists
            ),
            "webApp/src/wasmJsMain/kotlin/Main.kt"
        );
        assert_eq!(rebase(dir, "shared/src/A.kt", &exists), "shared/src/A.kt");
        assert_eq!(
            rebase(dir, "../../../../../../../shared/build/gen/R.kt", &exists),
            "../../../../../../../shared/build/gen/R.kt"
        );
        assert_eq!(
            rebase(dir, "NATIVE_IMPLEMENTATIONS.kt", &exists),
            "NATIVE_IMPLEMENTATIONS.kt"
        );
    }

    #[test]
    fn own_sources_are_relative_and_not_generated() {
        assert!(own_source("shared/src/commonMain/kotlin/A.kt"));
        assert!(!own_source("shared/build/generated/Res.kt"));
        assert!(!own_source("/home/me/.gradle/kotlin/Stdlib.kt"));
        assert!(!own_source("../outside/B.kt"));
    }

    #[test]
    fn unwatched_files_are_unattributed_sources_and_build_files() {
        let files: Vec<String> = [
            "shared/src/commonMain/kotlin/A.kt",
            "shared/src/commonMain/kotlin/Consts.kt",
            "shared/src/commonMain/composeResources/values/strings.xml",
            "shared/src/commonTest/kotlin/ATest.kt",
            "shared/build.gradle.kts",
            "settings.gradle.kts",
            "androidApp/build.gradle.kts",
            "gradle/git-hooks.gradle.kts",
            "gradle/libs.versions.toml",
            "shared/webpack.config.d/port.js",
            "webApp/webpack.config.d/port.js",
            "README.md",
        ]
        .map(String::from)
        .to_vec();
        let attributed = HashSet::from(["shared/src/commonMain/kotlin/A.kt"]);
        let dirs = source_sets(&["shared/src/commonMain/kotlin/A.kt".to_string()]);
        assert_eq!(dirs.iter().collect::<Vec<_>>(), ["shared/src/commonMain/"]);
        assert_eq!(
            unwatched(&files, &attributed, &dirs),
            [
                "shared/src/commonMain/kotlin/Consts.kt",
                "shared/src/commonMain/composeResources/values/strings.xml",
                "shared/build.gradle.kts",
                "settings.gradle.kts",
                "gradle/libs.versions.toml",
                "shared/webpack.config.d/port.js",
            ]
        );
    }

    #[test]
    fn a_green_test_is_remembered_with_the_functions_it_ran_and_only_then() {
        let functions = [
            ("app.a", wasm::tests::body(&[0x01])),
            ("app.b", wasm::tests::body(&[0x01])),
        ];
        let app = App {
            instrumented: Instrumented {
                wasm: Vec::new(),
                slots: vec![vec![0], vec![0, 1]],
                files: vec!["src/A.kt".into(), "src/B.kt".into()],
                slot_functions: vec![0, 1],
                functions: 2,
            },
            functions: Functions::read(
                wasm::tests::module_with(&functions, &[]),
                &|_| true,
                &|_| false,
            )
            .unwrap(),
        };
        let test = |status: &str| report::Test {
            unit: "[p] › a.spec.ts › t".into(),
            file: "a.spec.ts".into(),
            tags: Vec::new(),
            status: Some(status.into()),
            seconds: 2.0,
        };
        let ran = BTreeSet::from([0, 1]);
        let green = result(&test("expected"), Some(&ran), Some(&app))
            .unwrap()
            .unwrap();
        assert!(green.passed);
        assert_eq!(green.inputs.unwrap(), ["fn:app.a", "fn:app.b"]);

        let api_only = result(&test("expected"), Some(&BTreeSet::new()), Some(&app))
            .unwrap()
            .unwrap();
        assert_eq!(api_only.inputs, None);
        assert_eq!(
            result(&test("expected"), None, Some(&app))
                .unwrap()
                .unwrap()
                .inputs,
            None
        );
        assert_eq!(
            result(&test("expected"), Some(&ran), None)
                .unwrap()
                .unwrap()
                .inputs,
            None
        );
        assert!(
            !result(&test("flaky"), Some(&ran), Some(&app))
                .unwrap()
                .unwrap()
                .passed
        );
        assert!(
            !result(&test("unexpected"), Some(&ran), Some(&app))
                .unwrap()
                .unwrap()
                .passed
        );
        assert_eq!(
            result(&test("skipped"), Some(&ran), Some(&app)).unwrap(),
            None
        );
        assert!(result(&test("expected"), Some(&BTreeSet::from([7])), Some(&app)).is_err());
    }
}
