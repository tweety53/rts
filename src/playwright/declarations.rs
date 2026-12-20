//! Which Kotlin file a function belongs to by its name alone, for the functions the compiler
//! generates and the source map does not place: members of data classes, serializers, the
//! constructors of classes and companions, property initialisers.
//!
//! Kotlin/Wasm names a function `<package>.<Class>.<member>` (nested classes and lambdas add
//! more), a top-level function's lambdas `<package>.<function>$lambda…` (`$slambda…`), and a file's property
//! initialiser `<package>.<init properties File.kt>`. The class or function is found among the
//! top-level declarations of the project's files. A source map can leave a lambda unplaced in one
//! build and place it in the next (an incremental build), so the name places it in both. A name that says nothing more
//! than its package (a companion's `<package>.Companion.serializer`) places nothing: standing
//! for the whole package would make every test depend on most of the app.

use std::collections::HashMap;
use std::sync::LazyLock;

use regex::Regex;

/// The project's top-level classes, objects and interfaces, and its files, by package.
#[derive(Default)]
pub struct Declarations {
    /// `package.Name` to the files declaring it (a private class can be declared in two).
    classes: HashMap<String, Vec<String>>,
    /// `package.name` of a top-level function to the files declaring one of that name.
    functions: HashMap<String, Vec<String>>,
    /// Package to its files.
    files: HashMap<String, Vec<String>>,
}

impl Declarations {
    /// Adds a Kotlin file, given by its path and text.
    pub fn add(&mut self, path: &str, text: &str) {
        let package = package(text);
        for name in top_level(text) {
            self.classes
                .entry(format!("{package}.{name}"))
                .or_default()
                .push(path.to_string());
        }
        for name in top_level_functions(text) {
            let files = self
                .functions
                .entry(format!("{package}.{name}"))
                .or_default();
            if !files.iter().any(|f| f == path) {
                files.push(path.to_string());
            }
        }
        self.files
            .entry(package)
            .or_default()
            .push(path.to_string());
    }

    /// Whether a function of this name is in a package of the project.
    pub fn in_project(&self, function: &str) -> bool {
        let plain = &function[..function.find(['<', '$']).unwrap_or(function.len())];
        let segments: Vec<&str> = plain.trim_end_matches('.').split('.').collect();
        (1..=segments.len()).any(|end| self.files.contains_key(&segments[..end].join(".")))
    }

    /// The files a function of this name belongs to; empty when the name does not say.
    pub fn files_of(&self, function: &str) -> Vec<String> {
        let plain = &function[..function.find(['<', '$']).unwrap_or(function.len())];
        let segments: Vec<&str> = plain.trim_end_matches('.').split('.').collect();
        for end in (1..=segments.len()).rev() {
            let package = segments[..end].join(".");
            let Some(files) = self.files.get(&package) else {
                continue;
            };
            if let Some(file) = function
                .split_once("<init properties ")
                .and_then(|(_, rest)| rest.strip_suffix('>'))
            {
                return files
                    .iter()
                    .filter(|f| f.rsplit('/').next() == Some(file))
                    .cloned()
                    .collect();
            }
            let Some(name) = segments.get(end) else {
                return Vec::new();
            };
            let qualified = format!("{package}.{name}");
            if let Some(files) = self.classes.get(&qualified) {
                return files.clone();
            }
            // A top-level function's lambda: `<package>.<function>$lambda…` (`$slambda…` when it
            // suspends), also inside an object it makes (`<function>$o$…$slambda…`).
            let rest = &function[plain.len()..];
            let lambda = rest.starts_with('$')
                && (rest.contains("$lambda") || rest.contains("$slambda"))
                && end + 1 == segments.len();
            return lambda
                .then(|| self.functions.get(&qualified).cloned())
                .flatten()
                .unwrap_or_default();
        }
        Vec::new()
    }
}

/// The package a Kotlin file declares; empty for the default package.
fn package(text: &str) -> String {
    text.lines()
        .map(str::trim)
        .find_map(|line| line.strip_prefix("package "))
        .map(|p| p.trim().trim_end_matches(';').to_string())
        .unwrap_or_default()
}

/// The names of the functions declared at the top level of a Kotlin file: a `fun` at the start
/// of a line, after its annotations and modifiers, with an extension's receiver skipped.
fn top_level_functions(text: &str) -> Vec<String> {
    static FUN: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"(?m)^(?:@\w+(?:\([^)\n]*\))?\s+)*(?:(?:private|internal|public|inline|suspend|actual|expect|tailrec|operator|infix)\s+)*fun\s+(?:<[^>\n]*>\s*)?(?:[\w.<>?, *]+\.)?(\w+)\s*\(",
        )
        .expect("valid regex")
    });
    FUN.captures_iter(text).map(|c| c[1].to_string()).collect()
}

