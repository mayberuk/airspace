use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use crate::DeclError;

/// Values for one rendering; a placeholder whose value is `None` fails to render.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Substitution {
    pub units: Option<Vec<String>>,
    pub shard: Option<u32>,
    pub shards: Option<u32>,
    pub threads: Option<u32>,
    /// The first ports resource the step uses, for `{port_base}`.
    pub port_base: Option<u16>,
    /// Every ports resource the step uses, for `{port_base:<resource>}`.
    pub port_bases: BTreeMap<String, u16>,
    pub name: Option<String>,
    pub tmpdir: Option<PathBuf>,
    /// One folder for all the shards of a gate. `None` wherever no gate step is being rendered.
    pub gatedir: Option<String>,
    pub repo: Option<PathBuf>,
    pub seed: Option<u64>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Placeholder<'a> {
    Units,
    Shard,
    Shards,
    Threads,
    PortBase(Option<&'a str>),
    Name,
    Tmpdir,
    Gatedir,
    Repo,
    Seed,
}

enum Piece<'a> {
    Text(&'a str),
    Field(&'a str, Placeholder<'a>),
}

pub(crate) struct Allowed<'a> {
    pub units: bool,
    pub ports: &'a [&'a str],
}

pub(crate) fn check(template: &str, allowed: &Allowed<'_>) -> Result<(), String> {
    for piece in parse(template)? {
        let Piece::Field(text, field) = piece else {
            continue;
        };
        match field {
            Placeholder::Units if !allowed.units => {
                return Err("{units} needs a step that declares units".into());
            }
            Placeholder::PortBase(None) if allowed.ports.is_empty() => {
                return Err("{port_base} needs a ports resource in uses".into());
            }
            Placeholder::PortBase(Some(resource)) if !allowed.ports.contains(&resource) => {
                return Err(format!("{{{text}}} names no ports resource in uses"));
            }
            _ => {}
        }
    }
    Ok(())
}

pub fn render(template: &str, substitution: &Substitution) -> Result<String, DeclError> {
    let error = |key: &str, message: String| DeclError {
        file: PathBuf::new(),
        line: None,
        key: key.to_owned(),
        message,
    };
    let pieces = parse(template).map_err(|message| error("", message))?;
    let mut out = String::with_capacity(template.len());
    for piece in pieces {
        let (text, field) = match piece {
            Piece::Text(text) => {
                out.push_str(text);
                continue;
            }
            Piece::Field(text, field) => (text, field),
        };
        let missing = || error(text, format!("no value for {{{text}}}"));
        match field {
            Placeholder::Units => {
                let units = substitution.units.as_ref().ok_or_else(missing)?;
                for (index, unit) in units.iter().enumerate() {
                    if index > 0 {
                        out.push(' ');
                    }
                    out.push_str(&shell_quote(unit));
                }
            }
            Placeholder::Shard => push_number(&mut out, substitution.shard.ok_or_else(missing)?),
            Placeholder::Shards => push_number(&mut out, substitution.shards.ok_or_else(missing)?),
            Placeholder::Threads => {
                push_number(&mut out, substitution.threads.ok_or_else(missing)?);
            }
            Placeholder::PortBase(None) => {
                push_number(&mut out, substitution.port_base.ok_or_else(missing)?);
            }
            Placeholder::PortBase(Some(resource)) => {
                let base = substitution.port_bases.get(resource).ok_or_else(missing)?;
                push_number(&mut out, *base);
            }
            Placeholder::Name => out.push_str(substitution.name.as_deref().ok_or_else(missing)?),
            Placeholder::Tmpdir => out.push_str(utf8(substitution.tmpdir.as_deref(), text)?),
            Placeholder::Repo => out.push_str(utf8(substitution.repo.as_deref(), text)?),
            Placeholder::Seed => push_number(&mut out, substitution.seed.ok_or_else(missing)?),
            Placeholder::Gatedir => {
                out.push_str(substitution.gatedir.as_deref().ok_or_else(|| {
                    error(text, "{gatedir} is only available to gate steps".into())
                })?);
            }
        }
    }
    Ok(out)
}

