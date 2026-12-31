use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::fs;
use std::os::unix::fs::{MetadataExt as _, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use airspace_host::fake::FakeCgroups;
use airspace_host::{
    CgroupFs, CgroupLeaf, CgroupSupport, CgroupUsage, Cgroups, Controllers, GroupLimits, HolderId,
    HolderState, HostError, JobStdio, LeafId, LeafSettings, LinuxHost, MemoryLimits, ShimProgram,
    SpawnRequest, Spawner as _,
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
            ("root/jobs/req-r-7/cpu.weight", "100"),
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
            (&format!("{request}/cpu.weight"), "100"),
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
        let weight = |group: &str| layout.read(&format!("{group}/cpu.weight"));
        assert_eq!(weight(&leaf.name), expected, "{count} threads");
        assert_eq!(weight(&format!("req-t{count}")), "100", "{count} threads");
    }
}

#[test]
fn a_requests_group_weighs_100_whatever_its_jobs_weigh_together() {
    let layout = Layout::new();
    let cgroups = layout.prepared();
    for job in 1..=8 {
        cgroups
            .create_leaf(&id("a", &format!("j-{job}")), &threads(1))
            .unwrap();
    }
    cgroups.create_leaf(&id("b", "j-9"), &threads(1)).unwrap();
    let weight = |group: &str| layout.read(&format!("{group}/cpu.weight"));
    assert_eq!([weight("req-a"), weight("req-b")], ["100", "100"]);
    assert_eq!(weight("req-a/j-8"), "100");

    // A sum that the previous release left is replaced at the next change.
    fs::write(layout.jobs().join("req-a/cpu.weight"), "800").unwrap();
    layout.clear("req-a/j-1");
    cgroups.remove("req-a/j-1").unwrap();
    assert_eq!(weight("req-a"), "100");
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
    assert_eq!(layout.read("req-r/cpu.weight"), "100");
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
    layout.clear("req-r");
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
            "req-c/cpu.weight",
            "shims",
        ]
    );
    assert_eq!(layout.read("req-b/cpu.weight"), "100");
    assert_eq!(layout.read("req-c/cpu.weight"), "100");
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
    // `spawn` can return before the kernel gives the new process its program's name.
    let deadline = Instant::now() + Duration::from_secs(20);
    for pid in [shim, nested] {
        while fs::read_to_string(format!("/proc/{pid}/comm")).unwrap() != "sleep\n" {
            assert!(
                Instant::now() < deadline,
                "process {pid} was not named sleep within 20 s"
            );
            thread::sleep(Duration::from_millis(1));
        }
    }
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
            ("limit", cgroups.limit_leaf(name, &cpus(1.0))),
            ("oom", cgroups.prefer_for_oom(name, 500)),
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
            ("limit leaf", cgroups.limit_leaf(name, &cpus(1.0))),
            ("limit request", {
                if request == "link" {
                    cgroups.limit_request(request, &cpus(1.0))
                } else {
                    Err(HostError::OutsideRoot(PathBuf::new()))
                }
            }),
            ("oom", cgroups.prefer_for_oom(name, 500)),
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
        cgroups.limit_jobs(Some(1.0)),
        Err(HostError::OutsideRoot(_))
    ));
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

fn cpus(cpus: f64) -> GroupLimits {
    GroupLimits {
        cpus: Some(cpus),
        ..GroupLimits::default()
    }
}

