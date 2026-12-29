use std::collections::BTreeMap;
use std::fmt;
use std::marker::PhantomData;

use serde::{Deserialize, Deserializer, Serialize, de};

pub const PARENT_JOB_OP: &str = "parent_job";

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(untagged)]
pub enum Message {
    Request(Request),
    Response(Response),
}

impl<'de> Deserialize<'de> for Message {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        // The same tag can identify a request and its reply. Only replies accept extensions.
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Wire {
            Request(Request),
            GateFinishedSummary(GateFinishedSummary),
            Response(Response),
        }

        match deserialize_object(deserializer)? {
            Wire::Request(request) => {
                request.validate().map_err(de::Error::custom)?;
                Ok(Self::Request(request))
            }
            Wire::GateFinishedSummary(summary) => {
                Ok(Self::Response(Response::GateFinishedSummary(summary)))
            }
            Wire::Response(response) => Ok(Self::Response(response)),
        }
    }
}

pub(crate) fn deserialize_object<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    struct Object<T>(PhantomData<T>);

    impl<'de, T: Deserialize<'de>> de::Visitor<'de> for Object<T> {
        type Value = T;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("a JSON object")
        }

        fn visit_map<M: de::MapAccess<'de>>(self, map: M) -> Result<T, M::Error> {
            T::deserialize(de::value::MapAccessDeserializer::new(map))
        }
    }

    deserializer.deserialize_map(Object(PhantomData))
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Request {
    Hello {
        proto: u32,
        client: String,
        client_version: String,
    },
    SubmitRun {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        submission_token: Option<String>,
        argv: Vec<String>,
        cwd: String,
        env: BTreeMap<String, String>,
        #[serde(deserialize_with = "deserialize_object")]
        threads: Threads,
        mem_bytes: Option<u64>,
        label: Option<String>,
        fail_fast: bool,
        preemptible: bool,
        id: Option<String>,
    },
    SubmitGate {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        submission_token: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        repo: String,
        gate: String,
        steps: Vec<String>,
        base: Option<String>,
        env: BTreeMap<String, String>,
        fallback_argv: Option<Vec<String>>,
        fail_fast: bool,
        deadline_ms: Option<u64>,
        guard: Guard,
        label: Option<String>,
        client: Option<String>,
    },
    AttachSubmission {
        submission_token: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        fingerprint: Option<String>,
    },
    CancelSubmission {
        submission_token: String,
        fingerprint: String,
    },
    Attach {
        id: String,
    },
    Cancel {
        id: String,
    },
    Status {},
    Queue {},
    Why {
        id: String,
    },
    Doctor {},
    ProfileList {},
    ProfileUse {
        name: String,
        for_ms: Option<u64>,
        until: Option<String>,
    },
    HoldStarts {
        for_ms: Option<u64>,
        until: Option<String>,
    },
    ReleaseStarts {},
    HoldThreads {
        purpose: String,
        threads: u32,
        for_ms: Option<u64>,
        until: Option<String>,
    },
    ReleaseThreads {
        purpose: String,
    },
    Limit {
        id: String,
        threads: Option<u32>,
    },
    SerialList {
        repo: String,
    },
    SerialAdd {
        repo: String,
        step: String,
        unit: String,
        reason: String,
        evidence: Option<String>,
        note: Option<String>,
    },
    SerialRemove {
        repo: String,
        step: String,
        unit: String,
    },
    SerialDismiss {
        repo: String,
        step: String,
        unit: String,
    },
    SerialProve {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        submission_token: Option<String>,
        repo: String,
        step: String,
        unit: String,
        runs: u32,
        seed: Option<u64>,
        label: Option<String>,
        client: Option<String>,
    },
    SubmitRepro {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        submission_token: Option<String>,
        id: String,
        step: Option<String>,
        shard: u32,
        label: Option<String>,
    },
    ConfigSet {
        key: String,
        value: String,
    },
    DashboardToken {
        rotate: bool,
    },
    GateDetail {
        id: String,
    },
    /// The log of a run has an empty step and shard 0.
    Log {
        id: String,
        step: String,
        shard: u32,
        offset: u64,
        max_bytes: u32,
    },
    History {
        days: u32,
    },
    /// Without a section, the status reply with each list cut to `limit` rows; with one, the
    /// rows of that list that follow `after`.
    StatusPage {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        section: Option<StatusSection>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        after: Option<String>,
        limit: u32,
    },
    /// The wait records of one request that follow `after`, for a history too long for one
    /// reply. A local caller can name the request by its submission token; the reply has its id.
    WhyPage {
        id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        after: Option<String>,
        limit: u32,
    },
    /// Stops new work for an upgrade. Only a local caller may send it.
    Maintenance {
        action: MaintenanceAction,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        level: Option<BlockLevel>,
        owner: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        for_ms: Option<u64>,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MaintenanceAction {
    Block,
    Open,
    Show,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BlockLevel {
    /// Accepts no submission, and lets everything already accepted go on.
    Drain,
    /// Starts nothing new either.
    Stop,
}

/// The longest a maintenance block lasts, so that an upgrade that died cannot keep airspace closed.
pub const MAX_BLOCK_MS: u64 = 20 * 60 * 1_000;
pub const MAX_STATUS_PAGE: u32 = 200;
pub const MAX_REASON_CHARS: usize = 200;

/// Both sides of the socket check a control's reason with this.
pub fn check_reason(reason: &str) -> Result<(), &'static str> {
    let length = reason.chars().count();
    if length == 0 || length > MAX_REASON_CHARS {
        return Err("a reason is 1 to 200 characters");
    }
    if reason.chars().any(char::is_control) {
        return Err("a reason cannot hold control characters");
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StatusSection {
    Running,
    Queued,
    Gates,
    Serial,
}

pub const MAX_LOG_BYTES: u32 = 524_288;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Amount {
    Auto,
    /// A fraction of the machine, so 0.5 is 50%.
    Percent(f64),
    Exact(f64),
}

impl Serialize for Amount {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Auto => serializer.serialize_str("auto"),
            Self::Percent(n) => serializer.serialize_str(&format!("{}%", n * 100.0)),
            Self::Exact(n) => serializer.serialize_f64(*n),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AskedLimits {
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "cpu_amount"
    )]
    pub cpu: Option<Amount>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "memory_amount"
    )]
    pub memory: Option<Amount>,
}

const CPU_FORMS: &str = "cpu must be a positive number, a percentage above 0% through 100% or auto";
const MEMORY_FORMS: &str =
    "memory must be a positive size, a percentage above 0% through 100% or auto";

impl AskedLimits {
    pub fn validate(&self) -> Result<(), &'static str> {
        for (amount, forms) in [(self.cpu, CPU_FORMS), (self.memory, MEMORY_FORMS)] {
            match amount {
                Some(Amount::Exact(n)) if !n.is_finite() || n <= 0.0 => return Err(forms),
                Some(Amount::Percent(n)) if !(n > 0.0 && n <= 1.0) => return Err(forms),
                _ => {}
            }
        }
        if let Some(Amount::Exact(bytes)) = self.memory
            && (bytes.fract() != 0.0 || bytes >= 18_446_744_073_709_551_616.0)
        {
            return Err(MEMORY_FORMS);
        }
        Ok(())
    }
}

