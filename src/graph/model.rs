//! The graph and what it makes of the checkouts: who owns each file, what each spec reaches,
//! and the content hashes a spec's key is made of.
//!
//! A node's component is the hash of everything it owns. A spec's key holds the component of
//! every node a change to which `rts-select.mjs` would answer with that spec:
//!
//! - a node in the spec's closure (its links followed over `deps`), or one whose `deps_rev` or
//!   `touches` lists such a node;
//! - a node whose `named` list names the spec;
//! - an `all` node, for every spec; a `probe` node, for the specs carrying `@smoke` tests.
//!
//! Some files are split before ownership, as the plain selector's classifier splits a change:
//! a migration goes to the nodes owning the tables it names, each line of an `application*.yml`
//! to the nodes reading its key, gateway code to the smoke specs. A file no node owns goes into
//! every spec's key.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::path::PathBuf;
use std::sync::{LazyLock, Mutex};

use anyhow::{Context, Result, bail};
use regex::Regex;
use serde::Deserialize;
use serde_json::{Value, json};

use super::facts::{self, Facts};
use super::routes::{self, APP_KOTLIN, ApiMethod, Code};
use super::text::{self, glob, literal_len};
use crate::hash::{Digest, of_bytes};
use crate::stack::{Analysis, Components};

/// The prefix of the Playwright checkout's paths in the graph.
pub const PW: &str = "pw";

fn re(pattern: &str) -> Regex {
    Regex::new(pattern).expect("a valid pattern")
}

/// Test code and docs: never an input of a spec.
pub static INERT: LazyLock<Regex> =
    LazyLock::new(|| re(r"(^|/)src/\w*[Tt]est/|\.test\.(tsx?|mjs)$|\.md$"));
static MIGRATION: LazyLock<Regex> = LazyLock::new(|| re(r"/db/migration/[^/]*V[^/]*\.sql$"));
static GATEWAY_CODE: LazyLock<Regex> = LazyLock::new(|| re(r"^src/gateway/src/main/kotlin/"));
static GATEWAY_YML: LazyLock<Regex> =
    LazyLock::new(|| re(r"^src/gateway/src/main/resources/application[\w-]*\.yml$"));
static APP_YML: LazyLock<Regex> =
    LazyLock::new(|| re(r"^src/app/src/main/resources/application[\w-]*\.yml$"));
/// Paths every spec signs in or registers through: their gateway route is smoke-tested.
const SHELL_ROUTES: [&str; 4] = [
    "/api/auth/login",
    "/api/auth/register",
    "/admin/auth/login",
    "/admin/invites",
];

/// One checkout: its prefix in the graph's globs (`fe`, `be`, `adm`, `pw`), where it is, and
/// its files relative to that.
pub struct Checkout {
    pub prefix: String,
    pub root: PathBuf,
    pub files: Vec<String>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub struct Node {
    files: Vec<String>,
    pub deps: Vec<String>,
    /// Like `deps`, but followed one step only: what a node reached over `deps` uses is reached,
    /// what that uses in turn is not.
    pub uses: Vec<String>,
    deps_rev: Vec<String>,
    touches: Vec<String>,
    pub paths: Vec<String>,
    tables: Vec<String>,
    pub probe: bool,
    all: bool,
    pub inert: bool,
    pub named: Vec<String>,
}

#[derive(Deserialize)]
struct GraphFile {
    #[serde(default)]
    vars: BTreeMap<String, String>,
    #[serde(default)]
    plumbing: BTreeSet<String>,
    #[serde(default, rename = "springKeys")]
    spring_keys: Vec<(String, String)>,
    #[serde(default, rename = "headerNodes")]
    header_nodes: BTreeMap<String, Vec<String>>,
    #[serde(default)]
    specs: BTreeMap<String, Vec<String>>,
    nodes: BTreeMap<String, Node>,
}

struct Owner {
    glob: Regex,
    decl: Option<String>,
    id: String,
    literal: usize,
}

/// `rts/graph.json`, read.
pub struct Graph {
    pub nodes: BTreeMap<String, Node>,
    owners: Vec<Owner>,
    /// Each spec's hand-written links.
    pub specs: BTreeMap<String, Vec<String>>,
    pub plumbing: BTreeSet<String>,
    spring_keys: Vec<(Regex, String)>,
    header_nodes: BTreeMap<String, Vec<String>>,
    /// Endpoint nodes and their route globs.
    routes: Vec<(String, Vec<Regex>)>,
    /// Nodes owning tables and their table globs.
    tables: Vec<(String, Vec<Regex>)>,
}

impl Graph {
    pub fn parse(text: &str) -> Result<Graph> {
        let file: GraphFile = serde_json::from_str(text).context("reading the graph")?;
        let var = re(r"^\$(\w+)");
        let mut nodes = file.nodes;
        let mut owners = Vec::new();
        for (id, node) in &mut nodes {
            for g in &mut node.files {
                if let Some(c) = var.captures(g)
                    && let Some(value) = file.vars.get(&c[1])
                {
                    *g = format!("{value}{}", &g[c.get(0).unwrap().end()..]);
                }
                let (pattern, decl) = match g.split_once('#') {
                    Some((p, d)) => (p, Some(d.to_string())),
                    None => (g.as_str(), None),
                };
                owners.push(Owner {
                    glob: glob(pattern),
                    decl,
                    id: id.clone(),
                    literal: literal_len(pattern),
                });
            }
        }
        let spring_keys = file
            .spring_keys
            .into_iter()
            .map(|(pattern, id)| Ok((Regex::new(&pattern)?, id)))
            .collect::<Result<_>>()?;
        let routes = nodes
            .iter()
            .filter(|(_, n)| !n.paths.is_empty())
            .map(|(id, n)| {
                let globs = n.paths.iter().map(|p| glob(&p.replace("{}", "*")));
                (id.clone(), globs.collect())
            })
            .collect();
        let tables = nodes
            .iter()
            .filter(|(_, n)| !n.tables.is_empty())
            .map(|(id, n)| (id.clone(), n.tables.iter().map(|t| glob(t)).collect()))
            .collect();
        Ok(Graph {
            nodes,
            owners,
            specs: file.specs,
            plumbing: file.plumbing,
            spring_keys,
            header_nodes: file.header_nodes,
            routes,
            tables,
        })
    }

    /// The nodes owning a whole file (`prefix:path`): those of its matching globs with the most
    /// literal characters.
    pub fn owners_of(&self, path: &str) -> Vec<&str> {
        let matching: Vec<&Owner> = self
            .owners
            .iter()
            .filter(|o| o.decl.is_none() && o.glob.is_match(path))
            .collect();
        let best = matching.iter().map(|o| o.literal).max().unwrap_or(0);
        let mut ids: Vec<&str> = matching
            .iter()
            .filter(|o| o.literal == best)
            .map(|o| o.id.as_str())
            .collect();
        ids.dedup();
        ids
    }

    /// Declarations of a file owned apart from it: declaration name and node.
    fn declaration_owners(&self, path: &str) -> Vec<(&str, &str)> {
        self.owners
            .iter()
            .filter_map(|o| Some((o.decl.as_deref()?, o)))
            .filter(|(_, o)| o.glob.is_match(path))
            .map(|(d, o)| (d, o.id.as_str()))
            .collect()
    }

    /// The endpoint nodes serving a path (`{}` for a variable segment).
    pub fn endpoint_nodes(&self, endpoint: &str) -> Vec<&str> {
        let probe = endpoint.replace("{}", "x");
        self.routes
            .iter()
            .filter(|(_, globs)| globs.iter().any(|g| g.is_match(&probe)))
            .map(|(id, _)| id.as_str())
            .collect()
    }

    /// Nodes reachable from these over `deps`, and what those reach over one `uses` edge.
    pub fn closure<'a>(&'a self, start: impl IntoIterator<Item = &'a str>) -> BTreeSet<&'a str> {
        let mut seen = BTreeSet::new();
        let mut stack: Vec<&str> = start.into_iter().collect();
        while let Some(id) = stack.pop() {
            let Some((id, node)) = self.nodes.get_key_value(id) else {
                continue;
            };
            if seen.insert(id.as_str()) {
                stack.extend(node.deps.iter().map(String::as_str));
            }
        }
        let used: Vec<&str> = seen
            .iter()
            .flat_map(|id| &self.nodes[*id].uses)
            .filter_map(|u| self.nodes.get_key_value(u.as_str()))
            .map(|(id, _)| id.as_str())
            .collect();
        seen.extend(used);
        seen
    }

