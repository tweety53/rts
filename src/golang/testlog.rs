//! Reads the access log a Go test binary writes when started with `-test.testlogfile`: one line
//! for every environment variable it read and every path it looked at, opened or started.
//!
//! The Go command keeps the same log for its own test cache. It is read here instead because
//! that cache skips paths outside the module, compares files by modification time, and treats
//! a started program as an ordinary file.
//!
//! The log covers the test binary only. What the programs it starts read comes from `watch`.

use std::collections::BTreeSet;
use std::path::{Component, Path, PathBuf};

/// The kinds of input, as they start each entry: `env NAME`, `file PATH`, `stat PATH`,
/// `run PATH`. Paths inside the repository are relative to its root, so entries mean the same
/// in every checkout.
pub const ENV: &str = "env";
/// A file or directory that was opened.
pub const FILE: &str = "file";
/// A path that was asked about without being opened.
pub const STAT: &str = "stat";
/// An executable file that was opened: a program the tests started, as far as can be told.
pub const RUN: &str = "run";

/// Something read git's list of tracked files: it can depend on the state of every one of them
/// without reading any.
pub const INDEX: &str = "index";
/// The run could not be watched for what started programs read.
pub const UNWATCHED: &str = "unwatched";

/// How a test binary that starts itself again is written: its own path differs every build.
pub const ITSELF: &str = "<test binary>";

/// Variables that say where the tests run and where their scratch space is. Both differ between
/// checkouts and sessions, and neither location's content is an input by name.
const PLACES: [&str; 3] = ["PWD", "TMPDIR", "GOTMPDIR"];

/// Where the tests ran and which paths cannot matter.
pub struct Scene<'a> {
    pub root: &'a Path,
    /// The directory the test binary started in: the package's.
    pub dir: &'a Path,
    /// Temporary directories. Nothing in them outlives a run, so nothing in them is an input.
    pub scratch: &'a [PathBuf],
    /// Directories whose content the key already covers: the Go installation, the module
    /// cache. Reading there is not an input; starting a program from there is.
    pub pinned: &'a [PathBuf],
    /// The test binary, under every name it has.
    pub itself: &'a [PathBuf],
    pub is_program: &'a dyn Fn(&Path) -> bool,
}

/// The inputs a log names, sorted and without repeats.
pub fn inputs(log: &str, scene: &Scene) -> Vec<String> {
    let mut found = BTreeSet::new();
    let mut dir = scene.dir.to_path_buf();
    for line in log.lines() {
        let Some((action, name)) = line.split_once(' ') else {
            continue;
        };
        match action {
            "getenv" if !PLACES.contains(&name) => {
                found.insert(format!("{ENV} {name}"));
            }
            "chdir" => dir = clean(&dir.join(name)),
            "open" | "stat" => {
                let path = clean(&dir.join(name));
                let within = |dirs: &[PathBuf]| dirs.iter().any(|d| path.starts_with(d));
                let kind = match action {
                    "open" if scene.itself.contains(&path) => {
                        found.insert(format!("{RUN} {ITSELF}"));
                        continue;
                    }
                    _ if within(scene.scratch) => continue,
                    "open" if (scene.is_program)(&path) => RUN,
                    _ if within(scene.pinned) => continue,
                    "open" => FILE,
                    _ => STAT,
                };
                let shown = match path.strip_prefix(scene.root) {
                    Ok(inside) if inside.as_os_str().is_empty() => Path::new("."),
                    Ok(inside) => inside,
                    Err(_) => &path,
                };
                found.insert(format!("{kind} {}", shown.display()));
            }
            _ => {}
        }
    }
    found.into_iter().collect()
}

/// Resolves `.` and `..` by name alone, the way the tests wrote the path.
fn clean(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(log: &str) -> Vec<String> {
        inputs(
            log,
            &Scene {
                root: Path::new("/repo"),
                dir: Path::new("/repo/mod/pkg"),
                scratch: &[PathBuf::from("/tmp")],
                pinned: &[PathBuf::from("/go/root")],
                itself: &[PathBuf::from("/tmp/build/pkg.test")],
                is_program: &|path| path.ends_with("git") || path.ends_with("run.sh"),
            },
        )
    }

    #[test]
    fn paths_are_resolved_from_the_package_directory_and_shown_from_the_root() {
        let log = "# test log\nopen testdata/a.json\nstat ../../README.md\nopen /repo/skills\nopen /etc/hosts\nstat ../..\n";

        assert_eq!(
            read(log),
            [
                "file /etc/hosts",
                "file mod/pkg/testdata/a.json",
                "file skills",
                "stat .",
                "stat README.md"
            ]
        );
    }

    #[test]
    fn a_change_of_directory_moves_what_relative_paths_mean() {
        let log = "open a.txt\nchdir /repo/docs\nopen a.txt\nchdir sub\nstat ../b.txt\n";

        assert_eq!(
            read(log),
            ["file docs/a.txt", "file mod/pkg/a.txt", "stat docs/b.txt"]
        );
    }

    #[test]
    fn scratch_space_is_left_out_and_so_is_the_toolchain_unless_started() {
        let log = "open /tmp/x/fixture.txt\nopen /tmp/x/hooks/git\nstat /go/root/VERSION\nopen /go/root/bin/git\nstat /go/root/bin/git\n";

        assert_eq!(read(log), ["run /go/root/bin/git"]);
    }

    #[test]
    fn a_test_binary_that_starts_itself_is_seen_under_one_name() {
        let log = "stat /tmp/build/pkg.test\nopen /tmp/build/pkg.test\n";

        assert_eq!(read(log), ["run <test binary>"]);
    }

    #[test]
    fn an_opened_program_counts_as_started() {
        let log = "stat /usr/bin/git\nopen /usr/bin/git\nopen ../../tools/run.sh\n";

        assert_eq!(
            read(log),
            ["run /usr/bin/git", "run tools/run.sh", "stat /usr/bin/git"]
        );
    }

    #[test]
    fn environment_variables_are_named_once_and_those_that_only_name_a_place_are_left_out() {
        let log = "getenv HOME\ngetenv PWD\ngetenv HOME\ngetenv TMPDIR\ngetenv FLOW_STATS_DSN\n";

        assert_eq!(read(log), ["env FLOW_STATS_DSN", "env HOME"]);
    }
}
