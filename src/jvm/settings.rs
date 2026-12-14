//! Application settings files taken apart by key.
//!
//! A settings file (`application.yml`, `application-test.properties`) is read by the framework
//! as a whole, but each value in it reaches the code through its key: a class asks for
//! `${app.mail.from}`, or binds everything under the prefix `app.storage`. So an edit to one
//! value concerns the classes that ask for that key, and the tests that run their code, where a
//! change to the file as a whole would concern every test that starts the application.
//!
//! This module only reads the files; who a key belongs to is the model's business.

use saphyr_parser::{Event, EventReceiver, Parser, ScalarStyle};

/// One value of a settings file.
#[derive(Debug, PartialEq)]
pub struct Entry {
    /// The document of the file it is in, counted from 0: a YAML file can hold several, each
    /// for other profiles.
    pub document: usize,
    /// Dotted, as the framework flattens it: `app.mail.hosts[0]`.
    pub key: String,
    pub value: String,
}

/// Whether a resource at the top of a resources directory is a settings file.
pub fn is_settings_file(name: &str) -> bool {
    let Some((stem, extension)) = name.rsplit_once('.') else {
        return false;
    };
    (stem == "application" || stem.starts_with("application-"))
        && matches!(extension, "yml" | "yaml" | "properties")
}

/// The profile a settings file is for (`application-local.yml`), if it is for one.
pub fn profile(name: &str) -> Option<&str> {
    let (stem, _) = name.rsplit_once('.')?;
    stem.strip_prefix("application-")
        .filter(|profile| !profile.is_empty())
}

/// The entries of a settings file, or `None` when it cannot be told apart key by key: it does
/// not parse, or it uses what makes one place of the file stand for another (anchors, aliases,
/// merge keys, tags).
pub fn entries(name: &str, text: &str) -> Option<Vec<Entry>> {
    if name.ends_with(".properties") {
        properties(text)
    } else {
        yaml(text)
    }
}

/// A key as written in different places compares equal: `mail.from-address`, `mail.fromAddress`
/// and `MAIL_FROM_ADDRESS`-style spellings of one segment are the same setting to the framework
/// when it binds a prefix.
pub fn normalized(key: &str) -> String {
    key.chars()
        .filter(|c| *c != '-' && *c != '_')
        .flat_map(char::to_lowercase)
        .collect()
}

/// The keys a text asks for as `${key}` or `${key:default}`.
pub fn placeholders(text: &str) -> Vec<&str> {
    let mut keys = Vec::new();
    let mut rest = text;
    while let Some(at) = rest.find("${") {
        rest = &rest[at + 2..];
        let end = rest.find([':', '}', '$']).unwrap_or(rest.len());
        let key = rest[..end].trim();
        if !key.is_empty() {
            keys.push(key);
        }
    }
    keys
}

fn yaml(text: &str) -> Option<Vec<Entry>> {
    let mut flat = Flattener {
        stack: Vec::new(),
        document: 0,
        entries: Vec::new(),
        plain: true,
    };
    Parser::new_from_str(text).load(&mut flat, true).ok()?;
    flat.plain.then_some(flat.entries)
}

/// A mapping or a sequence being read.
struct Frame {
    path: String,
    /// In a mapping: the key whose value comes next, once it is read.
    key: Option<String>,
    /// In a sequence: the index of the next item.
    next: Option<usize>,
    empty: bool,
}

struct Flattener {
    stack: Vec<Frame>,
    document: usize,
    entries: Vec<Entry>,
    /// Nothing so far makes one place of the file stand for another.
    plain: bool,
}

impl Flattener {
    /// Whether the node that comes next is a key of the mapping being read.
    fn at_key(&self) -> bool {
        self.stack
            .last()
            .is_some_and(|frame| frame.next.is_none() && frame.key.is_none())
    }

    /// The path of the value that comes next.
    fn place(&mut self) -> String {
        let Some(frame) = self.stack.last_mut() else {
            return String::new();
        };
        frame.empty = false;
        match (&mut frame.next, frame.key.take()) {
            (Some(next), _) => {
                *next += 1;
                format!("{}[{}]", frame.path, *next - 1)
            }
            (None, Some(key)) if frame.path.is_empty() => key,
            (None, Some(key)) => format!("{}.{key}", frame.path),
            (None, None) => frame.path.clone(),
        }
    }

