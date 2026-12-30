//! Parts that take on threads while they run, and the folder through which the daemon and the
//! add-on inside the tests talk. Whatever the add-on writes is untrusted.

use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use airspace_gate::{ShardId, ShardKind};
use airspace_host::{ExitRecord, GroupLimits};
use airspace_model::{JobId, RequestId};
use airspace_proto::ShardState;
use airspace_sched::{Growing, RunningJob, unseen};
use serde::{Deserialize, Serialize};

use crate::engine::millis;
use crate::exec::{Job, LaunchError, StopReason};
use crate::{Engine, EngineError};

pub(crate) const DIR_VAR: &str = "AIRSPACE_GROW_DIR";
pub(crate) const MOST_VAR: &str = "AIRSPACE_THREADS_MAX";
const FOLDER: &str = "airspace-grow";
/// Written by the daemon: the threads the part has.
const COUNT_FILE: &str = "threads";
/// Written by the add-on: `ready N`, `full N` or `cannot REASON`.
const ADDON_FILE: &str = "addon";
const REFRESH_MS: u64 = 1_000;
/// pytest with its plugins loads and collects in under this; a part that has not reported by
/// then most likely has no add-on.
const READY_MS: u64 = 2_000;
const SHORT_MS: u64 = 5_000;
const MOST_BYTES: u64 = 256;
const MOST_WORKERS: u32 = 4_096;
/// A part this far past its planned processor time goes before waiting jobs, in percent.
const OVERDUE_PERCENT: u64 = 115;

/// What a restarted daemon needs, kept in the launch record.
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub(crate) struct GrowRecord {
    /// The number the part would get without a narrow start.
    pub(crate) most: u32,
    /// Its step had shown it can grow when it started.
    #[serde(default)]
    pub(crate) eligible: bool,
    #[serde(default)]
    pub(crate) ready: bool,
}

pub(crate) struct GrowJob {
    pub(crate) record: GrowRecord,
    dir: PathBuf,
    since_ms: u64,
    written: Option<(u32, u64)>,
    short_since: Option<u64>,
    /// No more threads: every unit is handed out, or growth failed.
    done: bool,
    /// Threads added lately, with when.
    added: Vec<(u32, u64)>,
}

impl GrowJob {
    pub(crate) fn new(record: GrowRecord, tmpdir: &Path, now_ms: u64) -> Self {
        Self {
            record,
            dir: tmpdir.join(FOLDER),
            since_ms: now_ms,
            written: None,
            short_since: None,
            done: false,
            added: Vec::new(),
        }
    }

    pub(crate) fn dir(&self) -> &Path {
        &self.dir
    }

    /// Makes the folder and writes the first count.
    pub(crate) fn create(&mut self, threads: u32, now_ms: u64) -> io::Result<()> {
        fs::DirBuilder::new().mode(0o700).create(&self.dir)?;
        // Set again because the umask narrows the mode given to `mkdir`.
        fs::set_permissions(&self.dir, fs::Permissions::from_mode(0o711))?;
        write_count(&self.dir, threads)?;
        self.written = Some((threads, now_ms));
        Ok(())
    }
}

#[derive(Debug, Eq, PartialEq)]
enum Report {
    Ready(u32),
    Full(u32),
    Cannot(String),
}

fn parse_report(text: &str) -> Option<Report> {
    let line = text.lines().next()?;
    let (word, rest) = line.split_once(' ').unwrap_or((line, ""));
    let workers = || {
        rest.parse::<u32>()
            .ok()
            .filter(|workers| (1..=MOST_WORKERS).contains(workers))
    };
    match word {
        "ready" => workers().map(Report::Ready),
        "full" => workers().map(Report::Full),
        "cannot" => Some(Report::Cannot(
            rest.chars().filter(|c| !c.is_control()).take(120).collect(),
        )),
        _ => None,
    }
}

/// The job can put anything at this name, so a link, a pipe or a long file reads as nothing.
fn read_report(dir: &Path) -> Option<Report> {
    let flags = rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK;
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(i32::try_from(flags.bits()).ok()?)
        .open(dir.join(ADDON_FILE))
        .ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut text = String::new();
    file.take(MOST_BYTES + 1).read_to_string(&mut text).ok()?;
    (text.len() as u64 <= MOST_BYTES)
        .then(|| parse_report(&text))
        .flatten()
}

