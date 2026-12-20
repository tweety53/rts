//! The graph stack: a Playwright suite whose specs reach code in several checkouts, through a
//! hand-written dependency graph (`rts/graph.json`).
//!
//! A unit is a spec file. Its key holds the content hashes of the spec, the helpers it imports,
//! the Playwright config, and every node of the graph a change to which reaches it (see `model`).
//! Nothing is learned by running: the specs run against a stack that is already up.

mod facts;
mod lint;
mod model;
mod playwright;
mod routes;
mod text;

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::SystemTime;

use anyhow::{Context, Result, bail};
use clap::Args;

use crate::hash;
use crate::scratch::Scratch;
use crate::stack::{Analysis, Execution, Stack, UnitResult};
use model::{Checkout, Graph, Model, PW, Project};

#[derive(Args)]
pub struct Target {
    /// The Playwright checkout: where playwright.config.ts and the graph live.
    #[arg(long, default_value = ".", global = true)]
    root: PathBuf,
    /// The graph, relative to the root.
    #[arg(long, default_value = "rts/graph.json", global = true)]
    graph: PathBuf,
    /// A checkout the graph's globs name by prefix, as PREFIX=NAME or PREFIX=PATH; repeat for
    /// more (--repo fe=gymie-frontend --repo be=gymie). A NAME is a sibling checkout: a worktree
    /// of it named like this one first, then its main checkout.
    #[arg(long = "repo", global = true, value_parser = parse_repo)]
    repos: Vec<(String, String)>,
    /// An argument for `playwright test`; repeat for more (--pw-arg=--workers=5).
    #[arg(long = "pw-arg", global = true, allow_hyphen_values = true)]
    pw_args: Vec<String>,
    /// A unit is a test (`<spec>:<line>`), keyed on its own body, the spec's hooks and the rest
    /// of the spec outside its tests, and the helpers it runs; by default a unit is a spec file.
    #[arg(long, global = true)]
    per_test: bool,
    /// A file listing spec files, one per line: only their specs or tests are units (a truth
    /// suite). Their keys are the same as in the whole suite.
    #[arg(long, global = true)]
    suite: Option<PathBuf>,
    /// The `playwright-wasm` stack's `--test-list-from` file: the UI specs it watches, whose
    /// frontend Kotlin it keys on the functions each test is seen to run. The frontend's main
    /// Kotlin sources leave the keys of those specs' units, outside `api/` and `android/`, and
    /// only theirs: a spec it does not watch keeps the graph's frontend links.
    #[arg(long, global = true)]
    observed_frontend: Option<PathBuf>,
}

/// The spec files a list names, one per line (`#` starts a comment), as `--test-list-from` reads
/// them.
fn spec_list(text: &str) -> BTreeSet<String> {
    text.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .map(String::from)
        .collect()
}

fn parse_repo(value: &str) -> Result<(String, String), String> {
    match value.split_once('=') {
        Some((prefix, place)) if !prefix.is_empty() && !place.is_empty() && prefix != PW => {
            Ok((prefix.to_string(), place.to_string()))
        }
        _ => Err(format!("expected PREFIX=NAME or PREFIX=PATH, not {value}")),
    }
}

pub struct GraphStack {
    root: PathBuf,
    graph: PathBuf,
    /// Prefix and resolved root of every other checkout.
    repos: Vec<(String, PathBuf)>,
    pw_args: Vec<String>,
    per_test: bool,
    observed_frontend: Option<PathBuf>,
    suite: Option<PathBuf>,
}

impl GraphStack {
    pub fn new(target: Target) -> Result<GraphStack> {
        let root = fs::canonicalize(&target.root)
            .with_context(|| format!("root {}", target.root.display()))?;
        let repos = target
            .repos
            .iter()
            .map(|(prefix, place)| Ok((prefix.clone(), sibling(&root, place)?)))
            .collect::<Result<_>>()?;
        Ok(GraphStack {
            graph: root.join(&target.graph),
            root,
            repos,
            pw_args: target.pw_args,
            per_test: target.per_test,
            observed_frontend: target.observed_frontend,
            suite: target.suite,
        })
    }

    /// A report's results per unit: per test, or per spec file. In per-test mode a spec that
    /// runs as one unit (its tests could not be told apart) passes when all its tests do.
    fn results(&self, text: &str) -> Result<HashMap<String, UnitResult>> {
        let mut results = playwright::results(text, &self.root)?;
        if self.per_test {
            results.extend(playwright::test_results(text, &self.root)?);
        }
        Ok(results)
    }

    fn project(&self) -> Result<Project> {
        let text = fs::read_to_string(&self.graph)
            .with_context(|| format!("reading {}", self.graph.display()))?;
        let graph = Graph::parse(&text)?;
        let mut checkouts = vec![checkout(PW, &self.root)?];
        for (prefix, root) in &self.repos {
            checkouts.push(checkout(prefix, root)?);
        }
        Project::read(graph, checkouts)
    }
}

/// Where a checkout named by `--repo` is. A path is taken as it is. A name is a sibling of the
/// Playwright checkout: when that is a worktree (`<projects>/<x>-worktrees/<name>`), the
/// worktree of the same name (`<projects>/<repo>-worktrees/<name>`, or `.worktrees/<name>` in
/// the main checkout) comes first, then the main checkout `<projects>/<repo>`.
fn sibling(pw_root: &Path, place: &str) -> Result<PathBuf> {
    let found = if place.contains('/') {
        PathBuf::from(place)
    } else {
        let parent = pw_root.parent().context("the root has no parent")?;
        let in_worktree = parent
            .file_name()
            .is_some_and(|n| n.to_string_lossy().ends_with("-worktrees"));
        let projects = if in_worktree {
            parent.parent().context("the worktrees have no parent")?
        } else {
            parent
        };
        let name = pw_root.file_name().context("the root has no name")?;
        let candidates = [
            projects.join(format!("{place}-worktrees")).join(name),
            projects.join(place).join(".worktrees").join(name),
        ];
        candidates
            .into_iter()
            .filter(|_| in_worktree)
            .find(|c| c.is_dir())
            .unwrap_or_else(|| projects.join(place))
    };
    fs::canonicalize(&found).with_context(|| format!("checkout {}", found.display()))
}