    fn table_nodes(&self, table: &str) -> Vec<&str> {
        self.tables
            .iter()
            .filter(|(_, globs)| globs.iter().any(|g| g.is_match(table)))
            .map(|(id, _)| id.as_str())
            .collect()
    }
}

/// What the checkouts hold, read once.
pub struct Project {
    pub graph: Graph,
    pub checkouts: Vec<Checkout>,
    /// Every spec file of the Playwright checkout.
    pub spec_files: Vec<String>,
    /// The Playwright checkout's shared helpers: non-spec TypeScript beside the specs.
    pub helper_files: BTreeSet<String>,
    /// Text of the Playwright checkout's TypeScript files.
    pub pw_texts: BTreeMap<String, String>,
    /// The frontend's main sources (`fe`), and the backend's main Kotlin (`be`).
    pub fe_texts: BTreeMap<String, String>,
    pub be_texts: BTreeMap<String, String>,
    /// Declared test-tag prefix -> the feature nodes owning the frontend files declaring it.
    tags: BTreeMap<String, BTreeSet<String>>,
    /// Helper definitions of all helper files, by name.
    helper_defs: BTreeMap<String, String>,
    /// The backend's member functions, and the frontend's API methods.
    code: Code,
    api: Vec<ApiMethod>,
    /// How often each identifier occurs across the frontend's and the backend's sources.
    fe_words: HashMap<String, usize>,
    be_words: HashMap<String, usize>,
}

impl Project {
    pub fn read(graph: Graph, checkouts: Vec<Checkout>) -> Result<Project> {
        let pw = checkouts
            .iter()
            .find(|c| c.prefix == PW)
            .context("no Playwright checkout")?;
        let spec_files: Vec<String> = pw
            .files
            .iter()
            .filter(|f| f.ends_with(".spec.ts"))
            .filter(|f| {
                let owners = graph.owners_of(&format!("{PW}:{f}"));
                owners.is_empty() || !owners.iter().all(|o| graph.nodes[*o].inert)
            })
            .cloned()
            .collect();
        let dirs: BTreeSet<&str> = spec_files
            .iter()
            .map(|s| s.rsplit_once('/').map_or("", |(d, _)| d))
            .collect();
        let helper_files: BTreeSet<String> = pw
            .files
            .iter()
            .filter(|f| {
                let dir = f.rsplit_once('/').map_or("", |(d, _)| d);
                (dir.is_empty() || dirs.contains(dir))
                    && f.ends_with(".ts")
                    && !f.ends_with(".spec.ts")
                    && !f.ends_with(".d.ts")
                    && f.as_str() != "playwright.config.ts"
            })
            .cloned()
            .collect();
        let pw_texts = texts(pw, |f| {
            [".ts", ".tsx", ".mjs", ".js"]
                .iter()
                .any(|e| f.ends_with(e))
        })?;
        let test_dir = re(r"/(\w*Test|test)/");
        let fe_texts = match checkouts.iter().find(|c| c.prefix == "fe") {
            Some(fe) => texts(fe, |f| {
                (f.starts_with("shared/src/") || f.starts_with("webApp/src/"))
                    && (f.ends_with(".kt") || f.ends_with(".js"))
                    && !test_dir.is_match(f)
            })?,
            None => BTreeMap::new(),
        };
        let be_texts = match checkouts.iter().find(|c| c.prefix == "be") {
            Some(be) => texts(be, |f| {
                f.starts_with("src/") && f.ends_with(".kt") && f.contains("/main/")
            })?,
            None => BTreeMap::new(),
        };
        let mut tags: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for (path, text) in &fe_texts {
            if path.starts_with("shared/src/") && path.ends_with(".kt") {
                let owners: Vec<&str> = graph
                    .owners_of(&format!("fe:{path}"))
                    .into_iter()
                    .filter(|id| {
                        let n = &graph.nodes[*id];
                        !n.probe && !n.inert && !n.all
                    })
                    .collect();
                for prefix in facts::tag_prefixes(text) {
                    let entry = tags.entry(prefix).or_default();
                    entry.extend(owners.iter().map(|o| o.to_string()));
                }
            }
        }
        let mut helper_defs = BTreeMap::new();
        for f in &helper_files {
            helper_defs.extend(text::helper_defs(&pw_texts[f]));
        }
        Ok(Project {
            graph,
            checkouts,
            spec_files,
            helper_files,
            pw_texts,
            tags,
            helper_defs,
            code: Code::new(&be_texts),
            api: routes::api_methods(&fe_texts),
            fe_words: word_counts(&fe_texts),
            be_words: word_counts(&be_texts),
            be_texts,
            fe_texts,
        })
    }

    fn spec_text(&self, spec: &str) -> &str {
        self.pw_texts.get(spec).map_or("", String::as_str)
    }

    pub fn spec_facts(&self, spec: &str) -> Facts {
        let text = self.spec_text(spec);
        facts::of_spec(
            text,
            &text::helper_defs(text),
            &self.helper_defs,
            &self.graph.plumbing,
        )
    }

    /// The nodes a spec links to beyond its hand-written list: the endpoint nodes of the paths it
    /// names, and the feature owners of the frontend files declaring the tags it uses.
    pub fn derived_links(&self, facts: &Facts) -> BTreeSet<&str> {
        let graph = &self.graph;
        let mut out = BTreeSet::new();
        for e in &facts.endpoints {
            if !facts::is_shell_endpoint(e) {
                out.extend(graph.endpoint_nodes(e));
            }
        }
        for tag in &facts.tags {
            for (prefix, owners) in &self.tags {
                if facts::tag_matches(tag, prefix) {
                    out.extend(owners.iter().map(String::as_str));
                }
            }
        }
        out
    }

    /// The spec's hand-written links, plus those its kind implies: a fidelity capture depends on
    /// the theme, a spec pinning the server's day on its clock.
    pub fn hand_links(&self, spec: &str) -> BTreeSet<&str> {
        let graph = &self.graph;
        let mut out: BTreeSet<&str> = graph
            .specs
            .get(spec)
            .map(|l| l.iter().map(String::as_str).collect())
            .unwrap_or_default();
        if spec.starts_with("fidelity/") && graph.nodes.contains_key("vis:theme") {
            out.insert("vis:theme");
        }
        if self.spec_text(spec).contains("pinServerDay(") && graph.nodes.contains_key("be:clock") {
            out.insert("be:clock");
        }
        out
    }

    pub fn closure(&self, spec: &str, facts: &Facts) -> BTreeSet<&str> {
        let mut start = self.hand_links(spec);
        start.extend(self.derived_links(facts));
        self.graph.closure(start)
    }

    /// The hash of the imported helper files as one test runs them: each file without the
    /// helper definitions the test does not reach. A definition is reached when the test's
    /// text, a local helper it reaches, or a reached definition names it; the helpers every spec
    /// runs (`plumbing`) and everything outside a definition always count.
    fn called_helpers_hash(
        &self,
        files: &BTreeSet<String>,
        own: &str,
        local: &BTreeMap<String, String>,
    ) -> Result<String> {
        static WORD: LazyLock<Regex> = LazyLock::new(|| re(r"[A-Za-z_$][\w$]*"));
        let start = format!(
            "{own}\n{}",
            facts::reach(own, local, &BTreeMap::new(), &BTreeSet::new())
        );
        let mut reached: BTreeSet<&str> = BTreeSet::new();
        let mut stack = vec![start];
        while let Some(text) = stack.pop() {
            for w in WORD.find_iter(&text) {
                if let Some((name, def)) = self.helper_defs.get_key_value(w.as_str())
                    && reached.insert(name.as_str())
                {
                    stack.push(def.clone());
                }
            }
        }
        let mut digest = Digest::new();
        for f in files {
            let mut text = self.pw_texts.get(f).cloned().unwrap_or_default();
            for (name, def) in text::helper_defs(&text.clone()) {
                if !reached.contains(name.as_str()) && !self.graph.plumbing.contains(&name) {
                    text = text.replacen(&def, "", 1);
                }
            }
            digest
                .field(f)
                .field(&of_bytes(&text::normalized(f, text.as_bytes())));
        }
        Ok(digest.finish())
    }

    /// Whether a Playwright file is a spec, a spec's asset (snapshots, mockups) or a helper:
    /// what a spec's own components cover.
    pub fn suite_file(&self, rel: &str) -> bool {
        self.helper_files.contains(rel) || self.spec_of_asset(rel).is_some()
    }

    fn spec_of_asset(&self, rel: &str) -> Option<&str> {
        self.spec_files
            .iter()
            .find(|s| {
                rel == s.as_str()
                    || rel == format!("{s}.mockups")
                    || rel.starts_with(&format!("{s}-snapshots/"))
            })
            .map(String::as_str)
    }
}

fn word_counts(texts: &BTreeMap<String, String>) -> HashMap<String, usize> {
    static WORD: LazyLock<Regex> = LazyLock::new(|| re(r"\w+"));
    let mut out = HashMap::new();
    for text in texts.values() {
        for w in WORD.find_iter(text) {
            *out.entry(w.as_str().to_string()).or_insert(0) += 1;
        }
    }
    out
}

/// A Kotlin source without the private or internal constants nothing reads, as `rts-select.mjs`
/// drops an added one: such a line is no input of anything. Only for sources whose readers are
/// all counted (the frontend's and the backend's main sources).
fn without_unread_constants<'a>(
    project: &Project,
    prefix: &str,
    rel: &str,
    content: &'a [u8],
) -> Cow<'a, [u8]> {
    static CONSTANT: LazyLock<Regex> = LazyLock::new(|| {
        re(r#"^\s*(?:private|internal)\s+(?:const\s+)?val\s+(\w+)\s*=\s*[\w."]+\s*$"#)
    });
    let (texts, words) = match prefix {
        "fe" => (&project.fe_texts, &project.fe_words),
        "be" => (&project.be_texts, &project.be_words),
        _ => return Cow::Borrowed(content),
    };
    if !rel.ends_with(".kt") || !texts.contains_key(rel) {
        return Cow::Borrowed(content);
    }
    let text = String::from_utf8_lossy(content);
    let unread = |l: &str| {
        CONSTANT
            .captures(l)
            .is_some_and(|c| words.get(&c[1]).copied() == Some(1))
    };
    if !text.lines().any(unread) {
        return Cow::Borrowed(content);
    }
    let kept: Vec<&str> = text.split('\n').filter(|l| !unread(l)).collect();
    Cow::Owned(kept.join("\n").into_bytes())
}

