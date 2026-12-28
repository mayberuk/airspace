#![deny(unsafe_code)]

mod identity;
mod machine_edit;
mod placeholders;
mod repo;
mod serial;
mod units;

use std::fmt;
use std::ops::Range;
use std::path::{Path, PathBuf};

use toml_edit::{Item, TableLike, Value};

pub use identity::repo_key;
pub use machine_edit::set_machine_key;
pub use placeholders::{Substitution, names_gatedir, render, shell_quote};
pub use repo::{
    LintDecl, LintGate, REPO_FILE, RepoDecl, RepoDefaults, ResourceDecl, Shards, StepDecl,
    UnitPattern, load_repo, parse_repo,
};
pub use serial::{SERIAL_FILE, SerialEntry, SerialFile};
pub use units::{CallerGo, GoList, GoLister, PreparedGoList, expand_units};

/// A declaration problem located in its file; `line` is 1-based and absent when no line applies.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DeclError {
    pub file: PathBuf,
    pub line: Option<usize>,
    pub key: String,
    pub message: String,
}

impl fmt::Display for DeclError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut location = self.file.display().to_string();
        if let Some(line) = self.line {
            location = format!("{location}:{line}");
        }
        if !location.is_empty() {
            write!(f, "{location}: ")?;
        }
        if !self.key.is_empty() {
            write!(f, "{}: ", self.key)?;
        }
        f.write_str(&self.message)
    }
}

impl std::error::Error for DeclError {}

pub(crate) struct Source<'a> {
    pub file: &'a Path,
    pub text: &'a str,
}

impl Source<'_> {
    pub fn error(
        &self,
        span: Option<Range<usize>>,
        key: impl Into<String>,
        message: impl Into<String>,
    ) -> DeclError {
        DeclError {
            file: self.file.to_path_buf(),
            line: span.map(|span| line_at(self.text, span.start)),
            key: key.into(),
            message: message.into(),
        }
    }

    pub fn toml_error(&self, error: &toml::de::Error) -> DeclError {
        let message = error.message().to_owned();
        let key = match (error.span(), quoted_field(&message, "missing field `")) {
            (Some(span), Some(field)) => join_key(&key_at(self.text, &Locate::Table(span)), field),
            (None, Some(field)) => field.to_owned(),
            (Some(span), None) => key_at(self.text, &Locate::Offset(span.start)),
            (None, None) => String::new(),
        };
        self.error(error.span(), key, message)
    }

    pub fn edit_error(&self, error: &toml_edit::TomlError) -> DeclError {
        self.error(error.span(), "", error.message())
    }
}

pub(crate) fn join_key(prefix: &str, key: &str) -> String {
    if prefix.is_empty() {
        key.to_owned()
    } else {
        format!("{prefix}.{key}")
    }
}

fn quoted_field<'m>(message: &'m str, prefix: &str) -> Option<&'m str> {
    message.strip_prefix(prefix)?.split('`').next()
}

pub(crate) fn line_at(text: &str, offset: usize) -> usize {
    let offset = offset.min(text.len());
    text.as_bytes()[..offset]
        .split(|&byte| byte == b'\n')
        .count()
}

enum Locate {
    Offset(usize),
    // A missing-field error carries the span of the table that lacks the field.
    Table(Range<usize>),
}

impl Locate {
    fn matches(&self, span: Option<Range<usize>>) -> bool {
        match (self, span) {
            (Self::Offset(offset), Some(span)) => span.contains(offset) || span.start == *offset,
            (Self::Table(target), Some(span)) => *target == span,
            (_, None) => false,
        }
    }
}

fn key_at(text: &str, locate: &Locate) -> String {
    let Ok(document) = toml_edit::Document::parse(text) else {
        return String::new();
    };
    let mut best = String::new();
    search_table(document.as_table(), "", locate, &mut best);
    best
}

fn search_table(table: &dyn TableLike, prefix: &str, locate: &Locate, best: &mut String) {
    for (name, _) in table.iter() {
        let Some((key, item)) = table.get_key_value(name) else {
            continue;
        };
        let path = join_key(prefix, name);
        let key_matches = matches!(locate, Locate::Offset(_)) && locate.matches(key.span());
        if (key_matches || locate.matches(item.span())) && path.len() > best.len() {
            best.clone_from(&path);
        }
        match item {
            Item::Table(table) => search_table(table, &path, locate, best),
            Item::Value(Value::InlineTable(table)) => search_table(table, &path, locate, best),
            Item::ArrayOfTables(tables) => {
                for (index, table) in tables.iter().enumerate() {
                    let path = format!("{path}[{index}]");
                    if locate.matches(table.span()) && path.len() > best.len() {
                        best.clone_from(&path);
                    }
                    search_table(table, &path, locate, best);
                }
            }
            _ => {}
        }
    }
}