/// The names of the classes, objects and interfaces declared at the top level of a Kotlin
/// file: at brace depth 0, after `class`, `object` or `interface`. Comments and strings are
/// skipped well enough for braces in them not to count.
fn top_level(text: &str) -> Vec<String> {
    let mut names = Vec::new();
    let mut depth = 0usize;
    let mut want_name = false;
    let mut chars = text.chars().peekable();
    let mut word = String::new();
    let end_word =
        |word: &mut String, depth: usize, want_name: &mut bool, names: &mut Vec<String>| {
            if word.is_empty() {
                return;
            }
            if *want_name {
                names.push(std::mem::take(word));
                *want_name = false;
            } else {
                *want_name =
                    depth == 0 && matches!(word.as_str(), "class" | "object" | "interface");
            }
            word.clear();
        };
    while let Some(c) = chars.next() {
        if c.is_alphanumeric() || c == '_' {
            word.push(c);
            continue;
        }
        end_word(&mut word, depth, &mut want_name, &mut names);
        match c {
            '{' => depth += 1,
            '}' => depth = depth.saturating_sub(1),
            '/' if chars.peek() == Some(&'/') => {
                for c in chars.by_ref() {
                    if c == '\n' {
                        break;
                    }
                }
            }
            '/' if chars.peek() == Some(&'*') => {
                let mut last = ' ';
                for c in chars.by_ref() {
                    if last == '*' && c == '/' {
                        break;
                    }
                    last = c;
                }
            }
            '"' | '\'' => {
                let mut escaped = false;
                for d in chars.by_ref() {
                    if !escaped && d == c {
                        break;
                    }
                    escaped = !escaped && d == '\\';
                }
            }
            // `class Foo<T>(…)`, `object : Bar` and `class` after `::` name nothing new.
            ':' | '(' | '<' | '=' | '.' => want_name = false,
            _ => {}
        }
    }
    end_word(&mut word, depth, &mut want_name, &mut names);
    names
}

#[cfg(test)]
mod tests {
    use super::*;

    const MODELS: &str = r#"package com.acme.domain

import kotlinx.serialization.Serializable

/* class NotThis { */
@Serializable
data class Profile(val name: String = "{") {
    companion object { fun empty() = Profile("") }
    class Nested
}

enum class Kind { A, B }

sealed interface Event
private object Cache : Event
fun helper() = Profile::class
"#;

    #[test]
    fn finds_top_level_declarations_only() {
        assert_eq!(top_level(MODELS), ["Profile", "Kind", "Event", "Cache"]);
        assert_eq!(package(MODELS), "com.acme.domain");
    }

    #[test]
    fn places_generated_functions_by_their_class_or_property_file() {
        let mut declarations = Declarations::default();
        let models = "shared/src/commonMain/kotlin/com/acme/domain/Models.kt";
        let back = "shared/src/commonMain/kotlin/com/acme/ui/Back.kt";
        declarations.add(models, MODELS);
        declarations.add(back, "package com.acme.ui\n\nval x = 1\nfun back() {}\n");
        let files = |name: &str| declarations.files_of(name);
        assert_eq!(files("com.acme.domain.Profile.component1"), [models]);
        assert_eq!(files("com.acme.domain.Profile.Nested.<init>"), [models]);
        assert_eq!(files("com.acme.domain.Kind.values"), [models]);
        assert_eq!(files("com.acme.ui.<init properties Back.kt>"), [back]);
        assert_eq!(
            files("com.acme.domain.$serializer.<init>"),
            Vec::<String>::new()
        );
        assert_eq!(
            files("com.acme.domain.Companion.serializer"),
            Vec::<String>::new()
        );
        assert_eq!(files("androidx.compose.Foo.bar"), Vec::<String>::new());
        assert_eq!(files("com.acme.ui.back$lambda.invoke"), [back]);
        assert_eq!(files("com.acme.ui.back$lambda$lambda.invoke"), [back]);
        assert_eq!(files("com.acme.ui.back$slambda.invoke"), [back]);
        assert_eq!(
            files("com.acme.ui.back$o$flow$o$collect$slambda.invoke"),
            [back]
        );
        assert_eq!(
            files("com.acme.ui.back$o$flow.collect"),
            Vec::<String>::new()
        );
        assert_eq!(files("com.acme.ui.back"), Vec::<String>::new());
        assert_eq!(
            files("com.acme.ui.missing$lambda.invoke"),
            Vec::<String>::new()
        );
        assert_eq!(
            top_level_functions(
                "@Composable\nprivate fun <T> List<T>.rows(x: Int) {}\n    fun nested() {}\n"
            ),
            ["rows"]
        );
        assert!(declarations.in_project("com.acme.domain.Companion.serializer"));
        assert!(!declarations.in_project("androidx.compose.Foo.bar"));
    }
}
