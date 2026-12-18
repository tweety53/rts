//! Backend Kotlin by route: which routes a piece of backend code serves, and which specs call a
//! route. A piece is a member function, or, outside any, the top-level declaration around it.

use std::collections::{BTreeMap, BTreeSet, HashSet};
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
    pub name: String,
    /// The route it maps, `{}` for a variable segment, when it is a controller's handler.
    pub route: Option<String>,
    /// The identifiers its text uses.
    words: HashSet<String>,
}

fn words(text: &str) -> HashSet<String> {
    WORD.find_iter(text)
        .map(|m| m.as_str().to_string())
        .collect()
}

/// Every member function of these files, each with the text from its annotations to the next.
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
            funs.push(Fun {
                file: file.clone(),
                name: name.to_string(),
                route,
                words: words(&lines[a..end].join("\n")),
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
pub fn routes_for(funs: &[Fun], file: &str, name: &str) -> Option<BTreeSet<String>> {
    let mut routes = BTreeSet::new();
    let own: Vec<&Fun> = funs
        .iter()
        .filter(|f| f.file == file && f.name == name && f.route.is_some())
        .collect();
    if !own.is_empty() {
        routes.extend(own.iter().filter_map(|f| f.route.clone()));
        return Some(routes);
    }
    let mentions = |f: &&Fun, n: &str| f.file != file && f.words.contains(n);
    let mut hit: Vec<&Fun> = funs
        .iter()
        .filter(|f| f.route.is_some() && mentions(f, name))
        .collect();
    if hit.is_empty() {
        let callers: BTreeSet<&str> = funs
            .iter()
            .filter(|f| f.route.is_none() && mentions(f, name))
            .map(|f| f.name.as_str())
            .collect();
        if callers.len() > 30 {
            return None;
        }
        hit = funs
            .iter()
            .filter(|f| f.route.is_some() && callers.iter().any(|c| f.words.contains(*c)))
            .collect();
    }
    if hit.is_empty() {
        return None;
    }
    routes.extend(hit.iter().filter_map(|f| f.route.clone()));
    let filter = re(r"/(security|web)/[^/]*(Filter|Interceptor)\.kt$|/security/");
    if funs
        .iter()
        .any(|f| filter.is_match(&f.file) && mentions(&f, name))
    {
        routes.insert("@smoke".to_string());
    }
    (routes.len() <= 15).then_some(routes)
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
        let funs = functions(&texts(&[
            ("week/WeekController.kt", CONTROLLER),
            ("week/WeekService.kt", SERVICE),
            (
                "week/Repo.kt",
                "class Repo {\n    fun load() = listOf(1)\n    fun save() = Unit\n}\n",
            ),
        ]));
        let routes = |file: &str, name: &str| {
            routes_for(&funs, &format!("{APP_KOTLIN}{file}"), name)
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
        // A private helper is named only in its own file: nothing resolves.
        assert_eq!(routes("week/WeekService.kt", "group"), None);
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
