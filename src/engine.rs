//! Deciding which units must run and remembering the ones that passed. Nothing here knows
//! about a particular language.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;

use anyhow::{Result, bail};
use serde_json::Value;

use crate::report;
use crate::stack::{self, Analysis, Stack, UnitResult};
use crate::state::{Outcome, State};

/// A unit with no remembered result for its current key.
pub struct Stale {
    pub unit: String,
    pub kind: &'static str,
    /// The key components that changed since the unit was last recorded, or `new`.
    pub why: Vec<String>,
    /// The unit produced no result the last time it was asked to run in a completed run: a
    /// helper or a test the task excludes. It is asked again, cheaply.
    pub absent_before: bool,
}

pub fn select(analysis: &dyn Analysis, state: &State, scope: &str) -> Result<Vec<Stale>> {
    let mut stale = Vec::new();
    // Shared inputs: the up-to-date units using each, in order, and the ids a stale unit used.
    let mut fresh: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    let mut shares: HashMap<&str, &[String]> = HashMap::new();
    let mut rerun: HashSet<&str> = HashSet::new();
    for unit in analysis.units() {
        let mut parts = analysis.components(unit)?;
        let known = state.unit(scope, unit);
        // An observed unit can only be vouched for when it was watched running this code: the
        // inputs seen then are checked now.
        let mut watched = true;
        // What the unit shared when this code of its own was last watched.
        let mut shared: &[String] = &[];
        if analysis.observes(unit) {
            let derived = parts.clone();
            let base = stack::key(analysis.id(), &derived);
            watched = false;
            // Each green run of this code stands for itself: the unit is up to date when what
            // any of them used is unchanged. The latest one explains a re-run.
            for (nth, seen) in known.into_iter().flat_map(|k| k.seen(&base)).enumerate() {
                if nth == 0 {
                    shared = &seen.shared;
                }
                let Some(groups) = state.shared_inputs(scope, &seen.shared) else {
                    continue;
                };
                let mut with = derived.clone();
                with.extend(analysis.observed(unit, &seen.inputs, &groups)?);
                let hit = known.is_some_and(|k| k.knows(&stack::key(analysis.id(), &with)));
                if hit || !watched {
                    (parts, watched) = (with, true);
                }
                if hit {
                    shared = &seen.shared;
                    break;
                }
            }
        }
        if watched && known.is_some_and(|k| k.knows(&stack::key(analysis.id(), &parts))) {
            for id in shared {
                fresh.entry(id).or_default().push(unit);
            }
            shares.insert(unit, shared);
            continue;
        }
        // By running again as the code it was, the unit sets the same thing up again. One
        // whose own code changed may set up something else.
        rerun.extend(shared.iter().map(String::as_str));
        let why = match known {
            None => vec!["new".to_string()],
            Some(k) => {
                let mut why: Vec<String> = parts
                    .iter()
                    .filter(|(name, value)| k.last.get(**name) != Some(*value))
                    .map(|(name, _)| name.to_string())
                    .collect();
                if watched {
                    why.extend(
                        k.last
                            .keys()
                            .filter(|name| !parts.contains_key(name.as_str()))
                            .cloned(),
                    );
                }
                if why.is_empty() {
                    why.push("unrecorded".to_string());
                }
                why
            }
        };
        stale.push(Stale {
            unit: unit.clone(),
            kind: analysis.kind(unit),
            why,
            absent_before: known
                .and_then(|k| k.keys.last())
                .is_some_and(|k| k.outcome == Outcome::Absent),
        });
    }

    // What units share is set up once for all of them, so one of them running is enough to
    // see that it still can be: where none is stale already, the first one is run. That holds
    // along a line: the ids on it are one thing as units found it at different times.
    let mut covered: HashSet<&str> = rerun.iter().map(|id| state.line(scope, id)).collect();
    for (id, units) in fresh {
        if covered.contains(state.line(scope, id)) {
            continue;
        }
        let Some(shared) = state.shared(scope, id) else {
            continue;
        };
        let Some((name, check)) = analysis.shared_check(&shared.inputs)? else {
            continue;
        };
        if shared.checked.contains(&check) {
            continue;
        }
        let unit = units[0];
        covered.extend(shares[unit].iter().map(|id| state.line(scope, id)));
        stale.push(Stale {
            unit: unit.to_string(),
            kind: analysis.kind(unit),
            why: vec![name.to_string()],
            absent_before: false,
        });
    }
    stale.sort_by(|a, b| a.unit.cmp(&b.unit));
    Ok(stale)
}

/// The stale units as lines of the stack's own test filter.
pub fn filter(stack: &dyn Stack, stale: &[Stale]) -> String {
    stale
        .iter()
        .flat_map(|s| stack.filter_lines(&s.unit))
        .map(|line| line + "\n")
        .collect()
}

/// The units named in a filter file; lines that are not a unit (wildcards, blanks) are skipped.
pub fn filter_units(analysis: &dyn Analysis, text: &str) -> HashSet<String> {
    let units: HashSet<&str> = analysis.units().iter().map(String::as_str).collect();
    text.lines()
        .map(str::trim)
        .filter(|l| units.contains(l))
        .map(str::to_string)
        .collect()
}

#[derive(Default)]
pub struct Recorded {
    pub green: usize,
    pub failing: Vec<String>,
    /// Asked to run, produced no result in a completed run.
    pub absent: usize,
    /// Asked to run, no result, and the run did not complete: still stale.
    pub unknown: usize,
    pub seconds: f64,
}

