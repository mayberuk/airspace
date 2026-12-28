use std::path::{Path, PathBuf};

use airspace_model::{HostFacts, MachineConfig};
use toml_edit::{DocumentMut, InlineTable, Item, Table, TableLike, Value};

use crate::{DeclError, Source};

const MACHINE_FILE: &str = "machine.toml";

/// Returns `text` (an absent file reads as empty) with `dotted_key` set to `value_text`, keeping
/// every comment and other key; the caller writes the result.
///
/// `value_text` is TOML value text; a word TOML cannot parse (`hold-heavy`, `8GiB`, `0-7,16-23`)
/// is read as a string. The whole result must pass [`MachineConfig::resolve`].
pub fn set_machine_key(
    text: Option<&str>,
    dotted_key: &str,
    value_text: &str,
    host: &HostFacts,
) -> Result<String, DeclError> {
    let text = text.unwrap_or_default();
    let file = Path::new(MACHINE_FILE);
    let error = |line: Option<usize>, message: String| DeclError {
        file: PathBuf::from(MACHINE_FILE),
        line,
        key: dotted_key.to_owned(),
        message,
    };

    let path: Vec<&str> = dotted_key.split('.').collect();
    if path.iter().any(|part| !bare_key(part)) {
        return Err(error(
            None,
            "a key is dot-separated words of letters, digits, _ and -".into(),
        ));
    }
    let new_value = parse_value(value_text)
        .ok_or_else(|| error(None, format!("{value_text:?} is not a TOML value")))?;

    let source = Source { file, text };
    let mut document: DocumentMut = text.parse().map_err(|failure| {
        let mut failure = source.edit_error(&failure);
        dotted_key.clone_into(&mut failure.key);
        failure
    })?;

    let alias = match path.as_slice() {
        ["profiles", name, "cpu"] => Some(vec!["profiles", *name, "max_threads"]),
        ["profiles", name, "max_threads"] => Some(vec!["profiles", *name, "cpu"]),
        ["profiles", name, "margin"] => Some(vec!["profiles", *name, "keep_free", "memory"]),
        ["profiles", name, "keep_free", "memory"] => Some(vec!["profiles", *name, "margin"]),
        _ => None,
    };
    let path = alias
        .filter(|keys| {
            keys.iter()
                .try_fold(document.as_item(), |item, key| item.get(*key))
                .is_some()
        })
        .unwrap_or(path);
    let (last, parents) = path.split_last().expect("split yields at least one part");
    let mut item = document.as_item_mut();
    for (depth, part) in parents.iter().enumerate() {
        let not_table = || {
            let parent = path[..depth].join(".");
            error(None, format!("{parent} is not a table"))
        };
        item = match item {
            Item::Table(table) => {
                let dotted = table.is_dotted();
                table.entry(part).or_insert_with(|| {
                    let mut created = Table::new();
                    created.set_implicit(true);
                    created.set_dotted(dotted);
                    Item::Table(created)
                })
            }
            Item::Value(Value::InlineTable(table)) => TableLike::entry(table, part)
                .or_insert_with(|| Item::Value(Value::InlineTable(InlineTable::new()))),
            _ => return Err(not_table()),
        };
    }
    let table = item.as_table_like_mut().ok_or_else(|| {
        let parent = parents.join(".");
        error(None, format!("{parent} is not a table"))
    })?;

    match table.get_mut(last) {
        Some(Item::Value(existing)) if !matches!(existing, Value::InlineTable(_)) => {
            let decor = existing.decor().clone();
            *existing = new_value;
            *existing.decor_mut() = decor;
        }
        Some(Item::None) | None => {
            table.insert(last, Item::Value(new_value));
        }
        Some(_) => return Err(error(None, format!("{dotted_key} is a table, not a value"))),
    }

    let edited = document.to_string();
    MachineConfig::resolve(Some(&edited), host)
        .map_err(|failure| error(Some(failure.line()), failure.to_string()))?;
    Ok(edited)
}

fn bare_key(part: &str) -> bool {
    !part.is_empty()
        && part
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
}

fn parse_value(text: &str) -> Option<Value> {
    let text = text.trim();
    if let Ok(mut parsed) = text.parse::<Value>() {
        parsed.decor_mut().clear();
        return Some(parsed);
    }
    let word = !text.is_empty()
        && !text
            .chars()
            .any(|ch| ch.is_whitespace() || "\"'[]{}=#".contains(ch));
    word.then(|| Value::from(text))
}
