//! What is remembered between runs: for each unit, the keys it was last seen green under.
//! The format is the same for every stack.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs::{self, File};
use std::io::ErrorKind;
use std::path::Path;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

/// Keys kept per unit. Older ones are dropped; returning to such a state re-runs the unit.
const MAX_KEYS: usize = 64;

/// Input lists kept per unit: those of its last green runs that differ.
const MAX_OBSERVED: usize = 4;

/// Checks remembered for one set of shared inputs.
const MAX_CHECKED: usize = 16;

/// `I` is what an input is held as: its text in memory, and in the file a number into `strings`
/// (see [`OnDisk`]), since the units of a project use the same inputs by the thousand.
#[derive(Serialize, Deserialize, Default)]
pub struct State<I = String> {
    /// In the file only: the text of every input, once.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    strings: Vec<String>,
    /// Scope (usually the test task) -> unit -> what is known about it.
    #[serde(default = "BTreeMap::new")]
    pub scopes: BTreeMap<String, BTreeMap<String, UnitState<I>>>,
    /// Scope -> id -> inputs that several units of the scope used, stored once.
    #[serde(default = "BTreeMap::new", skip_serializing_if = "BTreeMap::is_empty")]
    pub shared: BTreeMap<String, BTreeMap<String, Shared<I>>>,
}

/// An input in the file: its place in `strings`, or, as older files have it, its text.
#[derive(Serialize, Deserialize)]
#[serde(untagged)]
enum OnDisk {
    At(u32),
    Text(String),
}

#[derive(Serialize, Deserialize, Default)]
pub struct Shared<I = String> {
    pub inputs: Vec<I>,
    /// The id of the earliest of the inputs this one took the place of, for a unit whose own
    /// code had not changed: all of one line are the same thing, seen at different times.
    /// Empty for the first of a line.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub line: String,
    /// The checks (see `Analysis::shared_check`) some unit using these inputs passed under,
    /// oldest first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub checked: Vec<String>,
}

#[derive(Serialize, Deserialize, Default)]
pub struct UnitState<I = String> {
    /// Keys the class does not need to run under, oldest first.
    pub keys: Vec<Known>,
    /// The components behind the most recent key, to explain the next re-run.
    pub last: BTreeMap<String, String>,
    /// For stacks that learn inputs by running: what the unit was seen to use, oldest first.
    #[serde(default = "Vec::new", skip_serializing_if = "Vec::is_empty")]
    pub observed: Vec<Observed<I>>,
}

#[derive(Serialize, Deserialize)]
pub struct Observed<I = String> {
    /// Key of the components derived without running: the version of the code that was run.
    pub base: String,
    pub inputs: Vec<I>,
    /// Ids of the shared inputs the unit used besides.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub shared: Vec<String>,
}

#[derive(Serialize, Deserialize, Clone)]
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

impl<I> State<I> {
    /// The same state with every input held another way.
    fn with_inputs<J>(&self, mut held: impl FnMut(&I) -> Result<J>) -> Result<State<J>> {
        let mut all = |inputs: &[I]| inputs.iter().map(&mut held).collect::<Result<Vec<J>>>();
        let mut scopes = BTreeMap::new();
        for (scope, units) in &self.scopes {
            let mut to: BTreeMap<String, UnitState<J>> = BTreeMap::new();
            for (unit, known) in units {
                let mut observed = Vec::with_capacity(known.observed.len());
                for seen in &known.observed {
                    observed.push(Observed {
                        base: seen.base.clone(),
                        inputs: all(&seen.inputs)?,
                        shared: seen.shared.clone(),
                    });
                }
                to.insert(
                    unit.clone(),
                    UnitState {
                        keys: known.keys.clone(),
                        last: known.last.clone(),
                        observed,
                    },
                );
            }
            scopes.insert(scope.clone(), to);
        }
        let mut shared = BTreeMap::new();
        for (scope, ids) in &self.shared {
            let mut to: BTreeMap<String, Shared<J>> = BTreeMap::new();
            for (id, of) in ids {
                to.insert(
                    id.clone(),
                    Shared {
                        inputs: all(&of.inputs)?,
                        line: of.line.clone(),
                        checked: of.checked.clone(),
                    },
                );
            }
            shared.insert(scope.clone(), to);
        }
        Ok(State {
            strings: Vec::new(),
            scopes,
            shared,
        })
    }

