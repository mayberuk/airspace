use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, Read as _};
use std::os::fd::{AsFd as _, OwnedFd};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use airspace_host::{
    ExitRecord, HeldRequest, JobStdio, LeafSettings, ProtectedFile, SpawnRequest, Spawned,
    StartToken,
};
use airspace_model::{JobId, JobKind, RequestId};
use airspace_proto::{EnforcementState, Outcome, ShardState};
use airspace_provision::{HookOutput, InstanceRecord, SetupResult, Teardown};
use airspace_store::ledger::JobGroup;
use airspace_store::{JobStartToken, LedgerRecord};
use jiff::Timestamp;
use rustix::fs::{OFlags, fcntl_getfl, fcntl_setfl};
use serde::{Deserialize, Serialize};

use super::{
    Placement, ProcessState, Running, Stop, StopReason, Watch, atomic_write, over_caller_env,
    private_dir, recorded_stop, remove_if_present, stop_detail,
};
use crate::engine::{elapsed, millis};
use crate::requests::safe_component;
use crate::{Engine, EngineError};

const MAX_SETUP_STDOUT: usize = 64 * 1024;
const UNKNOWN_SETUP: &str =
    "setup was interrupted and its effect is unknown; it was torn down and not repeated";
const UNSTORED_EXPORTS: &str = "setup stdout exceeds 64 KiB or could not be stored";

pub(crate) struct HookProcess {
    pub(crate) running: Running,
    pub(crate) action: HookAction,
    exports: Exports,
    /// `None` for a hook that an earlier daemon started.
    command: Option<String>,
}

/// Where the stdout of a setup goes.
enum Exports {
    /// Nowhere that this daemon can read, or the hook is a teardown.
    None,
    Pipe(SetupCapture),
    /// A slot in the protected file of the request that the setup runs for.
    Slot(u32),
}

impl HookProcess {
    pub(crate) fn slot(&self) -> Option<u32> {
        match self.exports {
            Exports::Slot(slot) => Some(slot),
            Exports::None | Exports::Pipe(_) => None,
        }
    }
}

struct SetupCapture {
    reader: Option<File>,
    bytes: Vec<u8>,
    error: Option<&'static str>,
}

impl SetupCapture {
    fn pipe() -> io::Result<(Self, OwnedFd)> {
        let (reader, writer) = io::pipe()?;
        fcntl_setfl(&reader, fcntl_getfl(&reader)? | OFlags::NONBLOCK)?;
        Ok((
            Self {
                reader: Some(File::from(OwnedFd::from(reader))),
                bytes: Vec::new(),
                error: None,
            },
            writer.into(),
        ))
    }

    fn drain(&mut self) {
        let Some(reader) = &mut self.reader else {
            return;
        };
        let remaining = MAX_SETUP_STDOUT + 1 - self.bytes.len();
        match reader.take(remaining as u64).read_to_end(&mut self.bytes) {
            Ok(_) => self.reader = None,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
            Err(_) => {
                self.reader = None;
                self.error = Some("unreadable setup output");
            }
        }
        if self.bytes.len() > MAX_SETUP_STDOUT {
            self.reader = None;
            self.error = Some("setup stdout exceeds 64 KiB");
        }
    }

    fn finish(self) -> Result<Vec<u8>, &'static str> {
        self.error.map_or(Ok(self.bytes), Err)
    }
}

pub(crate) enum HookAction {
    Setup { job: JobId, instance: String },
    Teardown(Teardown),
}

/// What a later daemon needs to follow a hook, written before the hook may run. It goes to disk, so
/// it has nothing of the hook's environment or output.
#[derive(Serialize, Deserialize)]
pub(crate) struct HookRecord {
    pid: u32,
    token: JobStartToken,
    leaf: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    group: Option<JobGroup>,
    #[serde(default)]
    advisory: bool,
    exit: PathBuf,
    started: Timestamp,
    /// The request a setup runs for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) request: Option<RequestId>,
    /// Where the setup's exports are in the protected file of that request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) slot: Option<u32>,
    /// The threads granted to the shard that waits for a setup.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) threads: Option<u32>,
    /// The most that shard may grow to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) grow_most: Option<u32>,
    /// The instances that shard has by now, which others may have set up.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) holds: Vec<String>,
    /// From a file of its own. A stopped setup can still end with exit 0, which is no success.
    #[serde(skip)]
    stop: Option<StopReason>,
    /// The shard went back to the queue after its setup, so a restart must not launch it from here.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) requeued: bool,
}

impl HookRecord {
    pub(crate) fn read(path: &Path) -> Result<Option<Self>, EngineError> {
        let mut record: Self = match fs::read(path) {
            Ok(bytes) => serde_json::from_slice(&bytes)?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        record.stop = recorded_stop(&record.exit)?;
        Ok(Some(record))
    }

    fn into_running(self, now_ms: u64) -> Running {
        Running {
            pid: self.pid,
            token: StartToken {
                boot_id: self.token.boot_id,
                starttime: self.token.starttime,
            },
            leaf: self.leaf,
            group: self.group,
            advisory: self.advisory,
            exit: self.exit,
            started: self.started,
            resident: 0,
            peak: 0,
            stop: self.stop.map(|reason| Stop::resumed(reason, now_ms)),
            adopted: true,
            oom_kills: 0,
            limit_ooms: 0,
            watch: Watch::default(),
        }
    }
}

impl Engine {
    pub(super) fn record_instance(&mut self, name: &str, job: &JobId) -> Result<(), EngineError> {
        let record = self
            .pools
            .records()
            .into_iter()
            .find(|record| record.instance == name)
            .unwrap();
        // A name is used again, and a record left behind would answer for the new instance.
        remove_if_present(&self.setup_path(name))?;
        remove_if_present(&self.teardown_path(name))?;
        let path = self.instance_path(name);
        atomic_write(
            &path,
            &airspace_store::record_bytes(&(&record.repo, &record.resource, &record.teardown))?,
        )?;
        self.append(LedgerRecord::InstanceCreated {
            ts: self.time.wall,
            repo: record.repo.into(),
            resource: record.resource,
            name: name.into(),
            job: Some(job.clone()),
        })
    }

    pub(crate) fn instance_path(&self, name: &str) -> PathBuf {
        self.deps
            .state_dir
            .join("instances")
            .join(format!("{name}.json"))
    }

