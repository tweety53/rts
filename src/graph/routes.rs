//! Backend Kotlin by route: which routes a piece of backend code serves, and which specs call a
//! route. A piece is a member function, or, outside any, the top-level declaration around it.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::LazyLock;

use regex::Regex;

use super::text::no_comments;

fn re(pattern: &str) -> Regex {
    Regex::new(pattern).expect("a valid pattern")
}

static MEMBER: LazyLock<Regex> = LazyLock::new(|| {
    re(concat!(
        r"^(\s*)(?:@\w+(?:\([^)]*\))?\s+)*(?:(?:override|private|internal|public|protected|open|suspend|inline|operator)\s+)*",
        r"fun\s+(?:<[^>]*>\s*)?(?:[\w.<>, ?*]+\.)?(\w+)\s*\(",
    ))
});
static TOP: LazyLock<Regex> = LazyLock::new(|| {
    re(concat!(
        r"^(?:@\w+(?:\([^)]*\))?\s+)*(?:(?:public|internal|private|data|sealed|enum|abstract|open|value|annotation)\s+)*(?:class|object|interface|typealias)\s+(\w+)",
        r"|^(?:(?:public|internal|private|inline)\s+)*fun\s+(?:<[^>]*>\s*)?(?:[\w.<>, ?*]+\.)?(\w+)\s*\(",
    ))
});
static MAPPING: LazyLock<Regex> = LazyLock::new(|| {
    re(r#"@(Get|Post|Put|Patch|Delete)Mapping(?:\(\s*(?:value\s*=\s*)?(?:"([^"]*)")?[^)]*\))?"#)
});
static BASE: LazyLock<Regex> =
    LazyLock::new(|| re(r#"@RequestMapping\(\s*(?:value\s*=\s*)?"([^"]*)""#));
static WORD: LazyLock<Regex> = LazyLock::new(|| re(r"\w+"));

/// The backend's main Kotlin, whose pieces can be told apart by route.
pub const APP_KOTLIN: &str = "src/app/src/main/kotlin/";

/// A member function of the backend's main Kotlin.
pub struct Fun {
    pub file: String,
    pub name: String,
    /// The route it maps, `{}` for a variable segment, when it is a controller's handler.
    pub route: Option<String>,
}

fn words(text: &str) -> HashSet<String> {
    WORD.find_iter(text)
        .map(|m| m.as_str().to_string())
        .collect()
}

/// Every member function of these files, and the route it maps.
pub fn functions(texts: &BTreeMap<String, String>) -> Vec<Fun> {
    let var = re(r"\{\w+\}");
    let lead = re(r"^\s*(@|//|\*|/\*\*)");
    let mut funs = Vec::new();
    for (file, text) in texts.iter().filter(|(f, _)| f.starts_with(APP_KOTLIN)) {
        let lines: Vec<&str> = text.split('\n').collect();
        let base = BASE
            .captures(text)
            .map_or("", |c| c.get(1).unwrap().as_str());
        let starts: Vec<(usize, &str)> = lines
            .iter()
            .enumerate()
            .filter_map(|(i, l)| Some((i, MEMBER.captures(l)?.get(2)?.as_str())))
            .collect();
        for (i, name) in &starts {
            let mut a = *i;
            while a > 0 && lead.is_match(lines[a - 1]) {
                a -= 1;
            }
            let head = lines[a..=*i].join("\n");
            let route = match MAPPING.captures(&head) {
                Some(m) if file.ends_with("Controller.kt") => {
                    let path = format!("{base}{}", m.get(2).map_or("", |p| p.as_str()));
                    Some(var.replace_all(&path, "{}").into_owned())
                }
                _ => None,
            };
            funs.push(Fun {
                file: file.clone(),
                name: name.to_string(),
                route,
            });
        }
    }
    funs
}

/// A file's lines grouped by the member function above them, or, when a top-level declaration
/// comes first going up, by that declaration; `None` above both.
pub fn pieces(text: &str) -> Vec<(Option<String>, String)> {
    let lines: Vec<&str> = text.split('\n').collect();
    let mut groups: Vec<(Option<String>, String)> = Vec::new();
    let mut current: Option<String> = None;
    for l in &lines {
        if let Some(c) = MEMBER.captures(l) {
            current = Some(c[2].to_string());
        } else if let Some(c) = TOP.captures(l) {
            current = c.get(1).or(c.get(2)).map(|m| m.as_str().to_string());
        }
        match groups.iter_mut().find(|(n, _)| *n == current) {
            Some((_, t)) => {
                t.push('\n');
                t.push_str(l);
            }
            None => groups.push((current.clone(), l.to_string())),
        }
    }
    groups
}

/// Which routes every piece of the backend's main Kotlin serves, over a static call graph: a
/// piece calls every piece whose name its text uses, and serves the routes of every handler
/// that reaches it that way, any number of calls deep. Pieces that security or web filter code
/// reaches serve `@smoke` as well. Names are not resolved to their declaration, so a call
/// reaches every piece of that name: more routes, never fewer.
pub struct CallGraph {
    /// File and piece name -> routes served.
    served: HashMap<(String, String), BTreeSet<String>>,
}

impl CallGraph {
    pub fn new(texts: &BTreeMap<String, String>, funs: &[Fun]) -> CallGraph {
        let filter = re(r"/(security|web)/[^/]*(Filter|Interceptor)\.kt$|/security/");
        let files: Vec<(&String, String)> = texts
            .iter()
            .filter(|(f, _)| f.starts_with(APP_KOTLIN))
            .map(|(f, t)| (f, no_comments(t)))
            .collect();
        let visible = visibility(&files);
        // Every named piece, its file, and the identifiers its code uses.
        let mut ids: Vec<(String, String)> = Vec::new();
        let mut file_of: Vec<usize> = Vec::new();
        let mut uses: Vec<HashSet<String>> = Vec::new();
        let mut index: HashMap<(String, String), usize> = HashMap::new();
        for (fi, (file, text)) in files.iter().enumerate() {
            for (name, code) in pieces(text) {
                let Some(name) = name else { continue };
                let key = ((*file).clone(), name);
                match index.get(&key) {
                    Some(&i) => uses[i].extend(words(&code)),
                    None => {
                        index.insert(key.clone(), ids.len());
                        ids.push(key);
                        file_of.push(fi);
                        uses.push(words(&code));
                    }
                }
            }
        }
        let mut by_name: HashMap<&str, Vec<usize>> = HashMap::new();
        for (i, (_, name)) in ids.iter().enumerate() {
            by_name.entry(name.as_str()).or_default().push(i);
        }
        // A piece calls the pieces its code names, in the files its file can see.
        let calls: Vec<Vec<usize>> = uses
            .iter()
            .enumerate()
            .map(|(i, words)| {
                let sees = &visible[file_of[i]];
                let mut out: Vec<usize> = words
                    .iter()
                    .filter_map(|w| by_name.get(w.as_str()))
                    .flatten()
                    .copied()
                    .filter(|j| sees.contains(&file_of[*j]))
                    .collect();
                out.sort_unstable();
                out.dedup();
                out
            })
            .collect();
        // The roots: each route's handlers, and the filters for `@smoke`.
        let mut roots: BTreeMap<String, Vec<usize>> = BTreeMap::new();
        for f in funs {
            if let Some(route) = &f.route
                && let Some(&i) = index.get(&(f.file.clone(), f.name.clone()))
            {
                roots.entry(route.clone()).or_default().push(i);
            }
        }
        for (i, (file, _)) in ids.iter().enumerate() {
            if filter.is_match(file) {
                roots.entry("@smoke".to_string()).or_default().push(i);
            }
        }
        // Route bits flow from callers to callees until nothing changes.
        let routes: Vec<&String> = roots.keys().collect();
        let width = routes.len().div_ceil(64);
        let mut bits = vec![vec![0u64; width]; ids.len()];
        let mut work = Vec::new();
        for (r, starts) in roots.values().enumerate() {
            for &i in starts {
                bits[i][r / 64] |= 1 << (r % 64);
                work.push(i);
            }
        }
        while let Some(i) = work.pop() {
            let from = bits[i].clone();
            for &j in &calls[i] {
                let mut grew = false;
                for (w, b) in from.iter().enumerate() {
                    let joined = bits[j][w] | b;
                    grew |= joined != bits[j][w];
                    bits[j][w] = joined;
                }
                if grew {
                    work.push(j);
                }
            }
        }
        let served = ids
            .into_iter()
            .zip(bits)
            .map(|(id, b)| {
                let set = routes
                    .iter()
                    .enumerate()
                    .filter(|(r, _)| b[r / 64] >> (r % 64) & 1 == 1)
                    .map(|(_, route)| route.to_string())
                    .collect();
                (id, set)
            })
            .collect();
        CallGraph { served }
    }

    /// The routes a piece serves; empty when no handler reaches it.
    pub fn routes(&self, file: &str, name: &str) -> BTreeSet<String> {
        self.served
            .get(&(file.to_string(), name.to_string()))
            .cloned()
            .unwrap_or_default()
    }
}

/// For each file, the files whose code it can call: itself, its package, the packages it
/// imports from, the files declaring a type it names, and the files whose classes implement or
/// extend such a type (an interface's implementation is reached through the interface).
fn visibility(files: &[(&String, String)]) -> Vec<HashSet<usize>> {
    let package = re(r"(?m)^package\s+([\w.]+)");
    let import = re(r"(?m)^import\s+([\w.]+?)(?:\.\*)?(?:\s+as\s+\w+)?\s*$");
    let declared = re(r"\b(?:class|object|interface|typealias)\s+([A-Z]\w*)");
    let packages: Vec<String> = files
        .iter()
        .map(|(_, t)| {
            package
                .captures(t)
                .map_or(String::new(), |c| c[1].to_string())
        })
        .collect();
    // Type name -> files declaring it; supertype name -> files with a class extending it.
    let mut declares: HashMap<String, Vec<usize>> = HashMap::new();
    let mut extends: HashMap<String, Vec<usize>> = HashMap::new();
    for (i, (_, text)) in files.iter().enumerate() {
        for c in declared.captures_iter(text) {
            declares.entry(c[1].to_string()).or_default().push(i);
            for s in supertypes(&text[c.get(0).unwrap().end()..]) {
                extends.entry(s).or_default().push(i);
            }
        }
    }
    let mut by_package: HashMap<&str, Vec<usize>> = HashMap::new();
    for (i, p) in packages.iter().enumerate() {
        by_package.entry(p.as_str()).or_default().push(i);
    }
    files
        .iter()
        .enumerate()
        .map(|(i, (_, text))| {
            let mut sees: HashSet<usize> = HashSet::from([i]);
            sees.extend(by_package.get(packages[i].as_str()).into_iter().flatten());
            for c in import.captures_iter(text) {
                let path = &c[1];
                for p in [path, path.rsplit_once('.').map_or("", |(p, _)| p)] {
                    sees.extend(by_package.get(p).into_iter().flatten());
                }
            }
            let mut types: Vec<&str> = words_iter(text)
                .filter(|w| w.starts_with(|c: char| c.is_ascii_uppercase()))
                .collect();
            types.sort_unstable();
            types.dedup();
            let mut found: Vec<usize> = Vec::new();
            for ty in &types {
                found.extend(declares.get(*ty).into_iter().flatten());
                found.extend(extends.get(*ty).into_iter().flatten());
            }
            // What a seen class implements makes the implementations of that seen too.
            let mut queue = found.clone();
            while let Some(f) = queue.pop() {
                if !sees.insert(f) {
                    continue;
                }
                for c in declared.captures_iter(&files[f].1) {
                    queue.extend(extends.get(&c[1]).into_iter().flatten());
                }
            }
            sees
        })
        .collect()
}

fn words_iter(text: &str) -> impl Iterator<Item = &str> {
    WORD.find_iter(text).map(|m| m.as_str())
}

/// The types a class header extends or implements: the names after its `:`, outside the
/// constructor's parentheses, up to its body.
fn supertypes(rest: &str) -> Vec<String> {
    let chars: Vec<char> = rest.chars().take(2000).collect();
    let mut depth = 0i32;
    let mut colon = false;
    let mut header = String::new();
    for (i, &c) in chars.iter().enumerate() {
        match c {
            '(' | '<' => depth += 1,
            ')' | '>' => depth -= 1,
            '{' | '=' if depth <= 0 => break,
            ':' if depth <= 0 => colon = true,
            '\n' if depth <= 0 => {
                let next: String = chars[i + 1..].iter().collect();
                let next = next.trim_start();
                let open = header.trim_end().ends_with(',') || (colon && header.trim().is_empty());
                if !(open || next.starts_with(':') || next.starts_with(',')) {
                    break;
                }
                header.push(' ');
            }
            _ if depth <= 0 && colon => header.push(c),
            _ => {}
        }
    }
    words_iter(&header)
        .filter(|w| w.starts_with(|c: char| c.is_ascii_uppercase()))
        .map(String::from)
        .collect()
}

/// A frontend API method and the path it calls.
pub struct ApiMethod {
    iface: String,
    name: String,
    path: String,
}

/// The methods of the frontend's `*ApiImpl.kt` files and the `api/...` paths they call.
pub fn api_methods(fe_texts: &BTreeMap<String, String>) -> Vec<ApiMethod> {
    let file = re(r"api/\w+ApiImpl\.kt$");
    let path = re(r#""(api/[^"]+)""#);
    let var = re(r"\$\{[^}]+\}|\$\w+");
    let mut out = Vec::new();
    for (f, text) in fe_texts.iter().filter(|(f, _)| file.is_match(f)) {
        let iface = f.rsplit('/').next().unwrap().trim_end_matches("Impl.kt");
        let mut current: Option<&str> = None;
        for l in text.split('\n') {
            if let Some(c) = MEMBER.captures(l) {
                current = c.get(2).map(|m| m.as_str());
            }
            if let (Some(p), Some(name)) = (path.captures(l), current) {
                out.push(ApiMethod {
                    iface: iface.to_string(),
                    name: name.to_string(),
                    path: format!("/{}", var.replace_all(&p[1], "{}")),
                });
            }
        }
    }
    out
}

/// A route as a pattern over paths: `{}` is one segment.
pub fn route_pattern(route: &str) -> Regex {
    re(&format!(
        "^{}$",
        regex::escape(route).replace(r"\{\}", "[^/]+")
    ))
}

/// The frontend files calling an API method on the route: their owners are the screens using it.
pub fn callers_of<'a>(
    route: &Regex,
    methods: &[ApiMethod],
    fe_texts: &'a BTreeMap<String, String>,
) -> Vec<&'a str> {
    let mut out = BTreeSet::new();
    for m in methods.iter().filter(|m| route.is_match(&m.path)) {
        let call = format!(".{}(", m.name);
        for (file, text) in fe_texts {
            if file.contains("/api/") || !(text.contains(&m.iface) || text.contains("api.")) {
                continue;
            }
            if text.contains(&call) {
                out.insert(file.as_str());
            }
        }
    }
    out.into_iter().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn texts(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(p, t)| (format!("{APP_KOTLIN}{p}"), t.to_string()))
            .collect()
    }

    const CONTROLLER: &str = "@RequestMapping(\"/api/week\")\nclass WeekController(private val s: WeekService) {\n    @GetMapping\n    fun week() = s.days()\n\n    @PutMapping(\"/{id}\")\n    fun move() = s.move()\n}\n";
    const SERVICE: &str = "class WeekService(private val r: Repo) {\n    fun days() = r.load().map { group(it) }\n\n    fun move() = r.save()\n\n    private fun group(x: Int) = x\n}\n";

    #[test]
    fn a_piece_serves_the_routes_whose_handlers_reach_it() {
        let texts = texts(&[
            ("week/WeekController.kt", CONTROLLER),
            ("week/WeekService.kt", SERVICE),
            (
                "week/Repo.kt",
                "class Repo {\n    fun load() = listOf(1)\n    fun save() = Unit\n    // load is not called here\n    fun unused() = 0\n}\n",
            ),
            (
                "security/AuthFilter.kt",
                "class AuthFilter {\n    fun filter() = check()\n}\nfun check() = 1\n",
            ),
        ]);
        let graph = CallGraph::new(&texts, &functions(&texts));
        let routes = |file: &str, name: &str| {
            graph
                .routes(&format!("{APP_KOTLIN}{file}"), name)
                .into_iter()
                .collect::<Vec<_>>()
        };
        assert_eq!(
            routes("week/WeekController.kt", "move"),
            vec!["/api/week/{}"]
        );
        // Any number of calls deep, and through a helper only its own file calls.
        assert_eq!(routes("week/WeekService.kt", "days"), vec!["/api/week"]);
        assert_eq!(routes("week/WeekService.kt", "group"), vec!["/api/week"]);
        assert_eq!(routes("week/Repo.kt", "load"), vec!["/api/week"]);
        // Both handlers name a `move`: a name reaches every piece of that name.
        assert_eq!(routes("week/Repo.kt", "save"), vec!["/api/week/{}"]);
        // Reached by no handler (a comment is no call); filter code serves `@smoke`.
        assert!(routes("week/Repo.kt", "unused").is_empty());
        assert_eq!(routes("security/AuthFilter.kt", "check"), vec!["@smoke"]);
    }

    #[test]
    fn supertypes_are_read_from_the_class_header() {
        assert_eq!(
            supertypes(" Foo(\n    val a: A,\n) : Bar,\n    Baz<C> {\n"),
            vec!["Bar", "Baz"]
        );
        assert_eq!(
            supertypes(" X(val a: Int)\n\nfun f(): Int {"),
            Vec::<String>::new()
        );
        assert_eq!(
            supertypes(" Port {\n    fun f(): Int\n}"),
            Vec::<String>::new()
        );
    }

    #[test]
    fn a_call_reaches_only_files_the_caller_can_see() {
        let texts = texts(&[
            (
                "a/Controller.kt",
                "package a\nimport b.Port\n@RequestMapping(\"/api/a\")\nclass AController(val p: Port) {\n    @GetMapping\n    fun get() = p.toResponse()\n}\n",
            ),
            (
                "b/Port.kt",
                "package b\ninterface Port {\n    fun toResponse(): Int\n}\n",
            ),
            (
                "c/Adapter.kt",
                "package c\nclass Adapter : Port {\n    override fun toResponse() = 1\n}\n",
            ),
            (
                "d/Other.kt",
                "package d\nclass Other {\n    fun toResponse() = 2\n}\n",
            ),
        ]);
        let graph = CallGraph::new(&texts, &functions(&texts));
        let routes = |file: &str| {
            graph
                .routes(&format!("{APP_KOTLIN}{file}"), "toResponse")
                .len()
        };
        // Through the interface to its implementation; not to an unrelated class's method.
        assert_eq!(
            (
                routes("b/Port.kt"),
                routes("c/Adapter.kt"),
                routes("d/Other.kt")
            ),
            (1, 1, 0)
        );
    }

    #[test]
    fn pieces_are_member_functions_or_the_declaration_around_them() {
        let groups =
            pieces("package a\n\nclass WeekService(val r: Repo) {\n    fun days() = 1\n}\n");
        let names: Vec<Option<&str>> = groups.iter().map(|(n, _)| n.as_deref()).collect();
        assert_eq!(names, vec![None, Some("WeekService"), Some("days")]);
    }

    #[test]
    fn screens_calling_a_route_are_found_through_the_api_methods() {
        let fe: BTreeMap<String, String> = [
            ("shared/api/WeekApiImpl.kt", "class WeekApiImpl : WeekApi {\n    override suspend fun week(id: String) = get(\"api/week/${id}\")\n}\n"),
            ("shared/ui/Home.kt", "fun Home(api: WeekApi) { api.week(\"1\") }\n"),
            ("shared/ui/Other.kt", "fun Other() { x.week(\"1\") }\n"),
        ]
        .iter()
        .map(|(p, t)| (p.to_string(), t.to_string()))
        .collect();
        let methods = api_methods(&fe);
        assert_eq!(
            callers_of(&route_pattern("/api/week/{}"), &methods, &fe),
            vec!["shared/ui/Home.kt"]
        );
        assert!(callers_of(&route_pattern("/api/week"), &methods, &fe).is_empty());
    }
}
