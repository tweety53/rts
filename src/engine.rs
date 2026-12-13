//! Deciding which units must run and remembering the ones that passed. Nothing here knows
//! about a particular language.

use std::collections::{HashMap, HashSet};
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
    for unit in analysis.units() {
        let mut parts = analysis.components(unit)?;
        let known = state.unit(scope, unit);
        // An observed unit can only be vouched for when it was watched running this code: the
        // inputs seen then are checked now.
        let mut watched = true;
        if analysis.observes(unit) {
            let base = stack::key(analysis.id(), &parts);
            match known.and_then(|k| k.inputs(&base)) {
                Some(inputs) => parts.extend(analysis.observed(unit, inputs)?),
                None => watched = false,
            }
        }
        if watched && known.is_some_and(|k| k.knows(&stack::key(analysis.id(), &parts))) {
            continue;
        }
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
        let (outcome, inputs) = match result {
            Some(result) if !result.passed => {
                recorded.failing.push(unit.clone());
                continue;
            }
            // Green, but nobody watched what it used: it cannot be vouched for later.
            Some(result) if analysis.observes(unit) && result.inputs.is_none() => {
                recorded.unknown += 1;
                continue;
            }
            Some(result) => {
                recorded.green += 1;
                (Outcome::Green, result.inputs.as_deref())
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
        remember(
            analysis,
            state,
            scope,
            unit,
            outcome,
            inputs.unwrap_or_default(),
        )?;
    }
    Ok(recorded)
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
    for unit in &units {
        remember(analysis, state, scope, unit, Outcome::Seed, &[])?;
    }
    Ok(units.len())
}

fn remember(
    analysis: &dyn Analysis,
    state: &mut State,
    scope: &str,
    unit: &str,
    outcome: Outcome,
    inputs: &[String],
) -> Result<()> {
    let mut parts = analysis.components(unit)?;
    if analysis.observes(unit) {
        let base = stack::key(analysis.id(), &parts);
        parts.extend(analysis.observed(unit, inputs)?);
        state.observe(scope, unit, base, inputs.to_vec());
    }
    let key = stack::key(analysis.id(), &parts);
    let last = parts
        .into_iter()
        .map(|(name, value)| (name.to_string(), value))
        .collect();
    state.remember(scope, unit, key, outcome, last);
    Ok(())
}

/// The whole loop: prepare, analyze, select, run only the stale units, record.
///
/// Every step reports through `emit`. Returns the exit code to finish with: the build or test
/// tool's, or 0 when nothing needed to run.
pub fn run(
    stack: &dyn Stack,
    state_path: &Path,
    scope: &str,
    prepare: bool,
    emit: &mut dyn FnMut(Value),
) -> Result<i32> {
    if prepare {
        let code = stack.prepare()?;
        if code != 0 {
            return Ok(code);
        }
    }
    let analysis = stack.analyze()?;
    let stale = select(&*analysis, &State::load(state_path)?, scope)?;
    emit(report::selection(stack.name(), &*analysis, &stale, false));
    if stale.is_empty() {
        return Ok(0);
    }

    let units: Vec<String> = stale.into_iter().map(|s| s.unit).collect();
    let watch = units
        .iter()
        .filter(|unit| analysis.observes(unit))
        .cloned()
        .collect();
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
        }
    }

    fn failed() -> UnitResult {
        UnitResult {
            passed: false,
            seconds: 1.0,
            inputs: None,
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
            None,
            true,
        )
        .unwrap();

        assert_eq!((recorded.green, recorded.absent), (2, 1));
        assert!(select(&analysis, &state, "").unwrap().is_empty());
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

        let recorded = record(&analysis, &mut state, "", &HashMap::new(), None, false).unwrap();
        assert_eq!(recorded.unknown, 3);
        assert_eq!(select(&analysis, &state, "").unwrap().len(), 3);

        record(&analysis, &mut state, "", &HashMap::new(), None, true).unwrap();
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
        record(&analysis, &mut state, "s", &run, None, false).unwrap();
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

    #[test]
    fn changed_code_was_never_watched_so_it_runs_whatever_its_old_inputs_say() {
        let mut analysis = watching();
        let mut state = State::default();
        let run = results(&[("a", used(&["x"])), ("b", used(&["y"]))]);
        record(&analysis, &mut state, "s", &run, None, true).unwrap();
        assert!(select(&analysis, &state, "s").unwrap().is_empty());

        analysis.set("a", "reach", "a2");
        let stale = select(&analysis, &state, "s").unwrap();
        assert_eq!(names(&stale), ["a"]);
        assert_eq!(stale[0].why, ["reach"]);

        // The new code turns out to use something else; that is what counts from now on.
        let rerun = results(&[("a", used(&["y"]))]);
        record(&analysis, &mut state, "s", &rerun, None, false).unwrap();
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

        let recorded = record(&analysis, &mut state, "s", &run, None, false).unwrap();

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
        let recorded = record(&analysis, &mut state, "", &results, None, true).unwrap();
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
            &mut |_| {},
        )
        .unwrap();

        assert_eq!(*stack.executed.borrow(), [["a", "b", "helper"]]);
        assert_eq!(*stack.watched.borrow(), [["a"]]);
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
            run(&stack, &state, "s", true, &mut |v| out.push(v)).unwrap(),
            0
        );
        assert_eq!(
            run(&stack, &state, "s", true, &mut |v| out.push(v)).unwrap(),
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

        run(&stack, &state, "s", true, &mut |v| out.push(v)).unwrap();
        stack
            .analysis
            .world
            .as_mut()
            .unwrap()
            .insert("y".into(), "2".into());
        run(&stack, &state, "s", true, &mut |v| out.push(v)).unwrap();

        assert_eq!(stack.executed.borrow()[1], ["b"]);
        assert_eq!(out[2]["reasons"]["plain:inputs"], 1);
    }

    #[test]
    fn the_loop_keeps_a_failing_unit_and_everything_unknown_stale() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state.json");
        let mut out = Vec::new();

        let failing = stack(&[("a", false), ("b", true)]);
        assert_eq!(
            run(&failing, &state, "s", true, &mut |v| out.push(v)).unwrap(),
            1
        );
        assert_eq!(out[1]["failing"][0], "a");
        assert_eq!(
            (&out[1]["green"], &out[1]["no_result"]),
            (&1.into(), &1.into())
        );

        let fixed = stack(&[("a", true), ("b", true)]);
        assert_eq!(
            run(&fixed, &state, "s", true, &mut |v| out.push(v)).unwrap(),
            0
        );
        assert_eq!(*fixed.executed.borrow(), [["a", "helper"]]);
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
                &mut |v| out.push(v)
            )
            .unwrap(),
            3
        );
        assert!(stack.executed.borrow().is_empty());
        assert!(out.is_empty());
    }
}
