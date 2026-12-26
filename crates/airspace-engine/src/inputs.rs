//! What a launch needs that is never written to disk, kept in secret memory that the service
//! manager holds, so that it can outlive the daemon.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt;
use std::io;
use std::os::fd::{AsFd as _, OwnedFd};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::SystemTime;

use airspace_decl::ResourceDecl;
use airspace_gate::{GatePlan, ShardEnv};
use airspace_host::{Clock, FdStore, ProtectedError, ProtectedFile, Slot, StoreFdError};
use airspace_model::RequestId;
use airspace_proto::{QueuedSurvivesRestart, Request, RequestOptions};
use airspace_store::LedgerRecord;
use airspace_store::ledger::BootTime;
use jiff::{SignedDuration, Timestamp};
use rustix::rand::{GetRandomFlags, getrandom};
use rustix::time::{ClockId, clock_gettime};
use serde::{Deserialize, Serialize};

use crate::EngineError;
use crate::engine::Engine;
use crate::exec::{HookAction, HookRecord, over_caller_env};
use crate::requests::{Gate, REFUSED_INPUTS, bad};

const FORMAT: u32 = 1;
/// More export slots than this would let one request take most of the daemon's locked memory.
const MAX_REQUEST_SLOTS: u32 = 512;
const NAME_PREFIX: &str = "aq-";
/// With the prefix this stays within the 26 characters the file store takes.
const NAME_RANDOM: usize = 20;
const NAME_ALPHABET: &[u8; 36] = b"abcdefghijklmnopqrstuvwxyz0123456789";

/// Where the files of queued work are held.
pub trait InputStore: Send + Sync {
    /// Returns `Ok` only once the file is confirmed to be held.
    fn put(&self, name: &str, file: ProtectedFile) -> Result<(), InputError>;
    fn get(&self, name: &str) -> Option<Arc<ProtectedFile>>;
    fn release(&self, name: &str);
    fn names(&self) -> Vec<String>;
    /// The clock to keep queue ages and deadlines on, when the engine's own one starts again with
    /// each daemon.
    fn boot_clock(&self) -> Option<Arc<dyn Clock>> {
        None
    }
}

struct BootClock;

impl Clock for BootClock {
    fn now_ms(&self) -> u64 {
        let now = clock_gettime(ClockId::Boottime);
        let seconds = u64::try_from(now.tv_sec).unwrap_or_default();
        let nanos = u64::try_from(now.tv_nsec).unwrap_or_default();
        seconds * 1000 + nanos / 1_000_000
    }

    fn wall(&self) -> SystemTime {
        SystemTime::now()
    }
}

#[derive(Debug)]
pub enum InputError {
    Full,
    Failed(String),
}

impl fmt::Display for InputError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Full => f.write_str("the file store is full"),
            Self::Failed(why) => f.write_str(why),
        }
    }
}

impl std::error::Error for InputError {}

/// Holds environment values: it goes into secret memory only, never into the ledger or a log.
#[derive(Serialize, Deserialize)]
pub struct LaunchInputs {
    pub format: u32,
    pub boot_id: String,
    pub state_dir: PathBuf,
    pub submission_token: Option<String>,
    /// Empty for a request with no submission token.
    pub fingerprint: String,
    pub request: Request,
    /// `caller_env` is the one the launch uses, which a repro takes from its original.
    pub options: RequestOptions,
    pub repro_env: Option<ReproEnv>,
    pub templates: Vec<ShardTemplate>,
    pub hooks: Vec<HookCommands>,
    pub prove: Option<ProvePlan>,
}

/// The environments a repro takes from the request it repeats.
#[derive(Serialize, Deserialize)]
pub struct ReproEnv {
    pub gate: BTreeMap<String, String>,
    pub shard: BTreeMap<String, String>,
    /// The repro's own `caller_env`, which its fingerprint covers although nothing runs under it.
    pub caller_env: BTreeMap<String, String>,
}

#[derive(Serialize, Deserialize)]
pub struct ShardTemplate {
    pub step: String,
    pub id: u32,
    pub env: BTreeMap<String, String>,
    /// Already rendered, so used verbatim.
    pub recorded: bool,
}