/// A CPU is a period of 100000 microseconds, and the kernel takes no quota under 1000.
#[test]
fn the_jobs_group_gets_its_cpu_quota_in_microseconds_of_a_tenth_of_a_second() {
    let layout = Layout::new();
    let cgroups = layout.prepared();
    for (limit, expected) in [
        (Some(7.5), "750000 100000"),
        (None, "max 100000"),
        (Some(0.123_456), "12346 100000"),
        (Some(0.001), "1000 100000"),
        (Some(0.0), "1000 100000"),
    ] {
        let _ = fs::remove_file(layout.jobs().join("cpu.max"));
        let before = layout.whole();
        cgroups.limit_jobs(limit).unwrap();
        assert_eq!(
            written(&before, &layout.whole()),
            map(&[("root/jobs/cpu.max", expected)]),
            "{limit:?}"
        );
    }
    let before = layout.whole();
    for limit in [f64::NAN, f64::INFINITY] {
        assert!(
            matches!(
                cgroups.limit_jobs(Some(limit)),
                Err(HostError::InvalidRequest(_))
            ),
            "{limit}"
        );
    }
    assert_eq!(layout.whole(), before);
}

#[test]
fn a_request_and_a_job_get_their_limits_in_their_own_groups() {
    let layout = Layout::new();
    let cgroups = layout.prepared();
    cgroups.create_leaf(&id("r", "j"), &threads(1)).unwrap();
    cgroups.create_leaf(&id("a/b", "j"), &threads(1)).unwrap();
    let all = GroupLimits {
        cpus: Some(2.0),
        memory: Some(MemoryLimits {
            max_bytes: 3_221_225_472,
            swap_max_bytes: 0,
        }),
        weight: Some(50),
    };
    let expected = |group: &str| {
        map(&[
            (&format!("{group}/cpu.max"), "200000 100000"),
            (&format!("{group}/cpu.weight"), "50"),
            (&format!("{group}/memory.max"), "3221225472"),
            (&format!("{group}/memory.swap.max"), "0"),
            (&format!("{group}/memory.oom.group"), "1"),
        ])
    };

    let before = layout.whole();
    cgroups.limit_request("r", &all).unwrap();
    assert_eq!(
        written(&before, &layout.whole()),
        expected("root/jobs/req-r")
    );
    let before = layout.whole();
    cgroups.limit_leaf("req-r/j", &all).unwrap();
    assert_eq!(
        written(&before, &layout.whole()),
        expected("root/jobs/req-r/j")
    );

    // The request is named by its id, as a leaf's is, so an id that is no folder name still works.
    let before = layout.whole();
    cgroups.limit_request("a/b", &cpus(1.0)).unwrap();
    assert_eq!(
        written(&before, &layout.whole()),
        map(&[(
            "root/jobs/req-0da3cfa5f8b7fae9def4d324da969d3a/cpu.max",
            "100000 100000"
        )])
    );

    for (stated, kept) in [(0, "1"), (10_001, "10000")] {
        let limits = GroupLimits {
            weight: Some(stated),
            ..GroupLimits::default()
        };
        cgroups.limit_leaf("req-r/j", &limits).unwrap();
        assert_eq!(layout.read("req-r/j/cpu.weight"), kept, "{stated}");
    }
    cgroups
        .limit_leaf("req-r/j", &GroupLimits::default())
        .unwrap();
    assert_eq!(layout.read("req-r/j/cpu.max"), "max 100000");
    assert_eq!(layout.read("req-r/j/cpu.weight"), "10000");
    assert_eq!(layout.read("req-r/j/memory.max"), "3221225472");
}

#[test]
fn a_request_or_a_job_without_a_group_is_an_error_and_nothing_is_made() {
    let layout = Layout::new();
    let cgroups = layout.prepared();
    layout.leaf("req-r/j", &[]);
    let before = layout.whole();
    for result in [
        cgroups.limit_request("gone", &cpus(1.0)),
        cgroups.limit_leaf("req-gone/j", &cpus(1.0)),
        cgroups.limit_leaf("req-r/gone", &cpus(1.0)),
        cgroups.prefer_for_oom("req-r/gone", 500),
        // A folder without the kernel's list of processes is no group.
        cgroups.prefer_for_oom("req-r/j", 500),
    ] {
        assert!(
            matches!(&result, Err(HostError::Io { source, .. })
                if source.kind() == std::io::ErrorKind::NotFound),
            "{result:?}"
        );
    }
    assert_eq!(layout.whole(), before);
}

