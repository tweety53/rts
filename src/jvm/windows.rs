//! Watching which of the application's methods each test class runs.
//!
//! A small Java agent (`watch/agent`) makes every method of the main classes report its entry,
//! and two test-framework listeners (`watch/hooks`) cut the life of each test JVM into
//! "windows": one for every top-level test class, and one for every start of a Spring
//! application context. The agent writes, per JVM, a file of lines:
//!
//! ```text
//! w class com.acme.FooTest        the window that just ended, then the methods entered in it
//! m com/acme/Foo#bar()V
//! r com/acme/Api#get(J)V          a framework had found this method for a request (see below)
//! t users                         SQL sent in the window named this, reading or adding rows
//! T workouts                      the same in SQL that can change or remove rows
//! t 'users                        the name stood inside quoted text
//! t ~users                        a library sent the SQL with no code of the project behind it
//! t public.users                  names a dot joins come as one
//! x migrated                      a migration tool ran in the window
//! j sql                           this JVM's database drivers report the SQL they are handed
//! j blind <class>                 and this is a way to a database that does not
//! w start 1a2b.1700000000000      the start of one application context
//! k 1a2b.1700000000000 3c9d    how that context is set up, as far as cheaply told (below)
//! p 1a2b.1700000000000 test    a profile that is on in it
//! u com.acme.FooTest 1a2b.1700000000000     the test class used that context
//! ! com/acme/Odd <problem>        the class could not be made to report
//! ! overlap com.acme.A com.acme.B two test classes ran at the same time
//! ! unwatched <library class>     that class could not be made to report: the JVM tells nothing
//! ```
//!
//! A framework can turn a call down before the method is entered: a request is refused by a
//! check, or does not fit what the method takes; a proxy answers from a cache. The test still
//! depends on the method. So two of Spring's own classes report as well: the one every proxied
//! call goes through (the method then counts as entered), and the one that holds the method a
//! web request was mapped to (an `r` line).
//!
//! Which database migrations can matter to a test is told from the names in the SQL it sends
//! (see `sql`). So every class SQL goes through on its way to a database reports the
//! statements it is handed. What a migration tool sends is left out: it is the migrations,
//! and whether they still apply shows wherever one test applies them. So every test class
//! that had the tool run, itself or in a start it used, shares one thing with the others
//! (`MIGRATED`). What a library asks about the database with no code of the project behind
//! it (an ORM comparing its classes with the tables when the application starts) is left to
//! that same check. A JVM in which no statement was seen, or one with a way to a database that
//! goes past those classes, tells nothing: every migration then counts for its test classes
//! (`t *`).
//!
//! A start is known by the methods it ran and by how its context is set up (its profiles, the
//! names of its property sources and the properties a test gave it inline): two contexts set
//! up differently can run the same methods to start, and one starting says nothing about the
//! other.
//!
//! The Java sources are compiled by the project's own Gradle build the first time they are
//! needed (see `gradle`), so nothing compiled is shipped and the agent matches the project's
//! Java version.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::Path;

use anyhow::{Context, Result};

use crate::hash::Digest;

/// The id of what all test classes share that had a migration tool apply the migrations, and
/// its one input.
pub const MIGRATED: &str = "migrated";
pub const MIGRATED_INPUT: &str = "x migrated";
/// How a start's inputs begin that name a profile that was on in it.
pub const PROFILE: &str = "p ";

/// The directory under a module's `build` that holds everything of the watching.
pub const HOME: &str = "rts-watch";

/// The Java sources, by their path under `HOME/src`.
const SOURCES: [(&str, &str); 7] = [
    (
        "agent/rtswatch/Agent.java",
        include_str!("watch/agent/rtswatch/Agent.java"),
    ),
    (
        "agent/rtswatch/Recorder.java",
        include_str!("watch/agent/rtswatch/Recorder.java"),
    ),
    (
        "agent/rtswatch/impl/Entries.java",
        include_str!("watch/agent/rtswatch/impl/Entries.java"),
    ),
    (
        "hooks/rtswatch/JUnitWindows.java",
        include_str!("watch/hooks/rtswatch/JUnitWindows.java"),
    ),
    (
        "hooks/rtswatch/SpringWindows.java",
        include_str!("watch/hooks/rtswatch/SpringWindows.java"),
    ),
    (
        "services/META-INF/services/org.junit.platform.launcher.TestExecutionListener",
        "rtswatch.JUnitWindows\n",
    ),
    (
        "services/META-INF/spring.factories",
        "org.springframework.test.context.TestExecutionListener=rtswatch.SpringWindows\n",
    ),
];