#[derive(Serialize, Deserialize)]
pub struct HookCommands {
    pub resource: String,
    pub setup: String,
    pub teardown: Option<String>,
    pub pool: u32,
}

#[derive(Serialize, Deserialize)]
pub struct ProvePlan {
    pub step: String,
    pub unit: String,
    /// The shard environments of each run, which the stored gate plan leaves out.
    pub plans: Vec<Vec<ShardTemplate>>,
}

/// The export slots a gate can use at once: for each resource with a setup hook, the smaller of
/// its pool and the shards that use it.
pub fn slots_needed(gate: &GatePlan, resources: &BTreeMap<String, ResourceDecl>) -> u32 {
    resources
        .iter()
        .filter_map(|(name, resource)| {
            let ResourceDecl::Hooked { pool, .. } = resource else {
                return None;
            };
            let users = gate
                .steps
                .iter()
                .flat_map(|step| &step.shards)
                .filter(|shard| shard.uses.contains(name))
                .count();
            Some((*pool).min(u32::try_from(users).unwrap_or(u32::MAX)))
        })
        .fold(0, u32::saturating_add)
}

fn templates(plan: &GatePlan) -> Vec<ShardTemplate> {
    plan.steps
        .iter()
        .flat_map(|step| &step.shards)
        .map(|shard| {
            let (env, recorded) = match &shard.env {
                ShardEnv::Declared(env) => (env, false),
                ShardEnv::Recorded(env) => (env, true),
            };
            ShardTemplate {
                step: shard.step.clone(),
                id: shard.id.0,
                env: env.clone(),
                recorded,
            }
        })
        .collect()
}

/// Puts back what a stored plan leaves out. False when the two are not of the same gate.
pub(crate) fn refill(gate: &mut Gate, inputs: &LaunchInputs) -> bool {
    if !refill_plan(&mut gate.plan, &inputs.templates) {
        return false;
    }
    let proves = match (&mut gate.prove, &inputs.prove) {
        (None, None) => true,
        (Some(prove), Some(stored)) => {
            prove.step == stored.step
                && prove.unit == stored.unit
                && prove.plans.len() == stored.plans.len()
                && prove
                    .plans
                    .iter_mut()
                    .zip(&stored.plans)
                    .all(|(plan, templates)| refill_plan(plan, templates))
        }
        _ => false,
    };
    proves
        && gate.resources.iter_mut().all(|(name, resource)| {
            let ResourceDecl::Hooked {
                setup,
                teardown,
                pool,
            } = resource
            else {
                return true;
            };
            let stored = inputs
                .hooks
                .iter()
                .find(|hook| hook.resource == *name && hook.pool == *pool);
            if let Some(hook) = stored {
                setup.clone_from(&hook.setup);
                teardown.clone_from(&hook.teardown);
            }
            stored.is_some()
        })
}

fn refill_plan(plan: &mut GatePlan, templates: &[ShardTemplate]) -> bool {
    let mut templates = templates.iter();
    let filled = plan
        .steps
        .iter_mut()
        .flat_map(|step| &mut step.shards)
        .all(|shard| {
            let Some(template) = templates
                .next()
                .filter(|template| template.step == shard.step && template.id == shard.id.0)
            else {
                return false;
            };
            let env = template.env.clone();
            shard.env = if template.recorded {
                ShardEnv::Recorded(env)
            } else {
                ShardEnv::Declared(env)
            };
            true
        });
    filled && templates.next().is_none()
}

/// A serialized copy of the inputs, cleared when dropped.
struct Wiped(Vec<u8>);

impl Drop for Wiped {
    fn drop(&mut self) {
        self.0.fill(0);
        std::hint::black_box(&self.0);
    }
}

struct Length(usize);

