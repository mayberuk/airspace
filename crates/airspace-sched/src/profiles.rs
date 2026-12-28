use std::fmt::Write as _;

use airspace_model::{CpuList, JobSpec, NewWork, Priority, Profile};

/// The job's client name decides first; the repository's base name applies when the client is
/// unnamed or not listed.
pub fn priority_of(profile: &Profile, job: &JobSpec) -> Priority {
    [job.client.as_deref(), job.repo_name.as_deref()]
        .into_iter()
        .flatten()
        .find_map(|name| profile.priority.get(name).copied())
        .unwrap_or(Priority::Normal)
}

pub fn is_heavy(job: &JobSpec, heavy: u64, host_threads: u32) -> bool {
    job.mem_bytes.is_some_and(|bytes| bytes >= heavy)
        || u64::from(job.threads.min) * 4 >= u64::from(host_threads)
}

pub fn new_work_holds(profile: &Profile, job: &JobSpec, heavy: u64, host_threads: u32) -> bool {
    match profile.new_work {
        NewWork::Start => false,
        NewWork::HoldHeavy => is_heavy(job, heavy, host_threads),
        NewWork::HoldAll => true,
    }
}

/// The CPUs a job may run on: every host CPU outside `keep_cpus`, or `None` when nothing is kept
/// and the job runs unpinned.
pub fn affinity(profile: &Profile, host_threads: u32) -> Option<CpuList> {
    let keep = &profile.keep_cpus;
    if !(0..host_threads).any(|cpu| keep.contains(cpu)) {
        return None;
    }
    let mut text = String::new();
    for cpu in (0..host_threads).filter(|&cpu| !keep.contains(cpu)) {
        if !text.is_empty() {
            text.push(',');
        }
        let _ = write!(text, "{cpu}");
    }
    CpuList::parse(&text).ok()
}

/// Threads the profile allows airspace at most, whatever the host's load.
pub fn thread_ceiling(profile: &Profile, host_threads: u32, _headroom_threads: u32) -> u32 {
    let kept = (0..host_threads)
        .filter(|&cpu| profile.keep_cpus.contains(cpu))
        .count();
    let allowed = host_threads.saturating_sub(u32::try_from(kept).unwrap_or(u32::MAX));
    allowed
        .saturating_sub(profile.keep_free_cpu)
        .min(profile.whole_cpus())
}
