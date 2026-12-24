use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::os::unix::fs::{MetadataExt as _, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use airspace_host::{
    CgroupFs, CgroupUsage, Controllers, HostError, LeafId, LeafSettings, MemoryLimits,
};

/// Every file and directory under `root`, mapped to its content (`None` for a directory).
fn snapshot(root: &Path) -> BTreeMap<PathBuf, Option<String>> {
    let mut out = BTreeMap::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            let relative = path.strip_prefix(root).unwrap().to_path_buf();
            let meta = fs::symlink_metadata(&path).unwrap();
            if meta.is_dir() {
                out.insert(relative, None);
                stack.push(path);
            } else if meta.file_type().is_symlink() {
                let target = fs::read_link(&path).unwrap();
                out.insert(relative, Some(format!("-> {}", target.display())));
            } else {
                out.insert(relative, Some(fs::read_to_string(&path).unwrap()));
            }
        }
    }
    out
}

/// Files whose content is new or changed between two snapshots, with their new content.
fn written(
    before: &BTreeMap<PathBuf, Option<String>>,
    after: &BTreeMap<PathBuf, Option<String>>,
) -> BTreeMap<String, String> {
    after
        .iter()
        .filter_map(|(path, content)| {
            let content = content.as_ref()?;
            (before.get(path) != Some(&Some(content.clone())))
                .then(|| (path.display().to_string(), content.clone()))
        })
        .collect()
}

struct Layout {
    dir: tempfile::TempDir,
}

impl Layout {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("root")).unwrap();
        fs::create_dir(dir.path().join("outside")).unwrap();
        fs::write(dir.path().join("outside/victim"), "untouched").unwrap();
        fs::write(
            dir.path().join("root/cgroup.controllers"),
            "cpuset cpu io memory hugetlb pids rdma misc\n",
        )
        .unwrap();
        Self { dir }
    }

    fn root(&self) -> PathBuf {
        self.dir.path().join("root")
    }

    fn jobs(&self) -> PathBuf {
        self.root().join("jobs")
    }

    fn outside(&self) -> PathBuf {
        self.dir.path().join("outside")
    }

    fn cgroups(&self) -> CgroupFs {
        CgroupFs::open(&self.root()).unwrap()
    }

    fn prepared(&self) -> CgroupFs {
        let cgroups = self.cgroups();
        cgroups.prepare().unwrap();
        cgroups
    }

    fn whole(&self) -> BTreeMap<PathBuf, Option<String>> {
        snapshot(self.dir.path())
    }

    /// A leaf as an earlier daemon left it, with the given control files.
    fn leaf(&self, name: &str, files: &[(&str, &str)]) -> PathBuf {
        let leaf = self.jobs().join(name);
        fs::create_dir_all(&leaf).unwrap();
        for (file, text) in files {
            fs::write(leaf.join(file), text).unwrap();
        }
        leaf
    }

    fn read(&self, path: &str) -> String {
        fs::read_to_string(self.jobs().join(path)).unwrap()
    }

    /// The kernel removes a group together with its control files; a plain folder needs help.
    fn clear(&self, group: &str) {
        for entry in fs::read_dir(self.jobs().join(group)).unwrap() {
            let entry = entry.unwrap();
            if entry.file_type().unwrap().is_file() {
                fs::remove_file(entry.path()).unwrap();
            }
        }
    }
}

fn map(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect()
}

fn id(request: &str, job: &str) -> LeafId {
    LeafId {
        request: request.into(),
        job: job.into(),
    }
}

fn threads(threads: u32) -> LeafSettings {
    LeafSettings {
        threads,
        memory: None,
    }
}