/// Stands for a control file of which the kernel keeps something else than what was written: a
/// pipe that gives `answer` to the next read. The thread returns what was written to it.
fn answering(path: PathBuf, answer: String) -> thread::JoinHandle<String> {
    assert!(
        Command::new("mkfifo")
            .arg(&path)
            .status()
            .unwrap()
            .success()
    );
    thread::spawn(move || {
        let written = fs::read_to_string(&path).unwrap();
        fs::write(&path, answer).unwrap();
        written
    })
}

#[test]
fn a_value_that_reads_back_differently_is_an_error_naming_the_file_and_both_values() {
    let page = rustix::param::page_size() as u64;
    let memory = |max_bytes| GroupLimits {
        memory: Some(MemoryLimits {
            max_bytes,
            swap_max_bytes: 0,
        }),
        ..GroupLimits::default()
    };
    let weight = GroupLimits {
        weight: Some(50),
        ..GroupLimits::default()
    };
    for (file, limits, sent, answer) in [
        (
            "cpu.max",
            cpus(7.5),
            "750000 100000".to_owned(),
            "max 100000".to_owned(),
        ),
        ("cpu.weight", weight, "50".to_owned(), "100".to_owned()),
        (
            "memory.max",
            memory(3 * page),
            (3 * page).to_string(),
            "max".to_owned(),
        ),
        (
            "memory.max",
            memory(3 * page + 1),
            (3 * page + 1).to_string(),
            (2 * page).to_string(),
        ),
    ] {
        let layout = Layout::new();
        let cgroups = layout.prepared();
        let path = layout.leaf("req-r/j", &[]).join(file);
        let kernel = answering(path.clone(), format!("{answer}\n"));
        let error = cgroups.limit_leaf("req-r/j", &limits).unwrap_err();
        let text = error.to_string();
        assert!(text.starts_with(&format!("{}: ", path.display())), "{text}");
        assert!(text.contains(&format!("{sent:?}")), "{text}");
        assert!(text.contains(&format!("{answer:?}")), "{text}");
        assert_eq!(kernel.join().unwrap(), sent);
    }
}

/// The kernel keeps a memory limit in whole pages, and ends each value it shows with a newline.
#[test]
fn a_memory_limit_that_the_kernel_rounds_down_to_a_page_is_taken() {
    let page = rustix::param::page_size() as u64;
    let layout = Layout::new();
    let cgroups = layout.prepared();
    let path = layout.leaf("req-r/j", &[]).join("memory.max");
    let kernel = answering(path, format!("{}\n", 3 * page));
    let limits = GroupLimits {
        memory: Some(MemoryLimits {
            max_bytes: 4 * page - 1,
            swap_max_bytes: 0,
        }),
        ..GroupLimits::default()
    };
    cgroups.limit_leaf("req-r/j", &limits).unwrap();
    assert_eq!(kernel.join().unwrap(), (4 * page - 1).to_string());
}

fn oom_score(process: u32) -> i32 {
    let text = fs::read_to_string(format!("/proc/{process}/oom_score_adj")).unwrap();
    text.trim().parse().unwrap()
}