    pub(crate) fn setup_path(&self, instance: &str) -> PathBuf {
        self.instance_path(instance).with_extension("setup.json")
    }

    pub(crate) fn teardown_path(&self, instance: &str) -> PathBuf {
        self.instance_path(instance).with_extension("teardown.json")
    }

    /// Puts what is needed to follow a hook where a later daemon finds it, and syncs it.
    fn record_hook(&self, hook: &HookProcess) -> Result<(), EngineError> {
        let process = &hook.running;
        let (path, job) = match &hook.action {
            HookAction::Setup { job, instance } => (self.setup_path(instance), self.jobs.get(job)),
            HookAction::Teardown(teardown) => (self.teardown_path(&teardown.instance), None),
        };
        let record = HookRecord {
            pid: process.pid,
            token: JobStartToken {
                boot_id: process.token.boot_id.clone(),
                starttime: process.token.starttime,
            },
            leaf: process.leaf.clone(),
            group: process.group.clone(),
            advisory: process.advisory,
            exit: process.exit.clone(),
            started: process.started,
            request: job.map(|job| job.spec.request.clone()),
            slot: hook.slot(),
            threads: job.and_then(|job| job.granted_threads),
            grow_most: job.and_then(|job| job.grow_most),
            holds: job.map_or_else(Vec::new, |job| job.instances.clone()),
            stop: None,
            requeued: false,
        };
        atomic_write(&path, &airspace_store::record_bytes(&record)?)?;
        Ok(())
    }

    /// Changes what a later daemon reads of a setup that has ended.
    pub(crate) fn amend_setup_record(
        &self,
        instance: &str,
        change: impl FnOnce(&mut HookRecord),
    ) -> Result<(), EngineError> {
        let path = self.setup_path(instance);
        let Some(mut record) = HookRecord::read(&path)? else {
            return Ok(());
        };
        let before = airspace_store::record_bytes(&record)?;
        change(&mut record);
        let after = airspace_store::record_bytes(&record)?;
        if after != before {
            atomic_write(&path, &after)?;
        }
        Ok(())
    }

    /// Has to come before another job can get what this one gives up.
    pub(super) fn record_requeue(&self, job: &JobId) -> Result<(), EngineError> {
        for instance in &self.jobs[job].instances {
            self.amend_setup_record(instance, |setup| setup.requeued = true)?;
        }
        Ok(())
    }

    /// Follows a hook that an earlier daemon started.
    pub(crate) fn adopt_hook(&mut self, action: HookAction, record: HookRecord) {
        let exports = record.slot.map_or(Exports::None, Exports::Slot);
        let mut running = record.into_running(self.time.ms);
        self.adopt_group(&mut running);
        self.hooks.push(HookProcess {
            running,
            action,
            exports,
            command: None,
        });
    }

    /// Looks after the setup of an instance that no waiting shard goes on with. True when it is
    /// known to have ended well.
    pub(crate) fn restore_setup(
        &mut self,
        instance: &str,
        record: HookRecord,
    ) -> Result<bool, EngineError> {
        let mut process = record.into_running(self.time.ms);
        self.adopt_group(&mut process);
        let ProcessState::Finished(exit) = self.process_state(&mut process)? else {
            self.recovered_setups.insert(instance.to_owned(), process);
            return Ok(false);
        };
        if let Some(leaf) = process.leaf {
            self.retire_leaf(leaf);
        }
        Ok(process.stop.is_none()
            && exit.is_some_and(|exit| exit.exit_code == Some(0) && !exit.not_launched))
    }

    /// Where a hook's output goes, and the file that has the slot if it goes to one.
    fn hook_output(
        &mut self,
        action: &HookAction,
        log: PathBuf,
    ) -> Result<(JobStdio, Exports, Option<Arc<ProtectedFile>>), EngineError> {
        let HookAction::Setup { job, instance } = action else {
            let stdio = JobStdio::log(log, self.deps.config.logs.max_bytes);
            return Ok((stdio, Exports::None, None));
        };
        let request = self.jobs[job].spec.request.clone();
        let (stdout, exports, file) =
            if let Some((file, slot)) = self.claim_slot(&request, instance)? {
                let nowhere = File::options().write(true).open("/dev/null")?;
                (nowhere.into(), Exports::Slot(slot), Some(file))
            } else {
                let (capture, stdout) = SetupCapture::pipe()?;
                (stdout, Exports::Pipe(capture), None)
            };
        let stdio = JobStdio::Handed {
            stdin: File::open("/dev/null")?.into(),
            stdout,
            stderr: io::stderr().as_fd().try_clone_to_owned()?,
        };
        Ok((stdio, exports, file))
    }

    fn place_hook(&self, action: &HookAction, id: &JobId, grouped: bool) -> Option<Placement> {
        if !grouped || self.ready_holder().is_none() {
            return None;
        }
        let owner = match action {
            HookAction::Setup { job, .. } => self.jobs[job].spec.request.as_str(),
            // A teardown outlives every request that used the instance.
            HookAction::Teardown(_) => id.as_str(),
        };
        let settings = LeafSettings {
            threads: 1,
            memory: None,
        };
        let placement = self.place(owner, id, &settings).ok();
        if placement.is_none() {
            self.refresh_holder();
        }
        placement
    }

