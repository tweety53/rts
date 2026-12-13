//! What is remembered between runs: for each unit, the keys it was last seen green under.
//! The format is the same for every stack.

use std::collections::BTreeMap;
use std::fs;
use std::io::ErrorKind;
use std::path::Path;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

/// Keys kept per unit. Older ones are dropped; returning to such a state re-runs the unit.
const MAX_KEYS: usize = 64;

/// Input lists kept per unit, one per version of its code.
const MAX_OBSERVED: usize = 4;

#[derive(Serialize, Deserialize, Default)]
pub struct State {
    /// Scope (usually the test task) -> unit -> what is known about it.
    #[serde(default)]
    pub scopes: BTreeMap<String, BTreeMap<String, UnitState>>,
}

#[derive(Serialize, Deserialize, Default)]
pub struct UnitState {
    /// Keys the class does not need to run under, oldest first.
    pub keys: Vec<Known>,
    /// The components behind the most recent key, to explain the next re-run.
    pub last: BTreeMap<String, String>,
    /// For stacks that learn inputs by running: what the unit was seen to use, oldest first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub observed: Vec<Observed>,
}

#[derive(Serialize, Deserialize)]
pub struct Observed {
    /// Key of the components derived without running: the version of the code that was run.
    pub base: String,
    pub inputs: Vec<String>,
}

#[derive(Serialize, Deserialize)]
pub struct Known {
    pub key: String,
    pub outcome: Outcome,
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "lowercase")]
pub enum Outcome {
    /// Ran and passed.
    Green,
    /// Was asked to run in a completed run and produced no results: not a test of this task.
    Absent,
    /// Declared up to date without running.
    Seed,
}

impl State {
    /// A missing file is an empty state.
    pub fn load(path: &Path) -> Result<State> {
        match fs::read(path) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .with_context(|| format!("parsing {}", path.display())),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(State::default()),
            Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
        }
    }

    /// Replaces the file in one step, so a reader never sees half of it.
    pub fn save(&self, path: &Path) -> Result<()> {
        if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
            fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        }
        let mut tmp = path.as_os_str().to_owned();
        tmp.push(format!(".{}.tmp", std::process::id()));
        fs::write(&tmp, serde_json::to_vec(self)?)
            .with_context(|| format!("writing {}", path.display()))?;
        fs::rename(&tmp, path).with_context(|| format!("replacing {}", path.display()))
    }

    pub fn unit(&self, scope: &str, unit: &str) -> Option<&UnitState> {
        self.scopes.get(scope)?.get(unit)
    }

    /// Remembers what a green run of the unit used.
    pub fn observe(&mut self, scope: &str, unit: &str, base: String, inputs: Vec<String>) {
        let entry = self
            .scopes
            .entry(scope.to_string())
            .or_default()
            .entry(unit.to_string())
            .or_default();
        entry.observed.retain(|o| o.base != base);
        entry.observed.push(Observed { base, inputs });
        if entry.observed.len() > MAX_OBSERVED {
            entry.observed.drain(..entry.observed.len() - MAX_OBSERVED);
        }
    }

    pub fn remember(
        &mut self,
        scope: &str,
        unit: &str,
        key: String,
        outcome: Outcome,
        last: BTreeMap<String, String>,
    ) {
        let entry = self
            .scopes
            .entry(scope.to_string())
            .or_default()
            .entry(unit.to_string())
            .or_default();
        entry.keys.retain(|k| k.key != key);
        entry.keys.push(Known { key, outcome });
        if entry.keys.len() > MAX_KEYS {
            entry.keys.drain(..entry.keys.len() - MAX_KEYS);
        }
        entry.last = last;
    }
}

impl UnitState {
    pub fn knows(&self, key: &str) -> bool {
        self.keys.iter().any(|k| k.key == key)
    }

    /// What the unit was seen to use when the code with this base key last ran green.
    pub fn inputs(&self, base: &str) -> Option<&[String]> {
        let observed = self.observed.iter().find(|o| o.base == base)?;
        Some(&observed.inputs)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn survives_a_round_trip_and_starts_empty() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested/state.json");
        assert!(State::load(&path).unwrap().scopes.is_empty());

        let mut state = State::default();
        state.remember(
            ":app:test",
            "a/T",
            "k1".into(),
            Outcome::Green,
            BTreeMap::from([("reach".into(), "h".into())]),
        );
        state.save(&path).unwrap();

        let loaded = State::load(&path).unwrap();
        let test = loaded.unit(":app:test", "a/T").unwrap();
        assert!(test.knows("k1"));
        assert_eq!(test.keys[0].outcome, Outcome::Green);
        assert_eq!(test.last["reach"], "h");
        assert!(loaded.unit(":app:smokeTest", "a/T").is_none());
    }

    #[test]
    fn keeps_a_bounded_number_of_keys() {
        let mut state = State::default();
        for i in 0..MAX_KEYS + 5 {
            state.remember("", "a/T", format!("k{i}"), Outcome::Green, BTreeMap::new());
        }
        let test = state.unit("", "a/T").unwrap();
        assert_eq!(test.keys.len(), MAX_KEYS);
        assert!(!test.knows("k0"));
        assert!(test.knows(&format!("k{}", MAX_KEYS + 4)));
    }
}