impl io::Write for Length {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0 += bytes.len();
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Sized before it is written, because a buffer that grows leaves copies behind.
fn serialize(inputs: &LaunchInputs) -> Result<Wiped, serde_json::Error> {
    let mut length = Length(0);
    serde_json::to_writer(&mut length, inputs)?;
    let mut buffer = Wiped(Vec::with_capacity(length.0));
    serde_json::to_writer(&mut buffer.0, inputs)?;
    Ok(buffer)
}

fn new_name() -> io::Result<String> {
    let mut bytes = [0_u8; NAME_RANDOM];
    let mut filled = 0;
    while filled < bytes.len() {
        match getrandom(&mut bytes[filled..], GetRandomFlags::empty()) {
            Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(count) => filled += count,
            Err(rustix::io::Errno::INTR) => {}
            Err(error) => return Err(error.into()),
        }
    }
    let random = bytes
        .iter()
        .map(|byte| char::from(NAME_ALPHABET[usize::from(*byte) % NAME_ALPHABET.len()]));
    Ok(NAME_PREFIX.chars().chain(random).collect())
}

fn not_kept(why: impl fmt::Display) -> EngineError {
    EngineError::Internal(format!("cannot keep the launch inputs safe: {why}"))
}

/// The store kept in systemd's file descriptor store.
pub struct ServiceStore {
    fds: FdStore,
    held: Mutex<BTreeMap<String, Arc<ProtectedFile>>>,
    /// Names whose removal failed. A name is never used again, so sending it again is safe.
    unremoved: Mutex<BTreeSet<String>>,
}

impl ServiceStore {
    /// Takes back the files of queued work from what the service manager passed in. Files under
    /// other names are not this store's, and stay as they are.
    pub fn new(fds: FdStore, passed: Vec<(String, OwnedFd)>) -> Self {
        let store = Self {
            fds,
            held: Mutex::default(),
            unremoved: Mutex::default(),
        };
        for (name, fd) in passed {
            if !name.starts_with(NAME_PREFIX) {
                continue;
            }
            match ProtectedFile::from_fd(fd) {
                Ok(file) => {
                    store.held().insert(name, Arc::new(file));
                }
                Err(error) => {
                    eprintln!("airspace: warning: dropping {name}: {error}");
                    store.remove(&name);
                }
            }
        }
        store
    }

    fn held(&self) -> MutexGuard<'_, BTreeMap<String, Arc<ProtectedFile>>> {
        self.held.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn remove(&self, name: &str) {
        let mut unremoved = self
            .unremoved
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if !self.send_removal(name) {
            unremoved.insert(name.to_owned());
            return;
        }
        // Retried only after the manager answers, and up to the first failure, to bound the wait.
        while unremoved
            .first()
            .is_some_and(|missed| self.send_removal(missed))
        {
            unremoved.pop_first();
        }
    }

    fn send_removal(&self, name: &str) -> bool {
        let sent = self.fds.remove(name);
        if let Err(error) = &sent {
            eprintln!("airspace: warning: cannot remove {name} from the file store: {error}");
        }
        sent.is_ok()
    }
}

impl InputStore for ServiceStore {
    fn put(&self, name: &str, file: ProtectedFile) -> Result<(), InputError> {
        let inode = file
            .inode()
            .map_err(|error| InputError::Failed(error.to_string()))?;
        match self.fds.store(name, file.as_fd(), inode) {
            Ok(()) => {
                self.held().insert(name.to_owned(), Arc::new(file));
                Ok(())
            }
            Err(StoreFdError::Full) => Err(InputError::Full),
            Err(error) => {
                // An unconfirmed file may have been kept all the same.
                self.remove(name);
                Err(InputError::Failed(error.to_string()))
            }
        }
    }

    fn get(&self, name: &str) -> Option<Arc<ProtectedFile>> {
        self.held().get(name).cloned()
    }

    fn release(&self, name: &str) {
        self.held().remove(name);
        self.remove(name);
    }

    fn names(&self) -> Vec<String> {
        self.held().keys().cloned().collect()
    }

    fn boot_clock(&self) -> Option<Arc<dyn Clock>> {
        Some(Arc::new(BootClock))
    }
}

/// The engine's record of which request owns which file.
pub(crate) struct Keeping {
    pub(crate) store: Option<Arc<dyn InputStore>>,
    /// Why there is no store.
    why_not: String,
    entries: BTreeMap<RequestId, String>,
    setups: BTreeMap<String, SetupOwner>,
}

/// Whose environment set a pool instance up, which its teardown runs under too.
struct SetupOwner {
    request: RequestId,
    /// Where that request's file has the exports of the instance.
    slot: Option<u32>,
}

impl Keeping {
    pub(crate) fn new(store: Option<Arc<dyn InputStore>>, in_process: bool) -> Self {
        let why_not = if in_process {
            "no daemon is running, so this process holds the work"
        } else {
            "the daemon has no file store for secret memory"
        };
        Self {
            store,
            why_not: why_not.into(),
            entries: BTreeMap::new(),
            setups: BTreeMap::new(),
        }
    }

