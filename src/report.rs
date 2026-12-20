//! The output format, one JSON object per step, identical for every stack.

use std::collections::{BTreeMap, HashSet};

use serde_json::{Value, json};

use crate::engine::{Recorded, Stale};
use crate::stack::Analysis;

/// What `select` found.
pub fn selection(stack: &str, analysis: &dyn Analysis, stale: &[Stale], explain: bool) -> Value {
    let mut kinds: BTreeMap<&str, usize> = BTreeMap::new();
    let mut reasons: BTreeMap<String, usize> = BTreeMap::new();
    let expected: Vec<&Stale> = stale.iter().filter(|s| !s.absent_before).collect();
    for s in &expected {
        *kinds.entry(s.kind).or_default() += 1;
        *reasons
            .entry(format!("{}:{}", s.kind, s.why.join("+")))
            .or_default() += 1;
    }
    let mut out = json!({
        "stack": stack,
        "units": analysis.units().len(),
        "stale": stale.len(),
        // Stale units minus those that produced no result last time (helpers, excluded tests).
        "expected_to_run": expected.len(),
        "kinds": kinds,
        "reasons": reasons,
    });
    if explain {
        out["stale_units"] = stale
            .iter()
            .map(|s| json!({ "unit": s.unit, "kind": s.kind, "why": s.why, "absent_before": s.absent_before }))
            .collect();
        // The units with a passing recording nothing changed under: with `stale_units`, every unit
        // the stack knows, so a reader can tell a unit it keys from one it does not.
        let stale: HashSet<&str> = stale.iter().map(|s| s.unit.as_str()).collect();
        out["fresh_units"] = analysis
            .units()
            .iter()
            .filter(|u| !stale.contains(u.as_str()))
            .map(|u| json!(u))
            .collect();
    }
    out
}

/// What `record` remembered. `exit` is the test tool's exit code when this process ran it.
pub fn recorded(stack: &str, recorded: &Recorded, exit: Option<i32>) -> Value {
    let mut out = json!({
        "stack": stack,
        "green": recorded.green,
        "failing": recorded.failing,
        // Asked to run, no result, run completed: not a test of this task.
        "absent": recorded.absent,
        // Asked to run, no result, run did not complete: still stale.
        "no_result": recorded.unknown,
        "seconds": (recorded.seconds * 10.0).round() / 10.0,
    });
    if let Some(exit) = exit {
        out["exit"] = json!(exit);
    }
    out
}

/// How the units are classified.
pub fn overview(stack: &str, analysis: &dyn Analysis) -> Value {
    let mut kinds: BTreeMap<&str, usize> = BTreeMap::new();
    for unit in analysis.units() {
        *kinds.entry(analysis.kind(unit)).or_default() += 1;
    }
    json!({ "stack": stack, "units": analysis.units().len(), "kinds": kinds })
}

/// One unit of `analyze --units`.
pub fn unit(analysis: &dyn Analysis, unit: &str) -> Value {
    json!({ "unit": unit, "kind": analysis.kind(unit), "facts": analysis.facts(unit) })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stack::testkit::FakeAnalysis;

    #[test]
    fn an_explained_selection_names_every_unit_the_stack_keys() {
        let analysis = FakeAnalysis::default()
            .unit("a", &[("x", "1")])
            .unit("b", &[("x", "1")])
            .unit("c", &[("x", "1")]);
        let stale = [Stale {
            unit: "b".to_string(),
            kind: "plain",
            why: vec!["new".to_string()],
            absent_before: false,
        }];
        let out = selection("fake", &analysis, &stale, true);
        assert_eq!(out["stale_units"][0]["unit"], "b");
        assert_eq!(out["fresh_units"], json!(["a", "c"]));
        assert!(selection("fake", &analysis, &stale, false)["fresh_units"].is_null());
    }
}