    /// The hook does not run before its record is on disk. `grouped` is false for a hook that was
    /// refused by its group: it has no limit to lose, and its job or instance waits for it.
    fn spawn_hook(
        &mut self,
        action: HookAction,
        cwd: &Path,
        command: String,
        grouped: bool,
    ) -> Result<HookProcess, EngineError> {
        let id = self.deps.ids.job_id(JobKind::Shard);
        if !safe_component(id.as_str()) {
            return Err(io::Error::other("invalid hook id").into());
        }
        let dir = self.deps.state_dir.join("hooks");
        private_dir(&dir)?;
        let exit = dir.join(format!("{id}.exit.json"));
        let log = dir.join(format!("{id}.teardown.log"));
        let (stdio, exports, file) = self.hook_output(&action, log)?;
        let placement = self.place_hook(&action, &id, grouped);
        let env = match &action {
            HookAction::Setup { job, .. } => self.setup_env(&self.jobs[job].spec.request),
            HookAction::Teardown(teardown) => self.teardown_env(&teardown.instance),
        };
        let spawn = SpawnRequest {
            command: command.clone(),
            cwd: cwd.to_path_buf(),
            env,
            stdio,
            exit_file: exit.clone(),
            affinity: airspace_sched::affinity(&self.controls.profile, self.facts.threads),
            cgroup_procs: placement
                .as_ref()
                .map(|placement| Arc::clone(&placement.leaf.procs)),
            shim_procs: placement
                .as_ref()
                .map(|placement| Arc::clone(&placement.shims)),
        };
        let (leaf, group) = placement
            .map(|placement| (placement.leaf.name, placement.group))
            .unzip();
        let mut request = HeldRequest {
            spawn,
            capture: None,
            extra: Vec::new(),
        };
        let held = match (&file, &exports) {
            (Some(file), Exports::Slot(slot)) => request.keep_stdout(file, *slot),
            _ => Ok(()),
        }
        .and_then(|()| self.deps.spawner.hold(request));
        let held = match held {
            Ok(held) => held,
            Err(error) => {
                let refused = leaf.is_some() && error.is_group_refusal();
                if let Some(leaf) = leaf {
                    self.discard_leaf(leaf);
                }
                if refused {
                    self.refresh_holder();
                    return self.spawn_hook(action, cwd, command, false);
                }
                return Err(error.into());
            }
        };
        let Spawned { pid, start_token } = held.spawned.clone();
        let hook = HookProcess {
            running: Running {
                pid,
                token: start_token,
                leaf,
                group,
                advisory: self.enforcement.doc.state != EnforcementState::Cgroup,
                exit,
                started: self.time.wall,
                resident: 0,
                peak: 0,
                stop: None,
                adopted: false,
                oom_kills: 0,
                limit_ooms: 0,
                watch: Watch::default(),
            },
            action,
            exports,
            command: Some(command),
        };
        if let Err(error) = self.record_hook(&hook) {
            drop(held);
            if let Some(leaf) = hook.running.leaf {
                self.discard_leaf(leaf);
            }
            return Err(error);
        }
        if let Err(error) = held.release(None) {
            // It may have started all the same, so it is followed like one that did.
            eprintln!("airspace: warning: {error}");
        }
        Ok(hook)
    }

    /// The environment that the setup hooks of a request run in, which decides who may reuse what
    /// they set up.
    pub(crate) fn setup_env(&self, request: &RequestId) -> BTreeMap<String, String> {
        over_caller_env(&self.requests[request].caller_env, &self.job_env(request))
    }

    /// The rest of the setup environment is the gate's own, which a teardown does not get.
    /// A passed variable keeps the value the setup saw, so both act on the same target.
    fn teardown_env(&self, instance: &str) -> BTreeMap<String, String> {
        let known = self.pools.gate_env(instance).filter(|env| !env.is_empty());
        let setup_env = known
            .cloned()
            .or_else(|| self.stored_setup_env(instance))
            .unwrap_or_default();
        // The owner can be forgotten while its instance is live, and the machine's list can be
        // older than the client's, so either one naming a variable is enough.
        let listed = &self.deps.config.client.pass_env;
        let owner = self
            .setup_owner(instance)
            .and_then(|request| self.requests.get(&request));
        setup_env
            .into_iter()
            .filter(|(name, _)| {
                matches!(name.as_str(), "HOME" | "PATH")
                    || listed.contains(name)
                    || owner.is_some_and(|owner| owner.caller_env.contains_key(name))
            })
            .collect()
    }

    pub(super) fn start_setup(
        &mut self,
        job: &JobId,
        instance: &str,
        command: String,
        grouped: bool,
    ) -> Result<(), EngineError> {
        let action = HookAction::Setup {
            job: job.clone(),
            instance: instance.to_owned(),
        };
        let cwd = self.jobs[job].spec.repo.clone().unwrap();
        match self.spawn_hook(action, &cwd, command, grouped) {
            Ok(hook) => {
                self.hooks.push(hook);
                self.shard_event(job, ShardState::Provisioning, None, None, None);
                Ok(())
            }
            Err(error) => self.finish_setup(job, instance, Err(error.to_string())),
        }
    }

    /// While `stopped`, keeps each setup whose end would start a job or another hook.
    pub(crate) fn poll_hooks(&mut self, stopped: bool) -> Result<(), EngineError> {
        let instances: Vec<_> = self.recovered_setups.keys().cloned().collect();
        for instance in instances {
            let mut process = self.recovered_setups.remove(&instance).unwrap();
            let state = self.poll_hook(&mut process, self.deps.config.resources.setup_timeout);
            if matches!(state, Ok(ProcessState::Finished(_))) {
                if let Some(leaf) = process.leaf {
                    self.retire_leaf(leaf);
                }
            } else {
                self.recovered_setups.insert(instance, process);
            }
            state?;
        }
        for mut hook in std::mem::take(&mut self.hooks) {
            let is_setup = matches!(hook.action, HookAction::Setup { .. });
            let resources = &self.deps.config.resources;
            let timeout = if is_setup {
                resources.setup_timeout
            } else {
                resources.teardown_timeout
            };
            let state = self.poll_hook(&mut hook.running, timeout)?;
            if let Exports::Pipe(capture) = &mut hook.exports {
                capture.drain();
            }
            let ProcessState::Finished(exit) = state else {
                self.hooks.push(hook);
                continue;
            };
            let process = &hook.running;
            let never_ran =
                process.stop.is_none() && exit.as_ref().is_some_and(|exit| exit.not_launched);
            let set_up = process.stop.is_none()
                && exit.as_ref().is_some_and(|exit| exit.exit_code == Some(0));
            // Decided on the one reading above: a hook can end between two.
            if stopped && is_setup && (never_ran || set_up) {
                self.hooks.push(hook);
                continue;
            }
            if let Some(leaf) = &process.leaf {
                self.retire_leaf(leaf.clone());
            }
            if never_ran {
                self.repeat_unlaunched(hook)?;
                continue;
            }
            match hook.action {
                HookAction::Setup { job, instance } => {
                    let output =
                        self.setup_output(&instance, hook.exports, &hook.running, exit.as_ref());
                    self.finish_setup(&job, &instance, output)?;
                }
                HookAction::Teardown(teardown) => {
                    if exit.is_none() && process.stop.is_none() {
                        eprintln!(
                            "airspace: warning: the teardown of {} was interrupted and its effect \
                             is unknown; it is not repeated",
                            teardown.instance
                        );
                    }
                    self.pools.teardown_finished(&teardown.instance);
                    self.destroy_instance(&teardown.instance, teardown.repo, teardown.resource)?;
                }
            }
        }
        let before = self.pools.records();
        let teardowns = self.pools.idle_expired(self.time.ms);
        self.close_dropped(before)?;
        for teardown in teardowns {
            self.start_teardown(teardown)?;
        }
        Ok(())
    }