fn cpu_amount<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Amount>, D::Error> {
    let cpu = amount(d, None, CPU_FORMS)?;
    AskedLimits { cpu, memory: None }
        .validate()
        .map_err(de::Error::custom)?;
    Ok(cpu)
}

fn memory_amount<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Amount>, D::Error> {
    let memory = amount(d, Some(wire_size), MEMORY_FORMS)?;
    AskedLimits { cpu: None, memory }
        .validate()
        .map_err(de::Error::custom)?;
    Ok(memory)
}

fn amount<'de, D: Deserializer<'de>>(
    d: D,
    size: Option<fn(&str) -> Option<f64>>,
    forms: &str,
) -> Result<Option<Amount>, D::Error> {
    let Some(value) = Option::<serde_json::Value>::deserialize(d)? else {
        return Ok(None);
    };
    let parsed = match value.as_str() {
        Some("auto") => Some(Amount::Auto),
        Some(s) if s.ends_with('%') => s
            .strip_suffix('%')
            .unwrap_or(s)
            .trim()
            .parse::<f64>()
            .ok()
            .map(|n| Amount::Percent(n / 100.0)),
        Some(s) => size.and_then(|parse| parse(s)).map(Amount::Exact),
        None => value.as_f64().map(Amount::Exact),
    };
    parsed.map(Some).ok_or_else(|| de::Error::custom(forms))
}

fn wire_size(s: &str) -> Option<f64> {
    let s = s.trim();
    let boundary = s
        .find(|c: char| !c.is_ascii_digit() && c != '.')
        .unwrap_or(s.len());
    let (number, suffix) = s.split_at(boundary);
    if number.starts_with('.') || number.ends_with('.') {
        return None;
    }
    let power = match suffix.trim() {
        "" if !number.contains('.') => 0,
        "K" | "KiB" => 1,
        "M" | "MiB" => 2,
        "G" | "GiB" => 3,
        "T" | "TiB" => 4,
        _ => return None,
    };
    Some((number.parse::<f64>().ok()? * 1024_f64.powi(power)).floor())
}

/// What travels beside a [`Request`]. `Request` itself is frozen: the ledger stores it whole,
/// and an installed daemon cannot replay a row with a field it does not know.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RequestOptions {
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub caller_env: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub follow: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rejoin_ms: Option<u64>,
    /// The job that the submitting client runs inside.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_job: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limits: Option<AskedLimits>,
}