    fn value(&mut self, value: String) {
        let key = self.place();
        self.entries.push(Entry {
            document: self.document,
            key,
            value,
        });
    }

    fn open(&mut self, sequence: bool) {
        // A mapping or a sequence as a key.
        self.plain &= !self.at_key();
        let path = self.place();
        self.stack.push(Frame {
            path,
            key: None,
            next: sequence.then_some(0),
            empty: true,
        });
    }

    fn close(&mut self, as_empty: &str) {
        if let Some(frame) = self.stack.pop()
            && frame.empty
        {
            self.entries.push(Entry {
                document: self.document,
                key: frame.path,
                value: as_empty.to_string(),
            });
        }
    }
}

impl<'input> EventReceiver<'input> for Flattener {
    fn on_event(&mut self, event: Event<'input>) {
        match event {
            Event::DocumentStart(_) => self.stack.clear(),
            Event::DocumentEnd => self.document += 1,
            Event::Scalar(text, style, anchor, tag) => {
                self.plain &= anchor == 0 && tag.is_none();
                if self.at_key() {
                    self.plain &= text != "<<";
                    if let Some(frame) = self.stack.last_mut() {
                        frame.key = Some(text.into_owned());
                    }
                } else {
                    // `1` and `"1"` are a number and a text to the framework.
                    let quoted = !matches!(style, ScalarStyle::Plain);
                    self.value(format!("{}{text}", if quoted { "\"" } else { "" }));
                }
            }
            Event::MappingStart(anchor, tag) => {
                self.plain &= anchor == 0 && tag.is_none();
                self.open(false);
            }
            Event::SequenceStart(anchor, tag) => {
                self.plain &= anchor == 0 && tag.is_none();
                self.open(true);
            }
            Event::MappingEnd => self.close("{}"),
            Event::SequenceEnd => self.close("[]"),
            Event::Alias(_) => {
                self.plain = false;
                self.place();
            }
            Event::Nothing | Event::StreamStart | Event::StreamEnd => {}
        }
    }
}

