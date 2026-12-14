//! Which migration files can matter to a test, from the names its SQL uses.
//!
//! A migration changes some objects of the database: the tables it creates or alters, the rows
//! it writes. A test whose SQL names none of them is not touched by it, unless something it
//! does name hangs together with one:
//!
//! - a table needs the tables it refers to: a row of it cannot be added without a row there;
//! - a table is held by the tables that refer to it: a row of it cannot be changed or removed
//!   without them having a say. That only matters to SQL that changes or removes rows;
//! - a view, a function, a rule or a policy uses everything it names, and a table uses the
//!   function its trigger calls: whoever reaches the one has reached the other, to change it
//!   as much as to read it.
//!
//! So every file is read for the objects it changes, and every statement that defines
//! something for what it names.
//!
//! SQL that asks the database what it holds can be answered differently after any migration:
//! a name of the catalog counts for every file. One catalog only lists the tables, and counts
//! for the files that make, drop or rename one.
//!
//! Nothing here knows a dialect well. A statement that is not plainly one of the kinds below
//! makes its file count for every test. The catalogs known are PostgreSQL's, SQLite's and the
//! standard information schema.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use crate::hash::Digest;

/// The word a test's inputs carry in place of names when its SQL could not be followed: every
/// migration then counts.
pub const EVERYTHING: &str = "*";
/// Marks a name in SQL a library sent with no code of the project behind it.
const ALONE: char = '~';
/// The catalog the SQL standard gives every database.
const STANDARD_CATALOG: &str = "information_schema";

/// The catalog that says which tables there are, and nothing of how they are made.
const TABLE_LIST: &str = "pg_tables";

/// Names that start like PostgreSQL's catalog and say nothing of what a database holds: they
/// lock, wait, or tell of the server and its sessions.
const NOT_THE_CATALOG: [&str; 16] = [
    "pg_advisory_",
    "pg_try_advisory_",
    "pg_catalog",
    "pg_sleep",
    "pg_notify",
    "pg_backend_pid",
    "pg_blocking_pids",
    "pg_cancel_backend",
    "pg_terminate_backend",
    "pg_typeof",
    "pg_current_",
    "pg_trgm",
    "pg_database",
    "pg_locks",
    "pg_stat_",
    "pg_is_in_recovery",
];

/// Whether a name is one of a database's own tables about what it holds, or a migration
/// tool's about what it has applied.
fn of_the_catalog(word: &str) -> bool {
    [
        STANDARD_CATALOG,
        "flyway_schema_history",
        "databasechangelog",
    ]
    .contains(&word)
        || word.starts_with("sqlite_")
        || word.starts_with("pg_") && !NOT_THE_CATALOG.iter().any(|not| word.starts_with(not))
}

/// A name a test's SQL used.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Named<'a> {
    pub word: &'a str,
    /// The SQL it stood in can change or remove rows.
    pub changes: bool,
    /// It stood inside quoted text: a name as much as any other, but not something asked of.
    pub quoted: bool,
}

/// Whether a line of a unit's inputs is about the SQL it sent.
pub fn about_sql(input: &str) -> bool {
    input.starts_with("t ") || input.starts_with("T ")
}

/// The names in one line of a unit's inputs, if the line is about its SQL: `t users` where the
/// SQL reads or adds, `T users` where it can change or remove, `t 'users` where the name stood
/// inside quoted text, `t ~users` where a library sent it with no code of the project behind
/// it. Names a dot joins come as one (`t public.users`): each counts, and the catalog every
/// database has is told apart by what is asked of it.
pub fn named(input: &str) -> Vec<Named<'_>> {
    let (rest, changes) = match (input.strip_prefix("t "), input.strip_prefix("T ")) {
        (Some(rest), _) => (rest, false),
        (None, Some(rest)) => (rest, true),
        (None, None) => return Vec::new(),
    };
    let rest = rest.strip_prefix(ALONE).unwrap_or(rest);
    let bare = rest.strip_prefix('\'');
    let quoted = bare.is_some();
    let name = |word| Named {
        word,
        changes,
        quoted,
    };
    let joined: Vec<&str> = bare.unwrap_or(rest).split('.').collect();
    match joined.iter().position(|part| *part == STANDARD_CATALOG) {
        // Which tables there are is one question; anything else of it can be about anything.
        Some(at) if joined.get(at + 1) == Some(&"tables") => vec![name(TABLE_LIST)],
        Some(_) => vec![name(STANDARD_CATALOG)],
        None => joined.into_iter().map(name).collect(),
    }
}

/// Whether the line is a question about what the database holds that a library put with no
/// code of the project behind it: its own check that the database is one it can work with.
pub fn a_librarys_own_check(input: &str) -> bool {
    let alone = ["t ", "T "].iter().any(|kind| {
        input
            .strip_prefix(kind)
            .is_some_and(|rest| rest.starts_with(ALONE))
    });
    alone
        && named(input).iter().any(|name| {
            !name.quoted
                && (name.word == EVERYTHING || name.word == TABLE_LIST || of_the_catalog(name.word))
        })
}

/// What a statement can create that changes nothing a test could have named before.
const APART: [&str; 2] = ["extension", "schema"];

/// What a statement can create, alter or drop that has a name of its own in a schema.
const KINDS: [&str; 11] = [
    "table",
    "view",
    "index",
    "sequence",
    "function",
    "procedure",
    "trigger",
    "type",
    "domain",
    "rule",
    "policy",
];

