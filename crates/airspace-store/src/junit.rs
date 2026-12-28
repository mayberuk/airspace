use std::collections::{BTreeMap, HashMap};
use std::io::BufRead;
use std::path::{Path, PathBuf};
use std::time::Duration;

use quick_xml::escape::resolve_predefined_entity;
use quick_xml::events::{BytesStart, Event};
use quick_xml::{Reader, XmlVersion};

use crate::StoreError;

/// The test time per unit in a `JUnit` XML report, leaving out tests that belong to none.
/// `dir` is the folder `units` are relative to, so that absolute paths in the report match.
pub fn read_junit(
    reader: impl BufRead,
    units: &[String],
    dir: &Path,
) -> Result<BTreeMap<String, Duration>, StoreError> {
    let units = Units::new(units, dir);
    let mut xml = Reader::from_reader(reader);
    let mut buffer = Vec::new();
    let mut times = BTreeMap::new();
    let mut suites = Vec::new();
    // quick-xml accepts a document that stops between two tags, or that has no root at all.
    let mut depth = 0usize;
    let mut rooted = false;
    loop {
        let event = xml.read_event_into(&mut buffer).map_err(invalid)?;
        let opens = matches!(event, Event::Start(_));
        match event {
            Event::Start(tag) | Event::Empty(tag) => {
                if depth == 0 && rooted {
                    return Err(invalid("a second root element"));
                }
                rooted = true;
                depth += usize::from(opens);
                let attributes = Attributes::read(&tag)?;
                match tag.name().as_ref() {
                    "testsuite" if opens => suites.push(attributes),
                    "testcase" => units.add(&attributes, suites.last(), &mut times)?,
                    _ => {}
                }
            }
            Event::End(tag) => {
                depth -= 1;
                if tag.name().as_ref() == "testsuite" {
                    suites.pop();
                }
            }
            Event::Text(text) if depth == 0 && !text.trim().is_empty() => {
                return Err(invalid("text outside the root element"));
            }
            Event::CData(_) if depth == 0 => {
                return Err(invalid("text outside the root element"));
            }
            Event::GeneralRef(entity) => {
                let known = entity.resolve_char_ref().map_err(invalid)?.is_some()
                    || resolve_predefined_entity(&entity).is_some();
                if depth == 0 || !known {
                    return Err(invalid("an unknown or misplaced entity"));
                }
            }
            Event::DocType(_) => return Err(invalid("a document type declaration is refused")),
            Event::Eof if depth > 0 || !rooted => {
                return Err(invalid("the document ends early"));
            }
            Event::Eof => return Ok(times),
            _ => {}
        }
        buffer.clear();
    }
}

#[expect(clippy::needless_pass_by_value, reason = "passed to map_err")]
fn invalid(reason: impl ToString) -> StoreError {
    StoreError::Report(reason.to_string())
}

#[derive(Default)]
struct Attributes {
    file: Option<String>,
    name: Option<String>,
    classname: Option<String>,
    time: Option<String>,
}

impl Attributes {
    fn read(tag: &BytesStart<'_>) -> Result<Self, StoreError> {
        let mut found = Self::default();
        for attribute in tag.attributes() {
            let attribute = attribute.map_err(invalid)?;
            let value = attribute
                .normalized_value(XmlVersion::Implicit1_0)
                .map_err(invalid)?;
            let slot = match attribute.key.as_ref() {
                "file" => &mut found.file,
                "name" => &mut found.name,
                "classname" => &mut found.classname,
                "time" => &mut found.time,
                _ => continue,
            };
            *slot = Some(value.into_owned());
        }
        Ok(found)
    }
}

struct Units<'a> {
    dirs: Vec<PathBuf>,
    paths: HashMap<&'a str, &'a str>,
    modules: HashMap<String, &'a str>,
}

impl<'a> Units<'a> {
    fn new(units: &'a [String], dir: &Path) -> Self {
        let mut dirs = vec![dir.to_path_buf()];
        dirs.extend(dir.canonicalize().ok());
        let mut modules = HashMap::new();
        for unit in units {
            if let Some(extension) = Path::new(unit).extension() {
                let stem = &unit[..unit.len() - extension.len() - 1];
                modules
                    .entry(stem.replace('/', "."))
                    .or_insert(unit.as_str());
            }
        }
        Self {
            dirs,
            paths: units.iter().map(|unit| (&**unit, &**unit)).collect(),
            modules,
        }
    }

    fn add(
        &self,
        test: &Attributes,
        suite: Option<&Attributes>,
        times: &mut BTreeMap<String, Duration>,
    ) -> Result<(), StoreError> {
        let Some(time) = &test.time else {
            return Ok(());
        };
        let time = time.trim().parse().map_err(invalid)?;
        let time = Duration::try_from_secs_f64(time).map_err(invalid)?;
        if let Some(unit) = self.find(test, suite) {
            let total: &mut Duration = times.entry(unit.to_owned()).or_default();
            *total = total.saturating_add(time);
        }
        Ok(())
    }

    fn find(&self, test: &Attributes, suite: Option<&Attributes>) -> Option<&'a str> {
        let path = |value: &Option<String>| self.path(value.as_deref()?);
        let by_file = path(&test.file).or_else(|| path(&suite?.file));
        by_file
            .or_else(|| {
                let names = [
                    suite.and_then(|suite| path(&suite.name)),
                    path(&test.classname),
                ];
                names.into_iter().flatten().max_by_key(|unit| unit.len())
            })
            .or_else(|| self.module(test.classname.as_deref()?))
    }

    fn path(&self, value: &str) -> Option<&'a str> {
        let relative = self
            .dirs
            .iter()
            .find_map(|dir| Path::new(value).strip_prefix(dir).ok()?.to_str())
            .unwrap_or(value);
        let relative = relative.strip_prefix("./").unwrap_or(relative);
        self.paths.get(relative).copied()
    }

    /// The unit whose dotted form is the longest leading part of `classname`.
    fn module(&self, mut classname: &str) -> Option<&'a str> {
        loop {
            if let Some(unit) = self.modules.get(classname) {
                return Some(unit);
            }
            classname = &classname[..classname.rfind('.')?];
        }
    }
}