/// A `.properties` file: `key=value` or `key: value` a line, `#` and `!` for comments, a
/// backslash at the end of a line to go on in the next. A key with an escape in it is not
/// worth telling apart.
fn properties(text: &str) -> Option<Vec<Entry>> {
    let mut entries = Vec::new();
    let mut lines = text.lines();
    while let Some(line) = lines.next() {
        let mut logical = line.trim_start().to_string();
        if logical.is_empty() || logical.starts_with(['#', '!']) {
            continue;
        }
        while logical.chars().rev().take_while(|c| *c == '\\').count() % 2 == 1 {
            logical.pop();
            logical.push_str(lines.next().unwrap_or("").trim_start());
        }
        let end = logical
            .find(|c: char| c == '=' || c == ':' || c.is_whitespace())
            .unwrap_or(logical.len());
        let (key, rest) = logical.split_at(end);
        if key.contains('\\') {
            return None;
        }
        let rest = rest.trim_start();
        let value = rest.strip_prefix(['=', ':']).map_or(rest, str::trim_start);
        entries.push(Entry {
            document: 0,
            key: key.to_string(),
            value: value.to_string(),
        });
    }
    Some(entries)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn flat(entries: Option<Vec<Entry>>) -> Vec<(usize, String, String)> {
        entries
            .unwrap()
            .into_iter()
            .map(|e| (e.document, e.key, e.value))
            .collect()
    }

    fn row(document: usize, key: &str, value: &str) -> (usize, String, String) {
        (document, key.to_string(), value.to_string())
    }

    #[test]
    fn settings_files_are_told_by_their_name() {
        for name in [
            "application.yml",
            "application.yaml",
            "application.properties",
            "application-test.yml",
        ] {
            assert!(is_settings_file(name), "{name}");
        }
        for name in [
            "applications.yml",
            "application.xml",
            "logback.yml",
            "application",
        ] {
            assert!(!is_settings_file(name), "{name}");
        }
    }

    #[test]
    fn a_yaml_file_is_flattened_the_way_the_framework_names_its_keys() {
        let text = "\
app:
  mail:
    from: noreply@example.com   # a comment
    hosts: [a, b]
    retries: 3
    label: \"3\"
    banner: |
      two
      lines
  empty: {}
  none: []
  nothing:
logging.level:
  com.acme: DEBUG
";
        assert_eq!(
            flat(entries("application.yml", text)),
            [
                row(0, "app.mail.from", "noreply@example.com"),
                row(0, "app.mail.hosts[0]", "a"),
                row(0, "app.mail.hosts[1]", "b"),
                row(0, "app.mail.retries", "3"),
                row(0, "app.mail.label", "\"3"),
                row(0, "app.mail.banner", "\"two\nlines\n"),
                row(0, "app.empty", "{}"),
                row(0, "app.none", "[]"),
                row(0, "app.nothing", ""),
                row(0, "logging.level.com.acme", "DEBUG"),
            ]
        );
    }

    #[test]
    fn the_documents_of_a_yaml_file_are_kept_apart() {
        let text = "a: 1\n---\nspring.config.activate.on-profile: prod\na: 2\n";

        assert_eq!(
            flat(entries("application.yml", text)),
            [
                row(0, "a", "1"),
                row(1, "spring.config.activate.on-profile", "prod"),
                row(1, "a", "2"),
            ]
        );
    }

    #[test]
    fn a_sequence_of_mappings_is_indexed() {
        let text = "servers:\n  - host: a\n    port: 1\n  - host: b\n";

        assert_eq!(
            flat(entries("application.yaml", text)),
            [
                row(0, "servers[0].host", "a"),
                row(0, "servers[0].port", "1"),
                row(0, "servers[1].host", "b"),
            ]
        );
    }

    #[test]
    fn a_yaml_file_where_one_place_stands_for_another_is_not_taken_apart() {
        for text in [
            "base: &base\n  a: 1\nother: *base\n",
            "base: &base {a: 1}\nother:\n  <<: *base\n",
            "a: !!str 1\n",
            "? [a, b]\n: 1\n",
            "a: [1, 2\n",
        ] {
            assert!(entries("application.yml", text).is_none(), "{text}");
        }
    }

    #[test]
    fn a_properties_file_is_read_line_by_line() {
        let text = "\
# a comment
! another
app.mail.from=noreply@example.com
app.mail.retries = 3
app.mail.host: mail.example.com
app.mail.banner=two \\
    lines
app.flag
app.path=c:\\\\temp\\\\
";
        assert_eq!(
            flat(entries("application.properties", text)),
            [
                row(0, "app.mail.from", "noreply@example.com"),
                row(0, "app.mail.retries", "3"),
                row(0, "app.mail.host", "mail.example.com"),
                row(0, "app.mail.banner", "two lines"),
                row(0, "app.flag", ""),
                row(0, "app.path", "c:\\\\temp\\\\"),
            ]
        );
        assert!(entries("application.properties", "a\\ b=1\n").is_none());
    }

    #[test]
    fn keys_compare_whatever_way_their_words_are_joined() {
        assert_eq!(normalized("app.mail.from-address"), "app.mail.fromaddress");
        assert_eq!(normalized("app.mail.fromAddress"), "app.mail.fromaddress");
        assert_eq!(normalized("app.mail.from_address"), "app.mail.fromaddress");
        assert_ne!(normalized("app.mail.from"), normalized("app.mailfrom"));
    }

    #[test]
    fn placeholders_name_keys_with_and_without_defaults() {
        assert_eq!(placeholders("${app.url}"), ["app.url"]);
        assert_eq!(placeholders("${app.ttl:24}"), ["app.ttl"]);
        assert_eq!(
            placeholders("#{${app.a} + 1} and ${app.b:${app.c}}/x"),
            ["app.a", "app.b", "app.c"]
        );
        assert!(placeholders("no key here, nor in ${} or $x").is_empty());
    }
}
