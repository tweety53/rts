//! Reading source text the way the graph's rules need it: a form that ignores comments and
//! layout, globs, the blocks of a TypeScript file, YAML key paths and gateway routes.

use std::collections::BTreeMap;
use std::sync::LazyLock;

use regex::Regex;

fn re(pattern: &str) -> Regex {
    Regex::new(pattern).expect("a valid pattern")
}

/// What a file's key is made of. Code loses its comments and layout, SQL and YAML their comment
/// and blank lines, so an edit to either leaves the key as it was. Anything else is its bytes.
pub fn normalized(rel: &str, bytes: &[u8]) -> Vec<u8> {
    let ext = rel.rsplit('.').next().unwrap_or("");
    let Ok(text) = std::str::from_utf8(bytes) else {
        return bytes.to_vec();
    };
    match ext {
        "kt" | "kts" | "java" | "ts" | "tsx" | "js" | "mjs" => code_tokens(text).into_bytes(),
        "sql" => without_lines(text, |l| l.starts_with("--")).into_bytes(),
        "yml" | "yaml" => without_lines(text, |l| l.starts_with('#')).into_bytes(),
        _ => bytes.to_vec(),
    }
}

/// The lines that are not blank and not a comment, without trailing whitespace.
fn without_lines(text: &str, comment: impl Fn(&str) -> bool) -> String {
    let lines: Vec<&str> = text
        .lines()
        .map(str::trim_end)
        .filter(|l| !l.trim_start().is_empty() && !comment(l.trim_start()))
        .collect();
    lines.join("\n")
}

static TOKEN: LazyLock<Regex> = LazyLock::new(|| {
    re(concat!(
        r#""""[\s\S]*?"""|"(?:\\.|[^"\\])*"|'(?:\\.|[^'\\])*'|`(?:\\.|[^`\\])*`"#,
        r"|//[^\n]*|/\*[\s\S]*?\*/|\n|[ \t\r]+|->|\?:|&&|\|\||[A-Za-z_0-9]+|[^\s]",
    ))
});

/// Kotlin, Java or TypeScript as a token stream: strings verbatim, whitespace dropped, a line
/// break kept only where a statement could end on it, and comments dropped when they start a
/// line. A comment after code on its line stays: it could be a regular expression's slashes.
pub fn code_tokens(src: &str) -> String {
    let mut toks: Vec<&str> = Vec::new();
    for m in TOKEN.find_iter(src) {
        let t = m.as_str();
        if t.trim_matches([' ', '\t', '\r']).is_empty() {
            continue;
        }
        let comment = t.starts_with("//") || t.starts_with("/*");
        if comment && toks.last().is_none_or(|p| *p == "\n") {
            continue;
        }
        toks.push(t);
    }
    const OPENER: [&str; 16] = [
        "{", "(", "[", ",", "->", "=", ".", "+", "-", "*", "/", "&&", "||", "?:", ":", "\n",
    ];
    const CLOSER: [&str; 7] = ["}", ")", "]", ".", "?:", "&&", "||"];
    let mut out: Vec<&str> = Vec::with_capacity(toks.len());
    for (i, t) in toks.iter().enumerate() {
        if *t == "\n" {
            let after_opener = i == 0 || OPENER.contains(&toks[i - 1]);
            let before_closer = toks.get(i + 1).is_some_and(|n| CLOSER.contains(n));
            if after_opener || before_closer {
                continue;
            }
        }
        out.push(t);
    }
    out.join("\u{1}")
}

/// A glob of the graph: `**/` any directories, `**` anything, `*` within one segment, `{a,b}`
/// alternatives.
pub fn glob(pattern: &str) -> Regex {
    let alternatives: Vec<String> = expand_braces(pattern)
        .iter()
        .map(|g| glob_body(g))
        .collect();
    re(&format!("^(?:{})$", alternatives.join("|")))
}

fn expand_braces(g: &str) -> Vec<String> {
    let Some(open) = g.find('{') else {
        return vec![g.to_string()];
    };
    let Some(close) = g[open..].find('}').map(|c| open + c) else {
        return vec![g.to_string()];
    };
    g[open + 1..close]
        .split(',')
        .flat_map(|alt| expand_braces(&format!("{}{alt}{}", &g[..open], &g[close + 1..])))
        .collect()
}