/// Remembers the outcome of a test run under the keys of the current analysis.
///
/// `asked` limits recording to the units the run was told to run; `None` means all of them.
/// `complete` says the test tool finished normally, so a unit without a result is one it never
/// runs (a helper, a test the task excludes) and need not be asked again.
pub fn record(
    analysis: &dyn Analysis,
    state: &mut State,
    scope: &str,
    results: &HashMap<String, UnitResult>,
    shared: &HashMap<String, Vec<String>>,
    asked: Option<&HashSet<String>>,
    complete: bool,
) -> Result<Recorded> {
    let mut recorded = Recorded::default();
    for unit in analysis.units() {
        if asked.is_some_and(|a| !a.contains(unit)) {
            continue;
        }
        let result = results.get(unit);
        recorded.seconds += result.map_or(0.0, |r| r.seconds);
        let (outcome, seen) = match result {
            Some(result) if !result.passed => {
                recorded.failing.push(unit.clone());
                continue;
            }
            // Green, but nobody watched what it used: it cannot be vouched for later. If that
            // was because it used to produce no result, the next run watches it.
            Some(result) if analysis.observes(unit) && result.inputs.is_none() => {
                state.forget_absence(scope, unit);
                recorded.unknown += 1;
                continue;
            }
            Some(result) => {
                recorded.green += 1;
                (Outcome::Green, Some(result))
            }
            None if complete => {
                recorded.absent += 1;
                (Outcome::Absent, None)
            }
            None => {
                recorded.unknown += 1;
                continue;
            }
        };
        let used = Used {
            inputs: seen.and_then(|r| r.inputs.as_deref()).unwrap_or_default(),
            shared: seen.map_or(&[], |r| &r.shared),
            behind: shared,
        };
        remember(analysis, state, scope, unit, outcome, &used)?;
    }
    state.prune_shared(scope);
    Ok(recorded)
}

/// What a run saw one unit use.
struct Used<'a> {
    inputs: &'a [String],
    /// Ids of the shared inputs among them.
    shared: &'a [String],
    /// The inputs behind every shared id of the run.
    behind: &'a HashMap<String, Vec<String>>,
}

/// Declares every unit up to date without running it, except the observed ones: what they use
/// is only learned by running them. Returns how many were declared.
pub fn seed(analysis: &dyn Analysis, state: &mut State, scope: &str) -> Result<usize> {
    let units: Vec<&String> = analysis
        .units()
        .iter()
        .filter(|unit| !analysis.observes(unit))
        .collect();
    if units.is_empty() && !analysis.units().is_empty() {
        bail!("this stack learns what a unit uses by running it, so there is nothing to seed");
    }
    let nothing = Used {
        inputs: &[],
        shared: &[],
        behind: &HashMap::new(),
    };
    for unit in &units {
        remember(analysis, state, scope, unit, Outcome::Seed, &nothing)?;
    }
    Ok(units.len())
}

fn remember(
    analysis: &dyn Analysis,
    state: &mut State,
    scope: &str,
    unit: &str,
    outcome: Outcome,
    used: &Used,
) -> Result<()> {
    let mut parts = analysis.components(unit)?;
    if analysis.observes(unit) {
        let base = stack::key(analysis.id(), &parts);
        // By running, the unit set up what it shares now. Where its own code is what it was,
        // that has taken the place of what it shared then, and both are vouched for.
        let before: Vec<String> = state
            .unit(scope, unit)
            .and_then(|k| k.seen(&base).first().map(|seen| seen.shared.clone()))
            .unwrap_or_default();
        // What it shares as before stays what it is; where one thing went and one came, the
        // new one is the old one found again.
        let gone: Vec<&String> = before
            .iter()
            .filter(|id| !used.shared.contains(id))
            .collect();
        let came: Vec<&String> = used
            .shared
            .iter()
            .filter(|id| !before.contains(id))
            .collect();
        let after = match (gone.as_slice(), came.as_slice()) {
            ([gone], [came]) => Some((came.as_str(), gone.as_str())),
            _ => None,
        };
        for id in used.shared {
            let Some(inputs) = used.behind.get(id) else {
                bail!("the run reported no inputs for the shared id {id} of {unit}");
            };
            let after = after.filter(|(came, _)| came == id).map(|(_, gone)| gone);
            state.share(scope, id, inputs.clone(), after);
        }
        let mut set_up = before.clone();
        set_up.extend(used.shared.iter().cloned());
        let groups: Vec<&[String]> = used
            .shared
            .iter()
            .map(|id| used.behind[id].as_slice())
            .collect();
        parts.extend(analysis.observed(unit, used.inputs, &groups)?);
        state.observe(
            scope,
            unit,
            base,
            used.inputs.to_vec(),
            used.shared.to_vec(),
        );
        if outcome == Outcome::Green {
            let lines: HashSet<String> = set_up
                .iter()
                .map(|id| state.line(scope, id).to_string())
                .collect();
            for id in state.on_lines(scope, &lines) {
                let check = match state.shared(scope, &id) {
                    Some(shared) => analysis.shared_check(&shared.inputs)?,
                    None => None,
                };
                if let Some((_, check)) = check {
                    state.checked(scope, &id, check);
                }
            }
        }
    }
    let key = stack::key(analysis.id(), &parts);
    let last = parts
        .into_iter()
        .map(|(name, value)| (name.to_string(), value))
        .collect();
    state.remember(scope, unit, key, outcome, last);
    Ok(())
}

/// What `prepare`, `analyze` and `select` leave: the stale units, or the build's failing exit code.
pub enum Selected {
    Failed(i32),
    Ready(Box<dyn Analysis>, Vec<Stale>),
}

/// The shared first half of `run` and `select`: build when asked, analyze the fresh outputs and
/// pick the stale units.
pub fn prepare_and_select(
    stack: &dyn Stack,
    state_path: &Path,
    scope: &str,
    prepare: bool,
) -> Result<Selected> {
    if prepare {
        let code = stack.prepare()?;
        if code != 0 {
            return Ok(Selected::Failed(code));
        }
    }
    let analysis = stack.analyze()?;
    let stale = select(&*analysis, &State::load(state_path)?, scope)?;
    Ok(Selected::Ready(analysis, stale))
}