/// One thing a run saw a test class use, as written in a unit's inputs.
pub enum Used<'a> {
    /// `m com/acme/Foo#bar()V`: it entered the method.
    Method { class: &'a str, member: &'a str },
    /// `r com/acme/Foo#bar()V`: a framework had found the method for a request and was about
    /// to call it. Whether it got that far is not known.
    Handed { class: &'a str, member: &'a str },
    /// `c com/acme/Foo`: it used the class, and which of its methods is not known.
    Class(&'a str),
}

pub fn used(input: &str) -> Option<Used<'_>> {
    if let Some(method) = input.strip_prefix("m ") {
        let (class, member) = method.split_once('#')?;
        Some(Used::Method { class, member })
    } else if let Some(method) = input.strip_prefix("r ") {
        let (class, member) = method.split_once('#')?;
        Some(Used::Handed { class, member })
    } else {
        input.strip_prefix("c ").map(Used::Class)
    }
}

/// Lays out, under `home`, what the Gradle build and the agent read: the sources, where the
/// project and its watched classes are, and an empty directory for the windows.
pub fn prepare(home: &Path, root: &Path, class_dirs: &[&Path]) -> Result<()> {
    for (rel, content) in SOURCES {
        let path = home.join("src").join(rel);
        // Left alone when unchanged, so that Gradle sees nothing to compile again.
        if fs::read_to_string(&path).is_ok_and(|now| now == content) {
            continue;
        }
        write(&path, content)?;
    }
    let windows = home.join("windows");
    if windows.exists() {
        fs::remove_dir_all(&windows).with_context(|| format!("clearing {}", windows.display()))?;
    }
    fs::create_dir_all(&windows).with_context(|| format!("creating {}", windows.display()))?;
    let mut options = format!("out={}\nroot={}\n", windows.display(), root.display());
    for dir in class_dirs {
        options.push_str(&format!("dir={}\n", dir.display()));
    }
    write(&home.join("options.txt"), &options)
}

fn write(path: &Path, content: &str) -> Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    fs::write(path, content).with_context(|| format!("writing {}", path.display()))
}

/// What the test classes of a run were seen to use.
#[derive(Default)]
pub struct Seen {
    /// Test class (dotted name) -> the methods it ran itself, and the ids of the application
    /// starts it used.
    pub classes: HashMap<String, (Vec<String>, Vec<String>)>,
    /// Id of an application start -> the methods it ran.
    pub starts: HashMap<String, Vec<String>>,
}

/// Reads the windows every JVM of a run wrote into `dir`.
///
/// A test class is left out when what it used cannot be told for certain: it ran at the same
/// time as another, or it used an application whose start was not seen.
pub fn read(dir: &Path) -> Result<Seen> {
    let mut seen = Seen::default();
    let mut files: Vec<_> = fs::read_dir(dir)
        .with_context(|| format!("listing {}", dir.display()))?
        .collect::<std::io::Result<Vec<_>>>()?
        .into_iter()
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|e| e == "windows"))
        .collect();
    files.sort();
    for path in files {
        let text =
            fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
        one_jvm(&text, &mut seen);
    }
    Ok(seen)
}

/// Whether any code of the project was seen running for a test class, in its own window or in
/// a start it used. A test that starts an application runs some: where none shows, the
/// watching did not reach the project's classes, and what it tells is not to be relied on.
pub fn saw_code(
    inputs: &[String],
    shared: &[String],
    starts: &HashMap<String, Vec<String>>,
) -> bool {
    let behind = shared.iter().filter_map(|id| starts.get(id)).flatten();
    inputs
        .iter()
        .chain(behind)
        .any(|input| matches!(used(input), Some(Used::Method { .. })))
}

/// What is kept of a test class that is watched for its SQL alone: the names in its own SQL
/// and in that of the starts it used, and whether the migrations were applied for it.
pub fn sql_only(inputs: Vec<String>, shared: Vec<String>) -> (Vec<String>, Vec<String>) {
    let names = inputs
        .into_iter()
        .filter(|input| super::sql::about_sql(input))
        .collect();
    let applied = shared.into_iter().filter(|id| id == MIGRATED).collect();
    (names, applied)
}