impl RequestOptions {
    /// The wire names of the options that are set.
    pub fn set_names(&self) -> Vec<String> {
        match serde_json::to_value(self) {
            Ok(serde_json::Value::Object(fields)) => {
                fields.into_iter().map(|(name, _)| name).collect()
            }
            _ => unreachable!("options serialize to a JSON object"),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct RequestFrame {
    pub message: Message,
    pub options: RequestOptions,
}

/// The daemon's `server` object in `hello`; a daemon that sends none has every field unset.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[allow(clippy::struct_excessive_bools)]
pub struct ServerFacts {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state_dir: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub status_pages: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub maintenance: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub why_pages: bool,
    /// `why_page` also takes a submission token as its `id`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub why_tokens: bool,
}

impl ServerFacts {
    fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

impl Request {
    pub fn submission_token(&self) -> Option<&str> {
        match self {
            Self::SubmitRun {
                submission_token, ..
            }
            | Self::SubmitGate {
                submission_token, ..
            }
            | Self::SerialProve {
                submission_token, ..
            }
            | Self::SubmitRepro {
                submission_token, ..
            } => submission_token.as_deref(),
            _ => None,
        }
    }

    pub fn submission_fingerprint(&self) -> Option<String> {
        self.fingerprint_with(&RequestOptions::default())
    }

    /// Only options that change what runs enter the hash, so that a client may rejoin with a
    /// different `follow`, `rejoin_ms` or `reason`.
    pub fn fingerprint_with(&self, options: &RequestOptions) -> Option<String> {
        self.submission_token()?;
        let mut bytes = serde_json::to_vec(self).expect("submission fields serialize to JSON");
        let what_runs = RequestOptions {
            caller_env: options.caller_env.clone(),
            limits: options
                .limits
                .filter(|limits| *limits != AskedLimits::default()),
            ..RequestOptions::default()
        };
        if what_runs != RequestOptions::default() {
            serde_json::to_writer(&mut bytes, &what_runs).expect("options serialize to JSON");
        }
        Some(blake3::hash(&bytes).to_hex().to_string())
    }

    pub fn validate(&self) -> Result<(), &'static str> {
        let token = match self {
            Self::AttachSubmission {
                submission_token, ..
            }
            | Self::CancelSubmission {
                submission_token, ..
            } => Some(submission_token.as_str()),
            _ => self.submission_token(),
        };
        if let Some(token) = token
            && (token.is_empty()
                || token.len() > 128
                || !token
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"-_".contains(&c)))
        {
            return Err("invalid submission token");
        }
        match self {
            Self::SubmitRun { threads, .. } if threads.min == 0 || threads.min > threads.max => {
                Err("thread range requires 1 <= min <= max")
            }
            Self::ProfileUse { for_ms, until, .. } | Self::HoldStarts { for_ms, until }
                if for_ms.is_some() && until.is_some() =>
            {
                Err("for_ms and until are mutually exclusive")
            }
            Self::HoldThreads { for_ms, until, .. } if for_ms.is_some() == until.is_some() => {
                Err("hold_threads requires exactly one of for_ms and until")
            }
            Self::Log { max_bytes, .. } if *max_bytes > MAX_LOG_BYTES => {
                Err("max_bytes exceeds the log read limit")
            }
            Self::StatusPage { limit, .. } if !(1..=MAX_STATUS_PAGE).contains(limit) => {
                Err("status_page takes a limit of 1 to 200")
            }
            Self::WhyPage { limit, .. } if !(1..=MAX_STATUS_PAGE).contains(limit) => {
                Err("why_page takes a limit of 1 to 200")
            }
            Self::Maintenance {
                action: MaintenanceAction::Block | MaintenanceAction::Open,
                owner,
                ..
            } if check_reason(owner).is_err() => {
                Err("a maintenance owner is 1 to 200 characters without control characters")
            }
            Self::Maintenance {
                for_ms: Some(for_ms),
                ..
            } if !(1..=MAX_BLOCK_MS).contains(for_ms) => {
                Err("a maintenance block lasts 1 ms to 20 minutes")
            }
            Self::Maintenance {
                reason: Some(reason),
                ..
            } => check_reason(reason),
            _ => Ok(()),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Threads {
    pub min: u32,
    pub max: u32,
}

pub fn is_write(message: &Message) -> bool {
    matches!(
        message,
        Message::Request(
            Request::SubmitRun { .. }
                | Request::SubmitGate { .. }
                | Request::CancelSubmission { .. }
                | Request::Cancel { .. }
                | Request::ProfileUse { .. }
                | Request::HoldStarts { .. }
                | Request::ReleaseStarts { .. }
                | Request::HoldThreads { .. }
                | Request::ReleaseThreads { .. }
                | Request::Limit { .. }
                | Request::SerialAdd { .. }
                | Request::SerialRemove { .. }
                | Request::SerialDismiss { .. }
                | Request::SerialProve { .. }
                | Request::SubmitRepro { .. }
                | Request::ConfigSet { .. }
                | Request::DashboardToken { .. }
                | Request::Maintenance {
                    action: MaintenanceAction::Block | MaintenanceAction::Open,
                    ..
                }
        )
    )
}

pub fn remote_allowed(message: &Message) -> bool {
    let Message::Request(request) = message else {
        return false;
    };
    match request {
        Request::Hello { .. }
        | Request::SubmitRun { .. }
        | Request::SubmitGate { .. }
        | Request::SubmitRepro { .. }
        | Request::SerialProve {
            submission_token: Some(_),
            ..
        }
        | Request::AttachSubmission { .. }
        | Request::CancelSubmission { .. }
        | Request::Attach { .. }
        | Request::DashboardToken { .. }
        | Request::Maintenance { .. } => false,
        Request::ConfigSet { key, .. } => {
            let table = key.split('.').next().unwrap_or_default().trim();
            // Restrict the first component to an unambiguous bare TOML key before authorizing edits.
            !table.is_empty()
                && table != "dashboard"
                && table
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"_-".contains(&byte))
        }
        Request::Cancel { .. }
        | Request::Status { .. }
        | Request::Queue { .. }
        | Request::Why { .. }
        | Request::Doctor { .. }
        | Request::ProfileList { .. }
        | Request::ProfileUse { .. }
        | Request::HoldStarts { .. }
        | Request::ReleaseStarts { .. }
        | Request::HoldThreads { .. }
        | Request::ReleaseThreads { .. }
        | Request::Limit { .. }
        | Request::SerialList { .. }
        | Request::SerialAdd { .. }
        | Request::SerialRemove { .. }
        | Request::SerialDismiss { .. }
        | Request::SerialProve { .. }
        | Request::GateDetail { .. }
        | Request::Log { .. }
        | Request::History { .. }
        | Request::StatusPage { .. }
        | Request::WhyPage { .. } => true,
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Response {
    Hello {
        proto: u32,
        min_proto: u32,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        submission_tokens: bool,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        submission_fingerprints: bool,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        repro_env_guard: bool,
        server_version: String,
        pid: u32,
        #[serde(default, skip_serializing_if = "ServerFacts::is_empty")]
        server: ServerFacts,
    },
    Accepted {
        id: String,
        state: AcceptedState,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        run: bool,
    },
    Status(Box<StatusDoc>),
    Queue {
        entries: Vec<QueueEntry>,
    },
    Why {
        id: String,
        waits: Vec<WaitRecord>,
        /// Set once the run or gate has finished.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        finish: Option<Box<Finish>>,
        /// Set when the time to read the stored waits ran out, so that some are missing.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        waits_cut: bool,
    },
    StatusPage {
        section: StatusSection,
        rows: Vec<serde_json::Value>,
        /// The `after` of the next page; none on the last.
        next: Option<String>,
    },
    WhyPage {
        id: String,
        /// Older daemons send none, and they do not serve the log of a run either.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        state: Option<AcceptedState>,
        waits: Vec<WaitRecord>,
        /// On the first page of a finished run or gate only.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        finish: Option<Box<Finish>>,
        /// Pass as `after` for the records that follow; none on the last page.
        next: Option<String>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        waits_cut: bool,
    },
    Doctor(DoctorDoc),
    Profiles(ProfilesDoc),
    Applied {
        op: String,
        detail: String,
    },
    Serial(SerialDoc),
    Token {
        token: String,
    },
    GateDetail(Box<GateDetail>),
    Log(LogChunk),
    History(Box<HistoryDoc>),
    Error {
        code: String,
        message: String,
    },
    Queued {
        id: String,
        position: u32,
        of: u32,
        reason: String,
        detail: String,
    },
    Started {
        id: String,
        job: String,
        pid: u32,
    },
    /// Comes with read-only descriptors for the run's log and index, and with a connection to its
    /// input when `input` is true. The input can come later, in another one of these.
    Output {
        id: String,
        job: String,
        input: bool,
    },
    /// Some of the run's output could not be stored and is in neither its log nor its index.
    OutputLost {
        id: String,
        job: String,
    },
    Shard {
        id: String,
        step: String,
        shard: u32,
        of: u32,
        state: ShardState,
        units: Vec<String>,
        log: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        duration_ms: Option<u64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        exit_code: Option<i32>,
        #[serde(skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    Preempted {
        id: String,
        reason: String,
    },
    RunFinished {
        id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
        outcome: Outcome,
        exit_code: i32,
        waited_ms: u64,
        wall_ms: u64,
        peak_bytes: u64,
    },
    GateFinished {
        id: String,
        result: Box<GateResult>,
    },
    #[serde(untagged)]
    GateFinishedSummary(GateFinishedSummary),
}

impl Response {
    pub fn ends_follow(&self) -> bool {
        matches!(
            self,
            Self::RunFinished { .. }
                | Self::GateFinished { .. }
                | Self::GateFinishedSummary(_)
                | Self::Error { .. }
        )
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename = "gate_finished")]
pub struct GateFinishedSummary {
    pub id: String,
    pub result: TruncatedGateResult,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct TruncatedGateResult {
    #[serde(flatten)]
    pub summary: Box<GateResult>,
    pub ledger_record: LedgerRecordRef,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct LedgerRecordRef {
    pub path: String,
    pub id: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Passed,
    Failed,
    Queued,
    Preempted,
    ResourceInterrupted,
    Cancelled,
    Deadline,
    Skipped,
    Error,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AcceptedState {
    Queued,
    Running,
    Ready,
    Finished,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ShardState {
    Queued,
    Provisioning,
    Running,
    Passed,
    Failed,
    Interrupted,
    Retrying,
    Guard,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GateState {
    Queued,
    Running,
    Finished,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StepState {
    Waiting,
    Running,
    Passed,
    Failed,
    Skipped,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobKind {
    Run,
    Shard,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WaitEvent {
    Wait,
    Admit,
    Leave,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    Error,
    Warning,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EnforcementState {
    Advisory,
    Cgroup,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryMode {
    Shadow,
    Enforce,
}

impl MemoryMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Shadow => "shadow",
            Self::Enforce => "enforce",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PressureState {
    Open,
    Paused,
    Stopping,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProfileSource {
    Default,
    Set,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum NewWork {
    Start,
    HoldHeavy,
    HoldAll,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Priority {
    Low,
    Normal,
    High,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Guard {
    Write,
    Report,
    Off,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NeedKind {
    Threads,
    Resource,
    Profile,
    Hold,
    GateLimit,
    Memory,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename = "run_result")]
pub struct RunResult {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub proto: u32,
    pub id: String,
    pub outcome: Outcome,
    pub exit_code: i32,
    pub waited_ms: u64,
    pub wall_ms: u64,
    pub peak_bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub used: Option<UseSummary>,
}

/// What a run, a shard or a whole gate used of the machine.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct UseSummary {
    pub cpu_seconds: f64,
    /// The most CPUs in use over one measuring window.
    pub cpu_peak: f64,
    /// The CPU limit it ran under, when its step or its request stated one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_limit: Option<f64>,
    /// In bytes.
    pub memory_peak: u64,
    pub waited_ms: u64,
}

/// JSON has no NaN, and the daemon divides only by spans above zero.
impl Eq for UseSummary {}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename = "gate_result")]
pub struct GateResult {
    pub proto: u32,
    pub id: String,
    pub repo: String,
    pub gate: String,
    pub outcome: Outcome,
    pub exit_code: i32,
    pub submitted_at: String,
    pub finished_at: String,
    pub wall_ms: u64,
    pub waited_ms: u64,
    pub steps: Vec<StepResult>,
    pub serial_proposals: Vec<SerialProposal>,
    pub serial_written: bool,
    pub lint: Vec<LintFinding>,
    pub resource_interruptions: Vec<ResourceInterruption>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct StepResult {
    pub step: String,
    pub outcome: Outcome,
    pub needs: Vec<String>,
    pub wall_ms: u64,
    pub shards: Vec<ShardResult>,
    pub guard: Vec<GuardResult>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub guard_skips: Vec<GuardSkip>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct GuardSkip {
    pub shard: u32,
    /// How many units the reason applies to.
    pub units: u32,
    pub reason: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ShardResult {
    pub shard: u32,
    pub of: u32,
    pub serial: bool,
    pub units: Vec<String>,
    pub threads: u32,
    pub attempts: u32,
    pub outcome: Outcome,
    pub exit_code: Option<i32>,
    pub duration_ms: u64,
    pub log: String,
    pub peak_bytes: u64,
    pub waits: Vec<ShardWait>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub used: Option<UseSummary>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ShardWait {
    pub reason: String,
    pub ms: u64,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct GuardResult {
    pub unit: String,
    pub failed_in_parallel: bool,
    pub passed_alone: bool,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ResourceInterruption {
    pub step: String,
    pub shard: u32,
    pub kind: String,
    pub detail: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct LintFinding {
    pub path: String,
    pub line: u32,
    pub col: u32,
    pub rule: String,
    pub severity: Severity,
    pub message: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct SerialProposal {
    pub step: String,
    pub unit: String,
    pub reason: String,
    pub evidence: String,
    pub since: String,
    pub note: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PendingProposal {
    pub step: String,
    pub unit: String,
    pub gate: String,
    pub observed_at: String,
    pub failed_in_parallel: bool,
    pub passed_alone: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WaitRecord {
    pub ts: String,
    pub event: WaitEvent,
    pub id: String,
    pub job: String,
    pub kind: JobKind,
    pub repo: Option<String>,
    pub gate: Option<String>,
    pub step: Option<String>,
    pub shard: Option<u32>,
    pub reason: String,
    pub detail: String,
    pub position: u32,
    pub queue_depth: u32,
    pub busy_threads: f64,
    pub threads: u32,
    pub mem_available: u64,
    pub mode: String,
    pub waited_ms: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StatusDoc {
    pub server_version: String,
    pub proto: u32,
    pub mode: String,
    pub enforcement: Enforcement,
    pub memory_model: MemoryMode,
    pub pressure: PressureState,
    pub host: HostStatus,
    pub running: Vec<RunningEntry>,
    pub queued: Vec<QueueEntry>,
    pub conflicts: Vec<ConflictStatus>,
    pub sampled_at: String,
    pub free_threads: u32,
    pub kept_threads: u32,
    pub margin_bytes: u64,
    pub profile: ProfileStatus,
    pub holds: HoldsStatus,
    pub gates: Vec<GateSummary>,
    pub serial: Vec<SerialSummary>,
    /// Everything newer than the fields above goes here, so that builders of this document
    /// do not change with it.
    #[serde(default, skip_serializing_if = "StatusFacts::is_empty")]
    pub facts: StatusFacts,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct StatusFacts {
    /// CPUs used by running jobs over the scheduler's sampling window.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_used: Option<f64>,
    /// Resident bytes counted against the active profile across all running jobs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_used: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_rule: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu: Option<ResourceUse<f64>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory: Option<ResourceUse<u64>>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub running_cpu: BTreeMap<String, f64>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub gate_progress: BTreeMap<String, GateProgress>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<ProfileDoc>,
    /// Plain sentences that `status` prints under its first line.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
    /// Details by job id for the waiting rows included in a status summary page.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub queued_jobs: BTreeMap<String, QueuedJobStatus>,
    /// How long each list is in full, on a status cut short.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub totals: Option<StatusTotals>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub held: Vec<HeldBy>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queued_survives_restart: Option<QueuedSurvivesRestart>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct QueuedJobStatus {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub argv: Vec<String>,
    /// Minimum requested hardware threads.
    pub threads: u32,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct GateProgress {
    pub running: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remaining_ms: Option<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct ResourceUse<T> {
    pub total: T,
    pub usable: T,
    pub limit: T,
    pub reserved: T,
    pub used: T,
    pub used_elsewhere: T,
    pub free_to_start: T,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct QueuedSurvivesRestart {
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct StatusTotals {
    pub running: u32,
    pub queued: u32,
    pub gates: u32,
    pub serial: u32,
}

/// Who holds the starts, or the threads of one purpose.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct HeldBy {
    /// None for the hold on starts.
    pub purpose: Option<String>,
    pub by: String,
}

impl StatusFacts {
    fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

/// How a run, gate or shard ended, as the ledger and the run folder record it.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Finish {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shard: Option<u32>,
    pub outcome: Outcome,
    /// One plain sentence.
    pub cause: String,
    pub exit_code: Option<i32>,
    pub signal: Option<i32>,
    /// None for a gate, whose shards each have one.
    pub log: Option<String>,
    pub run_dir: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub run_dir_gone: bool,
    pub started_at: Option<String>,
    pub ended_at: Option<String>,
    /// None when nothing ran or nothing could be measured.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub used: Option<UseSummary>,
    /// A gate's failed shards, at most 20.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub shards: Vec<Finish>,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub more_shards: u32,
}

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde passes a reference"
)]
fn is_zero(count: &u32) -> bool {
    *count == 0
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Enforcement {
    pub state: EnforcementState,
    pub reason: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct HostStatus {
    pub name: String,
    pub threads: u32,
    pub busy_threads: f64,
    pub mem_total: u64,
    pub mem_available: u64,
    pub mem_used: u64,
    pub psi_mem_some_avg10: Option<f64>,
    pub psi_mem_full_avg10: Option<f64>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct RunningEntry {
    pub id: String,
    pub job: String,
    pub kind: JobKind,
    pub repo: Option<String>,
    pub gate: Option<String>,
    pub step: Option<String>,
    pub shard: Option<u32>,
    pub of: Option<u32>,
    pub threads: u32,
    pub started_at: String,
    pub mem_current: u64,
    pub label: Option<String>,
    pub argv: Vec<String>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct QueueEntry {
    pub position: u32,
    pub id: String,
    pub job: String,
    pub kind: JobKind,
    pub repo: Option<String>,
    pub gate: Option<String>,
    pub step: Option<String>,
    pub shard: Option<u32>,
    pub since: String,
    pub reason: String,
    pub detail: String,
    pub need: Need,
    /// Of a run only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// The program and arguments of a run; empty for a shard.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub command: Vec<String>,
    /// The fewest threads the job starts with, whatever it waits for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub threads: Option<u32>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Need {
    pub kind: NeedKind,
    pub name: Option<String>,
    pub need: Option<u64>,
    pub free: Option<u64>,
    pub total: Option<u64>,
    pub holder: Option<String>,
    pub eta_ms: Option<u64>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ConflictStatus {
    pub name: String,
    pub active: bool,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ProfileStatus {
    pub name: String,
    pub source: ProfileSource,
    pub until: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct HoldsStatus {
    pub starts: Option<StartsHold>,
    pub threads: Vec<ThreadsHold>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct StartsHold {
    pub until: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ThreadsHold {
    pub purpose: String,
    pub threads: u32,
    pub until: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct GateSummary {
    pub id: String,
    pub repo: String,
    pub gate: String,
    pub label: Option<String>,
    pub client: Option<String>,
    pub state: GateState,
    pub submitted_at: String,
    pub started_at: Option<String>,
    pub threads: u32,
    pub limit: Option<u32>,
    pub mem_current: u64,
    pub steps: Vec<StepSummary>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StepSummary {
    pub step: String,
    pub state: StepState,
    pub threads_max: u32,
    pub shards: Vec<ShardSummary>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ShardSummary {
    pub shard: u32,
    pub state: ShardState,
    pub progress: Option<f64>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct SerialSummary {
    pub repo: String,
    pub entries: u32,
    pub proposals: Vec<PendingProposal>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct GateDetail {
    pub id: String,
    pub repo: String,
    pub gate: String,
    pub label: Option<String>,
    pub client: Option<String>,
    pub state: GateState,
    pub outcome: Option<Outcome>,
    pub submitted_at: String,
    pub started_at: Option<String>,
    pub finished_at: Option<String>,
    pub limit: Option<u32>,
    pub seed: u64,
    pub steps: Vec<StepDetail>,
    pub shards: Vec<ShardTimeline>,
    pub lint: Vec<LintFinding>,
    pub proposals: Vec<PendingProposal>,
    pub result: Option<GateResult>,
    /// The mode the gate was submitted with. Absent from daemons that do not report it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub guard: Option<Guard>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct StepDetail {
    pub step: String,
    pub state: StepState,
    pub needs: Vec<String>,
    pub threads_max: u32,
    pub shards_total: u32,
    pub shards_done: u32,
    pub wall_ms: u64,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ShardTimeline {
    pub step: String,
    pub shard: u32,
    pub of: u32,
    pub serial: bool,
    pub guard: bool,
    pub units: Vec<String>,
    pub state: ShardState,
    pub threads: Option<u32>,
    pub attempts: u32,
    pub queued_at: Option<String>,
    pub started_at: Option<String>,
    pub finished_at: Option<String>,
    pub estimate_ms: Option<u64>,
    pub exit_code: Option<i32>,
    pub log: Option<String>,
    pub waits: Vec<ShardWait>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub used: Option<UseSummary>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct LogChunk {
    pub id: String,
    pub step: String,
    pub shard: u32,
    /// Empty when nothing was started that could have written a log.
    pub path: String,
    pub offset: u64,
    /// Invalid UTF-8 is replaced, so its length is not the number of bytes read. That number is
    /// what `size_bytes` leaves after `offset`, at most `max_bytes`.
    pub data: String,
    pub eof: bool,
    pub size_bytes: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct HistoryDoc {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_rule: Option<String>,
    pub from: String,
    pub to: String,
    pub days: u32,
    pub gates: HistoryGates,
    pub hourly: Vec<HourlyUse>,
    pub held_windows: Vec<HeldWindow>,
    pub waiting_per_day: Vec<DailyWait>,
    pub slowest_units: Vec<SlowUnit>,
    pub memory: HistoryMemory,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub refused_calls: Vec<RefusedCall>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub suggested_values: Vec<SuggestedValues>,
}

impl HistoryDoc {
    pub fn memory_rule(&self) -> &str {
        self.memory_rule
            .as_deref()
            .unwrap_or(self.memory.mode.as_str())
    }

    pub fn is_empty(&self) -> bool {
        self.gates.count == 0
            && self.hourly.is_empty()
            && self.held_windows.is_empty()
            && self.waiting_per_day.is_empty()
            && self.slowest_units.is_empty()
            && self.memory.days_recorded == 0
            && self.refused_calls.is_empty()
            && self.suggested_values.is_empty()
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct RefusedCall {
    pub op: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    pub client: String,
    pub result: String,
    pub count: u64,
    pub first: String,
    pub last: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct SuggestedValues {
    pub repo: String,
    pub step: String,
    pub runs: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub missing: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub lines: Vec<String>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct HistoryGates {
    pub count: u64,
    pub wall_ms: u64,
    pub one_at_a_time_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct HourlyUse {
    pub hour: String,
    pub threads: u32,
    pub busy_avg: f64,
    pub held_avg: f64,
    /// Time a thread was idle and allowed while a request waited only for a thread. Absent when
    /// no row in the hour recorded it, which is not the same as zero.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle_waiting_ms: Option<u64>,
    /// The same time summed over each idle thread.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle_waiting_thread_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub missed_starts: Option<BTreeMap<String, u64>>,
    /// The three figures above, counted from the threads idle between two samples.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub corrected: Option<IdleWaiting>,
}

/// Idle time while requests waited, counted from the threads idle between two samples. The figures
/// beside it are counted from an average over the last window, in which a job that has ended still
/// counts and one that has just started hardly does.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct IdleWaiting {
    pub idle_waiting_ms: u64,
    pub idle_waiting_thread_ms: u64,
    pub missed_starts: BTreeMap<String, u64>,
}

impl IdleWaiting {
    pub fn missed_ms(&self) -> u64 {
        self.missed_starts
            .values()
            .copied()
            .fold(0, u64::saturating_add)
    }
}

impl HourlyUse {
    pub fn missed_start_totals(&self) -> Option<(u64, Option<&str>)> {
        let reasons = self.missed_starts.as_ref()?;
        let total = reasons.values().copied().fold(0, u64::saturating_add);
        let top = reasons
            .iter()
            .filter(|&(_, &ms)| ms > 0)
            .max_by_key(|&(reason, ms)| (ms, std::cmp::Reverse(reason)))
            .map(|(reason, _)| match reason.as_str() {
                "cpu" => "cpu",
                "memory" => "memory",
                "start_burst" => "pace",
                "pressure" => "memory pressure",
                other => other,
            });
        Some((total, top))
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct HeldWindow {
    pub purpose: String,
    pub threads: u32,
    pub from: String,
    pub to: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct DailyWait {
    pub day: String,
    pub waited_ms: u64,
    pub by_reason: BTreeMap<String, u64>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct SlowUnit {
    pub repo: String,
    pub step: String,
    pub unit: String,
    pub median_ms: u64,
    pub runs: u64,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct HistoryMemory {
    pub mode: MemoryMode,
    pub days_recorded: u32,
    pub days_required: u32,
    /// Carried out, as are `waited_starts` and `stops`.
    pub paused_starts: u64,
    pub waited_starts: u64,
    pub stops: Vec<MemoryStop>,
    /// Pauses that shadow mode recorded and did not carry out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shadow_paused_starts: Option<u64>,
    /// Jobs that shadow mode would have made wait.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shadow_waited_starts: Option<u64>,
    /// Jobs that shadow mode would have stopped.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shadow_stops: Option<u64>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct MemoryStop {
    pub ts: String,
    pub repo: Option<String>,
    pub step: Option<String>,
    pub job: String,
    pub bytes: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ProfilesDoc {
    pub active: ActiveProfileDoc,
    pub default: String,
    pub profiles: Vec<ProfileDoc>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ActiveProfileDoc {
    pub name: String,
    pub source: ProfileSource,
    pub until: Option<String>,
    pub set_at: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ProfileDoc {
    #[serde(default)]
    pub cpu: f64,
    #[serde(default)]
    pub memory_bytes: u64,
    #[serde(default)]
    pub keep_free_cpu: u32,
    #[serde(default)]
    pub built_in: bool,
    #[serde(default)]
    pub enforced: bool,
    pub name: String,
    pub builtin: bool,
    pub keep_cpus: String,
    pub max_threads: u32,
    pub margin_bytes: u64,
    pub new_work: NewWork,
    pub priority: BTreeMap<String, Priority>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct SerialDoc {
    pub repo: String,
    pub entries: Vec<SerialProposal>,
    pub proposals: Vec<PendingProposal>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct DoctorDoc {
    pub checks: Vec<DoctorCheck>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct DoctorCheck {
    pub name: String,
    pub ok: bool,
    pub detail: String,
}

#[cfg(test)]
mod tests {
    use super::StatusFacts;
    use serde_json::json;

    #[test]
    fn measured_use_is_optional_for_older_daemons_and_clients() {
        #[derive(serde::Deserialize)]
        struct OlderFacts {
            memory_rule: String,
        }

        let old = json!({"memory_rule": "hold"});
        let mut facts: StatusFacts = serde_json::from_value(old.clone()).unwrap();
        assert_eq!(facts.cpu_used, None);
        assert_eq!(facts.memory_used, None);
        assert_eq!(serde_json::to_value(&facts).unwrap(), old);

        facts.cpu_used = Some(0.5);
        facts.memory_used = Some(0);
        let sent = serde_json::to_value(&facts).unwrap();
        assert_eq!(
            sent,
            json!({"memory_rule": "hold", "cpu_used": 0.5, "memory_used": 0})
        );
        assert_eq!(
            serde_json::from_value::<StatusFacts>(sent.clone()).unwrap(),
            facts
        );
        assert_eq!(
            serde_json::from_value::<OlderFacts>(sent)
                .unwrap()
                .memory_rule,
            "hold"
        );
    }
}