    /// Starts a hook whose command never ran. One that was refused by its group goes without.
    fn repeat_unlaunched(&mut self, hook: HookProcess) -> Result<(), EngineError> {
        let grouped = hook.command.is_none();
        match (hook.action, hook.command) {
            (HookAction::Teardown(teardown), _) => self.run_teardown(teardown, grouped),
            (HookAction::Setup { job, instance }, Some(command)) => {
                self.start_setup(&job, &instance, command, false)
            }
            (HookAction::Setup { job, instance }, None) => {
                let record = self.inspect_instance(&instance)?;
                self.pools.never_set_up(&instance);
                self.destroy_instance(&instance, record.repo, record.resource)?;
                self.requeue_unprovisioned(&job)
            }
        }
    }

    /// What a setup that ended has exported, or why its shard cannot go on.
    fn setup_output(
        &self,
        instance: &str,
        exports: Exports,
        process: &Running,
        exit: Option<&ExitRecord>,
    ) -> Result<HookOutput, String> {
        if let Some(stop) = process.stop {
            return Err(stop_detail(stop.reason).into());
        }
        let exit = exit.ok_or(UNKNOWN_SETUP)?;
        let stdout = match exports {
            Exports::Pipe(capture) => capture.finish()?,
            Exports::Slot(_) if exit.output_lost => return Err(UNSTORED_EXPORTS.into()),
            _ if exit.exit_code != Some(0) => Vec::new(),
            Exports::Slot(_) => self.stored_exports(instance).ok_or(UNKNOWN_SETUP)?,
            Exports::None => return Err(UNKNOWN_SETUP.into()),
        };
        Ok(HookOutput {
            exit_code: exit.exit_code,
            stdout,
        })
    }

    fn poll_hook(
        &self,
        process: &mut Running,
        timeout: std::time::Duration,
    ) -> Result<ProcessState, EngineError> {
        let state = self.process_state(process)?;
        if matches!(state, ProcessState::Finished(_)) {
            return Ok(state);
        }
        if elapsed(process.started, self.time.wall) >= millis(timeout) {
            self.signal_stop(process, StopReason::Timeout)?;
        }
        self.escalate(process)?;
        Ok(ProcessState::Running)
    }

    fn finish_setup(
        &mut self,
        job: &JobId,
        instance: &str,
        output: Result<HookOutput, String>,
    ) -> Result<(), EngineError> {
        let waiting = self.jobs.get(job).is_some_and(|job| job.finished.is_none());
        let (output, reason) = match output {
            Ok(output) if waiting => (output, None),
            output => (
                HookOutput {
                    exit_code: None,
                    stdout: Vec::new(),
                },
                output.err(),
            ),
        };
        match self.pools.setup_finished(instance, output) {
            Some(SetupResult::Ready { env }) => {
                self.jobs.get_mut(job).unwrap().hook_env.extend(env);
                self.provision(job)
            }
            Some(SetupResult::Failed { error, teardown }) => {
                // Before the teardown: a daemon that dies between the two must not repeat the setup.
                if waiting {
                    self.setup_failed(job, reason.unwrap_or_else(|| error.to_string()))?;
                }
                if let Some(teardown) = teardown {
                    return self.start_teardown(teardown);
                }
                let record = self.inspect_instance(instance)?;
                self.destroy_instance(instance, record.repo, record.resource)
            }
            None => Ok(()),
        }
    }

    pub(super) fn setup_failed(&mut self, id: &JobId, detail: String) -> Result<(), EngineError> {
        self.finish_process(id, None, Some((Outcome::ResourceInterrupted, 71, detail)))
    }

    /// Records the end of each instance of `before` that the pool let go, as it does when there is
    /// nothing to tear down.
    pub(super) fn close_dropped(&mut self, before: Vec<InstanceRecord>) -> Result<(), EngineError> {
        for record in before {
            if !self.pools.contains(&record.instance) {
                self.destroy_instance(&record.instance, record.repo, record.resource)?;
            }
        }
        Ok(())
    }

    pub(crate) fn start_teardown(&mut self, teardown: Teardown) -> Result<(), EngineError> {
        self.run_teardown(teardown, true)
    }

    fn run_teardown(&mut self, teardown: Teardown, grouped: bool) -> Result<(), EngineError> {
        let cwd = PathBuf::from(&teardown.repo);
        let command = teardown.command.clone();
        let (instance, repo, resource) = (
            teardown.instance.clone(),
            teardown.repo.clone(),
            teardown.resource.clone(),
        );
        match self.spawn_hook(HookAction::Teardown(teardown), &cwd, command, grouped) {
            Ok(hook) => {
                self.hooks.push(hook);
                Ok(())
            }
            Err(error) => {
                eprintln!("airspace: warning: could not tear down {instance}: {error}");
                self.pools.teardown_finished(&instance);
                self.destroy_instance(&instance, repo, resource)
            }
        }
    }

    pub(crate) fn destroy_instance(
        &mut self,
        name: &str,
        repo: String,
        resource: String,
    ) -> Result<(), EngineError> {
        self.append(LedgerRecord::InstanceDestroyed {
            ts: self.time.wall,
            repo: repo.into(),
            resource,
            name: name.into(),
        })?;
        // Removed only after the row, or a restart reads a completed setup as never started.
        remove_if_present(&self.setup_path(name))?;
        remove_if_present(&self.teardown_path(name))?;
        remove_if_present(&self.instance_path(name))?;
        Ok(())
    }

