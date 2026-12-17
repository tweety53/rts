//! What Playwright writes: its JSON report (of a run, or of `--list`) and the hit files the
//! project's fixture leaves.

use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::path::Path;

use anyhow::{Context, Result};
use serde::Deserialize;
use serde_json::Value;

/// One test as Playwright's `--test-list` file names it: `[project] › file › title path`.
pub fn unit_name(project: &str, file: &str, titles: &[impl AsRef<str>]) -> String {
    let mut name = format!("[{project}] › {file}");
    for title in titles {
        name.push_str(" › ");
        name.push_str(title.as_ref());
    }
    name
}

/// One test of a report.
#[derive(Debug, PartialEq)]
pub struct Test {
    pub unit: String,
    /// The spec file, relative to the Playwright root.
    pub file: String,
    pub tags: Vec<String>,
    /// Playwright's outcome: `expected`, `unexpected`, `flaky` or `skipped`. Absent in a list.
    pub status: Option<String>,
    pub seconds: f64,
}

/// The tests of a JSON report, in its order, and whether the run itself went wrong (an error
/// outside any test, such as a spec that does not load).
pub fn tests(report: &str) -> Result<(Vec<Test>, bool)> {
    let report: Value = serde_json::from_str(report).context("reading Playwright's JSON report")?;
    let mut out = Vec::new();
    for suite in report["suites"].as_array().into_iter().flatten() {
        // The top suite is the file; its title is the file name, which the spec has as `file`.
        walk(suite, &mut Vec::new(), &mut out);
    }
    let errors = report["errors"].as_array().is_some_and(|e| !e.is_empty());
    Ok((out, errors))
}

fn walk<'a>(suite: &'a Value, titles: &mut Vec<&'a str>, out: &mut Vec<Test>) {
    for spec in suite["specs"].as_array().into_iter().flatten() {
        let file = spec["file"].as_str().unwrap_or_default();
        let mut path = titles.clone();
        path.push(spec["title"].as_str().unwrap_or_default());
        let tags = spec["tags"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|t| t.as_str().map(String::from))
            .collect::<Vec<_>>();
        for test in spec["tests"].as_array().into_iter().flatten() {
            let project = test["projectName"].as_str().unwrap_or_default();
            let seconds = test["results"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|r| r["duration"].as_f64())
                .sum::<f64>()
                / 1000.0;
            out.push(Test {
                unit: unit_name(project, file, &path),
                file: file.to_string(),
                tags: tags.clone(),
                status: test["status"].as_str().map(String::from),
                seconds,
            });
        }
    }
    for child in suite["suites"].as_array().into_iter().flatten() {
        titles.push(child["title"].as_str().unwrap_or_default());
        walk(child, titles, out);
        titles.pop();
    }
}

/// What the fixture saw one test's pages run, as it wrote it.
#[derive(Deserialize)]
struct HitFile {
    project: String,
    file: String,
    titles: Vec<String>,
    /// The instrumented app was served: the test loaded the build rts instrumented.
    served: bool,
    /// Every slot the test's pages ran.
    slots: Vec<u32>,
    /// The slots run before the app landed (a `screen_*` tag went live), and after. Absent from
    /// files of a fixture that does not tell them apart: then all of it counts as after.
    #[serde(default)]
    startup: Option<Vec<u32>>,
    #[serde(default)]
    body: Option<Vec<u32>>,
}

/// What a test's pages ran of the app: before they landed (`startup`) and after (`body`). A
/// page that never landed puts all it ran in `body`.
#[derive(Debug, Default, PartialEq)]
pub struct Ran {
    pub startup: BTreeSet<u32>,
    pub body: BTreeSet<u32>,
}

