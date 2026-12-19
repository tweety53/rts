//! The JVM stack: Gradle modules in Kotlin or Java.
//!
//! A unit is a top-level test class, named as Gradle names it (`com.acme.FooTest`). Its
//! dependencies come from compiled bytecode; see `model` for the rules. A test class that
//! starts the whole application is also watched running, and one with a container of its own
//! for the SQL it sends: see `windows`.

pub mod backend;
mod classfile;
mod gradle;
mod junit;
mod members;
mod model;
mod settings;
mod sql;
mod windows;

/// Builds compiled projects for tests outside this module.
#[cfg(test)]
pub mod testkit {
    pub use super::classfile::testkit::class;
    pub use super::model::testkit::Project;
}

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use anyhow::{Context, Result};
use clap::Args;

use crate::hash::Hashes;
use crate::scratch::Scratch;
use crate::stack::{Analysis, Execution, Stack, UnitResult};
use gradle::Gradle;
use model::{Layout, Model, SourceSet};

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
    /// The units of the last analysis that are watched for their SQL alone.
    sql_only: RefCell<HashSet<String>>,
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
            sql_only: RefCell::default(),
        })
    }

    fn task(&self) -> Result<&str> {
        self.task
            .as_deref()
            .context("the jvm stack needs --task here, e.g. --task :app:smokeTest")
    }

    /// The module as the task sees it, when a task is named.
    fn layout(&self) -> Result<Layout> {
        Ok(match &self.task {
            Some(task) => self.layout.clone().for_task(gradle::split_task(task)?.1),
            None => self.layout.clone(),
        })
    }

    fn gradle(&self) -> Gradle<'_> {
        Gradle {
            root: &self.layout.root,
            extra_args: &self.gradle_args,
        }
    }

    /// The directories of the module's main classes: the ones a watched run reports on.
    fn main_class_dirs(&self) -> Vec<PathBuf> {
        self.layout
            .class_dirs()
            .into_iter()
            .filter(|(set, _)| *set == SourceSet::Main)
            .map(|(_, dir)| dir)
            .collect()
    }
}

impl Stack for Jvm {
    fn name(&self) -> &'static str {
        "jvm"
    }

    fn default_scope(&self) -> String {
        self.task.clone().unwrap_or_default()
    }

    /// Compiles, and has Gradle write down what the build gives the task. That file stands
    /// for the build files it was written from, so it is marked with their hash once Gradle
    /// has finished.
    fn prepare(&self) -> Result<i32> {
        let task = self.task()?;
        let layout = self.layout()?;
        let places = layout.told();
        if let Some((told, from)) = &places {
            for stale in [told, from] {
                let _ = fs::remove_file(stale);
            }
        }
        let build_files = layout.build_files(&Hashes::default())?;
        let code = self
            .gradle()
            .compile(task, self.layout.target.as_deref(), &Scratch::new()?)?;
        if code == 0
            && let Some((told, from)) = &places
            && told.is_file()
        {
            fs::write(from, build_files).with_context(|| format!("writing {}", from.display()))?;
        }
        Ok(code)
    }

    fn analyze(&self) -> Result<Box<dyn Analysis>> {
        let model = Model::load(self.layout()?)?;
        *self.sql_only.borrow_mut() = model
            .units()
            .iter()
            .filter(|unit| model.kind(unit) == model::SQL_WATCHED)
            .cloned()
            .collect();
        Ok(Box::new(model))
    }

    /// One Gradle invocation of the task, narrowed to these units. When some are watched, the
    /// whole invocation is: every test class of a JVM gets its own windows, so the others
    /// running beside them takes nothing away.
    fn execute(&self, units: &[String], watch: &HashSet<String>) -> Result<Execution> {
        let task = self.task()?;
        let (_, task_name) = gradle::split_task(task)?;
        let home = self.layout.module.join("build").join(windows::HOME);
        if !watch.is_empty() {
            let dirs = self.main_class_dirs();
            let dirs: Vec<&Path> = dirs.iter().map(PathBuf::as_path).collect();
            windows::prepare(&home, &self.layout.root, &dirs)?;
        }
        let filter: String = units
            .iter()
            .flat_map(|u| self.filter_lines(u))
            .map(|line| line + "\n")
            .collect();
        let scratch = Scratch::new()?;
        let started = SystemTime::now();
        let exit = self
            .gradle()
            .test(task, &filter, !watch.is_empty(), &scratch)?;
        // Gradle clears the task's reports when it starts, so these are this run's.
        let reports = self
            .layout
            .module
            .join("build/test-results")
            .join(task_name);
        let mut execution = Execution {
            exit,
            complete: exit == 0,
            results: junit::read(&reports, Some(started))?,
            shared: HashMap::new(),
        };
        if !watch.is_empty() {
            let mut seen = windows::read(&home.join("windows"))?;
            for unit in watch {
                let (Some(result), Some((mut inputs, mut starts))) =
                    (execution.results.get_mut(unit), seen.classes.remove(unit))
                else {
                    continue;
                };
                if self.sql_only.borrow().contains(unit) {
                    (inputs, starts) = windows::sql_only(inputs, starts);
                } else if !windows::saw_code(&inputs, &starts, &seen.starts) {
                    continue;
                }
                for start in &starts {
                    if let Some(methods) = seen.starts.get(start) {
                        execution.shared.insert(start.clone(), methods.clone());
                    }
                }
                result.inputs = Some(inputs);
                result.shared = starts;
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