/// The checkout's files: what git tracks plus what it would offer to add, present on disk, or,
/// outside git, every file outside tool directories.
fn checkout(prefix: &str, root: &Path) -> Result<Checkout> {
    let listed = Command::new("git")
        .current_dir(root)
        .args([
            "ls-files",
            "-z",
            "--cached",
            "--others",
            "--exclude-standard",
        ])
        .stderr(Stdio::null())
        .output()
        .with_context(|| format!("starting git in {}", root.display()))?;
    let files = if listed.status.success() {
        String::from_utf8_lossy(&listed.stdout)
            .split('\0')
            .filter(|f| !f.is_empty() && root.join(f).is_file())
            .map(String::from)
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect()
    } else {
        hash::walk(root, true)?
            .into_iter()
            .map(|(rel, _)| rel)
            .collect()
    };
    Ok(Checkout {
        prefix: prefix.to_string(),
        root: root.to_path_buf(),
        files,
    })
}

impl Stack for GraphStack {
    fn name(&self) -> &'static str {
        "graph"
    }

    /// The arguments decide which tests run and how (`--project`, `--grep`), so they keep
    /// results apart.
    fn default_scope(&self) -> String {
        format!("playwright test {}", self.pw_args.join(" "))
            .trim_end()
            .to_string()
    }

    /// Nothing to build: the stack under test is started, and kept current, outside rts.
    fn prepare(&self) -> Result<i32> {
        Ok(0)
    }

    /// Reads the graph and the checkouts, and fails when the graph's lint does.
    fn analyze(&self) -> Result<Box<dyn Analysis>> {
        let project = self.project()?;
        let errors = lint::check(&project);
        if !errors.is_empty() {
            bail!(
                "the graph's lint failed ({}); fix {} first:\n  {}",
                errors.len(),
                self.graph.display(),
                errors.join("\n  ")
            );
        }
        let watched = match &self.observed_frontend {
            Some(path) => Some(spec_list(
                &fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?,
            )),
            None => None,
        };
        let model = Model::build(&project, self.per_test, watched.as_ref())?;
        Ok(Box::new(match &self.suite {
            Some(path) => {
                let text = fs::read_to_string(path)
                    .with_context(|| format!("reading {}", path.display()))?;
                model.only(&text.split_whitespace().map(String::from).collect())
            }
            None => model,
        }))
    }

    fn execute(&self, units: &[String], _watch: &HashSet<String>) -> Result<Execution> {
        let scratch = Scratch::new()?;
        let report = scratch.path().join("report.json");
        let status = Command::new("npx")
            .current_dir(&self.root)
            .args(["playwright", "test", "--reporter=list,json"])
            .args(&self.pw_args)
            .args(units)
            .env("PLAYWRIGHT_JSON_OUTPUT_FILE", &report)
            .status()
            .context("starting npx playwright test")?;
        let exit = status.code().unwrap_or(1);
        let results = match fs::read_to_string(&report) {
            Ok(text) => self.results(&text)?,
            Err(_) => HashMap::new(),
        };
        Ok(Execution {
            exit,
            complete: exit == 0,
            results,
            shared: HashMap::new(),
        })
    }

    /// Reads a JSON report (`--reporter=json`).
    fn read_results(
        &self,
        path: &Path,
        since: Option<SystemTime>,
    ) -> Result<HashMap<String, UnitResult>> {
        if let Some(since) = since {
            let written = fs::metadata(path)
                .and_then(|m| m.modified())
                .with_context(|| format!("reading {}", path.display()))?;
            if written < since {
                return Ok(HashMap::new());
            }
        }
        let text =
            fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        self.results(&text)
    }

    /// The spec path, or `<spec>:<line>`, as `playwright test` takes it.
    fn filter_lines(&self, unit: &str) -> Vec<String> {
        vec![unit.to_string()]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_named_checkout_is_the_worktree_of_the_same_name_first() {
        let dir = tempfile::tempdir().unwrap();
        let projects = fs::canonicalize(dir.path()).unwrap();
        let pw = projects.join("suite-worktrees").join("feature");
        for d in [
            pw.clone(),
            projects.join("front-worktrees").join("feature"),
            projects.join("front"),
            projects.join("admin").join(".worktrees").join("feature"),
            projects.join("back"),
            projects.join("suite"),
        ] {
            fs::create_dir_all(d).unwrap();
        }
        assert_eq!(
            sibling(&pw, "front").unwrap(),
            projects.join("front-worktrees/feature")
        );
        assert_eq!(
            sibling(&pw, "admin").unwrap(),
            projects.join("admin/.worktrees/feature")
        );
        assert_eq!(sibling(&pw, "back").unwrap(), projects.join("back"));
        // From the main checkout, the main checkouts.
        assert_eq!(
            sibling(&projects.join("suite"), "front").unwrap(),
            projects.join("front")
        );
        assert!(sibling(&pw, "missing").is_err());
    }

    #[test]
    fn repos_are_prefix_and_place() {
        assert_eq!(
            parse_repo("fe=gymie-frontend").unwrap(),
            ("fe".to_string(), "gymie-frontend".to_string())
        );
        assert!(parse_repo("fe").is_err());
        assert!(parse_repo("pw=x").is_err());
    }
}