fn write_count(dir: &Path, threads: u32) -> io::Result<()> {
    let found = fs::symlink_metadata(dir)?;
    if !found.is_dir() || found.uid() != airspace_host::user_id() {
        return Err(io::Error::other("the grow folder was replaced"));
    }
    let temporary = dir.join(format!(".{COUNT_FILE}.tmp"));
    let _ = fs::remove_file(&temporary);
    // `create_new` follows no link.
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o644)
        .open(&temporary)?;
    writeln!(file, "{threads}")?;
    fs::rename(temporary, dir.join(COUNT_FILE))
}

/// The declaration's fingerprint, for the parts that can grow at all.
pub(crate) fn declared(job: &Job) -> Option<u64> {
    let shard = job.shard.as_ref()?;
    matches!(shard.kind, ShardKind::Parallel | ShardKind::Serial)
        .then_some(shard.grow)
        .flatten()
}

impl Engine {
    fn grow_key(&self, job: &Job) -> Option<(String, String)> {
        let repo = self.requests[&job.spec.request].timing.key.clone();
        Some((repo, job.shard.as_ref()?.step.clone()))
    }

    /// The folder and variables of a part that starts, set in `env` for one that can grow.
    pub(crate) fn prepare_grow(
        &self,
        id: &JobId,
        threads: u32,
        tmpdir: &Path,
        env: &mut BTreeMap<String, String>,
    ) -> Option<GrowJob> {
        // A nested run would else hand its tests the folder of the job around it.
        env.remove(DIR_VAR);
        env.remove(MOST_VAR);
        declared(&self.jobs[id])?;
        let eligible = self.scheduler.is_growable(id);
        let most = self.jobs[id].grow_most.unwrap_or(0).max(threads);
        let record = GrowRecord {
            most,
            eligible,
            ready: false,
        };
        let grow = GrowJob::new(record, tmpdir, self.time.ms);
        env.insert(DIR_VAR.into(), grow.dir().display().to_string());
        env.insert(MOST_VAR.into(), most.to_string());
        Some(grow)
    }

    pub(crate) fn start_grow(
        &mut self,
        id: &JobId,
        grow: Option<GrowJob>,
        threads: u32,
    ) -> Result<(), LaunchError> {
        let Some(mut grow) = grow else {
            return Ok(());
        };
        if let Err(error) = grow.create(threads, self.time.ms) {
            let why = format!("its folder could not be made: {error}");
            self.break_growth(id, &why);
            // Queued again it starts wide, which needs no folder.
            return if grow.record.eligible {
                Err(LaunchError::NotLaunched(why))
            } else {
                Ok(())
            };
        }
        self.jobs.get_mut(id).unwrap().grow = Some(grow);
        Ok(())
    }

    /// After a replay, which queues jobs that have long ended and old declarations.
    pub(crate) fn mark_waiting_growable(&mut self) {
        let waiting: Vec<JobId> = self
            .jobs
            .iter()
            .filter(|(_, job)| job.reservation.is_none() && job.finished.is_none())
            .map(|(id, _)| id.clone())
            .collect();
        for id in waiting {
            self.mark_growable(&id);
        }
    }

    /// Lets a queued part start narrow if its step, declared as it is now, has shown it can grow.
    pub(crate) fn mark_growable(&mut self, id: &JobId) {
        if self.replaying {
            return;
        }
        let job = &self.jobs[id];
        let Some((declaration, (repo, step))) = declared(job).zip(self.grow_key(job)) else {
            return;
        };
        if self.estimates.forget_grow(&repo, &step, Some(declaration)) {
            self.estimate_writer.dirty = true;
        }
        let request = job.spec.request.clone();
        let growable = !self.grow_broken.contains(&(request.clone(), step.clone()))
            && self
                .estimates
                .can_grow(&repo, &step, declaration, request.as_str());
        self.scheduler.set_growable(id, growable);
    }

    /// The remaining parts of the step start wide and the proof that it can grow is dropped.
    fn break_growth(&mut self, id: &JobId, why: &str) {
        let job = &self.jobs[id];
        let Some((repo, step)) = self.grow_key(job) else {
            return;
        };
        let request = job.spec.request.clone();
        if !self.grow_broken.insert((request.clone(), step.clone())) {
            return;
        }
        if self.estimates.forget_grow(&repo, &step, None) {
            self.estimate_writer.dirty = true;
        }
        let waiting: Vec<JobId> = self
            .jobs
            .iter()
            .filter(|(_, job)| job.spec.request == request && job.reservation.is_none())
            .filter(|(_, job)| job.spec.step.as_deref() == Some(step.as_str()))
            .map(|(id, _)| id.clone())
            .collect();
        for waiting in waiting {
            self.scheduler.set_growable(&waiting, false);
        }
        let line = format!("cannot grow: {why}; the remaining parts of step {step} start wide");
        self.shard_event(id, ShardState::Running, None, None, Some(line));
    }

