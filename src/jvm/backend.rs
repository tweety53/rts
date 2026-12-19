//! A running backend watched per request, for tests that drive it from outside (Playwright).
//!
//! The agent (`watch/agent`) is started with the server, with `requests=<header>` in its
//! options: every request that carries the header has what its thread runs noted under the
//! test the header names, and everything else (the start, background work, requests that name
//! no test) under `unattributed`, except what ran before the first request came, which is the
//! start (`w start`). Its windows are `w test <id>`, `w start` and `w unattributed`, written
//! again every few seconds with what is new; see `windows` for the lines.
//!
//! `record` reads one or more recordings (a directory of windows each), joins each test's
//! methods and SQL over them, and keeps, for every method seen, a fingerprint of its code and
//! declaration, the outline of its class, and the migrations: what the backend was then.
//! `select` reads the same from the backend as it is now and names the tests whose observed
//! code or SQL changed. A change to what `unattributed` saw counts for every test, until it is
//! told apart. A change to what the start saw is shown by any test that drives the backend:
//! it sets `smoke`, for the caller's smoke tests, not `all`.
//!
//! With `jobs=<pattern>` in its options the agent keeps apart what a declared scheduled job ran
//! outside any request (`w job <class>`). Given the graph, `select` charges a change there to the
//! specs linking the job's `job:` node; a job no such node names counts as `unattributed`.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use clap::Subcommand;
use serde::{Deserialize, Serialize};

use super::{members, sql};
use crate::hash::{self, Digest};

#[derive(Subcommand)]
pub enum Command {
    /// Join recordings of a backend watched per request into one observation.
    Record {
        /// A directory of windows from one run of the suite; repeat for more runs.
        #[arg(long = "windows", required = true)]
        windows: Vec<PathBuf>,
        /// A directory of the backend's compiled main classes; repeat for more.
        #[arg(long = "classes", required = true)]
        classes: Vec<PathBuf>,
        /// The backend's migrations directory.
        #[arg(long)]
        migrations: PathBuf,
        /// Where the observation goes (JSON).
        #[arg(long)]
        out: PathBuf,
    },
    /// Name the tests whose observed backend code or SQL differs in the backend as it is now.
    Select {
        /// The observation `record` wrote.
        #[arg(long)]
        observed: PathBuf,
        /// A directory of the backend's compiled main classes now; repeat for more.
        #[arg(long = "classes", required = true)]
        classes: Vec<PathBuf>,
        /// The backend's migrations directory now.
        #[arg(long)]
        migrations: PathBuf,
        /// The graph (`rts/graph.json`): its `job:` nodes name the specs a scheduled job's
        /// work counts for. Without it, a change to what a job ran selects every test.
        #[arg(long)]
        graph: Option<PathBuf>,
    },
}

pub fn execute(command: Command) -> Result<String> {
    match command {
        Command::Record {
            windows,
            classes,
            migrations,
            out,
        } => {
            let mut runs = Vec::new();
            for dir in &windows {
                runs.push(read_run(dir)?);
            }
            let observation = Observation::new(runs, &classes, read_migrations(&migrations)?)?;
            let summary = observation.summary();
            fs::write(&out, serde_json::to_string(&observation)?)
                .with_context(|| format!("writing {}", out.display()))?;
            Ok(serde_json::to_string_pretty(&summary)?)
        }
        Command::Select {
            observed,
            classes,
            migrations,
            graph,
        } => {
            let text = fs::read_to_string(&observed)
                .with_context(|| format!("reading {}", observed.display()))?;
            let observation: Observation = serde_json::from_str(&text)?;
            let jobs = match graph {
                Some(path) => job_specs(
                    &fs::read_to_string(&path)
                        .with_context(|| format!("reading {}", path.display()))?,
                )?,
                None => BTreeMap::new(),
            };
            let selection = observation.select(&classes, read_migrations(&migrations)?, &jobs)?;
            Ok(serde_json::to_string_pretty(&selection)?)
        }
    }
}

/// What one bucket saw: methods (`com/acme/Foo#bar()V`) and the SQL lines (`t users`).
#[derive(Default, Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct Seen {
    pub methods: BTreeSet<String>,
    pub sql: BTreeSet<String>,
}

impl Seen {
    fn join(&mut self, other: &Seen) {
        self.methods.extend(other.methods.iter().cloned());
        self.sql.extend(other.sql.iter().cloned());
    }
}