fn texts(checkout: &Checkout, keep: impl Fn(&str) -> bool) -> Result<BTreeMap<String, String>> {
    let mut out = BTreeMap::new();
    for f in checkout.files.iter().filter(|f| keep(f)) {
        let path = checkout.root.join(f);
        let bytes = fs::read(&path).with_context(|| format!("reading {}", path.display()))?;
        out.insert(f.clone(), String::from_utf8_lossy(&bytes).into_owned());
    }
    Ok(out)
}

/// Where a piece of a file's content goes.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Target {
    Node(String),
    /// A backend route (`{}` one segment): the specs naming it, and those reaching a screen whose
    /// API method calls it.
    Route(String),
    /// The specs carrying `@smoke` tests: what `rts-select.mjs` answers with its smoke tail.
    Smoke,
    /// A migration naming no table or one no node owns: every spec.
    Migrations,
    /// Owned by no node: every spec.
    Unowned,
}

/// The pieces of one file and where each goes. Nothing for a file that is never an input.
fn split_file(project: &Project, prefix: &str, rel: &str, content: &[u8]) -> Vec<(Target, String)> {
    let graph = &project.graph;
    let path = format!("{prefix}:{rel}");
    if INERT.is_match(rel) || (prefix == PW && project.suite_file(rel)) {
        return Vec::new();
    }
    let owners = graph.owners_of(&path);
    if !owners.is_empty() && owners.iter().all(|o| graph.nodes[*o].inert) {
        return Vec::new();
    }
    let content = &*without_unread_constants(project, prefix, rel, content);
    let hash = |bytes: &[u8]| of_bytes(&text::normalized(rel, bytes));
    let text = || String::from_utf8_lossy(content).into_owned();
    if prefix == "be" {
        if MIGRATION.is_match(&path) {
            let normal = text::normalized(rel, content);
            let tables = migration_tables(&String::from_utf8_lossy(&normal));
            let nodes: Vec<Vec<&str>> = tables.iter().map(|t| graph.table_nodes(t)).collect();
            let digest = of_bytes(&normal);
            if tables.is_empty() || nodes.iter().any(Vec::is_empty) {
                return vec![(Target::Migrations, digest)];
            }
            let ids: BTreeSet<&str> = nodes.into_iter().flatten().collect();
            return ids
                .into_iter()
                .map(|id| (Target::Node(id.to_string()), digest.clone()))
                .collect();
        }
        if GATEWAY_CODE.is_match(rel) {
            return vec![(Target::Smoke, hash(content))];
        }
        if GATEWAY_YML.is_match(rel) {
            return gateway_yml(project, &text());
        }
        if APP_YML.is_match(rel) {
            return app_yml(project, &text());
        }
        let plain = |o: &&str| {
            let n = &graph.nodes[*o];
            !n.probe && !n.all && !n.inert
        };
        if rel.starts_with(APP_KOTLIN)
            && rel.ends_with(".kt")
            && !owners.is_empty()
            && owners.iter().all(plain)
        {
            return by_route(project, rel, &owners, &text());
        }
    }
    let declared = graph.declaration_owners(&path);
    if !declared.is_empty() && rel.ends_with(".kt") {
        let mut out = Vec::new();
        for (name, lines) in text::kotlin_declarations(&text()) {
            let digest = Digest::new()
                .field(name.as_deref().unwrap_or(""))
                .field(&of_bytes(&text::normalized(rel, lines.as_bytes())))
                .finish();
            let own: Vec<&str> = declared
                .iter()
                .filter(|(d, _)| Some(*d) == name.as_deref())
                .map(|(_, id)| *id)
                .collect();
            let targets = if own.is_empty() {
                file_targets(graph, &owners)
            } else {
                own.into_iter().map(|id| Target::Node(id.into())).collect()
            };
            out.extend(targets.into_iter().map(|t| (t, digest.clone())));
        }
        return out;
    }
    let digest = hash(content);
    file_targets(graph, &owners)
        .into_iter()
        .map(|t| (t, digest.clone()))
        .collect()
}

/// Backend Kotlin owned by feature nodes, piece by piece: a piece whose routes resolve goes to
/// them, any other to the file's owners.
fn by_route(project: &Project, rel: &str, owners: &[&str], text: &str) -> Vec<(Target, String)> {
    let mut out = Vec::new();
    for (name, lines) in routes::pieces(text) {
        let digest = Digest::new()
            .field(name.as_deref().unwrap_or(""))
            .field(&of_bytes(&text::normalized(rel, lines.as_bytes())))
            .finish();
        let targets = match name.and_then(|n| routes::routes_for(&project.code, rel, &n)) {
            Some(found) => found
                .into_iter()
                .map(|r| {
                    if r == "@smoke" {
                        Target::Smoke
                    } else {
                        Target::Route(r)
                    }
                })
                .collect(),
            None => file_targets(&project.graph, owners),
        };
        out.extend(targets.into_iter().map(|t| (t, digest.clone())));
    }
    out
}

fn file_targets(graph: &Graph, owners: &[&str]) -> Vec<Target> {
    if owners.is_empty() {
        return vec![Target::Unowned];
    }
    owners
        .iter()
        .filter(|o| !graph.nodes[**o].inert)
        .map(|o| Target::Node(o.to_string()))
        .collect()
}

/// The tables a migration creates, alters, drops, indexes or writes.
fn migration_tables(sql: &str) -> BTreeSet<String> {
    static TABLE: LazyLock<Regex> = LazyLock::new(|| {
        re(concat!(
            r#"(?i)\b(?:create|alter|drop)\s+(?:table|index[^;]*?\bon)\s+(?:if\s+(?:not\s+)?exists\s+)?(?:public\.)?"?(\w+)"?"#,
            r#"|\b(?:update|insert\s+into|delete\s+from)\s+(?:public\.)?"?(\w+)"?"#,
        ))
    });
    TABLE
        .captures_iter(sql)
        .filter_map(|c| c.get(1).or(c.get(2)))
        .map(|m| m.as_str().to_lowercase())
        .collect()
}

/// The meaningful lines of a YAML file: index, key path, text.
fn yaml_lines(text: &str) -> Vec<(usize, String, String)> {
    let lines: Vec<&str> = text.lines().collect();
    lines
        .iter()
        .enumerate()
        .filter(|(_, l)| {
            let t = l.trim_start();
            !t.is_empty() && !t.starts_with('#')
        })
        .map(|(i, l)| (i, text::yaml_key(&lines, i), l.trim().to_string()))
        .collect()
}

fn line_piece(key: &str, line: &str) -> String {
    Digest::new().field(key).field(line).finish()
}

/// The gateway's settings: each endpoint node gets the route serving each of its paths, so a
/// route moved in front of it reaches it; route filters, the sign-in routes and other settings
/// go to the smoke specs; an allowed CORS header goes to the nodes whose frontend code sends it.
fn gateway_yml(project: &Project, yml: &str) -> Vec<(Target, String)> {
    let graph = &project.graph;
    let routes = text::gateway_routes(yml);
    let served = |path: &str| match text::route_of(&routes, path) {
        Some(r) => format!("{} {}", r.id, r.uri),
        None => "-".to_string(),
    };
    let mut out = Vec::new();
    for (id, node) in &graph.nodes {
        for p in &node.paths {
            let probe = p.strip_suffix("**").map_or(p.clone(), |s| format!("{s}x"));
            let probe = probe.replace('*', "x").replace("{}", "x");
            out.push((Target::Node(id.clone()), line_piece(p, &served(&probe))));
        }
    }
    for shell in SHELL_ROUTES {
        out.push((Target::Smoke, line_piece(shell, &served(shell))));
    }
    let routing = re(r"\.routes(\.|$)");
    let route_line = re(r"Path=|\bid:|uri:");
    let header_item = re(r"^-\s*[A-Z][\w-]+$");
    for (_, key, line) in yaml_lines(yml) {
        let piece = line_piece(&key, &line);
        if routing.is_match(&key) || line.starts_with('-') && line.contains("Path=") {
            // Which route serves a path is above; a route's other settings are smoke-tested.
            if !route_line.is_match(&line) {
                out.push((Target::Smoke, piece));
            }
            continue;
        }
        let headers = key.contains("allowedHeaders") || key.contains("exposedHeaders");
        if headers || (header_item.is_match(&line) && key.contains("globalcors")) {
            let header = line.trim_start_matches('-').trim();
            let quoted = format!("\"{header}\"");
            let mut ids: BTreeSet<String> = project
                .fe_texts
                .iter()
                .filter(|(_, t)| t.contains(&quoted))
                .flat_map(|(p, _)| graph.owners_of(&format!("fe:{p}")))
                .map(String::from)
                .collect();
            ids.extend(
                graph
                    .header_nodes
                    .get(&header.to_lowercase())
                    .into_iter()
                    .flatten()
                    .cloned(),
            );
            if ids.is_empty() {
                out.push((Target::Smoke, piece));
            } else {
                out.extend(ids.into_iter().map(|id| (Target::Node(id), piece.clone())));
            }
            continue;
        }
        out.push((Target::Smoke, piece));
    }
    out
}

