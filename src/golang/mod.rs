//! The Go stack: one Go module.
//!
//! A unit is a package with tests, named by its import path. What its test binary is built from
//! comes from `go list`; what its tests touch while running is observed (see `model`).

mod events;
mod model;
mod testlog;

use std::collections::{BTreeSet, HashMap, HashSet};
use std::ffi::OsString;
use std::fs;
use std::io::{BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::SystemTime;

use anyhow::{Context, Result, bail};
use clap::Args;

use crate::hash;
use crate::scratch::Scratch;
use crate::stack::{Analysis, Execution, Stack, UnitResult};
use crate::watch::Watch;
use model::Model;

#[derive(Args)]
pub struct Target {
    /// Repository root. A package that starts a program depends on every file below it.
    #[arg(long, default_value = ".", global = true)]
    root: PathBuf,
    /// Directory of go.mod, relative to the root.
    #[arg(long, default_value = ".", global = true)]
    module: PathBuf,
    /// An argument for `go test`; repeat for more (--go-arg=-short --go-arg=-race).
    #[arg(long = "go-arg", global = true, allow_hyphen_values = true)]
    go_args: Vec<String>,
    /// A shell command to run in the module directory before analysis, e.g. to generate files
    /// the packages embed.
    #[arg(long, global = true)]
    prepare: Option<String>,
}

pub struct Go {
    root: PathBuf,
    module: PathBuf,
    go_args: Vec<String>,
    prepare: Option<String>,
}

impl Go {
    pub fn new(target: Target) -> Result<Go> {
        let root = fs::canonicalize(&target.root)
            .with_context(|| format!("root {}", target.root.display()))?;
        let module = fs::canonicalize(root.join(&target.module))
            .with_context(|| format!("module {}", target.module.display()))?;
        if !module.starts_with(&root) {
            bail!(
                "module {} is outside root {}",
                module.display(),
                root.display()
            );
        }
        Ok(Go {
            root,
            module,
            go_args: target.go_args,
            prepare: target.prepare,
        })
    }

    /// Runs a tool in `dir` and returns what it printed; its failure is an error.
    fn output(&self, dir: &Path, program: &str, args: &[&str]) -> Result<Vec<u8>> {
        let out = Command::new(program)
            .current_dir(dir)
            .args(args)
            .stderr(Stdio::inherit())
            .output()
            .with_context(|| format!("starting {program}"))?;
        if !out.status.success() {
            bail!("{program} {} failed", args.join(" "));
        }
        Ok(out.stdout)
    }

    /// Every file of the repository relative to the root: what git tracks plus what it would
    /// offer to add, or everything outside tool directories when the root is not a git checkout.
    fn repo_files(&self) -> Result<Vec<String>> {
        match self.output(
            &self.root,
            "git",
            &[
                "ls-files",
                "-z",
                "--cached",
                "--others",
                "--exclude-standard",
            ],
        ) {
            Ok(list) => Ok(String::from_utf8_lossy(&list)
                .split('\0')
                .filter(|f| !f.is_empty())
                .map(String::from)
                .collect()),
            Err(_) => Ok(hash::walk(&self.root, true)?
                .into_iter()
                .map(|(rel, _)| rel)
                .collect()),
        }
    }

    /// The toolchain, the downloaded modules and the build cache: the module files and the Go
    /// version already pin what is in them.
    fn pinned(&self) -> Result<Vec<PathBuf>> {
        let go = self.output(
            &self.module,
            "go",
            &["env", "GOROOT", "GOMODCACHE", "GOCACHE"],
        )?;
        let dirs = String::from_utf8_lossy(&go)
            .lines()
            .filter(|line| !line.is_empty())
            .map(PathBuf::from)
            .collect();
        Ok(both_names(dirs))
    }

    /// What each of these packages touched in the run that left its logs in `logs`.
    fn observed(&self, units: &[String], logs: &Path) -> Result<HashMap<String, Vec<String>>> {
        let mut args = vec!["list", "-json=ImportPath,Dir"];
        args.extend(units.iter().map(String::as_str));
        let packages = model::parse_list(&self.output(&self.module, "go", &args)?)?;
        let pinned = self.pinned()?;
        let scratch = both_names(vec![std::env::temp_dir(), "/tmp".into(), "/dev".into()]);
        let mut observed = HashMap::new();
        for package in packages {
            let log_path = logs.join(log_name(&package.dir));
            let (Ok(binary), Ok(log)) = (
                fs::read_to_string(log_path.with_extension(BINARY)),
                fs::read_to_string(&log_path),
            ) else {
                continue;
            };
            let reads = fs::read_to_string(log_path.with_extension(READS));
            let itself: Vec<PathBuf> = binary.lines().map(PathBuf::from).collect();
            let scene = testlog::Scene {
                root: &self.root,
                dir: &package.dir,
                scratch: &scratch,
                pinned: &pinned,
                itself: &itself,
                is_program: &is_program,
            };
            // The binary's own log, plus what anything it started was seen to read.
            let mut inputs: BTreeSet<String> = testlog::inputs(&log, &scene).into_iter().collect();
            match reads {
                Ok(reads) => inputs.extend(reads.lines().map(|path| {
                    if Path::new(path).is_absolute() {
                        testlog::INDEX.to_string()
                    } else {
                        format!("{} {path}", testlog::FILE)
                    }
                })),
                Err(_) => {
                    inputs.insert(testlog::UNWATCHED.to_string());
                }
            }
            observed.insert(package.import_path, inputs.into_iter().collect());
        }
        Ok(observed)
    }

    /// Git's list of this checkout's tracked files, when the root is a git checkout.
    fn git_index(&self) -> Option<PathBuf> {
        let dir = self
            .output(&self.root, "git", &["rev-parse", "--absolute-git-dir"])
            .ok()?;
        Some(Path::new(String::from_utf8_lossy(&dir).trim_end()).join("index"))
    }
}

/// The `go test -exec` target: starts one test binary with its access log turned on, and notes
/// what was read under the repository root while it ran. Go starts test binaries in their
/// package's directory, which names the log.
pub fn watch(logs: &Path, command: &[OsString]) -> Result<i32> {
    let (binary, args) = command.split_first().context("no test binary to start")?;
    let dir = std::env::current_dir().context("finding the package directory")?;
    let log = logs.join(log_name(&dir));
    // The binary is gone when the log is read, so its names are noted now.
    let names = both_names(vec![PathBuf::from(binary)]);
    let names: Vec<_> = names.iter().map(|n| n.to_string_lossy()).collect();
    fs::write(log.with_extension(BINARY), names.join("\n"))
        .with_context(|| format!("writing beside {}", log.display()))?;
    let mut flag = OsString::from("-test.testlogfile=");
    flag.push(&log);
    // Reads from before the binary starts (its build, an earlier package) are not its own.
    let watch = watched(logs)?;
    let watching = match &watch {
        Some(watch) => {
            watch.take()?;
            watch.works()?
        }
        None => false,
    };
    let status = Command::new(binary)
        .arg(flag)
        .args(args)
        .status()
        .with_context(|| format!("starting {}", Path::new(binary).display()))?;
    if let Some(watch) = watch.filter(|_| watching) {
        let read: Vec<String> = watch
            .take()?
            .iter()
            .map(|path| path.to_string_lossy().into_owned())
            .collect();
        fs::write(log.with_extension(READS), read.join("\n"))
            .with_context(|| format!("writing beside {}", log.display()))?;
    }
    Ok(status.code().unwrap_or(1))
}

/// Extension of the file beside a log that names the test binary which wrote it.
const BINARY: &str = "binary";
/// Extension of the file beside a log that lists what was read under the root meanwhile.
const READS: &str = "reads";
/// File in the log directory that says what to watch: the root, then files outside it.
const WATCHED: &str = "watched";

fn watched(logs: &Path) -> Result<Option<Watch>> {
    let Ok(text) = fs::read_to_string(logs.join(WATCHED)) else {
        return Ok(None);
    };
    let mut lines = text.lines();
    let root = lines.next().context("an empty list of what to watch")?;
    Ok(Some(Watch::new(
        Path::new(root),
        lines.map(PathBuf::from).collect(),
    )))
}

/// These paths, and what each resolves to where it is behind a link: tests see either.
fn both_names(mut paths: Vec<PathBuf>) -> Vec<PathBuf> {
    let resolved: Vec<PathBuf> = paths
        .iter()
        .filter_map(|p| fs::canonicalize(p).ok())
        .filter(|p| !paths.contains(p))
        .collect();
    paths.extend(resolved);
    paths
}

/// Waits until no other run is watching this checkout, and holds it until dropped.
fn alone_in(root: &Path) -> Result<fs::File> {
    let name = format!(
        "rts-watch-{}.lock",
        hash::of_bytes(root.as_os_str().as_encoded_bytes())
    );
    let path = std::env::temp_dir().join(name);
    let file = fs::File::create(&path).with_context(|| format!("creating {}", path.display()))?;
    file.lock()
        .with_context(|| format!("locking {}", path.display()))?;
    Ok(file)
}

fn log_name(package_dir: &Path) -> String {
    let dir = fs::canonicalize(package_dir).unwrap_or_else(|_| package_dir.to_path_buf());
    format!("{}.log", hash::of_bytes(dir.as_os_str().as_encoded_bytes()))
}

/// Whether opening this path may have been the start of a program.
#[cfg(unix)]
fn is_program(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn is_program(path: &Path) -> bool {
    path.extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("exe"))
}

/// One word of a `go test -exec` command line, which Go splits at spaces outside quotes.
fn exec_word(path: &Path) -> Result<String> {
    let text = path.to_str().context("a path that is not text")?;
    match (
        text.contains([' ', '\t']),
        text.contains('\''),
        text.contains('"'),
    ) {
        (false, false, false) => Ok(text.to_string()),
        (_, false, _) => Ok(format!("'{text}'")),
        (_, true, false) => Ok(format!("\"{text}\"")),
        (_, true, true) => bail!("cannot pass {text} to go test: it has both kinds of quote"),
    }
}

impl Stack for Go {
    fn name(&self) -> &'static str {
        "go"
    }

    /// The flags decide which tests run (`-short`, `-run`), so they keep results apart.
    fn default_scope(&self) -> String {
        format!("go test {}", self.go_args.join(" "))
            .trim_end()
            .to_string()
    }

    fn prepare(&self) -> Result<i32> {
        let Some(command) = &self.prepare else {
            return Ok(0);
        };
        let status = Command::new("sh")
            .current_dir(&self.module)
            .args(["-c", command])
            .status()
            .with_context(|| format!("starting {command}"))?;
        Ok(status.code().unwrap_or(1))
    }

    fn analyze(&self) -> Result<Box<dyn Analysis>> {
        let fields = format!("-json={}", model::LIST_FIELDS);
        let packages =
            model::parse_list(&self.output(&self.module, "go", &["list", &fields, "./..."])?)?;
        // Toolchain, target platform and default flags: a different build, so different keys.
        let settings = self.output(
            &self.module,
            "go",
            &[
                "env",
                "GOVERSION",
                "GOOS",
                "GOARCH",
                "GOFLAGS",
                "CGO_ENABLED",
                "GOEXPERIMENT",
            ],
        )?;
        let settings = String::from_utf8_lossy(&settings);
        Ok(Box::new(Model::build(
            &self.root,
            &self.module,
            packages,
            self.repo_files()?,
            &settings,
        )?))
    }

    /// Every package is an observed unit, so `watch` names them all.
    fn execute(&self, units: &[String], _watch: &HashSet<String>) -> Result<Execution> {
        let logs = Scratch::new()?;
        let mut watched = vec![self.root.clone()];
        watched.extend(self.git_index());
        let watched: Vec<_> = watched.iter().map(|p| p.to_string_lossy()).collect();
        logs.write(WATCHED, &watched.join("\n"))?;
        // Two runs in one checkout would clear each other's marks.
        let _alone = alone_in(&self.root)?;
        let me = std::env::current_exe().context("finding this program")?;
        let watch = format!(
            "{} go-test-exec {}",
            exec_word(&me)?,
            exec_word(logs.path())?
        );
        let mut child = Command::new("go")
            .current_dir(&self.module)
            .args(["test", "-json"])
            .args(&self.go_args)
            // These units were found stale, so they must really run, and be watched while
            // they do: Go's own test cache would answer for some of them without running.
            // One package at a time, or a read could not be told to belong to one of them.
            .args(["-count=1", "-p=1", "-exec", &watch])
            .args(units)
            .stdout(Stdio::piped())
            .spawn()
            .context("starting go test")?;
        let stream = BufReader::new(
            child
                .stdout
                .take()
                .context("go test has no output stream")?,
        );
        let stdout = std::io::stdout();
        let mut results = events::read(stream, &mut |text| {
            let _ = stdout.lock().write_all(text.as_bytes());
        })?;
        let exit = child
            .wait()
            .context("waiting for go test")?
            .code()
            .unwrap_or(1);

        let mut observed = self.observed(units, logs.path())?;
        for (unit, result) in &mut results {
            result.inputs = observed.remove(unit);
        }
        Ok(Execution {
            exit,
            complete: exit == 0,
            results,
            shared: HashMap::new(),
        })
    }

    /// A package's result is only worth remembering together with what it touched, and only
    /// `run` watches that.
    fn read_results(
        &self,
        _path: &Path,
        _since: Option<SystemTime>,
    ) -> Result<HashMap<String, UnitResult>> {
        bail!("the go stack records through `run` only: it has to watch the packages run")
    }

    /// The import path, as `go test` takes it.
    fn filter_lines(&self, unit: &str) -> Vec<String> {
        vec![unit.to_string()]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exec_words_are_quoted_only_when_go_would_split_them() {
        assert_eq!(
            exec_word(Path::new("/opt/bin/rts")).unwrap(),
            "/opt/bin/rts"
        );
        assert_eq!(
            exec_word(Path::new("/my tools/rts")).unwrap(),
            "'/my tools/rts'"
        );
        assert_eq!(exec_word(Path::new("/it's/rts")).unwrap(), "\"/it's/rts\"");
        assert!(exec_word(Path::new("/it's \"x\"/rts")).is_err());
    }

    #[test]
    fn the_log_of_a_package_is_named_by_its_directory() {
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = (dir.path().join("a"), dir.path().join("b"));
        fs::create_dir_all(&a).unwrap();

        assert_eq!(log_name(&a), log_name(&a.join("..").join("a")));
        assert_ne!(log_name(&a), log_name(&b));
    }
}