#[test]
fn prepare_enables_three_controllers_twice_and_makes_only_the_jobs_and_shims_groups() {
    let layout = Layout::new();
    let before = layout.whole();
    layout.prepared().prepare().unwrap();
    let after = layout.whole();
    assert_eq!(
        written(&before, &after),
        map(&[
            ("root/cgroup.subtree_control", "+cpu +memory +pids"),
            ("root/jobs/cgroup.subtree_control", "+cpu +memory +pids"),
        ])
    );
    let made: Vec<_> = after
        .iter()
        .filter(|(path, content)| content.is_none() && !before.contains_key(*path))
        .map(|(path, _)| path.display().to_string())
        .collect();
    assert_eq!(made, ["root/jobs", "root/jobs/shims"]);
}

#[test]
fn a_leaf_without_memory_limits_gets_cpu_weight_only() {
    let layout = Layout::new();
    let cgroups = layout.prepared();
    let before = layout.whole();
    let leaf = cgroups
        .create_leaf(&id("r-7", "j-0001"), &threads(4))
        .unwrap();
    assert_eq!(leaf.name, "req-r-7/j-0001");
    assert_eq!(
        written(&before, &layout.whole()),
        map(&[
            (
                "root/jobs/req-r-7/cgroup.subtree_control",
                "+cpu +memory +pids"
            ),
            ("root/jobs/req-r-7/cpu.weight", "400"),
            ("root/jobs/req-r-7/j-0001/cpu.weight", "400"),
            ("root/jobs/req-r-7/j-0001/cgroup.procs", ""),
        ])
    );
    let procs = fs::metadata(layout.jobs().join("req-r-7/j-0001/cgroup.procs")).unwrap();
    let handed = fs::File::from(leaf.procs.try_clone().unwrap())
        .metadata()
        .unwrap();
    assert_eq!((handed.dev(), handed.ino()), (procs.dev(), procs.ino()));
}

#[test]
fn a_leaf_with_memory_limits_also_gets_max_swap_max_and_oom_group() {
    let layout = Layout::new();
    let cgroups = layout.prepared();
    let before = layout.whole();
    let settings = LeafSettings {
        threads: 2,
        memory: Some(MemoryLimits {
            max_bytes: 3_221_225_472,
            swap_max_bytes: 8_589_934_592,
        }),
    };
    cgroups
        .create_leaf(&id("g-20261210T175305-0001", "j-3"), &settings)
        .unwrap();
    let request = "root/jobs/req-g-20261210T175305-0001";
    assert_eq!(
        written(&before, &layout.whole()),
        map(&[
            (
                &format!("{request}/cgroup.subtree_control"),
                "+cpu +memory +pids"
            ),
            (&format!("{request}/cpu.weight"), "200"),
            (&format!("{request}/j-3/cpu.weight"), "200"),
            (&format!("{request}/j-3/memory.max"), "3221225472"),
            (&format!("{request}/j-3/memory.swap.max"), "8589934592"),
            (&format!("{request}/j-3/memory.oom.group"), "1"),
            (&format!("{request}/j-3/cgroup.procs"), ""),
        ])
    );
}

#[test]
fn cpu_weight_is_100_per_thread_capped_at_10000_and_never_zero() {
    let layout = Layout::new();
    let cgroups = layout.prepared();
    for (count, expected) in [
        (1, "100"),
        (99, "9900"),
        (100, "10000"),
        (101, "10000"),
        (0, "1"),
    ] {
        let leaf = cgroups
            .create_leaf(&id(&format!("t{count}"), "j"), &threads(count))
            .unwrap();
        for group in [leaf.name.as_str(), &format!("req-t{count}")] {
            assert_eq!(
                layout.read(&format!("{group}/cpu.weight")),
                expected,
                "{group}"
            );
        }
    }
}