    /// A daemon that starts later learns from the ledger that a part of the step was started again.
    pub(crate) fn keep_wide(&mut self, request: &RequestId, shard: ShardId) {
        let step = self.jobs.values().find_map(|job| {
            let spec = job.shard.as_ref().filter(|spec| spec.id == shard)?;
            (job.spec.request == *request).then(|| spec.step.clone())
        });
        self.grow_broken
            .extend(step.map(|step| (request.clone(), step)));
    }

    fn prove_growth(&mut self, id: &JobId) {
        let job = &self.jobs[id];
        let Some((declaration, (repo, step))) = declared(job).zip(self.grow_key(job)) else {
            return;
        };
        let request = job.spec.request.clone();
        if !self.grow_broken.contains(&(request.clone(), step.clone()))
            && self
                .estimates
                .prove_grow(&repo, &step, declaration, request.as_str())
        {
            self.estimate_writer.dirty = true;
        }
    }

    fn set_ready(&mut self, id: &JobId) {
        let now = self.time.ms;
        let grow = self.jobs.get_mut(id).and_then(|job| job.grow.as_mut());
        let Some(grow) = grow.filter(|grow| !grow.record.ready) else {
            return;
        };
        grow.record.ready = true;
        // A slower one would be stopped at its next narrow start.
        if now.saturating_sub(grow.since_ms) < READY_MS {
            self.prove_growth(id);
        }
        self.save_grown(id);
    }

    /// Reads what each add-on says and refreshes the counts.
    pub(crate) fn poll_growth(&mut self) -> Result<(), EngineError> {
        let running: Vec<JobId> = self
            .jobs
            .iter()
            .filter(|(_, job)| job.grow.is_some())
            .filter(|(_, job)| job.running.as_ref().is_some_and(|run| run.stop.is_none()))
            .map(|(id, _)| id.clone())
            .collect();
        for id in running {
            self.poll_grow_job(&id)?;
        }
        Ok(())
    }

    fn poll_grow_job(&mut self, id: &JobId) -> Result<(), EngineError> {
        let now = self.time.ms;
        let grow = self.jobs[id].grow.as_ref().unwrap();
        match read_report(&grow.dir) {
            Some(Report::Ready(workers)) => {
                self.set_ready(id);
                self.note_workers(id, workers);
            }
            Some(Report::Full(_)) => {
                self.set_ready(id);
                let grow = self.jobs.get_mut(id).unwrap().grow.as_mut().unwrap();
                grow.done = true;
                grow.short_since = None;
            }
            Some(Report::Cannot(why)) => {
                self.jobs.get_mut(id).unwrap().grow.as_mut().unwrap().done = true;
                self.break_growth(id, &why);
            }
            None => {}
        }
        let job = &self.jobs[id];
        let grow = job.grow.as_ref().unwrap();
        let threads = job.granted_threads.unwrap_or(0);
        let narrow = grow.record.eligible && threads < grow.record.most;
        if narrow && !grow.record.ready && now.saturating_sub(grow.since_ms) >= READY_MS {
            let rerunnable = job.spec.rerunnable;
            self.jobs.get_mut(id).unwrap().grow.as_mut().unwrap().done = true;
            self.break_growth(id, "it did not report ready within 2 s");
            if rerunnable {
                return self.stop_job(id, StopReason::Grow);
            }
        }
        self.refresh_count(id);
        Ok(())
    }

    fn note_workers(&mut self, id: &JobId, workers: u32) {
        let now = self.time.ms;
        let job = self.jobs.get_mut(id).unwrap();
        let threads = job.granted_threads.unwrap_or(0);
        let grow = job.grow.as_mut().unwrap();
        if workers >= threads {
            grow.short_since = None;
            // The add-on goes to the most on its own while no daemon answers.
            if grow.record.eligible && workers > threads && workers <= grow.record.most {
                self.give_threads(id, workers);
            }
        } else if !grow.done && now.saturating_sub(*grow.short_since.get_or_insert(now)) >= SHORT_MS
        {
            grow.done = true;
            self.break_growth(id, "it kept fewer workers than the threads it was given");
        }
    }