    fn inputs(&self) -> impl Iterator<Item = &I> {
        let of_units = self
            .scopes
            .values()
            .flat_map(BTreeMap::values)
            .flat_map(|unit| &unit.observed)
            .flat_map(|seen| &seen.inputs);
        let shared = self
            .shared
            .values()
            .flat_map(BTreeMap::values)
            .flat_map(|shared| &shared.inputs);
        of_units.chain(shared)
    }
}

impl State {
    /// A missing file is an empty state.
    pub fn load(path: &Path) -> Result<State> {
        let parsed: Result<State<OnDisk>> = match fs::read(path) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .with_context(|| format!("parsing {}", path.display())),
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(State::default()),
            Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
        };
        let file = parsed?;
        file.with_inputs(|input| match input {
            OnDisk::Text(text) => Ok(text.clone()),
            OnDisk::At(at) => match file.strings.get(*at as usize) {
                Some(text) => Ok(text.clone()),
                None => bail!("{} points at an input it does not hold", path.display()),
            },
        })
    }

    /// Replaces the file in one step, so a reader never sees half of it. Call it through
    /// [`State::update`], or a run recording at the same time can be lost.
    fn save(&self, path: &Path) -> Result<()> {
        create_parent(path)?;
        let strings: BTreeSet<&str> = self.inputs().map(String::as_str).collect();
        let at: HashMap<&str, u32> = strings.iter().copied().zip(0..).collect();
        let mut file = self.with_inputs(|input| Ok(OnDisk::At(at[input.as_str()])))?;
        file.strings = strings.into_iter().map(str::to_string).collect();
        let mut tmp = path.as_os_str().to_owned();
        tmp.push(format!(".{}.tmp", std::process::id()));
        fs::write(&tmp, serde_json::to_vec(&file)?)
            .with_context(|| format!("writing {}", path.display()))?;
        fs::rename(&tmp, path).with_context(|| format!("replacing {}", path.display()))
    }

    /// Loads the file, applies `change` and saves it, as one step no other run can get into.
    ///
    /// Runs in several worktrees share the file and finish at any moment. Without the lock two
    /// of them could load the same content, and the one saving last would drop what the other
    /// recorded. The lock is held on a file of its own beside the state, since the state file
    /// itself is replaced on every save; it is never removed, so that every run locks the same
    /// one. Readers need no lock: a save replaces the file in one step.
    pub fn update<T>(path: &Path, change: impl FnOnce(&mut State) -> Result<T>) -> Result<T> {
        create_parent(path)?;
        let mut lock_path = path.as_os_str().to_owned();
        lock_path.push(".lock");
        let lock = File::create(&lock_path)
            .with_context(|| format!("creating {}", Path::new(&lock_path).display()))?;
        lock.lock()
            .with_context(|| format!("locking {}", Path::new(&lock_path).display()))?;

        let mut state = State::load(path)?;
        let changed = change(&mut state)?;
        state.save(path)?;
        Ok(changed)
    }

    pub fn unit(&self, scope: &str, unit: &str) -> Option<&UnitState> {
        self.scopes.get(scope)?.get(unit)
    }

    /// Remembers what a green run of the unit used.
    pub fn observe(
        &mut self,
        scope: &str,
        unit: &str,
        base: String,
        inputs: Vec<String>,
        shared: Vec<String>,
    ) {
        let entry = self
            .scopes
            .entry(scope.to_string())
            .or_default()
            .entry(unit.to_string())
            .or_default();
        entry
            .observed
            .retain(|o| o.base != base || o.inputs != inputs || o.shared != shared);
        entry.observed.push(Observed {
            base,
            inputs,
            shared,
        });
        if entry.observed.len() > MAX_OBSERVED {
            entry.observed.drain(..entry.observed.len() - MAX_OBSERVED);
        }
    }

    /// Forgets that the unit ever produced no result: it has produced one now.
    pub fn forget_absence(&mut self, scope: &str, unit: &str) {
        if let Some(entry) = self.scopes.get_mut(scope).and_then(|s| s.get_mut(unit)) {
            entry.keys.retain(|k| k.outcome != Outcome::Absent);
        }
    }

    /// Stores inputs that several units share, keeping the checks already passed under them.
    /// New ones join the line of those they come `after`.
    pub fn share(&mut self, scope: &str, id: &str, inputs: Vec<String>, after: Option<&str>) {
        let line = after.map(|after| self.line(scope, after).to_string());
        let shared = self.shared.entry(scope.to_string()).or_default();
        let new = !shared.contains_key(id);
        let entry = shared.entry(id.to_string()).or_default();
        entry.inputs = inputs;
        if let Some(line) = line.filter(|line| new && line != id) {
            entry.line = line;
        }
    }

    /// The line the shared inputs belong to: their own id when they are the first of it.
    pub fn line<'a>(&'a self, scope: &str, id: &'a str) -> &'a str {
        match self.shared(scope, id) {
            Some(shared) if !shared.line.is_empty() => &shared.line,
            _ => id,
        }
    }

    /// The ids of the shared inputs on these lines.
    pub fn on_lines(&self, scope: &str, lines: &HashSet<String>) -> Vec<String> {
        self.shared
            .get(scope)
            .into_iter()
            .flatten()
            .filter(|(id, _)| lines.contains(self.line(scope, id)))
            .map(|(id, _)| id.clone())
            .collect()
    }

    pub fn shared(&self, scope: &str, id: &str) -> Option<&Shared> {
        self.shared.get(scope)?.get(id)
    }

    /// The inputs behind each id, or `None` when one of them is not stored.
    pub fn shared_inputs(&self, scope: &str, ids: &[String]) -> Option<Vec<&[String]>> {
        ids.iter()
            .map(|id| Some(self.shared(scope, id)?.inputs.as_slice()))
            .collect()
    }

    /// Remembers that a unit using these shared inputs passed under this check.
    pub fn checked(&mut self, scope: &str, id: &str, check: String) {
        let Some(shared) = self.shared.get_mut(scope).and_then(|s| s.get_mut(id)) else {
            return;
        };
        shared.checked.retain(|c| *c != check);
        shared.checked.push(check);
        if shared.checked.len() > MAX_CHECKED {
            shared.checked.drain(..shared.checked.len() - MAX_CHECKED);
        }
    }

    /// Drops the shared inputs no unit of the scope refers to any more.
    pub fn prune_shared(&mut self, scope: &str) {
        let Some(shared) = self.shared.get_mut(scope) else {
            return;
        };
        let units = self.scopes.get(scope);
        shared.retain(|id, _| {
            units.is_some_and(|units| {
                units
                    .values()
                    .flat_map(|unit| &unit.observed)
                    .any(|seen| seen.shared.contains(id))
            })
        });
        if shared.is_empty() {
            self.shared.remove(scope);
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

fn create_parent(path: &Path) -> Result<()> {
    match path.parent().filter(|d| !d.as_os_str().is_empty()) {
        Some(dir) => fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display())),
        None => Ok(()),
    }
}