#[test]
fn two_requests_keep_the_shares_their_jobs_would_have_side_by_side() {
    let layout = Layout::new();
    let cgroups = layout.prepared();
    for (request, job, count) in [("a", "j-1", 4), ("b", "j-2", 3), ("a", "j-3", 2)] {
        cgroups
            .create_leaf(&id(request, job), &threads(count))
            .unwrap();
    }
    let weight = |group: &str| layout.read(&format!("{group}/cpu.weight"));
    // Side by side, 400, 200 and 300 would give the jobs 4/9, 2/9 and 3/9 of the processors.
    assert_eq!([weight("req-a"), weight("req-b")], ["600", "300"]);
    assert_eq!(
        [
            weight("req-a/j-1"),
            weight("req-a/j-3"),
            weight("req-b/j-2")
        ],
        ["400", "200", "300"]
    );

    layout.clear("req-a/j-1");
    cgroups.remove("req-a/j-1").unwrap();
    assert_eq!([weight("req-a"), weight("req-b")], ["200", "300"]);

    cgroups.create_leaf(&id("a", "j-4"), &threads(99)).unwrap();
    assert_eq!(weight("req-a"), "10000");
}

#[test]
fn creating_an_existing_leaf_rewrites_its_settings() {
    let layout = Layout::new();
    let cgroups = layout.prepared();
    for count in [1, 3] {
        cgroups
            .create_leaf(&id("r", "again"), &threads(count))
            .unwrap();
    }
    assert_eq!(layout.read("req-r/again/cpu.weight"), "300");
    assert_eq!(layout.read("req-r/cpu.weight"), "300");
}

#[test]
fn create_leaf_before_prepare_fails_and_writes_nothing() {
    let layout = Layout::new();
    let before = layout.whole();
    let result = layout.cgroups().create_leaf(&id("r", "early"), &threads(1));
    assert!(matches!(result, Err(HostError::Io { .. })));
    assert_eq!(layout.whole(), before);
}

/// The sums are from the `blake3` crate.
#[test]
fn an_id_that_is_not_a_plain_name_of_at_most_200_bytes_is_replaced_by_its_sum() {
    let layout = Layout::new();
    let cgroups = layout.prepared();
    let long = |length| "a".repeat(length);
    let fits = long(200);
    let chunk = "a/".repeat(512);
    for (request, group) in [
        ("shims", "req-shims"),
        ("cgroup.procs", "req-cgroup.procs"),
        ("..", "req-.."),
        ("A-z_0.9", "req-A-z_0.9"),
        (fits.as_str(), &format!("req-{fits}")),
        (&long(201), "req-e2ce33cd8acb3b886ec5f3c057581659"),
        (&long(255), "req-3486a9528b3abb15b8f2f50257d6f3f4"),
        (&long(1024), "req-5a1c9e5d85d9898297037e8e24f69bb0"),
        ("r-one\nline", "req-6eb56512df66b98c373bb123f6c30530"),
        ("\u{e9}", "req-46d0ec742ceaad149f9a3d109d1bd9e9"),
        ("a/b", "req-0da3cfa5f8b7fae9def4d324da969d3a"),
        ("", "req-af1349b9f5f9a1a6a0404dea36dcc949"),
    ] {
        let leaf = cgroups
            .create_leaf(&id(request, "j-1"), &threads(1))
            .unwrap();
        assert_eq!(leaf.name, format!("{group}/j-1"), "request {request:?}");
        assert!(layout.jobs().join(&leaf.name).is_dir());
    }
    for (job, folder) in [
        ("shims", "shims"),
        ("j-1.unit", "j-1.unit"),
        ("cgroup.procs", "ebb80f13c64127e94431bf05c9d91a0f"),
        ("memory.max", "c8f117379ece3b0312678749b214dad8"),
        (".", "a2b910880c859d384db4e83c839bb044"),
        ("..", "ee7fc3886dda7d9af8dd50700eb0e958"),
        (&long(255), "3486a9528b3abb15b8f2f50257d6f3f4"),
    ] {
        let leaf = cgroups.create_leaf(&id("r", job), &threads(1)).unwrap();
        assert_eq!(leaf.name, format!("req-r/{folder}"), "job {job:?}");
        assert!(layout.jobs().join(&leaf.name).is_dir());
    }
    let before = layout.whole();
    let too_long = cgroups.create_leaf(&id(&format!("{chunk}a"), "j"), &threads(1));
    assert!(matches!(too_long, Err(HostError::InvalidName(_))));
    assert_eq!(layout.whole(), before);
}

