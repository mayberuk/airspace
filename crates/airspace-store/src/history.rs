use std::collections::hash_map::Entry;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read};
use std::ops::ControlFlow;
use std::path::Path;
use std::time::Instant;

use airspace_model::{JobId, JobSpec, format_size, parse_size};
use airspace_proto::{
    DailyWait, GateResult, HeldWindow, HistoryDoc, HistoryGates, HistoryMemory, HourlyUse,
    IdleWaiting, MemoryMode, MemoryStop, RefusedCall, SlowUnit, SuggestedValues, UseSummary,
    WaitEvent,
};
use jiff::{SignedDuration, Timestamp};
use rustix::fs::{Mode, OFlags, open};
use serde::{Deserialize, de::DeserializeOwned};

use crate::ledger::{APPLIED, LEDGER, visit_history_records};
use crate::{LedgerRecord, RequestResult, StoreError};

const HOUR_NS: i128 = 3_600_000_000_000;
const MEMORY_DAYS_REQUIRED: u32 = 7;

pub fn summarise(state_dir: &Path, days: u32, now: Timestamp) -> Result<HistoryDoc, StoreError> {
    summarise_before(state_dir, days, now, None)
}

pub fn summarise_before(
    state_dir: &Path,
    days: u32,
    now: Timestamp,
    deadline: Option<Instant>,
) -> Result<HistoryDoc, StoreError> {
    let out_of_time = || deadline.is_some_and(|limit| Instant::now() >= limit);
    let scan = Scan::new(&out_of_time);
    let from = now
        .checked_sub(SignedDuration::from_secs(i64::from(days) * 86_400))
        .unwrap_or(Timestamp::MIN);
    let period = from..now;

    let mut summary = LedgerSummary::default();
    visit_ledger(scan, state_dir, |file, record| {
        summary.observe(file, record, &period);
    })?;
    let suggested_values = summary.suggestions(scan, state_dir)?;
    let holds = gather_holds(summary.hold_events, &period);

    let mut hours = BTreeMap::<i128, Hour>::new();
    visit_rows::<Utilisation>(scan, state_dir, "utilisation.jsonl", |row| {
        if period.contains(&row.ts) {
            let hour = hours
                .entry(row.ts.as_nanosecond().div_euclid(HOUR_NS))
                .or_default();
            hour.add(&row);
        }
    })?;
    let hourly = hours
        .into_iter()
        .map(|(bucket, hour)| hour.finish(bucket, &holds, &period))
        .collect();

    let mut waits = BTreeMap::<String, DailyWait>::new();
    visit_rows::<Wait>(scan, state_dir, "waits.jsonl", |row| {
        if period.contains(&row.ts)
            && matches!(row.event, WaitEvent::Admit | WaitEvent::Leave)
            && let Some(ms) = row.waited_ms
        {
            let day = utc_day(row.ts);
            let total = waits.entry(day.clone()).or_insert_with(|| DailyWait {
                day,
                waited_ms: 0,
                by_reason: BTreeMap::new(),
            });
            total.waited_ms = total.waited_ms.saturating_add(ms);
            let reason = total.by_reason.entry(row.reason).or_default();
            *reason = reason.saturating_add(ms);
        }
    })?;

    let (memory, memory_rule) = memory_history(scan, state_dir, &period)?;
    Ok(HistoryDoc {
        memory_rule,
        from: from.to_string(),
        to: now.to_string(),
        days,
        gates: summary.gates,
        hourly,
        held_windows: holds.into_iter().map(Hold::into_doc).collect(),
        waiting_per_day: waits.into_values().collect(),
        slowest_units: slowest_units(summary.unit_samples),
        refused_calls: refusals(summary.refused),
        suggested_values,
        memory,
    })
}

fn utc_day(ts: Timestamp) -> String {
    ts.strftime("%Y-%m-%d").to_string()
}

/// A read of stored files that fails with [`io::ErrorKind::TimedOut`] once its time is up.
#[derive(Clone, Copy)]
pub struct Scan<'a> {
    out_of_time: &'a dyn Fn() -> bool,
}

impl<'a> Scan<'a> {
    pub fn new(out_of_time: &'a dyn Fn() -> bool) -> Self {
        Self { out_of_time }
    }

