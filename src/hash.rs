//! Content hashing of strings, files and directory trees.

use std::cell::RefCell;
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

/// Directories that hold build output or tool state, never test inputs.
const SKIP_DIRS: [&str; 6] = [
    "build",
    ".gradle",
    ".git",
    ".kotlin",
    "node_modules",
    ".idea",
];

const HEX_LEN: usize = 32;

pub struct Digest(blake3::Hasher);

impl Digest {
    pub fn new() -> Self {
        Digest(blake3::Hasher::new())
    }

    /// Adds one length-prefixed field, so adjacent fields cannot run together.
    pub fn field(&mut self, s: &str) -> &mut Self {
        self.0.update(&(s.len() as u64).to_le_bytes());
        self.0.update(s.as_bytes());
        self
    }

    pub fn finish(&self) -> String {
        self.0.finalize().to_hex()[..HEX_LEN].to_string()
    }
}

pub fn of_bytes(bytes: &[u8]) -> String {
    blake3::hash(bytes).to_hex()[..HEX_LEN].to_string()
}

/// Files under `dir` as (path relative to `dir` with `/`, full path), in a stable order.
/// A missing directory has no files. Symlinks are listed, never followed.
pub fn walk(dir: &Path, skip_tool_dirs: bool) -> Result<Vec<(String, PathBuf)>> {
    let mut out = Vec::new();
    if dir.is_dir() {
        walk_into(dir, "", skip_tool_dirs, &mut out)?;
    }
    Ok(out)
}

fn walk_into(
    dir: &Path,
    prefix: &str,
    skip_tool_dirs: bool,
    out: &mut Vec<(String, PathBuf)>,
) -> Result<()> {
    let mut entries = fs::read_dir(dir)
        .and_then(|d| d.collect::<std::io::Result<Vec<_>>>())
        .with_context(|| format!("listing {}", dir.display()))?;
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let name = entry.file_name().to_string_lossy().into_owned();
        let rel = if prefix.is_empty() {
            name.clone()
        } else {
            format!("{prefix}/{name}")
        };
        if entry.file_type()?.is_dir() {
            if !(skip_tool_dirs && SKIP_DIRS.contains(&name.as_str())) {
                walk_into(&entry.path(), &rel, skip_tool_dirs, out)?;
            }
        } else {
            out.push((rel, entry.path()));
        }
    }
    Ok(())
}

/// Hashes files and trees once each.
#[derive(Default)]
pub struct Hashes {
    cache: RefCell<HashMap<PathBuf, String>>,
}

impl Hashes {
    pub fn file(&self, path: &Path) -> Result<String> {
        self.cached(path, || {
            let meta = fs::symlink_metadata(path)
                .with_context(|| format!("reading {}", path.display()))?;
            if meta.file_type().is_symlink() {
                let target = fs::read_link(path)?;
                Ok(Digest::new()
                    .field("link")
                    .field(&target.to_string_lossy())
                    .finish())
            } else {
                Ok(of_bytes(
                    &fs::read(path).with_context(|| format!("reading {}", path.display()))?,
                ))
            }
        })
    }

    /// A file's content hash, or a directory's hash over the names and contents below it.
    pub fn path(&self, path: &Path) -> Result<String> {
        if !path.is_dir() {
            return self.file(path);
        }
        self.cached(path, || {
            let mut digest = Digest::new();
            for (rel, file) in walk(path, true)? {
                digest.field(&rel).field(&self.file(&file)?);
            }
            Ok(digest.finish())
        })
    }

    fn cached(&self, path: &Path, compute: impl FnOnce() -> Result<String>) -> Result<String> {
        if let Some(hit) = self.cache.borrow().get(path) {
            return Ok(hit.clone());
        }
        let hash = compute()?;
        self.cache
            .borrow_mut()
            .insert(path.to_path_buf(), hash.clone());
        Ok(hash)
    }
}