fn glob_body(g: &str) -> String {
    let mut out = String::new();
    let mut rest = g;
    while !rest.is_empty() {
        if let Some(r) = rest.strip_prefix("**/") {
            out.push_str("(?:.*/)?");
            rest = r;
        } else if let Some(r) = rest.strip_prefix("**") {
            out.push_str(".*");
            rest = r;
        } else if let Some(r) = rest.strip_prefix('*') {
            out.push_str("[^/]*");
            rest = r;
        } else {
            let c = rest.chars().next().unwrap();
            out.push_str(&regex::escape(&c.to_string()));
            rest = &rest[c.len_utf8()..];
        }
    }
    out
}

/// The more literal characters a glob has, the more specific its owner.
pub fn literal_len(g: &str) -> usize {
    static WILD: LazyLock<Regex> = LazyLock::new(|| re(r"\*\*|\*|\{[^}]*\}"));
    WILD.replace_all(g, "").chars().count()
}

// ---------- TypeScript blocks ----------

/// Index of the `close` that ends the block opening at the first `open` at or after `i`.
/// Strings, comments and template literals are skipped; a template's `${...}` is matched
/// recursively.
pub fn block_end(t: &[u8], mut i: usize, open: u8, close: u8) -> usize {
    let mut depth = 0i32;
    while i < t.len() {
        let c = t[i];
        if c == b'/' && t.get(i + 1) == Some(&b'/') {
            match find(t, b"\n", i) {
                Some(n) => i = n,
                None => return t.len(),
            }
        } else if c == b'/' && t.get(i + 1) == Some(&b'*') {
            match find(t, b"*/", i) {
                Some(n) => i = n + 1,
                None => return t.len(),
            }
        } else if c == b'\'' || c == b'"' {
            i += 1;
            while i < t.len() && t[i] != c {
                if t[i] == b'\\' {
                    i += 1;
                }
                i += 1;
            }
        } else if c == b'`' {
            i += 1;
            while i < t.len() {
                if t[i] == b'\\' {
                    i += 2;
                    continue;
                }
                if t[i] == b'`' {
                    break;
                }
                if t[i] == b'$' && t.get(i + 1) == Some(&b'{') {
                    i = block_end(t, i + 1, b'{', b'}');
                }
                i += 1;
            }
        } else if c == open {
            depth += 1;
        } else if c == close {
            depth -= 1;
            if depth == 0 {
                return i;
            }
        }
        i += 1;
    }
    t.len()
}

fn find(t: &[u8], what: &[u8], from: usize) -> Option<usize> {
    t.get(from..)?
        .windows(what.len())
        .position(|w| w == what)
        .map(|p| p + from)
}

/// Index of the `{` opening a function body: after the balanced parameter list and any return
/// type. `i` when there is none.
pub fn body_start(t: &[u8], i: usize) -> usize {
    let Some(mut p) = find(t, b"(", i) else {
        return i;
    };
    let mut depth = 0i32;
    while p < t.len() {
        let c = t[p];
        if c == b'\'' || c == b'"' || c == b'`' {
            p += 1;
            while p < t.len() && t[p] != c {
                if t[p] == b'\\' {
                    p += 1;
                }
                p += 1;
            }
        } else if c == b'(' {
            depth += 1;
        } else if c == b')' {
            depth -= 1;
            if depth == 0 {
                break;
            }
        }
        p += 1;
    }
    let mut angle = 0i32;
    p += 1;
    while p < t.len() {
        match t[p] {
            b'<' => angle += 1,
            b'>' if t[p - 1] != b'=' => angle -= 1,
            b'{' if angle <= 0 => return p,
            _ => {}
        }
        p += 1;
    }
    i
}