fn one_jvm(text: &str, seen: &mut Seen) {
    let mut own: HashMap<&str, BTreeSet<&str>> = HashMap::new();
    let mut starts: HashMap<&str, BTreeSet<&str>> = HashMap::new();
    let mut uses: HashMap<&str, BTreeSet<&str>> = HashMap::new();
    let mut set_up: HashMap<&str, &str> = HashMap::new();
    let mut profiles: HashMap<&str, BTreeSet<&str>> = HashMap::new();
    let mut unsure: HashSet<&str> = HashSet::new();
    let mut whole: BTreeSet<&str> = BTreeSet::new();
    let (mut sql_seen, mut blind) = (false, false);
    // The window the following `m`, `r`, `t` and `T` lines belong to.
    let mut window: Option<&mut BTreeSet<&str>> = None;
    for line in text.lines() {
        // A framework's own class could not be made to report: what it turned down unseen
        // would be missed, so nothing this JVM says is enough.
        if line.starts_with("! unwatched ") {
            return;
        }
        if let Some(label) = line.strip_prefix("w ") {
            window = if let Some(class) = label.strip_prefix("class ") {
                Some(own.entry(class).or_default())
            } else {
                match label.strip_prefix("start ") {
                    // `start ?` is a start that failed.
                    Some(start) if start != "?" => Some(starts.entry(start).or_default()),
                    _ => None,
                }
            };
        } else if ["m ", "r ", "t ", "T ", "x "]
            .iter()
            .any(|kind| line.starts_with(kind))
        {
            if let Some(window) = window.as_mut() {
                // What a library asks about the database by itself shows whether it can work
                // with it: that is checked as a whole, like the migrations applying.
                window.insert(if super::sql::a_librarys_own_check(line) {
                    MIGRATED_INPUT
                } else {
                    line
                });
            }
        } else if let Some(note) = line.strip_prefix("j ") {
            sql_seen |= note == "sql";
            blind |= note.starts_with("blind ");
        } else if let Some(known) = line.strip_prefix("k ") {
            if let Some((start, how)) = known.split_once(' ') {
                set_up.insert(start, how);
            }
        } else if let Some(on) = line.strip_prefix("p ") {
            if let Some((start, profile)) = on.split_once(' ') {
                profiles.entry(start).or_default().insert(profile);
            }
        } else if let Some(used) = line.strip_prefix("u ") {
            if let Some((class, start)) = used.split_once(' ') {
                uses.entry(class).or_default().insert(start);
            }
        } else if let Some(problem) = line.strip_prefix("! ") {
            match problem.strip_prefix("overlap ") {
                Some(classes) => unsure.extend(classes.split(' ')),
                None => {
                    whole.insert(problem.split(' ').next().unwrap_or(problem));
                }
            }
        }
    }

    let mut ids: HashMap<&str, String> = HashMap::new();
    let mut migrated: HashSet<&str> = HashSet::new();
    let mut sent: HashMap<&str, Vec<&str>> = HashMap::new();
    for (start, lines) in &mut starts {
        if lines.remove(MIGRATED_INPUT) {
            migrated.insert(start);
        }
        // The names in what a start sent go to the test classes that used it. They are no
        // part of what the start is: some are made up anew every time (a database for one
        // run), and would make another start of the same one.
        let (names, rest): (Vec<&str>, Vec<&str>) =
            lines.iter().partition(|line| super::sql::about_sql(line));
        sent.insert(start, names);
        let mut inputs: Vec<String> = rest.iter().map(|m| m.to_string()).collect();
        let on = profiles.get(start).into_iter().flatten();
        inputs.extend(on.map(|profile| format!("{PROFILE}{profile}")));
        let mut id = Digest::new();
        id.field(set_up.get(start).copied().unwrap_or_default());
        for input in &inputs {
            id.field(input);
        }
        let id = id.finish();
        seen.starts.insert(id.clone(), inputs);
        ids.insert(start, id);
    }
    for (class, mut lines) in own {
        let used: Vec<&str> = uses
            .get(class)
            .map(|starts| starts.iter().copied().collect())
            .unwrap_or_default();
        if unsure.contains(class) || used.iter().any(|start| !ids.contains_key(start)) {
            continue;
        }
        let applied =
            lines.remove(MIGRATED_INPUT) | used.iter().any(|start| migrated.contains(start));
        lines.extend(used.iter().flat_map(|start| sent[start].iter().copied()));
        let mut inputs: Vec<String> = whole.iter().map(|c| format!("c {c}")).collect();
        inputs.extend(lines.iter().map(|m| m.to_string()));
        if blind || !sql_seen {
            inputs.push(format!("t {}", super::sql::EVERYTHING));
        }
        let mut shared: Vec<String> = used.iter().map(|start| ids[start].clone()).collect();
        shared.sort();
        shared.dedup();
        if applied {
            shared.push(MIGRATED.to_string());
            seen.starts
                .insert(MIGRATED.to_string(), vec![MIGRATED_INPUT.to_string()]);
        }
        seen.classes.insert(class.to_string(), (inputs, shared));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What a JVM whose database drivers report tells in `text`.
    fn seen(text: &str) -> Seen {
        let mut seen = Seen::default();
        one_jvm(&format!("j sql\n{text}"), &mut seen);
        seen
    }

    const RUN: &str = "\
w gap
w class app.ATest
m app/A#run()V
w start 1f.1
m app/Config#bean()V
m app/A#<init>()V
u app.ATest 1f.1
w class app.ATest
m app/A#more()V
w gap
m app/Background#tick()V
w class app.BTest
u app.BTest 1f.1
w class app.BTest
m app/B#run()V
w gap
";

    #[test]
    fn a_test_class_gets_the_methods_of_its_own_windows_and_the_starts_it_used() {
        let seen = seen(RUN);

        let (a, a_starts) = &seen.classes["app.ATest"];
        let (b, b_starts) = &seen.classes["app.BTest"];
        assert_eq!(a, &["m app/A#more()V", "m app/A#run()V"]);
        assert_eq!(b, &["m app/B#run()V"]);
        assert_eq!(a_starts, b_starts);
        assert_eq!(
            seen.starts[&a_starts[0]],
            ["m app/A#<init>()V", "m app/Config#bean()V"]
        );
        assert_eq!(seen.starts.len(), 1);
    }

    #[test]
    fn the_same_start_seen_in_another_jvm_has_the_same_id() {
        let again = "w start 77.9\nm app/Config#bean()V\nm app/A#<init>()V\nu app.CTest 77.9\nw class app.CTest\nw gap\n";
        let mut both = seen(RUN);
        one_jvm(again, &mut both);

        assert_eq!(both.classes["app.CTest"].1, both.classes["app.ATest"].1);
        assert_eq!(both.starts.len(), 1);
    }

    /// Two contexts set up differently can start by running the same methods: one starting
    /// says nothing about the other.
    #[test]
    fn starts_that_are_set_up_differently_are_told_apart() {
        let two = "w start 1f.1\nm app/A#<init>()V\nk 1f.1 3c\nu app.ATest 1f.1\nw class app.ATest\n\
w start 2e.2\nm app/A#<init>()V\nk 2e.2 9d\nu app.BTest 2e.2\nw class app.BTest\nw gap\n";
        let again = "w start 77.9\nm app/A#<init>()V\nk 77.9 9d\nu app.CTest 77.9\nw class app.CTest\nw gap\n";
        let mut seen = seen(two);
        one_jvm(again, &mut seen);

        assert_ne!(seen.classes["app.ATest"].1, seen.classes["app.BTest"].1);
        assert_eq!(seen.classes["app.CTest"].1, seen.classes["app.BTest"].1);
        assert_eq!(seen.starts.len(), 2);
    }

    #[test]
    fn a_class_that_could_not_report_counts_as_a_whole_for_every_test_of_the_jvm() {
        let seen = seen(
            "! app/Odd java.lang.IllegalStateException: no\nw class app.ATest\nm app/A#run()V\nw gap\n",
        );

        assert_eq!(seen.classes["app.ATest"].0, ["c app/Odd", "m app/A#run()V"]);
    }

    #[test]
    fn a_method_a_framework_was_about_to_call_is_passed_on_as_such() {
        let seen =
            seen("w class app.ATest\nm app/A#run()V\nr app/Api#create(Lapp/Request;)V\nw gap\n");

        assert_eq!(
            seen.classes["app.ATest"].0,
            ["m app/A#run()V", "r app/Api#create(Lapp/Request;)V"]
        );
        assert!(matches!(
            used("r app/Api#create(Lapp/Request;)V"),
            Some(Used::Handed {
                class: "app/Api",
                member: "create(Lapp/Request;)V"
            })
        ));
    }

    #[test]
    fn the_names_in_the_sql_of_a_window_are_passed_on() {
        let seen = seen(
            "w class app.ATest\nm app/A#run()V\nt users\nT workouts\nw start 1f.1\nt settings\nu app.ATest 1f.1\nw class app.BTest\nw gap\nt jobs\n",
        );

        let (a, a_starts) = &seen.classes["app.ATest"];
        assert_eq!(
            a,
            &["T workouts", "m app/A#run()V", "t settings", "t users"]
        );
        assert!(seen.starts[&a_starts[0]].is_empty());
        assert!(seen.classes["app.BTest"].0.is_empty());
    }

    #[test]
    fn a_test_class_for_which_no_code_of_the_project_ran_was_not_watched() {
        let blind = seen(
            "w class app.ATest\nt users\nw start 1f.1\nt settings\nk 1f.1 77\nu app.ATest 1f.1\nw class app.ATest\nw gap\n",
        );
        let own = seen("w class app.ATest\nm app/A#run()V\nw gap\n");
        let started = seen(
            "w start 1f.1\nm app/A#<init>()V\nu app.ATest 1f.1\nw class app.ATest\nt users\nw gap\n",
        );
        let saw = |seen: &Seen| {
            let (inputs, shared) = &seen.classes["app.ATest"];
            saw_code(inputs, shared, &seen.starts)
        };

        assert!(!saw(&blind));
        assert!(saw(&own));
        assert!(saw(&started));
    }

    /// A name made up for one run is in what a start sent, and the start is still the same
    /// one the next time.
    #[test]
    fn what_a_start_sent_is_no_part_of_which_start_it_is() {
        let run = |name: &str| {
            seen(&format!(
                "w start 1f.1\nm app/A#<init>()V\nt create\nt database\nt {name}\nk 1f.1 77\nu app.ATest 1f.1\nw class app.ATest\nw gap\n"
            ))
        };
        let (first, second) = (run("fresh_1"), run("fresh_2"));

        let (names, starts) = &first.classes["app.ATest"];
        assert_eq!(names, &["t create", "t database", "t fresh_1"]);
        assert_eq!(starts, &second.classes["app.ATest"].1);
        assert_eq!(first.starts[&starts[0]], ["m app/A#<init>()V"]);
    }

    /// Whether the migrations still apply shows wherever one test has them applied: all that
    /// did share that, whether the tool ran in their own window or in a start they used.
    #[test]
    fn test_classes_that_had_the_migrations_applied_share_that() {
        let seen = seen(
            "w class app.ATest\nw start 1f.1\nx migrated\nm app/A#<init>()V\nu app.ATest 1f.1\nw class app.ATest\nw class app.BTest\nx migrated\nt users\nw class app.CTest\nw gap\n",
        );

        let (a, a_shared) = &seen.classes["app.ATest"];
        let (b, b_shared) = &seen.classes["app.BTest"];
        assert!(a.is_empty());
        assert_eq!(b, &["t users"]);
        assert_eq!(a_shared.len(), 2);
        assert_eq!(a_shared[1], MIGRATED);
        assert_eq!(seen.starts[&a_shared[0]], ["m app/A#<init>()V"]);
        assert_eq!(b_shared, &[MIGRATED]);
        assert_eq!(seen.starts[MIGRATED], [MIGRATED_INPUT]);
        assert!(seen.classes["app.CTest"].1.is_empty());
    }

    #[test]
    fn a_class_watched_for_its_sql_alone_keeps_the_names_and_whether_it_migrated() {
        let seen = seen(
            "w class app.DbTest\nm app/Repo#find()V\nT jobs\nw start 1f.1\nx migrated\nm app/A#<init>()V\nt 'users\nu app.DbTest 1f.1\nw class app.DbTest\nw gap\n",
        );
        let (inputs, shared) = seen.classes["app.DbTest"].clone();

        let (inputs, shared) = sql_only(inputs, shared);

        assert_eq!(inputs, ["T jobs", "t 'users"]);
        assert_eq!(shared, [MIGRATED]);
    }

    #[test]
    fn the_profiles_that_were_on_belong_to_a_start() {
        let seen = seen(
            "w start 1f.1\nm app/A#<init>()V\nw class app.ATest\nk 1f.1 77\np 1f.1 test\np 1f.1 ci\nu app.ATest 1f.1\nw gap\n",
        );

        let (_, shared) = &seen.classes["app.ATest"];

        assert_eq!(
            seen.starts[&shared[0]],
            ["m app/A#<init>()V", "p ci", "p test"]
        );
    }

    #[test]
    fn what_a_library_asks_about_the_database_by_itself_is_left_to_the_check() {
        let seen = seen(
            "w start 1f.1\nt ~*\nt ~information_schema.sequences\nt ~shedlock\nt information_schema.columns\nu app.ATest 1f.1\nw class app.ATest\nw gap\n",
        );

        let (names, shared) = &seen.classes["app.ATest"];

        assert!(shared.contains(&MIGRATED.to_string()));
        assert_eq!(names, &["t information_schema.columns", "t ~shedlock"]);
    }

    /// Where no statement was seen at all, the drivers may not be the kind that reports;
    /// where a way to a database is known to go past them, they are not enough.
    #[test]
    fn a_jvm_whose_sql_could_not_be_watched_names_everything() {
        let mut unseen = Seen::default();
        one_jvm("w class app.ATest\nm app/A#run()V\nw gap\n", &mut unseen);
        let blind = seen("j blind io/r2dbc/spi/Connection\nw class app.ATest\nt users\nw gap\n");

        assert_eq!(unseen.classes["app.ATest"].0, ["m app/A#run()V", "t *"]);
        assert_eq!(blind.classes["app.ATest"].0, ["t users", "t *"]);
    }

    #[test]
    fn a_jvm_whose_frameworks_could_not_be_watched_tells_nothing() {
        let seen = seen(
            "! unwatched org/springframework/web/method/HandlerMethod\nw class app.ATest\nm app/A#run()V\nw gap\n",
        );

        assert!(seen.classes.is_empty());
    }

    #[test]
    fn a_test_class_whose_use_cannot_be_told_is_left_out() {
        let overlapping = seen(
            "w class app.ATest\n! overlap app.ATest app.BTest\nw class app.BTest\nm app/A#run()V\nw gap\nw class app.CTest\nw gap\n",
        );
        let unseen_start = seen("u app.ATest 1f.1\nw class app.ATest\nw gap\n");
        let failed_start =
            seen("w class app.ATest\nw start ?\nm app/A#<init>()V\nw class app.ATest\nw gap\n");

        assert_eq!(
            overlapping.classes.keys().collect::<Vec<_>>(),
            ["app.CTest"]
        );
        assert!(unseen_start.classes.is_empty());
        assert!(failed_start.starts.is_empty());
        assert!(failed_start.classes["app.ATest"].0.is_empty());
    }

    #[test]
    fn an_input_says_what_was_used() {
        assert!(matches!(
            used("m app/A#run(I)V"),
            Some(Used::Method {
                class: "app/A",
                member: "run(I)V"
            })
        ));
        assert!(matches!(used("c app/A"), Some(Used::Class("app/A"))));
        assert!(used("class app/A").is_none());
    }

    #[test]
    fn preparing_lays_out_sources_options_and_an_empty_windows_directory() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("build").join(HOME);
        fs::create_dir_all(home.join("windows")).unwrap();
        fs::write(home.join("windows/old.windows"), "w gap\n").unwrap();

        prepare(
            &home,
            Path::new("/p"),
            &[Path::new("/p/classes/kotlin/main")],
        )
        .unwrap();

        let agent = home.join("src/agent/rtswatch/Agent.java");
        assert!(fs::read_to_string(&agent).unwrap().contains("premain"));
        assert!(home.join("src/hooks/rtswatch/SpringWindows.java").is_file());
        assert!(
            home.join("src/services/META-INF/spring.factories")
                .is_file()
        );
        assert_eq!(fs::read_dir(home.join("windows")).unwrap().count(), 0);
        let options = fs::read_to_string(home.join("options.txt")).unwrap();
        assert!(options.contains("dir=/p/classes/kotlin/main\n"));
        assert!(options.starts_with(&format!("out={}", home.join("windows").display())));
        assert!(options.contains("\nroot=/p\n"));

        // Unchanged sources are not written again.
        let before = fs::metadata(&agent).unwrap().modified().unwrap();
        prepare(&home, Path::new("/p"), &[]).unwrap();
        assert_eq!(fs::metadata(&agent).unwrap().modified().unwrap(), before);
    }
}
