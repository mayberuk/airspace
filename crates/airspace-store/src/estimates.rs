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
    grows: BTreeMap<String, BTreeMap<String, GrowProof>>,
}

#[derive(Debug, Serialize, Deserialize)]
struct GrowProof {
    declaration: u64,
    /// The request that proved it, whose own parts stay wide.
    request: String,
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

    /// Whether an earlier request showed that the step, as declared now, can grow.
    pub fn can_grow(&self, repo: &str, step: &str, declaration: u64, request: &str) -> bool {
        self.data
            .grows
            .get(repo)
            .and_then(|steps| steps.get(step))
            .is_some_and(|proof| proof.declaration == declaration && proof.request != request)
    }

    /// Returns whether anything changed.
    pub fn prove_grow(&mut self, repo: &str, step: &str, declaration: u64, request: &str) -> bool {
        let steps = self.data.grows.entry(repo.into()).or_default();
        if steps
            .get(step)
            .is_some_and(|proof| proof.declaration == declaration)
        {
            return false;
        }
        let request = request.into();
        steps.insert(
            step.into(),
            GrowProof {
                declaration,
                request,
            },
        );
        true
    }

    /// Returns whether there was a proof for a declaration other than `keep`; `None` drops any.
    pub fn forget_grow(&mut self, repo: &str, step: &str, keep: Option<u64>) -> bool {
        let Some(steps) = self.data.grows.get_mut(repo) else {
            return false;
        };
        if steps
            .get(step)
            .is_none_or(|proof| keep == Some(proof.declaration))
        {
            return false;
        }
        steps.remove(step);
        true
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
