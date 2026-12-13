//! Sees which files under a directory were read, by any program, without tracing anything.
//!
//! The operating system keeps an access time on every file and directory, and moves it forward
//! on a read when it is older than the modification time. Setting it to a fixed old mark and
//! looking later for entries that no longer carry the mark therefore shows what was read in
//! between: a file's content (read or mapped, so running a program counts), or a directory's
//! entries. It shows this for every process, protected system tools included.
//!
//! It does not show a look at a path that reads nothing: asking whether it exists, or for its
//! size or times. It also counts reads by unrelated programs, which only makes a caller more
//! careful. A file system mounted without access times is detected by `works`.

use std::fs::{self, File, FileTimes, Metadata};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result};

/// The access time that means "not read since marked". It has to be older than any real
/// modification time, or a read would not move it.
fn mark() -> SystemTime {
    SystemTime::UNIX_EPOCH + Duration::from_secs(1)
}

/// The name a walk never looks behind: git's own bookkeeping is not the project's content.
const GIT_DIR: &str = ".git";

pub struct Watch {
    root: PathBuf,
    /// Files outside the walk to watch as well, by absolute path.
    extra: Vec<PathBuf>,
}

impl Watch {
    pub fn new(root: &Path, extra: Vec<PathBuf>) -> Watch {
        Watch {
            root: root.to_path_buf(),
            extra,
        }
    }

    /// Everything read since the last call, marked unread again: paths under the root relative
    /// to it (the root itself is `.`), the extra files as given. The first call returns
    /// whatever never carried the mark, which says nothing.
    pub fn take(&self) -> Result<Vec<PathBuf>> {
        let mut read = Vec::new();
        self.visit(&self.root, Path::new("."), &mut read)?;
        for path in &self.extra {
            if let Ok(found) = fs::symlink_metadata(path)
                && found.is_file()
                && touched(&found)
            {
                read.push(path.clone());
                unmark_read(path);
            }
        }
        Ok(read)
    }

    fn visit(&self, dir: &Path, shown: &Path, read: &mut Vec<PathBuf>) -> Result<()> {
        let found =
            fs::symlink_metadata(dir).with_context(|| format!("looking at {}", dir.display()))?;
        if touched(&found) {
            read.push(shown.to_path_buf());
        }
        let entries = fs::read_dir(dir).with_context(|| format!("listing {}", dir.display()))?;
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Ok(found) = entry.metadata() else {
                continue;
            };
            let path = entry.path();
            let shown = if shown == Path::new(".") {
                PathBuf::from(&name)
            } else {
                shown.join(&name)
            };
            if name == GIT_DIR {
                // A directory in the main checkout, a one-line file in a linked one.
                continue;
            }
            if found.is_dir() {
                self.visit(&path, &shown, read)?;
            } else if found.is_file() && touched(&found) {
                read.push(shown);
                unmark_read(&path);
            }
        }
        // Listing the directory just now was a read of it.
        unmark_read(dir);
        Ok(())
    }

    /// Whether a read leaves a trace here: false where access times are switched off.
    pub fn works(&self) -> Result<bool> {
        let Some(probe) = first_file(&self.root)? else {
            return Ok(false);
        };
        unmark_read(&probe);
        let mut byte = [0];
        let read = File::open(&probe).and_then(|mut f| f.read(&mut byte));
        let moved = fs::metadata(&probe).is_ok_and(|found| touched(&found));
        unmark_read(&probe);
        Ok(read.is_ok() && moved)
    }
}

/// Read since it was marked, or impossible to mark: a file as old as the mark never shows a
/// read, so it always counts as one.
fn touched(found: &Metadata) -> bool {
    let unmarked = found.accessed().map_or(true, |at| at != mark());
    let too_old = found.modified().is_ok_and(|at| at <= mark());
    unmarked || too_old
}

/// Puts the mark back. A path that cannot be marked keeps counting as read.
fn unmark_read(path: &Path) {
    if let Ok(file) = File::open(path) {
        let _ = file.set_times(FileTimes::new().set_accessed(mark()));
    }
}