/// Words between `create` and the kind.
const MODIFIERS: [&str; 12] = [
    "or",
    "replace",
    "temp",
    "temporary",
    "unlogged",
    "global",
    "local",
    "unique",
    "recursive",
    "materialized",
    "foreign",
    "constraint",
];

/// Kinds defined on a table, named after `on`.
const ON_A_TABLE: [&str; 4] = ["index", "trigger", "rule", "policy"];

/// Kinds whose definition is code or a query: whatever it names, it works with.
const WORKS_WITH: [&str; 6] = ["view", "function", "procedure", "trigger", "rule", "policy"];

/// Statements that change nothing by themselves: a transaction's bounds, a session's settings.
const HARMLESS: [&str; 8] = [
    "begin",
    "commit",
    "start",
    "end",
    "savepoint",
    "release",
    "set",
    "reset",
];

/// Words that keep a block of code from being followed: it runs SQL it puts together itself,
/// calls other code, or defines something.
const BEYOND_A_BLOCK: [&str; 9] = [
    "execute", "perform", "call", "create", "alter", "drop", "truncate", "grant", "revoke",
];

/// What a statement does to an object, as far as SQL that never names the object can tell.
type Does = u8;
/// Adds what nothing relied on: a column, an index, a comment, a right.
const ADDS: Does = 1;
/// Puts rows in.
const PUTS: Does = 2;
/// Changes or removes rows.
const CHANGES: Does = 4;
/// Anything else: makes, drops, renames or alters it, or defines something on it.
const SHAPES: Does = 8;

struct File {
    label: String,
    hash: String,
    /// The objects the file changes, and how.
    changes: BTreeMap<String, Does>,
    /// It makes, drops or renames a table.
    lists: bool,
    /// It holds something that could not be followed.
    for_all: bool,
}

#[derive(Default)]
pub struct Migrations {
    files: Vec<File>,
    /// Table -> the tables it refers to.
    needs: HashMap<String, BTreeSet<String>>,
    /// Table -> the tables that refer to it.
    held_by: HashMap<String, BTreeSet<String>>,
    /// Object -> the objects it uses: a view the tables it reads, a function the tables in its
    /// body, a table the function a trigger on it calls.
    uses: HashMap<String, BTreeSet<String>>,
    /// The tables that can hold rows once the migrations have run: those a migration puts rows
    /// into, and what such a table works with. `None` when a migration may put rows somewhere
    /// unseen.
    filled: Option<HashSet<String>>,
}

/// One statement, as far as it is understood.
struct Statement {
    /// The objects it changes, and how; none when it could not be followed.
    subjects: Vec<(String, Does)>,
    followed: bool,
    /// It could not be followed, and may put rows into tables it does not name.
    fills_unseen: bool,
    /// What it defines hangs together with what it names, and how.
    ties: Option<Tie>,
    /// Every name in it, the words inside quoted text included.
    names: Vec<String>,
    /// The name of what it defines on its subjects: an index, a trigger.
    defines: Option<String>,
    /// Such names it changes without saying whose they are, and how it changes them.
    refers: (Vec<String>, Does),
    /// It makes, drops or renames a table.
    lists: bool,
}

impl Migrations {
    /// Reads `(label, content hash, text)` of every migration file; the text is `None` for a
    /// file that is not SQL.
    pub fn read(files: impl IntoIterator<Item = (String, String, Option<String>)>) -> Migrations {
        let mut read = Vec::new();
        let mut statements: Vec<(usize, Statement)> = Vec::new();
        for (label, hash, text) in files {
            for words in text.as_deref().map(split).unwrap_or_default() {
                statements.push((read.len(), understand(&words)));
            }
            read.push(File {
                label,
                hash,
                changes: BTreeMap::new(),
                lists: false,
                for_all: text.is_none(),
            });
        }
        // An index is dropped or altered by its own name: it counts for the table it is on.
        let mut owners: HashMap<String, BTreeSet<String>> = HashMap::new();
        for (_, statement) in &statements {
            if let Some(name) = &statement.defines {
                owners
                    .entry(name.clone())
                    .or_default()
                    .extend(statement.subjects.iter().map(|(table, _)| table.clone()));
            }
        }
        for (file, statement) in &mut statements {
            let (refers, does) = std::mem::take(&mut statement.refers);
            for name in refers {
                match owners.get(&name) {
                    Some(tables) => statement
                        .subjects
                        .extend(tables.iter().map(|table| (table.clone(), does))),
                    None => statement.followed = false,
                }
            }
            let file = &mut read[*file];
            file.for_all |= !statement.followed;
            file.lists |= statement.lists;
            for (object, does) in &statement.subjects {
                *file.changes.entry(object.clone()).or_default() |= does;
            }
        }
        let statements: Vec<Statement> = statements.into_iter().map(|(_, s)| s).collect();
        let objects: HashSet<&str> = read
            .iter()
            .flat_map(|file| file.changes.keys().map(String::as_str))
            .collect();
        let mut migrations = Migrations::default();
        let tie = |map: &mut HashMap<String, BTreeSet<String>>, from: &str, to: &str| {
            map.entry(from.to_string())
                .or_default()
                .insert(to.to_string());
        };
        for statement in &statements {
            let Some(ties) = statement.ties else {
                continue;
            };
            let named: BTreeSet<&str> = statement
                .names
                .iter()
                .map(String::as_str)
                .filter(|name| objects.contains(name))
                .collect();
            for (subject, _) in &statement.subjects {
                for name in named.iter().filter(|name| *name != subject) {
                    match ties {
                        Tie::Refers => {
                            tie(&mut migrations.needs, subject, name);
                            tie(&mut migrations.held_by, name, subject);
                        }
                        Tie::Uses => tie(&mut migrations.uses, subject, name),
                        Tie::Shares => {
                            tie(&mut migrations.uses, subject, name);
                            tie(&mut migrations.uses, name, subject);
                        }
                    }
                }
            }
        }
        // Rows a migration puts into a table can make its triggers and rules put rows
        // elsewhere.
        if !statements.iter().any(|statement| statement.fills_unseen) {
            let mut filled: HashSet<String> = HashSet::new();
            let mut queue: Vec<&str> = read
                .iter()
                .flat_map(|file| &file.changes)
                .filter(|(_, does)| *does & PUTS != 0)
                .map(|(object, _)| object.as_str())
                .collect();
            while let Some(object) = queue.pop() {
                if filled.insert(object.to_string()) {
                    queue.extend(
                        migrations
                            .uses
                            .get(object)
                            .into_iter()
                            .flatten()
                            .map(String::as_str),
                    );
                }
            }
            migrations.filled = Some(filled);
        }
        migrations.files = read;
        migrations
    }