#[test]
fn support_reports_listed_controllers_and_child_creation_without_leaving_changes() {
    let layout = Layout::new();
    let before = layout.whole();
    let support = layout.cgroups().support().unwrap();
    assert_eq!(
        support.controllers,
        Controllers {
            cpu: true,
            memory: true,
            pids: true,
        }
    );
    assert!(support.can_create_child);
    assert!(support.enforceable());
    assert_eq!(layout.whole(), before);
}

#[test]
fn support_without_memory_and_pids_is_not_enforceable() {
    let layout = Layout::new();
    fs::write(layout.root().join("cgroup.controllers"), "cpuset cpu io\n").unwrap();
    let support = layout.cgroups().support().unwrap();
    assert_eq!(
        support.controllers,
        Controllers {
            cpu: true,
            memory: false,
            pids: false,
        }
    );
    assert!(!support.enforceable());
}

#[test]
fn support_without_a_controllers_file_lists_no_controller() {
    let layout = Layout::new();
    fs::remove_file(layout.root().join("cgroup.controllers")).unwrap();
    let support = layout.cgroups().support().unwrap();
    assert_eq!(support.controllers, Controllers::default());
}

#[test]
fn support_reports_when_a_child_cannot_be_created() {
    if rustix::process::geteuid().is_root() {
        return;
    }
    let layout = Layout::new();
    fs::set_permissions(layout.root(), fs::Permissions::from_mode(0o555)).unwrap();
    let support = layout.cgroups().support();
    fs::set_permissions(layout.root(), fs::Permissions::from_mode(0o755)).unwrap();
    let support = support.unwrap();
    assert!(!support.can_create_child);
    assert!(!support.enforceable());
}

#[test]
fn usage_reads_every_counter_without_writing() {
    let layout = Layout::new();
    let cgroups = layout.prepared();
    let leaf = layout.leaf("req-u/u1", &[]);
    fs::write(leaf.join("memory.current"), "812000000\n").unwrap();
    fs::write(leaf.join("memory.peak"), "900000000\n").unwrap();
    fs::write(
        leaf.join("memory.stat"),
        "anon 700000000\nfile 10\nkernel 5\nshmem 1234\nanon_thp 0\n",
    )
    .unwrap();
    fs::write(
        leaf.join("memory.events"),
        "low 0\nhigh 0\nmax 7\noom 2\noom_kill 1\noom_group_kill 0\n",
    )
    .unwrap();
    fs::write(
        leaf.join("cpu.stat"),
        "usage_usec 61000000\nuser_usec 50000000\nsystem_usec 11000000\n",
    )
    .unwrap();
    let before = layout.whole();
    assert_eq!(
        cgroups.usage("req-u/u1").unwrap(),
        CgroupUsage {
            memory_current: 812_000_000,
            memory_peak: Some(900_000_000),
            anon: 700_000_000,
            shmem: 1234,
            events_max: 7,
            events_oom: 2,
            events_oom_kill: 1,
            cpu_usage_usec: 61_000_000,
        }
    );
    assert_eq!(layout.whole(), before);

    fs::remove_file(leaf.join("memory.peak")).unwrap();
    assert_eq!(cgroups.usage("req-u/u1").unwrap().memory_peak, None);
    fs::remove_file(leaf.join("cpu.stat")).unwrap();
    assert!(matches!(
        cgroups.usage("req-u/u1"),
        Err(HostError::Io { .. })
    ));
}

#[test]
fn kill_writes_one_to_the_cgroup_kill_of_the_leaf_only() {
    let layout = Layout::new();
    let cgroups = layout.prepared();
    layout.leaf("req-k/k1", &[]);
    layout.leaf("req-k/k2", &[]);
    let before = layout.whole();
    cgroups.kill("req-k/k1").unwrap();
    assert_eq!(
        written(&before, &layout.whole()),
        map(&[("root/jobs/req-k/k1/cgroup.kill", "1")])
    );
}