    fn refresh_count(&mut self, id: &JobId) {
        let now = self.time.ms;
        let job = self.jobs.get_mut(id).unwrap();
        let threads = job.granted_threads.unwrap_or(0);
        let Some(grow) = job.grow.as_mut() else {
            return;
        };
        let due = grow
            .written
            .is_none_or(|(count, at)| count != threads || now.saturating_sub(at) >= REFRESH_MS);
        if !due {
            return;
        }
        match write_count(&grow.dir, threads) {
            Ok(()) => grow.written = Some((threads, now)),
            // The add-on takes a count that stops changing for a daemon that is gone.
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => eprintln!("airspace: warning: a thread count was not written: {error}"),
        }
    }

    /// The last look at a part that ended by itself; one that never reported cannot grow.
    pub(crate) fn note_grow_end(&mut self, id: &JobId, exit: Option<&ExitRecord>) {
        let job = &self.jobs[id];
        let stopped = job.running.as_ref().is_some_and(|run| run.stop.is_some());
        let Some(grow) = job.grow.as_ref() else {
            return;
        };
        if exit.is_none() || stopped || grow.record.ready {
            return;
        }
        match read_report(&grow.dir) {
            Some(Report::Ready(_) | Report::Full(_)) => self.set_ready(id),
            Some(Report::Cannot(why)) => self.break_growth(id, &why),
            None => self.break_growth(id, "it ended without reporting ready"),
        }
    }

    /// The running parts that can take more threads now.
    pub(crate) fn growing(&self) -> Vec<Growing> {
        self.jobs
            .iter()
            .filter_map(|(id, job)| {
                let grow = job.grow.as_ref()?;
                let running = job.running.as_ref()?;
                let threads = job.granted_threads?;
                if running.stop.is_some()
                    || grow.done
                    // The add-on has to catch up first, or a short count would never stay short.
                    || grow.short_since.is_some()
                    || !grow.record.ready
                    || threads >= grow.record.most
                    || !self.scheduler.is_growable(id)
                {
                    return None;
                }
                let used = running.watch.cpu.total_ms();
                let planned = job.estimate_ms;
                let limit = planned.map(|ms| ms.saturating_mul(OVERDUE_PERCENT) / 100);
                Some(Growing {
                    spec: job.spec.clone(),
                    threads,
                    most: grow.record.most,
                    overdue_ms: limit
                        .and_then(|limit| used.checked_sub(limit).filter(|&ms| ms > 0)),
                    left_ms: planned.unwrap_or(0).saturating_sub(used),
                })
            })
            .collect()
    }

    /// Charges added threads like a new start, until the host's busy time shows them.
    pub(crate) fn charge_growth(&mut self) {
        let full_ms = millis(self.deps.config.cpu.start_charge);
        let now = self.time.ms;
        let mut fresh = 0.0;
        for job in self.jobs.values_mut() {
            let (Some(running), Some(grow)) = (&job.running, job.grow.as_mut()) else {
                continue;
            };
            grow.added
                .retain(|&(_, at)| now.saturating_sub(at) <= full_ms.saturating_mul(3) / 2);
            if grow.added.is_empty() {
                continue;
            }
            let (used, age_ms) = running.watch.cpu.at(now);
            let mut charged = RunningJob {
                job: job.spec.id.clone(),
                request: job.spec.request.clone(),
                threads: job.granted_threads.unwrap_or(0),
                used,
                age_ms,
            };
            let already = unseen(&charged, full_ms);
            let idle = (f64::from(charged.threads) - used.unwrap_or(0.0)).max(0.0);
            let mut added = 0.0;
            for &(threads, at) in &grow.added {
                charged.threads = threads;
                charged.used = Some(0.0);
                charged.age_ms = now.saturating_sub(at);
                added += unseen(&charged, full_ms);
            }
            fresh += (f64::min(added, idle) - already).max(0.0);
        }
        self.scheduler.set_fresh(fresh);
    }