    /// A hash of every file.
    pub fn whole(&self) -> String {
        let mut digest = Digest::new();
        for file in &self.files {
            digest.field(&file.label).field(&file.hash);
        }
        digest.finish()
    }

    /// A hash of the files that can matter to SQL using these names: those that change an
    /// object named or one hanging together with it, and those that could not be followed.
    pub fn touching<'a>(&'a self, names: impl IntoIterator<Item = Named<'a>>) -> String {
        let mut digest = Digest::new();
        for file in self.reached(names) {
            digest.field(&file.label).field(&file.hash);
        }
        digest.finish()
    }

    fn reached<'a>(&'a self, names: impl IntoIterator<Item = Named<'a>>) -> Vec<&'a File> {
        let mut seen: HashSet<(&str, Way)> = HashSet::new();
        let mut lists = false;
        for name in names {
            if !name.quoted && name.word == TABLE_LIST {
                lists = true;
                continue;
            }
            if !name.quoted && (name.word == EVERYTHING || of_the_catalog(name.word)) {
                return self.files.iter().collect();
            }
            seen.insert((name.word, Way::Named));
            if name.changes {
                seen.insert((name.word, Way::Changed));
            }
        }
        // Rows hang together only where there are rows: a table no migration fills holds
        // those a test puts in, and the test names it then.
        let filled = |table: &str| self.filled.as_ref().is_none_or(|f| f.contains(table));
        let of = |ties: &'a HashMap<String, BTreeSet<String>>, object: &str| {
            ties.get(object).into_iter().flatten().map(String::as_str)
        };
        let mut queue: Vec<(&str, Way)> = seen.iter().copied().collect();
        while let Some((object, way)) = queue.pop() {
            let mut next: Vec<(&str, Way)> = of(&self.uses, object)
                .flat_map(|used| [(used, Way::Named), (used, Way::Changed)])
                .collect();
            // Rows refer to rows of the tables above; changing or removing rows reaches the
            // rows below that refer to them.
            if matches!(way, Way::Named) || way == Way::Above && filled(object) {
                next.extend(of(&self.needs, object).map(|above| (above, Way::Above)));
            }
            if matches!(way, Way::Changed | Way::Below) {
                let below = of(&self.held_by, object).filter(|below| filled(below));
                next.extend(below.map(|below| (below, Way::Below)));
            }
            for state in next {
                if seen.insert(state) {
                    queue.push(state);
                }
            }
        }
        let counts = |(object, does): (&String, &Does)| {
            let reached = |way| seen.contains(&(object.as_str(), way));
            reached(Way::Named)
                || reached(Way::Changed)
                || reached(Way::Below) && does & !ADDS != 0
                || reached(Way::Above)
                    && (does & (PUTS | SHAPES) != 0 || does & CHANGES != 0 && filled(object))
        };
        self.files
            .iter()
            .filter(|file| file.for_all || lists && file.lists || file.changes.iter().any(counts))
            .collect()
    }
}

/// How SQL comes to an object.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Way {
    /// It names the object.
    Named,
    /// It names it and can change or remove its rows.
    Changed,
    /// The object is referred to by one it came to: its rows are needed there.
    Above,
    /// The object refers to one whose rows it can change or remove.
    Below,
}

#[derive(Clone, Copy, PartialEq)]
enum Tie {
    /// A table and the tables it refers to.
    Refers,
    /// Code or a query and all it names; a table with something defined on it, and all that
    /// names.
    Uses,
    /// Tables that hold each other's rows.
    Shares,
}

/// A name or a keyword, lower case, with its qualifiers (`public.users`), and whether it stood
/// inside quoted text.
#[derive(Clone, Debug, PartialEq)]
struct Word {
    text: String,
    quoted: bool,
}