    pub(crate) fn record(&mut self, id: RequestId, name: String) {
        self.entries.insert(id, name);
    }
}

impl Engine {
    /// Says in `status` and `doctor` why this engine was opened without a store.
    pub fn queued_work_is_not_kept(&mut self, reason: String) {
        self.keeping.why_not = reason;
    }

    pub(crate) fn restart_survival(&self) -> QueuedSurvivesRestart {
        let ok = self.keeping.store.is_some();
        QueuedSurvivesRestart {
            ok,
            reason: (!ok).then(|| self.keeping.why_not.clone()),
        }
    }

    /// Stores what `request` needs to launch, and returns the name to record with it. Without a
    /// store there is nothing to name.
    pub(crate) fn keep_inputs(
        &mut self,
        request: &Request,
        options: &RequestOptions,
        gate: Option<&Gate>,
        caller_env: &BTreeMap<String, String>,
    ) -> Result<Option<String>, EngineError> {
        let Some(store) = self.keeping.store.clone() else {
            return Ok(None);
        };
        // Makes room before the store is asked, so that finished work never refuses new work.
        self.release_inputs();
        let slots = gate.map_or(0, |gate| {
            let plans = gate.prove.iter().flat_map(|prove| &prove.plans);
            plans
                .chain([&gate.plan])
                .map(|plan| slots_needed(plan, &gate.resources))
                .max()
                .unwrap_or_default()
        });
        if slots > MAX_REQUEST_SLOTS {
            return Err(bad(format!(
                "the request needs {slots} setup exports, over the limit of {MAX_REQUEST_SLOTS}"
            )));
        }
        let payload =
            serialize(&self.launch_inputs(request, options, gate, caller_env)).map_err(not_kept)?;
        let file = ProtectedFile::create(&payload.0, slots).map_err(|error| match error {
            ProtectedError::PayloadTooLarge(_) => {
                bad("the request's environment and commands are over 2 MiB")
            }
            other => not_kept(other),
        })?;
        let name = new_name()?;
        match store.put(&name, file) {
            Ok(()) => Ok(Some(name)),
            Err(InputError::Full) => Err(EngineError::InputsFull),
            Err(error) => Err(not_kept(error)),
        }
    }

    fn launch_inputs(
        &self,
        request: &Request,
        options: &RequestOptions,
        gate: Option<&Gate>,
        caller_env: &BTreeMap<String, String>,
    ) -> LaunchInputs {
        LaunchInputs {
            format: FORMAT,
            boot_id: self.boot_id.clone(),
            state_dir: self.deps.state_dir.clone(),
            submission_token: request.submission_token().map(str::to_owned),
            fingerprint: request.fingerprint_with(options).unwrap_or_default(),
            request: request.clone(),
            options: RequestOptions {
                caller_env: caller_env.clone(),
                ..options.clone()
            },
            repro_env: self.repro_env(request, options),
            templates: gate.map_or_else(Vec::new, |gate| templates(&gate.plan)),
            hooks: gate.map_or_else(Vec::new, |gate| {
                gate.resources
                    .iter()
                    .filter_map(|(name, resource)| match resource {
                        ResourceDecl::Hooked {
                            setup,
                            teardown,
                            pool,
                        } => Some(HookCommands {
                            resource: name.clone(),
                            setup: setup.clone(),
                            teardown: teardown.clone(),
                            pool: *pool,
                        }),
                        ResourceDecl::Ports { .. } | ResourceDecl::Capacity { .. } => None,
                    })
                    .collect()
            }),
            prove: gate
                .and_then(|gate| gate.prove.as_ref())
                .map(|prove| ProvePlan {
                    step: prove.step.clone(),
                    unit: prove.unit.clone(),
                    plans: prove.plans.iter().map(templates).collect(),
                }),
        }
    }