#[test]
fn kill_of_a_missing_leaf_fails_and_writes_nothing() {
    let layout = Layout::new();
    let cgroups = layout.prepared();
    layout.leaf("req-k/k1", &[]);
    let before = layout.whole();
    for name in ["req-k/gone", "req-gone/k1"] {
        assert!(matches!(cgroups.kill(name), Err(HostError::Io { .. })));
    }
    assert_eq!(layout.whole(), before);
}

#[test]
fn remove_deletes_the_leaf_then_its_empty_request_and_a_missing_one_is_not_an_error() {
    let layout = Layout::new();
    let cgroups = layout.prepared();
    layout.leaf("req-r/r1", &[]);
    layout.leaf("req-r/r2", &[]);
    cgroups.remove("req-r/r1").unwrap();
    assert!(!layout.jobs().join("req-r/r1").exists());
    assert!(layout.jobs().join("req-r/r2").is_dir());
    cgroups.remove("req-r/r1").unwrap();
    assert!(layout.jobs().join("req-r/r2").is_dir());
    cgroups.remove("req-r/r2").unwrap();
    assert!(!layout.jobs().join("req-r").exists());
    cgroups.remove("req-r/r2").unwrap();
}

#[test]
fn removing_a_leaf_that_is_still_in_use_fails_and_keeps_it() {
    let layout = Layout::new();
    let cgroups = layout.prepared();
    layout.leaf("req-r/busy", &[("cgroup.procs", "1\n")]);
    let before = layout.whole();
    assert!(matches!(
        cgroups.remove("req-r/busy"),
        Err(HostError::Io { source, .. }) if source.kind() == std::io::ErrorKind::DirectoryNotEmpty
    ));
    assert_eq!(layout.whole(), before);
}

#[test]
fn controllers_stay_enabled_in_jobs_and_nothing_outside_the_holder_is_written() {
    let layout = Layout::new();
    let siblings = |layout: &Layout| -> Vec<_> {
        layout
            .whole()
            .into_iter()
            .filter(|(path, _)| !path.starts_with("root"))
            .collect()
    };
    let before = siblings(&layout);
    let cgroups = layout.prepared();
    let leaf = cgroups.create_leaf(&id("r", "last"), &threads(1)).unwrap();
    drop(cgroups.shim_procs().unwrap());
    cgroups.kill(&leaf.name).unwrap();
    layout.clear(&leaf.name);
    layout.clear("req-r");
    cgroups.remove(&leaf.name).unwrap();
    cgroups.sweep(&BTreeSet::new()).unwrap();

    let children: Vec<_> = fs::read_dir(layout.jobs())
        .unwrap()
        .map(|entry| entry.unwrap())
        .filter(|entry| entry.file_type().unwrap().is_dir())
        .map(|entry| entry.file_name())
        .collect();
    assert_eq!(children, ["shims"]);
    assert_eq!(layout.read("cgroup.subtree_control"), "+cpu +memory +pids");
    assert_eq!(
        fs::read_to_string(layout.root().join("cgroup.subtree_control")).unwrap(),
        "+cpu +memory +pids"
    );
    assert_eq!(siblings(&layout), before);
}

#[test]
fn a_folder_that_was_replaced_gives_an_error_and_the_new_one_is_never_written() {
    let layout = Layout::new();
    let cgroups = layout.prepared();
    layout.leaf("req-r/j", &[("cgroup.events", "populated 1\n")]);
    fs::remove_dir_all(layout.root()).unwrap();
    layout.leaf("req-r/j", &[("cgroup.events", "populated 1\n")]);
    let before = layout.whole();
    assert!(cgroups.prepare().is_err());
    assert!(cgroups.create_leaf(&id("r", "new"), &threads(1)).is_err());
    assert!(cgroups.kill("req-r/j").is_err());
    assert!(cgroups.shim_procs().is_err());
    assert_eq!(cgroups.populated(), Some(false));
    assert_eq!(cgroups.leaf_populated("req-r/j"), Some(false));
    assert_eq!(layout.whole(), before);
}