/// Cuts a script into statements at the semicolons outside quoted text, and each statement
/// into its words. Comments go; the words of string literals and dollar-quoted bodies stay,
/// marked: a function's body is text, and names the tables it works with.
fn split(text: &str) -> Vec<Vec<Word>> {
    let chars: Vec<char> = text.chars().collect();
    let mut statements = Vec::new();
    let mut words: Vec<Word> = Vec::new();
    let mut i = 0;
    // The end of the quoted text being read, if any: a quote character or a dollar tag.
    let mut closing: Option<Vec<char>> = None;
    let starts = |at: usize, with: &[char]| chars[at..].starts_with(with);
    while i < chars.len() {
        let c = chars[i];
        if let Some(end) = &closing {
            if starts(i, end) {
                // A doubled quote inside a literal is a quote, not its end.
                if end.len() == 1 && chars.get(i + 1) == Some(&end[0]) {
                    i += 2;
                    continue;
                }
                i += end.len();
                closing = None;
                continue;
            }
        } else if c == '-' && chars.get(i + 1) == Some(&'-') {
            while i < chars.len() && chars[i] != '\n' {
                i += 1;
            }
            continue;
        } else if c == '/' && chars.get(i + 1) == Some(&'*') {
            i += 2;
            while i < chars.len() && !starts(i, &['*', '/']) {
                i += 1;
            }
            i += 2;
            continue;
        } else if c == '\'' {
            closing = Some(vec!['\'']);
            i += 1;
            continue;
        } else if c == '$' {
            // `$$` or `$tag$` opens a body that ends with the same tag.
            let tag_end = chars[i + 1..]
                .iter()
                .position(|c| !(c.is_alphanumeric() || *c == '_'))
                .map(|n| i + 1 + n);
            if let Some(end) = tag_end
                && chars[end] == '$'
            {
                closing = Some(chars[i..=end].to_vec());
                i = end + 1;
                continue;
            }
        } else if c == ';' {
            statements.push(std::mem::take(&mut words));
            i += 1;
            continue;
        }
        if is_name(c) {
            let mut word = String::new();
            while i < chars.len() {
                let c = chars[i];
                // Quotes around a name, and the dot between its parts, belong to it.
                let joins = matches!(c, '.' | '"' | '`')
                    && !word.is_empty()
                    && chars
                        .get(i + 1)
                        .is_some_and(|n| is_name(*n) || matches!(n, '"' | '`' | '.'));
                if is_name(c) {
                    word.extend(c.to_lowercase());
                } else if c == '.' && joins {
                    word.push('.');
                } else if !joins {
                    break;
                }
                i += 1;
            }
            words.push(Word {
                text: word,
                quoted: closing.is_some(),
            });
            continue;
        }
        i += 1;
    }
    statements.push(words);
    statements.retain(|words| !words.is_empty());
    statements
}

