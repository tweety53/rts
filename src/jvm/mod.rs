//! The JVM stack: Gradle modules in Kotlin or Java.
//!
//! A unit is a top-level test class, named as Gradle names it (`com.acme.FooTest`). Its
//! dependencies come from compiled bytecode; see `model` for the rules. A test class that
//! starts the whole application is also watched running: see `classload`.

mod classfile;
mod classload;
mod gradle;
mod junit;
mod model;

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use anyhow::{Context, Result};
use clap::Args;

use crate::scratch::Scratch;
use crate::stack::{Analysis, Execution, Stack, UnitResult};
use gradle::Gradle;
use model::{Layout, Model};

#[derive(Args)]
pub struct Target {
    /// Repository root (where gradlew lives).
    #[arg(long, default_value = ".", global = true)]
    root: PathBuf,
    /// Gradle module directory, relative to the root.
    #[arg(long, default_value = ".", global = true)]
    module: PathBuf,
    /// For a Kotlin Multiplatform module: the target whose tests run on a JVM, e.g. desktop.
    #[arg(long = "kotlin-target", global = true)]
    kotlin_target: Option<String>,
    /// Full path of the test task, e.g. :app:smokeTest. Needed by `run`; also the default scope.
    #[arg(long, global = true)]
    task: Option<String>,
    /// An extra argument for every Gradle invocation; repeat for more (--gradle-arg=--offline).
    #[arg(long = "gradle-arg", global = true, allow_hyphen_values = true)]
    gradle_args: Vec<String>,
}

pub struct Jvm {
    layout: Layout,
    task: Option<String>,
    gradle_args: Vec<String>,
}

impl Jvm {
    pub fn new(target: Target) -> Result<Jvm> {
        Ok(Jvm {
            layout: Layout::new(
                &target.root,
                &target.module,
                target.kotlin_target.as_deref(),
            )?,
            task: target.task,
            gradle_args: target.gradle_args,
        })
    }

    fn task(&self) -> Result<&str> {
        self.task
            .as_deref()
            .context("the jvm stack needs --task here, e.g. --task :app:smokeTest")
    }

    fn gradle(&self) -> Gradle<'_> {
        Gradle {
            root: &self.layout.root,
            extra_args: &self.gradle_args,
        }
    }

    /// One Gradle invocation of the task, narrowed to these units. Gradle clears the task's
    /// reports when it starts, so they are read before the next one.
    fn round(
        &self,
        units: &[String],
        jvm_arg: Option<&str>,
        scratch: &Scratch,
        execution: &mut Execution,
    ) -> Result<()> {
        let task = self.task()?;
        let (_, task_name) = gradle::split_task(task)?;
        let filter: String = units
            .iter()
            .flat_map(|u| self.filter_lines(u))
            .map(|line| line + "\n")
            .collect();
        let started = SystemTime::now();
        let exit = self.gradle().test(task, &filter, jvm_arg, scratch)?;
        let reports = self
            .layout
            .module
            .join("build/test-results")
            .join(task_name);
        execution
            .results
            .extend(junit::read(&reports, Some(started))?);
        execution.complete &= exit == 0;
        if execution.exit == 0 {
            execution.exit = exit;
        }
        Ok(())
    }
}

impl Stack for Jvm {
    fn name(&self) -> &'static str {
        "jvm"
    }

    fn default_scope(&self) -> String {
        self.task.clone().unwrap_or_default()
    }

    fn prepare(&self) -> Result<i32> {
        self.gradle()
            .compile(self.task()?, self.layout.target.as_deref())
    }

    fn analyze(&self) -> Result<Box<dyn Analysis>> {
        Ok(Box::new(Model::load(self.layout.clone())?))
    }

    fn execute(&self, units: &[String], watch: &HashSet<String>) -> Result<Execution> {
        let (watched, plain): (Vec<String>, Vec<String>) =
            units.iter().cloned().partition(|u| watch.contains(u));
        let scratch = Scratch::new()?;
        let mut execution = Execution {
            exit: 0,
            complete: true,
            results: HashMap::new(),
        };
        if !plain.is_empty() {
            self.round(&plain, None, &scratch, &mut execution)?;
        }
        if !watched.is_empty() {
            // In JVMs of their own: a JVM loads a class once, so a class some other test had
            // already loaded would be missing from what these were seen to load.
            let logs = scratch.path().join("loaded");
            fs::create_dir_all(&logs).with_context(|| format!("creating {}", logs.display()))?;
            let jvm_arg = classload::jvm_arg(&logs);
            self.round(&watched, Some(&jvm_arg), &scratch, &mut execution)?;
            // They ran together, so what was loaded cannot be told apart between them: each
            // is taken to have used all of it. Every one of them loads at least itself, so
            // an empty list means the log is unusable, and nothing is vouched for.
            let loaded: Vec<String> = classload::project_classes(&logs, &self.layout.root)?
                .iter()
                .map(|class| format!("{} {class}", classload::CLASS))
                .collect();
            if !loaded.is_empty() {
                for unit in &watched {
                    if let Some(result) = execution.results.get_mut(unit) {
                        result.inputs = Some(loaded.clone());
                    }
                }
            }
        }
        Ok(execution)
    }

    /// `path` is a directory of JUnit XML reports, e.g. `build/test-results/test`.
    fn read_results(
        &self,
        path: &Path,
        since: Option<SystemTime>,
    ) -> Result<HashMap<String, UnitResult>> {
        junit::read(path, since)
    }

    /// Gradle test-filter patterns: the class and its nested classes.
    fn filter_lines(&self, unit: &str) -> Vec<String> {
        vec![unit.to_string(), format!("{unit}$*")]
    }
}