    fn repro_env(&self, request: &Request, options: &RequestOptions) -> Option<ReproEnv> {
        let Request::SubmitRepro {
            id, step, shard, ..
        } = request
        else {
            return None;
        };
        let id = RequestId(id.clone());
        let gate = match self.root_request(&id).map(|root| &root.request) {
            Some(Request::SubmitGate { env, .. }) => env.clone(),
            _ => BTreeMap::new(),
        };
        let shard = self
            .requests
            .get(&id)
            .and_then(|original| original.gate.as_ref())
            .and_then(|original| {
                original.manifest.shards.iter().find(|item| {
                    item.shard == *shard && step.as_ref().is_none_or(|step| &item.step == step)
                })
            })
            .map(|item| item.env.clone())
            .unwrap_or_default();
        Some(ReproEnv {
            gate,
            shard,
            caller_env: options.caller_env.clone(),
        })
    }

    /// Frees a file whose request was never recorded, or was recorded and then given up.
    pub(crate) fn discard_inputs(&self, name: Option<&str>) {
        if let (Some(store), Some(name)) = (&self.keeping.store, name) {
            store.release(name);
        }
    }

    pub(crate) fn discard_inputs_of(&mut self, id: &RequestId) {
        let name = self.keeping.entries.remove(id);
        self.discard_inputs(name.as_deref());
    }

    /// Has to see each setup hook before the poll that reaps it.
    pub(crate) fn note_setups(&mut self) {
        for hook in &self.hooks {
            if let HookAction::Setup { job, instance } = &hook.action
                && let Some(job) = self.jobs.get(job)
            {
                let owner = SetupOwner {
                    request: job.spec.request.clone(),
                    slot: hook.slot(),
                };
                self.keeping.setups.insert(instance.clone(), owner);
            }
        }
    }

    /// Takes over what an earlier daemon recorded of an instance's setup.
    pub(crate) fn note_recorded_setup(&mut self, instance: &str, record: &HookRecord) {
        if let Some(request) = &record.request {
            let owner = SetupOwner {
                request: request.clone(),
                slot: record.slot,
            };
            self.keeping.setups.insert(instance.to_owned(), owner);
        }
    }

    pub(crate) fn setup_owner(&self, instance: &str) -> Option<RequestId> {
        let owner = self.keeping.setups.get(instance)?;
        Some(owner.request.clone())
    }

    fn file_of(&self, request: &RequestId) -> Option<Arc<ProtectedFile>> {
        let name = self.keeping.entries.get(request)?;
        self.keeping.store.as_ref()?.get(name)
    }

    /// An empty slot for the exports of a setup, or `None` when its request has no file. The file
    /// has slots for what the shards of the request can hold, but instances it set up and let go of
    /// can still have some of them.
    pub(crate) fn claim_slot(
        &mut self,
        request: &RequestId,
        instance: &str,
    ) -> Result<Option<(Arc<ProtectedFile>, u32)>, EngineError> {
        // An instance set up a moment ago may not have been noted yet.
        self.note_setups();
        let Some(file) = self.file_of(request) else {
            return Ok(None);
        };
        let setups = self.keeping.setups.iter();
        let taken: BTreeSet<u32> = setups
            .filter(|(name, owner)| {
                *name != instance && owner.request == *request && self.pools.is_live(name)
            })
            .filter_map(|(_, owner)| owner.slot)
            .collect();
        let mut slot = (0..=u32::MAX).find(|slot| !taken.contains(slot)).unwrap();
        let mut cleared = file.clear_slot(slot);
        if let Err(ProtectedError::NoSuchSlot(_)) = cleared
            && let Some(given_up) = self.give_up_slot(request)?
        {
            slot = given_up;
            cleared = file.clear_slot(slot);
        }
        cleared
            .map_err(|error| EngineError::Internal(format!("no place for its exports: {error}")))?;
        Ok(Some((file, slot)))
    }