    fn check(self) -> io::Result<()> {
        if (self.out_of_time)() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "history scan timed out",
            ));
        }
        Ok(())
    }

    fn open(self, path: &Path) -> io::Result<Option<ScanFile<'a>>> {
        self.check()?;
        let file = match open(
            path,
            OFlags::RDONLY | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        ) {
            Ok(fd) => File::from(fd),
            Err(rustix::io::Errno::NOENT) => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        let metadata = file.metadata()?;
        if !metadata.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "history source must be a regular file",
            ));
        }
        Ok(Some(ScanFile {
            file: file.take(metadata.len()),
            scan: self,
            identity: identity(&metadata),
        }))
    }
}

struct ScanFile<'a> {
    file: io::Take<File>,
    scan: Scan<'a>,
    identity: (u64, u64),
}

impl Read for ScanFile<'_> {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        self.scan.check()?;
        let read = self.file.read(bytes)?;
        self.scan.check()?;
        Ok(read)
    }
}

fn identity(metadata: &fs::Metadata) -> (u64, u64) {
    use std::os::unix::fs::MetadataExt as _;
    (metadata.dev(), metadata.ino())
}

/// Visits the rows of a log and its older half, oldest first, until `visit` breaks. Only the lines
/// that `wanted` accepts are parsed, and those that do not parse are skipped.
pub fn visit_logs<T: DeserializeOwned>(
    scan: Scan<'_>,
    state: &Path,
    name: &str,
    mut wanted: impl FnMut(&[u8]) -> bool,
    mut visit: impl FnMut(T) -> ControlFlow<()>,
) -> Result<(), StoreError> {
    for path in [state.join(format!("{name}.1")), state.join(name)] {
        let Some(file) = scan.open(&path)? else {
            continue;
        };
        let mut reader = BufReader::new(file);
        let mut bytes = Vec::new();
        while reader.read_until(b'\n', &mut bytes)? > 0 {
            scan.check()?;
            if wanted(&bytes)
                && let Ok(row) = serde_json::from_slice(&bytes)
                && visit(row).is_break()
            {
                return Ok(());
            }
            bytes.clear();
        }
    }
    Ok(())
}

fn visit_rows<T: DeserializeOwned>(
    scan: Scan<'_>,
    state: &Path,
    name: &str,
    mut visit: impl FnMut(T),
) -> Result<(), StoreError> {
    visit_logs(
        scan,
        state,
        name,
        |_| true,
        |row| {
            visit(row);
            ControlFlow::Continue(())
        },
    )
}

