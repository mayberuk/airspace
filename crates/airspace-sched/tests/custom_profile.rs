use airspace_model::{ActiveProfile, CpuList, HostFacts, MachineConfig, ProfileSource};
use airspace_sched::Controls;

fn config(cpu: u32) -> MachineConfig {
    let host = HostFacts {
        name: "test".into(),
        threads: 8,
        mem_total: 16 << 30,
        l3_cpu0: CpuList::default(),
    };
    let raw = format!("[profile]\ndefault = 'custom'\n[profiles.custom]\ncpu = {cpu}");
    MachineConfig::resolve(Some(&raw), host).unwrap()
}

#[test]
fn reconfigure_updates_a_file_profile_named_custom() {
    let mut controls = Controls::new(&config(2));
    let edited = config(3);
    assert_eq!(controls.reconfigure(&edited), None);
    assert_eq!(controls.profile, edited.profiles["custom"]);
}

#[test]
fn temporary_limits_survive_edits_until_the_file_profile_returns() {
    let mut controls = Controls::new(&config(2));
    let active = ActiveProfile {
        name: "custom".into(),
        source: ProfileSource::Set,
        until: Some("2026-12-11T02:00:00Z".parse().unwrap()),
    };
    let limits = config(4).profiles["custom"].clone();
    controls.use_limits(active.clone(), limits.clone());
    let edited = config(3);
    assert_eq!(controls.reconfigure(&edited), None);
    assert_eq!(controls.profile, limits);

    let end = active.until.unwrap().as_millisecond();
    assert_eq!(controls.expire(end).profile, Some(active));
    assert_eq!(controls.profile, edited.profiles["custom"]);
    let next = config(5);
    assert_eq!(controls.reconfigure(&next), None);
    assert_eq!(controls.profile, next.profiles["custom"]);
}