/// Whether `text`, which need not be a valid template, has the `{gatedir}` placeholder. An
/// escaped `{{gatedir}}` and the shell's `${gatedir}` are not it.
pub fn names_gatedir(text: &str) -> bool {
    let mut rest = text;
    while let Some(at) = rest.find('{') {
        let shell = rest[..at].ends_with('$');
        rest = &rest[at..];
        if let Some(after) = rest.strip_prefix("{{") {
            rest = after;
            continue;
        }
        if !shell && rest.starts_with("{gatedir}") {
            return true;
        }
        rest = &rest[1..];
    }
    false
}

/// One POSIX shell word for `text`: single-quoted, each embedded `'` written as `'\''`.
pub fn shell_quote(text: &str) -> String {
    let mut quoted = String::with_capacity(text.len() + 2);
    quoted.push('\'');
    for ch in text.chars() {
        if ch == '\'' {
            quoted.push_str("'\\''");
        } else {
            quoted.push(ch);
        }
    }
    quoted.push('\'');
    quoted
}

fn push_number(out: &mut String, number: impl std::fmt::Display) {
    let _ = write!(out, "{number}");
}

fn utf8<'p>(path: Option<&'p Path>, text: &str) -> Result<&'p str, DeclError> {
    let error = |message: String| DeclError {
        file: PathBuf::new(),
        line: None,
        key: text.to_owned(),
        message,
    };
    let path = path.ok_or_else(|| error(format!("no value for {{{text}}}")))?;
    path.to_str()
        .ok_or_else(|| error(format!("{{{text}}} is not valid UTF-8: {}", path.display())))
}

fn parse(template: &str) -> Result<Vec<Piece<'_>>, String> {
    let bytes = template.as_bytes();
    let mut pieces = Vec::new();
    let mut start = 0;
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            brace @ (b'{' | b'}') if bytes.get(index + 1) == Some(&brace) => {
                pieces.push(Piece::Text(&template[start..=index]));
                index += 2;
                start = index;
            }
            b'{' => {
                pieces.push(Piece::Text(&template[start..index]));
                let close = template[index + 1..]
                    .find(['{', '}'])
                    .filter(|&offset| bytes[index + 1 + offset] == b'}')
                    .ok_or("unclosed { (write {{ for a literal brace)")?;
                let text = &template[index + 1..index + 1 + close];
                let field = placeholder(text).ok_or_else(|| {
                    format!(
                        "unknown placeholder {{{text}}} (known: units, shard, shards, threads, \
                         port_base, port_base:<resource>, name, tmpdir, gatedir, repo, seed)"
                    )
                })?;
                pieces.push(Piece::Field(text, field));
                index += close + 2;
                start = index;
            }
            b'}' => return Err("unmatched } (write }} for a literal brace)".into()),
            _ => index += 1,
        }
    }
    pieces.push(Piece::Text(&template[start..]));
    Ok(pieces)
}

fn placeholder(text: &str) -> Option<Placeholder<'_>> {
    Some(match text {
        "units" => Placeholder::Units,
        "shard" => Placeholder::Shard,
        "shards" => Placeholder::Shards,
        "threads" => Placeholder::Threads,
        "port_base" => Placeholder::PortBase(None),
        "name" => Placeholder::Name,
        "tmpdir" => Placeholder::Tmpdir,
        "gatedir" => Placeholder::Gatedir,
        "repo" => Placeholder::Repo,
        "seed" => Placeholder::Seed,
        _ => {
            let resource = text.strip_prefix("port_base:")?;
            (!resource.is_empty()).then_some(Placeholder::PortBase(Some(resource)))?
        }
    })
}

#[cfg(test)]
mod tests {
    use super::names_gatedir;

    #[test]
    fn only_the_placeholder_names_the_gate_folder() {
        for text in [
            "{gatedir}",
            "--out={gatedir}/x",
            "{{{gatedir}}}",
            "{ {gatedir}",
        ] {
            assert!(names_gatedir(text), "{text}");
        }
        for text in [
            "${gatedir}",
            "{{gatedir}}",
            "${{gatedir}}",
            "gatedir",
            "{gatedirs}",
        ] {
            assert!(!names_gatedir(text), "{text}");
        }
    }
}
