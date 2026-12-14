//! Reads the event stream of `go test -json`: one JSON object per line.

use std::collections::HashMap;
use std::io::BufRead;

use anyhow::Result;
use serde::Deserialize;

use crate::stack::UnitResult;

#[derive(Deserialize, Default)]
#[serde(rename_all = "PascalCase", default)]
struct Event {
    action: String,
    package: String,
    test: String,
    elapsed: f64,
    output: String,
}

/// Collects the result of every package in the stream.
///
/// `show` receives what plain `go test` would print: one `ok` line for a passing package, and
/// everything a failing package printed. A package with no test files produces no result.
pub fn read(
    stream: impl BufRead,
    show: &mut dyn FnMut(&str),
) -> Result<HashMap<String, UnitResult>> {
    let mut results = HashMap::new();
    let mut output: HashMap<String, Vec<String>> = HashMap::new();
    for line in stream.lines() {
        let line = line?;
        let Ok(event) = serde_json::from_str::<Event>(&line) else {
            // Not an event: the toolchain talking directly.
            show(&format!("{line}\n"));
            continue;
        };
        match event.action.as_str() {
            "output" => output.entry(event.package).or_default().push(event.output),
            // Compiler messages; they name the package themselves.
            "build-output" => show(&event.output),
            "pass" | "fail" if event.test.is_empty() => {
                let passed = event.action == "pass";
                for text in output.remove(&event.package).unwrap_or_default() {
                    if !passed || text.starts_with("ok ") {
                        show(&text);
                    }
                }
                results.insert(
                    event.package,
                    UnitResult {
                        passed,
                        seconds: event.elapsed,
                        inputs: None,
                        shared: Vec::new(),
                    },
                );
            }
            _ => {}
        }
    }
    Ok(results)
}

#[cfg(test)]
mod tests {
    use super::*;

    const STREAM: &str = r#"{"Action":"start","Package":"m/a"}
{"Action":"output","Package":"m/a","Test":"TestA","Output":"=== RUN   TestA\n"}
{"Action":"pass","Package":"m/a","Test":"TestA","Elapsed":0.1}
{"Action":"output","Package":"m/a","Output":"PASS\n"}
{"Action":"output","Package":"m/a","Output":"ok  \tm/a\t0.210s\n"}
{"Action":"pass","Package":"m/a","Elapsed":0.21}
{"Action":"output","Package":"m/b","Test":"TestB","Output":"    b_test.go:9: boom\n"}
{"Action":"fail","Package":"m/b","Test":"TestB","Elapsed":0.3}
{"Action":"output","Package":"m/b","Output":"FAIL\tm/b\t0.300s\n"}
{"Action":"fail","Package":"m/b","Elapsed":0.3}
{"Action":"output","Package":"m/c","Output":"?   \tm/c\t[no test files]\n"}
{"Action":"skip","Package":"m/c","Elapsed":0}
{"ImportPath":"m/d [m/d.test]","Action":"build-output","Output":"d.go:3: undefined: x\n"}
{"Action":"fail","Package":"m/d","Elapsed":0}
warning: something from the toolchain
"#;

    #[test]
    fn packages_get_results_and_failures_keep_their_output() {
        let mut shown = String::new();
        let results = read(STREAM.as_bytes(), &mut |text| shown.push_str(text)).unwrap();

        assert_eq!(results.len(), 3);
        assert_eq!(
            results["m/a"],
            UnitResult {
                passed: true,
                seconds: 0.21,
                inputs: None,
                shared: Vec::new(),
            }
        );
        assert!(!results["m/b"].passed);
        assert!(!results["m/d"].passed);
        assert!(!results.contains_key("m/c"));
        assert_eq!(
            shown,
            "ok  \tm/a\t0.210s\n    b_test.go:9: boom\nFAIL\tm/b\t0.300s\nd.go:3: undefined: x\nwarning: something from the toolchain\n"
        );
    }
}