#[test]
fn every_process_of_a_leaf_is_preferred_for_the_oom_killer_and_none_is_lowered() {
    let layout = Layout::new();
    let cgroups = layout.prepared();
    let sleep = || {
        Command::new("sleep")
            .arg("30")
            .stdin(Stdio::null())
            .spawn()
            .unwrap()
    };
    let mut children = [sleep(), sleep()];
    let [first, second] = [children[0].id(), children[1].id()];
    let inherited = oom_score(first);
    // No process has the largest number, so it stands for one that ended since it was listed.
    let procs = format!("{first}\n{}\n{second}\n", u32::MAX);
    layout.leaf("req-r/j", &[("cgroup.procs", &procs)]);

    let raised = cgroups.prefer_for_oom("req-r/j", inherited + 100);
    let after_raise = [oom_score(first), oom_score(second)];
    let lowered = cgroups.prefer_for_oom("req-r/j", inherited + 50);
    let after_lower = [oom_score(first), oom_score(second)];
    // The kernel takes nothing above 1000.
    let refused = cgroups.prefer_for_oom("req-r/j", 2000);
    for child in &mut children {
        child.kill().unwrap();
        child.wait().unwrap();
    }
    raised.unwrap();
    lowered.unwrap();
    assert_eq!(after_raise, [inherited + 100; 2]);
    assert_eq!(after_lower, [inherited + 100; 2]);
    assert!(matches!(refused, Err(HostError::Io { .. })), "{refused:?}");
}

const SHIM_MARKER: &str = "__shim";

/// Lets the score test below start a real shim from this test binary.
#[test]
fn shim_entry() {
    let args: Vec<OsString> = std::env::args_os().collect();
    if let Some(at) = args.iter().position(|arg| arg == SHIM_MARKER) {
        std::process::exit(airspace_host::shim_main(args[at + 1..].iter().cloned()));
    }
}

/// The score a command sees when its shim inherited `score`, and what the shim did inherit: a
/// test runner may not be allowed to lower its own as far as asked.
fn scores_under_a_shim_started_at(score: i32) -> (i32, i32) {
    let dir = tempfile::tempdir().unwrap();
    let [inherited, log, exit_file] =
        ["inherited", "job.log", "exit.json"].map(|name| dir.path().join(name));
    let script = format!(
        "echo {score} 2>/dev/null >/proc/self/oom_score_adj\n\
         cat /proc/self/oom_score_adj >'{}'\n\
         exec \"$@\"",
        inherited.display()
    );
    let mut args: Vec<OsString> = vec!["-c".into(), script.into(), "sh".into()];
    args.push(std::env::current_exe().unwrap().into());
    args.extend(
        [
            "shim_entry",
            "--exact",
            "--quiet",
            "--nocapture",
            "--test-threads=1",
            "--",
            SHIM_MARKER,
        ]
        .map(OsString::from),
    );
    let shim = ShimProgram {
        program: "/bin/sh".into(),
        args,
    };
    let host = LinuxHost::with_roots("/proc", "/sys", shim);
    host.spawn(SpawnRequest {
        command: "echo score=$(cat /proc/self/oom_score_adj)".into(),
        cwd: dir.path().to_path_buf(),
        env: BTreeMap::from([("PATH".to_owned(), "/usr/bin:/bin".to_owned())]),
        stdio: JobStdio::Log(log.clone()),
        exit_file: exit_file.clone(),
        affinity: None,
        cgroup_procs: None,
        shim_procs: None,
    })
    .unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    while host.read_exit(&exit_file).unwrap().is_none() {
        assert!(Instant::now() < deadline, "the command never ended");
        thread::sleep(Duration::from_millis(10));
    }
    let seen = fs::read_to_string(log)
        .unwrap()
        .lines()
        .find_map(|line| line.strip_prefix("score=")?.parse().ok())
        .unwrap();
    let inherited = fs::read_to_string(inherited).unwrap();
    (seen, inherited.trim().parse().unwrap())
}

#[test]
fn a_command_starts_with_an_oom_score_of_at_least_300() {
    for asked in [100, 500] {
        let (seen, inherited) = scores_under_a_shim_started_at(asked);
        assert_eq!(seen, inherited.max(300), "shim started at {inherited}");
    }
}

