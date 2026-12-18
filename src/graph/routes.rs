//! Backend Kotlin by route: which routes a piece of backend code serves, and which specs call a
//! route. A piece is a member function, or, outside any, the top-level declaration around it.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::LazyLock;

use regex::Regex;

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
    /// The index of its file in [Code::files].
    at: usize,
    pub name: String,
    /// Declared `private`: called from its own file only.
    private: bool,
    /// The route it maps, `{}` for a variable segment, when it is a controller's handler.
    pub route: Option<String>,
    /// The identifiers its text uses.
    words: HashSet<String>,
    /// For a name it only calls on receivers of known type (`repo.save()` with `repo: Repo`):
    /// those types. A name it uses any other way is not here.
    typed: HashMap<String, HashSet<String>>,
    /// A member function of a class, not an extension: callable only on its class's instances.
    member: bool,
}

fn words(text: &str) -> HashSet<String> {
    WORD.find_iter(text)
        .map(|m| m.as_str().to_string())
        .collect()
}

/// The backend's main Kotlin as far as routes go: its functions, and which files each file can
/// call into.
pub struct Code {
    funs: Vec<Fun>,
    files: HashMap<String, usize>,
    /// For each file, the files whose declarations it can name: see [visibility].
    sees: Vec<HashSet<usize>>,
    /// For each file, the types its functions can be called on: the types it declares, their
    /// supertypes, and the types extending them.
    types: Vec<HashSet<String>>,
}

impl Code {
    pub fn new(texts: &BTreeMap<String, String>) -> Code {
        let files: Vec<(&String, &String)> = texts
            .iter()
            .filter(|(f, _)| f.starts_with(APP_KOTLIN))
            .collect();
        Code {
            funs: functions(&files),
            sees: visibility(&files),
            types: types(&files),
            files: files
                .iter()
                .enumerate()
                .map(|(i, (f, _))| (f.to_string(), i))
                .collect(),
        }
    }

    /// Whether function `f`, outside file `at`, can call into it.
    fn sees(&self, f: &Fun, at: usize) -> bool {
        f.at != at && self.sees[f.at].contains(&at)
    }

    /// Whether function `f` calls `name` of file `at`: it names it, can see the file, and, when
    /// `typed` (the name is a member function there) and `f` calls it only on receivers of known
    /// types, one of those types is one the file's classes can be.
    fn calls(&self, f: &Fun, name: &str, at: usize, typed: bool) -> bool {
        if !self.sees(f, at) || !f.words.contains(name) {
            return false;
        }
        match f.typed.get(name) {
            Some(types) if typed => types.iter().any(|t| self.types[at].contains(t)),
            _ => true,
        }
    }
}

/// For each file, the types a receiver of a function declared there can have: the types the
/// file declares, their supertypes, and every type extending one of them, followed.
fn types(files: &[(&String, &String)]) -> Vec<HashSet<String>> {
    let declared = re(r"\b(?:class|object|interface)\s+([A-Z]\w*)");
    let mut supers: HashMap<String, Vec<String>> = HashMap::new();
    let mut own: Vec<Vec<String>> = Vec::new();
    for (_, text) in files {
        let mut names = Vec::new();
        for c in declared.captures_iter(text) {
            let s = supertypes(&text[c.get(0).unwrap().end()..]);
            supers.entry(c[1].to_string()).or_default().extend(s);
            names.push(c[1].to_string());
        }
        own.push(names);
    }
    let mut subs: HashMap<&str, Vec<&str>> = HashMap::new();
    for (t, ss) in &supers {
        for s in ss {
            subs.entry(s.as_str()).or_default().push(t.as_str());
        }
    }
    own.iter()
        .map(|names| {
            let mut out: HashSet<String> = HashSet::new();
            let mut up: Vec<&str> = names.iter().map(String::as_str).collect();
            while let Some(t) = up.pop() {
                if out.insert(t.to_string()) {
                    up.extend(supers.get(t).into_iter().flatten().map(String::as_str));
                }
            }
            let mut down: Vec<&str> = names.iter().map(String::as_str).collect();
            let mut seen: HashSet<&str> = HashSet::new();
            while let Some(t) = down.pop() {
                if seen.insert(t) {
                    out.insert(t.to_string());
                    down.extend(subs.get(t).into_iter().flatten());
                }
            }
            out
        })
        .collect()
}