/// One run: test id -> what its requests saw, job class -> what it ran outside any request,
/// what ran before the first request, and the unattributed bucket.
#[derive(Default, Debug)]
pub struct Run {
    pub tests: BTreeMap<String, Seen>,
    pub jobs: BTreeMap<String, Seen>,
    pub start: Seen,
    pub unattributed: Seen,
    /// Lines that say the watching missed something (`!`, `j blind`).
    pub problems: BTreeSet<String>,
}

fn read_run(dir: &Path) -> Result<Run> {
    let mut run = Run::default();
    let entries = fs::read_dir(dir).with_context(|| format!("reading {}", dir.display()))?;
    let mut files: Vec<PathBuf> = entries
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|e| e == "windows"))
        .collect();
    files.sort();
    for file in files {
        let text =
            fs::read_to_string(&file).with_context(|| format!("reading {}", file.display()))?;
        parse_windows(&text, &mut run);
    }
    Ok(run)
}

/// Adds one JVM's windows to the run. A window seen again (written every few seconds) adds to
/// what it saw before.
pub fn parse_windows(text: &str, run: &mut Run) {
    let mut lines: Vec<&str> = Vec::new();
    let flush = |label: Option<&str>, lines: &mut Vec<&str>, run: &mut Run| {
        let Some(label) = label else {
            lines.clear();
            return;
        };
        let seen = if let Some(test) = label.strip_prefix("test ") {
            run.tests.entry(test.to_string()).or_default()
        } else if let Some(job) = label.strip_prefix("job ") {
            run.jobs.entry(job.to_string()).or_default()
        } else if label == "start" {
            &mut run.start
        } else {
            &mut run.unattributed
        };
        for line in lines.drain(..) {
            if let Some(method) = line.strip_prefix("m ").or_else(|| line.strip_prefix("r ")) {
                seen.methods.insert(method.to_string());
            } else if sql::about_sql(line) {
                seen.sql.insert(line.to_string());
            }
        }
    };
    let mut label: Option<&str> = None;
    for line in text.lines() {
        if let Some(next) = line.strip_prefix("w ") {
            flush(label, &mut lines, run);
            label = Some(next);
        } else if line.starts_with("! ") || line.starts_with("j blind") {
            run.problems.insert(line.to_string());
        } else {
            lines.push(line);
        }
    }
    flush(label, &mut lines, run);
}

/// A migration file: label, content hash, its text when it is SQL.
type Migration = (String, String, Option<String>);

fn read_migrations(dir: &Path) -> Result<Vec<Migration>> {
    let mut out = Vec::new();
    for (label, path) in hash::walk(dir, false)? {
        let bytes = fs::read(&path).with_context(|| format!("reading {}", path.display()))?;
        let text = label
            .to_ascii_lowercase()
            .ends_with(".sql")
            .then(|| String::from_utf8_lossy(&bytes).into_owned());
        out.push((label, hash::of_bytes(&bytes), text));
    }
    Ok(out)
}

/// The fingerprints of the methods and classes named, from the class directories: a method by
/// its code and declaration, a class by its outline (fields, declarations seen from outside,
/// what sets it up). Absent when there is no such class or method.
#[derive(Default, Serialize, Deserialize)]
struct Fingerprints {
    methods: BTreeMap<String, String>,
    classes: BTreeMap<String, String>,
}

fn fingerprints<'a>(
    dirs: &[PathBuf],
    methods: impl IntoIterator<Item = &'a String>,
) -> Result<Fingerprints> {
    let mut by_class: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for method in methods {
        if let Some((class, member)) = method.split_once('#') {
            by_class.entry(class).or_default().push(member);
        }
    }
    let mut out = Fingerprints::default();
    for (class, members) in by_class {
        let Some(path) = dirs
            .iter()
            .map(|dir| dir.join(format!("{class}.class")))
            .find(|path| path.is_file())
        else {
            continue;
        };
        let bytes = fs::read(&path).with_context(|| format!("reading {}", path.display()))?;
        let parsed =
            members::parse(&bytes).with_context(|| format!("parsing {}", path.display()))?;
        out.classes.insert(class.to_string(), parsed.outline);
        for member in members {
            if let Some(method) = parsed.methods.get(member) {
                let fingerprint = Digest::new()
                    .field(&method.body)
                    .field(&method.shape)
                    .finish();
                out.methods.insert(format!("{class}#{member}"), fingerprint);
            }
        }
    }
    Ok(out)
}