#[test]
fn the_fake_holder_records_limits_and_refuses_what_the_real_one_refuses() {
    let fake = FakeCgroups::new(CgroupSupport::default());
    let not_ready = [
        fake.limit_jobs(Some(1.0)),
        fake.limit_request("r", &cpus(1.0)),
    ];
    assert!(
        not_ready
            .iter()
            .all(|result| matches!(result, Err(HostError::NoHolder(_)))),
        "{not_ready:?}"
    );
    fake.prepare().unwrap();
    fake.create_leaf(&id("r", "j"), &threads(1)).unwrap();
    fake.limit_jobs(Some(7.5)).unwrap();
    fake.limit_jobs(None).unwrap();
    fake.limit_request("r", &cpus(2.0)).unwrap();
    fake.limit_leaf("req-r/j", &cpus(0.5)).unwrap();
    fake.prefer_for_oom("req-r/j", 500).unwrap();

    for result in [
        fake.limit_request("gone", &cpus(1.0)),
        fake.limit_leaf("req-r/gone", &cpus(1.0)),
        fake.prefer_for_oom("req-r/gone", 500),
    ] {
        assert!(matches!(result, Err(HostError::Io { .. })), "{result:?}");
    }
    for name in NOT_LEAVES {
        for result in [
            fake.limit_leaf(name, &cpus(1.0)),
            fake.prefer_for_oom(name, 500),
        ] {
            assert!(
                matches!(result, Err(HostError::InvalidName(_))),
                "{name:?}: {result:?}"
            );
        }
    }
    assert_eq!(fake.jobs_limits(), [Some(7.5), None]);
    assert_eq!(
        fake.request_limits(),
        BTreeMap::from([("r".to_owned(), cpus(2.0))])
    );
    assert_eq!(
        fake.leaf_limits(),
        BTreeMap::from([("req-r/j".to_owned(), cpus(0.5))])
    );
    assert_eq!(fake.oom_preferences(), [("req-r/j".to_owned(), 500)]);
}

/// A host that was written before there were limits.
struct Unlimited;

impl Cgroups for Unlimited {
    fn support(&self) -> Result<CgroupSupport, HostError> {
        unimplemented!()
    }
    fn prepare(&self) -> Result<(), HostError> {
        unimplemented!()
    }
    fn create_leaf(&self, _: &LeafId, _: &LeafSettings) -> Result<CgroupLeaf, HostError> {
        unimplemented!()
    }
    fn usage(&self, _: &str) -> Result<CgroupUsage, HostError> {
        unimplemented!()
    }
    fn kill(&self, _: &str) -> Result<(), HostError> {
        unimplemented!()
    }
    fn remove(&self, _: &str) -> Result<(), HostError> {
        unimplemented!()
    }
    fn holder(&self) -> HolderState {
        unimplemented!()
    }
    fn refresh(&self) {
        unimplemented!()
    }
    fn start_holder(&self) {
        unimplemented!()
    }
    fn populated(&self) -> Option<bool> {
        unimplemented!()
    }
    fn leaf_populated(&self, _: &str) -> Option<bool> {
        unimplemented!()
    }
    fn adopt(&self, _: &str, _: &HolderId) -> bool {
        unimplemented!()
    }
    fn sweep(&self, _: &BTreeSet<String>) -> Result<Vec<String>, HostError> {
        unimplemented!()
    }
    fn shim_procs(&self) -> Option<std::sync::Arc<std::os::fd::OwnedFd>> {
        unimplemented!()
    }
    fn leftovers(&self) -> Vec<(u32, String)> {
        unimplemented!()
    }
    fn unit_limits(&self) -> Vec<(String, String)> {
        unimplemented!()
    }
}

#[test]
fn a_host_without_limits_refuses_each_one() {
    for result in [
        Unlimited.limit_jobs(None),
        Unlimited.limit_request("r", &GroupLimits::default()),
        Unlimited.limit_leaf("req-r/j", &GroupLimits::default()),
        Unlimited.prefer_for_oom("req-r/j", 300),
    ] {
        assert!(
            matches!(&result, Err(HostError::InvalidRequest(text))
                if text == "this host cannot set limits"),
            "{result:?}"
        );
    }
}