    pub(crate) fn inspect_instance(&self, name: &str) -> Result<InstanceRecord, EngineError> {
        let (repo, resource, teardown) =
            serde_json::from_slice(&fs::read(self.instance_path(name))?)?;
        Ok(InstanceRecord {
            repo,
            resource,
            instance: name.to_owned(),
            teardown,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::io::Write as _;
    use std::path::Path;
    use std::sync::{Arc, Mutex};

    use airspace_host::fake::{FakeSpawn, FakeSpawner};
    use airspace_host::{CgroupSupport, Channel, Controllers, ProtectedFile, Spawner as _};
    use airspace_model::{JobId, RequestId};
    use airspace_proto::{Guard, Outcome, RequestOptions};
    use airspace_store::ledger::RequestResult;

    use super::{Exports, SetupCapture};
    use crate::requests::sim_support::Sim;
    use crate::{Engine, InputError, InputStore};

    const DELEGATED: CgroupSupport = CgroupSupport {
        controllers: Controllers {
            cpu: true,
            memory: true,
            pids: true,
        },
        can_create_child: true,
    };

    #[derive(Default)]
    struct Held(Mutex<BTreeMap<String, Arc<ProtectedFile>>>);

    impl InputStore for Held {
        fn put(&self, name: &str, file: ProtectedFile) -> Result<(), InputError> {
            self.0.lock().unwrap().insert(name.into(), Arc::new(file));
            Ok(())
        }

        fn get(&self, name: &str) -> Option<Arc<ProtectedFile>> {
            self.0.lock().unwrap().get(name).cloned()
        }

        fn release(&self, name: &str) {
            self.0.lock().unwrap().remove(name);
        }

        fn names(&self) -> Vec<String> {
            self.0.lock().unwrap().keys().cloned().collect()
        }
    }

    struct World {
        sim: Sim,
        store: Arc<Held>,
        engine: Engine,
    }

    impl World {
        fn new(config: &str, declaration: &str) -> Self {
            let sim = Sim::new(config, Some(DELEGATED));
            sim.declaration(declaration);
            let store = Arc::<Held>::default();
            let engine = Engine::open_with_inputs(sim.deps(), store.clone()).unwrap();
            let mut world = Self { sim, store, engine };
            world.pass(1);
            world
        }

        fn restart(self) -> Self {
            let Self { sim, store, engine } = self;
            drop(engine);
            for pid in sim.spawner.running() {
                let token = FakeSpawner::start_token_for(pid);
                sim.host.set_start_token(pid, Some(token));
            }
            let engine = Engine::open_with_inputs(sim.deps(), store.clone()).unwrap();
            Self { sim, store, engine }
        }

        fn submit(&mut self) -> RequestId {
            self.engine.submit_gate(self.sim.gate(Guard::Off)).unwrap()
        }

        fn pass(&mut self, ms: u64) {
            self.sim.tick(&mut self.engine, ms);
        }

        fn commands(&self) -> Vec<String> {
            let spawns = self.sim.spawner.spawns().into_iter();
            spawns.map(|spawn| spawn.command).collect()
        }

        /// The kinds of the commands that run now.
        fn running(&self) -> Vec<String> {
            let running = self.sim.spawner.running();
            let spawns = self.sim.spawner.spawns().into_iter();
            spawns
                .filter(|spawn| running.contains(&spawn.pid))
                .map(|spawn| kind(&spawn.command).to_owned())
                .collect()
        }

        /// Ends the one running command of a kind well. A setup exports its instance's name.
        fn succeed(&mut self, wanted: &str) -> FakeSpawn {
            let running = self.sim.spawner.running();
            let mut spawns = self.sim.spawner.spawns().into_iter();
            let spawn = spawns
                .find(|spawn| running.contains(&spawn.pid) && kind(&spawn.command) == wanted)
                .unwrap_or_else(|| panic!("no {wanted} runs: {:?}", self.commands()));
            if let Some(("make" | "warm" | "fill", name)) = spawn.command.split_once(' ') {
                let exports = format!("{}={name}\n", wanted.to_uppercase());
                assert!(self.sim.spawner.print_to_slot(spawn.pid, &exports));
            }
            self.sim.finish(spawn.pid, 0);
            self.pass(1);
            spawn
        }

        fn job(&self, step: &str) -> JobId {
            let mut jobs = self.engine.jobs.values();
            let job = jobs.find(|job| job.shard.as_ref().is_some_and(|shard| shard.step == step));
            job.unwrap().spec.id.clone()
        }

        fn passed(&self, id: &RequestId) -> bool {
            matches!(
                &self.engine.requests[id].result,
                Some(RequestResult::Gate(gate)) if gate.outcome == Outcome::Passed
            )
        }
    }

    fn kind(command: &str) -> &str {
        command.split(' ').next().unwrap()
    }

    const LOG_CONFIG: &str = "[logs]\nmax_bytes = '4KiB'\n";

    fn assert_capped_log(world: &World, spawn: &FakeSpawn, path: &Path) {
        let spawner = &world.sim.spawner;
        assert!(spawn.capture.is_none());
        assert!(spawner.push_output(spawn.pid, Channel::Stdout, b"out\n"));
        assert!(!spawner.push_output(spawn.pid, Channel::Stderr, &[b'x'; 8192]));
        assert!(!spawner.push_output(spawn.pid, Channel::Stdout, b"later"));
        world.sim.finish(spawn.pid, 3);
        let exit = spawner.read_exit(&spawn.exit_file).unwrap().unwrap();
        assert_eq!(exit.exit_code, Some(3));
        assert!(exit.output_lost);
        let notice =
            "\nairspace: log cut at 4KiB; the job keeps running and later output is dropped\n";
        let expected = format!("out\n{}{notice}", "x".repeat(4092));
        assert_eq!(std::fs::read_to_string(path).unwrap(), expected);
    }

    #[test]
    fn a_teardown_gets_the_passed_variables_of_its_setup_also_after_a_restart() {
        let declaration = "version = 1\n[resources.db]\nsetup = 'make {name}'\nteardown = 'drop {name}'\n[steps.unit]\nrun = 'unit'\nuses = ['db']\n[gates]\ndefault = ['unit']\n";
        for (restart, forgotten) in [(false, false), (true, false), (false, true)] {
            let mut machine = "[resources]\nidle_teardown = '1ms'\n".to_owned();
            if forgotten {
                machine.push_str("[client]\npass_env = ['DOCKER_HOST']\n");
            }
            let mut world = World::new(&machine, declaration);
            let caller_env = BTreeMap::from([
                ("HOME".into(), "/homes/caller".into()),
                ("DOCKER_HOST".into(), "tcp://caller.test:2375".into()),
            ]);
            let options = RequestOptions {
                caller_env: caller_env.clone(),
                ..RequestOptions::default()
            };
            let request = world.sim.gate(Guard::Off);
            let id = world.engine.submit_gate_with(request, &options).unwrap();
            world.pass(1);
            world.succeed("make");
            if restart {
                world = world.restart();
            }
            world.succeed("unit");
            if forgotten {
                world.engine.jobs.retain(|_, job| job.spec.request != id);
                world.engine.requests.remove(&id);
            }
            world.pass(1_000);
            let spawns = world.sim.spawner.spawns();
            let teardown = spawns.iter().find(|spawn| kind(&spawn.command) == "drop");
            assert_eq!(
                teardown.unwrap().env,
                caller_env,
                "restart: {restart}, forgotten: {forgotten}"
            );
        }
    }

    #[test]
    fn a_gate_folder_record_stays_until_its_folder_is_gone() {
        let declaration = "version = 1\n[steps.unit]\nrun = 'unit'\n[gates]\ndefault = ['unit']\n";
        let mut world = World::new("", declaration);
        let id = world.submit();
        world.pass(1);
        world.succeed("unit");
        // Not a job temp folder, so it is left where it is.
        let kept = world.sim.dir.path().join("kept");
        std::fs::create_dir(&kept).unwrap();
        let record = world.engine.run_dir(&id).join("gatedir.json");
        std::fs::write(&record, serde_json::to_vec(&kept).unwrap()).unwrap();

        world.engine.remove_gate_folder(&id);
        assert!(record.exists());

        std::fs::remove_dir(kept).unwrap();
        world.engine.remove_gate_folder(&id);
        assert!(!record.exists());
    }

    #[test]
    fn a_gate_shard_log_stops_at_the_cap() {
        let declaration = "version = 1\n[steps.unit]\nrun = 'unit'\n[gates]\ndefault = ['unit']\n";
        let mut world = World::new(LOG_CONFIG, declaration);
        world.submit();
        world.pass(1);
        let spawn = world.sim.spawner.spawns().pop().unwrap();
        let log = world
            .engine
            .log_path(&world.engine.jobs[&world.job("unit")]);
        assert_capped_log(&world, &spawn, &log);
    }

    #[test]
    fn a_teardown_hook_log_stops_at_the_cap() {
        let declaration = "version = 1\n[resources.db]\nsetup = 'make {name}'\n\
             teardown = 'drop {name}'\n[steps.unit]\nrun = 'unit'\nuses = ['db']\n\
             [gates]\ndefault = ['unit']\n";
        let config = format!("{LOG_CONFIG}[resources]\nidle_teardown = '1ms'\n");
        let mut world = World::new(&config, declaration);
        world.submit();
        world.pass(1);
        world.succeed("make");
        world.succeed("unit");
        world.pass(2);
        assert_eq!(world.running(), ["drop"]);
        let spawn = world.sim.spawner.spawns().pop().unwrap();
        let log = spawn
            .exit_file
            .with_extension("")
            .with_extension("teardown.log");
        assert_capped_log(&world, &spawn, &log);
    }

    const PAGE: usize = 4096;

    // Linux gives small pipes to a user who holds many, so these tests force the smallest.
    fn one_page_capture() -> (SetupCapture, std::fs::File) {
        let (capture, writer) = SetupCapture::pipe().unwrap();
        rustix::pipe::fcntl_setpipe_size(&writer, PAGE).unwrap();
        (capture, writer.into())
    }

    #[test]
    fn a_setup_without_a_slot_may_print_64_kib_and_not_a_byte_more() {
        let limit = 64 * 1024;
        for (length, expected) in [
            (limit, Ok(limit)),
            (limit + 1, Err("setup stdout exceeds 64 KiB")),
        ] {
            let (mut capture, mut writer) = one_page_capture();
            for part in vec![b'x'; length].chunks(PAGE) {
                writer.write_all(part).unwrap();
                capture.drain();
            }
            drop(writer);
            capture.drain();
            assert_eq!(capture.finish().map(|bytes| bytes.len()), expected);
        }
    }

    #[test]
    fn a_setup_that_prints_too_much_into_the_pipe_starts_no_shard() {
        let limit = 64 * 1024;
        for (length, next) in [(limit, "unit"), (limit + 1, "drop")] {
            let sim = Sim::new("", None);
            sim.declaration(
                "version = 1\n[resources.db]\nsetup = 'make {name}'\nteardown = 'drop {name}'\n\
                 [steps.unit]\nrun = 'unit'\nuses = ['db']\n[gates]\ndefault = ['unit']\n",
            );
            let mut engine = Engine::open(sim.deps()).unwrap();
            let id = engine.submit_gate(sim.gate(Guard::Off)).unwrap();
            sim.tick(&mut engine, 1);
            // The fake prints before the daemon reads, and no pipe holds this much at once.
            let (capture, mut writer) = one_page_capture();
            let hook = &mut engine.hooks[0];
            assert!(matches!(hook.exports, Exports::Pipe(_)));
            hook.exports = Exports::Pipe(capture);
            let exports = format!("DSN={}\n", "x".repeat(length - "DSN=\n".len()));
            for part in exports.as_bytes().chunks(PAGE) {
                writer.write_all(part).unwrap();
                sim.tick(&mut engine, 1);
            }
            drop(writer);
            sim.finish(sim.spawner.running()[0], 0);
            sim.tick(&mut engine, 1);

            let spawns = sim.spawner.spawns();
            let kinds: Vec<_> = spawns.iter().map(|spawn| kind(&spawn.command)).collect();
            assert_eq!(kinds, ["make", next]);
            if length > limit {
                let Some(RequestResult::Gate(gate)) = &engine.requests[&id].result else {
                    panic!("the request has not ended");
                };
                assert_eq!(gate.outcome, Outcome::ResourceInterrupted);
                let details = gate.resource_interruptions.iter();
                let details: Vec<_> = details.map(|end| end.detail.as_str()).collect();
                assert_eq!(details, ["setup stdout exceeds 64 KiB"]);
            }
        }
    }

    /// The commands of a gate and how its last step was launched, without what differs between any
    /// two runs. The daemon is restarted while each of the named commands runs.
    fn launch_with_restarts_during(restarts: &[&str]) -> (Vec<String>, FakeSpawn) {
        let mut world = World::new(
            "[resources]\nidle_teardown = '1s'\n",
            "version = 1\n[resources.db]\nsetup = 'make {name}'\nteardown = 'drop {name}'\n\
             [resources.cache]\nsetup = 'warm {name}'\nteardown = 'cool {name}'\n\
             [resources.index]\nsetup = 'fill {name}'\nteardown = 'empty {name}'\n\
             [resources.web]\nports = 2\n\
             [steps.before]\nrun = 'before'\nuses = ['db']\n\
             [steps.unit]\nrun = 'unit {name} {port_base}'\nneeds = ['before']\n\
             uses = ['db', 'cache', 'index', 'web']\nthreads = '1..3'\n\
             env = { TARGET = '{name}' }\n[gates]\ndefault = ['unit']\n",
        );
        let id = world.submit();
        world.pass(1);
        for command in ["make", "before", "warm", "fill"] {
            if restarts.contains(&command) {
                world = world.restart();
            }
            // Longer than an instance that nobody holds is kept.
            for ms in [1, 1000, 1000] {
                world.pass(ms);
            }
            world.succeed(command);
        }
        let mut unit = world.succeed("unit");
        assert!(world.passed(&id), "{restarts:?}");

        let commands = world.commands();
        let slug = commands[0].strip_prefix("make ").unwrap();
        let slug = slug.strip_suffix("_db_0").unwrap();
        let repo = world.sim.repo.to_str().unwrap();
        let general = |text: &str| text.replace(slug, "slug").replace(repo, "/repo");
        unit.command = general(&unit.command);
        unit.cwd = general(unit.cwd.to_str().unwrap()).into();
        unit.env
            .retain(|name, _| !name.ends_with("TMPDIR") && name != "AIRSPACE_GATEDIR");
        for value in unit.env.values_mut() {
            *value = general(value);
        }
        (commands.iter().map(|text| general(text)).collect(), unit)
    }

    #[test]
    fn a_restart_during_any_setup_changes_nothing_about_the_launch() {
        let (commands, unit) = launch_with_restarts_during(&[]);
        assert_eq!(unit.command, "unit slug_db_0 20000");
        for (name, value) in [
            ("AIRSPACE_NAME", "slug_db_0"),
            ("TARGET", "slug_db_0"),
            ("MAKE", "slug_db_0"),
            ("WARM", "slug_cache_0"),
            ("FILL", "slug_index_0"),
            ("AIRSPACE_THREADS", "3"),
        ] {
            assert_eq!(unit.env[name], value, "{name}");
        }
        for restarts in [
            &["make"][..],
            &["warm"],
            &["fill"],
            &["warm", "fill"],
            &["make", "before", "warm", "fill"],
        ] {
            let (resumed_commands, resumed) = launch_with_restarts_during(restarts);
            assert_eq!(resumed_commands, commands, "{restarts:?}");
            assert_eq!(resumed.command, unit.command, "{restarts:?}");
            assert_eq!(resumed.env, unit.env, "{restarts:?}");
            assert_eq!(resumed.cwd, unit.cwd, "{restarts:?}");
            assert_eq!(resumed.affinity, unit.affinity, "{restarts:?}");
        }
    }

    #[test]
    fn a_shard_that_sets_up_its_first_resource_last_still_goes_by_its_name() {
        let resources = "version = 1\n[resources.db]\nsetup = 'make {name}'\n\
             teardown = 'drop {name}'\n[resources.cache]\nsetup = 'warm {name}'\n";
        for restart_again in [false, true] {
            let only_db = "[steps.unit]\nrun = 'unit'\nuses = ['db']\n[gates]\n\
                 default = ['unit']\n";
            let mut world = World::new("", &format!("{resources}{only_db}"));
            world.submit();
            world.pass(1);
            world.succeed("make");
            world.succeed("unit");
            let both = only_db.replace("['db']", "['db', 'cache']");
            world.sim.declaration(&format!("{resources}{both}"));
            let id = world.submit();
            world.pass(1);
            assert_eq!(world.running(), ["warm"]);

            // The request that has the exports of `db` is finished, so they are not kept.
            world = world.restart();
            world.pass(1);
            world.succeed("drop");
            world.succeed("warm");
            assert_eq!(world.running(), ["make"]);
            if restart_again {
                world = world.restart();
                world.pass(1);
            }
            world.succeed("make");
            let unit = world.succeed("unit");
            assert!(unit.env["AIRSPACE_NAME"].ends_with("_db_0"));
            assert_eq!(unit.env["MAKE"], unit.env["AIRSPACE_NAME"]);
            assert!(unit.env["WARM"].ends_with("_cache_0"));
            assert!(world.passed(&id));
            assert_eq!(world.commands().len(), 6, "{:?}", world.commands());
        }
    }

    #[test]
    fn a_setup_gets_a_slot_while_another_request_uses_the_instance_that_had_it() {
        let declaration = "version = 1\n[resources.db]\nsetup = 'make {name}'\n\
             teardown = 'drop {name}'\npool = 2\n[steps.unit]\nrun = 'unit'\nuses = ['db']\n\
             [gates]\ndefault = ['unit']\n";
        for (during, after) in [(false, false), (true, false), (false, true)] {
            let mut world = World::new("", declaration);
            let first = world.submit();
            world.pass(1);
            world.sim.spawner.refuse_next_shim();
            let shared = world.succeed("make").command.replace("make ", "");
            assert_eq!(world.running(), [""; 0], "the shard is queued again");

            let second = world.submit();
            world.pass(1);
            assert_eq!(world.running(), ["unit"]);
            for _ in 0..5 {
                world.pass(1000);
            }
            assert_eq!(world.running(), ["unit", "make"]);
            if during {
                world = world.restart();
                world.pass(1);
            }
            let own = world.succeed("make").command.replace("make ", "");
            assert_ne!(own, shared);
            let units = world.sim.spawner.spawns().into_iter();
            let exports: Vec<_> = units
                .filter(|spawn| spawn.command == "unit")
                .map(|spawn| spawn.env["MAKE"].clone())
                .collect();
            assert_eq!(exports, [shared.clone(), own]);
            if after {
                world = world.restart();
                world.pass(1);
            }

            world.succeed("unit");
            assert!(world.passed(&second));
            let dropped = world.commands().contains(&format!("drop {shared}"));
            assert_eq!(dropped, during || after, "its exports are gone");
            world.succeed("unit");
            assert!(world.passed(&first));
        }
    }

    /// The request holds `db_0` in the first case, and nothing in the second. Each instance has one
    /// of its two slots.
    #[test]
    fn a_slot_is_taken_from_an_instance_the_request_does_not_hold_and_an_idle_one_goes_last() {
        let one_step = "version = 1\n[resources.db]\nsetup = 'make {name}'\n\
             teardown = 'drop {name}'\npool = 2\n[steps.unit]\nrun = 'unit'\nuses = ['db']\n";
        for other_leased in [false, true] {
            let mut world = World::new(
                "",
                &format!(
                    "{one_step}[steps.after]\nrun = 'after'\nuses = ['db']\nneeds = ['unit']\n\
                     [gates]\ndefault = ['after']\n"
                ),
            );
            let owner = world.submit();
            world.pass(1);
            world.sim.spawner.refuse_next_shim();
            world.succeed("make");
            let one_shard = format!("{one_step}[gates]\ndefault = ['unit']\n");
            world.sim.declaration(&one_shard);
            world.submit();
            world.pass(1);
            for _ in 0..5 {
                world.pass(1000);
            }
            assert_eq!(world.running(), ["unit", "make"]);
            world.sim.spawner.refuse_next_shim();
            world.succeed("make");
            world.succeed("unit");
            for _ in 0..5 {
                world.pass(1000);
            }
            assert_eq!(world.running(), ["unit"]);
            let job = world.job("unit");
            assert!(world.engine.jobs[&job].instances[0].ends_with("_db_0"));
            if other_leased {
                world.submit();
                world.pass(1);
                world.sim.spawner.refuse_next_shim();
                world.succeed("unit");
                assert_eq!(world.running(), ["unit"]);
                let job = world.job("after");
                assert_eq!(world.engine.jobs[&job].instances, [""; 0]);
            }
            let (_, slot) = world.engine.claim_slot(&owner, "new").unwrap().unwrap();
            assert_eq!(slot, 1, "{other_leased}");
        }
    }

    #[test]
    fn a_shard_queued_again_after_its_setup_waits_for_its_resources_after_a_restart() {
        let declaration = "version = 1\n[resources.db]\nsetup = 'make {name}'\n\
             teardown = 'drop {name}'\n[resources.licence]\ncapacity = 1\n\
             [steps.first]\nrun = 'first'\nuses = ['db', 'licence']\n\
             [steps.second]\nrun = 'second'\nuses = ['licence']\n\
             [gates]\ndefault = ['first', 'second']\n";
        let mut world = World::new("", declaration);
        let id = world.submit();
        world.pass(1);
        assert_eq!(world.running(), ["make"]);
        world.sim.spawner.refuse_next_shim();
        world.succeed("make");
        world.pass(1);
        assert_eq!(world.running(), ["second"]);

        world = world.restart();
        for _ in 0..3 {
            world.pass(1);
        }
        assert_eq!(world.running(), ["second"], "both have the one licence");
        world.succeed("second");
        world.pass(1);
        let first = world.succeed("first");
        assert!(first.env["MAKE"].ends_with("_db_0"));
        assert!(world.passed(&id));
        assert_eq!(world.commands().len(), 3, "{:?}", world.commands());
    }

    #[test]
    fn a_shard_queued_again_between_two_setups_waits_for_its_resources_after_a_restart() {
        let resources = "version = 1\n[resources.cache]\nsetup = 'warm {name}'\n\
             teardown = 'cool {name}'\n[resources.db]\nsetup = 'make {name}'\n\
             teardown = 'drop {name}'\n[resources.licence]\ncapacity = 1\n";
        let only_db = format!(
            "{resources}[steps.unit]\nrun = 'unit'\nuses = ['db']\n[gates]\ndefault = ['unit']\n"
        );
        let mut world = World::new("[resources]\nidle_teardown = '1s'\n", &only_db);
        world.submit();
        world.pass(1);
        world.succeed("make");
        world.succeed("unit");

        world.sim.declaration(&format!(
            "{resources}[steps.first]\nrun = 'first'\nuses = ['cache', 'db', 'licence']\n\
             [steps.second]\nrun = 'second'\nuses = ['licence']\n\
             [gates]\ndefault = ['first', 'second']\n"
        ));
        let id = world.submit();
        world.pass(1);
        assert_eq!(world.running(), ["warm"]);
        world.pass(1000);
        assert_eq!(world.running(), ["warm", "drop"]);
        world.succeed("warm");
        world.pass(1);
        assert_eq!(world.running(), ["drop", "second"]);

        world = world.restart();
        world.succeed("drop");
        world.pass(1);
        assert_eq!(world.running(), ["second"], "both have the one licence");
        world.succeed("second");
        world.pass(1);
        world.succeed("make");
        let first = world.succeed("first");
        assert!(first.env["WARM"].ends_with("_cache_0"));
        assert!(world.passed(&id));
    }

    #[test]
    fn a_shard_keeps_its_place_while_the_last_of_its_setups_runs_across_a_restart() {
        let declaration = "version = 1\n[resources.cache]\nsetup = 'warm {name}'\n\
             [resources.db]\nsetup = 'make {name}'\n\
             [steps.unit]\nrun = 'unit'\nuses = ['db', 'cache']\n[gates]\ndefault = ['unit']\n";
        let mut world = World::new("", declaration);
        let id = world.submit();
        world.pass(1);
        world.succeed("make");
        assert_eq!(world.running(), ["warm"]);

        world = world.restart();
        world.pass(1);
        let job = world.job("unit");
        assert!(
            world.engine.jobs[&job].reservation.is_some(),
            "queued again"
        );
        world.succeed("warm");
        let unit = world.succeed("unit");
        assert!(unit.env["MAKE"].ends_with("_db_0"));
        assert!(unit.env["WARM"].ends_with("_cache_0"));
        assert!(world.passed(&id));
        assert_eq!(world.commands().len(), 3);
    }
}