    /// Takes the slot of an instance that `request` set up but does not hold. This daemon has the
    /// exports in memory; the next one sets up a new instance instead.
    fn give_up_slot(&mut self, request: &RequestId) -> Result<Option<u32>, EngineError> {
        let mut own = BTreeSet::new();
        let mut leased = BTreeSet::new();
        for job in self.jobs.values() {
            let instances = self.pools.leased_by(&job.spec.id);
            if job.spec.request == *request {
                own.extend(instances);
            } else {
                leased.extend(instances);
            }
        }
        let setups = self.keeping.setups.iter();
        // An idle instance comes last, because the request can still use it after a restart.
        let given_up = setups
            .filter(|(name, owner)| {
                owner.request == *request && self.pools.is_live(name) && !own.contains(*name)
            })
            .filter_map(|(name, owner)| Some((name.clone(), owner.slot?)))
            .min_by_key(|(name, _)| !leased.contains(name));
        let Some((name, slot)) = given_up else {
            return Ok(None);
        };
        // Before the slot is used again, or a restart gives this instance the exports of another.
        self.amend_setup_record(&name, |setup| setup.slot = None)?;
        self.keeping.setups.get_mut(&name).unwrap().slot = None;
        Ok(Some(slot))
    }

    /// What the setup of an instance printed, once its slot is complete.
    pub(crate) fn stored_exports(&self, instance: &str) -> Option<Vec<u8>> {
        let owner = self.keeping.setups.get(instance)?;
        match self.file_of(&owner.request)?.read_slot(owner.slot?) {
            Ok(Slot::Complete(exports)) => Some(exports.to_vec()),
            Ok(Slot::Empty | Slot::Incomplete) | Err(_) => None,
        }
    }

    /// The environment an instance was set up in, from the file of the request it was set up for.
    pub(crate) fn stored_setup_env(&self, instance: &str) -> Option<BTreeMap<String, String>> {
        let request = &self.keeping.setups.get(instance)?.request;
        let state = self.requests.get(request)?;
        let payload = self.file_of(request)?.payload().ok()?;
        let inputs = self
            .check_inputs(&payload, &state.request, state.fingerprint.as_deref())
            .ok()?;
        let env = match (inputs.repro_env, inputs.request) {
            (Some(repro), _) => repro.gate,
            (None, Request::SubmitGate { env, .. }) => env,
            _ => BTreeMap::new(),
        };
        Some(over_caller_env(&inputs.options.caller_env, &env))
    }

    /// Frees the file of every finished request that no job, hook or teardown still needs. A
    /// finish is durable once the request has its result: the ledger is synced before it is set.
    pub(crate) fn release_inputs(&mut self) {
        if self.keeping.store.is_none() {
            return;
        }
        self.note_setups();
        let finished: Vec<RequestId> = self
            .keeping
            .entries
            .keys()
            .filter(|id| {
                self.requests
                    .get(id)
                    .is_none_or(|request| request.result.is_some())
            })
            .cloned()
            .collect();
        if finished.is_empty() {
            return;
        }
        let mut instances: BTreeSet<String> = self
            .pools
            .records()
            .into_iter()
            .filter(|record| {
                let owner = self.keeping.setups.get(&record.instance);
                record.teardown.is_some()
                    || owner.is_some_and(|owner| owner.slot.is_some())
                        && self.pools.is_live(&record.instance)
            })
            .map(|record| record.instance)
            .collect();
        instances.extend(self.hooks.iter().map(|hook| match &hook.action {
            HookAction::Setup { instance, .. } => instance.clone(),
            HookAction::Teardown(teardown) => teardown.instance.clone(),
        }));
        instances.extend(self.recovered_setups.keys().cloned());
        instances.extend(self.orphans.keys().cloned());
        self.keeping
            .setups
            .retain(|instance, _| instances.contains(instance));
        let owners = self.keeping.setups.values();
        let mut busy: BTreeSet<RequestId> = owners.map(|owner| owner.request.clone()).collect();
        busy.extend(
            self.jobs
                .values()
                .filter(|job| job.finished.is_none() || job.running.is_some())
                .map(|job| job.spec.request.clone()),
        );
        for id in finished {
            if !busy.contains(&id) {
                self.discard_inputs_of(&id);
            }
        }
    }