/// The SQL lines that count for a test: all but what a library sent with no code of the
/// project behind it, which is its own check that the database suits it (the start's ORM
/// comparing its classes with the tables) and shows wherever the backend starts.
fn counted(sql: &BTreeSet<String>) -> impl Iterator<Item = sql::Named<'_>> {
    sql.iter()
        .filter(|line| !line[2..].starts_with('~'))
        .flat_map(|line| sql::named(line))
}

#[derive(Serialize, Deserialize)]
pub struct Observation {
    recordings: usize,
    tests: BTreeMap<String, Seen>,
    /// Job class (`a/b/C`) -> what it ran outside any request.
    #[serde(default)]
    jobs: BTreeMap<String, Seen>,
    /// What ran before the first request (the application starting).
    #[serde(default)]
    start: Seen,
    unattributed: Seen,
    fingerprints: Fingerprints,
    migrations: Vec<Migration>,
    problems: BTreeSet<String>,
    /// For each recording: of the methods it saw tests run, the share no other recording saw
    /// the same tests run; and of the tests it saw, how many no other recording saw.
    drift: Vec<Drift>,
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Debug)]
pub struct Drift {
    pub methods: usize,
    pub only_here: usize,
    pub tests: usize,
    pub tests_only_here: usize,
}

impl Observation {
    fn new(runs: Vec<Run>, classes: &[PathBuf], migrations: Vec<Migration>) -> Result<Self> {
        let drift = drift(&runs);
        let mut tests: BTreeMap<String, Seen> = BTreeMap::new();
        let mut jobs: BTreeMap<String, Seen> = BTreeMap::new();
        let mut start = Seen::default();
        let mut unattributed = Seen::default();
        let mut problems = BTreeSet::new();
        for run in &runs {
            for (test, seen) in &run.tests {
                tests.entry(test.clone()).or_default().join(seen);
            }
            for (job, seen) in &run.jobs {
                jobs.entry(job.clone()).or_default().join(seen);
            }
            start.join(&run.start);
            unattributed.join(&run.unattributed);
            problems.extend(run.problems.iter().cloned());
        }
        let all = tests
            .values()
            .chain(jobs.values())
            .chain([&start, &unattributed])
            .flat_map(|seen| &seen.methods);
        let fingerprints = fingerprints(classes, all)?;
        Ok(Observation {
            recordings: runs.len(),
            tests,
            jobs,
            start,
            unattributed,
            fingerprints,
            migrations,
            problems,
            drift,
        })
    }

    fn summary(&self) -> serde_json::Value {
        let methods: BTreeSet<&String> = self.tests.values().flat_map(|s| &s.methods).collect();
        let shared = self
            .unattributed
            .methods
            .iter()
            .filter(|m| methods.contains(m))
            .count();
        serde_json::json!({
            "recordings": self.recordings,
            "tests": self.tests.len(),
            "methods_run_by_tests": methods.len(),
            "unattributed": {
                "methods": self.unattributed.methods.len(),
                "methods_tests_run_too": shared,
                "classes": self.unattributed.methods.iter()
                    .filter_map(|m| m.split_once('#').map(|(c, _)| c))
                    .collect::<BTreeSet<_>>().len(),
                "sql": self.unattributed.sql,
            },
            "start": {
                "methods": self.start.methods.len(),
                "sql": self.start.sql,
            },
            "jobs": self.jobs.iter()
                .map(|(job, seen)| (job, serde_json::json!({
                    "methods": seen.methods.len(),
                    "sql": seen.sql.len(),
                })))
                .collect::<BTreeMap<_, _>>(),
            "drift": self.drift,
            "problems": self.problems,
        })
    }