/// The names a function's text calls on receivers of a known type, and those types; a name
/// also used any other way is left out. A receiver's type is what the file declares for it
/// (`repo: Repo`, `val repo = Repo(`), or the receiver itself when it is a type (`Repo.of()`).
fn typed_calls(
    body: &str,
    file_types: &HashMap<String, HashSet<String>>,
) -> HashMap<String, HashSet<String>> {
    let mut typed: HashMap<String, HashSet<String>> = HashMap::new();
    let mut other: HashSet<String> = HashSet::new();
    for c in WORD.find_iter(body) {
        let name = c.as_str();
        let before = &body[..c.start()];
        let receiver = before
            .strip_suffix("?.")
            .or_else(|| before.strip_suffix("!!."))
            .or_else(|| before.strip_suffix('.'))
            .and_then(|b| {
                let start = b
                    .rfind(|ch: char| !(ch.is_alphanumeric() || ch == '_'))
                    .map_or(0, |i| i + 1);
                let r = &b[start..];
                (!r.is_empty() && !r.starts_with(|ch: char| ch.is_ascii_digit())).then_some(r)
            });
        let types: Option<HashSet<String>> = match receiver {
            Some(r) if r.starts_with(|ch: char| ch.is_ascii_uppercase()) => {
                Some(HashSet::from([r.to_string()]))
            }
            Some(r) if r != "this" && r != "it" => file_types.get(r).cloned(),
            _ => None,
        };
        match types {
            Some(t) => typed.entry(name.to_string()).or_default().extend(t),
            None => {
                other.insert(name.to_string());
            }
        }
    }
    typed.retain(|n, _| !other.contains(n));
    typed
}

/// What a file declares its names to be: `name: Type` (parameters, properties) and
/// `val name = Type(`.
fn declared_types(text: &str) -> HashMap<String, HashSet<String>> {
    static TYPED: LazyLock<Regex> = LazyLock::new(|| {
        re(r"\b([a-z]\w*)\s*:\s*([A-Z]\w*)|\b(?:val|var)\s+([a-z]\w*)\s*=\s*([A-Z]\w*)\s*\(")
    });
    let mut out: HashMap<String, HashSet<String>> = HashMap::new();
    for c in TYPED.captures_iter(text) {
        let (n, t) = match (c.get(1), c.get(2)) {
            (Some(n), Some(t)) => (n, t),
            _ => (c.get(3).unwrap(), c.get(4).unwrap()),
        };
        out.entry(n.as_str().to_string())
            .or_default()
            .insert(t.as_str().to_string());
    }
    out
}

