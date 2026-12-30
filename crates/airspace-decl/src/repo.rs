use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::io;
use std::ops::Range;
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use airspace_model::{Amounts, Guard, ThreadRange, format_size, parse_duration, parse_size};
use globset::GlobBuilder;
use serde::Deserialize;
use serde::de::{self, Deserializer, Visitor};
use toml::Spanned;

use crate::placeholders::{Allowed, check};
use crate::{DeclError, Source};

pub const REPO_FILE: &str = "airspace.toml";

#[derive(Clone, Debug, PartialEq)]
pub struct RepoDecl {
    pub file: PathBuf,
    pub defaults: RepoDefaults,
    pub resources: BTreeMap<String, ResourceDecl>,
    pub steps: BTreeMap<String, StepDecl>,
    pub gates: BTreeMap<String, Vec<String>>,
    pub lint: LintDecl,
}

/// Repo-wide defaults; an absent value falls back to the machine config.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RepoDefaults {
    pub timeout: Option<Duration>,
    pub threads: Option<ThreadRange>,
    pub shard_target: Option<Duration>,
    pub guard: Option<Guard>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ResourceDecl {
    Hooked {
        setup: String,
        teardown: Option<String>,
        pool: u32,
    },
    Ports {
        count: u16,
    },
    Capacity {
        limit: u32,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub struct StepDecl {
    pub id: String,
    pub run: String,
    pub report: Option<String>,
    pub needs: Vec<String>,
    pub units: Vec<UnitPattern>,
    pub uses: Vec<String>,
    pub threads: Option<ThreadRange>,
    /// What a shard normally uses.
    pub request: Amounts,
    pub mem: Option<u64>,
    /// The most a shard may use.
    pub limit: Amounts,
    pub env: BTreeMap<String, String>,
    /// Relative to the repo root.
    pub dir: PathBuf,
    pub timeout: Option<Duration>,
    pub shards: Shards,
    pub rerunnable: bool,
    /// Parts may be given more threads while they run, through the pytest add-on.
    pub grow: bool,
}

/// One `units` entry as written: a glob, or a Go package pattern prefixed `go:`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct UnitPattern {
    pub pattern: String,
    pub line: usize,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Shards {
    #[default]
    Auto,
    Range {
        min: u32,
        max: u32,
    },
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct LintDecl {
    pub gate: LintGate,
    pub allow: Vec<String>,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum LintGate {
    #[default]
    Report,
    Fail,
}

/// Reads `airspace.toml` at `repo_root`; `Ok(None)` when the repo has none.
pub fn load_repo(repo_root: &Path) -> Result<Option<RepoDecl>, DeclError> {
    let file = repo_root.join(REPO_FILE);
    match std::fs::read_to_string(&file) {
        Ok(text) => {
            let source = Source {
                file: &file,
                text: &text,
            };
            RawRepo::parse(&source)?
                .validate(&source, Some(repo_root))
                .map(Some)
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(DeclError {
            file,
            line: None,
            key: String::new(),
            message: error.to_string(),
        }),
    }
}

pub fn parse_repo(text: &str, file: &Path) -> Result<RepoDecl, DeclError> {
    let source = Source { file, text };
    RawRepo::parse(&source)?.validate(&source, None)
}

impl RepoDecl {
    /// The steps gate `name` runs, narrowed to `only_steps` when it is non-empty, with every
    /// transitively needed step placed before the steps that need it.
    pub fn gate_steps(&self, name: &str, only_steps: &[String]) -> Result<Vec<String>, DeclError> {
        let error = |key: String, message: String| DeclError {
            file: self.file.clone(),
            line: None,
            key,
            message,
        };
        let listed = self.gates.get(name).ok_or_else(|| {
            error(
                format!("gates.{name}"),
                format!("no gate named {name:?} is declared"),
            )
        })?;
        let roots = if only_steps.is_empty() {
            listed.clone()
        } else {
            let whole = self.closure(listed);
            for step in only_steps {
                if !whole.contains(step) {
                    return Err(error(
                        format!("gates.{name}"),
                        format!("gate {name:?} does not run step {step:?}"),
                    ));
                }
            }
            only_steps.to_vec()
        };
        Ok(self.closure(&roots))
    }

    fn closure(&self, roots: &[String]) -> Vec<String> {
        fn visit(decl: &RepoDecl, id: &str, seen: &mut BTreeSet<String>, order: &mut Vec<String>) {
            if !seen.insert(id.to_owned()) {
                return;
            }
            if let Some(step) = decl.steps.get(id) {
                for need in &step.needs {
                    visit(decl, need, seen, order);
                }
            }
            order.push(id.to_owned());
        }
        let mut seen = BTreeSet::new();
        let mut order = Vec::new();
        for root in roots {
            visit(self, root, &mut seen, &mut order);
        }
        order
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawRepo {
    version: Spanned<u32>,
    #[serde(default)]
    defaults: RawDefaults,
    #[serde(default)]
    resources: BTreeMap<String, Spanned<RawResource>>,
    #[serde(default)]
    steps: BTreeMap<String, Spanned<RawStep>>,
    #[serde(default)]
    gates: BTreeMap<String, Spanned<Vec<Spanned<String>>>>,
    #[serde(default)]
    lint: RawLint,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawDefaults {
    timeout: Option<Time>,
    threads: Option<Threads>,
    shard_target: Option<Time>,
    guard: Option<Guard>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawResource {
    setup: Option<Spanned<String>>,
    teardown: Option<Spanned<String>>,
    pool: Option<Spanned<u32>>,
    ports: Option<Spanned<u16>>,
    capacity: Option<Spanned<u32>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawStep {
    run: Spanned<String>,
    report: Option<Spanned<String>>,
    #[serde(default)]
    needs: Vec<Spanned<String>>,
    #[serde(default)]
    units: Vec<Spanned<String>>,
    #[serde(default)]
    uses: Vec<Spanned<String>>,
    threads: Option<Threads>,
    /// Another name for `request.memory`.
    mem: Option<Spanned<Size>>,
    #[serde(default)]
    request: RawAmounts,
    #[serde(default)]
    limit: RawAmounts,
    #[serde(default)]
    env: BTreeMap<String, Spanned<String>>,
    dir: Option<Spanned<String>>,
    timeout: Option<Time>,
    shards: Option<Shards>,
    #[serde(default)]
    rerunnable: bool,
    grow: Option<Spanned<bool>>,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawAmounts {
    cpu: Option<Spanned<f64>>,
    memory: Option<Spanned<Size>>,
}

impl RawAmounts {
    fn stated(&self) -> Amounts {
        Amounts {
            cpu: self.cpu.as_ref().map(|cpu| *cpu.get_ref()),
            memory: self.memory.as_ref().map(|memory| memory.get_ref().0),
        }
    }
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawLint {
    #[serde(default)]
    gate: LintGate,
    #[serde(default)]
    allow: Vec<String>,
}

impl RawRepo {
    fn parse(source: &Source<'_>) -> Result<Self, DeclError> {
        toml::from_str(source.text).map_err(|error| source.toml_error(&error))
    }

    fn validate(self, source: &Source<'_>, root: Option<&Path>) -> Result<RepoDecl, DeclError> {
        if *self.version.get_ref() != 1 {
            return Err(source.error(
                Some(self.version.span()),
                "version",
                format!("unsupported version {}; expected 1", self.version.get_ref()),
            ));
        }

        let mut resources = BTreeMap::new();
        for (name, raw) in self.resources {
            let key = format!("resources.{name}");
            if !valid_name(&name, 32, b"-") {
                return Err(source.error(
                    Some(raw.span()),
                    key,
                    "resource names match [a-z0-9][a-z0-9-]{0,31}",
                ));
            }
            let span = raw.span();
            let decl = raw.into_inner().validate(source, &key, span)?;
            resources.insert(name, decl);
        }

        for (id, raw) in &self.steps {
            let key = format!("steps.{id}");
            if !valid_name(id, 64, b"_-") {
                return Err(source.error(
                    Some(raw.span()),
                    key,
                    "step ids match [a-z0-9][a-z0-9_-]{0,63}",
                ));
            }
            let step = raw.get_ref();
            step.validate(source, &key, &self.steps, &resources)?;
            // Both folders lie outside the repository, where no report is read from.
            if let Some(report) = &step.report
                && (["{tmpdir}", "{gatedir}"]
                    .iter()
                    .any(|folder| report.get_ref().starts_with(folder))
                    || root.is_some_and(|root| step.report_escapes(root, report.get_ref())))
            {
                return Err(source.error(
                    Some(report.span()),
                    format!("{key}.report"),
                    "report must be inside the repo",
                ));
            }
        }

        for (name, steps) in &self.gates {
            for step in steps.get_ref() {
                if !self.steps.contains_key(step.get_ref()) {
                    return Err(source.error(
                        Some(step.span()),
                        format!("gates.{name}"),
                        format!("unknown step {:?}", step.get_ref()),
                    ));
                }
            }
        }

        find_cycle(source, &self.steps)?;

        let default_threads = self.defaults.threads.as_ref().map(|threads| threads.0);
        for (id, step) in &self.steps {
            step.get_ref()
                .validate_grow(source, &format!("steps.{id}"), default_threads)?;
        }

        let steps = self
            .steps
            .into_iter()
            .map(|(id, raw)| {
                let step = raw.into_inner().into_decl(&id, source);
                (id, step)
            })
            .collect();

        Ok(RepoDecl {
            file: source.file.to_path_buf(),
            defaults: RepoDefaults {
                timeout: self.defaults.timeout.map(|time| time.0),
                threads: self.defaults.threads.map(|threads| threads.0),
                shard_target: self.defaults.shard_target.map(|time| time.0),
                guard: self.defaults.guard,
            },
            resources,
            steps,
            gates: self
                .gates
                .into_iter()
                .map(|(name, steps)| {
                    let steps = steps.into_inner().into_iter().map(Spanned::into_inner);
                    (name, steps.collect())
                })
                .collect(),
            lint: LintDecl {
                gate: self.lint.gate,
                allow: self.lint.allow,
            },
        })
    }
}

impl RawResource {
    fn validate(
        self,
        source: &Source<'_>,
        key: &str,
        span: Range<usize>,
    ) -> Result<ResourceDecl, DeclError> {
        let hooked = [
            ("setup", self.setup.as_ref().map(Spanned::span)),
            ("teardown", self.teardown.as_ref().map(Spanned::span)),
            ("pool", self.pool.as_ref().map(Spanned::span)),
        ]
        .into_iter()
        .find_map(|(field, span)| Some((field, span?)));
        let ports = self.ports.as_ref().map(|ports| ("ports", ports.span()));
        let capacity = self
            .capacity
            .as_ref()
            .map(|limit| ("capacity", limit.span()));
        let kinds: Vec<_> = [hooked.clone(), ports, capacity]
            .into_iter()
            .flatten()
            .collect();
        match kinds.as_slice() {
            [] => {
                return Err(source.error(
                    Some(span),
                    key,
                    "a resource declares exactly one of setup, ports or capacity",
                ));
            }
            [_] => {}
            [(first, _), (second, span), ..] => {
                return Err(source.error(
                    Some(span.clone()),
                    format!("{key}.{second}"),
                    format!(
                        "a resource is exactly one of hooked (setup), ports or capacity; \
                         {first} and {second} cannot be combined"
                    ),
                ));
            }
        }
        let positive = |value: &Spanned<u32>, field: &str| {
            if *value.get_ref() == 0 {
                Err(source.error(
                    Some(value.span()),
                    format!("{key}.{field}"),
                    format!("{field} must be at least 1"),
                ))
            } else {
                Ok(*value.get_ref())
            }
        };
        let no_ports: &[&str] = &[];
        let allowed = Allowed {
            units: false,
            ports: no_ports,
        };
        let template = |text: &Spanned<String>, field: &str| {
            check(text.get_ref(), &allowed).map_err(|message| {
                source.error(Some(text.span()), format!("{key}.{field}"), message)
            })
        };

        if let Some(ports) = &self.ports {
            if *ports.get_ref() == 0 {
                return Err(source.error(
                    Some(ports.span()),
                    format!("{key}.ports"),
                    "ports must be at least 1",
                ));
            }
            return Ok(ResourceDecl::Ports {
                count: *ports.get_ref(),
            });
        }
        if let Some(limit) = &self.capacity {
            return Ok(ResourceDecl::Capacity {
                limit: positive(limit, "capacity")?,
            });
        }
        let Some(setup) = &self.setup else {
            let (field, span) = hooked.expect("one resource kind is present");
            return Err(source.error(
                Some(span),
                format!("{key}.{field}"),
                format!("{field} needs setup in the same resource"),
            ));
        };
        template(setup, "setup")?;
        if let Some(teardown) = &self.teardown {
            template(teardown, "teardown")?;
        }
        Ok(ResourceDecl::Hooked {
            setup: setup.get_ref().clone(),
            teardown: self.teardown.map(Spanned::into_inner),
            pool: self
                .pool
                .as_ref()
                .map_or(Ok(1), |pool| positive(pool, "pool"))?,
        })
    }
}

impl RawStep {
    fn report_escapes(&self, root: &Path, template: &str) -> bool {
        let Ok(root) = root.canonicalize() else {
            return false;
        };
        let dir = self.dir.as_ref().map_or(".", |dir| dir.get_ref().as_str());
        let path = Path::new(template);
        let relative = match path.strip_prefix("{repo}") {
            Ok(path) => path.to_owned(),
            Err(_) => Path::new(dir).join(path),
        };
        let mut current = root.clone();
        for component in relative.components() {
            if component.as_os_str().as_encoded_bytes().contains(&b'{') {
                break;
            }
            current.push(component);
            let Ok(target) = current.canonicalize() else {
                break;
            };
            if !target.starts_with(&root) {
                return true;
            }
        }
        false
    }

    fn validate(
        &self,
        source: &Source<'_>,
        key: &str,
        steps: &BTreeMap<String, Spanned<RawStep>>,
        resources: &BTreeMap<String, ResourceDecl>,
    ) -> Result<(), DeclError> {
        for need in &self.needs {
            if !steps.contains_key(need.get_ref()) {
                return Err(source.error(
                    Some(need.span()),
                    format!("{key}.needs"),
                    format!("unknown step {:?}", need.get_ref()),
                ));
            }
        }

        let mut ports = Vec::new();
        for used in &self.uses {
            match resources.get(used.get_ref()) {
                None => {
                    return Err(source.error(
                        Some(used.span()),
                        format!("{key}.uses"),
                        format!("unknown resource {:?}", used.get_ref()),
                    ));
                }
                Some(ResourceDecl::Ports { .. }) => ports.push(used.get_ref().as_str()),
                Some(_) => {}
            }
        }

        for unit in &self.units {
            let pattern = unit.get_ref();
            let invalid = |message: String| {
                Err(source.error(Some(unit.span()), format!("{key}.units"), message))
            };
            if let Some(go) = pattern.strip_prefix("go:") {
                if go.trim().is_empty() {
                    return invalid("go: needs a package pattern".into());
                }
            } else if pattern.starts_with('/') {
                return invalid(format!("{pattern:?} must be relative to the step dir"));
            } else if let Err(error) = GlobBuilder::new(pattern).literal_separator(true).build() {
                return invalid(format!("invalid glob {pattern:?}: {error}"));
            }
        }

        for (name, value) in [("dir", &self.dir), ("report", &self.report)] {
            let Some(value) = value else { continue };
            let escapes = Path::new(value.get_ref())
                .components()
                .any(|part| !matches!(part, Component::Normal(_) | Component::CurDir));
            if value.get_ref().is_empty() || escapes {
                return Err(source.error(
                    Some(value.span()),
                    format!("{key}.{name}"),
                    format!("{name} must be a relative path inside the repo"),
                ));
            }
        }

        self.validate_amounts(source, key)?;

        let allowed = Allowed {
            units: !self.units.is_empty(),
            ports: &ports,
        };
        for (name, template) in [("run", Some(&self.run)), ("report", self.report.as_ref())] {
            if let Some(template) = template {
                check(template.get_ref(), &allowed).map_err(|message| {
                    source.error(Some(template.span()), format!("{key}.{name}"), message)
                })?;
            }
        }
        for (name, value) in &self.env {
            let env_key = format!("{key}.env.{name}");
            if !valid_env_name(name) {
                return Err(source.error(
                    Some(value.span()),
                    env_key,
                    "environment names match [A-Za-z_][A-Za-z0-9_]*",
                ));
            }
            check(value.get_ref(), &allowed)
                .map_err(|message| source.error(Some(value.span()), env_key, message))?;
        }
        Ok(())
    }

    fn validate_grow(
        &self,
        source: &Source<'_>,
        key: &str,
        default_threads: Option<ThreadRange>,
    ) -> Result<(), DeclError> {
        let Some(grow) = self.grow.as_ref().filter(|grow| *grow.get_ref()) else {
            return Ok(());
        };
        let range = self
            .threads
            .as_ref()
            .map(|threads| threads.0)
            .or(default_threads);
        let mut templates = std::iter::once(&self.run).chain(self.env.values());
        let problem = if range.is_none_or(|range| range.min >= range.max) {
            "grow needs a thread range, such as threads = \"1..8\""
        } else if !templates.any(|text| names_threads(text.get_ref())) {
            "grow needs {threads} in run or env, so that the tests start with the granted number"
        } else {
            return Ok(());
        };
        Err(source.error(Some(grow.span()), format!("{key}.grow"), problem))
    }

    fn request(&self) -> Amounts {
        let stated = self.request.stated();
        let named_mem = self.mem.as_ref().map(|mem| mem.get_ref().0);
        Amounts {
            memory: stated.memory.or(named_mem),
            ..stated
        }
    }

    fn validate_amounts(&self, source: &Source<'_>, key: &str) -> Result<(), DeclError> {
        if let (Some(mem), Some(_)) = (&self.mem, &self.request.memory) {
            return Err(source.error(
                Some(mem.span()),
                format!("{key}.mem"),
                "mem and request.memory are the same setting; state only one of them",
            ));
        }
        let request = self.request();
        for (name, cpu, minimum) in [
            ("request", &self.request.cpu, None),
            ("limit", &self.limit.cpu, request.cpu),
        ] {
            let Some(cpu) = cpu else { continue };
            let value = *cpu.get_ref();
            let problem = if let Some(minimum) = minimum.filter(|min| value < *min) {
                format!("the limit of {value} CPUs is below the request of {minimum} CPUs")
            } else if !value.is_finite() || value <= 0.0 {
                "cpu must be a number of CPUs above 0".into()
            } else {
                continue;
            };
            return Err(source.error(Some(cpu.span()), format!("{key}.{name}.cpu"), problem));
        }
        let Some(limit) = &self.limit.memory else {
            return Ok(());
        };
        let bytes = limit.get_ref().0;
        let problem = if let Some(request) = request.memory.filter(|request| bytes < *request) {
            format!(
                "the limit of {} is below the request of {}",
                format_size(bytes),
                format_size(request)
            )
        } else if bytes == 0 {
            "a memory limit must be above 0".into()
        } else {
            return Ok(());
        };
        Err(source.error(Some(limit.span()), format!("{key}.limit.memory"), problem))
    }

    fn into_decl(self, id: &str, source: &Source<'_>) -> StepDecl {
        let request = self.request();
        StepDecl {
            request,
            mem: request.memory,
            limit: self.limit.stated(),
            id: id.to_owned(),
            run: self.run.into_inner(),
            report: self.report.map(Spanned::into_inner),
            needs: self.needs.into_iter().map(Spanned::into_inner).collect(),
            units: self
                .units
                .into_iter()
                .map(|unit| UnitPattern {
                    line: crate::line_at(source.text, unit.span().start),
                    pattern: unit.into_inner(),
                })
                .collect(),
            uses: self.uses.into_iter().map(Spanned::into_inner).collect(),
            threads: self.threads.map(|threads| threads.0),
            env: self
                .env
                .into_iter()
                .map(|(name, value)| (name, value.into_inner()))
                .collect(),
            dir: self
                .dir
                .map_or_else(|| PathBuf::from("."), |dir| dir.into_inner().into()),
            timeout: self.timeout.map(|time| time.0),
            shards: self.shards.unwrap_or_default(),
            rerunnable: self.rerunnable,
            grow: self.grow.is_some_and(Spanned::into_inner),
        }
    }
}

/// Whether the template has the `{threads}` placeholder, not the escaped `{{threads}}`.
fn names_threads(template: &str) -> bool {
    template.match_indices("{threads}").any(|(at, _)| {
        let before = &template[..at];
        (before.len() - before.trim_end_matches('{').len()).is_multiple_of(2)
    })
}

fn find_cycle(
    source: &Source<'_>,
    steps: &BTreeMap<String, Spanned<RawStep>>,
) -> Result<(), DeclError> {
    #[derive(Clone, Copy, PartialEq)]
    enum Mark {
        Active,
        Done,
    }

    fn visit<'s>(
        id: &'s str,
        steps: &'s BTreeMap<String, Spanned<RawStep>>,
        marks: &mut BTreeMap<&'s str, Mark>,
        path: &mut Vec<&'s str>,
        source: &Source<'_>,
    ) -> Result<(), DeclError> {
        marks.insert(id, Mark::Active);
        path.push(id);
        for need in &steps[id].get_ref().needs {
            let need_id = need.get_ref().as_str();
            match marks.get(need_id) {
                Some(Mark::Done) => {}
                Some(Mark::Active) => {
                    let start = path.iter().position(|step| *step == need_id).unwrap_or(0);
                    let mut cycle = path[start..].to_vec();
                    cycle.push(need_id);
                    return Err(source.error(
                        Some(need.span()),
                        format!("steps.{id}.needs"),
                        format!("needs form a cycle: {}", cycle.join(" -> ")),
                    ));
                }
                None => visit(need_id, steps, marks, path, source)?,
            }
        }
        path.pop();
        marks.insert(id, Mark::Done);
        Ok(())
    }

    let mut marks = BTreeMap::new();
    for id in steps.keys() {
        if !marks.contains_key(id.as_str()) {
            visit(id, steps, &mut marks, &mut Vec::new(), source)?;
        }
    }
    Ok(())
}

fn valid_name(name: &str, max: usize, extra: &[u8]) -> bool {
    let bytes = name.as_bytes();
    let plain = |byte: &u8| byte.is_ascii_lowercase() || byte.is_ascii_digit();
    !bytes.is_empty()
        && bytes.len() <= max
        && plain(&bytes[0])
        && bytes.iter().all(|byte| plain(byte) || extra.contains(byte))
}

fn valid_env_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    bytes
        .next()
        .is_some_and(|first| first.is_ascii_alphabetic() || first == b'_')
        && bytes.all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

enum Scalar<'de> {
    Int(u64),
    Text(std::borrow::Cow<'de, str>),
}

struct ScalarVisitor(&'static str);

impl<'de> Visitor<'de> for ScalarVisitor {
    type Value = Scalar<'de>;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0)
    }

    fn visit_u64<E: de::Error>(self, value: u64) -> Result<Self::Value, E> {
        Ok(Scalar::Int(value))
    }

    fn visit_i64<E: de::Error>(self, value: i64) -> Result<Self::Value, E> {
        u64::try_from(value)
            .map(Scalar::Int)
            .map_err(|_| E::invalid_value(de::Unexpected::Signed(value), &self))
    }

    fn visit_str<E: de::Error>(self, value: &str) -> Result<Self::Value, E> {
        Ok(Scalar::Text(value.to_owned().into()))
    }

    fn visit_borrowed_str<E: de::Error>(self, value: &'de str) -> Result<Self::Value, E> {
        Ok(Scalar::Text(value.into()))
    }

    fn visit_string<E: de::Error>(self, value: String) -> Result<Self::Value, E> {
        Ok(Scalar::Text(value.into()))
    }
}

fn scalar<'de, D: Deserializer<'de>>(
    deserializer: D,
    expecting: &'static str,
) -> Result<Scalar<'de>, D::Error> {
    deserializer.deserialize_any(ScalarVisitor(expecting))
}

fn count<E: de::Error>(value: u64) -> Result<u32, E> {
    u32::try_from(value).map_err(|_| E::custom("count is too large"))
}

struct Threads(ThreadRange);

impl<'de> Deserialize<'de> for Threads {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let range = match scalar(deserializer, "a thread count N or a string \"A..B\"")? {
            Scalar::Int(value) => ThreadRange::new(count(value)?, count(value)?),
            Scalar::Text(text) => text.parse(),
        };
        range.map(Self).map_err(de::Error::custom)
    }
}

struct Size(u64);

impl<'de> Deserialize<'de> for Size {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        match scalar(deserializer, "a byte count or a size such as \"2GiB\"")? {
            Scalar::Int(bytes) => Ok(Self(bytes)),
            Scalar::Text(text) => parse_size(&text).map(Self).map_err(de::Error::custom),
        }
    }
}

struct Time(Duration);

impl<'de> Deserialize<'de> for Time {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        parse_duration(&text).map(Self).map_err(de::Error::custom)
    }
}

impl<'de> Deserialize<'de> for Shards {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let invalid = "shards is \"auto\", a count N, or a range \"A..B\" with 1 <= A <= B";
        let range = |min: u32, max: u32| {
            if min == 0 || min > max {
                Err(de::Error::custom(invalid))
            } else {
                Ok(Self::Range { min, max })
            }
        };
        match scalar(deserializer, "\"auto\", a count N, or a range \"A..B\"")? {
            Scalar::Int(value) => range(count(value)?, count(value)?),
            Scalar::Text(text) if text == "auto" => Ok(Self::Auto),
            Scalar::Text(text) => {
                let (min, max) = text.split_once("..").unwrap_or((&*text, &*text));
                let parse = |part: &str| {
                    part.trim()
                        .parse::<u32>()
                        .map_err(|_| de::Error::custom(invalid))
                };
                range(parse(min)?, parse(max)?)
            }
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn step_sizes_accept_binary_prefixes() {
        for (unit, bytes) in [
            ("Ki", 1_u64 << 10),
            ("Mi", 1 << 20),
            ("Gi", 1 << 30),
            ("Ti", 1 << 40),
        ] {
            let text =
                format!("version = 1\n[steps.a]\nrun = 'true'\nrequest.memory = '1{unit}'\n");
            let decl = parse_repo(&text, Path::new("airspace.toml")).unwrap();
            assert_eq!(decl.steps["a"].request.memory, Some(bytes));
        }
    }

    #[test]
    fn a_step_that_contradicts_itself_is_refused_with_the_line_and_both_values() {
        for (lines, line, key, message) in [
            (
                "request = { memory = \"1GiB\" }\nmem = \"1GiB\"",
                "mem = \"1GiB\"",
                "mem",
                "mem and request.memory are the same setting; state only one of them",
            ),
            (
                "request = { cpu = 4 }\nlimit = { cpu = 3.5 }",
                "limit =",
                "limit.cpu",
                "the limit of 3.5 CPUs is below the request of 4 CPUs",
            ),
            (
                "request = { memory = \"2GiB\" }\nlimit = { memory = \"512MiB\" }",
                "limit =",
                "limit.memory",
                "the limit of 512MiB is below the request of 2GiB",
            ),
            (
                "mem = \"2GiB\"\nlimit = { memory = \"1GiB\" }",
                "limit =",
                "limit.memory",
                "the limit of 1GiB is below the request of 2GiB",
            ),
            (
                "request = { cpu = 0.5 }\nlimit = { cpu = 0 }",
                "limit =",
                "limit.cpu",
                "the limit of 0 CPUs is below the request of 0.5 CPUs",
            ),
            (
                "request = { memory = \"1GiB\" }\nlimit = { memory = 0 }",
                "limit =",
                "limit.memory",
                "the limit of 0 is below the request of 1GiB",
            ),
            (
                "limit = { memory = 0 }",
                "limit =",
                "limit.memory",
                "a memory limit must be above 0",
            ),
            (
                "request = { memory = \"400m\" }",
                "request =",
                "request.memory",
                "400m means 0.4 bytes in Kubernetes; write 400MiB",
            ),
            (
                "limit = { cpu = 0 }",
                "limit =",
                "limit.cpu",
                "cpu must be a number of CPUs above 0",
            ),
            (
                "request = { cpu = nan }",
                "request =",
                "request.cpu",
                "cpu must be a number of CPUs above 0",
            ),
        ] {
            let text = format!("version = 1\n[steps.a]\nrun = \"x\"\n{lines}\n");
            let found = text.lines().position(|row| row.starts_with(line)).unwrap() + 1;
            let error = parse_repo(&text, Path::new("airspace.toml")).unwrap_err();
            assert_eq!(
                (error.line, error.key.as_str(), error.message.as_str()),
                (Some(found), format!("steps.a.{key}").as_str(), message)
            );
        }
    }
}