/// Top-level function and arrow-constant definitions of a file, and its module-level tables
/// (`const SCENES = [...]`), by name.
pub fn helper_defs(t: &str) -> BTreeMap<String, String> {
    static DEF: LazyLock<Regex> = LazyLock::new(|| {
        re(
            r"(?m)^[ \t]*(?:export )?(?:async )?function (\w+)|^[ \t]*(?:export )?const (\w+) = (?:async )?\(",
        )
    });
    static TOP: LazyLock<Regex> = LazyLock::new(|| {
        re(r"(?m)^(?:export |async |function |const |let |test|interface |type |/\*\*)")
    });
    static TABLE: LazyLock<Regex> =
        LazyLock::new(|| re(r"(?m)^[ \t]*(?:export )?const (\w+)(?:\s*:[^=\n]+)?\s*=\s*([\[{])"));
    let b = t.as_bytes();
    let tops: Vec<usize> = TOP.find_iter(t).map(|m| m.start()).collect();
    let mut out = BTreeMap::new();
    for c in DEF.captures_iter(t) {
        let at = c.get(0).unwrap().start();
        let name = c.get(1).or(c.get(2)).unwrap().as_str();
        let next = tops.iter().copied().find(|x| *x > at).unwrap_or(t.len());
        let end = (block_end(b, body_start(b, at), b'{', b'}') + 1).min(next);
        out.insert(name.to_string(), slice(t, at, end));
    }
    for c in TABLE.captures_iter(t) {
        let name = &c[1];
        if out.contains_key(name) {
            continue;
        }
        let whole = c.get(0).unwrap();
        let (open, close) = if &c[2] == "[" {
            (b'[', b']')
        } else {
            (b'{', b'}')
        };
        let end = block_end(b, whole.end() - 1, open, close) + 1;
        out.insert(name.to_string(), slice(t, whole.start(), end));
    }
    out
}

/// A test of a spec: the line of its `test(` call (1-based), and the byte range from the start
/// of that line to the end of its callback body.
#[derive(Debug, PartialEq)]
pub struct SpecTest {
    pub line: usize,
    pub start: usize,
    pub end: usize,
}

/// The `{` opening the callback body of a `test(...)` or hook call starting at `at`.
fn callback_open(t: &str, at: usize) -> usize {
    static ARROW: LazyLock<Regex> = LazyLock::new(|| re(r"=>\s*\{"));
    match ARROW.find(&t[at..]) {
        Some(m) => at + m.end() - 1,
        None => t[at..].find('{').map_or(t.len(), |i| at + i),
    }
}

/// The tests of a spec: every line calling `test(`, `test.only(`, `test.skip(`, `test.fixme(` or
/// `test.fail(` with a literal title, or the same on a name bound to `test` (`import { test as
/// base }`, `const test = base.extend(...)`). `None` when a test's title is not a literal
/// (`test(id, ...)` in a loop): such a spec cannot be split.
pub fn spec_tests(t: &str) -> Option<Vec<SpecTest>> {
    static ALIAS: LazyLock<Regex> =
        LazyLock::new(|| re(r"\btest as (\w+)|\b(\w+)\s*=\s*\w+\.extend\b"));
    let mut names = vec!["test".to_string()];
    for c in ALIAS.captures_iter(t) {
        names.push(c.get(1).or(c.get(2)).unwrap().as_str().to_string());
    }
    let call = re(&format!(
        r"(?m)^[ \t]*(?:{})(?:\.(?:only|skip|fixme|fail))?\(\s*(\S)",
        names.join("|")
    ));
    let mut out = Vec::new();
    for c in call.captures_iter(t) {
        if !matches!(&c[1], "'" | "\"" | "`") {
            return None;
        }
        let m = c.get(0).unwrap();
        out.push(m);
    }
    Some(
        out.into_iter()
            .map(|m| {
                let end = (block_end(t.as_bytes(), callback_open(t, m.start()), b'{', b'}') + 1)
                    .min(t.len());
                SpecTest {
                    line: t[..m.start()].matches('\n').count() + 1,
                    start: m.start(),
                    end,
                }
            })
            .collect(),
    )
}