impl UnitState {
    pub fn knows(&self, key: &str) -> bool {
        self.keys.iter().any(|k| k.key == key)
    }

    /// What the unit was seen to use in the green runs of the code with this base key, latest
    /// first.
    pub fn seen(&self, base: &str) -> Vec<&Observed> {
        let of_base = self.observed.iter().rev().filter(|o| o.base == base);
        of_base.collect()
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
    fn what_units_share_survives_a_round_trip_with_the_checks_passed_under_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        let mut state = State::default();
        state.observe("s", "a", "base".into(), vec!["x".into()], vec!["g".into()]);
        state.share("s", "g", vec!["y".into()], None);
        state.checked("s", "g", "c1".into());
        // Storing the same inputs again keeps the checks.
        state.share("s", "g", vec!["y".into()], None);
        state.checked("s", "gone", "c1".into());
        state.save(&path).unwrap();

        let loaded = State::load(&path).unwrap();
        let seen = loaded.unit("s", "a").unwrap().seen("base")[0];
        assert_eq!(
            (&seen.inputs, &seen.shared),
            (&vec!["x".to_string()], &vec!["g".to_string()])
        );
        let shared = loaded.shared("s", "g").unwrap();
        assert_eq!(
            (&shared.inputs, &shared.checked),
            (&vec!["y".to_string()], &vec!["c1".to_string()])
        );
        assert!(loaded.shared("s", "gone").is_none() && loaded.shared("other", "g").is_none());
        let ids = ["g".to_string(), "gone".to_string()];
        assert_eq!(loaded.shared_inputs("s", &ids[..1]).unwrap().len(), 1);
        assert!(loaded.shared_inputs("s", &ids).is_none());
    }