/// Every member function of these files, each with the text from its annotations to the next.
fn functions(files: &[(&String, &String)]) -> Vec<Fun> {
    let var = re(r"\{\w+\}");
    let lead = re(r"^\s*(@|//|\*|/\*\*)");
    let private = re(r"^\s*(?:@\w+(?:\([^)]*\))?\s+)*(?:\w+\s+)*private\s");
    let extension = re(r"\bfun\s+(?:<[^>]*>\s*)?[\w.<>, ?*]+\.\w+\s*\(");
    let mut funs = Vec::new();
    for (at, (file, text)) in files.iter().enumerate() {
        let lines: Vec<&str> = text.split('\n').collect();
        let file_types = declared_types(text);
        let base = BASE
            .captures(text)
            .map_or("", |c| c.get(1).unwrap().as_str());
        let starts: Vec<(usize, &str)> = lines
            .iter()
            .enumerate()
            .filter_map(|(i, l)| Some((i, MEMBER.captures(l)?.get(2)?.as_str())))
            .collect();
        for (j, (i, name)) in starts.iter().enumerate() {
            let end = starts.get(j + 1).map_or(lines.len(), |s| s.0);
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
            let body = lines[a..end].join("\n");
            funs.push(Fun {
                file: file.to_string(),
                at,
                name: name.to_string(),
                private: private.is_match(lines[*i]),
                route,
                words: words(&body),
                typed: typed_calls(&body, &file_types),
                member: lines[*i].starts_with(char::is_whitespace)
                    && !extension.is_match(lines[*i]),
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

/// The routes a piece named `name` of `file` serves, as `rts-select.mjs` finds them: its own
/// mapping; else the handlers that name it; else the handlers naming a function that names it
/// (at most 30 such). `@smoke` joins when security or web filter code names it. `None` when
/// nothing resolves or more than 15 routes do: the piece then counts for its file's owners.
///
/// Unlike the script, a mention counts only from a file that can call into the piece's file
/// (see [visibility]), and a private function is called from its own file only: its routes are
/// those of the handlers there naming it, when only handlers do. So a handler starting to call a
/// library function does not move an unrelated project function of the same name onto its route.
pub fn routes_for(code: &Code, file: &str, name: &str) -> Option<BTreeSet<String>> {
    let &at = code.files.get(file)?;
    routes_in(code, at, name, &mut HashSet::new())
}

fn routes_in<'a>(
    code: &'a Code,
    at: usize,
    name: &'a str,
    visiting: &mut HashSet<&'a str>,
) -> Option<BTreeSet<String>> {
    let funs = &code.funs;
    let own: Vec<&Fun> = funs
        .iter()
        .filter(|f| f.at == at && f.name == name)
        .collect();
    let mut routes: BTreeSet<String> = own.iter().filter_map(|f| f.route.clone()).collect();
    if !routes.is_empty() {
        return Some(routes);
    }
    if !own.is_empty() && own.iter().all(|f| f.private) {
        // Called from its own file only: the routes of the functions there calling it.
        if !visiting.insert(name) {
            return Some(BTreeSet::new());
        }
        let callers: Vec<&Fun> = funs
            .iter()
            .filter(|f| f.at == at && f.name != name && f.words.contains(name))
            .collect();
        if callers.is_empty() {
            return None;
        }
        for c in callers {
            match &c.route {
                Some(r) => {
                    routes.insert(r.clone());
                }
                None => routes.extend(routes_in(code, at, &c.name, visiting)?),
            }
        }
        return (!routes.is_empty() && routes.len() <= 15).then_some(routes);
    }
    let typed = !own.is_empty() && own.iter().all(|f| f.member);
    let mentions = |f: &&Fun| code.calls(f, name, at, typed);
    let mut hit: Vec<&Fun> = funs
        .iter()
        .filter(|f| f.route.is_some() && mentions(f))
        .collect();
    if hit.is_empty() {
        let callers: Vec<&Fun> = funs
            .iter()
            .filter(|f| f.route.is_none() && mentions(f))
            .collect();
        let names: BTreeSet<&str> = callers.iter().map(|f| f.name.as_str()).collect();
        if names.len() > 30 {
            return None;
        }
        let calls = |h: &Fun, c: &Fun| {
            if h.at == c.at {
                h.words.contains(&c.name)
            } else {
                !c.private && code.calls(h, &c.name, c.at, c.member)
            }
        };
        hit = funs
            .iter()
            .filter(|h| h.route.is_some() && callers.iter().any(|c| calls(h, c)))
            .collect();
    }
    if hit.is_empty() {
        return None;
    }
    routes.extend(hit.iter().filter_map(|f| f.route.clone()));
    let filter = re(r"/(security|web)/[^/]*(Filter|Interceptor)\.kt$|/security/");
    if funs
        .iter()
        .any(|f| filter.is_match(&f.file) && mentions(&f))
    {
        routes.insert("@smoke".to_string());
    }
    (routes.len() <= 15).then_some(routes)
}

/// For each file, the files it can call into: itself, its package, the packages it imports,
/// the files declaring a type it names, and the implementations of such a type.
fn visibility(files: &[(&String, &String)]) -> Vec<HashSet<usize>> {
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
            let mut types: Vec<&str> = WORD
                .find_iter(text)
                .map(|m| m.as_str())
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
            let mut queue = found;
            while let Some(f) = queue.pop() {
                if !sees.insert(f) {
                    continue;
                }
                for c in declared.captures_iter(files[f].1) {
                    queue.extend(extends.get(&c[1]).into_iter().flatten());
                }
            }
            sees
        })
        .collect()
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
    WORD.find_iter(&header)
        .map(|m| m.as_str())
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
    fn a_piece_serves_its_own_route_or_the_handlers_naming_it() {
        let code = Code::new(&texts(&[
            ("week/WeekController.kt", CONTROLLER),
            ("week/WeekService.kt", SERVICE),
            (
                "week/Repo.kt",
                "class Repo {\n    fun load() = listOf(1)\n    fun save() = Unit\n}\n",
            ),
        ]));
        let routes = |file: &str, name: &str| {
            routes_for(&code, &format!("{APP_KOTLIN}{file}"), name)
                .map(|r| r.into_iter().collect::<Vec<_>>())
        };
        assert_eq!(
            routes("week/WeekController.kt", "move"),
            Some(vec!["/api/week/{}".to_string()])
        );
        // `days` is named by the GET handler; `move` of the service by the PUT one.
        assert_eq!(
            routes("week/WeekService.kt", "days"),
            Some(vec!["/api/week".to_string()])
        );
        // Two hops: `load` is named by the service's `days`, which the GET handler names.
        assert_eq!(
            routes("week/Repo.kt", "load"),
            Some(vec!["/api/week".to_string()])
        );
        // A private helper serves the routes of the functions of its file calling it.
        assert_eq!(
            routes("week/WeekService.kt", "group"),
            Some(vec!["/api/week".to_string()])
        );
    }

    #[test]
    fn a_handler_naming_an_unrelated_function_of_the_same_name_moves_nothing() {
        let before = [
            (
                "units/UnitsController.kt",
                "package units\n@RequestMapping(\"/api/units\")\nclass UnitsController {\n    @PutMapping\n    fun put(n: String) = set(n)\n}\n",
            ),
            (
                "cardio/CardioRoll.kt",
                "package cardio\nclass CardioRoll {\n    fun roll() = trim(1)\n\n    private fun trim(x: Int) = x\n}\n",
            ),
            (
                "other/Other.kt",
                "package other\nclass Other {\n    fun trim(x: String) = x\n}\n",
            ),
        ];
        let mut after = before;
        after[0].1 = "package units\n@RequestMapping(\"/api/units\")\nclass UnitsController {\n    @PutMapping\n    fun put(n: String) = set(n.trim())\n}\n";
        for texts in [texts(&before), texts(&after)] {
            let code = Code::new(&texts);
            let routes = |file: &str| routes_for(&code, &format!("{APP_KOTLIN}{file}"), "trim");
            // A private function is called from its own file only; a public one of a package
            // the controller does not import is not what it calls.
            assert_eq!(routes("cardio/CardioRoll.kt"), None);
            assert_eq!(routes("other/Other.kt"), None);
        }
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
                "package c\nimport b.Port\nclass Adapter : Port {\n    override fun toResponse() = 1\n}\n",
            ),
            (
                "d/Other.kt",
                "package d\nclass Other {\n    fun toResponse() = 2\n}\n",
            ),
        ]);
        let code = Code::new(&texts);
        let routes = |file: &str| routes_for(&code, &format!("{APP_KOTLIN}{file}"), "toResponse");
        let a = Some(BTreeSet::from(["/api/a".to_string()]));
        // Through the interface to its implementation; not to an unrelated class's method.
        assert_eq!(routes("b/Port.kt"), a);
        assert_eq!(routes("c/Adapter.kt"), a);
        assert_eq!(routes("d/Other.kt"), None);
    }

    #[test]
    fn a_call_on_a_typed_receiver_reaches_only_that_types_function() {
        let texts = texts(&[
            (
                "c/Controller.kt",
                "package c\nimport a.A\nimport b.B\n@RequestMapping(\"/api/c\")\nclass CController(private val a: A, private val b: B) {\n    @PutMapping\n    fun put() = a.save()\n\n    @GetMapping\n    fun get() = b.load()\n}\n",
            ),
            ("a/A.kt", "package a\nclass A {\n    fun save() = 1\n}\n"),
            (
                "b/B.kt",
                "package b\nclass B {\n    fun save() = 2\n\n    fun load() = 3\n}\n",
            ),
        ]);
        let code = Code::new(&texts);
        let routes = |file: &str| routes_for(&code, &format!("{APP_KOTLIN}{file}"), "save");
        assert_eq!(
            routes("a/A.kt"),
            Some(BTreeSet::from(["/api/c".to_string()]))
        );
        assert_eq!(routes("b/B.kt"), None);
    }

    #[test]
    fn a_private_function_serves_the_routes_of_the_functions_of_its_file_calling_it() {
        let texts = texts(&[
            (
                "w/Controller.kt",
                "package w\n@RequestMapping(\"/api/week\")\nclass WeekController(private val s: WeekService) {\n    @GetMapping\n    fun get() = s.week()\n}\n",
            ),
            (
                "w/WeekService.kt",
                "package w\nclass WeekService {\n    fun week() = assemble(1)\n\n    private fun assemble(x: Int) = x\n}\n",
            ),
        ]);
        let code = Code::new(&texts);
        assert_eq!(
            routes_for(&code, &format!("{APP_KOTLIN}w/WeekService.kt"), "assemble"),
            Some(BTreeSet::from(["/api/week".to_string()]))
        );
    }

    #[test]
    fn a_private_function_serves_the_routes_of_its_own_files_handlers() {
        let texts = texts(&[(
            "a/Controller.kt",
            "package a\n@RequestMapping(\"/api/a\")\nclass AController {\n    @GetMapping\n    fun get() = shape(1)\n\n    private fun shape(x: Int) = x\n}\n",
        )]);
        let code = Code::new(&texts);
        assert_eq!(
            routes_for(&code, &format!("{APP_KOTLIN}a/Controller.kt"), "shape"),
            Some(BTreeSet::from(["/api/a".to_string()]))
        );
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