    /// `jobs`: job class -> the specs its work counts for (from the graph).
    fn select(
        &self,
        classes: &[PathBuf],
        migrations: Vec<Migration>,
        jobs: &BTreeMap<String, Vec<String>>,
    ) -> Result<Selection> {
        let all = self
            .tests
            .values()
            .chain(self.jobs.values())
            .chain([&self.start, &self.unattributed])
            .flat_map(|seen| &seen.methods);
        let now = fingerprints(classes, all)?;
        let before = sql::Migrations::read(self.migrations.clone());
        let after = sql::Migrations::read(migrations);
        let changed = |seen: &Seen| -> Vec<String> {
            let mut reasons = BTreeSet::new();
            for method in &seen.methods {
                if self.fingerprints.methods.get(method) != now.methods.get(method) {
                    reasons.insert(format!("method {method}"));
                }
                let class = method.split_once('#').map_or(method.as_str(), |(c, _)| c);
                if self.fingerprints.classes.get(class) != now.classes.get(class) {
                    reasons.insert(format!("class {class}"));
                }
            }
            if before.touching(counted(&seen.sql)) != after.touching(counted(&seen.sql)) {
                reasons.insert("migrations".to_string());
            }
            reasons.into_iter().collect()
        };
        // A graph job's own class (its constructor, run at the start) is the job's wherever it ran.
        let job_class = |method: &String| {
            let class = method.split_once('#').map_or(method.as_str(), |(c, _)| c);
            let outer = class.split_once('$').map_or(class, |(c, _)| c);
            jobs.contains_key(outer).then(|| outer.to_string())
        };
        let mut rest = self.unattributed.clone();
        let mut start = self.start.clone();
        let mut job_seen = self.jobs.clone();
        for (bucket, from) in [(&mut rest, &self.unattributed), (&mut start, &self.start)] {
            for method in &from.methods {
                if let Some(job) = job_class(method) {
                    bucket.methods.remove(method);
                    job_seen
                        .entry(job)
                        .or_default()
                        .methods
                        .insert(method.clone());
                }
            }
        }
        let start = changed(&start);
        let mut unattributed = changed(&rest);
        let mut tests: BTreeMap<String, Vec<String>> = self
            .tests
            .iter()
            .map(|(test, seen)| (test.clone(), changed(seen)))
            .filter(|(_, reasons)| !reasons.is_empty())
            .collect();
        let mut changed_jobs = BTreeMap::new();
        for (job, seen) in &job_seen {
            let reasons = changed(seen);
            if reasons.is_empty() {
                continue;
            }
            let Some(specs) = jobs.get(job) else {
                unattributed.extend(reasons.iter().map(|r| format!("job {job}: {r}")));
                continue;
            };
            for spec in specs {
                tests
                    .entry(format!("{spec}::"))
                    .or_default()
                    .push(format!("job {job}"));
            }
            changed_jobs.insert(job.clone(), reasons);
        }
        let specs = tests
            .keys()
            .map(|test| test.split_once("::").map_or(test.as_str(), |(s, _)| s))
            .map(str::to_string)
            .collect();
        Ok(Selection {
            all: !unattributed.is_empty(),
            unattributed,
            smoke: !start.is_empty(),
            start,
            jobs: changed_jobs,
            specs,
            tests,
        })
    }
}

/// Which tests a backend change reaches.
#[derive(Serialize, Debug)]
pub struct Selection {
    /// What no request naming a test ran changed: every test that drives the backend is
    /// selected.
    pub all: bool,
    pub unattributed: Vec<String>,
    /// What ran before the first request changed: the backend may no longer start, which any
    /// test shows, so the caller's smoke tests are selected.
    pub smoke: bool,
    pub start: Vec<String>,
    /// Job class -> what changed in what it ran; the specs linking its graph node are selected
    /// (as `<spec>::` below).
    pub jobs: BTreeMap<String, Vec<String>>,
    /// The spec files of the tests below.
    pub specs: BTreeSet<String>,
    /// Test id -> why it is selected. An id with no title (`<spec>::`) is what the spec ran
    /// outside its tests (its hooks), and stands for every test of the spec.
    pub tests: BTreeMap<String, Vec<String>>,
}

