//! The output format, one JSON object per step, identical for every stack.

use std::collections::BTreeMap;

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