fn is_name(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// The tables the statements in `words` write rows of, and whether they put rows in or change
/// rows there: what follows `insert into`, `update`, `delete from` and `merge into`, wherever
/// they stand, as in a statement that starts with `with`. A word taken for a table by mistake
/// only makes the file count for more tests.
fn written(words: &[&str]) -> Vec<(String, Does)> {
    let mut tables = Vec::new();
    for (at, word) in words.iter().enumerate() {
        let next = |n: usize| words.get(at + n).copied().unwrap_or_default();
        let (table, does) = match *word {
            "insert" | "merge" if next(1) == "into" => (next(2), PUTS | CHANGES),
            "delete" if next(1) == "from" => {
                let table = if next(2) == "only" { next(3) } else { next(2) };
                (table, CHANGES)
            }
            "update" if next(1) == "only" => (next(2), CHANGES),
            // `on conflict do update set`, `for update`.
            "update" if next(1) != "set" => (next(1), CHANGES),
            _ => continue,
        };
        if !table.is_empty() {
            tables.push((bare(table).to_string(), does));
        }
    }
    tables
}

/// The last part of a qualified name.
fn bare(name: &str) -> &str {
    name.rsplit('.').next().unwrap_or(name)
}

fn understand(words: &[Word]) -> Statement {
    let names: Vec<String> = words
        .iter()
        .flat_map(|word| word.text.split('.'))
        .filter(|part| !part.is_empty())
        .map(str::to_string)
        .collect();
    // The statement itself is the words outside quoted text.
    let plain: Vec<&str> = words
        .iter()
        .filter(|word| !word.quoted)
        .map(|word| word.text.as_str())
        .collect();
    let has = |word: &str| plain.contains(&word);
    let mut statement = Statement {
        subjects: Vec::new(),
        followed: true,
        fills_unseen: false,
        ties: None,
        names,
        defines: None,
        refers: (Vec::new(), SHAPES),
        lists: false,
    };
    // `if [not] exists`, `only` and `concurrently` stand between a kind and the name.
    let skipped = ["if", "not", "exists", "only", "concurrently"];
    let name_at = |at: usize| -> Option<String> {
        plain[at.min(plain.len())..]
            .iter()
            .find(|word| !skipped.contains(*word))
            .map(|name| bare(name).to_string())
    };
    let after_word = |word: &str| -> Option<String> {
        let at = plain.iter().position(|w| *w == word)?;
        name_at(at + 1)
    };
    let first = plain.first().copied().unwrap_or_default();
    match first {
        _ if HARMLESS.contains(&first) => return statement,
        "create" | "alter" | "drop" => {
            let at = 1 + plain[1..]
                .iter()
                .take_while(|word| MODIFIERS.contains(*word))
                .count();
            let Some(kind) = plain.get(at).copied().filter(|kind| KINDS.contains(kind)) else {
                statement.followed =
                    first == "create" && plain.get(at).is_some_and(|kind| APART.contains(kind));
                return statement;
            };
            let named = name_at(at + 1).filter(|name| name != "on");
            // `rename to` renames the table; `rename <column> to` one of its columns.
            let renames = plain.windows(2).any(|pair| pair == ["rename", "to"]);
            statement.lists = kind == "table" && (first != "alter" || renames);
            let does = match (first, kind) {
                (_, "index") => ADDS,
                // A table made from a query comes with rows.
                ("create", "table") if has("as") && (has("select") || has("values")) => {
                    SHAPES | PUTS
                }
                ("alter", "table") if only_adds(&plain[at + 1..]) => ADDS,
                _ => SHAPES,
            };
            if !ON_A_TABLE.contains(&kind) {
                if first == "drop" {
                    let ends = ["if", "exists", "cascade", "restrict"];
                    statement.subjects = plain[at + 1..]
                        .iter()
                        .filter(|word| !ends.contains(*word))
                        .map(|name| (bare(name).to_string(), does))
                        .collect();
                } else {
                    statement.subjects.extend(named.map(|name| (name, does)));
                }
            } else if first == "create" {
                // A rule is written `on <event> to <table>`.
                let table = if kind == "rule" {
                    after_word("to")
                } else {
                    after_word("on")
                };
                statement.subjects.extend(table.map(|table| (table, does)));
                statement.defines = named;
            } else if let Some(table) = after_word("on").filter(|_| kind != "index") {
                statement.subjects.push((table, does));
            } else {
                let names = plain[at + 1..]
                    .iter()
                    .filter(|word| !skipped.contains(*word))
                    .take(if first == "drop" { usize::MAX } else { 1 })
                    .take_while(|word| !["cascade", "restrict"].contains(*word))
                    .map(|name| bare(name).to_string())
                    .collect();
                statement.refers = (names, does);
                return statement;
            }
            if first != "drop" {
                statement.ties = if WORKS_WITH.contains(&kind) {
                    Some(Tie::Uses)
                } else if kind != "table" {
                    None
                } else if has("inherits") || has("partition") {
                    Some(Tie::Shares)
                } else {
                    Some(Tie::Refers)
                };
            }
        }
        "insert" | "update" | "delete" | "merge" | "with" => {
            statement.subjects = written(&plain);
        }
        // A block of code: the tables its own statements write, if it does nothing else. One
        // that only looks and complains changes nothing.
        "do" => {
            let all: Vec<&str> = words.iter().map(|word| word.text.as_str()).collect();
            let any = |of: &[&str]| all.iter().any(|word| of.contains(word));
            statement.followed = !any(&BEYOND_A_BLOCK);
            // Code it calls, or SQL it puts together, can put rows anywhere.
            statement.fills_unseen =
                any(&["perform", "call"]) || any(&["execute"]) && any(&["insert", "copy", "merge"]);
            statement.subjects = written(&all);
            return statement;
        }
        "copy" => statement
            .subjects
            .extend(name_at(1).map(|table| (table, PUTS))),
        "truncate" | "lock" => {
            let at = if plain.get(1) == Some(&"table") { 2 } else { 1 };
            let ends = ["restart", "continue", "cascade", "restrict", "in"];
            // Locking a table changes nothing of it.
            let does = if first == "lock" { ADDS } else { CHANGES };
            statement.subjects = plain[at.min(plain.len())..]
                .iter()
                .take_while(|word| !ends.contains(*word))
                .filter(|word| **word != "only")
                .map(|name| (bare(name).to_string(), does))
                .collect();
        }
        "comment" | "grant" | "revoke" => {
            // `comment on column users.name`: the table is the part before the column's name.
            let subject = match plain.iter().position(|word| *word == "column") {
                Some(at) => plain
                    .get(at + 1)
                    .and_then(|name| name.rsplit('.').nth(1))
                    .map(str::to_string),
                None => {
                    let at = plain.iter().position(|word| *word == "on").map(|at| at + 1);
                    let at = at.map(|at| {
                        at + usize::from(plain.get(at).is_some_and(|kind| KINDS.contains(kind)))
                    });
                    at.and_then(name_at)
                }
            };
            statement
                .subjects
                .extend(subject.map(|subject| (subject, ADDS)));
        }
        "refresh" => statement
            .subjects
            .extend(name_at(3).map(|view| (view, CHANGES))),
        // A query at the top of a script is there for what it calls.
        "select" | "call" | "perform" | "execute" | "explain" => statement.fills_unseen = true,
        _ => {}
    }
    statement.followed = !statement.subjects.is_empty();
    statement
}

/// Whether what follows `alter table` only adds columns that nothing can have relied on: no
/// column is dropped or changed, and nothing new binds the rows there are or ties the table to
/// another.
fn only_adds(words: &[&str]) -> bool {
    const MORE: [&str; 22] = [
        "drop",
        "alter",
        "rename",
        "references",
        "foreign",
        "constraint",
        "primary",
        "unique",
        "check",
        "exclude",
        "validate",
        "attach",
        "detach",
        "inherit",
        "owner",
        "set",
        "reset",
        "enable",
        "disable",
        "force",
        "type",
        "trigger",
    ];
    words.contains(&"add") && !words.iter().any(|word| MORE.contains(word))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn migrations(files: &[(&str, &str)]) -> Migrations {
        Migrations::read(files.iter().map(|(label, text)| {
            (
                label.to_string(),
                crate::hash::of_bytes(text.as_bytes()),
                Some(text.to_string()),
            )
        }))
    }

    /// The labels of the files that count for SQL that reads or adds using `words`.
    fn touching(files: &[(&str, &str)], words: &[&str]) -> Vec<String> {
        labels(files, words, false)
    }

    /// The same for SQL that can change or remove rows.
    fn touching_changed(files: &[(&str, &str)], words: &[&str]) -> Vec<String> {
        labels(files, words, true)
    }

    fn labels(files: &[(&str, &str)], words: &[&str], changes: bool) -> Vec<String> {
        migrations(files)
            .reached(words.iter().map(|word| Named {
                word,
                changes,
                quoted: false,
            }))
            .iter()
            .map(|file| file.label.clone())
            .collect()
    }

    const USERS: (&str, &str) = (
        "V1",
        "CREATE TABLE users (id BIGINT PRIMARY KEY, name TEXT);",
    );
    const WORKOUTS: (&str, &str) = (
        "V2",
        "create table if not exists public.workouts (id bigint, user_id bigint references users(id));",
    );
    const NOTES: (&str, &str) = (
        "V3",
        "CREATE TABLE notes (id BIGINT);\nCREATE INDEX notes_i ON notes (id);",
    );

    #[test]
    fn a_file_counts_for_the_tests_whose_sql_names_what_it_changes() {
        let files = [
            USERS,
            WORKOUTS,
            NOTES,
            ("V4", "ALTER TABLE notes ADD COLUMN body TEXT;"),
        ];

        assert_eq!(
            touching(&files, &["select", "from", "notes", "n1_0", "id"]),
            ["V3", "V4"]
        );
        assert_eq!(touching(&files, &["users"]), ["V1"]);
        assert!(touching(&files, &["select", "now"]).is_empty());
    }

    /// A row cannot be added without the rows it refers to. A row cannot be changed or
    /// removed without the rows that refer to it having a say, and those that refer to them:
    /// where a migration puts such rows in. A table no migration fills holds the rows a test
    /// puts there, and that test names it.
    #[test]
    fn a_table_needs_what_it_refers_to_and_is_held_by_what_refers_to_it() {
        let sets = (
            "V4",
            "create table sets (id bigint, workout_id bigint);\nALTER TABLE sets ADD CONSTRAINT fk FOREIGN KEY (workout_id) REFERENCES workouts (id) ON DELETE CASCADE;",
        );
        let empty = [USERS, WORKOUTS, NOTES, sets];

        assert_eq!(touching(&empty, &["workouts"]), ["V1", "V2"]);
        assert_eq!(touching(&empty, &["users"]), ["V1"]);
        assert_eq!(touching_changed(&empty, &["users"]), ["V1"]);
        // Rows of `sets` need rows of `workouts`, which only the test can have put there.
        assert_eq!(touching_changed(&empty, &["sets"]), ["V2", "V4"]);

        let rows = (
            "V5",
            "insert into workouts values (1, 1); insert into sets values (1, 1);",
        );
        let filled = [USERS, WORKOUTS, NOTES, sets, rows];

        assert_eq!(touching(&filled, &["users"]), ["V1"]);
        assert_eq!(
            touching_changed(&filled, &["users"]),
            ["V1", "V2", "V4", "V5"]
        );
        assert_eq!(
            touching_changed(&filled, &["workouts"]),
            ["V1", "V2", "V4", "V5"]
        );
        assert_eq!(touching(&filled, &["sets"]), ["V1", "V2", "V4", "V5"]);
        assert_eq!(touching_changed(&filled, &["notes"]), ["V3"]);
    }

    /// What only adds to a table counts for the SQL that names the table: nothing that was
    /// there relied on it.
    #[test]
    fn what_only_adds_to_a_table_counts_for_the_sql_that_names_it() {
        let rows = (
            "V4",
            "insert into users values (1); insert into workouts values (1, 1);",
        );
        let with = |text: &'static str| [USERS, WORKOUTS, rows, ("V5", text)];
        let column = with("alter table workouts add column if not exists note text default 'x';");
        let index = with("create index workouts_user on workouts (user_id);");
        let fewer = with("alter table workouts drop column id;");
        let bound = with("alter table workouts add column plan_id bigint references plans (id);");
        let backfill = with("update workouts set id = id + 1;");
        let more = with("alter table users add column email text;");
        let lost = with("delete from users;");

        for adds in [&column, &index] {
            assert_eq!(touching(adds, &["workouts"]), ["V1", "V2", "V4", "V5"]);
            assert_eq!(touching_changed(adds, &["users"]), ["V1", "V2", "V4"]);
        }
        for other in [&fewer, &bound, &backfill] {
            assert_eq!(
                touching_changed(other, &["users"]),
                ["V1", "V2", "V4", "V5"]
            );
        }
        // Looking up, at the table rows refer to.
        assert_eq!(touching(&more, &["workouts"]), ["V1", "V2", "V4"]);
        assert_eq!(touching(&lost, &["workouts"]), ["V1", "V2", "V4", "V5"]);
    }

    /// Rows put in where the reader cannot see leave every table one that may hold rows.
    #[test]
    fn a_migration_that_may_fill_tables_unseen_leaves_all_of_them_filled() {
        let files = |text: &'static str| [USERS, WORKOUTS, ("V3", text)];

        for unseen in [
            "select seed_everything();",
            "do $$ begin perform seed(); end $$;",
            "do $$ begin execute 'insert into ' || 'workouts values (1, 1)'; end $$;",
        ] {
            assert_eq!(
                touching_changed(&files(unseen), &["users"]),
                ["V1", "V2", "V3"]
            );
        }
        // Dynamic SQL that puts no rows in is not followed, and fills nothing.
        let alters = files("do $$ begin execute 'alter table workouts add x int'; end $$;");
        assert_eq!(touching_changed(&alters, &["users"]), ["V1", "V3"]);
    }

    #[test]
    fn a_view_a_trigger_and_a_function_work_with_what_they_name() {
        let files = [
            USERS,
            NOTES,
            (
                "V4",
                "CREATE OR REPLACE VIEW active AS SELECT * FROM users u WHERE u.id > 0;",
            ),
            (
                "V5",
                "create function audit() returns trigger as $body$ begin insert into notes values (1); return new; end; $body$ language plpgsql;",
            ),
            (
                "V6",
                "CREATE TRIGGER users_audit AFTER UPDATE ON users FOR EACH ROW EXECUTE FUNCTION audit();",
            ),
        ];

        // The view reads users; a change to users, to the trigger on it, to the function the
        // trigger calls and to the table that function writes all reach its reader.
        assert_eq!(
            touching(&files, &["active"]),
            ["V1", "V3", "V4", "V5", "V6"]
        );
        // Who only works with the table the function writes has nothing to do with the tables
        // whose triggers call it.
        assert_eq!(touching_changed(&files, &["notes"]), ["V3"]);
    }

    /// Tables whose triggers call the same function have nothing else to do with each other.
    #[test]
    fn a_function_many_triggers_call_does_not_tie_their_tables_together() {
        let files = [
            USERS,
            NOTES,
            (
                "V4",
                "create function touch() returns trigger as $$ begin new.at = now(); return new; end $$ language plpgsql;",
            ),
            (
                "V5",
                "create trigger users_touch before update on users for each row execute function touch();",
            ),
            (
                "V6",
                "create trigger notes_touch before update on notes for each row execute function touch();",
            ),
        ];

        assert_eq!(touching_changed(&files, &["users"]), ["V1", "V4", "V5"]);
        assert_eq!(touching_changed(&files, &["notes"]), ["V3", "V4", "V6"]);
    }

    /// What a trigger writes into needs what it refers to, and is held by what refers to it,
    /// whichever way the trigger's own table was reached.
    #[test]
    fn what_a_trigger_works_with_is_followed_both_ways() {
        let files = [
            USERS,
            WORKOUTS,
            (
                "V3",
                "create table log (id bigint, kind_id bigint references kinds(id));",
            ),
            ("V4", "create table kinds (id bigint);"),
            (
                "V5",
                "create table log_notes (log_id bigint references log(id)); insert into log_notes values (1);",
            ),
            (
                "V6",
                "create function keep() returns trigger as $$ begin insert into log values (1); end $$ language plpgsql;",
            ),
            (
                "V7",
                "create trigger keep_users after delete on users for each row execute function keep();",
            ),
        ];

        assert_eq!(
            touching(&files, &["workouts"]),
            ["V1", "V2", "V3", "V4", "V5", "V6", "V7"]
        );
    }

    #[test]
    fn rows_written_by_a_migration_count_for_the_table_they_go_into() {
        let files = [
            USERS,
            NOTES,
            (
                "V4",
                "INSERT INTO notes (id) VALUES (1), (2);\nUPDATE users SET name = 'the notes owner';",
            ),
            (
                "V5",
                "DELETE FROM notes WHERE id = 2; TRUNCATE TABLE users;",
            ),
        ];

        assert_eq!(touching(&files, &["notes"]), ["V3", "V4", "V5"]);
        assert_eq!(touching(&files, &["users"]), ["V1", "V4", "V5"]);
    }

    #[test]
    fn a_statement_that_starts_with_a_query_counts_for_the_tables_it_writes() {
        let files = [
            USERS,
            NOTES,
            (
                "V4",
                "set local lock_timeout = '5s';\nwith old as (select id from users where id < 3) update notes n set id = 1 from old;",
            ),
            (
                "V5",
                "WITH gone AS (DELETE FROM ONLY notes RETURNING id) INSERT INTO users SELECT id FROM gone ON CONFLICT DO UPDATE SET name = 'x';",
            ),
        ];

        assert_eq!(touching(&files, &["notes"]), ["V3", "V4", "V5"]);
        assert_eq!(touching(&files, &["users"]), ["V1", "V5"]);
    }

    #[test]
    fn a_block_of_code_counts_for_the_tables_it_writes() {
        let files = [
            USERS,
            NOTES,
            (
                "V4",
                "DO $$ DECLARE n TEXT; BEGIN SELECT name INTO n FROM users; IF n IS NULL THEN RAISE EXCEPTION 'no'; END IF; END $$;",
            ),
            ("V5", "do $$ begin update notes set id = id + 1; end $$;"),
            (
                "V6",
                "do $$ begin execute format('alter table %I add x int', 'notes'); end $$;",
            ),
        ];

        assert_eq!(touching(&files, &["users"]), ["V1", "V6"]);
        assert_eq!(touching(&files, &["notes"]), ["V3", "V5", "V6"]);
    }

    #[test]
    fn what_cannot_be_followed_counts_for_every_test() {
        let files = [
            USERS,
            ("V2", "DO $$ BEGIN PERFORM 1; END $$;"),
            ("V3", "SELECT setval('users_id_seq', 100);"),
            ("V4", "ALTER EXTENSION pgcrypto UPDATE;"),
            ("V5", "ALTER INDEX users_pkey RENAME TO users_pk;"),
            (
                "V6",
                "BEGIN;\nCOMMIT;\nCREATE EXTENSION IF NOT EXISTS pgcrypto;\nCREATE SCHEMA more;",
            ),
        ];

        assert_eq!(touching(&files, &[]), ["V2", "V3", "V4", "V5"]);

        let not_sql = Migrations::read([("seed.csv".to_string(), "h1".to_string(), None)]);
        let other = Migrations::read([("seed.csv".to_string(), "h2".to_string(), None)]);
        assert_ne!(not_sql.touching([]), other.touching([]));
    }

    #[test]
    fn comments_and_quoted_text_are_not_statements() {
        let files = [
            USERS,
            NOTES,
            (
                "V4",
                "-- drop table users;\n/* alter table users add x int; */\nINSERT INTO notes VALUES ('it''s; done', \"a\");",
            ),
            (
                "V5",
                "COMMENT ON COLUMN users.name IS 'shown; in notes';\nALTER TABLE ONLY \"public\".\"notes\" ADD z INT;",
            ),
        ];

        assert_eq!(touching(&files, &["users"]), ["V1", "V5"]);
        assert_eq!(touching(&files, &["notes"]), ["V3", "V4", "V5"]);
    }

    #[test]
    fn dropping_and_indexing_count_for_the_table() {
        let files = [
            USERS,
            NOTES,
            ("V4", "DROP TABLE IF EXISTS notes, users CASCADE;"),
            (
                "V5",
                "CREATE UNIQUE INDEX CONCURRENTLY IF NOT EXISTS users_name ON users (name);",
            ),
            ("V6", "DROP INDEX IF EXISTS users_name;"),
            (
                "V7",
                "ALTER INDEX notes_i RENAME TO notes_id;\nDROP TRIGGER t ON notes;",
            ),
        ];

        assert_eq!(touching(&files, &["notes"]), ["V3", "V4", "V7"]);
        assert_eq!(touching(&files, &["users"]), ["V1", "V4", "V5", "V6"]);
    }

    #[test]
    fn a_rule_counts_for_the_table_it_is_on() {
        let files = [
            USERS,
            NOTES,
            (
                "V4",
                "CREATE RULE keep AS ON DELETE TO users DO INSTEAD NOTHING;",
            ),
        ];

        assert_eq!(touching(&files, &["users"]), ["V1", "V4"]);
        assert_eq!(touching(&files, &["notes"]), ["V3"]);
    }

    #[test]
    fn sql_that_could_not_be_followed_takes_every_file() {
        let all = migrations(&[USERS, NOTES]);

        let read = |word| Named {
            word,
            changes: false,
            quoted: false,
        };
        assert_eq!(all.touching([read("users"), read(EVERYTHING)]), all.whole());
        assert_ne!(all.touching([read("users")]), all.whole());
    }

    /// Asking the database what it holds depends on every migration; asking which tables
    /// there are, on those that make, drop or rename one.
    #[test]
    fn a_question_to_the_catalog_counts_for_what_can_change_its_answer() {
        let files = [
            USERS,
            NOTES,
            ("V4", "ALTER TABLE notes ADD COLUMN body TEXT;"),
            ("V5", "ALTER TABLE notes RENAME TO memos;"),
            ("V6", "ALTER TABLE memos RENAME COLUMN body TO text;"),
            ("V7", "DROP TABLE users;"),
        ];
        let everything = ["V1", "V3", "V4", "V5", "V6", "V7"];

        assert_eq!(
            touching(&files, &["pg_tables", "select"]),
            ["V1", "V3", "V5", "V7"]
        );
        assert_eq!(touching(&files, &["pg_constraint"]), everything);
        assert_eq!(touching(&files, &["information_schema"]), everything);
        assert_eq!(touching(&files, &["sqlite_master"]), everything);
        assert_eq!(touching(&files, &["flyway_schema_history"]), everything);
        assert!(touching(&files, &["pg_advisory_xact_lock", "pg_catalog"]).is_empty());
        assert!(touching(&files, &["pg_database", "pg_stat_activity", "pg_locks"]).is_empty());
        // A catalog's name inside quoted text is not a question to the catalog; a table's
        // name there still is the table.
        let all = migrations(&files);
        let quoted: Vec<&str> = all
            .reached(
                ["t 'flyway_schema_history", "t 'pg_class", "t 'notes"]
                    .iter()
                    .flat_map(|line| named(line)),
            )
            .iter()
            .map(|file| file.label.as_str())
            .collect();
        // The table, and the one it was renamed to.
        assert_eq!(quoted, ["V3", "V4", "V5", "V6"]);
    }

    #[test]
    fn a_line_of_inputs_says_how_a_name_was_used() {
        let name = |word, changes, quoted| Named {
            word,
            changes,
            quoted,
        };
        assert_eq!(named("t users"), [name("users", false, false)]);
        assert_eq!(named("T users"), [name("users", true, false)]);
        assert_eq!(named("T 'users"), [name("users", true, true)]);
        assert_eq!(named("t ~users"), [name("users", false, false)]);
        assert_eq!(
            named("t public.users"),
            [name("public", false, false), name("users", false, false)]
        );
        assert_eq!(
            named("t information_schema.tables"),
            [name(TABLE_LIST, false, false)]
        );
        assert_eq!(
            named("t information_schema.columns"),
            [name(STANDARD_CATALOG, false, false)]
        );
        assert!(named("m app/A#run()V").is_empty());
        assert!(about_sql("t users") && !about_sql("m app/A#run()V"));

        // A library's own question about what the database holds, and nothing else.
        assert!(a_librarys_own_check("t ~*"));
        assert!(a_librarys_own_check("t ~information_schema.sequences"));
        assert!(a_librarys_own_check("t ~pg_class"));
        assert!(!a_librarys_own_check("t ~users"));
        assert!(!a_librarys_own_check("t ~'pg_class"));
        assert!(!a_librarys_own_check("t pg_class"));
    }
}