/// The graph's scheduled jobs: for each `job:` node, the class its file holds (`a/b/C`, from
/// `.../kotlin/a/b/C.kt` or `.../java/a/b/C.java`) -> the specs linking the node.
pub fn job_specs(graph: &str) -> Result<BTreeMap<String, Vec<String>>> {
    #[derive(Deserialize)]
    struct Node {
        #[serde(default)]
        files: Vec<String>,
    }
    #[derive(Deserialize)]
    struct Graph {
        #[serde(default)]
        vars: BTreeMap<String, String>,
        #[serde(default)]
        specs: BTreeMap<String, Vec<String>>,
        nodes: BTreeMap<String, Node>,
    }
    let graph: Graph = serde_json::from_str(graph).context("reading the graph")?;
    let mut out = BTreeMap::new();
    for (id, node) in graph.nodes.iter().filter(|(id, _)| id.starts_with("job:")) {
        let [file] = node.files.as_slice() else {
            anyhow::bail!(
                "job node {id} owns {} files, not its one class",
                node.files.len()
            );
        };
        let file = match file.strip_prefix('$').and_then(|f| f.split_once('/')) {
            Some((var, rest)) => match graph.vars.get(var) {
                Some(value) => format!("{value}/{rest}"),
                None => anyhow::bail!("job node {id}: unknown variable ${var}"),
            },
            None => file.clone(),
        };
        let class = ["/kotlin/", "/java/"]
            .iter()
            .filter_map(|root| file.rsplit_once(root).map(|(_, c)| c))
            .next()
            .and_then(|c| c.rsplit_once('.').map(|(c, _)| c))
            .filter(|c| !c.contains(['*', '{', '?']))
            .with_context(|| format!("job node {id}: {file} names no one class"))?;
        let specs = graph
            .specs
            .iter()
            .filter(|(_, links)| links.contains(id))
            .map(|(spec, _)| spec.clone())
            .collect();
        out.insert(class.to_string(), specs);
    }
    Ok(out)
}