/// The backend's settings, key by key: to the node `springKeys` names, to the nodes owning the
/// code that reads the key, or, for Spring's own keys and keys nothing reads, to the smoke specs.
fn app_yml(project: &Project, yml: &str) -> Vec<(Target, String)> {
    let graph = &project.graph;
    let global = re(r"^(spring|server|logging|management|springdoc)(\.|$)");
    let mut out = Vec::new();
    for (_, key, line) in yaml_lines(yml) {
        let piece = line_piece(&key, &line);
        let readers: Vec<&str> = match graph.spring_keys.iter().find(|(r, _)| r.is_match(&key)) {
            Some((_, id)) if id == "multipart" => project
                .be_texts
                .iter()
                .filter(|(p, t)| p.ends_with("Controller.kt") && t.contains("MULTIPART_FORM_DATA"))
                .map(|(p, _)| p.as_str())
                .collect(),
            Some((_, id)) => {
                out.push((Target::Node(id.clone()), piece));
                continue;
            }
            None if key.is_empty() || global.is_match(&key) => Vec::new(),
            None => key_readers(project, &key),
        };
        let ids: BTreeSet<&str> = readers
            .iter()
            .flat_map(|r| graph.owners_of(&format!("be:{r}")))
            .collect();
        if ids.is_empty() {
            out.push((Target::Smoke, piece));
        } else {
            out.extend(
                ids.into_iter()
                    .map(|id| (Target::Node(id.to_string()), piece.clone())),
            );
        }
    }
    out
}

