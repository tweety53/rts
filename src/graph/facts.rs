//! What a spec names, read from its text and the helpers it calls: the endpoints, test tags and
//! rooms that link it to graph nodes beyond its hand-written ones.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::LazyLock;

use regex::Regex;

use super::text::no_comments;

fn re(pattern: &str) -> Regex {
    Regex::new(pattern).expect("a valid pattern")
}

#[derive(Debug, Default, PartialEq)]
pub struct Facts {
    /// Paths under `/api` or `/admin`, variables as `{}`.
    pub endpoints: BTreeSet<String>,
    /// Test tags, and `screen_<room>` for every room it expects or `signInAt` starts it on.
    pub tags: BTreeSet<String>,
}

/// The facts of a spec: its own text plus the bodies of the helpers it reaches. `plumbing`
/// names helpers every spec runs (sign-in, waits); they are not followed.
pub fn of_spec(
    text: &str,
    local: &BTreeMap<String, String>,
    shared: &BTreeMap<String, String>,
    plumbing: &BTreeSet<String>,
) -> Facts {
    let body = reach(text, local, shared, plumbing);
    let all = format!("{text}{body}");
    static LIT: LazyLock<Regex> =
        LazyLock::new(|| re(r#"[`'"](?:\$\{\w+\})?(/(?:api|admin)/[^`'"?\s]*)"#));
    static TAG: LazyLock<Regex> =
        LazyLock::new(|| re(r#"['"`]((?:screen_)?[a-z][a-z0-9]*_[a-z0-9_]+)"#));
    static ROOM: LazyLock<Regex> =
        LazyLock::new(|| re(r#"(?:expectRoom\(\s*\w+|\bsignInAt\(\s*\w+,\s*\w+),\s*['"`](\w+)"#));
    let mut facts = Facts::default();
    for c in LIT.captures_iter(&all) {
        facts.endpoints.insert(endpoint(&c[1]));
    }
    for c in TAG.captures_iter(&all) {
        facts.tags.insert(c[1].to_string());
    }
    for c in ROOM.captures_iter(&all) {
        facts.tags.insert(format!("screen_{}", &c[1]));
    }
    facts
}

/// A path literal as an endpoint: `${...}` and `{name}` segments as `{}`, without a trailing
/// wildcard or slash.
fn endpoint(path: &str) -> String {
    static VAR: LazyLock<Regex> = LazyLock::new(|| re(r"\$\{[^}]+\}"));
    static NAMED: LazyLock<Regex> = LazyLock::new(|| re(r"/\{[a-zA-Z]+\}"));
    let p = VAR.replace_all(path, "{}");
    let p = NAMED.replace_all(&p, "/{}");
    let p = p.trim_end_matches('*');
    p.strip_suffix('/').unwrap_or(p).to_string()
}

/// The bodies of every helper the text calls, followed through the helpers they call. A local
/// helper is also reached when passed by name (`{ run: step }`).
pub fn reach(
    text: &str,
    local: &BTreeMap<String, String>,
    shared: &BTreeMap<String, String>,
    plumbing: &BTreeSet<String>,
) -> String {
    let mut seen: BTreeSet<(bool, &str)> = BTreeSet::new();
    let mut stack: Vec<(bool, &str)> = called(text, local, true)
        .into_iter()
        .map(|n| (true, n))
        .chain(called(text, shared, false).into_iter().map(|n| (false, n)))
        .collect();
    let mut body = String::new();
    while let Some((is_local, name)) = stack.pop() {
        if plumbing.contains(name) || !seen.insert((is_local, name)) {
            continue;
        }
        let src = if is_local {
            &local[name]
        } else {
            &shared[name]
        };
        body.push('\n');
        body.push_str(src);
        stack.extend(
            called(src, local, true)
                .into_iter()
                .filter(|n| *n != name)
                .map(|n| (true, n)),
        );
        stack.extend(
            called(src, shared, false)
                .into_iter()
                .filter(|n| *n != name)
                .map(|n| (false, n)),
        );
    }
    body
}

/// Names of `pool` the text calls (`name(`), or, `by_name`, mentions other than as an object key.
fn called<'a>(text: &str, pool: &'a BTreeMap<String, String>, by_name: bool) -> Vec<&'a str> {
    static WORD: LazyLock<Regex> = LazyLock::new(|| re(r"[A-Za-z_$][\w$]*"));
    let text = no_comments(text);
    let b = text.as_bytes();
    let mut out: BTreeSet<&str> = BTreeSet::new();
    for m in WORD.find_iter(&text) {
        let Some((name, _)) = pool.get_key_value(m.as_str()) else {
            continue;
        };
        if m.start() > 0 && (b[m.start() - 1] == b'.' || is_word(b[m.start() - 1])) {
            continue;
        }
        let rest = text[m.end()..].trim_start();
        let hit = if by_name {
            !rest.starts_with(':')
        } else {
            b.get(m.end()) == Some(&b'(')
        };
        if hit {
            out.insert(name.as_str());
        }
    }
    out.into_iter().collect()
}

fn is_word(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_'
}

/// The literal prefixes of the test tags a frontend file declares: `testTag("...")` literals and
/// tag-shaped `const val` strings, each up to its first `$` template.
pub fn tag_prefixes(text: &str) -> Vec<String> {
    static TEST_TAG: LazyLock<Regex> = LazyLock::new(|| re(r#"testTag\("([^"]*)""#));
    static CONST: LazyLock<Regex> = LazyLock::new(|| re(r#"const val \w+ = "([^"]*)""#));
    static SHAPED: LazyLock<Regex> = LazyLock::new(|| re(r"^[a-z][a-z0-9]*_"));
    TEST_TAG
        .captures_iter(text)
        .map(|c| c[1].to_string())
        .chain(
            CONST
                .captures_iter(text)
                .map(|c| c[1].to_string())
                .filter(|v| SHAPED.is_match(v)),
        )
        .map(|tag| tag.split('$').next().unwrap_or("").to_string())
        .filter(|p| !p.is_empty())
        .collect()
}

/// Whether a spec's tag names what a declared tag prefix stands for.
pub fn tag_matches(tag: &str, prefix: &str) -> bool {
    prefix.len() > 3
        && (tag == prefix
            || tag.starts_with(prefix)
            || (prefix.starts_with(tag) && tag.ends_with('_')))
}

/// Sign-in, registration, account and admin-user plumbing every spec runs, and paths built from
/// variables right after their prefix: none of them links a spec to a feature.
pub fn is_shell_endpoint(e: &str) -> bool {
    const SHELL: [&str; 5] = [
        "/admin/auth",
        "/admin/invites",
        "/admin/admin-user",
        "/api/client-errors",
        "/api/dev",
    ];
    if SHELL.iter().any(|s| e.starts_with(s)) {
        return true;
    }
    if let Some(rest) = e.strip_prefix("/api/auth/")
        && !(rest == "setup" || rest.starts_with("setup/"))
    {
        return true;
    }
    ["/api", "/admin"]
        .iter()
        .any(|p| e == *p || e.starts_with(&format!("{p}/{{}}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn defs(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(n, s)| (n.to_string(), s.to_string()))
            .collect()
    }

    #[test]
    fn a_spec_names_what_it_and_its_feature_helpers_name() {
        let shared = defs(&[
            (
                "openPlan",
                "function openPlan(p) { goto(`${API}/api/cardio-workouts/${id}/`); tap('cardio_row_x'); deep(p) }",
            ),
            ("deep", "function deep(p) { get('/api/week') }"),
            ("signIn", "function signIn(p) { post('/api/profile/me') }"),
            ("unused", "function unused() { get('/api/friends') }"),
        ]);
        let local = defs(&[(
            "step",
            "function step() { get('/admin/templates/{templateId}') }",
        )]);
        let plumbing = BTreeSet::from(["signIn".to_string()]);
        let spec = "test('x', async () => { await signIn(p); await openPlan(p); run({ run: step }); await expectRoom(page, 'home'); x.unused(); // openPlan\n });";
        let facts = of_spec(spec, &local, &shared, &plumbing);
        assert_eq!(
            facts.endpoints,
            BTreeSet::from([
                "/admin/templates/{}".to_string(),
                "/api/cardio-workouts/{}".to_string(),
                "/api/week".to_string(),
            ])
        );
        assert_eq!(
            facts.tags,
            BTreeSet::from(["cardio_row_x".to_string(), "screen_home".to_string()])
        );
    }

    #[test]
    fn a_test_starting_on_a_room_through_sign_in_at_names_that_room() {
        let plumbing = BTreeSet::from(["signInAt".to_string()]);
        let spec = "test('x', async () => { await signInAt(page, user, 'settings', id); await signInOnFrame(page, user, 'kan-1/FV0'); });";
        let facts = of_spec(spec, &BTreeMap::new(), &BTreeMap::new(), &plumbing);
        assert_eq!(facts.tags, BTreeSet::from(["screen_settings".to_string()]));
    }

    #[test]
    fn declared_tags_are_read_up_to_their_template() {
        let kt = r#"Modifier.testTag("plan_row_$id") ; const val PLAN_TAG = "plan_title"; const val OTHER = "Plain""#;
        assert_eq!(tag_prefixes(kt), vec!["plan_row_", "plan_title"]);
        assert!(tag_matches("plan_row_3", "plan_row_"));
        assert!(tag_matches("plan_", "plan_row_"));
        assert!(!tag_matches("row", "row"));
    }

    #[test]
    fn shell_endpoints_link_nothing() {
        assert!(is_shell_endpoint("/api/auth/login"));
        assert!(!is_shell_endpoint("/api/auth/setup/profile"));
        assert!(is_shell_endpoint("/api/{}/x"));
        assert!(is_shell_endpoint("/admin/invites/3"));
        assert!(!is_shell_endpoint("/api/week"));
    }
}