fn drift(runs: &[Run]) -> Vec<Drift> {
    let mut out = Vec::new();
    if runs.len() < 2 {
        return out;
    }
    for (k, run) in runs.iter().enumerate() {
        let mut drift = Drift {
            methods: 0,
            only_here: 0,
            tests: run.tests.len(),
            tests_only_here: 0,
        };
        for (test, seen) in &run.tests {
            let others: Vec<&Seen> = runs
                .iter()
                .enumerate()
                .filter(|(j, _)| *j != k)
                .filter_map(|(_, other)| other.tests.get(test))
                .collect();
            if others.is_empty() {
                drift.tests_only_here += 1;
                continue;
            }
            drift.methods += seen.methods.len();
            drift.only_here += seen
                .methods
                .iter()
                .filter(|m| !others.iter().any(|o| o.methods.contains(*m)))
                .count();
        }
        out.push(drift);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(text: &str) -> Run {
        let mut run = Run::default();
        parse_windows(text, &mut run);
        run
    }

    #[test]
    fn windows_go_to_their_test_or_to_unattributed_and_add_up() {
        let r = run("w unattributed\nm a/B#c()V\nt ~pg_class\nj sql\n\
             w test s.ts::one\nm a/B#d()V\nT users\nx migrated\n\
             w unattributed\nm a/B#e()V\n\
             w test s.ts::one\nr a/C#f()V\n! odd");
        assert_eq!(
            r.unattributed.methods,
            BTreeSet::from(["a/B#c()V".to_string(), "a/B#e()V".to_string()])
        );
        assert_eq!(
            r.unattributed.sql,
            BTreeSet::from(["t ~pg_class".to_string()])
        );
        let one = &r.tests["s.ts::one"];
        assert_eq!(
            one.methods,
            BTreeSet::from(["a/B#d()V".to_string(), "a/C#f()V".to_string()])
        );
        assert_eq!(one.sql, BTreeSet::from(["T users".to_string()]));
        assert_eq!(r.problems, BTreeSet::from(["! odd".to_string()]));
    }

    #[test]
    fn drift_is_what_one_recording_saw_a_test_run_that_no_other_did() {
        let a = run("w test t1\nm x#a()V\nm x#b()V\nw test t2\nm x#a()V");
        let b = run("w test t1\nm x#a()V\nw test t3\nm x#c()V");
        let d = drift(&[a, b]);
        assert_eq!(
            d[0],
            Drift {
                methods: 2,
                only_here: 1,
                tests: 2,
                tests_only_here: 1
            }
        );
        assert_eq!(
            d[1],
            Drift {
                methods: 1,
                only_here: 0,
                tests: 2,
                tests_only_here: 1
            }
        );
    }

    fn observation(tests: &[(&str, &[&str], &[&str])], unattributed: &[&str]) -> Observation {
        let seen = |methods: &[&str], sql: &[&str]| Seen {
            methods: methods.iter().map(|s| s.to_string()).collect(),
            sql: sql.iter().map(|s| s.to_string()).collect(),
        };
        let mut fingerprints = Fingerprints::default();
        for (_, methods, _) in tests {
            for m in methods.iter().chain(unattributed) {
                fingerprints.methods.insert(m.to_string(), "f".into());
                let class = m.split_once('#').unwrap().0;
                fingerprints.classes.insert(class.to_string(), "c".into());
            }
        }
        Observation {
            recordings: 1,
            tests: tests
                .iter()
                .map(|(t, m, s)| (t.to_string(), seen(m, s)))
                .collect(),
            jobs: BTreeMap::new(),
            start: Seen::default(),
            unattributed: seen(unattributed, &[]),
            fingerprints,
            migrations: vec![(
                "V1__a.sql".into(),
                "1".into(),
                Some("CREATE TABLE users (id int); CREATE TABLE posts (id int);".into()),
            )],
            problems: BTreeSet::new(),
            drift: Vec::new(),
        }
    }

    /// Classes as they are now: one class `x/A` with `a()V` and `b()V`.
    fn classes(dir: &Path, body: &str) -> Vec<PathBuf> {
        use crate::jvm::members::testkit::{class, method};
        let bytes = class("x/A")
            .with(method("a").push(body))
            .with(method("b").push("same"))
            .bytes();
        fs::create_dir_all(dir.join("x")).unwrap();
        fs::write(dir.join("x/A.class"), bytes).unwrap();
        vec![dir.to_path_buf()]
    }

    #[test]
    fn a_test_is_selected_by_a_changed_method_or_class_it_ran_and_by_a_migration_its_sql_names() {
        let dir = tempfile::tempdir().unwrap();
        let before = classes(dir.path(), "one");
        let mut o = observation(
            &[
                ("s.ts::a", &["x/A#a()V"], &[]),
                ("s.ts::b", &["x/A#b()V"], &["t posts"]),
                ("t.ts::c", &[], &["t users"]),
            ],
            &[],
        );
        // Recorded from the classes as they are: nothing changed.
        let methods = ["x/A#a()V".to_string(), "x/A#b()V".to_string()];
        o.fingerprints = fingerprints(&before, &methods).unwrap();
        let same = o
            .select(&before, o.migrations.clone(), &BTreeMap::new())
            .unwrap();
        assert!(same.tests.is_empty() && !same.all);

        let changed = classes(dir.path(), "two");
        let mut migrations = o.migrations.clone();
        migrations.push((
            "V2__b.sql".into(),
            "2".into(),
            Some("ALTER TABLE users ADD COLUMN x int REFERENCES posts(id);".into()),
        ));
        let s = o.select(&changed, migrations, &BTreeMap::new()).unwrap();
        assert_eq!(s.tests["s.ts::a"], vec!["method x/A#a()V".to_string()]);
        assert!(!s.tests.contains_key("s.ts::b"), "{s:?}");
        assert_eq!(s.tests["t.ts::c"], vec!["migrations".to_string()]);
        assert_eq!(
            s.specs,
            BTreeSet::from(["s.ts".to_string(), "t.ts".to_string()])
        );
        assert!(!s.all);
        o.unattributed.methods.insert("x/A#a()V".into());
        assert!(
            o.select(&changed, o.migrations.clone(), &BTreeMap::new())
                .unwrap()
                .all
        );
    }

    #[test]
    fn a_job_window_is_kept_apart() {
        let r = run("w job a/SweepJob\nm a/R#x()V\nt cycle\nw unattributed\nm a/B#c()V");
        assert_eq!(
            r.jobs["a/SweepJob"].methods,
            BTreeSet::from(["a/R#x()V".to_string()])
        );
        assert_eq!(
            r.unattributed.methods,
            BTreeSet::from(["a/B#c()V".to_string()])
        );
    }

    #[test]
    fn a_change_to_what_a_job_ran_selects_its_specs_or_every_test_when_no_node_names_it() {
        let dir = tempfile::tempdir().unwrap();
        let before = classes(dir.path(), "one");
        let mut o = observation(&[("s.ts::a", &["x/A#b()V"], &[])], &[]);
        o.jobs.insert(
            "x/SweepJob".into(),
            Seen {
                methods: BTreeSet::from(["x/A#a()V".to_string()]),
                sql: BTreeSet::from(["t users".to_string()]),
            },
        );
        let methods = ["x/A#a()V".to_string(), "x/A#b()V".to_string()];
        o.fingerprints = fingerprints(&before, &methods).unwrap();
        let linked = BTreeMap::from([("x/A".to_string(), vec!["k.ts".to_string()])]);
        let own_class = Observation {
            unattributed: Seen {
                methods: BTreeSet::from(["x/A#a()V".to_string()]),
                sql: BTreeSet::new(),
            },
            ..observation(&[], &[])
        };
        let mut u = own_class;
        u.fingerprints = fingerprints(&before, &methods).unwrap();
        let s = u
            .select(&classes(dir.path(), "two"), u.migrations.clone(), &linked)
            .unwrap();
        assert!(!s.all, "{s:?}");
        assert_eq!(s.tests["k.ts::"], vec!["job x/A".to_string()]);
        classes(dir.path(), "one");
        let linked = BTreeMap::from([("x/SweepJob".to_string(), vec!["j.ts".to_string()])]);
        let changed = classes(dir.path(), "two");
        let s = o.select(&changed, o.migrations.clone(), &linked).unwrap();
        assert!(!s.all, "{s:?}");
        assert_eq!(s.tests["j.ts::"], vec!["job x/SweepJob".to_string()]);
        assert_eq!(s.jobs["x/SweepJob"], vec!["method x/A#a()V".to_string()]);
        // s.ts::a ran x/A#b()V of the same class, whose outline did not change.
        assert!(!s.tests.contains_key("s.ts::a"), "{s:?}");

        let mut migrations = o.migrations.clone();
        migrations.push((
            "V2__b.sql".into(),
            "2".into(),
            Some("ALTER TABLE users ADD COLUMN x int;".into()),
        ));
        let s = o.select(&before, migrations, &linked).unwrap();
        assert_eq!(s.specs, BTreeSet::from(["j.ts".to_string()]));

        let s = o
            .select(&changed, o.migrations.clone(), &BTreeMap::new())
            .unwrap();
        assert!(s.all);
        assert_eq!(
            s.unattributed,
            vec!["job x/SweepJob: method x/A#a()V".to_string()]
        );
    }

    #[test]
    fn a_change_to_what_ran_before_the_first_request_selects_the_smoke_tests_not_every_test() {
        let r = run("w start\nm x/A#a()V\nt *\nw unattributed\nm x/A#b()V\nw start\nT users");
        assert_eq!(r.start.methods, BTreeSet::from(["x/A#a()V".to_string()]));
        assert_eq!(
            r.start.sql,
            BTreeSet::from(["t *".to_string(), "T users".to_string()])
        );
        let mut o = observation(&[("s.ts::a", &[], &["T users"])], &[]);
        o.start = r.start;
        let mut migrations = o.migrations.clone();
        migrations.push((
            "V2__b.sql".into(),
            "2".into(),
            Some("ALTER TABLE exercise ADD COLUMN x int;".into()),
        ));
        let s = o.select(&[], migrations, &BTreeMap::new()).unwrap();
        assert!(!s.all && s.smoke, "{s:?}");
        assert_eq!(s.start, vec!["migrations".to_string()]);
        assert!(s.tests.is_empty(), "{s:?}");

        o.unattributed.sql.insert("t *".into());
        let mut migrations = o.migrations.clone();
        migrations.push(("V2__b.sql".into(), "2".into(), Some("DROP TABLE x;".into())));
        assert!(o.select(&[], migrations, &BTreeMap::new()).unwrap().all);
    }

    #[test]
    fn a_job_node_names_its_class_and_the_specs_linking_it() {
        let graph = r#"{"vars": {"B": "be:src/**/kotlin/com/acme"},
            "specs": {"a.spec.ts": ["job:sweep", "ep:x"], "b.spec.ts": ["ep:x"]},
            "nodes": {"job:sweep": {"files": ["$B/jobs/SweepJob.kt"]}, "ep:x": {"files": ["$B/x/**"]}}}"#;
        assert_eq!(
            job_specs(graph).unwrap(),
            BTreeMap::from([(
                "com/acme/jobs/SweepJob".to_string(),
                vec!["a.spec.ts".to_string()]
            )])
        );
        let glob = r#"{"nodes": {"job:all": {"files": ["be:src/main/kotlin/a/**"]}}}"#;
        assert!(job_specs(glob).is_err());
    }

    #[test]
    fn what_a_library_sent_alone_counts_for_no_test() {
        let sql = BTreeSet::from(["t ~users".to_string(), "T posts".to_string()]);
        let words: Vec<&str> = counted(&sql).map(|n| n.word).collect();
        assert_eq!(words, vec!["posts"]);
    }
}
