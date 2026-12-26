use std::cmp::Reverse;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

use airspace_decl::{ResourceDecl, Substitution, render};
use airspace_model::JobId;

use crate::hooks::{HookError, HookOutput};

const MAX_NAME_LEN: usize = 48;
const SLUG_BASENAME_LEN: usize = 24;

/// The part of a hooked resource declaration the pool needs.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Hook {
    pub setup: String,
    pub teardown: Option<String>,
    pub pool: u32,
}

impl Hook {
    /// `None` unless `decl` is a hooked resource.
    pub fn from_decl(decl: &ResourceDecl) -> Option<Self> {
        match decl {
            ResourceDecl::Hooked {
                setup,
                teardown,
                pool,
            } => Some(Self {
                setup: setup.clone(),
                teardown: teardown.clone(),
                pool: *pool,
            }),
            ResourceDecl::Ports { .. } | ResourceDecl::Capacity { .. } => None,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Acquire {
    Ready {
        instance: String,
        env: Vec<(String, String)>,
    },
    NeedsSetup {
        instance: String,
        setup: String,
    },
    Full,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SetupResult {
    Ready {
        env: Vec<(String, String)>,
    },
    /// `teardown` is `None` when the resource declares no teardown hook.
    Failed {
        error: HookError,
        teardown: Option<Teardown>,
    },
}

/// A teardown command for the engine to run in `repo` and then report with
/// [`Pools::teardown_finished`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Teardown {
    pub repo: String,
    pub resource: String,
    pub instance: String,
    pub command: String,
}

/// An instance as the ledger keeps it. The teardown command is stored rendered because after a
/// crash the declaration it came from may have changed.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct InstanceRecord {
    pub repo: String,
    pub resource: String,
    pub instance: String,
    pub teardown: Option<String>,
}

enum State {
    Setup(JobId),
    Busy {
        job: JobId,
        reusable: bool,
    },
    Idle {
        since_ms: u64,
    },
    /// Kept until the teardown reports back so a new instance never reuses a name that is still
    /// being dropped.
    Tearing,
    /// Idle but set up under another gate environment or caller HOME/PATH. Reserves its name like
    /// `Tearing` but does not count against the pool, or a full pool would refuse the new gate.
    Replaced,
}

struct Instance {
    repo: String,
    resource: String,
    teardown: Option<String>,
    env: Vec<(String, String)>,
    /// The gate environment and caller HOME/PATH of the job that ran the setup. Held in memory
    /// only: the ledger records no environment names or values.
    gate_env: BTreeMap<String, String>,
    state: State,
}

pub struct Pools {
    idle_teardown_ms: u64,
    instances: BTreeMap<String, Instance>,
}

impl Pools {
    pub fn new(idle_teardown: Duration) -> Self {
        Self {
            idle_teardown_ms: u64::try_from(idle_teardown.as_millis()).unwrap_or(u64::MAX),
            instances: BTreeMap::new(),
        }
    }

    /// Leases an instance of `resource` in `repo` to `job`: the most recently idled one set up
    /// under `gate_env` when there is one, else a new one if the pool has room. Idle instances
    /// set up under another environment are torn down, longest idle first, until the new one fits
    /// in the pool; the returned teardowns are for the caller to run.
    pub fn acquire(
        &mut self,
        repo: &str,
        resource: &str,
        hook: &Hook,
        job: &JobId,
        gate_env: &BTreeMap<String, String>,
    ) -> Result<(Acquire, Vec<Teardown>), HookError> {
        let idle = self
            .instances
            .iter()
            .filter(|(_, instance)| {
                instance.repo == repo
                    && instance.resource == resource
                    && instance.gate_env == *gate_env
            })
            .filter_map(|(name, instance)| match instance.state {
                State::Idle { since_ms } => Some((Reverse(since_ms), name)),
                _ => None,
            })
            .min()
            .map(|(_, name)| name.clone());
        if let Some(name) = idle {
            let instance = self
                .instances
                .get_mut(&name)
                .expect("name came from the map");
            instance.state = State::Busy {
                job: job.clone(),
                reusable: true,
            };
            return Ok((
                Acquire::Ready {
                    instance: name,
                    env: instance.env.clone(),
                },
                Vec::new(),
            ));
        }

        if self.in_use(repo, resource) >= hook.pool as usize {
            return Ok((Acquire::Full, Vec::new()));
        }

        let slug = repo_slug(repo);
        let name = (0..=u32::MAX)
            .map(|index| instance_name(&slug, resource, index))
            .find(|name| !self.instances.contains_key(name))
            .expect("fewer instances than names");
        let substitution = Substitution {
            name: Some(name.clone()),
            repo: Some(PathBuf::from(repo)),
            ..Substitution::default()
        };
        let template = |text: &str| {
            render(text, &substitution).map_err(|error| HookError::Template {
                message: format!("resource {resource}: {error}"),
            })
        };
        let setup = template(&hook.setup)?;
        let teardown = hook.teardown.as_deref().map(template).transpose()?;
        let teardowns = self.replace_idle(repo, resource, hook.pool as usize);
        self.instances.insert(
            name.clone(),
            Instance {
                repo: repo.to_owned(),
                resource: resource.to_owned(),
                teardown,
                env: Vec::new(),
                gate_env: gate_env.clone(),
                state: State::Setup(job.clone()),
            },
        );
        Ok((
            Acquire::NeedsSetup {
                instance: name,
                setup,
            },
            teardowns,
        ))
    }

    /// Records the outcome of the setup hook of an instance returned as `NeedsSetup`; `None` when
    /// the instance is not waiting for its setup.
    pub fn setup_finished(&mut self, instance: &str, output: HookOutput) -> Option<SetupResult> {
        let entry = self.instances.get_mut(instance)?;
        let State::Setup(job) = &entry.state else {
            return None;
        };
        let job = job.clone();
        match output.into_env() {
            Ok(env) => {
                entry.env.clone_from(&env);
                entry.state = State::Busy {
                    job,
                    reusable: true,
                };
                Some(SetupResult::Ready { env })
            }
            Err(error) => Some(SetupResult::Failed {
                error,
                teardown: self.condemn(instance),
            }),
        }
    }

    /// Ends a lease. A healthy, reusable instance becomes idle at `now_ms`. An unhealthy
    /// or re-adopted instance is torn down. Ignored when the instance is not leased.
    pub fn release(&mut self, instance: &str, healthy: bool, now_ms: u64) -> Option<Teardown> {
        let entry = self.instances.get_mut(instance)?;
        let State::Busy { reusable, .. } = entry.state else {
            return None;
        };
        if healthy && reusable {
            entry.state = State::Idle { since_ms: now_ms };
            None
        } else {
            self.condemn(instance)
        }
    }

    /// Restores a running job's lease before orphan cleanup. Its exports are lost, so the instance is
    /// torn down when the lease ends.
    pub fn adopt_busy(&mut self, record: &InstanceRecord, job: JobId) {
        let state = State::Busy {
            job,
            reusable: false,
        };
        self.adopt(record, Vec::new(), BTreeMap::new(), state);
    }

    /// Restores an instance whose setup has not been reported yet; [`Pools::setup_finished`] takes
    /// it from there.
    pub fn adopt_setup(
        &mut self,
        record: &InstanceRecord,
        job: JobId,
        gate_env: BTreeMap<String, String>,
    ) {
        self.adopt(record, Vec::new(), gate_env, State::Setup(job));
    }

    /// Restores an instance that is set up and has kept its exports: leased to `job`, or idle since
    /// `now_ms`. It is reused like any other.
    pub fn adopt_ready(
        &mut self,
        record: &InstanceRecord,
        job: Option<JobId>,
        env: Vec<(String, String)>,
        gate_env: BTreeMap<String, String>,
        now_ms: u64,
    ) {
        let state = job.map_or(State::Idle { since_ms: now_ms }, |job| State::Busy {
            job,
            reusable: true,
        });
        self.adopt(record, env, gate_env, state);
    }

    fn adopt(
        &mut self,
        record: &InstanceRecord,
        env: Vec<(String, String)>,
        gate_env: BTreeMap<String, String>,
        state: State,
    ) {
        self.instances
            .entry(record.instance.clone())
            .or_insert_with(|| Instance {
                repo: record.repo.clone(),
                resource: record.resource.clone(),
                teardown: record.teardown.clone(),
                env,
                gate_env,
                state,
            });
    }

    /// Frees the name of an instance whose setup never ran, which leaves nothing to tear down.
    pub fn never_set_up(&mut self, instance: &str) {
        if let Some(Instance {
            state: State::Setup(_),
            ..
        }) = self.instances.get(instance)
        {
            self.instances.remove(instance);
        }
    }

    /// Tears down every idle instance unused for at least `idle_teardown`.
    pub fn idle_expired(&mut self, now_ms: u64) -> Vec<Teardown> {
        let expired: Vec<String> = self
            .instances
            .iter()
            .filter(|(_, instance)| {
                matches!(instance.state, State::Idle { since_ms }
                    if now_ms.saturating_sub(since_ms) >= self.idle_teardown_ms)
            })
            .map(|(name, _)| name.clone())
            .collect();
        expired
            .iter()
            .filter_map(|name| self.condemn(name))
            .collect()
    }

    /// Tears down every recorded instance this process does not track; call it with the ledger's
    /// records at daemon start. An instance already queued for teardown is not returned again.
    pub fn orphans(&mut self, recorded: &[InstanceRecord]) -> Vec<Teardown> {
        let mut teardowns = Vec::new();
        for record in recorded {
            if self.instances.contains_key(&record.instance) {
                continue;
            }
            let Some(command) = &record.teardown else {
                continue;
            };
            self.instances.insert(
                record.instance.clone(),
                Instance {
                    repo: record.repo.clone(),
                    resource: record.resource.clone(),
                    teardown: record.teardown.clone(),
                    env: Vec::new(),
                    gate_env: BTreeMap::new(),
                    state: State::Tearing,
                },
            );
            teardowns.push(Teardown {
                repo: record.repo.clone(),
                resource: record.resource.clone(),
                instance: record.instance.clone(),
                command: command.clone(),
            });
        }
        teardowns
    }

    /// Frees the name of an instance whose teardown has run, whether or not it succeeded.
    pub fn teardown_finished(&mut self, instance: &str) {
        if self
            .instances
            .get(instance)
            .is_some_and(|entry| matches!(entry.state, State::Tearing | State::Replaced))
        {
            self.instances.remove(instance);
        }
    }

    pub fn gate_env(&self, instance: &str) -> Option<&BTreeMap<String, String>> {
        self.instances.get(instance).map(|entry| &entry.gate_env)
    }

    pub fn resource(&self, instance: &str) -> Option<&str> {
        let entry = self.instances.get(instance)?;
        Some(&entry.resource)
    }

    /// Whether the instance is there to be used or is being set up, rather than torn down.
    pub fn is_live(&self, instance: &str) -> bool {
        self.instances
            .get(instance)
            .is_some_and(|entry| !matches!(entry.state, State::Tearing | State::Replaced))
    }

    /// The exports of the set-up instance of `resource` that `job` already has.
    pub fn exports_for(&self, job: &JobId, resource: &str) -> Option<&[(String, String)]> {
        self.instances
            .values()
            .find(|instance| {
                instance.resource == resource
                    && matches!(&instance.state, State::Busy { job: holder, .. } if holder == job)
            })
            .map(|instance| instance.env.as_slice())
    }

    /// How much of the pool of `resource` in `repo` no other job can have now.
    pub fn in_use(&self, repo: &str, resource: &str) -> usize {
        self.instances
            .values()
            .filter(|instance| {
                instance.repo == repo
                    && instance.resource == resource
                    && !matches!(instance.state, State::Idle { .. } | State::Replaced)
            })
            .count()
    }

    pub fn contains(&self, instance: &str) -> bool {
        self.instances.contains_key(instance)
    }

    /// The instances currently leased to `job`, including ones still in setup.
    pub fn leased_by(&self, job: &JobId) -> Vec<String> {
        self.instances
            .iter()
            .filter(|(_, instance)| {
                matches!(&instance.state, State::Setup(holder) | State::Busy { job: holder, .. } if holder == job)
            })
            .map(|(name, _)| name.clone())
            .collect()
    }

    /// Every instance that still exists, for the ledger.
    pub fn records(&self) -> Vec<InstanceRecord> {
        self.instances
            .iter()
            .map(|(name, instance)| InstanceRecord {
                repo: instance.repo.clone(),
                resource: instance.resource.clone(),
                instance: name.clone(),
                teardown: instance.teardown.clone(),
            })
            .collect()
    }

    /// Leaves room for one more instance in a pool of `limit`.
    fn replace_idle(&mut self, repo: &str, resource: &str, limit: usize) -> Vec<Teardown> {
        let mut idle: Vec<(u64, String)> = self
            .instances
            .iter()
            .filter(|(_, instance)| instance.repo == repo && instance.resource == resource)
            .filter_map(|(name, instance)| match instance.state {
                State::Idle { since_ms } => Some((since_ms, name.clone())),
                _ => None,
            })
            .collect();
        idle.sort_unstable();
        let excess = (self.in_use(repo, resource) + idle.len() + 1).saturating_sub(limit);
        idle.into_iter()
            .take(excess)
            .filter_map(|(_, name)| {
                let teardown = self.condemn(&name)?;
                self.instances.get_mut(&name)?.state = State::Replaced;
                Some(teardown)
            })
            .collect()
    }

    fn condemn(&mut self, name: &str) -> Option<Teardown> {
        let entry = self.instances.get_mut(name)?;
        let Some(command) = entry.teardown.clone() else {
            self.instances.remove(name);
            return None;
        };
        entry.state = State::Tearing;
        Some(Teardown {
            repo: entry.repo.clone(),
            resource: entry.resource.clone(),
            instance: name.to_owned(),
            command,
        })
    }
}

/// A short name for a repository path: its sanitised base name plus a hash of the whole path, so
/// two checkouts called `app` get different instances.
pub fn repo_slug(repo: &str) -> String {
    let base = repo.rsplit('/').find(|part| !part.is_empty()).unwrap_or("");
    let mut base = sanitise(base);
    base.truncate(SLUG_BASENAME_LEN);
    format!("{base}_{:08x}", fnv1a(repo.as_bytes()))
}

/// The `[a-z0-9_]` name of one pooled instance, at most 48 characters, stable across restarts. A
/// name that would be longer keeps its index and ends in a hash of the full inputs.
pub fn instance_name(slug: &str, resource: &str, index: u32) -> String {
    let suffix = format!("_{index}");
    let body = format!("{}_{}", sanitise(slug), sanitise(resource));
    if body.len() + suffix.len() <= MAX_NAME_LEN {
        return body + &suffix;
    }
    let digest = fnv1a(format!("{slug}\0{resource}").as_bytes());
    let keep = MAX_NAME_LEN - suffix.len() - "_".len() - 8;
    format!("{}_{digest:08x}{suffix}", &body[..keep])
}

fn sanitise(text: &str) -> String {
    text.chars()
        .map(|ch| match ch {
            'a'..='z' | '0'..='9' => ch,
            'A'..='Z' => ch.to_ascii_lowercase(),
            _ => '_',
        })
        .collect()
}

/// FNV-1a folded to 32 bits: stable across runs and platforms, which `DefaultHasher` is not.
#[allow(clippy::cast_possible_truncation)]
fn fnv1a(bytes: &[u8]) -> u32 {
    let hash = bytes.iter().fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
        (hash ^ u64::from(*byte)).wrapping_mul(0x0100_0000_01b3)
    });
    (hash ^ (hash >> 32)) as u32
}