/// Backend files reading a key or one of its parents (`${a.b}`, `@ConfigurationProperties`).
fn key_readers<'a>(project: &'a Project, key: &str) -> Vec<&'a str> {
    let parts: Vec<&str> = key.split('.').collect();
    let camel = |s: &str| {
        let mut out = String::new();
        let mut up = false;
        for c in s.chars() {
            if c == '-' {
                up = true;
            } else if up {
                out.extend(c.to_uppercase());
                up = false;
            } else {
                out.push(c);
            }
        }
        out
    };
    static PROPS: LazyLock<Regex> =
        LazyLock::new(|| re(r#"@ConfigurationProperties\((?:prefix\s*=\s*)?"([^"]*)""#));
    let mut readers = Vec::new();
    for (path, t) in &project.be_texts {
        let props: Vec<&str> = PROPS
            .captures_iter(t)
            .map(|c| c.get(1).unwrap().as_str())
            .collect();
        for k in (2..=parts.len()).rev() {
            let prefix = parts[..k].join(".");
            if t.contains(&format!("${{{prefix}}}"))
                || t.contains(&format!("${{{prefix}:"))
                || props.contains(&prefix.as_str())
                || (k < parts.len() && t.contains(&format!("${{{}", camel(&prefix))))
            {
                readers.push(path.as_str());
                break;
            }
        }
    }
    readers
}

/// The Playwright files a file imports, followed through their own imports, itself included.
pub fn imports(project: &Project, from: &str) -> BTreeSet<String> {
    static IMPORT: LazyLock<Regex> =
        LazyLock::new(|| re(r#"(?:\bfrom|\bimport)\s*\(?\s*['"](\.{1,2}/[^'"]+)['"]"#));
    let pw = &project
        .checkouts
        .iter()
        .find(|c| c.prefix == PW)
        .unwrap()
        .files;
    let mut seen = BTreeSet::new();
    let mut stack = vec![from.to_string()];
    while let Some(file) = stack.pop() {
        if !seen.insert(file.clone()) {
            continue;
        }
        let Some(text) = project.pw_texts.get(&file) else {
            continue;
        };
        let dir = file.rsplit_once('/').map_or("", |(d, _)| d);
        for c in IMPORT.captures_iter(text) {
            let base = join(dir, &c[1]);
            let found = ["", ".ts", ".tsx", ".mjs", ".js", "/index.ts"]
                .iter()
                .map(|ext| format!("{base}{ext}"))
                .find(|p| pw.contains(p));
            stack.extend(found);
        }
    }
    seen
}

fn join(dir: &str, rel: &str) -> String {
    let mut parts: Vec<&str> = dir.split('/').filter(|p| !p.is_empty()).collect();
    for p in rel.split('/') {
        match p {
            "." | "" => {}
            ".." => {
                parts.pop();
            }
            p => parts.push(p),
        }
    }
    parts.join("/")
}

/// A main Kotlin source of a module (`shared/src/commonMain/kotlin/...kt`): code a UI test runs as
/// compiled functions, not test code, resources or build files.
fn main_kotlin(rel: &str) -> bool {
    rel.ends_with(".kt")
        && rel
            .split('/')
            .collect::<Vec<_>>()
            .windows(3)
            .any(|w| w[0] == "src" && w[1].ends_with("Main") && w[2] == "kotlin")
}

/// A component name for the state file: node ids are names, and names live for the process.
fn name(s: &str) -> &'static str {
    static NAMES: LazyLock<Mutex<BTreeSet<&'static str>>> = LazyLock::new(Mutex::default);
    let mut names = NAMES.lock().unwrap();
    if let Some(n) = names.get(s) {
        return n;
    }
    let n: &'static str = Box::leak(s.to_string().into_boxed_str());
    names.insert(n);
    n
}

/// A unit before its graph components: its id, its facts, and the hashes of its own text and of
/// the helpers it runs.
struct Unit {
    id: String,
    facts: Facts,
    spec: String,
    helpers: String,
}

/// The specs and their keys.
pub struct Model {
    id: &'static str,
    units: Vec<String>,
    parts: HashMap<String, Components>,
    facts: HashMap<String, Value>,
}

impl Model {
    /// The model of every spec, or, `per_test`, of every test of every spec (`<spec>:<line>`; a
    /// spec whose tests cannot be told apart stays one unit).
    pub fn build(
        project: &Project,
        per_test: bool,
        observed_frontend: Option<&BTreeSet<String>>,
    ) -> Result<Model> {
        let graph = &project.graph;
        // Every file's pieces, by where they go; and the same without the frontend's main Kotlin,
        // for the UI units when `observed_frontend` leaves that code to what each test is seen to run.
        let mut pieces: BTreeMap<Target, Digest> = BTreeMap::new();
        let mut ui_pieces: BTreeMap<Target, Digest> = BTreeMap::new();
        for checkout in &project.checkouts {
            for rel in &checkout.files {
                let path = checkout.root.join(rel);
                let Ok(content) = fs::read(&path) else {
                    // Listed by git, gone from the disk: deleted in the working tree.
                    if path.exists() {
                        bail!("reading {}", path.display());
                    }
                    continue;
                };
                let label = format!("{}:{rel}", checkout.prefix);
                let observed =
                    observed_frontend.is_some() && checkout.prefix == "fe" && main_kotlin(rel);
                for (target, hash) in split_file(project, &checkout.prefix, rel, &content) {
                    if !observed {
                        ui_pieces
                            .entry(target.clone())
                            .or_insert_with(Digest::new)
                            .field(&label)
                            .field(&hash);
                    }
                    pieces
                        .entry(target)
                        .or_insert_with(Digest::new)
                        .field(&label)
                        .field(&hash);
                }
            }
        }
        let pieces: BTreeMap<Target, String> =
            pieces.into_iter().map(|(t, d)| (t, d.finish())).collect();
        let ui_pieces: BTreeMap<Target, String> = ui_pieces
            .into_iter()
            .map(|(t, d)| (t, d.finish()))
            .collect();
        let pw_root = &project
            .checkouts
            .iter()
            .find(|c| c.prefix == PW)
            .unwrap()
            .root;
        let hash_files = |files: &BTreeSet<String>| -> Result<String> {
            let mut digest = Digest::new();
            for f in files {
                let bytes = fs::read(pw_root.join(f)).with_context(|| format!("reading {f}"))?;
                digest
                    .field(f)
                    .field(&of_bytes(&text::normalized(f, &bytes)));
            }
            Ok(digest.finish())
        };
        let config = hash_files(&imports(project, "playwright.config.ts"))?;
        let mut units: Vec<String> = graph
            .specs
            .keys()
            .filter(|s| project.spec_files.contains(s))
            .cloned()
            .collect();
        units.sort();
        let mut assets: BTreeMap<&str, BTreeSet<String>> = BTreeMap::new();
        let pw_files = &project
            .checkouts
            .iter()
            .find(|c| c.prefix == PW)
            .unwrap()
            .files;
        for f in pw_files {
            if let Some(spec) = project.spec_of_asset(f) {
                assets.entry(spec).or_default().insert(f.clone());
            }
        }
        // Each route's pattern, and the nodes owning the screens that call it.
        let route_reach: BTreeMap<&str, (Regex, BTreeSet<&str>)> = pieces
            .keys()
            .filter_map(|t| match t {
                Target::Route(r) => Some(r.as_str()),
                _ => None,
            })
            .map(|r| {
                let pattern = routes::route_pattern(r);
                let nodes = routes::callers_of(&pattern, &project.api, &project.fe_texts)
                    .into_iter()
                    .flat_map(|f| graph.owners_of(&format!("fe:{f}")))
                    .collect();
                (r, (pattern, nodes))
            })
            .collect();
        let mut facts = HashMap::new();
        let mut all_units = Vec::new();
        for spec in &units {
            let own = assets.remove(spec.as_str()).unwrap_or_default();
            let mut helpers = imports(project, spec);
            helpers.remove(spec);
            let text = project.spec_text(spec);
            let tests = if per_test {
                text::spec_tests(text).unwrap_or_default()
            } else {
                Vec::new()
            };
            if tests.is_empty() {
                let unit = Unit {
                    id: spec.clone(),
                    facts: project.spec_facts(spec),
                    spec: hash_files(&own)?,
                    helpers: hash_files(&helpers)?,
                };
                all_units.push((spec.as_str(), unit));
                continue;
            }
            // Outside every test: imports, hooks, local helpers, describe heads.
            let mut outside = String::new();
            let mut at = 0;
            for t in &tests {
                outside.push_str(&text[at..t.start]);
                at = t.end;
            }
            outside.push_str(&text[at..]);
            let mut assets_only = own.clone();
            assets_only.remove(spec);
            let assets_hash = hash_files(&assets_only)?;
            let hooks = text::hooks(text);
            let local = text::helper_defs(text);
            for t in &tests {
                let body = &text[t.start..t.end];
                let spec_hash = Digest::new()
                    .field(&assets_hash)
                    .field(&of_bytes(&text::normalized(spec, outside.as_bytes())))
                    .field(&of_bytes(&text::normalized(spec, body.as_bytes())))
                    .finish();
                let own_text = format!("{body}\n{hooks}");
                let unit = Unit {
                    id: format!("{spec}:{}", t.line),
                    facts: facts::of_spec(&own_text, &local, &project.helper_defs, &graph.plumbing),
                    spec: spec_hash,
                    helpers: project.called_helpers_hash(&helpers, &own_text, &local)?,
                };
                all_units.push((spec.as_str(), unit));
            }
        }
        let mut parts = HashMap::new();
        for (spec, unit) in &all_units {
            let spec_facts = &unit.facts;
            let mut links = project.hand_links(spec);
            links.extend(project.derived_links(spec_facts));
            let closure = graph.closure(links.iter().copied());
            // What the unit drives, for the screens calling a route: the screens it links itself
            // (by hand or through its tags), and every other node its links reach. A screen it
            // reaches only through another node's `deps` is not one it drives.
            let drives =
                |n: &str| links.contains(n) || (closure.contains(n) && !n.starts_with("scr:"));
            // The smoke tail of `rts-select.mjs`: the specs with `@smoke` tests, and the API suite.
            let smoke = spec.starts_with("api/") || project.spec_text(spec).contains("@smoke");
            let mut c = Components::from([
                ("spec", unit.spec.clone()),
                ("helpers", unit.helpers.clone()),
                ("config", config.clone()),
            ]);
            // A UI unit of a spec the `playwright-wasm` stack watches has its frontend Kotlin keyed
            // there instead; the API and Android specs, and specs it does not watch, keep it here.
            let watched = observed_frontend.is_some_and(|specs| specs.contains(*spec))
                && !spec.starts_with("api/")
                && !spec.starts_with("android/");
            let own_pieces = if watched { &ui_pieces } else { &pieces };
            for (target, hash) in own_pieces {
                let reaches = match target {
                    Target::Node(id) => affects(graph, id, &unit.id, &closure, smoke),
                    Target::Route(r) => {
                        let (pattern, nodes) = &route_reach[r.as_str()];
                        spec_facts.endpoints.iter().any(|e| pattern.is_match(e))
                            || nodes.iter().any(|n| drives(n))
                    }
                    Target::Smoke => smoke,
                    Target::Migrations | Target::Unowned => true,
                };
                if reaches {
                    let component = match target {
                        Target::Node(id) => name(id),
                        Target::Route(r) => name(&format!("route:{r}")),
                        Target::Smoke => "smoke",
                        Target::Migrations => "migrations",
                        Target::Unowned => "unowned",
                    };
                    c.insert(component, hash.clone());
                }
            }
            facts.insert(
                unit.id.clone(),
                json!({
                    "links": project.hand_links(spec),
                    "derived": project.derived_links(spec_facts),
                    "closure": closure,
                    "smoke": smoke,
                    "components": c.keys().collect::<Vec<_>>(),
                }),
            );
            parts.insert(unit.id.clone(), c);
        }
        let units = all_units.into_iter().map(|(_, u)| u.id).collect();
        Ok(Model {
            id: if per_test { "graph-test-1" } else { "graph-1" },
            units,
            parts,
            facts,
        })
    }
}

impl Model {
    /// Only the units of these specs; their keys are what the whole suite gives them.
    pub fn only(mut self, specs: &BTreeSet<String>) -> Model {
        self.units.retain(|u| {
            let spec = match u.rsplit_once(':') {
                Some((s, line)) if line.chars().all(|c| c.is_ascii_digit()) => s,
                _ => u.as_str(),
            };
            specs.contains(spec)
        });
        self
    }
}

/// Whether a change to what node `id` owns reaches the spec, as `rts-select.mjs` decides it.
/// `unit` is a spec, or one of its tests as `<spec>:<line>`; `named` lists either.
fn affects(graph: &Graph, id: &str, unit: &str, closure: &BTreeSet<&str>, smoke: bool) -> bool {
    let spec = unit.rsplit_once(':').map_or(unit, |(s, _)| s);
    let Some(node) = graph.nodes.get(id) else {
        return false;
    };
    let reached = std::iter::once(id)
        .chain(node.deps_rev.iter().map(String::as_str))
        .chain(node.touches.iter().map(String::as_str));
    reached.into_iter().any(|x| {
        let Some(n) = graph.nodes.get(x) else {
            return false;
        };
        closure.contains(x)
            || n.all
            || (n.probe && smoke)
            || n.named
                .iter()
                .any(|s| s == unit || s.split(':').next() == Some(spec) && !s.contains(':'))
    })
}

impl Analysis for Model {
    fn id(&self) -> &'static str {
        self.id
    }

    fn units(&self) -> &[String] {
        &self.units
    }

    /// The directory of the spec, which is the Playwright project it runs in.
    fn kind(&self, unit: &str) -> &'static str {
        match unit.split('/').next() {
            Some("tests") => "tests",
            Some("fidelity") => "fidelity",
            Some("api") => "api",
            Some("android") => "android",
            _ => "other",
        }
    }

    fn components(&self, unit: &str) -> Result<Components> {
        Ok(self.parts[unit].clone())
    }

    fn facts(&self, unit: &str) -> Value {
        self.facts[unit].clone()
    }
}

#[cfg(test)]
pub mod testkit {
    //! A small graph and checkouts on disk.

    use super::*;

    pub struct Fixture {
        pub dir: tempfile::TempDir,
    }

