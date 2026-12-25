use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::Write as _;
use std::os::fd::OwnedFd;
use std::path::PathBuf;

use airspace_host::fake::FakeSpawner;
use airspace_host::{
    Capture, Channel, HeldRequest, HostError, JobStdio, LogFollower, SpawnRequest, Spawner as _,
};

struct Output {
    dir: tempfile::TempDir,
}

impl Output {
    fn new() -> Self {
        let output = Self {
            dir: tempfile::tempdir().unwrap(),
        };
        fs::write(output.log(), "").unwrap();
        fs::write(output.index(), "").unwrap();
        output
    }

    fn log(&self) -> PathBuf {
        self.dir.path().join("job.log")
    }

    fn index(&self) -> PathBuf {
        self.dir.path().join("job.idx")
    }

    fn add_data(&self, bytes: &[u8]) {
        let mut log = File::options().append(true).open(self.log()).unwrap();
        log.write_all(bytes).unwrap();
    }

    fn add_index(&self, bytes: &[u8]) {
        let mut index = File::options().append(true).open(self.index()).unwrap();
        index.write_all(bytes).unwrap();
    }

    fn follow(&self) -> LogFollower {
        LogFollower::new(
            File::open(self.log()).unwrap().into(),
            File::open(self.index()).unwrap().into(),
        )
    }
}

fn record(channel: u32, end: u64) -> Vec<u8> {
    [
        &channel.to_le_bytes()[..],
        &0_u32.to_le_bytes(),
        &end.to_le_bytes(),
    ]
    .concat()
}

fn next(follower: &mut LogFollower) -> Option<(Channel, Vec<u8>)> {
    let mut buf = b"left from before".to_vec();
    let channel = follower.next_chunk(&mut buf).unwrap();
    channel.map(|channel| (channel, buf))
}

/// Opens the output as a new command's writer does and has that command write `new` to stderr.
/// Returns whether it was stored.
fn write_after(output: &Output) -> bool {
    let fake = FakeSpawner::new();
    let held = fake
        .hold(HeldRequest {
            spawn: SpawnRequest {
                command: "true".into(),
                cwd: output.dir.path().to_path_buf(),
                env: BTreeMap::new(),
                stdio: JobStdio::Log(output.dir.path().join("unused.log")),
                exit_file: output.dir.path().join("exit.json"),
                affinity: None,
                cgroup_procs: None,
                shim_procs: None,
            },
            capture: Some(Capture {
                log: output.log(),
                index: output.index(),
                input: output.dir.path().join("input"),
            }),
            extra: Vec::new(),
        })
        .unwrap();
    fake.push_output(held.spawned.pid, Channel::Stderr, b"new")
}

#[test]
fn bytes_left_without_a_whole_record_are_not_credited_to_the_next_writer() {
    let torn = record(1, 7);
    let cases: [(&str, &[u8]); 3] = [
        ("no record", &[]),
        ("a torn record", &torn[..15]),
        ("a torn channel", &torn[..1]),
    ];
    for (name, left) in cases {
        let output = Output::new();
        output.add_data(b"outlost");
        output.add_index(&record(1, 3));
        output.add_index(left);
        assert!(write_after(&output), "{name}");
        let mut follower = output.follow();
        assert_eq!(
            next(&mut follower),
            Some((Channel::Stdout, b"out".to_vec())),
            "{name}"
        );
        assert_eq!(
            next(&mut follower),
            Some((Channel::Stderr, b"new".to_vec())),
            "{name}"
        );
        assert_eq!(next(&mut follower), None, "{name}");
    }
}

#[test]
fn bytes_with_no_record_at_all_are_not_credited_to_the_next_writer() {
    let output = Output::new();
    output.add_data(b"lost");
    assert!(write_after(&output));
    let mut follower = output.follow();
    assert_eq!(
        next(&mut follower),
        Some((Channel::Stderr, b"new".to_vec()))
    );
    assert_eq!(next(&mut follower), None);
}

#[test]
fn an_index_that_cannot_be_continued_is_left_alone() {
    for (name, bad) in [("past the data", record(1, 9)), ("malformed", record(0, 3))] {
        let output = Output::new();
        output.add_data(b"abcdef");
        output.add_index(&bad);
        assert!(!write_after(&output), "{name}");
        assert_eq!(fs::read(output.log()).unwrap(), b"abcdef", "{name}");
        assert_eq!(fs::read(output.index()).unwrap(), bad, "{name}");
    }
}

