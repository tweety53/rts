//! Playwright's JSON report, read per spec file.

use std::collections::HashMap;
use std::path::Path;

use anyhow::{Context, Result};
use serde::Deserialize;

use crate::stack::UnitResult;

#[derive(Deserialize)]
struct Report {
    #[serde(default)]
    suites: Vec<Suite>,
}

#[derive(Deserialize)]
struct Suite {
    #[serde(default)]
    file: String,
    #[serde(default)]
    specs: Vec<Spec>,
    #[serde(default)]
    suites: Vec<Suite>,
}

#[derive(Deserialize)]
struct Spec {
    /// The line of the test's `test(` call.
    #[serde(default)]
    line: usize,
    #[serde(default)]
    tests: Vec<Test>,
}

#[derive(Deserialize)]
struct Test {
    /// `expected`, `unexpected`, `flaky` or `skipped`.
    status: String,
    #[serde(default)]
    results: Vec<Run>,
}

#[derive(Deserialize)]
struct Run {
    #[serde(default)]
    duration: f64,
}

#[derive(Default)]
struct Tally {
    ran: usize,
    bad: usize,
    seconds: f64,
}

/// One result per spec file that ran a test, by its path relative to `root` (the config's
/// directory, which the report's paths are relative to). A spec passes only when every test it
/// ran passed on its first try: a flaky test, one that needed a retry, fails it. A spec whose
/// tests were all skipped has no result.
pub fn results(text: &str, root: &Path) -> Result<HashMap<String, UnitResult>> {
    tally(text, root, false)
}

/// One result per test that ran, as `<spec>:<line>`, passing only when it passed first time.
pub fn test_results(text: &str, root: &Path) -> Result<HashMap<String, UnitResult>> {
    tally(text, root, true)
}

fn tally(text: &str, root: &Path, by_test: bool) -> Result<HashMap<String, UnitResult>> {
    let report: Report =
        serde_json::from_str(text).context("reading the Playwright JSON report")?;
    let mut tallies: HashMap<String, Tally> = HashMap::new();
    let mut stack: Vec<&Suite> = report.suites.iter().collect();
    while let Some(suite) = stack.pop() {
        stack.extend(&suite.suites);
        let file = Path::new(&suite.file);
        let file = file
            .strip_prefix(root)
            .unwrap_or(file)
            .to_string_lossy()
            .into_owned();
        for (spec, test) in suite
            .specs
            .iter()
            .flat_map(|s| s.tests.iter().map(move |t| (s, t)))
        {
            let unit = if by_test {
                format!("{file}:{}", spec.line)
            } else {
                file.clone()
            };
            let tally = tallies.entry(unit).or_default();
            tally.seconds += test.results.iter().map(|r| r.duration).sum::<f64>() / 1000.0;
            match test.status.as_str() {
                "skipped" => {}
                "expected" => tally.ran += 1,
                _ => {
                    tally.ran += 1;
                    tally.bad += 1;
                }
            }
        }
    }
    Ok(tallies
        .into_iter()
        .filter(|(_, t)| t.ran > 0)
        .map(|(file, t)| {
            let result = UnitResult {
                passed: t.bad == 0,
                seconds: t.seconds,
                inputs: None,
                shared: Vec::new(),
            };
            (file, result)
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test(status: &str, durations: &[f64]) -> String {
        let runs: Vec<String> = durations
            .iter()
            .map(|d| format!(r#"{{"duration": {d}, "status": "passed", "retry": 0}}"#))
            .collect();
        format!(
            r#"{{"status": "{status}", "projectName": "functional", "results": [{}]}}"#,
            runs.join(",")
        )
    }

    #[test]
    fn a_spec_passes_when_every_test_it_ran_passed_first_time() {
        let report = format!(
            r#"{{"suites": [
              {{"title": "tests/a.spec.ts", "file": "tests/a.spec.ts", "specs": [{{"tests": [{}]}}],
                "suites": [{{"title": "group", "file": "tests/a.spec.ts", "specs": [{{"tests": [{}]}}]}}]}},
              {{"file": "tests/flaky.spec.ts", "specs": [{{"tests": [{}]}}, {{"tests": [{}]}}]}},
              {{"file": "tests/failing.spec.ts", "specs": [{{"tests": [{}]}}]}},
              {{"file": "tests/skipped.spec.ts", "specs": [{{"tests": [{}]}}]}}
            ], "errors": [], "stats": {{}}}}"#,
            test("expected", &[1500.0]),
            test("skipped", &[]),
            test("expected", &[100.0]),
            test("flaky", &[100.0, 200.0]),
            test("unexpected", &[100.0]),
            test("skipped", &[0.0]),
        );
        let results = results(&report, Path::new("/pw")).unwrap();
        let passed = |s: &str| results.get(s).map(|r| r.passed);
        assert_eq!(passed("tests/a.spec.ts"), Some(true));
        assert_eq!(passed("tests/flaky.spec.ts"), Some(false));
        assert_eq!(passed("tests/failing.spec.ts"), Some(false));
        assert_eq!(passed("tests/skipped.spec.ts"), None);
        assert_eq!(results["tests/a.spec.ts"].seconds, 1.5);
        assert_eq!(results["tests/flaky.spec.ts"].seconds, 0.4);
    }

    #[test]
    fn tests_are_told_apart_by_their_line() {
        let report = format!(
            r#"{{"suites": [{{"file": "tests/a.spec.ts", "specs": [
              {{"file": "tests/a.spec.ts", "line": 4, "tests": [{}]}},
              {{"file": "tests/a.spec.ts", "line": 9, "tests": [{}, {}]}},
              {{"file": "tests/a.spec.ts", "line": 12, "tests": [{}]}}]}}]}}"#,
            test("expected", &[1000.0]),
            test("expected", &[1.0]),
            test("flaky", &[1.0, 1.0]),
            test("skipped", &[]),
        );
        let results = test_results(&report, Path::new("/pw")).unwrap();
        let passed = |s: &str| results.get(s).map(|r| r.passed);
        assert_eq!(passed("tests/a.spec.ts:4"), Some(true));
        assert_eq!(passed("tests/a.spec.ts:9"), Some(false));
        assert_eq!(passed("tests/a.spec.ts:12"), None);
    }

    #[test]
    fn absolute_paths_are_made_relative_to_the_root() {
        let report = format!(
            r#"{{"suites": [{{"file": "/pw/api/x.spec.ts", "specs": [{{"tests": [{}]}}]}}]}}"#,
            test("expected", &[1.0])
        );
        let results = results(&report, Path::new("/pw")).unwrap();
        assert!(results.contains_key("api/x.spec.ts"));
    }
}