#[test]
fn populated_reads_the_jobs_group_and_a_missing_one_is_empty() {
    let layout = Layout::new();
    let cgroups = layout.cgroups();
    assert_eq!(cgroups.populated(), Some(false));
    cgroups.prepare().unwrap();
    assert_eq!(cgroups.populated(), None);
    for (events, expected) in [
        ("populated 1\nfrozen 0\n", Some(true)),
        ("populated 0\nfrozen 0\n", Some(false)),
        ("frozen 0\n", None),
        ("populated maybe\n", None),
    ] {
        fs::write(layout.jobs().join("cgroup.events"), events).unwrap();
        assert_eq!(cgroups.populated(), expected, "{events:?}");
    }
}

#[test]
fn one_leaf_is_empty_when_it_says_so_or_does_not_exist_and_unknown_when_it_cannot_be_read() {
    let layout = Layout::new();
    let cgroups = layout.prepared();
    for (name, events, expected) in [
        ("req-r/busy", "populated 1\nfrozen 0\n", Some(true)),
        ("req-r/idle", "populated 0\nfrozen 0\n", Some(false)),
        ("req-r/odd", "populated\n", None),
        ("req-r/two", "populated 2\n", None),
        ("req-r/blank", "", None),
    ] {
        layout.leaf(name, &[("cgroup.events", events)]);
        assert_eq!(cgroups.leaf_populated(name), expected, "{name}");
    }
    assert_eq!(cgroups.leaf_populated("req-r/gone"), Some(false));
    assert_eq!(cgroups.leaf_populated("req-gone/busy"), Some(false));

    layout.leaf("req-r/no-file", &[]);
    assert_eq!(cgroups.leaf_populated("req-r/no-file"), None);
    symlink(layout.outside(), layout.jobs().join("req-r/link")).unwrap();
    assert_eq!(cgroups.leaf_populated("req-r/link"), None);
    assert_eq!(cgroups.leaf_populated("shims"), None);

    if !rustix::process::geteuid().is_root() {
        let events = layout.jobs().join("req-r/idle/cgroup.events");
        fs::set_permissions(&events, fs::Permissions::from_mode(0o0)).unwrap();
        assert_eq!(cgroups.leaf_populated("req-r/idle"), None);
    }
}

#[test]
fn sweep_removes_only_empty_leaves_nobody_keeps_and_never_kills() {
    let layout = Layout::new();
    let cgroups = layout.prepared();
    for name in ["req-a/idle", "req-b/idle", "req-b/kept", "req-c/idle"] {
        layout.leaf(name, &[]);
    }
    layout.leaf("req-c/busy", &[("cgroup.procs", "1\n")]);
    layout.leaf("req-b/kept", &[("cpu.weight", "300")]);
    let keep = BTreeSet::from(["req-b/kept".to_owned()]);
    assert_eq!(
        cgroups.sweep(&keep).unwrap(),
        ["req-a/idle", "req-b/idle", "req-c/idle"]
    );
    let left: Vec<_> = snapshot(&layout.jobs())
        .into_keys()
        .map(|path| path.display().to_string())
        .collect();
    assert_eq!(
        left,
        [
            "cgroup.subtree_control",
            "req-b",
            "req-b/cpu.weight",
            "req-b/kept",
            "req-b/kept/cpu.weight",
            "req-c",
            "req-c/busy",
            "req-c/busy/cgroup.procs",
            "shims",
        ]
    );
    assert_eq!(layout.read("req-b/cpu.weight"), "300");
}

#[test]
fn leftovers_name_every_process_under_jobs_without_its_arguments() {
    let layout = Layout::new();
    let cgroups = layout.prepared();
    assert_eq!(cgroups.leftovers(), []);
    let sleep = || {
        Command::new("sleep")
            .arg("30")
            .stdin(Stdio::null())
            .spawn()
            .unwrap()
    };
    let mut children = [sleep(), sleep()];
    let [shim, nested] = [children[0].id(), children[1].id()];
    layout.leaf("shims", &[("cgroup.procs", &format!("{shim}\n"))]);
    layout.leaf(
        "req-r/j/made-by-the-job",
        &[("cgroup.procs", &format!("{nested}\n"))],
    );
    let found = cgroups.leftovers();
    for child in &mut children {
        child.kill().unwrap();
        child.wait().unwrap();
    }
    let mut expected = [(shim, "sleep".to_owned()), (nested, "sleep".to_owned())];
    expected.sort();
    assert_eq!(found, expected);
}

