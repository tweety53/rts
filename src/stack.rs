//! What every language stack provides. Selection, recording, the state file and the output are
//! written once against these two traits, so they are the same for all stacks.
//!
//! A stack decides what a "unit" is: the smallest thing it can run alone and report on, such as
//! a JVM test class or a Go package.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;
use std::time::SystemTime;

use anyhow::Result;
use serde_json::Value;

use crate::hash::Digest;

/// The parts of a unit's key by name. The parts that differ from the last recorded ones are the
/// reason reported for a re-run, so names should say what changed (`reach`, `migrations`).
pub type Components = BTreeMap<&'static str, String>;

/// A snapshot of a project's test units and what each depends on.
pub trait Analysis {
    /// Stack name plus a rules version, e.g. `jvm-1`. It is part of every key, so results from
    /// another stack, or from older rules, never match.
    fn id(&self) -> &'static str;

    /// Every unit, in a stable order.
    fn units(&self) -> &[String];

    /// A short label for grouping units in the output, e.g. `pure`.
    fn kind(&self, unit: &str) -> &'static str;

    /// Hashes of everything that can change the unit's outcome, as far as it can be derived
    /// without running the unit.
    fn components(&self, unit: &str) -> Result<Components>;

    /// Whether the unit also depends on inputs that only running it reveals. The stack then
    /// reports what the unit used (`UnitResult::inputs`), and the unit is up to date only when
    /// those inputs still have the values they had then.
    fn observes(&self, _unit: &str) -> bool {
        false
    }

    /// Hashes of the current values of inputs a run saw the unit use. `shared` holds the inputs
    /// behind each of `UnitResult::shared`, in that order.
    fn observed(
        &self,
        _unit: &str,
        _inputs: &[String],
        _shared: &[&[String]],
    ) -> Result<Components> {
        Ok(Components::new())
    }

    /// For inputs that several units share: a name and a hash of what it is enough for one of
    /// them to check again. When the hash is one no unit has passed under, a single unit that
    /// shares the inputs is re-run, whatever its own key says, and the name is the reason
    /// reported. `None` when there is nothing of the kind.
    fn shared_check(&self, _inputs: &[String]) -> Result<Option<(&'static str, String)>> {
        Ok(None)
    }

    /// Stack-specific details about a unit, for `analyze --units`.
    fn facts(&self, _unit: &str) -> Value {
        Value::Null
    }
}

/// The key a unit's result is remembered under.
pub fn key(id: &str, parts: &Components) -> String {
    let mut digest = Digest::new();
    digest.field(id);
    for (name, value) in parts {
        digest.field(name).field(value);
    }
    digest.finish()
}

#[derive(Clone, Debug, PartialEq)]
pub struct UnitResult {
    pub passed: bool,
    pub seconds: f64,
    /// What the run saw the unit use, in the stack's own notation. `None` when the unit is not
    /// an observed one, or the run left no record for it.
    pub inputs: Option<Vec<String>>,
    /// Ids of inputs the unit used that other units used as well: something set up once and
    /// used by many, like a started application. `Execution::shared` holds what is behind
    /// each id, so that it is stored once and not with every unit.
    pub shared: Vec<String>,
}

/// What came out of running a set of units.
pub struct Execution {
    /// The test tool's exit code.
    pub exit: i32,
    /// The tool finished normally, so a unit without a result is one it never runs.
    pub complete: bool,
    pub results: HashMap<String, UnitResult>,
    /// The inputs behind every id in the results' `shared` lists.
    pub shared: HashMap<String, Vec<String>>,
}

/// A language stack: how to build, analyze, run and read results there.
pub trait Stack {
    /// Shown in every output object, e.g. `jvm`.
    fn name(&self) -> &'static str;

    /// Keeps results of different test tasks apart when `--scope` is not given.
    fn default_scope(&self) -> String;

    /// Brings build outputs up to date so the analysis sees the current code. Returns the build
    /// tool's exit code.
    fn prepare(&self) -> Result<i32>;

    fn analyze(&self) -> Result<Box<dyn Analysis>>;

    /// Runs exactly these units and collects their results. Those in `watch` are the observed
    /// ones: their results carry what the run saw them use.
    fn execute(&self, units: &[String], watch: &HashSet<String>) -> Result<Execution>;

    /// Reads results a test run left at `path`, ignoring anything written before `since`.
    fn read_results(
        &self,
        path: &Path,
        since: Option<SystemTime>,
    ) -> Result<HashMap<String, UnitResult>>;

    /// The lines that select one unit in the stack's own test filter (`select --out`). The first
    /// line is the unit itself.
    fn filter_lines(&self, unit: &str) -> Vec<String>;
}

#[cfg(test)]
pub mod testkit {
    //! A stack that lives in memory, to test everything that is not stack-specific.

    use std::cell::{Cell, RefCell};

    use super::*;

    #[derive(Clone, Default)]
    pub struct FakeAnalysis {
        units: Vec<String>,
        parts: HashMap<String, Components>,
        /// Set to make the stack an observing one: the current value of every input by name.
        pub world: Option<HashMap<String, String>>,
        /// Units that are not observed even then.
        pub derived_only: Vec<String>,
        /// Shared inputs have a check: the current values of `check <input>` in the world.
        pub checking: bool,
    }

