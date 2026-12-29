use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use airspace_model::ClassKey;
use jiff::Timestamp;
use rustix::fs::{CWD, RenameFlags, renameat_with};
use rustix::io::Errno;
use serde::{Deserialize, Serialize};

use crate::{StoreError, private_dir, record_bytes, sync_parent, write_json};

const DEFAULT_HISTORY_RUNS: u32 = 100;

#[derive(Debug, Default, Serialize, Deserialize)]
struct ClassPeaks {
    all: Vec<u64>,
    fingerprints: BTreeMap<u64, Vec<u64>>,
}

type UnitDurations = BTreeMap<String, BTreeMap<String, BTreeMap<String, u64>>>;
type UnitMarks = BTreeMap<String, BTreeMap<String, BTreeSet<String>>>;
type StepUses = BTreeMap<String, BTreeMap<String, StepUse>>;

/// A step that has never kept clearly more than one thread busy may only have had little to do, as a
/// build with nothing to compile, so what its units used does not tell what they will use.
const WIDE_USE: f64 = 1.5;

/// Threads that the jobs of a step kept busy.
#[derive(Debug, Default, Serialize, Deserialize)]
struct StepUse {
    /// The most by any job, over one measuring window.
    widest: f64,
    /// The average of the jobs that ran each unit.
    units: BTreeMap<String, f64>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct StoredTime {
    pub time: Duration,
    /// The unit is to run in a batch of its own.
    pub alone: bool,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Data {
    peaks: BTreeMap<String, BTreeMap<String, ClassPeaks>>,
    unit_ms: UnitDurations,
    // A field of its own, because the previous release reads each time as a bare number.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    alone: UnitMarks,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    cpu_use: StepUses,
}

#[derive(Debug)]
pub struct Estimates {
    path: PathBuf,
    history_runs: usize,
    data: Data,
}

impl Estimates {
    pub fn load(state_dir: &Path) -> Result<Self, StoreError> {
        Self::load_with_history_runs(state_dir, DEFAULT_HISTORY_RUNS)
    }

    pub fn load_with_history_runs(state_dir: &Path, history_runs: u32) -> Result<Self, StoreError> {
        let path = state_dir.join("estimates.json");
        let history_runs = history_runs as usize;
        let mut data: Data = match fs::read(&path) {
            Ok(bytes) => {
                if let Ok(data) = serde_json::from_slice(&bytes) {
                    data
                } else {
                    quarantine(&path)?;
                    Data::default()
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => Data::default(),
            Err(error) => return Err(error.into()),
        };
        for peaks in data.peaks.values_mut().flat_map(BTreeMap::values_mut) {
            retain_newest(&mut peaks.all, history_runs);
            for samples in peaks.fingerprints.values_mut() {
                retain_newest(samples, history_runs);
            }
        }
        Ok(Self {
            path,
            history_runs,
            data,
        })
    }

    pub fn record_peak(&mut self, class: &ClassKey, fingerprint: u64, bytes: u64) {
        if self.history_runs == 0 {
            return;
        }
        let peaks = self
            .data
            .peaks
            .entry(class.repo.clone())
            .or_default()
            .entry(class.tool.clone())
            .or_default();
        peaks.all.push(bytes);
        retain_newest(&mut peaks.all, self.history_runs);
        let samples = peaks.fingerprints.entry(fingerprint).or_default();
        samples.push(bytes);
        retain_newest(samples, self.history_runs);
    }

    pub fn peaks(&self, class: &ClassKey) -> &[u64] {
        self.class_peaks(class)
            .map_or(&[], |peaks| peaks.all.as_slice())
    }

    pub fn fingerprint_peaks(&self, class: &ClassKey, fingerprint: u64) -> &[u64] {
        self.class_peaks(class)
            .and_then(|peaks| peaks.fingerprints.get(&fingerprint))
            .map_or(&[], Vec::as_slice)
    }

    fn class_peaks(&self, class: &ClassKey) -> Option<&ClassPeaks> {
        self.data.peaks.get(&class.repo)?.get(&class.tool)
    }

    pub fn record_unit_duration(&mut self, repo: &str, step: &str, unit: &str, ms: u64) {
        self.data
            .unit_ms
            .entry(repo.into())
            .or_default()
            .entry(step.into())
            .or_default()
            .entry(unit.into())
            .and_modify(|previous| {
                let weighted = 3 * u128::from(*previous) + u128::from(ms);
                *previous = ((weighted + 2) / 4)
                    .try_into()
                    .expect("weighted average fits in u64");
            })
            .or_insert(ms);
    }

    pub fn unit_duration(&self, repo: &str, step: &str, unit: &str) -> Option<u64> {
        self.data.unit_ms.get(repo)?.get(step)?.get(unit).copied()
    }

    pub fn stored_unit(&self, repo: &str, step: &str, unit: &str) -> Option<StoredTime> {
        let ms = self.unit_duration(repo, step, unit)?;
        let marks = self.data.alone.get(repo).and_then(|steps| steps.get(step));
        Some(StoredTime {
            time: Duration::from_millis(ms),
            alone: marks.is_some_and(|units| units.contains(unit)),
        })
    }

    pub fn mark_alone(&mut self, repo: &str, step: &str, unit: &str) {
        self.data
            .alone
            .entry(repo.into())
            .or_default()
            .entry(step.into())
            .or_default()
            .insert(unit.into());
    }

    /// Replaces the stored time with a measured one and clears the mark. Averaging would take
    /// many runs to correct a time that was once guessed.
    pub fn record_exact(&mut self, repo: &str, step: &str, unit: &str, ms: u64) {
        self.data
            .unit_ms
            .entry(repo.into())
            .or_default()
            .entry(step.into())
            .or_default()
            .insert(unit.into(), ms);
        if let Some(units) = self
            .data
            .alone
            .get_mut(repo)
            .and_then(|steps| steps.get_mut(step))
        {
            units.remove(unit);
        }
    }

    /// Records the threads that a job with these units used, on average and at most.
    pub fn record_use(
        &mut self,
        repo: &str,
        step: &str,
        units: &[String],
        average: f64,
        most: f64,
    ) {
        // JSON has no other numbers, and a job that used nothing was never measured.
        if units.is_empty() || !average.is_normal() || average < 0.0 || !most.is_finite() {
            return;
        }
        let step = self
            .data
            .cpu_use
            .entry(repo.into())
            .or_default()
            .entry(step.into())
            .or_default();
        step.widest = step.widest.max(most);
        for unit in units {
            step.units
                .entry(unit.clone())
                .and_modify(|previous| *previous = (3.0 * *previous + average) / 4.0)
                .or_insert(average);
        }
    }

    /// The threads a job with these units is expected to use. `None` when one of them has no record,
    /// or when the step has not yet used clearly more than one thread.
    pub fn expected_use(&self, repo: &str, step: &str, units: &[String]) -> Option<f64> {
        let step = self.data.cpu_use.get(repo)?.get(step)?;
        if units.is_empty() || step.widest < WIDE_USE {
            return None;
        }
        let mut total = 0.0;
        for unit in units {
            total += step.units.get(unit)?;
        }
        #[expect(
            clippy::cast_precision_loss,
            reason = "a shard has far fewer than 2^52 units"
        )]
        let average = total / units.len() as f64;
        Some(average)
    }

    /// The bytes [`Self::save`] writes.
    pub fn to_bytes(&self) -> Result<Vec<u8>, StoreError> {
        Ok(record_bytes(&self.data)?)
    }

    pub fn save(&self) -> Result<(), StoreError> {
        private_dir(crate::parent_dir(&self.path))?;
        write_json(&self.path, &self.data)
    }
}

fn retain_newest(samples: &mut Vec<u64>, limit: usize) {
    samples.drain(..samples.len().saturating_sub(limit));
}

fn quarantine(path: &Path) -> io::Result<()> {
    let now = Timestamp::now();
    let stamp = now.strftime("%Y%m%dT%H%M%S%.9f");
    let mut sequence = 0u64;
    loop {
        let archive = path.with_file_name(format!("estimates.json.corrupt-{stamp}.{sequence:010}"));
        match renameat_with(CWD, path, CWD, archive, RenameFlags::NOREPLACE) {
            Ok(()) => return sync_parent(path),
            Err(Errno::EXIST) => sequence += 1,
            Err(Errno::NOENT) => return Ok(()),
            Err(error) => return Err(error.into()),
        }
    }
}