    /// Releases what a start finds in the store that no unfinished request owns.
    pub(crate) fn reclaim_inputs(&mut self) {
        let Some(store) = self.keeping.store.clone() else {
            return;
        };
        let held: BTreeSet<String> = store.names().into_iter().collect();
        self.keeping.entries.retain(|_, name| held.contains(name));
        let owned: BTreeSet<&String> = self.keeping.entries.values().collect();
        for name in held.iter().filter(|name| !owned.contains(name)) {
            store.release(name);
        }
        self.release_inputs();
    }

    /// The stored inputs of every unfinished request that has some, or why they were refused.
    pub(crate) fn stored_inputs(
        &self,
        records: &[LedgerRecord],
        finished: &HashMap<RequestId, Timestamp>,
    ) -> HashMap<RequestId, Result<LaunchInputs, String>> {
        let Some(store) = &self.keeping.store else {
            return HashMap::new();
        };
        records
            .iter()
            .filter_map(|record| {
                let LedgerRecord::RequestSubmitted {
                    id,
                    request,
                    fingerprint,
                    inputs: Some(name),
                    ..
                } = record
                else {
                    return None;
                };
                if finished.contains_key(id) {
                    return None;
                }
                let file = store.get(name)?;
                let checked = file.payload().map_err(|_| "content").and_then(|payload| {
                    self.check_inputs(&payload, request, fingerprint.as_deref())
                });
                Some((id.clone(), checked.map_err(refused)))
            })
            .collect()
    }

    /// The error names the first check that failed.
    fn check_inputs(
        &self,
        payload: &[u8],
        request: &Request,
        fingerprint: Option<&str>,
    ) -> Result<LaunchInputs, &'static str> {
        #[derive(Deserialize)]
        struct Format {
            format: u32,
        }
        // On its own, because the rest of another format may not parse.
        let Format { format } = serde_json::from_slice(payload).map_err(|_| "content")?;
        if format != FORMAT {
            return Err("format");
        }
        let inputs: LaunchInputs = serde_json::from_slice(payload).map_err(|_| "content")?;
        let mut sent = inputs.options.clone();
        if let Some(repro) = &inputs.repro_env {
            sent.caller_env.clone_from(&repro.caller_env);
        }
        let computed = inputs.request.fingerprint_with(&sent);
        // The ledger's copy of the request has no environment values to compare.
        let recorded = |request| airspace_store::record_bytes(request).ok();
        for (check, agrees) in [
            ("boot id", inputs.boot_id == self.boot_id),
            ("state folder", inputs.state_dir == self.deps.state_dir),
            (
                "submission token",
                inputs.submission_token.as_deref() == request.submission_token(),
            ),
            (
                "fingerprint",
                computed.as_deref() == fingerprint
                    && inputs.fingerprint == computed.unwrap_or_default(),
            ),
            ("request", recorded(&inputs.request) == recorded(request)),
        ] {
            if !agrees {
                return Err(check);
            }
        }
        Ok(inputs)
    }

    /// Puts the engine on the clock that its stored times are on.
    pub(crate) fn use_boot_clock(&mut self) {
        if let Some(clock) = self
            .keeping
            .store
            .as_ref()
            .and_then(|store| store.boot_clock())
        {
            self.deps.clock = clock;
            self.refresh_time();
        }
    }

    /// A time of the engine's clock, for the ledger. `None` when no request waits out a restart,
    /// since the clock may then start again with the next daemon.
    pub(crate) fn boot_time(&self, ms: u64) -> Option<BootTime> {
        self.keeping.store.is_some().then(|| BootTime {
            boot_id: self.boot_id.clone(),
            ms,
        })
    }

    /// The other way round, for a time that this engine's clock can place.
    pub(crate) fn engine_ms(&self, at: Option<&BootTime>) -> Option<u64> {
        at.filter(|at| self.keeping.store.is_some() && at.boot_id == self.boot_id)
            .map(|at| at.ms)
    }

    /// What the wall clock would have shown at a past time of the engine's clock.
    pub(crate) fn wall_at(&self, ms: u64) -> Option<Timestamp> {
        let ago = i64::try_from(self.time.ms.saturating_sub(ms)).ok()?;
        self.time
            .wall
            .checked_sub(SignedDuration::from_millis(ago))
            .ok()
    }
}

pub(crate) fn refused(check: &str) -> String {
    format!("{REFUSED_INPUTS}: its {check} does not match, resubmit the request")
}
