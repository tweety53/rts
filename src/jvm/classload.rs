//! Reads the class-loading log a JVM writes with `-Xlog:class+load`: one line for every class
//! it loads, with where it found the class.
//!
//! Nothing a class file says can change a run unless the JVM loads the class, or something
//! reads the file as data. So the classes a JVM loaded are what its tests depended on, more
//! exactly than anything the bytecode shows in advance.

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

use anyhow::{Context, Result};

/// How a loaded class is written in a unit's inputs: `class com/acme/Foo`.
pub const CLASS: &str = "class";

/// Start of the name of every log file.
const PREFIX: &str = "load-";

/// The JVM option that writes one log per JVM into `dir`: `%p` is the JVM's process id. No
/// decorations, so a line is `com.acme.Foo source: file:/…`, and no rotation, so none is lost.
/// Needs Java 9 or newer.
pub fn jvm_arg(dir: &Path) -> String {
    format!(
        "-Xlog:class+load=info:file={}/{PREFIX}%p.log:none:filecount=0",
        dir.display()
    )
}

/// Internal names of the classes loaded from files under `root`, over every log in `dir`.
/// Classes of the JDK and of libraries are left out: the build files pin those.
pub fn project_classes(dir: &Path, root: &Path) -> Result<BTreeSet<String>> {
    let mut classes = BTreeSet::new();
    for entry in fs::read_dir(dir).with_context(|| format!("listing {}", dir.display()))? {
        let path = entry?.path();
        if !path
            .file_name()
            .is_some_and(|n| n.to_string_lossy().starts_with(PREFIX))
        {
            continue;
        }
        let log =
            fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
        classes.extend(
            log.lines()
                .filter_map(|line| loaded_from(line, root))
                .map(|name| name.replace('.', "/")),
        );
    }
    Ok(classes)
}

/// The class a log line names, if it was loaded from a directory or archive under `root`.
fn loaded_from<'a>(line: &'a str, root: &Path) -> Option<&'a str> {
    let (name, source) = line.split_once(" source: ")?;
    let source = source.strip_prefix("jar:").unwrap_or(source);
    let path = source.strip_prefix("file:")?;
    Path::new(path).starts_with(root).then_some(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_classes_loaded_from_files_under_the_root_count() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join("load-41.log"),
            "java.lang.Object source: shared objects file\n\
             org.lib.Thing source: file:/home/u/.gradle/caches/lib.jar\n\
             com.acme.Foo source: file:/repo/app/build/classes/kotlin/main/\n\
             com.acme.Foo$Bar source: jar:file:/repo/app/build/libs/app-plain.jar!/\n\
             com.acme.Foo$$Lambda/0x01 source: com.acme.Foo\n\
             com.other.Near source: file:/repository/build/classes/java/main/\n",
        )
        .unwrap();
        // A second JVM of the same run, and a file that is not a log.
        fs::write(
            dir.path().join("load-42.log"),
            "com.acme.FooTest source: file:/repo/app/build/classes/kotlin/test/\n",
        )
        .unwrap();
        fs::write(dir.path().join("include.txt"), "x source: file:/repo/x/\n").unwrap();

        let classes = project_classes(dir.path(), Path::new("/repo")).unwrap();

        assert_eq!(
            classes.into_iter().collect::<Vec<_>>(),
            ["com/acme/Foo", "com/acme/Foo$Bar", "com/acme/FooTest"]
        );
    }

    #[test]
    fn the_option_names_a_log_per_jvm_in_the_directory() {
        assert_eq!(
            jvm_arg(Path::new("/t/loaded")),
            "-Xlog:class+load=info:file=/t/loaded/load-%p.log:none:filecount=0"
        );
    }
}