/// The whole loop: prepare, analyze, select, run only the stale units, record.
///
/// Every step reports through `emit`. Returns the exit code to finish with: the build or test
/// tool's, or 0 when nothing needed to run.
///
/// With `only` (a filter file's text: one unit per line, `#` comments and blank
/// lines skipped) exactly the units it names, stale or not, watched and recorded the same way.
/// A selection made elsewhere (a graph over other repositories) runs through it so its green
/// tests are still remembered with what they used. A line naming no unit is an error.
pub fn run(
    stack: &dyn Stack,
    state_path: &Path,
    scope: &str,
    prepare: bool,
    only: Option<&str>,
    emit: &mut dyn FnMut(Value),
) -> Result<i32> {
    let (analysis, stale) = match prepare_and_select(stack, state_path, scope, prepare)? {
        Selected::Failed(code) => return Ok(code),
        Selected::Ready(analysis, stale) => (analysis, stale),
    };
    emit(report::selection(stack.name(), &*analysis, &stale, false));
    let stale = match only {
        None => stale,
        Some(text) => {
            let asked: Vec<&str> = text
                .lines()
                .map(str::trim)
                .filter(|l| !l.is_empty() && !l.starts_with('#'))
                .collect();
            let known = filter_units(&*analysis, text);
            if let Some(line) = asked.iter().find(|l| !known.contains(**l)) {
                bail!("{line:?} is not a unit of this run");
            }
            let mut before: HashMap<String, Stale> =
                stale.into_iter().map(|s| (s.unit.clone(), s)).collect();
            analysis
                .units()
                .iter()
                .filter(|u| known.contains(*u))
                .map(|u| {
                    before.remove(u).unwrap_or_else(|| Stale {
                        unit: u.clone(),
                        kind: "asked",
                        why: vec!["asked".to_string()],
                        absent_before: false,
                    })
                })
                .collect()
        }
    };
    if stale.is_empty() {
        return Ok(0);
    }

    // Watching costs the whole run something: a unit that produced no result the last time is
    // asked again without it.
    let watch = stale
        .iter()
        .filter(|s| !s.absent_before && analysis.observes(&s.unit))
        .map(|s| s.unit.clone())
        .collect();
    let units: Vec<String> = stale.into_iter().map(|s| s.unit).collect();
    let execution = stack.execute(&units, &watch)?;

    // Other worktrees may have recorded into the shared file while the tests ran, and may be
    // recording right now: the results go into the file as it is at this moment.
    let asked = units.into_iter().collect();
    let recorded = State::update(state_path, |state| {
        record(
            &*analysis,
            state,
            scope,
            &execution.results,
            &execution.shared,
            Some(&asked),
            execution.complete,
        )
    })?;
    emit(report::recorded(
        stack.name(),
        &recorded,
        Some(execution.exit),
    ));
    Ok(execution.exit)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stack::testkit::{FakeAnalysis, FakeStack};

    fn names(stale: &[Stale]) -> Vec<&str> {
        stale.iter().map(|s| s.unit.as_str()).collect()
    }

    fn passed() -> UnitResult {
        UnitResult {
            passed: true,
            seconds: 1.0,
            inputs: None,
            shared: Vec::new(),
        }
    }

    fn failed() -> UnitResult {
        UnitResult {
            passed: false,
            seconds: 1.0,
            inputs: None,
            shared: Vec::new(),
        }
    }

    fn results(entries: &[(&str, UnitResult)]) -> HashMap<String, UnitResult> {
        entries
            .iter()
            .map(|(unit, result)| (unit.to_string(), result.clone()))
            .collect()
    }

    /// Two tests and a helper that never produces a result.
    fn analysis() -> FakeAnalysis {
        FakeAnalysis::default()
            .unit("a", &[("reach", "a1"), ("build", "b1")])
            .unit("b", &[("reach", "b1"), ("build", "b1")])
            .unit("helper", &[("reach", "h1"), ("build", "b1")])
    }

    #[test]
    fn everything_is_stale_at_first_and_nothing_after_a_complete_green_run() {
        let analysis = analysis();
        let mut state = State::default();

        let first = select(&analysis, &state, "").unwrap();
        assert_eq!(names(&first), ["a", "b", "helper"]);
        assert!(first.iter().all(|s| s.why == ["new"]));

        let recorded = record(
            &analysis,
            &mut state,
            "",
            &results(&[("a", passed()), ("b", passed())]),
            &HashMap::new(),
            None,
            true,
        )
        .unwrap();

        assert_eq!((recorded.green, recorded.absent), (2, 1));
        assert!(select(&analysis, &state, "").unwrap().is_empty());
    }

    #[test]
    fn a_test_helper_class_is_never_recorded_absent() {
        use crate::jvm::testkit::{Project, class};

        let p = Project::new();
        p.main(class("app/A"));
        p.test(class("app/Helper").refs(&["app/A"]))
            .test(class("app/ATest").refs(&["app/Helper"]).with_a_test());
        let model = p.model();
        let mut state = State::default();

        assert_eq!(names(&select(&model, &state, "").unwrap()), ["app.ATest"]);
        let recorded = record(
            &model,
            &mut state,
            "",
            &results(&[("app.ATest", passed())]),
            &HashMap::new(),
            None,
            true,
        )
        .unwrap();

        assert_eq!((recorded.green, recorded.absent), (1, 0));
    }

    #[test]
    fn a_changed_component_selects_the_unit_and_names_the_reason() {
        let mut analysis = analysis();
        let mut state = State::default();
        seed(&analysis, &mut state, "").unwrap();

        analysis.set("b", "reach", "b2");
        let stale = select(&analysis, &state, "").unwrap();

        assert_eq!(names(&stale), ["b"]);
        assert_eq!(stale[0].why, ["reach"]);
        assert_eq!(stale[0].kind, "plain");
    }

    #[test]
    fn a_unit_that_produced_no_result_is_marked_when_it_goes_stale_again() {
        let mut analysis = analysis();
        let mut state = State::default();
        record(
            &analysis,
            &mut state,
            "",
            &results(&[("a", passed()), ("b", passed())]),
            &HashMap::new(),
            None,
            true,
        )
        .unwrap();

        analysis.set("helper", "reach", "h2");
        analysis.set("a", "reach", "a2");
        let stale = select(&analysis, &state, "").unwrap();

        let marked: Vec<_> = stale
            .iter()
            .map(|s| (s.unit.as_str(), s.absent_before))
            .collect();
        assert_eq!(marked, [("a", false), ("helper", true)]);
    }

    #[test]
    fn a_failing_unit_stays_stale_until_it_passes() {
        let analysis = analysis();
        let mut state = State::default();
        let asked = HashSet::from(["a".to_string()]);

        let recorded = record(
            &analysis,
            &mut state,
            "",
            &results(&[("a", failed())]),
            &HashMap::new(),
            Some(&asked),
            false,
        )
        .unwrap();
        assert_eq!(recorded.failing, ["a"]);
        assert!(names(&select(&analysis, &state, "").unwrap()).contains(&"a"));

        record(
            &analysis,
            &mut state,
            "",
            &results(&[("a", passed())]),
            &HashMap::new(),
            Some(&asked),
            true,
        )
        .unwrap();
        assert_eq!(
            names(&select(&analysis, &state, "").unwrap()),
            ["b", "helper"]
        );
    }

    #[test]
    fn a_unit_without_a_result_is_only_dismissed_when_the_run_completed() {
        let analysis = analysis();
        let mut state = State::default();

        let recorded = record(
            &analysis,
            &mut state,
            "",
            &HashMap::new(),
            &HashMap::new(),
            None,
            false,
        )
        .unwrap();
        assert_eq!(recorded.unknown, 3);
        assert_eq!(select(&analysis, &state, "").unwrap().len(), 3);

        record(
            &analysis,
            &mut state,
            "",
            &HashMap::new(),
            &HashMap::new(),
            None,
            true,
        )
        .unwrap();
        assert!(select(&analysis, &state, "").unwrap().is_empty());
    }

    #[test]
    fn going_back_to_a_state_seen_green_runs_nothing() {
        let mut analysis = analysis();
        let mut state = State::default();
        seed(&analysis, &mut state, "").unwrap();

        analysis.set("b", "reach", "b2");
        record(
            &analysis,
            &mut state,
            "",
            &results(&[("b", passed())]),
            &HashMap::new(),
            None,
            false,
        )
        .unwrap();
        analysis.set("b", "reach", "b1");

        assert!(select(&analysis, &state, "").unwrap().is_empty());
    }

    /// A stack that learns inputs by running: `a` uses `x`, `b` uses `y`.
    fn watching() -> FakeAnalysis {
        let mut analysis = analysis();
        analysis.world = Some(HashMap::from([
            ("x".to_string(), "1".to_string()),
            ("y".to_string(), "1".to_string()),
        ]));
        analysis
    }

    fn used(inputs: &[&str]) -> UnitResult {
        UnitResult {
            inputs: Some(inputs.iter().map(|i| i.to_string()).collect()),
            ..passed()
        }
    }

    #[test]
    fn a_watched_unit_runs_again_when_something_it_used_changes() {
        let mut analysis = watching();
        let mut state = State::default();
        let run = results(&[("a", used(&["x"])), ("b", used(&["y"]))]);
        record(
            &analysis,
            &mut state,
            "s",
            &run,
            &HashMap::new(),
            None,
            false,
        )
        .unwrap();
        assert!(select(&analysis, &state, "s").unwrap().len() == 1); // helper never ran

        analysis
            .world
            .as_mut()
            .unwrap()
            .insert("x".into(), "2".into());
        let stale = select(&analysis, &state, "s").unwrap();
        assert_eq!(names(&stale), ["a", "helper"]);
        assert_eq!(stale[0].why, ["inputs"]);

        // Back to what was seen green: nothing to run.
        analysis
            .world
            .as_mut()
            .unwrap()
            .insert("x".into(), "1".into());
        assert_eq!(names(&select(&analysis, &state, "s").unwrap()), ["helper"]);
    }

    /// Another worktree, or the same one a commit later, runs the unit on other code and sees
    /// it use something else. The earlier run still stands for the earlier state.
    #[test]
    fn what_a_later_run_used_does_not_take_away_what_an_earlier_one_stands_for() {
        let mut analysis = watching();
        let mut state = State::default();
        let set = |analysis: &mut FakeAnalysis, input: &str, value: &str| {
            analysis
                .world
                .as_mut()
                .unwrap()
                .insert(input.to_string(), value.to_string());
        };
        let green = |analysis: &FakeAnalysis, state: &mut State, inputs: &[&str]| {
            let run = results(&[("a", used(inputs)), ("b", used(&["y"]))]);
            record(analysis, state, "s", &run, &HashMap::new(), None, true).unwrap();
        };
        green(&analysis, &mut state, &["x"]);

        set(&mut analysis, "x", "2");
        set(&mut analysis, "z", "1");
        assert_eq!(names(&select(&analysis, &state, "s").unwrap()), ["a"]);
        green(&analysis, &mut state, &["x", "z"]);
        assert!(select(&analysis, &state, "s").unwrap().is_empty());

        set(&mut analysis, "x", "1");
        assert!(select(&analysis, &state, "s").unwrap().is_empty());
        // And the later one for the later state.
        set(&mut analysis, "x", "2");
        assert!(select(&analysis, &state, "s").unwrap().is_empty());
        set(&mut analysis, "z", "2");
        let stale = select(&analysis, &state, "s").unwrap();
        assert_eq!(names(&stale), ["a"]);
        assert_eq!(stale[0].why, ["inputs"]);
    }

    #[test]
    fn changed_code_was_never_watched_so_it_runs_whatever_its_old_inputs_say() {
        let mut analysis = watching();
        let mut state = State::default();
        let run = results(&[("a", used(&["x"])), ("b", used(&["y"]))]);
        record(
            &analysis,
            &mut state,
            "s",
            &run,
            &HashMap::new(),
            None,
            true,
        )
        .unwrap();
        assert!(select(&analysis, &state, "s").unwrap().is_empty());

        analysis.set("a", "reach", "a2");
        let stale = select(&analysis, &state, "s").unwrap();
        assert_eq!(names(&stale), ["a"]);
        assert_eq!(stale[0].why, ["reach"]);

        // The new code turns out to use something else; that is what counts from now on.
        let rerun = results(&[("a", used(&["y"]))]);
        record(
            &analysis,
            &mut state,
            "s",
            &rerun,
            &HashMap::new(),
            None,
            false,
        )
        .unwrap();
        analysis
            .world
            .as_mut()
            .unwrap()
            .insert("x".into(), "2".into());
        assert!(select(&analysis, &state, "s").unwrap().is_empty());
        analysis
            .world
            .as_mut()
            .unwrap()
            .insert("y".into(), "2".into());
        assert_eq!(names(&select(&analysis, &state, "s").unwrap()), ["a", "b"]);
    }

    #[test]
    fn a_green_result_nobody_watched_is_not_remembered() {
        let analysis = watching();
        let mut state = State::default();
        let run = results(&[("a", passed()), ("b", used(&["y"]))]);

        let recorded = record(
            &analysis,
            &mut state,
            "s",
            &run,
            &HashMap::new(),
            None,
            false,
        )
        .unwrap();

        assert_eq!((recorded.green, recorded.unknown), (1, 2));
        assert_eq!(
            names(&select(&analysis, &state, "s").unwrap()),
            ["a", "helper"]
        );
    }

    #[test]
    fn a_stack_that_watches_cannot_be_seeded() {
        assert!(seed(&watching(), &mut State::default(), "s").is_err());
        assert_eq!(seed(&analysis(), &mut State::default(), "s").unwrap(), 3);
    }

    #[test]
    fn where_only_some_units_are_watched_the_others_work_as_without_watching() {
        let mut analysis = watching();
        analysis.derived_only = vec!["b".to_string(), "helper".to_string()];
        let mut state = State::default();

        // `b` needs no inputs to be remembered; `a` does.
        let results = HashMap::from([("a".to_string(), passed()), ("b".to_string(), passed())]);
        let recorded = record(
            &analysis,
            &mut state,
            "",
            &results,
            &HashMap::new(),
            None,
            true,
        )
        .unwrap();
        assert_eq!((recorded.green, recorded.unknown), (1, 1));
        assert_eq!(names(&select(&analysis, &state, "").unwrap()), ["a"]);

        // Seeding covers the units that are not watched, and only those.
        let mut seeded = State::default();
        assert_eq!(seed(&analysis, &mut seeded, "").unwrap(), 2);
        assert_eq!(names(&select(&analysis, &seeded, "").unwrap()), ["a"]);
    }

    #[test]
    fn the_loop_asks_for_the_watched_units_to_be_watched() {
        let dir = tempfile::tempdir().unwrap();
        let mut analysis = watching();
        analysis.derived_only = vec!["b".to_string(), "helper".to_string()];
        let stack = FakeStack {
            analysis,
            uses: HashMap::from([("a".to_string(), vec!["x".to_string()])]),
            ..stack(&[("a", true), ("b", true)])
        };

        run(
            &stack,
            &dir.path().join("state.json"),
            "s",
            true,
            None,
            &mut |_| {},
        )
        .unwrap();

        assert_eq!(*stack.executed.borrow(), [["a", "b", "helper"]]);
        assert_eq!(*stack.watched.borrow(), [["a"]]);
    }

    /// `a` and `b` use the same thing set up once ("g", behind it the inputs `s` and `t`), `c`
    /// uses nothing of the kind. Returns the analysis and the state after one green run.
    fn sharing(checking: bool) -> (FakeAnalysis, State) {
        let mut analysis = FakeAnalysis::default()
            .unit("a", &[("reach", "a1")])
            .unit("b", &[("reach", "b1")])
            .unit("c", &[("reach", "c1")]);
        analysis.world = Some(
            ["x", "s", "t", "check s", "check t"]
                .iter()
                .map(|input| (input.to_string(), "1".to_string()))
                .collect(),
        );
        analysis.checking = checking;
        let mut state = State::default();
        record_sharing(&analysis, &mut state, &["a", "b", "c"]);
        (analysis, state)
    }

    /// A green run of these units, as `sharing` describes them.
    fn record_sharing(analysis: &FakeAnalysis, state: &mut State, units: &[&str]) {
        let share = |inputs: &[&str]| UnitResult {
            shared: vec!["g".to_string()],
            ..used(inputs)
        };
        let all = results(&[("a", share(&["x"])), ("b", share(&[])), ("c", used(&[]))]);
        let run: HashMap<String, UnitResult> = all
            .into_iter()
            .filter(|(unit, _)| units.contains(&unit.as_str()))
            .collect();
        let behind = HashMap::from([("g".to_string(), vec!["s".to_string(), "t".to_string()])]);
        let asked = units.iter().map(|unit| unit.to_string()).collect();
        record(analysis, state, "s", &run, &behind, Some(&asked), true).unwrap();
    }

    fn set(analysis: &mut FakeAnalysis, input: &str, value: &str) {
        analysis
            .world
            .as_mut()
            .unwrap()
            .insert(input.to_string(), value.to_string());
    }

    #[test]
    fn what_units_share_is_stored_once_and_counts_for_each_of_them() {
        let (mut analysis, state) = sharing(false);
        assert!(select(&analysis, &state, "s").unwrap().is_empty());
        assert_eq!(state.shared("s", "g").unwrap().inputs, ["s", "t"]);
        assert_eq!(state.unit("s", "a").unwrap().observed[0].inputs, ["x"]);

        set(&mut analysis, "t", "2");
        let stale = select(&analysis, &state, "s").unwrap();

        assert_eq!(names(&stale), ["a", "b"]);
        assert_eq!(stale[0].why, ["shared"]);
    }

    #[test]
    fn a_run_must_say_what_is_behind_everything_it_calls_shared() {
        let (analysis, _) = sharing(false);
        let run = results(&[(
            "a",
            UnitResult {
                shared: vec!["g".to_string()],
                ..used(&[])
            },
        )]);

        let recorded = record(
            &analysis,
            &mut State::default(),
            "s",
            &run,
            &HashMap::new(),
            None,
            false,
        );

        assert!(recorded.is_err());
    }

    #[test]
    fn a_changed_check_of_what_units_share_runs_one_of_them() {
        let (mut analysis, mut state) = sharing(true);
        assert!(select(&analysis, &state, "s").unwrap().is_empty());

        set(&mut analysis, "check s", "2");
        let stale = select(&analysis, &state, "s").unwrap();
        assert_eq!(names(&stale), ["a"]);
        assert_eq!(stale[0].why, ["check"]);

        // It passed: the others are vouched for as well, here and back at the earlier state.
        record_sharing(&analysis, &mut state, &["a"]);
        assert!(select(&analysis, &state, "s").unwrap().is_empty());
        set(&mut analysis, "check s", "1");
        assert!(select(&analysis, &state, "s").unwrap().is_empty());
    }

    #[test]
    fn a_unit_that_runs_anyway_does_the_checking_of_what_it_shares() {
        let (mut analysis, mut state) = sharing(true);
        set(&mut analysis, "check s", "2");
        set(&mut analysis, "x", "2");

        let stale = select(&analysis, &state, "s").unwrap();
        assert_eq!(names(&stale), ["a"]);
        assert_eq!(stale[0].why, ["inputs"]);

        record_sharing(&analysis, &mut state, &["a"]);
        assert!(select(&analysis, &state, "s").unwrap().is_empty());
    }

    /// A unit whose own code changed may set something else up than it did: what it shared
    /// before is checked by a unit that still is what it was.
    #[test]
    fn a_unit_whose_own_code_changed_does_not_check_what_it_shared_before() {
        let (mut analysis, mut state) = sharing(true);
        set(&mut analysis, "check s", "2");
        analysis.set("b", "reach", "b2");

        let stale = select(&analysis, &state, "s").unwrap();
        assert_eq!(names(&stale), ["a", "b"]);
        assert_eq!(
            (&stale[0].why, &stale[1].why),
            (&vec!["check".to_string()], &vec!["reach".to_string()])
        );

        record_sharing(&analysis, &mut state, &["a", "b"]);
        assert!(select(&analysis, &state, "s").unwrap().is_empty());
    }

    /// What a unit sets up changes its id with the code. The unit that ran again and the ones
    /// that did not still share one thing: one of them checks it for all.
    #[test]
    fn what_one_unit_set_up_anew_is_still_checked_once_for_all_that_shared_it() {
        let (mut analysis, mut state) = sharing(true);
        for input in ["u", "check u"] {
            set(&mut analysis, input, "1");
        }
        // `a` runs again for a reason of its own, and what is set up has grown by `u`.
        set(&mut analysis, "x", "2");
        let anew = |state: &mut State, analysis: &FakeAnalysis, unit: &str, inputs: &[&str]| {
            let run = results(&[(
                unit,
                UnitResult {
                    shared: vec!["g2".to_string()],
                    ..used(inputs)
                },
            )]);
            let behind =
                HashMap::from([("g2".to_string(), ["s", "t", "u"].map(String::from).to_vec())]);
            let asked = HashSet::from([unit.to_string()]);
            record(analysis, state, "s", &run, &behind, Some(&asked), true).unwrap();
        };
        anew(&mut state, &analysis, "a", &["x"]);
        assert!(select(&analysis, &state, "s").unwrap().is_empty());

        set(&mut analysis, "check s", "2");
        let stale = select(&analysis, &state, "s").unwrap();
        assert_eq!(names(&stale), ["b"]);
        assert_eq!(stale[0].why, ["check"]);

        anew(&mut state, &analysis, "b", &[]);
        assert!(select(&analysis, &state, "s").unwrap().is_empty());
        // Both stand for the earlier state as well.
        set(&mut analysis, "check s", "1");
        assert!(select(&analysis, &state, "s").unwrap().is_empty());
    }

    /// A unit can share two things. One it shares under the same id as before says nothing
    /// about which of them the new id is: the one that went is.
    #[test]
    fn of_two_things_shared_the_one_that_went_is_what_the_new_one_continues() {
        let mut analysis = FakeAnalysis::default()
            .unit("a", &[("reach", "a1")])
            .unit("b", &[("reach", "b1")]);
        analysis.world = Some(
            ["x", "s", "u", "k", "check s", "check u", "check k"]
                .iter()
                .map(|input| (input.to_string(), "1".to_string()))
                .collect(),
        );
        analysis.checking = true;
        let mut state = State::default();
        let run = |state: &mut State, analysis: &FakeAnalysis, unit: &str, set_up: &str| {
            let run = results(&[(
                unit,
                UnitResult {
                    shared: vec![set_up.to_string(), "kept".to_string()],
                    ..used(&["x"])
                },
            )]);
            let behind = HashMap::from([
                ("g".to_string(), vec!["s".to_string()]),
                ("g2".to_string(), vec!["s".to_string(), "u".to_string()]),
                ("kept".to_string(), vec!["k".to_string()]),
            ]);
            let asked = HashSet::from([unit.to_string()]);
            record(analysis, state, "s", &run, &behind, Some(&asked), true).unwrap();
        };
        run(&mut state, &analysis, "a", "g");
        run(&mut state, &analysis, "b", "g");
        // `a` runs again for a reason of its own, and what is set up has grown by `u`.
        set(&mut analysis, "x", "2");
        run(&mut state, &analysis, "a", "g2");
        set(&mut analysis, "x", "1");
        assert!(select(&analysis, &state, "s").unwrap().is_empty());

        // `g` and `g2` are one thing: one unit checks it for both.
        set(&mut analysis, "check s", "2");
        let stale = select(&analysis, &state, "s").unwrap();
        assert_eq!(stale.len(), 1);
        assert_eq!(stale[0].why, ["check"]);
    }

    #[test]
    fn a_failed_check_is_asked_for_again() {
        let (mut analysis, mut state) = sharing(true);
        set(&mut analysis, "check s", "2");
        let run = results(&[("a", failed())]);
        let asked = HashSet::from(["a".to_string()]);

        let recorded = record(
            &analysis,
            &mut state,
            "s",
            &run,
            &HashMap::new(),
            Some(&asked),
            false,
        )
        .unwrap();

        assert_eq!(recorded.failing, ["a"]);
        assert_eq!(names(&select(&analysis, &state, "s").unwrap()), ["a"]);
    }

    #[test]
    fn what_no_unit_shares_any_more_is_dropped() {
        let (analysis, mut state) = sharing(false);

        // Each unit remembers what its last four differing green runs used: so many later
        // ones that share nothing leave no run that did.
        for nth in 0..4 {
            let input = format!("n{nth}");
            let alone = results(&[("a", used(&[&input])), ("b", used(&[&input]))]);
            record(
                &analysis,
                &mut state,
                "s",
                &alone,
                &HashMap::new(),
                None,
                false,
            )
            .unwrap();
            assert_eq!(state.shared("s", "g").is_some(), nth < 3);
        }

        assert!(select(&analysis, &state, "s").unwrap().is_empty());
    }

    #[test]
    fn the_loop_passes_on_what_the_units_of_a_run_shared() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        let (analysis, _) = sharing(true);
        let mut stack = FakeStack {
            analysis,
            uses: ["a", "b", "c"]
                .iter()
                .map(|unit| (unit.to_string(), Vec::new()))
                .collect(),
            shares: ["a", "b"]
                .iter()
                .map(|unit| (unit.to_string(), vec!["g".to_string()]))
                .collect(),
            shared: HashMap::from([("g".to_string(), vec!["s".to_string()])]),
            ..stack(&[("a", true), ("b", true), ("c", true)])
        };
        let mut out = Vec::new();

        run(&stack, &path, "s", true, None, &mut |v| out.push(v)).unwrap();
        set(&mut stack.analysis, "check s", "2");
        run(&stack, &path, "s", true, None, &mut |v| out.push(v)).unwrap();
        run(&stack, &path, "s", true, None, &mut |v| out.push(v)).unwrap();

        assert_eq!(stack.executed.borrow()[1..], [["a"]]);
        assert_eq!(out[2]["reasons"]["plain:check"], 1);
        assert_eq!(out[4]["stale"], 0);
    }

    /// Watching costs the whole run something, so a unit that produced no result the last time
    /// (a helper, a test the task leaves out) does not ask for it.
    #[test]
    fn a_unit_that_never_runs_does_not_make_the_run_a_watched_one() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        let mut stack = FakeStack {
            analysis: watching(),
            uses: ["a", "b", "helper"]
                .iter()
                .map(|unit| (unit.to_string(), Vec::new()))
                .collect(),
            ..stack(&[("a", true), ("b", true)])
        };
        let go = |stack: &FakeStack| run(stack, &path, "s", true, None, &mut |_| {}).unwrap();

        go(&stack);
        stack.analysis.set("helper", "reach", "h2");
        go(&stack);
        // It starts producing results. The first one nobody watched, so it is not remembered,
        // and the next run watches.
        stack.outcomes.insert("helper".to_string(), true);
        stack.analysis.set("helper", "reach", "h3");
        go(&stack);
        go(&stack);
        go(&stack);

        let none: [&str; 0] = [];
        assert_eq!(
            stack.executed.borrow()[1..],
            [["helper"], ["helper"], ["helper"]]
        );
        assert_eq!(stack.watched.borrow()[0], ["a", "b", "helper"]);
        assert_eq!(stack.watched.borrow()[1], none);
        assert_eq!(stack.watched.borrow()[2], none);
        assert_eq!(stack.watched.borrow()[3], ["helper"]);
    }

    #[test]
    fn scopes_do_not_share_results() {
        let analysis = analysis();
        let mut state = State::default();
        seed(&analysis, &mut state, "smoke").unwrap();

        assert!(select(&analysis, &state, "smoke").unwrap().is_empty());
        assert_eq!(select(&analysis, &state, "full").unwrap().len(), 3);
    }

    #[test]
    fn a_filter_file_names_its_units() {
        let stack = FakeStack::default();
        let stale = select(&analysis(), &State::default(), "").unwrap();
        assert_eq!(filter(&stack, &stale), "a\nb\nhelper\n");
        assert_eq!(
            filter_units(&analysis(), "a\na$*\n\nunknown\nhelper\n"),
            HashSet::from(["a".to_string(), "helper".to_string()])
        );
    }

    fn stack(outcomes: &[(&str, bool)]) -> FakeStack {
        FakeStack {
            analysis: analysis(),
            outcomes: outcomes
                .iter()
                .map(|(u, ok)| (u.to_string(), *ok))
                .collect(),
            ..FakeStack::default()
        }
    }

    #[test]
    fn the_loop_runs_stale_units_once_and_reports_each_step_the_same_way() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state.json");
        let stack = stack(&[("a", true), ("b", true)]);
        let mut out = Vec::new();

        assert_eq!(
            run(&stack, &state, "s", true, None, &mut |v| out.push(v)).unwrap(),
            0
        );
        assert_eq!(
            run(&stack, &state, "s", true, None, &mut |v| out.push(v)).unwrap(),
            0
        );

        assert_eq!(*stack.executed.borrow(), [["a", "b", "helper"]]);
        assert_eq!(out.len(), 3);
        assert_eq!(out[0]["stack"], "fake");
        assert_eq!(
            (
                &out[0]["units"],
                &out[0]["stale"],
                &out[0]["expected_to_run"]
            ),
            (&3.into(), &3.into(), &3.into())
        );
        assert_eq!(out[0]["reasons"]["plain:new"], 3);
        assert_eq!(
            (&out[1]["green"], &out[1]["absent"], &out[1]["exit"]),
            (&2.into(), &1.into(), &0.into())
        );
        assert_eq!(out[2]["stale"], 0);
    }

    #[test]
    fn the_loop_remembers_what_a_watching_stack_saw_each_unit_use() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state.json");
        let mut stack = stack(&[("a", true), ("b", true), ("helper", true)]);
        stack.analysis = watching();
        stack.uses = HashMap::from([
            ("a".to_string(), vec!["x".to_string()]),
            ("b".to_string(), vec!["y".to_string()]),
            ("helper".to_string(), vec![]),
        ]);
        let mut out = Vec::new();

        run(&stack, &state, "s", true, None, &mut |v| out.push(v)).unwrap();
        stack
            .analysis
            .world
            .as_mut()
            .unwrap()
            .insert("y".into(), "2".into());
        run(&stack, &state, "s", true, None, &mut |v| out.push(v)).unwrap();

        assert_eq!(stack.executed.borrow()[1], ["b"]);
        assert_eq!(out[2]["reasons"]["plain:inputs"], 1);
    }

    #[test]
    fn the_loop_runs_exactly_the_units_it_is_given_fresh_or_not_and_records_them() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state.json");
        let stack = stack(&[("a", true), ("b", true)]);
        let mut out = Vec::new();
        run(&stack, &state, "s", true, None, &mut |v| out.push(v)).unwrap();

        // `a` is fresh now; asked by name it runs anyway, and `b` (fresh, not asked) does not.
        assert_eq!(
            run(
                &stack,
                &state,
                "s",
                true,
                Some("a\n# comment\n\n"),
                &mut |v| out.push(v)
            )
            .unwrap(),
            0
        );
        assert_eq!(stack.executed.borrow()[1], ["a"]);
        assert_eq!(out[3]["green"], 1);

        // Nothing asked: nothing runs, even with stale units.
        assert_eq!(
            run(&stack, &state, "s", true, Some(""), &mut |v| out.push(v)).unwrap(),
            0
        );
        assert_eq!(stack.executed.borrow().len(), 2);

        // A line naming no unit is refused before anything runs.
        let err = run(&stack, &state, "s", true, Some("nope\n"), &mut |v| {
            out.push(v)
        })
        .unwrap_err();
        assert!(err.to_string().contains("nope"), "{err}");
        assert_eq!(stack.executed.borrow().len(), 2);
    }

    #[test]
    fn the_loop_keeps_a_failing_unit_and_everything_unknown_stale() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state.json");
        let mut out = Vec::new();

        let failing = stack(&[("a", false), ("b", true)]);
        assert_eq!(
            run(&failing, &state, "s", true, None, &mut |v| out.push(v)).unwrap(),
            1
        );
        assert_eq!(out[1]["failing"][0], "a");
        assert_eq!(
            (&out[1]["green"], &out[1]["no_result"]),
            (&1.into(), &1.into())
        );

        let fixed = stack(&[("a", true), ("b", true)]);
        assert_eq!(
            run(&fixed, &state, "s", true, None, &mut |v| out.push(v)).unwrap(),
            0
        );
        assert_eq!(*fixed.executed.borrow(), [["a", "helper"]]);
    }

    #[test]
    fn select_prepares_like_run_unless_told_not_to() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state.json");
        let mut stale_after = analysis();
        stale_after.set("a", "inputs", "changed");
        let stack = FakeStack {
            analysis: analysis(),
            after_prepare: Some(stale_after),
            ..FakeStack::default()
        };
        State::update(&state, |st| seed(&stack.analysis, st, "s")).unwrap();

        let units = |selected: Selected| match selected {
            Selected::Ready(_, stale) => stale.into_iter().map(|s| s.unit).collect::<Vec<_>>(),
            Selected::Failed(code) => panic!("build failed with {code}"),
        };
        let before = units(prepare_and_select(&stack, &state, "s", false).unwrap());
        assert_eq!(stack.prepared.get(), 0);
        assert!(before.is_empty());

        let after = units(prepare_and_select(&stack, &state, "s", true).unwrap());
        assert_eq!(stack.prepared.get(), 1);
        assert_eq!(after, ["a"]);

        let mut out = Vec::new();
        run(&stack, &state, "s", true, None, &mut |v| out.push(v)).unwrap();
        assert_eq!(*stack.executed.borrow(), [["a"]]);
    }

    #[test]
    fn select_stops_when_the_build_fails() {
        let dir = tempfile::tempdir().unwrap();
        let stack = FakeStack {
            prepare_exit: 3,
            ..stack(&[])
        };
        assert!(matches!(
            prepare_and_select(&stack, &dir.path().join("state.json"), "s", true).unwrap(),
            Selected::Failed(3)
        ));
    }

    #[test]
    fn the_loop_stops_when_the_build_fails() {
        let dir = tempfile::tempdir().unwrap();
        let stack = FakeStack {
            prepare_exit: 3,
            ..stack(&[])
        };
        let mut out = Vec::new();

        assert_eq!(
            run(
                &stack,
                &dir.path().join("state.json"),
                "s",
                true,
                None,
                &mut |v| out.push(v)
            )
            .unwrap(),
            3
        );
        assert!(stack.executed.borrow().is_empty());
        assert!(out.is_empty());
    }
}