    pub(crate) fn give_threads(&mut self, id: &JobId, total: u32) {
        let now = self.time.ms;
        let job = self.jobs.get_mut(id).unwrap();
        let before = job.granted_threads.unwrap_or(0);
        let Some(grow) = job.grow.as_mut() else {
            return;
        };
        if total <= before {
            return;
        }
        grow.added.push((total - before, now));
        job.granted_threads = Some(total);
        if let Some(reservation) = job.reservation.as_mut() {
            reservation.threads = total;
        }
        self.refresh_start_charges();
        self.refresh_count(id);
        self.save_grown(id);
        self.weigh_grown(id);
    }

    fn save_grown(&mut self, id: &JobId) {
        let job = &self.jobs[id];
        let (Some(grow), Some(threads)) = (job.grow.as_ref(), job.granted_threads) else {
            return;
        };
        if let Err(error) = self.update_launch(id, threads, grow.record) {
            eprintln!("airspace: warning: a restart may count threads wrongly: {error}");
        }
    }

    fn weigh_grown(&self, id: &JobId) {
        let job = &self.jobs[id];
        let leaf = job.running.as_ref().and_then(|run| run.leaf.as_ref());
        let Some((leaf, groups)) = leaf.zip(self.deps.cgroups.as_ref()) else {
            return;
        };
        let stated = self.stated_limits(job);
        let limits = GroupLimits {
            memory: None,
            ..crate::exec::grown_limits(job, stated)
        };
        if let Err(error) = groups.limit_leaf(leaf, &limits) {
            eprintln!("airspace: warning: the CPU share of a job stays as it was: {error}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::requests::sim_support::Sim;
    use airspace_proto::Guard;

    #[test]
    fn only_bounded_reports_with_a_real_count_are_read() {
        assert_eq!(parse_report("ready 3\n"), Some(Report::Ready(3)));
        assert_eq!(parse_report("full 2"), Some(Report::Full(2)));
        assert_eq!(
            parse_report("cannot no xdist\u{1b}[2J\nready 3"),
            Some(Report::Cannot("no xdist[2J".into()))
        );
        for bad in [
            "",
            "ready",
            "ready -1",
            "ready 0",
            "ready 999999",
            "ready ../x",
            "go 1",
        ] {
            assert_eq!(parse_report(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn a_link_or_a_long_file_is_no_report() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("elsewhere"), "ready 2").unwrap();
        std::os::unix::fs::symlink("elsewhere", dir.path().join(ADDON_FILE)).unwrap();
        assert_eq!(read_report(dir.path()), None);
        fs::remove_file(dir.path().join(ADDON_FILE)).unwrap();
        fs::write(
            dir.path().join(ADDON_FILE),
            format!("ready 2\n{}", "x".repeat(300)),
        )
        .unwrap();
        assert_eq!(read_report(dir.path()), None);
        fs::write(dir.path().join(ADDON_FILE), "ready 2\n").unwrap();
        assert_eq!(read_report(dir.path()), Some(Report::Ready(2)));
    }

    #[test]
    fn only_a_part_that_can_grow_asks_for_samples_between_ticks() {
        let sim = Sim::new("[cpu]\nwindow = '1ms'\n", None);
        sim.declaration(
            "version = 1\n[steps.unit]\nrun = 't {threads}'\nthreads = '1..8'\ngrow = true\n\
             [gates]\ndefault = ['unit']\n",
        );
        let mut engine = sim.open();
        engine.submit_gate(sim.gate(Guard::Off)).unwrap();
        sim.tick(&mut engine, 1);
        assert_eq!(engine.admission_interval(), None, "no proof yet");
        let spawn = sim.spawner.spawns().pop().unwrap();
        fs::write(Path::new(&spawn.env[DIR_VAR]).join(ADDON_FILE), "ready 7\n").unwrap();
        sim.tick(&mut engine, 1);
        sim.finish(spawn.pid, 0);
        sim.tick(&mut engine, 1);
        engine.submit_gate(sim.gate(Guard::Off)).unwrap();
        let each = Some(std::time::Duration::from_millis(100));
        assert_eq!(engine.admission_interval(), each);
        // Learned things are saved at most every 5 s.
        sim.tick(&mut engine, 5_000);
        drop(engine);
        let mut engine = sim.open();
        assert_eq!(engine.admission_interval(), each, "it still runs");
        sim.finish(sim.spawner.spawns().pop().unwrap().pid, 0);
        sim.tick(&mut engine, 1);
        assert_eq!(engine.admission_interval(), None);
        drop(engine);
        let engine = sim.open();
        assert_eq!(engine.admission_interval(), None, "all of them have ended");
    }
}