    pub const GRAPH: &str = r#"{
      "vars": {"S": "fe:shared/src/ui"},
      "plumbing": ["signIn"],
      "springKeys": [["^spring\\.servlet\\.multipart", "multipart"], ["^spring\\.jackson", "named:breadth"]],
      "headerNodes": {"x-day": ["be:clock"]},
      "specs": {
        "tests/plan.spec.ts": ["scr:plan"],
        "tests/body.spec.ts": ["scr:body"],
        "tests/shell.spec.ts": ["harness"],
        "api/units.spec.ts": ["harness"]
      },
      "nodes": {
        "scr:plan": {"files": ["$S/plan/**"], "deps": ["ep:plan"]},
        "scr:body": {"files": ["$S/body/**", "$S/Shell.kt#BodyHost"], "deps": ["ep:body"]},
        "fe-api:plan": {"files": ["fe:shared/src/api/PlanApi.kt"], "deps_rev": ["ep:plan"]},
        "ep:plan": {"files": ["be:src/app/src/main/kotlin/plan/**"], "paths": ["/api/plans", "/api/plans/**"], "tables": ["plan*"]},
        "ep:body": {"files": ["be:src/app/src/main/kotlin/body/**"], "paths": ["/api/body/**"], "tables": ["weigh_in"]},
        "be:clock": {"files": ["be:src/app/src/main/kotlin/Clock.kt"]},
        "harness": {},
        "probe:shell": {"files": ["$S/Shell.kt", "be:src/app/src/main/kotlin/auth/**"], "probe": true},
        "all:runtime": {"files": ["be:src/gateway/**", "be:src/app/src/main/resources/application.yml", "pw:playwright.config.ts", "pw:package.json"], "all": true},
        "inert": {"files": ["fe:docs/**", "pw:rts/**", "be:src/app/src/main/resources/application-prod.yml"], "inert": true},
        "named:breadth": {"named": ["tests/body.spec.ts"]}
      }
    }"#;

    impl Fixture {
        pub fn new() -> Fixture {
            let fixture = Fixture {
                dir: tempfile::tempdir().unwrap(),
            };
            for (path, text) in [
                ("pw/rts/graph.json", GRAPH),
                (
                    "pw/playwright.config.ts",
                    "import { x } from './env';\nexport default {};\n",
                ),
                ("pw/env.ts", "export const x = 1;\n"),
                ("pw/package.json", "{}\n"),
                (
                    "pw/fixtures.ts",
                    "export async function signIn(p) { await p.post('/api/auth/login'); }\nexport async function openPlan(p) { await p.goto('/api/plans/{id}'); }\n",
                ),
                (
                    "pw/tests/plan.spec.ts",
                    "import { signIn, openPlan } from '../fixtures';\ntest('plan', async () => { await signIn(p); await openPlan(p); });\n",
                ),
                (
                    "pw/tests/body.spec.ts",
                    "import { signIn } from '../fixtures';\ntest('body @smoke', async () => { await signIn(p); await tap('body_row_1'); pinServerDay(p); });\n",
                ),
                ("pw/tests/shell.spec.ts", "test('shell', async () => {});\n"),
                ("pw/api/units.spec.ts", "test('units', async () => {});\n"),
                ("pw/tests/plan.spec.ts-snapshots/a.png", "png"),
                (
                    "fe/shared/src/ui/plan/PlanScreen.kt",
                    "fun PlanScreen() { Modifier.testTag(\"plan_title\") }\n",
                ),
                (
                    "fe/shared/src/ui/body/BodyScreen.kt",
                    "fun BodyScreen() { Modifier.testTag(\"body_row_$i\") }\n",
                ),
                (
                    "fe/shared/src/ui/Shell.kt",
                    "fun Shell() { x() }\n\nfun BodyHost() { BodyScreen() }\n",
                ),
                (
                    "fe/shared/src/api/PlanApi.kt",
                    "fun plans() = get(\"api/plans\")\n",
                ),
                ("fe/docs/a.txt", "docs\n"),
                (
                    "be/src/app/src/main/kotlin/plan/PlanController.kt",
                    "@RequestMapping(\"/api/plans\")\nclass PlanController { @GetMapping(\"/{id}\") fun one() {} }\n",
                ),
                (
                    "be/src/app/src/main/kotlin/body/BodyController.kt",
                    "@RequestMapping(\"/api/body\")\nclass BodyController { @PostMapping(\"/weigh-ins\", consumes = [MULTIPART_FORM_DATA]) fun add() {} }\n",
                ),
                (
                    "be/src/app/src/main/kotlin/body/Limits.kt",
                    "class Limits(@Value(\"\\${body.max-rows}\") val max: Int)\n",
                ),
                ("be/src/app/src/main/kotlin/Clock.kt", "object Clock\n"),
                (
                    "be/src/app/src/main/kotlin/auth/AuthController.kt",
                    "@RequestMapping(\"/api/auth\")\nclass AuthController { @PostMapping(\"/login\") fun login() {} }\n",
                ),
                (
                    "be/src/app/src/main/resources/application.yml",
                    "spring:\n  jackson:\n    x: 1\n  servlet:\n    multipart:\n      max-file-size: 8MB\nbody:\n  max-rows: 10\nserver:\n  port: 1\n",
                ),
                (
                    "be/src/app/src/main/resources/application-prod.yml",
                    "a: 1\n",
                ),
                (
                    "be/src/app/src/main/resources/db/migration/V1__plan.sql",
                    "CREATE TABLE plan (id int);\n",
                ),
                ("be/src/gateway/src/main/kotlin/Filter.kt", "class Filter\n"),
                (
                    "be/src/gateway/src/main/resources/application.yml",
                    "spring:\n  cloud:\n    gateway:\n          globalcors:\n            allowedHeaders:\n              - X-Day\n          routes:\n            - id: auth\n              uri: http://a\n              predicates:\n                - Path=/api/auth/**\n            - id: backend\n              uri: http://b\n              predicates:\n                - Path=/api/**\n              filters:\n                - RequestSize=1MB\n",
                ),
            ] {
                fixture.write(path, text);
            }
            fixture
        }

        pub fn write(&self, path: &str, text: &str) {
            let path = self.dir.path().join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        }

        pub fn project(&self) -> Result<Project> {
            let checkouts = ["fe", "be", "pw"]
                .iter()
                .map(|prefix| {
                    let root = self.dir.path().join(prefix);
                    let files = crate::hash::walk(&root, true)
                        .unwrap()
                        .into_iter()
                        .map(|(rel, _)| rel)
                        .collect();
                    Checkout {
                        prefix: prefix.to_string(),
                        root,
                        files,
                    }
                })
                .collect();
            let graph = fs::read_to_string(self.dir.path().join("pw/rts/graph.json")).unwrap();
            Project::read(Graph::parse(&graph)?, checkouts)
        }

        pub fn model(&self) -> Model {
            Model::build(&self.project().unwrap(), false, None).unwrap()
        }

        pub fn test_model(&self) -> Model {
            Model::build(&self.project().unwrap(), true, None).unwrap()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::testkit::Fixture;
    use super::*;

    const PLAN: &str = "tests/plan.spec.ts";
    const BODY: &str = "tests/body.spec.ts";
    const SHELL: &str = "tests/shell.spec.ts";
    const API: &str = "api/units.spec.ts";

    /// The specs whose key changes with an edit, and the components that say why.
    fn stale_after(
        fixture: &Fixture,
        edit: impl FnOnce(&Fixture),
    ) -> BTreeMap<String, Vec<String>> {
        let before = fixture.model();
        edit(fixture);
        let after = fixture.model();
        let mut out = BTreeMap::new();
        for unit in after.units() {
            let (a, b) = (&before.parts[unit], &after.parts[unit]);
            let mut why: Vec<String> = b
                .iter()
                .filter(|(n, v)| a.get(*n) != Some(*v))
                .map(|(n, _)| n.to_string())
                .collect();
            why.extend(
                a.keys()
                    .filter(|n| !b.contains_key(*n))
                    .map(|n| n.to_string()),
            );
            if !why.is_empty() {
                out.insert(unit.clone(), why);
            }
        }
        out
    }

    fn stale(pairs: &[(&str, &[&str])]) -> BTreeMap<String, Vec<String>> {
        pairs
            .iter()
            .map(|(u, why)| (u.to_string(), why.iter().map(|w| w.to_string()).collect()))
            .collect()
    }

    #[test]
    fn observed_frontend_leaves_main_kotlin_out_of_the_ui_units_keys_only() {
        let f = Fixture::new();
        let file = "fe/shared/src/commonMain/kotlin/Extra.kt";
        f.write(file, "fun extra() = 1\n");
        let android = "android/app.spec.ts";
        f.write(&format!("pw/{android}"), "test('app', async () => {});\n");
        f.write(
            "pw/rts/graph.json",
            &testkit::GRAPH.replace(
                r#""api/units.spec.ts": ["harness"]"#,
                r#""api/units.spec.ts": ["harness"], "android/app.spec.ts": ["harness"]"#,
            ),
        );
        // The wasm stack watches every spec here but the shell spec; the API and Android specs
        // are listed too, as a list may name them, and still keep the frontend in their keys.
        let watched: BTreeSet<String> = [PLAN, BODY, API, android].map(String::from).into();
        let build =
            |f: &Fixture| Model::build(&f.project().unwrap(), false, Some(&watched)).unwrap();
        let before = build(&f);
        f.write(file, "fun extra() = 2\n");
        let after = build(&f);
        let stale: Vec<&String> = after
            .units()
            .iter()
            .filter(|u| before.parts[*u] != after.parts[*u])
            .collect();
        // The file is owned by no node (`unowned`, every unit): the API spec, which drives no
        // frontend, the Android spec, whose app the wasm stack never runs, and the shell spec,
        // which it does not watch, still see it.
        assert_eq!(stale, [android, API, SHELL]);
        // A frontend resource stays in every unit's key.
        let before = build(&f);
        f.write("fe/shared/src/commonMain/composeResources/a.xml", "<a/>\n");
        let after = build(&f);
        assert!(
            after
                .units()
                .iter()
                .all(|u| before.parts[u] != after.parts[u])
        );
    }

    #[test]
    fn main_kotlin_is_a_main_source_sets_kotlin() {
        assert!(main_kotlin("shared/src/commonMain/kotlin/a/B.kt"));
        assert!(main_kotlin("webApp/src/wasmJsMain/kotlin/Main.kt"));
        assert!(!main_kotlin("shared/src/commonTest/kotlin/a/BTest.kt"));
        assert!(!main_kotlin("shared/src/commonMain/composeResources/a.xml"));
        assert!(!main_kotlin("build.gradle.kts"));
    }

    #[test]
    fn a_uses_edge_is_followed_one_step_from_what_deps_reach() {
        let graph = Graph::parse(
            r#"{"nodes": {
                "scr:home": {"deps": ["ep:week"]},
                "ep:week": {"uses": ["ep:owners"]},
                "ep:owners": {"uses": ["ep:access"], "deps": ["ep:x"]},
                "ep:access": {"uses": ["ep:friends"]},
                "ep:friends": {},
                "ep:x": {}
            }}"#,
        )
        .unwrap();
        let closure: Vec<&str> = graph.closure(["scr:home"]).into_iter().collect();
        assert_eq!(closure, ["ep:owners", "ep:week", "scr:home"]);
        let closure: Vec<&str> = graph.closure(["ep:access"]).into_iter().collect();
        assert_eq!(closure, ["ep:access", "ep:friends"]);
    }

    #[test]
    fn the_units_are_the_specs_the_graph_lists() {
        let model = Fixture::new().model();
        assert_eq!(model.units(), [API, BODY, PLAN, SHELL]);
        assert_eq!(model.kind(PLAN), "tests");
    }

    #[test]
    fn a_spec_reaches_its_links_their_deps_and_what_it_names() {
        let model = Fixture::new().model();
        let closure = |u: &str| model.facts(u)["closure"].clone();
        assert_eq!(closure(PLAN), json!(["ep:plan", "scr:plan"]));
        // Its tag `body_row_1` is declared in the body screen; it pins the server's day.
        assert_eq!(closure(BODY), json!(["be:clock", "ep:body", "scr:body"]));
    }

    #[test]
    fn a_change_to_a_nodes_file_reaches_the_specs_depending_on_the_node() {
        let f = Fixture::new();
        let got = stale_after(&f, |f| {
            f.write(
                "be/src/app/src/main/kotlin/plan/PlanController.kt",
                "class PlanController { fun two() {} }\n",
            )
        });
        assert_eq!(got, stale(&[(PLAN, &["ep:plan"])]));
        // An API client touches its endpoint node (`deps_rev`).
        let got = stale_after(&f, |f| {
            f.write(
                "fe/shared/src/api/PlanApi.kt",
                "fun plans() = get(\"api/plans/v2\")\n",
            )
        });
        assert_eq!(got, stale(&[(PLAN, &["fe-api:plan"])]));
    }

    #[test]
    fn comment_and_formatting_edits_change_no_key() {
        let f = Fixture::new();
        let got = stale_after(&f, |f| {
            f.write(
                "fe/shared/src/ui/plan/PlanScreen.kt",
                "/** The plan. */\nfun PlanScreen() {\n    Modifier.testTag(\"plan_title\")\n}\n",
            );
            f.write("pw/tests/plan.spec.ts", "import { signIn, openPlan } from '../fixtures';\n// opens the plan\ntest('plan', async () => {  await signIn(p);   await openPlan(p); });\n");
            f.write(
                "be/src/app/src/main/resources/db/migration/V1__plan.sql",
                "-- the plans\nCREATE TABLE plan (id int);\n",
            );
        });
        assert_eq!(got, stale(&[]));
    }

    #[test]
    fn an_added_constant_nothing_reads_changes_no_key() {
        let f = Fixture::new();
        let screen = "fe/shared/src/ui/plan/PlanScreen.kt";
        let got = stale_after(&f, |f| {
            f.write(
                screen,
                "fun PlanScreen() { Modifier.testTag(\"plan_title\") }\n\nprivate val UNUSED_GAP = 24.dp\ninternal const val UNUSED_N = 0\n",
            )
        });
        assert_eq!(got, stale(&[]));
        // Once something reads it, it counts, and so does the reader.
        let got = stale_after(&f, |f| {
            f.write(
                screen,
                "fun PlanScreen() { Modifier.testTag(\"plan_title\").padding(UNUSED_GAP) }\n\nprivate val UNUSED_GAP = 24.dp\ninternal const val UNUSED_N = 0\n",
            )
        });
        assert_eq!(got, stale(&[(PLAN, &["scr:plan"])]));
        // A constant read from another file counts in its own file too.
        let got = stale_after(&f, |f| {
            f.write(
                "fe/shared/src/ui/body/BodyScreen.kt",
                "fun BodyScreen() { Modifier.testTag(\"body_row_$i\") }\nfun n() = UNUSED_N\n",
            )
        });
        assert_eq!(got, stale(&[(BODY, &["scr:body"]), (PLAN, &["scr:plan"])]));
    }

    #[test]
    fn an_unowned_file_reaches_every_spec() {
        let f = Fixture::new();
        let got = stale_after(&f, |f| f.write("be/Dockerfile", "FROM x\n"));
        assert_eq!(
            got,
            stale(&[
                (API, &["unowned"]),
                (BODY, &["unowned"]),
                (PLAN, &["unowned"]),
                (SHELL, &["unowned"])
            ])
        );
        // Inert files and test code reach nothing.
        let got = stale_after(&f, |f| {
            f.write("fe/docs/b.txt", "x");
            f.write("be/src/app/src/test/kotlin/ATest.kt", "x");
        });
        assert_eq!(got, stale(&[]));
    }

    #[test]
    fn a_migration_reaches_the_owners_of_its_tables_or_every_spec() {
        let f = Fixture::new();
        let got = stale_after(&f, |f| {
            f.write(
                "be/src/app/src/main/resources/db/migration/V2__rename.sql",
                "UPDATE plan_item SET name = 'x';\n",
            )
        });
        assert_eq!(got, stale(&[(PLAN, &["ep:plan"])]));
        let got = stale_after(&f, |f| {
            f.write(
                "be/src/app/src/main/resources/db/migration/V3__other.sql",
                "UPDATE elsewhere SET a = 1;\n",
            )
        });
        assert_eq!(
            got,
            stale(&[
                (API, &["migrations"]),
                (BODY, &["migrations"]),
                (PLAN, &["migrations"]),
                (SHELL, &["migrations"])
            ])
        );
    }

    #[test]
    fn gateway_edits_reach_the_nodes_whose_route_moved_or_the_smoke_specs() {
        let f = Fixture::new();
        let yml = "be/src/gateway/src/main/resources/application.yml";
        let text = fs::read_to_string(f.dir.path().join(yml)).unwrap();
        // A route in front of `backend` takes the body endpoints.
        let moved = text.replace(
            "            - id: backend\n",
            "            - id: dead\n              uri: http://localhost:9\n              predicates:\n                - Path=/api/body/**\n            - id: backend\n",
        );
        let got = stale_after(&f, |f| f.write(yml, &moved));
        assert_eq!(
            got,
            stale(&[(API, &["smoke"]), (BODY, &["ep:body", "smoke"])])
        );
        // A filter on the route is smoke-tested; gateway code too.
        let got = stale_after(&f, |f| {
            f.write(yml, &moved.replace("RequestSize=1MB", "RequestSize=2MB"))
        });
        assert_eq!(got, stale(&[(API, &["smoke"]), (BODY, &["smoke"])]));
        let got = stale_after(&f, |f| {
            f.write(
                "be/src/gateway/src/main/kotlin/Filter.kt",
                "class Filter2\n",
            )
        });
        assert_eq!(got, stale(&[(API, &["smoke"]), (BODY, &["smoke"])]));
        // An allowed header goes to the nodes that send it.
        let got = stale_after(&f, |f| {
            let t = fs::read_to_string(f.dir.path().join(yml)).unwrap();
            f.write(
                yml,
                &t.replace("- X-Day", "- X-Day2\n              - X-Day"),
            );
        });
        assert_eq!(got, stale(&[(API, &["smoke"]), (BODY, &["smoke"])]));
    }

    #[test]
    fn backend_settings_reach_the_nodes_reading_them() {
        let f = Fixture::new();
        let yml = "be/src/app/src/main/resources/application.yml";
        let text = fs::read_to_string(f.dir.path().join(yml)).unwrap();
        let edit = |from: &str, to: &str| {
            f.write(yml, &text);
            stale_after(&f, |f| f.write(yml, &text.replace(from, to)))
        };
        assert_eq!(
            edit("max-rows: 10", "max-rows: 11"),
            stale(&[(BODY, &["ep:body"])])
        );
        assert_eq!(edit("8MB", "1KB"), stale(&[(BODY, &["ep:body"])]));
        // `springKeys` names a node; Spring's own keys are smoke-tested.
        assert_eq!(edit("x: 1", "x: 2"), stale(&[(BODY, &["named:breadth"])]));
        assert_eq!(
            edit("port: 1", "port: 2"),
            stale(&[(API, &["smoke"]), (BODY, &["smoke"])])
        );
        // The production settings are inert.
        let got = stale_after(&f, |f| {
            f.write(
                "be/src/app/src/main/resources/application-prod.yml",
                "a: 2\n",
            )
        });
        assert_eq!(got, stale(&[]));
    }

    #[test]
    fn a_declaration_owned_apart_reaches_its_own_node() {
        let f = Fixture::new();
        let shell = "fe/shared/src/ui/Shell.kt";
        let got = stale_after(&f, |f| {
            f.write(
                shell,
                "fun Shell() { x() }\n\nfun BodyHost() { BodyScreen(1) }\n",
            )
        });
        assert_eq!(got, stale(&[(BODY, &["scr:body"])]));
        let got = stale_after(&f, |f| {
            f.write(
                shell,
                "fun Shell() { y() }\n\nfun BodyHost() { BodyScreen(1) }\n",
            )
        });
        assert_eq!(
            got,
            stale(&[(API, &["probe:shell"]), (BODY, &["probe:shell"])])
        );
    }

    #[test]
    fn spec_helpers_and_config_are_hashed_by_import() {
        let f = Fixture::new();
        let got = stale_after(&f, |f| {
            f.write("pw/tests/plan.spec.ts-snapshots/a.png", "png2")
        });
        assert_eq!(got, stale(&[(PLAN, &["spec"])]));
        let got = stale_after(&f, |f| {
            f.write("pw/fixtures.ts", "export async function signIn(p) { await p.post('/api/auth/login2'); }\nexport async function openPlan(p) { await p.goto('/api/plans/{id}'); }\n")
        });
        assert_eq!(got, stale(&[(BODY, &["helpers"]), (PLAN, &["helpers"])]));
        let got = stale_after(&f, |f| f.write("pw/env.ts", "export const x = 2;\n"));
        assert_eq!(
            got,
            stale(&[
                (API, &["config"]),
                (BODY, &["config"]),
                (PLAN, &["config"]),
                (SHELL, &["config"])
            ])
        );
    }

    #[test]
    fn backend_code_whose_route_resolves_reaches_the_specs_calling_the_route() {
        let f = Fixture::new();
        let controller = "be/src/app/src/main/kotlin/plan/PlanController.kt";
        f.write(
            controller,
            "@RequestMapping(\"/api/plans\")\nclass PlanController {\n    @GetMapping(\"/{id}\")\n    fun one() = 1\n\n    @PostMapping\n    fun add() = 2\n}\n",
        );
        // The handler of the route the plan spec calls.
        let got = stale_after(&f, |f| {
            f.write(
                controller,
                &fs::read_to_string(f.dir.path().join(controller))
                    .unwrap()
                    .replace("= 1", "= 3"),
            )
        });
        assert_eq!(got, stale(&[(PLAN, &["route:/api/plans/{}"])]));
        // A route no spec calls reaches no spec; a comment reaches nothing.
        let got = stale_after(&f, |f| {
            f.write(
                controller,
                &fs::read_to_string(f.dir.path().join(controller))
                    .unwrap()
                    .replace("= 2", "= 4 // four"),
            )
        });
        assert_eq!(got, stale(&[]));
        // The class head resolves to no route: it counts for the file's owner.
        let got = stale_after(&f, |f| {
            f.write(
                controller,
                &fs::read_to_string(f.dir.path().join(controller))
                    .unwrap()
                    .replace(
                        "class PlanController {",
                        "class PlanController(val x: Int) {",
                    ),
            )
        });
        assert_eq!(got, stale(&[(PLAN, &["ep:plan"])]));
    }

    #[test]
    fn a_route_reaches_the_specs_driving_a_screen_that_calls_it_not_those_depending_on_one() {
        let f = Fixture::new();
        // The plan screen depends on the body screen; only the body spec drives it.
        f.write(
            "pw/rts/graph.json",
            &testkit::GRAPH.replace(
                r#""deps": ["ep:plan"]"#,
                r#""deps": ["ep:plan", "scr:body"]"#,
            ),
        );
        f.write(
            "fe/shared/src/api/BodyApiImpl.kt",
            "class BodyApiImpl : BodyApi {\n    override suspend fun add() = post(\"api/body/weigh-ins\")\n}\n",
        );
        f.write(
            "fe/shared/src/ui/body/BodyScreen.kt",
            "fun BodyScreen(api: BodyApi) { Modifier.testTag(\"body_row_$i\"); api.add() }\n",
        );
        let controller = "be/src/app/src/main/kotlin/body/BodyController.kt";
        let text = |body: &str| {
            format!(
                "@RequestMapping(\"/api/body\")\nclass BodyController {{\n    @PostMapping(\"/weigh-ins\")\n    fun add() = {body}\n}}\n"
            )
        };
        f.write(controller, &text("1"));
        let got = stale_after(&f, |f| f.write(controller, &text("2")));
        assert_eq!(got, stale(&[(BODY, &["route:/api/body/weigh-ins"])]));
    }

    /// The tests whose key changes with an edit, in per-test mode.
    fn stale_tests_after(fixture: &Fixture, edit: impl FnOnce(&Fixture)) -> Vec<String> {
        let before = fixture.test_model();
        edit(fixture);
        let after = fixture.test_model();
        after
            .units()
            .iter()
            .filter(|u| before.parts.get(*u) != after.parts.get(*u))
            .cloned()
            .collect()
    }

    const TWO_TESTS: &str = "import { signIn, openPlan } from '../fixtures';\ntest.beforeEach(async () => { await signIn(p); });\ntest('opens', async () => {\n  await openPlan(p);\n});\ntest('stays', async () => {\n  await p.wait();\n});\n";

    #[test]
    fn per_test_a_unit_is_a_test_keyed_on_its_body_hooks_and_what_it_calls() {
        let f = Fixture::new();
        f.write("pw/tests/shell.spec.ts", TWO_TESTS);
        let model = f.test_model();
        assert!(model.units().contains(&"tests/shell.spec.ts:3".to_string()));
        assert!(model.units().contains(&"tests/shell.spec.ts:6".to_string()));
        // Its own body.
        let got = stale_tests_after(&f, |f| {
            f.write(
                "pw/tests/shell.spec.ts",
                &TWO_TESTS.replace("p.wait()", "p.wait(1)"),
            )
        });
        assert_eq!(got, ["tests/shell.spec.ts:6"]);
        // A hook, or anything else outside the tests: every test of the spec.
        let got = stale_tests_after(&f, |f| {
            f.write(
                "pw/tests/shell.spec.ts",
                &TWO_TESTS.replace("signIn(p)", "signIn(p, 1)"),
            )
        });
        assert_eq!(got, ["tests/shell.spec.ts:3", "tests/shell.spec.ts:6"]);
        // A helper only the first test calls, and the node of the endpoint it names.
        let got = stale_tests_after(&f, |f| {
            f.write(
                "pw/fixtures.ts",
                "export async function signIn(p) { await p.post('/api/auth/login'); }\nexport async function openPlan(p) { await p.goto('/api/plans/{id}', 1); }\n",
            )
        });
        assert_eq!(got, ["tests/plan.spec.ts:2", "tests/shell.spec.ts:3"]);
        let got = stale_tests_after(&f, |f| {
            f.write(
                "be/src/app/src/main/kotlin/plan/PlanController.kt",
                "class PlanController { fun two() {} }\n",
            )
        });
        assert_eq!(got, ["tests/plan.spec.ts:2", "tests/shell.spec.ts:3"]);
        // A helper every test runs (plumbing): every test importing it.
        let got = stale_tests_after(&f, |f| {
            f.write(
                "pw/fixtures.ts",
                "export async function signIn(p) { await p.post('/api/auth/login', 1); }\nexport async function openPlan(p) { await p.goto('/api/plans/{id}'); }\n",
            )
        });
        assert_eq!(
            got,
            [
                "tests/body.spec.ts:2",
                "tests/plan.spec.ts:2",
                "tests/shell.spec.ts:3",
                "tests/shell.spec.ts:6"
            ]
        );
    }

    #[test]
    fn a_suite_keeps_the_units_of_its_specs_with_the_same_keys() {
        let f = Fixture::new();
        let all = f.test_model();
        let suite = BTreeSet::from([PLAN.to_string()]);
        let some = f.test_model().only(&suite);
        assert_eq!(some.units(), ["tests/plan.spec.ts:2"]);
        assert_eq!(
            some.parts["tests/plan.spec.ts:2"],
            all.parts["tests/plan.spec.ts:2"]
        );
    }

    #[test]
    fn paths_join_like_imports() {
        assert_eq!(join("tests", "../fixtures"), "fixtures");
        assert_eq!(join("", "./env"), "env");
        assert_eq!(join("fidelity", "./a/b"), "fidelity/a/b");
    }
}