#[test]
fn each_record_gives_its_channel_and_the_bytes_since_the_last_one() {
    let output = Output::new();
    let mut follower = output.follow();
    assert_eq!(next(&mut follower), None);

    output.add_data(b"outerr!");
    output.add_index(&record(1, 3));
    output.add_index(&record(2, 7));
    assert_eq!(
        next(&mut follower),
        Some((Channel::Stdout, b"out".to_vec()))
    );
    assert_eq!(
        next(&mut follower),
        Some((Channel::Stderr, b"err!".to_vec()))
    );
    assert_eq!(next(&mut follower), None);

    output.add_data(b"more");
    assert_eq!(next(&mut follower), None, "data without a record");
    output.add_index(&record(1, 11));
    assert_eq!(
        next(&mut follower),
        Some((Channel::Stdout, b"more".to_vec()))
    );
}

#[test]
fn a_torn_last_record_is_ignored_until_the_rest_arrives() {
    let output = Output::new();
    let mut follower = output.follow();
    output.add_data(b"abcd");
    let whole = record(2, 4);
    output.add_index(&whole[..15]);
    assert_eq!(next(&mut follower), None);
    output.add_index(&whole[15..]);
    assert_eq!(
        next(&mut follower),
        Some((Channel::Stderr, b"abcd".to_vec()))
    );
}

#[test]
fn an_index_that_contradicts_the_log_is_an_error_every_time() {
    let cases = [
        ("goes backwards", record(1, 2)),
        ("one byte past the data", record(1, 7)),
        ("channel zero", record(0, 6)),
        ("an unknown channel", record(3, 6)),
        (
            "a reserved field in use",
            [
                &1_u32.to_le_bytes()[..],
                &[1, 0, 0, 0],
                &6_u64.to_le_bytes(),
            ]
            .concat(),
        ),
    ];
    for (name, bad) in cases {
        let output = Output::new();
        output.add_data(b"abcdef");
        output.add_index(&record(1, 3));
        output.add_index(&bad);
        let mut follower = output.follow();
        assert_eq!(
            next(&mut follower),
            Some((Channel::Stdout, b"abc".to_vec()))
        );
        for _ in 0..2 {
            let mut buf = Vec::new();
            let result = follower.next_chunk(&mut buf);
            assert!(
                matches!(result, Err(HostError::Parse { .. })),
                "{name}: {result:?}"
            );
            assert!(buf.is_empty(), "{name}");
        }
    }
}

#[test]
fn a_record_that_ends_with_the_data_is_whole_and_an_empty_one_is_passed_over() {
    let output = Output::new();
    output.add_data(b"abcdef");
    output.add_index(&record(1, 3));
    output.add_index(&record(2, 3));
    output.add_index(&record(2, 6));
    let mut follower = output.follow();
    assert_eq!(
        next(&mut follower),
        Some((Channel::Stdout, b"abc".to_vec()))
    );
    assert_eq!(
        next(&mut follower),
        Some((Channel::Stderr, b"def".to_vec()))
    );
    assert_eq!(next(&mut follower), None);
}

#[test]
fn a_part_larger_than_one_chunk_arrives_whole_and_in_order() {
    let output = Output::new();
    let data: Vec<u8> = (0..200_000_u32).flat_map(u32::to_le_bytes).collect();
    output.add_data(&data);
    output.add_index(&record(2, 800_000));
    let mut follower = output.follow();
    let mut read = Vec::new();
    while let Some((channel, bytes)) = next(&mut follower) {
        assert_eq!(channel, Channel::Stderr);
        assert!((1..=65_536).contains(&bytes.len()), "{}", bytes.len());
        read.extend(bytes);
    }
    assert_eq!(read, data);
}

#[test]
fn two_followers_of_the_same_open_files_each_get_every_byte() {
    let output = Output::new();
    output.add_data(b"onetwothree");
    for (channel, end) in [(1, 3), (2, 6), (1, 11)] {
        output.add_index(&record(channel, end));
    }
    let log = OwnedFd::from(File::open(output.log()).unwrap());
    let index = OwnedFd::from(File::open(output.index()).unwrap());
    let mut first = LogFollower::new(log.try_clone().unwrap(), index.try_clone().unwrap());
    let mut second = LogFollower::new(log, index);
    let expected = [
        (Channel::Stdout, b"one".to_vec()),
        (Channel::Stderr, b"two".to_vec()),
        (Channel::Stdout, b"three".to_vec()),
    ];
    assert_eq!(next(&mut first), Some(expected[0].clone()));
    for part in &expected {
        assert_eq!(next(&mut second).as_ref(), Some(part));
    }
    assert_eq!(next(&mut first), Some(expected[1].clone()));
    assert_eq!(next(&mut first), Some(expected[2].clone()));
    assert_eq!((next(&mut first), next(&mut second)), (None, None));
}