/// Some non-empty regular file under `dir`, to try a read on. Listing directories to find it
/// leaves no trace.
fn first_file(dir: &Path) -> Result<Option<PathBuf>> {
    let entries: Vec<_> = fs::read_dir(dir)
        .with_context(|| format!("listing {}", dir.display()))?
        .flatten()
        .collect();
    unmark_read(dir);
    let mut dirs = Vec::new();
    for entry in entries {
        let Ok(found) = entry.metadata() else {
            continue;
        };
        if found.is_file() && found.len() > 0 {
            return Ok(Some(entry.path()));
        }
        if found.is_dir() && entry.file_name() != GIT_DIR {
            dirs.push(entry.path());
        }
    }
    for dir in dirs {
        if let Some(file) = first_file(&dir)? {
            return Ok(Some(file));
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use std::process::Command;

    use super::*;

    struct Tree(tempfile::TempDir);

    impl Tree {
        /// `a.txt`, `sub/b.txt`, `.git/config` and, outside the walk, `index`.
        fn new() -> (Tree, Watch) {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().join("root");
            for (path, content) in [
                ("root/a.txt", "a"),
                ("root/sub/b.txt", "b"),
                ("root/.git/config", "c"),
                ("index", "i"),
            ] {
                let path = dir.path().join(path);
                fs::create_dir_all(path.parent().unwrap()).unwrap();
                fs::write(path, content).unwrap();
            }
            let watch = Watch::new(&root, vec![dir.path().join("index")]);
            watch.take().unwrap();
            (Tree(dir), watch)
        }

        fn path(&self, rel: &str) -> PathBuf {
            self.0.path().join(rel)
        }
    }

    fn taken(watch: &Watch) -> Vec<String> {
        let mut read: Vec<String> = watch
            .take()
            .unwrap()
            .iter()
            .map(|p| {
                p.file_name()
                    .unwrap_or(p.as_os_str())
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        read.sort();
        read
    }

    /// Skips the assertions where the file system keeps no access times.
    macro_rules! needs_access_times {
        ($watch:expr) => {
            if !$watch.works().unwrap() {
                eprintln!("no access times here; nothing to check");
                return;
            }
        };
    }

    #[test]
    fn nothing_is_read_until_something_reads() {
        let (_tree, watch) = Tree::new();
        needs_access_times!(watch);

        assert!(taken(&watch).is_empty());
        assert!(taken(&watch).is_empty());
    }

    #[test]
    fn a_read_file_is_reported_once() {
        let (tree, watch) = Tree::new();
        needs_access_times!(watch);

        fs::read(tree.path("root/sub/b.txt")).unwrap();

        assert_eq!(taken(&watch), ["b.txt"]);
        assert!(taken(&watch).is_empty());
    }

    #[test]
    fn a_listed_directory_is_reported_and_its_files_are_not() {
        let (tree, watch) = Tree::new();
        needs_access_times!(watch);

        fs::read_dir(tree.path("root/sub")).unwrap().count();
        assert_eq!(taken(&watch), ["sub"]);

        fs::read_dir(tree.path("root")).unwrap().count();
        assert_eq!(taken(&watch), ["."]);
    }

    #[test]
    fn another_program_reading_is_seen_too() {
        let (tree, watch) = Tree::new();
        needs_access_times!(watch);

        let status = Command::new("sh")
            .args(["-c", "cat \"$0\" > /dev/null"])
            .arg(tree.path("root/a.txt"))
            .status()
            .unwrap();

        assert!(status.success());
        assert_eq!(taken(&watch), ["a.txt"]);
    }

    #[test]
    fn asking_about_a_file_without_reading_it_is_not_seen() {
        let (tree, watch) = Tree::new();
        needs_access_times!(watch);

        fs::metadata(tree.path("root/a.txt")).unwrap();
        assert!(fs::read(tree.path("root/missing.txt")).is_err());

        assert!(taken(&watch).is_empty());
    }

    #[test]
    fn gits_own_directory_is_not_walked_and_extra_files_are_watched() {
        let (tree, watch) = Tree::new();
        needs_access_times!(watch);

        fs::read(tree.path("root/.git/config")).unwrap();
        assert!(taken(&watch).is_empty());

        fs::read(tree.path("index")).unwrap();
        assert_eq!(taken(&watch), ["index"]);
    }

    #[test]
    fn a_file_too_old_to_mark_always_counts_as_read() {
        let (tree, watch) = Tree::new();
        needs_access_times!(watch);
        let old = File::open(tree.path("root/a.txt")).unwrap();
        old.set_times(FileTimes::new().set_modified(SystemTime::UNIX_EPOCH))
            .unwrap();

        assert_eq!(taken(&watch), ["a.txt"]);
        assert_eq!(taken(&watch), ["a.txt"]);
    }

    #[test]
    fn changing_a_file_does_not_count_as_reading_it() {
        let (tree, watch) = Tree::new();
        needs_access_times!(watch);

        fs::write(tree.path("root/a.txt"), "changed").unwrap();

        assert!(taken(&watch).is_empty());
    }
}
