//! Reads the JUnit XML reports a Gradle test task writes, one file per test class.

use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::time::SystemTime;

use anyhow::{Context, Result, bail};

use crate::stack::UnitResult;

/// Results by top-level test class (dotted name); nested classes count toward their parent.
/// Reports last written before `since` belong to an earlier run and are ignored.
pub fn read(dir: &Path, since: Option<SystemTime>) -> Result<HashMap<String, UnitResult>> {
    let mut out: HashMap<String, UnitResult> = HashMap::new();
    if !dir.is_dir() {
        return Ok(out);
    }
    for entry in fs::read_dir(dir).with_context(|| format!("listing {}", dir.display()))? {
        let entry = entry?;
        let path = entry.path();
        if path.extension().is_none_or(|e| e != "xml") {
            continue;
        }
        if since.is_some_and(|s| {
            entry
                .metadata()
                .and_then(|m| m.modified())
                .is_ok_and(|m| m < s)
        }) {
            continue;
        }
        let text =
            fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
        let (class, result) =
            parse(&text).with_context(|| format!("parsing {}", path.display()))?;
        let total = out.entry(class).or_insert(UnitResult {
            passed: true,
            seconds: 0.0,
            inputs: None,
            shared: Vec::new(),
        });
        total.passed &= result.passed;
        total.seconds += result.seconds;
    }
    Ok(out)
}

fn parse(text: &str) -> Result<(String, UnitResult)> {
    let doc = roxmltree::Document::parse(text)?;
    let suite = doc.root_element();
    if !suite.has_tag_name("testsuite") {
        bail!(
            "root element is <{}>, not <testsuite>",
            suite.tag_name().name()
        );
    }
    let count = |name: &str| -> Result<u32> {
        let value = suite
            .attribute(name)
            .with_context(|| format!("missing attribute {name}"))?;
        value.parse().with_context(|| format!("attribute {name}"))
    };
    // Kotlin multiplatform names the suite `Class[target]` without the package; the testcases
    // carry the dotted class name.
    let name = match suite
        .children()
        .find(|n| n.has_tag_name("testcase"))
        .and_then(|n| n.attribute("classname"))
    {
        Some(classname) => classname,
        None => {
            let name = suite.attribute("name").context("missing attribute name")?;
            name.split('[').next().unwrap_or(name)
        }
    };
    let top_level = name.split('$').next().unwrap_or(name).to_string();
    let result = UnitResult {
        passed: count("failures")? == 0 && count("errors")? == 0,
        seconds: suite
            .attribute("time")
            .and_then(|t| t.parse().ok())
            .unwrap_or(0.0),
        inputs: None,
        shared: Vec::new(),
    };
    Ok((top_level, result))
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    fn report(name: &str, tests: u32, failures: u32) -> String {
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<testsuite name="{name}" tests="{tests}" skipped="0" failures="{failures}" errors="0" time="1.5">
  <testcase name="works()" classname="{name}" time="1.5"/>
  <system-out><![CDATA[log line]]></system-out>
</testsuite>"#
        )
    }

    #[test]
    fn nested_classes_count_toward_their_top_level_class() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join("TEST-app.FooTest.xml"),
            report("app.FooTest", 2, 0),
        )
        .unwrap();
        fs::write(
            dir.path().join("TEST-app.FooTest$Inner.xml"),
            report("app.FooTest$Inner", 3, 1),
        )
        .unwrap();
        fs::write(
            dir.path().join("TEST-app.BarTest.xml"),
            report("app.BarTest", 1, 0),
        )
        .unwrap();
        fs::write(dir.path().join("notes.txt"), "ignored").unwrap();

        let results = read(dir.path(), None).unwrap();

        assert_eq!(results.len(), 2);
        assert_eq!(
            results["app.FooTest"],
            UnitResult {
                passed: false,
                seconds: 3.0,
                inputs: None,
                shared: Vec::new(),
            }
        );
        assert!(results["app.BarTest"].passed);
    }

    #[test]
    fn a_target_suffixed_suite_name_takes_its_package_from_the_testcases() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join("TEST-app.FooTest.xml"),
            r#"<testsuite name="FooTest[desktop]" tests="1" skipped="0" failures="0" errors="0" time="0.2">
  <testcase name="works[desktop]" classname="app.FooTest" time="0.2"/>
</testsuite>"#,
        )
        .unwrap();

        let results = read(dir.path(), None).unwrap();

        assert_eq!(results.keys().collect::<Vec<_>>(), ["app.FooTest"]);
    }

    #[test]
    fn reports_from_an_earlier_run_are_ignored() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join("TEST-app.FooTest.xml"),
            report("app.FooTest", 1, 0),
        )
        .unwrap();

        let later = SystemTime::now() + Duration::from_secs(60);
        assert!(read(dir.path(), Some(later)).unwrap().is_empty());
        let earlier = SystemTime::now() - Duration::from_secs(60);
        assert_eq!(read(dir.path(), Some(earlier)).unwrap().len(), 1);
    }

    #[test]
    fn a_missing_directory_has_no_results() {
        assert!(
            read(Path::new("/nonexistent/rts"), None)
                .unwrap()
                .is_empty()
        );
    }
}