/// A spec's hooks (`test.beforeEach(...)` and the like), each up to the end of its callback.
pub fn hooks(t: &str) -> String {
    static HOOK: LazyLock<Regex> =
        LazyLock::new(|| re(r"\b\w+\.(?:beforeEach|beforeAll|afterEach|afterAll)\("));
    HOOK.find_iter(t)
        .map(|m| {
            let end =
                (block_end(t.as_bytes(), callback_open(t, m.start()), b'{', b'}') + 1).min(t.len());
            slice(t, m.start(), end)
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// `t[from..to]`, clamped to the text and to character boundaries.
fn slice(t: &str, from: usize, to: usize) -> String {
    let mut to = to.min(t.len());
    while !t.is_char_boundary(to) {
        to -= 1;
    }
    t.get(from..to).unwrap_or("").to_string()
}

/// The text without its comments, as the helper reach reads it.
pub fn no_comments(t: &str) -> String {
    static BLOCK: LazyLock<Regex> = LazyLock::new(|| re(r"/\*[\s\S]*?\*/"));
    static LINE: LazyLock<Regex> = LazyLock::new(|| re(r"(?m)(^|[^:])//.*$"));
    let t = BLOCK.replace_all(t, "");
    LINE.replace_all(&t, "$1").into_owned()
}

// ---------- YAML ----------

/// The key path of a 0-based line: its own key and the keys of the lines it is nested in.
pub fn yaml_key(lines: &[&str], line: usize) -> String {
    static KEY: LazyLock<Regex> =
        LazyLock::new(|| re(r#"^(\s*)(-\s*)?['"]?([^'":#\s][^'":]*?)['"]?:(\s|$)"#));
    let mut chain: Vec<&str> = Vec::new();
    let mut indent = usize::MAX;
    if let Some(c) = KEY.captures(lines[line]) {
        chain.push(c.get(3).unwrap().as_str());
        indent = c[1].len();
    }
    for l in lines[..line].iter().rev() {
        if let Some(c) = KEY.captures(l)
            && c[1].len() < indent
        {
            chain.insert(0, c.get(3).unwrap().as_str());
            indent = c[1].len();
        }
    }
    chain.join(".")
}

/// A route of the gateway's `application.yml`.
pub struct Route {
    pub id: String,
    pub uri: String,
    pub paths: Vec<String>,
    globs: Vec<Regex>,
}

pub fn gateway_routes(text: &str) -> Vec<Route> {
    static ID: LazyLock<Regex> = LazyLock::new(|| re(r"^\s*-\s*id:\s*(\S+)"));
    static URI: LazyLock<Regex> = LazyLock::new(|| re(r"^\s*uri:\s*(\S+)"));
    static PATH: LazyLock<Regex> = LazyLock::new(|| re(r"Path=(\S+)"));
    static ENDS: LazyLock<Regex> = LazyLock::new(|| re(r"^\s{0,10}\S"));
    let mut out: Vec<Route> = Vec::new();
    let mut open = false;
    for l in text.lines() {
        if let Some(c) = ID.captures(l) {
            out.push(Route {
                id: c[1].to_string(),
                uri: String::new(),
                paths: Vec::new(),
                globs: Vec::new(),
            });
            open = true;
            continue;
        }
        if !open {
            continue;
        }
        let deep = l.len() - l.trim_start().len() >= 12;
        if ENDS.is_match(l) && !l.trim_start().starts_with('-') && !deep {
            open = false;
            continue;
        }
        let route = out.last_mut().unwrap();
        if let Some(c) = URI.captures(l) {
            route.uri = c[1].to_string();
        }
        if let Some(c) = PATH.captures(l) {
            for p in c[1].split(',') {
                route.paths.push(p.to_string());
                route.globs.push(glob(p));
            }
        }
    }
    out
}

/// The route that serves a path: the first one with a matching `Path=` predicate.
pub fn route_of<'a>(routes: &'a [Route], path: &str) -> Option<&'a Route> {
    routes
        .iter()
        .find(|r| r.globs.iter().any(|g| g.is_match(path)))
}

// ---------- Kotlin declarations ----------

/// The lines of a Kotlin file grouped by the top-level declaration they belong to, in order of
/// first appearance; `None` for the lines above the first one. A declaration's doc comment and
/// annotations belong to it.
pub fn kotlin_declarations(text: &str) -> Vec<(Option<String>, String)> {
    static DECL: LazyLock<Regex> = LazyLock::new(|| {
        re(concat!(
            r"^(?:@\w+(?:\([^)]*\))?\s+)*(?:(?:public|internal|private|protected|inline|data|sealed|enum|abstract|open|const|value|annotation|fun interface)\s+)*",
            r"(?:fun|class|object|interface|val|var|typealias)\s+(?:<[^>]*>\s*)?(?:[\w.]+\.)?(\w+)",
        ))
    });
    static LEAD: LazyLock<Regex> = LazyLock::new(|| re(r"^(/\*\*| \*|@| \*/)"));
    let lines: Vec<&str> = text.split('\n').collect();
    let mut owner: Vec<Option<&str>> = Vec::with_capacity(lines.len());
    let mut current = None;
    for l in &lines {
        if l.starts_with(|c: char| !c.is_whitespace())
            && let Some(c) = DECL.captures(l)
        {
            current = Some(c.get(1).unwrap().as_str());
        }
        owner.push(current);
    }
    for i in (0..lines.len().saturating_sub(1)).rev() {
        if LEAD.is_match(lines[i]) && owner[i + 1].is_some() && owner[i + 1] != owner[i] {
            owner[i] = owner[i + 1];
        }
    }
    let mut groups: Vec<(Option<String>, String)> = Vec::new();
    for (line, name) in lines.iter().zip(owner) {
        let name = name.map(String::from);
        match groups.iter_mut().find(|(n, _)| *n == name) {
            Some((_, text)) => {
                text.push('\n');
                text.push_str(line);
            }
            None => groups.push((name, line.to_string())),
        }
    }
    groups
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tests_are_the_test_calls_with_their_callback_bodies() {
        let t = "import x from './x';\ntest.describe('d', () => {\n  test.beforeEach(async () => { a(); });\n  test('a', async ({ page }) => {\n    one();\n  });\n  test.skip(`b`, async () => { two(); });\n});\n";
        let found: Vec<(usize, &str)> = spec_tests(t)
            .unwrap()
            .iter()
            .map(|x| (x.line, &t[x.start..x.end]))
            .collect();
        assert_eq!(
            found,
            [
                (4, "  test('a', async ({ page }) => {\n    one();\n  }"),
                (7, "  test.skip(`b`, async () => { two(); }"),
            ]
        );
        assert_eq!(hooks(t), "test.beforeEach(async () => { a(); }");
        // A name bound to `test` declares tests too; a title that is not a literal cannot be
        // told apart.
        let t = "import { test as base } from '../fixtures';\nbase('a', async () => {});\n";
        assert_eq!(spec_tests(t).unwrap().len(), 1);
        let t = "for (const id of IDS) {\n  test(id, async () => {});\n}\n";
        assert_eq!(spec_tests(t), None);
    }

    fn same(a: &str, b: &str, name: &str) -> bool {
        normalized(name, a.as_bytes()) == normalized(name, b.as_bytes())
    }

    #[test]
    fn comment_and_layout_edits_keep_the_normalized_form() {
        let kt = "fun a(x: Int) = x + 1\n\nfun b() {\n    call(1, 2)\n}\n";
        assert!(same(
            kt,
            "/** Adds one. */\nfun a(x: Int) = x + 1\n// a note\nfun b() {\n  call(\n    1,\n    2,\n  )\n}\n"
                .replace(",\n  )", "\n  )")
                .as_str(),
            "A.kt"
        ));
        assert!(same(
            kt,
            "fun a(x: Int) = x + 1\n/*\n * block\n */\nfun b() { call(1, 2) }\n",
            "A.kt"
        ));
        assert!(!same(kt, &kt.replace("x + 1", "x + 2"), "A.kt"));
        // A line break where a statement could end is not layout.
        assert!(!same("val a = b\nc()", "val a = b c()", "A.kt"));
        // Strings are verbatim, comment marks inside them too.
        assert!(!same(r#"val s = "a // b""#, r#"val s = "a // c""#, "A.kt"));
        // A comment after code on its line stays.
        assert!(!same("val r = 1 // x", "val r = 1 // y", "a.ts"));
    }

    #[test]
    fn sql_and_yaml_lose_comment_and_blank_lines_only() {
        assert!(same(
            "-- why\nUPDATE t SET a = 1;\n",
            "UPDATE t SET a = 1;\n\n",
            "V1__x.sql"
        ));
        assert!(!same(
            "UPDATE t SET a = 1;",
            "UPDATE t SET a = 2;",
            "V1__x.sql"
        ));
        assert!(same("a:\n  # c\n  b: 1\n", "a:\n  b: 1\n", "x.yml"));
        assert!(!same("a:\n  b: 1\n", "a:\nb: 1\n", "x.yml"));
        assert!(!same("{\"a\": 1}", "{\"a\":  1}", "x.json"));
    }

    #[test]
    fn globs_match_as_the_graph_writes_them() {
        assert!(glob("fe:shared/**/ui/*.kt").is_match("fe:shared/a/b/ui/X.kt"));
        assert!(glob("fe:shared/**/ui/*.kt").is_match("fe:shared/ui/X.kt"));
        assert!(!glob("fe:shared/**/ui/*.kt").is_match("fe:shared/ui/a/X.kt"));
        assert!(glob("adm:*.{ts,json}").is_match("adm:a.json"));
        assert!(!glob("adm:*.{ts,json}").is_match("adm:a.css"));
        assert!(glob("be:src/**").is_match("be:src/a/b.kt"));
        assert_eq!(literal_len("fe:a/**/b/*.kt"), 11);
        assert_eq!(literal_len("adm:*.{ts,json}"), 5);
    }

    #[test]
    fn helper_definitions_end_where_their_body_closes() {
        let t = "import x from './x';\n\nexport async function open(page: Page): Promise<void> {\n  if (a) { b('}'); }\n  await page.goto(`/api/${id}`);\n}\n\nconst ROWS = [\n  { run: open },\n];\n\nexport const tap = async (p) => {\n  p.click();\n};\n";
        let defs = helper_defs(t);
        assert_eq!(defs.keys().collect::<Vec<_>>(), vec!["ROWS", "open", "tap"]);
        assert!(defs["open"].ends_with("`/api/${id}`);\n}"));
        assert_eq!(defs["ROWS"], "const ROWS = [\n  { run: open },\n]");
        assert!(defs["tap"].ends_with("p.click();\n}"));
    }

    #[test]
    fn yaml_keys_follow_indentation() {
        let lines = vec![
            "spring:",
            "  servlet:",
            "    multipart:",
            "      max-file-size: 8MB",
            "app:",
            "  x: 1",
        ];
        assert_eq!(
            yaml_key(&lines, 3),
            "spring.servlet.multipart.max-file-size"
        );
        assert_eq!(yaml_key(&lines, 5), "app.x");
    }

    #[test]
    fn gateway_routes_carry_their_paths_and_target() {
        let yml = "spring:\n  cloud:\n          routes:\n            - id: auth\n              uri: http://a\n              predicates:\n                - Path=/api/auth/login,/api/auth/register\n            - id: backend\n              uri: http://b\n              predicates:\n                - Path=/api/**\n  other: 1\n";
        let routes = gateway_routes(yml);
        assert_eq!(routes.len(), 2);
        assert_eq!(
            routes[0].paths,
            vec!["/api/auth/login", "/api/auth/register"]
        );
        assert_eq!(routes[1].uri, "http://b");
        assert_eq!(route_of(&routes, "/api/x/y").unwrap().id, "backend");
        assert_eq!(route_of(&routes, "/api/auth/login").unwrap().id, "auth");
    }

    #[test]
    fn kotlin_lines_belong_to_their_top_level_declaration() {
        let kt = "package a\n\nimport b\n\n/** Doc. */\n@Composable\nfun One() {\n    x()\n}\n\nprivate val two = 2\n";
        let groups = kotlin_declarations(kt);
        let names: Vec<Option<&str>> = groups.iter().map(|(n, _)| n.as_deref()).collect();
        assert_eq!(names, vec![None, Some("One"), Some("two")]);
        assert!(
            groups[1]
                .1
                .starts_with("/** Doc. */\n@Composable\nfun One()")
        );
    }
}
