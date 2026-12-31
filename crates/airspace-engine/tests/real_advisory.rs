mod sim_support;

use std::ffi::OsString;
use std::fs;
use std::os::unix::net::UnixListener;
use std::sync::Arc;
use std::time::{Duration, Instant};

use airspace_decl::GoList;
use airspace_engine::{Engine, EngineDeps};
use airspace_host::{
    CgroupSupport, Controllers, HostProbe as _, LinuxHost, ShimProgram, SystemClock,
};
use airspace_model::{CounterIds, MachineConfig};
use airspace_proto::{EnforcementState, Guard, Message, Outcome, Response};
use jiff::tz::TimeZone;
use sim_support::{Sim, outcome};

#[test]
fn shim_entry() {
    let args: Vec<OsString> = std::env::args_os().collect();
    if let Some(marker) = args.iter().position(|arg| arg == "__shim") {
        std::process::exit(airspace_host::shim_main(args.into_iter().skip(marker + 1)));
    }
}

#[test]
fn real_advisory_runs_two_steps_and_preserves_both_logs() {
    let sim = Sim::new("", None);
    sim.declaration("version = 1\n[steps.first]\nrun = 'printf first\\n'\n[steps.second]\nrun = 'printf second\\n'\nneeds = ['first']\n[gates]\ndefault = ['second']\n");
    let host = Arc::new(LinuxHost::with_roots(
        "/proc",
        "/sys",
        ShimProgram {
            program: std::env::current_exe().unwrap(),
            args: [
                "shim_entry",
                "--exact",
                "--quiet",
                "--nocapture",
                "--test-threads=1",
                "--",
                "__shim",
            ]
            .map(OsString::from)
            .to_vec(),
        },
    ));
    // A stalled disk on a shared runner would hold the second step for longer than this test waits.
    let config = MachineConfig::resolve_with_state_dir(
        Some(
            "[cpu]\nheadroom_threads = 0\n[disk]\nfull = '100%'\nblocked = 100000\n\
             [enforcement]\nmode = 'advisory'\nconflicts = []\n",
        ),
        &host.facts().unwrap(),
        &sim.state,
    )
    .unwrap();
    let mut engine = Engine::open(EngineDeps {
        state_dir: sim.state.clone(),
        config_path: sim.config.clone(),
        temp_root: sim.temp.clone(),
        config,
        clock: Arc::new(SystemClock::new()),
        host: host.clone(),
        cgroups: None,
        spawner: host.clone(),
        ports: host,
        ids: Arc::new(CounterIds::default()),
        go: Arc::new(GoList),
        in_process: false,
        zone: TimeZone::UTC,
    })
    .unwrap();
    assert_eq!(
        engine.status().enforcement.state,
        EnforcementState::Advisory
    );
    let mut request = sim.gate(Guard::Off);
    let airspace_proto::Request::SubmitGate { env, .. } = &mut request else {
        unreachable!()
    };
    for (key, path) in [
        ("AIRSPACE_STATE_DIR", sim.state.clone()),
        ("AIRSPACE_SOCKET", sim.dir.path().join("aspc.sock")),
        ("AIRSPACE_CONFIG", sim.config.clone()),
    ] {
        env.insert(key.into(), path.display().to_string());
    }
    let id = engine.submit_gate(request).unwrap();
    let events = engine.attach(id, None).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    let result = loop {
        engine.tick().unwrap();
        if let Some(result) = events.try_iter().find_map(|event| match event {
            Message::Response(Response::GateFinished { result, .. }) => Some(result),
            _ => None,
        }) {
            break result;
        }
        assert!(
            Instant::now() < deadline,
            "gate did not finish: {:?}",
            engine.queue()
        );
        std::thread::sleep(Duration::from_millis(5));
    };
    assert_eq!((result.outcome, result.exit_code), (Outcome::Passed, 0));
    assert_eq!(
        result
            .steps
            .iter()
            .map(|step| step.step.as_str())
            .collect::<Vec<_>>(),
        ["first", "second"]
    );
    for step in result.steps {
        let contents = fs::read_to_string(&step.shards[0].log).unwrap();
        assert!(contents.contains(&step.step), "{contents:?}");
    }
}

#[test]
fn enforcement_starts_when_the_conflicting_socket_closes_beside_a_running_advisory_job() {
    let root = tempfile::tempdir().unwrap();
    let (_folder, socket) = sim_support::socket_path(&root.path().join("conflict.sock"));
    let listener = UnixListener::bind(&socket).unwrap();
    let sim = Sim::new(
        &format!(
            "[enforcement]\nrecheck = '5ms'\nconflicts = [{{name = 'other', socket = '{}'}}]\n",
            socket.display()
        ),
        Some(CgroupSupport {
            controllers: Controllers {
                cpu: true,
                memory: true,
                pids: true,
            },
            can_create_child: true,
        }),
    );
    let mut engine = sim.open();
    assert_eq!(
        engine.status().enforcement.state,
        EnforcementState::Advisory
    );
    assert!(engine.status().enforcement.reason.contains("other"));
    assert!(engine.status().conflicts[0].active);
    let (_, events) = sim.submit_run(&mut engine, 1, 1);
    sim.tick(&mut engine, 1);
    drop(listener);
    sim.tick(&mut engine, 4);
    assert_eq!(engine.status().enforcement.state, EnforcementState::Cgroup);
    sim.submit_run(&mut engine, 1, 1);
    sim.tick(&mut engine, 1);
    assert_eq!(engine.status().running.len(), 2);
    assert!(sim.spawner.spawns()[0].cgroup_procs.is_none());
    assert!(sim.spawner.spawns()[1].cgroup_procs.is_some());
    sim.finish(1000, 0);
    sim.tick(&mut engine, 1);
    assert_eq!(outcome(&events), (Outcome::Passed, 0));
}