/// Visits the archives, oldest first, and then the live file, with the place of each file in that
/// order.
fn visit_ledger(
    scan: Scan<'_>,
    state: &Path,
    mut visit: impl FnMut(usize, LedgerRecord),
) -> Result<(), StoreError> {
    // Rotation links the old active ledger before replacing it. Open the active file
    // first so a rotation cannot hide records between listing and opening.
    let active = scan.open(&state.join(LEDGER))?;
    let contents = match fs::read_dir(state) {
        Ok(contents) => contents,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    let mut archives = Vec::new();
    for entry in contents {
        scan.check()?;
        let entry = entry?;
        let name = entry.file_name();
        if let Some(name) = name.to_str()
            && name != LEDGER
            && name.starts_with("ledger.")
            && Path::new(name)
                .extension()
                .is_some_and(|ext| ext == "jsonl")
        {
            archives.push(entry.path());
        }
    }
    archives.sort_unstable();
    let mut files = 0;
    for path in std::iter::once(state.join("ledger.jsonl.1")).chain(archives) {
        if let Some(file) = scan.open(&path)?
            && active
                .as_ref()
                .is_none_or(|active| active.identity != file.identity)
        {
            visit_history_records(file, |record| visit(files, record))?;
            files += 1;
        }
    }
    if let Some(file) = active {
        visit_history_records(file, |record| visit(files, record))?;
    }
    Ok(())
}

type Period = std::ops::Range<Timestamp>;
type UnitSamples = BTreeMap<(String, String, String), Vec<u64>>;
type StepRuns = BTreeMap<(String, String), Vec<StepRun>>;

#[derive(Clone, Eq, Hash, Ord, PartialEq, PartialOrd)]
struct RefusalKey {
    op: String,
    target: Option<String>,
    client: String,
    result: String,
}

struct StepRun {
    ended: Timestamp,
    id: String,
    peak_bytes: u64,
}

#[derive(Default)]
struct JobUse {
    started: bool,
    oom_caps: u64,
    latest_oom: bool,
    finished: Option<Timestamp>,
}

#[derive(Deserialize)]
struct LaunchCap {
    cap: Option<u64>,
    ceiling: Option<u64>,
}

struct LedgerSummary {
    gates: HistoryGates,
    /// The gates counted so far, by id and end, and whether their steps are counted too: a
    /// compacted ledger keeps a gate without them.
    seen_gates: HashMap<(String, Timestamp), bool>,
    hold_events: Vec<HoldEvent>,
    seen_holds: HashMap<HoldEvent, Seen>,
    unit_samples: UnitSamples,
    steps: StepRuns,
    jobs: HashMap<JobId, Box<JobSpec>>,
    usage: HashMap<JobId, JobUse>,
    refused: BTreeMap<RefusalKey, (u64, Timestamp, Timestamp)>,
    seen_refused: HashMap<(RefusalKey, Timestamp), Seen>,
}

impl Default for LedgerSummary {
    fn default() -> Self {
        Self {
            gates: HistoryGates {
                count: 0,
                wall_ms: 0,
                one_at_a_time_ms: 0,
            },
            seen_gates: HashMap::new(),
            hold_events: Vec::new(),
            seen_holds: HashMap::new(),
            unit_samples: BTreeMap::new(),
            steps: BTreeMap::new(),
            jobs: HashMap::new(),
            usage: HashMap::new(),
            refused: BTreeMap::new(),
            seen_refused: HashMap::new(),
        }
    }
}

/// How often an event was met. One file can hold equal events that all count, and a compacted ledger
/// repeats events of its archive.
#[derive(Default)]
struct Seen {
    file: usize,
    in_file: usize,
    in_one_earlier_file: usize,
}

impl Seen {
    fn is_repeat(&mut self, file: usize) -> bool {
        if self.file != file {
            self.in_one_earlier_file = self.in_one_earlier_file.max(self.in_file);
            self.in_file = 0;
            self.file = file;
        }
        self.in_file += 1;
        self.in_file <= self.in_one_earlier_file
    }
}

impl LedgerSummary {
    fn observe(&mut self, file: usize, record: LedgerRecord, period: &Period) {
        let event = match record {
            LedgerRecord::RequestFinished {
                ts,
                result: RequestResult::Gate(gate),
            } if period.contains(&ts) => {
                self.add_gate(ts, gate);
                return;
            }
            LedgerRecord::Control {
                ts,
                op,
                caller,
                target,
                client,
                result: Some(result),
                ..
            } if period.contains(&ts) && result != APPLIED => {
                let key = RefusalKey {
                    op,
                    target,
                    client: client.unwrap_or(caller),
                    result,
                };
                let seen = self.seen_refused.entry((key.clone(), ts)).or_default();
                if !seen.is_repeat(file) {
                    let (count, first, last) = self.refused.entry(key).or_insert((0, ts, ts));
                    *count += 1;
                    *first = (*first).min(ts);
                    *last = (*last).max(ts);
                }
                return;
            }
            LedgerRecord::JobQueued { job, .. } if job.step.is_some() => {
                self.jobs.insert(job.id.clone(), job);
                return;
            }
            LedgerRecord::JobStarted { job, ts, .. } if ts < period.end => {
                if self.jobs.contains_key(&job) {
                    self.usage.entry(job).or_default().started = true;
                }
                return;
            }
            LedgerRecord::JobFinished {
                job, ts, reason, ..
            } if period.contains(&ts) => {
                if let Some(usage) = self.usage.get_mut(&job) {
                    let reason = reason
                        .as_deref()
                        .and_then(|reason| reason.strip_prefix("memory_cap:"));
                    if let Some(cap) = reason.and_then(memory_cap_in_reason) {
                        usage.oom_caps = usage.oom_caps.max(cap);
                    }
                    if usage.finished.is_none_or(|previous| ts >= previous) {
                        usage.finished = Some(ts);
                        usage.latest_oom = reason.is_some();
                    }
                }
                return;
            }
            LedgerRecord::HoldSet {
                ts,
                purpose,
                threads,
                until,
            } if ts < period.end => HoldEvent {
                ts,
                purpose,
                change: HoldChange::Set { threads, until },
            },
            LedgerRecord::HoldReleased { ts, purpose } if ts < period.end => HoldEvent {
                ts,
                purpose,
                change: HoldChange::Release,
            },
            _ => return,
        };
        let seen = self.seen_holds.entry(event.clone()).or_default();
        if !seen.is_repeat(file) {
            self.hold_events.push(event);
        }
    }

    fn add_gate(&mut self, ended: Timestamp, gate: GateResult) {
        let has_steps = !gate.steps.is_empty();
        match self.seen_gates.entry((gate.id.clone(), ended)) {
            Entry::Vacant(entry) => {
                entry.insert(has_steps);
                self.gates.count += 1;
                self.gates.wall_ms = self.gates.wall_ms.saturating_add(gate.wall_ms);
            }
            Entry::Occupied(mut entry) => {
                if entry.insert(*entry.get() || has_steps) {
                    return;
                }
            }
        }
        for step in gate.steps {
            if let Some(peak_bytes) = step
                .shards
                .iter()
                .filter(|shard| shard.attempts > 0)
                .map(|shard| shard.peak_bytes)
                .max()
            {
                self.steps
                    .entry((gate.repo.clone(), step.step.clone()))
                    .or_default()
                    .push(StepRun {
                        ended,
                        id: gate.id.clone(),
                        peak_bytes,
                    });
            }
            for shard in step.shards {
                self.gates.one_at_a_time_ms = self
                    .gates
                    .one_at_a_time_ms
                    .saturating_add(shard.duration_ms);
                if !shard.units.is_empty() {
                    let per_unit = shard.duration_ms / shard.units.len() as u64;
                    for unit in shard.units {
                        self.unit_samples
                            .entry((gate.repo.clone(), step.step.clone(), unit))
                            .or_default()
                            .push(per_unit);
                    }
                }
            }
        }
    }
}

type MeasuredJobs<'a> = HashMap<(&'a str, &'a str), Vec<(&'a JobSpec, &'a JobUse)>>;

impl LedgerSummary {
    fn suggestions(
        &mut self,
        scan: Scan<'_>,
        state: &Path,
    ) -> Result<Vec<SuggestedValues>, StoreError> {
        let mut jobs = MeasuredJobs::new();
        for (id, usage) in &self.usage {
            if !usage.started || usage.finished.is_none() {
                continue;
            }
            let job = &self.jobs[id];
            if let Some(step) = job.step.as_deref() {
                jobs.entry((job.request.as_str(), step))
                    .or_default()
                    .push((job, usage));
            }
        }
        self.steps
            .iter_mut()
            .map(|((repo, step), runs)| {
                const MIN_RUNS: usize = 10;
                const SAMPLE_RUNS: usize = 100;
                let mut suggestion = SuggestedValues {
                    repo: repo.clone(),
                    step: step.clone(),
                    runs: runs.len() as u64,
                    missing: None,
                    lines: Vec::new(),
                };
                if runs.len() < MIN_RUNS {
                    suggestion.missing = Some((MIN_RUNS - runs.len()) as u64);
                    return Ok(suggestion);
                }

                runs.sort_by_key(|run| run.ended);
                let samples = &runs[runs.len().saturating_sub(SAMPLE_RUNS)..];
                let mut memory = Vec::with_capacity(samples.len());
                let mut cpu = Vec::new();
                for run in samples {
                    scan.check()?;
                    let mut peak = run.peak_bytes;
                    let mut cpu_peak: Option<f64> = None;
                    for &(job, usage) in jobs.get(&(run.id.as_str(), step)).into_iter().flatten() {
                        let Some(dir) = run_folder(state, job) else {
                            continue;
                        };
                        if let Some(used) = read_sample::<UseSummary>(
                            scan,
                            &dir.join(format!("{}.used.json", job.id)),
                        )? && used.cpu_peak.is_finite()
                            && used.cpu_peak > 0.0
                        {
                            cpu_peak =
                                Some(cpu_peak.map_or(used.cpu_peak, |old| old.max(used.cpu_peak)));
                        }
                        let mut cap = usage.oom_caps;
                        if usage.latest_oom
                            && let Some(launch) = read_sample::<LaunchCap>(
                                scan,
                                &dir.join(format!("{}.launch.json", job.id)),
                            )?
                        {
                            cap = cap.max(launch.cap.or(launch.ceiling).unwrap_or_default());
                        }
                        peak = peak.max(cap.saturating_add(cap.div_ceil(4)));
                    }
                    memory.push(peak);
                    cpu.extend(cpu_peak);
                }
                memory.sort_unstable();
                cpu.sort_unstable_by(f64::total_cmp);
                if !cpu.is_empty() {
                    let request = median(&cpu, f64::midpoint);
                    let cpu_literal = serde_json::to_string(&request).expect("finite CPU request");
                    suggestion
                        .lines
                        .push(format!("request.cpu = {cpu_literal}"));
                }
                let request = memory[(95 * memory.len()).div_ceil(100) - 1];
                let limit = memory
                    .last()
                    .copied()
                    .unwrap_or_default()
                    .saturating_mul(2)
                    .max(1);
                suggestion.lines.extend([
                    format!(r#"request.memory = "{}""#, format_size(request)),
                    format!(r#"limit.memory = "{}""#, format_size(limit)),
                ]);
                Ok(suggestion)
            })
            .collect()
    }
}

fn memory_cap_in_reason(reason: &str) -> Option<u64> {
    [
        "reached its limit of ",
        "its limit was ",
        "its ceiling was ",
    ]
    .iter()
    .find_map(|prefix| {
        let (_, size) = reason.split_once(prefix)?;
        let end = size
            .find(|ch: char| !(ch.is_ascii_alphanumeric() || ch == '.'))
            .unwrap_or(size.len());
        size.split_once(' ')
            .and_then(|(number, unit)| {
                let unit = unit.split(|ch: char| !ch.is_ascii_alphabetic()).next()?;
                (!unit.is_empty()).then_some(unit)?;
                parse_size(&format!("{number}{unit}")).ok()
            })
            .or_else(|| parse_size(&size[..end]).ok())
    })
}

fn run_folder(state: &Path, job: &JobSpec) -> Option<std::path::PathBuf> {
    let request = job.request.as_str();
    let id = job.id.as_str();
    let safe = |text| Path::new(text).file_name().is_some_and(|part| part == text);
    (safe(request) && safe(id)).then(|| state.join("runs").join(request))
}

fn read_sample<T: DeserializeOwned>(scan: Scan<'_>, path: &Path) -> Result<Option<T>, StoreError> {
    let Some(file) = scan.open(path)? else {
        return Ok(None);
    };
    let mut bytes = Vec::new();
    file.take(4096).read_to_end(&mut bytes)?;
    Ok(serde_json::from_slice(&bytes).ok())
}

fn refusals(records: BTreeMap<RefusalKey, (u64, Timestamp, Timestamp)>) -> Vec<RefusedCall> {
    let mut rows = records
        .into_iter()
        .map(|(key, (count, first, last))| RefusedCall {
            op: key.op,
            target: key.target,
            client: key.client,
            result: key.result,
            count,
            first: first.to_string(),
            last: last.to_string(),
        })
        .collect::<Vec<_>>();
    rows.sort_by_key(|row| std::cmp::Reverse(row.count));
    rows
}

fn median<T: Copy>(sorted: &[T], midpoint: impl FnOnce(T, T) -> T) -> T {
    let mid = sorted.len() / 2;
    if sorted.len().is_multiple_of(2) {
        midpoint(sorted[mid - 1], sorted[mid])
    } else {
        sorted[mid]
    }
}

fn slowest_units(samples: UnitSamples) -> Vec<SlowUnit> {
    let mut units: Vec<_> = samples
        .into_iter()
        .map(|((repo, step, unit), mut times)| {
            times.sort_unstable();
            let median_ms = median(&times, u64::midpoint);
            SlowUnit {
                repo,
                step,
                unit,
                median_ms,
                runs: times.len() as u64,
            }
        })
        .collect();
    units.sort_by_key(|unit| std::cmp::Reverse(unit.median_ms));
    units.truncate(10);
    units
}

#[derive(Clone, Eq, Hash, PartialEq)]
struct HoldEvent {
    ts: Timestamp,
    purpose: String,
    change: HoldChange,
}

#[derive(Clone, Eq, Hash, PartialEq)]
enum HoldChange {
    Set {
        threads: u32,
        until: Option<Timestamp>,
    },
    Release,
}

struct Hold {
    purpose: String,
    threads: u32,
    from: Timestamp,
    to: Option<Timestamp>,
}

impl Hold {
    fn into_doc(self) -> HeldWindow {
        HeldWindow {
            purpose: self.purpose,
            threads: self.threads,
            from: self.from.to_string(),
            to: self.to.map(|ts| ts.to_string()),
        }
    }
}

fn gather_holds(mut events: Vec<HoldEvent>, period: &Period) -> Vec<Hold> {
    events.sort_by_key(|event| event.ts);
    let mut active = BTreeMap::<String, Hold>::new();
    let mut windows = Vec::new();
    for event in events {
        if let Some(mut previous) = active.remove(&event.purpose) {
            previous.to = Some(previous.to.map_or(event.ts, |end| end.min(event.ts)));
            windows.push(previous);
        }
        if let HoldChange::Set { threads, until } = event.change {
            active.insert(
                event.purpose.clone(),
                Hold {
                    purpose: event.purpose,
                    threads,
                    from: event.ts,
                    to: until,
                },
            );
        }
    }
    windows.extend(active.into_values());
    windows
        .retain(|hold| hold.from.max(period.start) < hold.to.unwrap_or(period.end).min(period.end));
    windows.sort_by(|a, b| (a.from, &a.purpose).cmp(&(b.from, &b.purpose)));
    windows
}

#[derive(Deserialize)]
struct Utilisation {
    ts: Timestamp,
    threads: u32,
    busy_avg: f64,
    idle_waiting_ms: Option<u64>,
    idle_waiting_thread_ms: Option<u64>,
    missed_starts: Option<BTreeMap<String, u64>>,
    corrected: Option<IdleWaiting>,
}

#[derive(Default)]
struct Hour {
    last: Option<(Timestamp, u32)>,
    busy_sum: f64,
    samples: f64,
    /// Milliseconds and thread-milliseconds.
    idle_waiting: Option<(u64, u64)>,
    missed_starts: BTreeMap<String, u64>,
    has_missed_starts: bool,
    corrected: Option<IdleWaiting>,
}

impl Hour {
    fn add(&mut self, row: &Utilisation) {
        if self.last.is_none_or(|(ts, _)| row.ts >= ts) {
            self.last = Some((row.ts, row.threads));
        }
        self.busy_sum += row.busy_avg;
        self.samples += 1.0;
        if let Some((ms, thread_ms)) = row.idle_waiting_ms.zip(row.idle_waiting_thread_ms) {
            let total = self.idle_waiting.get_or_insert_default();
            total.0 = total.0.saturating_add(ms);
            total.1 = total.1.saturating_add(thread_ms);
        }
        if let Some(row) = &row.corrected {
            let total = self.corrected.get_or_insert_default();
            total.idle_waiting_ms = total.idle_waiting_ms.saturating_add(row.idle_waiting_ms);
            total.idle_waiting_thread_ms = total
                .idle_waiting_thread_ms
                .saturating_add(row.idle_waiting_thread_ms);
            add_reasons(&mut total.missed_starts, &row.missed_starts);
        }
        if let Some(reasons) = &row.missed_starts {
            self.has_missed_starts = true;
            add_reasons(&mut self.missed_starts, reasons);
        } else if let Some(ms) = row.idle_waiting_ms.filter(|&ms| ms > 0) {
            let total = self.missed_starts.entry("cpu".into()).or_default();
            *total = total.saturating_add(ms);
        }
    }

    fn finish(self, bucket: i128, holds: &[Hold], period: &Period) -> HourlyUse {
        let (sampled, threads) = self.last.expect("each hour contains a sample");
        let from = (bucket * HOUR_NS).max(period.start.as_nanosecond());
        let to = ((bucket + 1) * HOUR_NS).min(period.end.as_nanosecond());
        let held_seconds: f64 = holds
            .iter()
            .map(|hold| {
                let start = from.max(hold.from.as_nanosecond());
                let end = to.min(hold.to.unwrap_or(period.end).as_nanosecond());
                seconds((end - start).max(0)) * f64::from(hold.threads)
            })
            .sum();
        HourlyUse {
            hour: sampled.strftime("%Y-%m-%dT%H:00:00Z").to_string(),
            threads,
            busy_avg: self.busy_sum / self.samples,
            held_avg: held_seconds / seconds(to - from),
            idle_waiting_ms: self.idle_waiting.map(|(ms, _)| ms),
            idle_waiting_thread_ms: self.idle_waiting.map(|(_, thread_ms)| thread_ms),
            missed_starts: self.has_missed_starts.then_some(self.missed_starts),
            corrected: self.corrected,
        }
    }
}

fn add_reasons(totals: &mut BTreeMap<String, u64>, reasons: &BTreeMap<String, u64>) {
    for (reason, &ms) in reasons {
        let total = totals.entry(reason.clone()).or_default();
        *total = total.saturating_add(ms);
    }
}

fn seconds(nanos: i128) -> f64 {
    SignedDuration::from_nanos(nanos.try_into().expect("interval is at most one hour"))
        .as_secs_f64()
}

#[derive(Deserialize)]
struct Wait {
    ts: Timestamp,
    event: WaitEvent,
    reason: String,
    waited_ms: Option<u64>,
}

#[derive(Deserialize)]
struct Decision {
    ts: Timestamp,
    kind: Option<String>,
    memory_rule: Option<String>,
    would: String,
    enforced: bool,
    job: Option<String>,
    repo: Option<String>,
    step: Option<String>,
    bytes: Option<u64>,
    estimate: Option<u64>,
}

fn memory_history(
    scan: Scan<'_>,
    state: &Path,
    period: &Period,
) -> Result<(HistoryMemory, Option<String>), StoreError> {
    let mut days = BTreeSet::new();
    let mut waited_starts = 0;
    let mut paused_starts = 0;
    let mut stops = Vec::new();
    let mut shadow_paused_starts = 0;
    // A job that shadow mode leaves alone is decided again on later samples, so jobs are counted
    // rather than rows.
    let mut shadow_waited = BTreeSet::new();
    let mut shadow_stopped = BTreeSet::new();
    let mut latest = None;
    let mut memory_rule = None;
    let mut mode = MemoryMode::Shadow;
    visit_rows::<Decision>(scan, state, "decisions.jsonl", |row| {
        if !period.contains(&row.ts) || row.kind.as_deref() == Some("disk") {
            return;
        }
        days.insert(utc_day(row.ts));
        if latest.is_none_or(|ts| row.ts >= ts) {
            latest = Some(row.ts);
            memory_rule = row.memory_rule;
            mode = match memory_rule.as_deref() {
                Some("enforce") => MemoryMode::Enforce,
                None if row.enforced => MemoryMode::Enforce,
                _ => MemoryMode::Shadow,
            };
        }
        match row.would.as_str() {
            "wait" if !row.enforced => shadow_waited.extend(row.job),
            "pause" if !row.enforced => shadow_paused_starts += 1,
            "stop" if !row.enforced => shadow_stopped.extend(row.job),
            "wait" => waited_starts += 1,
            "pause" => paused_starts += 1,
            "stop" => {
                if let Some(job) = row.job {
                    stops.push((
                        row.ts,
                        MemoryStop {
                            ts: row.ts.to_string(),
                            repo: row.repo,
                            step: row.step,
                            job,
                            bytes: row.bytes.or(row.estimate).unwrap_or_default(),
                        },
                    ));
                }
            }
            _ => {}
        }
    })?;
    stops.sort_by_key(|(ts, _)| *ts);
    let memory = HistoryMemory {
        mode,
        days_recorded: days.len().try_into().expect("days fit in u32"),
        days_required: MEMORY_DAYS_REQUIRED,
        paused_starts,
        waited_starts,
        stops: stops.into_iter().map(|(_, stop)| stop).collect(),
        shadow_paused_starts: Some(shadow_paused_starts),
        shadow_waited_starts: Some(shadow_waited.len() as u64),
        shadow_stops: Some(shadow_stopped.len() as u64),
    };
    Ok((memory, memory_rule))
}