/// The slots every test ran, by unit, from the hit files in `dir`. A test is present only when
/// one of its attempts was served the instrumented app; its attempts' slots are joined.
pub fn hits(dir: &Path) -> Result<HashMap<String, Ran>> {
    let mut out: HashMap<String, Ran> = HashMap::new();
    let Ok(entries) = fs::read_dir(dir) else {
        return Ok(out);
    };
    for entry in entries {
        let path = entry?.path();
        if path.extension().is_none_or(|e| e != "json") {
            continue;
        }
        let text =
            fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
        let hit: HitFile =
            serde_json::from_str(&text).with_context(|| format!("reading {}", path.display()))?;
        if hit.served {
            let ran = out
                .entry(unit_name(&hit.project, &hit.file, &hit.titles))
                .or_default();
            match (hit.startup, hit.body) {
                (Some(startup), Some(body)) => {
                    ran.startup.extend(startup);
                    ran.body.extend(body);
                }
                _ => ran.body.extend(hit.slots),
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    const REPORT: &str = r#"{
      "suites": [{
        "title": "a.spec.ts", "file": "tests/a.spec.ts",
        "specs": [{
          "title": "top", "file": "tests/a.spec.ts", "tags": ["smoke"],
          "tests": [{"projectName": "functional", "status": "expected",
                     "results": [{"duration": 1500}]}]
        }],
        "suites": [{
          "title": "group", "file": "tests/a.spec.ts",
          "specs": [{
            "title": "inner", "file": "tests/a.spec.ts", "tags": [],
            "tests": [
              {"projectName": "functional", "status": "flaky",
               "results": [{"duration": 1000}, {"duration": 2000}]},
              {"projectName": "fidelity", "status": "skipped", "results": []}
            ]
          }]
        }]
      }],
      "errors": []
    }"#;

    #[test]
    fn reads_every_test_of_every_project_with_its_title_path() {
        let (tests, errors) = tests(REPORT).unwrap();
        assert!(!errors);
        let units: Vec<&str> = tests.iter().map(|t| t.unit.as_str()).collect();
        assert_eq!(
            units,
            [
                "[functional] › tests/a.spec.ts › top",
                "[functional] › tests/a.spec.ts › group › inner",
                "[fidelity] › tests/a.spec.ts › group › inner",
            ]
        );
        assert_eq!(tests[0].tags, ["smoke"]);
        assert_eq!(tests[0].status.as_deref(), Some("expected"));
        assert_eq!(tests[1].seconds, 3.0);
        assert_eq!(tests[2].status.as_deref(), Some("skipped"));
        assert_eq!(tests[0].file, "tests/a.spec.ts");
    }

    #[test]
    fn a_list_has_tests_without_outcomes_and_errors_say_the_run_broke() {
        let list = r#"{"suites":[{"title":"a.spec.ts","file":"tests/a.spec.ts","specs":[
            {"title":"t","file":"tests/a.spec.ts","tags":[],"tests":[{"projectName":"p","results":[]}]}]}],
            "errors":[{"message":"boom"}]}"#;
        let (tests, errors) = tests(list).unwrap();
        assert!(errors);
        assert_eq!(tests[0].status, None);
        assert_eq!(tests[0].unit, "[p] › tests/a.spec.ts › t");
    }

    #[test]
    fn hits_join_attempts_and_skip_tests_that_never_got_the_instrumented_app() {
        let dir = tempfile::tempdir().unwrap();
        let write = |name: &str, served: bool, slots: &str| {
            let text = format!(
                r#"{{"project":"p","file":"tests/a.spec.ts","titles":["g","{name}"],"served":{served},"slots":{slots}}}"#
            );
            fs::write(dir.path().join(format!("{name}-{slots}.json")), text).unwrap();
        };
        write("t", true, "[1,2]");
        write("t", true, "[2,5]");
        write("api", false, "[]");
        fs::write(
            dir.path().join("w-0.json"),
            r#"{"project":"p","file":"tests/a.spec.ts","titles":["g","w"],"served":true,"slots":[1,2,3],"startup":[1,2],"body":[2,3]}"#,
        )
        .unwrap();
        fs::write(dir.path().join("notes.txt"), "not a hit file").unwrap();
        let hits = hits(dir.path()).unwrap();
        assert_eq!(hits.len(), 2);
        // A file without windows counts all it ran as after landing.
        let t = &hits["[p] › tests/a.spec.ts › g › t"];
        assert!(t.startup.is_empty());
        assert_eq!(t.body.iter().copied().collect::<Vec<_>>(), [1, 2, 5]);
        let w = &hits["[p] › tests/a.spec.ts › g › w"];
        assert_eq!(w.startup.iter().copied().collect::<Vec<_>>(), [1, 2]);
        assert_eq!(w.body.iter().copied().collect::<Vec<_>>(), [2, 3]);
        assert!(super::hits(&dir.path().join("missing")).unwrap().is_empty());
    }
}