    /// Units that run the same code use the same inputs by the thousand: the file holds the
    /// text of each once.
    #[test]
    fn an_input_many_units_used_is_written_once() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        let input = "m app/Service#run()V".to_string();
        let mut state = State::default();
        for unit in ["a", "b"] {
            state.observe(
                "s",
                unit,
                "base".into(),
                vec![input.clone()],
                vec!["g".into()],
            );
        }
        state.share(
            "s",
            "g",
            vec![input.clone(), "m app/Config#bean()V".into()],
            None,
        );
        state.save(&path).unwrap();

        let text = fs::read_to_string(&path).unwrap();
        assert_eq!(text.matches(input.as_str()).count(), 1);
        let loaded = State::load(&path).unwrap();
        for unit in ["a", "b"] {
            assert_eq!(
                loaded.unit("s", unit).unwrap().observed[0].inputs,
                [input.as_str()]
            );
        }
        assert_eq!(
            loaded.shared("s", "g").unwrap().inputs,
            [input.as_str(), "m app/Config#bean()V"]
        );
    }

    #[test]
    fn a_file_with_every_input_written_out_is_still_read() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        fs::write(
            &path,
            r#"{"scopes":{"s":{"a":{"keys":[{"key":"k","outcome":"green"}],"last":{},
                "observed":[{"base":"b","inputs":["x","y"]}]}}}}"#,
        )
        .unwrap();

        let loaded = State::load(&path).unwrap();

        assert_eq!(
            loaded.unit("s", "a").unwrap().observed[0].inputs,
            ["x", "y"]
        );
    }

    #[test]
    fn a_file_pointing_at_an_input_it_does_not_hold_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        fs::write(
            &path,
            r#"{"strings":["x"],"scopes":{"s":{"a":{"keys":[],"last":{},
                "observed":[{"base":"b","inputs":[0,1]}]}}}}"#,
        )
        .unwrap();

        assert!(State::load(&path).is_err());
    }

    #[test]
    fn keeps_a_bounded_number_of_checks() {
        let mut state = State::default();
        state.share("s", "g", Vec::new(), None);
        for i in 0..MAX_CHECKED + 5 {
            state.checked("s", "g", format!("c{i}"));
        }
        state.checked("s", "g", "c7".into());

        let checked = &state.shared("s", "g").unwrap().checked;
        assert_eq!(checked.len(), MAX_CHECKED);
        assert_eq!(checked.last().unwrap(), "c7");
        assert!(!checked.contains(&"c0".to_string()));
    }

    /// Several worktrees share one file and finish at any moment: no run may lose another's
    /// results.
    #[test]
    fn runs_that_record_at_the_same_time_keep_each_others_results() {
        const RUNS: usize = 8;
        const UNITS: usize = 25;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");

        std::thread::scope(|threads| {
            for run in 0..RUNS {
                let path = &path;
                threads.spawn(move || {
                    for unit in 0..UNITS {
                        State::update(path, |state| {
                            state.remember(
                                "",
                                &format!("run{run}/T{unit}"),
                                "k".into(),
                                Outcome::Green,
                                BTreeMap::new(),
                            );
                            Ok(())
                        })
                        .unwrap();
                    }
                });
            }
        });

        let state = State::load(&path).unwrap();
        assert_eq!(state.scopes[""].len(), RUNS * UNITS);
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
