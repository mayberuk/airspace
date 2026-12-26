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
    private_dir, remove_if_present, stop_detail,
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
    /// A stopped setup can still end with exit 0, which is no success.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    stop: Option<StopReason>,
}

impl HookRecord {
    pub(crate) fn read(path: &Path) -> Result<Option<Self>, EngineError> {
        match fs::read(path) {
            Ok(bytes) => Ok(Some(serde_json::from_slice(&bytes)?)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error.into()),
        }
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
            stop: self.stop.map(|reason| Stop {
                reason,
                since: now_ms,
                killed: false,
            }),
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
            stop: process.stop.map(|stop| stop.reason),
        };
        atomic_write(&path, &airspace_store::record_bytes(&record)?)?;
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
            return Ok((JobStdio::Log(log), Exports::None, None));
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
    fn teardown_env(&self, instance: &str) -> BTreeMap<String, String> {
        let known = self.pools.gate_env(instance).filter(|env| !env.is_empty());
        let setup_env = known
            .cloned()
            .or_else(|| self.stored_setup_env(instance))
            .unwrap_or_default();
        setup_env
            .into_iter()
            .filter(|(name, _)| matches!(name.as_str(), "HOME" | "PATH"))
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
            let was_stopped = hook.running.stop.is_some();
            let state = self.poll_hook(&mut hook.running, timeout)?;
            if is_setup && !was_stopped && hook.running.stop.is_some() {
                self.record_hook(&hook)?;
            }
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