    impl FakeAnalysis {
        pub fn unit(mut self, unit: &str, parts: &[(&'static str, &str)]) -> Self {
            self.units.push(unit.to_string());
            self.units.sort();
            self.parts.insert(
                unit.to_string(),
                parts.iter().map(|(n, v)| (*n, v.to_string())).collect(),
            );
            self
        }

        pub fn set(&mut self, unit: &str, part: &'static str, value: &str) {
            self.parts
                .get_mut(unit)
                .unwrap()
                .insert(part, value.to_string());
        }
    }

    impl Analysis for FakeAnalysis {
        fn id(&self) -> &'static str {
            "fake-1"
        }

        fn units(&self) -> &[String] {
            &self.units
        }

        fn kind(&self, _unit: &str) -> &'static str {
            "plain"
        }

        fn components(&self, unit: &str) -> Result<Components> {
            Ok(self.parts[unit].clone())
        }

        fn observes(&self, unit: &str) -> bool {
            self.world.is_some() && !self.derived_only.iter().any(|u| u == unit)
        }

        fn observed(
            &self,
            _unit: &str,
            inputs: &[String],
            shared: &[&[String]],
        ) -> Result<Components> {
            let world = self.world.as_ref().unwrap();
            let values = |inputs: &[String]| -> String {
                let values: Vec<&str> = inputs
                    .iter()
                    .map(|i| world.get(i).map_or("-", String::as_str))
                    .collect();
                values.join(",")
            };
            let mut parts = Components::from([("inputs", values(inputs))]);
            if !shared.is_empty() {
                let groups: Vec<String> = shared.iter().map(|inputs| values(inputs)).collect();
                parts.insert("shared", groups.join(";"));
            }
            Ok(parts)
        }

        fn shared_check(&self, inputs: &[String]) -> Result<Option<(&'static str, String)>> {
            if !self.checking {
                return Ok(None);
            }
            let world = self.world.as_ref().unwrap();
            let values: Vec<&str> = inputs
                .iter()
                .map(|i| world.get(&format!("check {i}")).map_or("-", String::as_str))
                .collect();
            Ok(Some(("check", values.join(","))))
        }
    }

    /// Runs units by looking their outcome up in a table; a unit missing from it has no result.
    #[derive(Default)]
    pub struct FakeStack {
        pub analysis: FakeAnalysis,
        pub outcomes: HashMap<String, bool>,
        /// What a run sees each unit use, when the stack observes.
        pub uses: HashMap<String, Vec<String>>,
        /// The ids of shared inputs a run sees each unit use.
        pub shares: HashMap<String, Vec<String>>,
        /// The inputs behind each of those ids.
        pub shared: HashMap<String, Vec<String>>,
        pub prepare_exit: i32,
        /// What `analyze` sees once `prepare` has run, when the build changes it.
        pub after_prepare: Option<FakeAnalysis>,
        /// How many times `prepare` ran.
        pub prepared: Cell<u32>,
        /// The units of every `execute` call.
        pub executed: RefCell<Vec<Vec<String>>>,
        /// The units every `execute` call was told to watch, sorted.
        pub watched: RefCell<Vec<Vec<String>>>,
    }

    impl Stack for FakeStack {
        fn name(&self) -> &'static str {
            "fake"
        }

        fn default_scope(&self) -> String {
            "default".to_string()
        }

        fn prepare(&self) -> Result<i32> {
            self.prepared.set(self.prepared.get() + 1);
            Ok(self.prepare_exit)
        }

        fn analyze(&self) -> Result<Box<dyn Analysis>> {
            let seen = match &self.after_prepare {
                Some(after) if self.prepared.get() > 0 => after,
                _ => &self.analysis,
            };
            Ok(Box::new(seen.clone()))
        }

        fn execute(&self, units: &[String], watch: &HashSet<String>) -> Result<Execution> {
            self.executed.borrow_mut().push(units.to_vec());
            let mut watched: Vec<String> = watch.iter().cloned().collect();
            watched.sort();
            self.watched.borrow_mut().push(watched);
            let results: HashMap<String, UnitResult> = units
                .iter()
                .filter_map(|u| {
                    Some((
                        u.clone(),
                        UnitResult {
                            passed: *self.outcomes.get(u)?,
                            seconds: 1.0,
                            inputs: self.uses.get(u).filter(|_| watch.contains(u)).cloned(),
                            shared: self.shares.get(u).cloned().unwrap_or_default(),
                        },
                    ))
                })
                .collect();
            let failed = results.values().any(|r| !r.passed);
            Ok(Execution {
                exit: failed as i32,
                complete: !failed,
                results,
                shared: self.shared.clone(),
            })
        }

        fn read_results(
            &self,
            _path: &Path,
            _since: Option<SystemTime>,
        ) -> Result<HashMap<String, UnitResult>> {
            Ok(HashMap::new())
        }

        fn filter_lines(&self, unit: &str) -> Vec<String> {
            vec![unit.to_string()]
        }
    }
}