/// Names of the shims group, a request's group, `jobs` itself and the top group among them.
const NOT_LEAVES: [&str; 18] = [
    "",
    ".",
    "..",
    "shims",
    "jobs",
    "req-a",
    "req-a/",
    "req-/j",
    "req-a/.",
    "req-a/..",
    "req-a/../shims",
    "req-a/b/c",
    "req-a/cgroup.procs",
    "a/b",
    "shims/j",
    "../req-a/j",
    "/abs",
    "../../outside",
];

#[test]
fn a_name_that_is_not_a_leaf_is_refused_by_every_operation() {
    let layout = Layout::new();
    let cgroups = layout.prepared();
    layout.leaf("req-a/b/c", &[]);
    let before = layout.whole();
    for name in NOT_LEAVES {
        for (operation, result) in [
            ("usage", cgroups.usage(name).map(drop)),
            ("kill", cgroups.kill(name)),
            ("remove", cgroups.remove(name)),
        ] {
            assert!(
                matches!(result, Err(HostError::InvalidName(_))),
                "{operation} {name:?}"
            );
        }
        assert_eq!(cgroups.leaf_populated(name), None, "{name:?}");
    }
    assert_eq!(layout.whole(), before);
}

#[test]
fn a_leaf_or_request_linked_outside_the_holder_is_refused_by_every_operation() {
    let layout = Layout::new();
    let cgroups = layout.prepared();
    fs::create_dir(layout.outside().join("evil")).unwrap();
    layout.leaf("req-r/plain", &[]);
    symlink(layout.outside(), layout.jobs().join("req-r/evil")).unwrap();
    symlink(layout.outside(), layout.jobs().join("req-link")).unwrap();
    let before = snapshot(&layout.outside());
    for (request, name) in [("r", "req-r/evil"), ("link", "req-link/evil")] {
        for (operation, result) in [
            (
                "create",
                cgroups
                    .create_leaf(&id(request, "evil"), &threads(1))
                    .map(drop),
            ),
            ("usage", cgroups.usage(name).map(drop)),
            ("kill", cgroups.kill(name)),
            ("remove", cgroups.remove(name)),
        ] {
            assert!(
                matches!(result, Err(HostError::OutsideRoot(_))),
                "{operation} {name}: {result:?}"
            );
        }
    }
    assert_eq!(snapshot(&layout.outside()), before);
}

#[test]
fn a_jobs_group_linked_outside_the_holder_is_refused() {
    let layout = Layout::new();
    symlink(layout.outside(), layout.jobs()).unwrap();
    let cgroups = layout.cgroups();
    let before = snapshot(&layout.outside());
    assert!(matches!(cgroups.prepare(), Err(HostError::OutsideRoot(_))));
    assert!(matches!(
        cgroups.create_leaf(&id("r", "j1"), &threads(1)),
        Err(HostError::OutsideRoot(_))
    ));
    assert_eq!(snapshot(&layout.outside()), before);
}

#[test]
fn a_control_file_symlinked_outside_the_root_is_not_followed() {
    let layout = Layout::new();
    let cgroups = layout.prepared();
    let leaf = layout.leaf("req-r/k2", &[]);
    symlink(layout.outside().join("victim"), leaf.join("cgroup.kill")).unwrap();
    assert!(matches!(
        cgroups.kill("req-r/k2"),
        Err(HostError::Io { .. })
    ));
    assert_eq!(
        fs::read_to_string(layout.outside().join("victim")).unwrap(),
        "untouched"
    );
}
