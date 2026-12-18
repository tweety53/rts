//! What must hold of the graph before its answer can be trusted. `analyze`, `select` and `run`
//! refuse to go on while any of it fails.

use std::collections::BTreeSet;
use std::sync::LazyLock;

use regex::Regex;

use super::facts;
use super::model::{INERT, PW, Project};

fn re(pattern: &str) -> Regex {
    Regex::new(pattern).expect("a valid pattern")
}

/// The files of each checkout that need an owner: main sources and build files. Migrations are
/// owned through their tables; specs, their assets and helpers belong to the suite.
fn needs_owner(prefix: &str, rel: &str) -> bool {
    static SOURCES: LazyLock<[(&str, Regex); 4]> = LazyLock::new(|| {
        [
            (
                "fe",
                re(
                    r"^(shared|webApp)/src/|(^|/)build\.gradle\.kts$|^settings\.gradle\.kts$|^gradle/",
                ),
            ),
            (
                "be",
                re(
                    r"^src/(app|gateway)/src/main/|(^|/)build\.gradle\.kts$|^settings\.gradle\.kts$|^gradle/|^buildSrc/",
                ),
            ),
            ("adm", re(r"\.(tsx?|mjs|json|css)$")),
            (PW, re(r".")),
        ]
    });
    SOURCES.iter().any(|(p, r)| *p == prefix && r.is_match(rel))
        && !INERT.is_match(rel)
        && !(prefix == "be" && rel.contains("/db/migration/") && rel.ends_with(".sql"))
}

/// Every failure, one line each.
pub fn check(project: &Project) -> Vec<String> {
    let graph = &project.graph;
    let mut errors = Vec::new();
    for checkout in &project.checkouts {
        for rel in &checkout.files {
            let prefix = checkout.prefix.as_str();
            if !needs_owner(prefix, rel) || (prefix == PW && project.suite_file(rel)) {
                continue;
            }
            if graph.owners_of(&format!("{prefix}:{rel}")).is_empty() {
                errors.push(format!("unowned {prefix}:{rel}"));
            }
        }
    }
    errors.extend(unowned_routes(project));
    for spec in &project.spec_files {
        if !graph.specs.contains_key(spec) {
            errors.push(format!("spec {spec} has no entry in the graph's \"specs\""));
        }
    }
    for (spec, links) in &graph.specs {
        if !project.spec_files.contains(spec) {
            errors.push(format!("the graph's \"specs\" names a missing spec {spec}"));
            continue;
        }
        for link in links {
            if !graph.nodes.contains_key(link) {
                errors.push(format!("spec {spec}: unknown node {link}"));
            }
        }
        let spec_facts = project.spec_facts(spec);
        let closure = project.closure(spec, &spec_facts);
        let feature = closure.iter().any(|x| {
            *x == "harness" || (*x != "vis:theme" && graph.nodes.get(*x).is_some_and(|n| !n.probe))
        });
        if !feature {
            errors.push(format!("spec {spec} reaches no feature node"));
        }
        for e in &spec_facts.endpoints {
            if !facts::is_shell_endpoint(e) && graph.endpoint_nodes(e).is_empty() {
                errors.push(format!(
                    "spec {spec}: endpoint {e} matches no endpoint node"
                ));
            }
        }
    }
    for (id, node) in &graph.nodes {
        for named in &node.named {
            let spec = named.split(':').next().unwrap_or("");
            if !project.spec_files.iter().any(|s| s == spec) {
                errors.push(format!("node {id} names a missing spec {named}"));
            }
        }
    }
    let unique: BTreeSet<String> = errors.into_iter().collect();
    unique.into_iter().collect()
}

/// Every route a backend controller maps, outside the sign-in plumbing, has an endpoint node.
fn unowned_routes(project: &Project) -> Vec<String> {
    static BASE: LazyLock<Regex> =
        LazyLock::new(|| re(r#"@RequestMapping\(\s*(?:value\s*=\s*)?"([^"]*)""#));
    static MAPPING: LazyLock<Regex> = LazyLock::new(|| {
        re(
            r#"@(?:Get|Post|Put|Patch|Delete)Mapping(?:\(\s*(?:value\s*=\s*)?(?:"([^"]*)")?[^)]*\))?"#,
        )
    });
    static VAR: LazyLock<Regex> = LazyLock::new(|| re(r"\{\w+\}"));
    let mut errors = Vec::new();
    for (file, text) in &project.be_texts {
        if !file.ends_with("Controller.kt") {
            continue;
        }
        let base = BASE
            .captures(text)
            .map_or("", |c| c.get(1).unwrap().as_str());
        for c in MAPPING.captures_iter(text) {
            let path = format!("{base}{}", c.get(1).map_or("", |m| m.as_str()));
            let route = VAR.replace_all(&path, "x");
            if facts::is_shell_endpoint(&route) {
                continue;
            }
            if project.graph.endpoint_nodes(&route).is_empty() {
                let name = file.rsplit('/').next().unwrap_or(file);
                errors.push(format!("route {route} ({name}) has no endpoint node"));
            }
        }
    }
    errors
}

#[cfg(test)]
mod tests {
    use super::super::model::testkit::Fixture;
    use super::*;

    fn lint(fixture: &Fixture) -> Vec<String> {
        check(&fixture.project().unwrap())
    }

    #[test]
    fn the_fixture_is_clean() {
        assert_eq!(lint(&Fixture::new()), Vec::<String>::new());
    }

    #[test]
    fn an_unowned_source_file_fails() {
        let f = Fixture::new();
        f.write("fe/shared/src/other/Thing.kt", "fun thing() {}\n");
        // Outside the sources, and test code: no owner needed.
        f.write("fe/README.txt", "x");
        f.write("be/src/app/src/test/kotlin/ATest.kt", "x");
        assert_eq!(lint(&f), vec!["unowned fe:shared/src/other/Thing.kt"]);
    }

    #[test]
    fn a_route_without_an_endpoint_node_fails() {
        let f = Fixture::new();
        f.write(
            "be/src/app/src/main/kotlin/plan/NotesController.kt",
            "@RequestMapping(\"/api/notes\")\nclass NotesController { @GetMapping(\"/{id}\") fun one() {} }\n",
        );
        assert_eq!(
            lint(&f),
            vec!["route /api/notes/x (NotesController.kt) has no endpoint node"]
        );
    }

    #[test]
    fn specs_must_be_listed_and_reach_a_feature() {
        let f = Fixture::new();
        f.write("pw/tests/new.spec.ts", "test('n', async () => {});\n");
        f.write(
            "pw/rts/graph.json",
            &super::super::model::testkit::GRAPH.replace(
                "\"tests/shell.spec.ts\": [\"harness\"]",
                "\"tests/shell.spec.ts\": [\"probe:shell\"], \"tests/gone.spec.ts\": [\"nope\"]",
            ),
        );
        f.write(
            "pw/tests/body.spec.ts",
            "test('b', async () => { await get('/api/unknown'); });\n",
        );
        assert_eq!(
            lint(&f),
            vec![
                "spec tests/body.spec.ts: endpoint /api/unknown matches no endpoint node",
                "spec tests/new.spec.ts has no entry in the graph's \"specs\"",
                "spec tests/shell.spec.ts reaches no feature node",
                "the graph's \"specs\" names a missing spec tests/gone.spec.ts",
            ]
        );
    }
}
