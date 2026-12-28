use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use airspace_model::{
    ActiveProfile, Holds, JobId, MachineConfig, Profile, ProfileSource, RequestId, StartsHold,
    ThreadsHold,
};

/// The steering inputs the scheduler reads beside the host snapshot: the active profile with its
/// resolved dials, the holds, and per-gate thread limits.
#[derive(Clone, Debug, PartialEq)]
pub struct Controls {
    pub active: ActiveProfile,
    pub profile: Profile,
    pub holds: Holds,
    pub gate_limits: BTreeMap<RequestId, u32>,
    pub own_limits: OwnLimits,
    default_name: String,
    default_profile: Profile,
    enforced: bool,
    limits_in_force: bool,
}

/// Limits a request or step stated for itself. A job they block claims nothing under the age
/// limit, because free threads would not start it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct OwnLimits {
    /// Threads each request with a CPU limit may still be granted.
    pub threads_left: BTreeMap<RequestId, u32>,
    /// Jobs whose limit cannot be set now.
    pub unsettable: BTreeSet<JobId>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Expired {
    pub profile: Option<ActiveProfile>,
    pub starts: Option<StartsHold>,
    pub threads: Vec<(String, ThreadsHold)>,
}

impl Expired {
    pub fn is_empty(&self) -> bool {
        self.profile.is_none() && self.starts.is_none() && self.threads.is_empty()
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct UnknownProfile(pub String);

impl fmt::Display for UnknownProfile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "unknown profile {:?}", self.0)
    }
}

impl std::error::Error for UnknownProfile {}

impl Controls {
    pub fn new(config: &MachineConfig) -> Self {
        let (default_name, default_profile) = default_of(config);
        Self {
            active: ActiveProfile {
                name: default_name.clone(),
                source: ProfileSource::Default,
                until: None,
            },
            profile: default_profile.clone(),
            holds: Holds::default(),
            gate_limits: BTreeMap::new(),
            own_limits: OwnLimits::default(),
            default_name,
            default_profile,
            enforced: false,
            limits_in_force: false,
        }
    }

    pub fn set_enforced(&mut self, on: bool) {
        self.enforced = on;
    }

    pub fn enforced(&self) -> bool {
        self.enforced
    }

    pub fn use_profile(
        &mut self,
        config: &MachineConfig,
        active: ActiveProfile,
    ) -> Result<(), UnknownProfile> {
        let profile = config
            .profile(&active.name)
            .ok_or_else(|| UnknownProfile(active.name.clone()))?;
        self.profile = profile.clone();
        self.active = active;
        self.limits_in_force = false;
        Ok(())
    }

    /// Makes `profile` active with values the machine file does not hold, so `reconfigure` leaves
    /// them alone.
    pub fn use_limits(&mut self, active: ActiveProfile, profile: Profile) {
        self.active = active;
        self.profile = profile;
        self.limits_in_force = true;
    }

    pub fn limits_in_force(&self) -> bool {
        self.limits_in_force
    }

    /// Re-resolves the dials from `config`. When `config` does not define the active profile, the
    /// default becomes active and the replaced profile is returned.
    pub fn reconfigure(&mut self, config: &MachineConfig) -> Option<ActiveProfile> {
        (self.default_name, self.default_profile) = default_of(config);
        if self.limits_in_force {
            return None;
        }
        if let Some(profile) = config.profile(&self.active.name) {
            self.profile = profile.clone();
            return None;
        }
        Some(self.return_to_default())
    }

    pub fn held_threads(&self) -> u32 {
        self.holds
            .threads
            .values()
            .fold(0, |sum, hold| sum.saturating_add(hold.threads))
    }

    /// Drops every hold and timed profile whose end is at or before `now_unix_ms`.
    pub fn expire(&mut self, now_unix_ms: i64) -> Expired {
        let ended = |until: i64| until <= now_unix_ms;
        let mut expired = Expired::default();
        if self
            .active
            .until
            .is_some_and(|until| ended(until.as_millisecond()))
        {
            expired.profile = Some(self.return_to_default());
        }
        if let Some(starts) = self.holds.starts
            && starts
                .until
                .is_some_and(|until| ended(until.as_millisecond()))
        {
            expired.starts = self.holds.starts.take();
        }
        let purposes: Vec<String> = self
            .holds
            .threads
            .iter()
            .filter(|(_, hold)| ended(hold.until.as_millisecond()))
            .map(|(purpose, _)| purpose.clone())
            .collect();
        for purpose in purposes {
            if let Some(hold) = self.holds.threads.remove(&purpose) {
                expired.threads.push((purpose, hold));
            }
        }
        expired
    }

    fn return_to_default(&mut self) -> ActiveProfile {
        self.profile = self.default_profile.clone();
        self.limits_in_force = false;
        std::mem::replace(
            &mut self.active,
            ActiveProfile {
                name: self.default_name.clone(),
                source: ProfileSource::Default,
                until: None,
            },
        )
    }
}

fn default_of(config: &MachineConfig) -> (String, Profile) {
    let name = config.profile.default.clone();
    let profile = config
        .profile(&name)
        .or_else(|| config.profile("desk"))
        .cloned()
        .unwrap_or_else(|| Profile {
            keep_cpus: airspace_model::CpuList::default(),
            cpu: f64::from(u32::MAX),
            cpu_stated: false,
            memory: u64::MAX,
            keep_free_cpu: config.cpu.headroom_threads,
            margin: 0,
            new_work: airspace_model::NewWork::Start,
            priority: BTreeMap::new(),
        });
    (name, profile)
}
